//! Yolop's slash commands over ACP: what the client is offered, and `/setup`,
//! which the protocol has no form for.

use everruns::CommandArgument;
use everruns::acp::agent_client_protocol::v1::schema::{
    AuthMethod, Content, ContentBlock, SessionUpdate, TextContent, ToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use everruns::acp::host::{AcpCommand, ClientHandle, CommandCall, CommandKind};
use everruns_core::command::{CommandArg, CommandDescriptor, CommandSource};
use serde_json::{Value, json};
use std::sync::Arc;

use super::SETUP_PAGE_AUTH_METHOD;
use super::host::{DeviceCodeSink, RuntimeFactory, SetupPage, meta};

/// Commands that exist only where a person can set yolop up.
pub(super) fn add_editor_commands(commands: &mut Vec<CommandDescriptor>) {
    if !commands.iter().any(|c| c.name == "editor-plan") {
        commands.push(CommandDescriptor {
            name: "editor-plan".into(),
            description: "Show a Markdown plan alongside the task checklist.".into(),
            source: CommandSource::System,
            args: vec![CommandArg {
                name: "markdown".into(),
                description: "Plan text".into(),
                required: true,
                suggestions: vec![],
            }],
        });
    }
    if !commands.iter().any(|c| c.name == "setup") {
        return;
    }
    if !commands.iter().any(|c| c.name == "login") {
        commands.push(crate::capabilities::client_commands::login_command());
    }
    if !commands.iter().any(|c| c.name == "effort") {
        commands.push(CommandDescriptor {
            name: "effort".into(),
            description: "Show or set reasoning effort".into(),
            source: CommandSource::System,
            args: vec![CommandArg {
                name: "level".into(),
                description: "Reasoning effort".into(),
                required: false,
                suggestions: vec![],
            }],
        });
    }
    if !commands.iter().any(|c| c.name == "model") {
        commands.push(CommandDescriptor {
            name: "model".into(),
            description:
                "List or select models. Use add, remove, move, search or test (paid ping).".into(),
            source: CommandSource::System,
            args: vec![CommandArg {
                name: "action".into(),
                description: "Menu action or model reference".into(),
                required: false,
                suggestions: ["list", "search", "add", "move", "remove", "test"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            }],
        });
    }
}

/// Offered while a message waits for a model.
pub(super) fn send_command() -> CommandDescriptor {
    CommandDescriptor {
        name: "send".into(),
        description: "Send the message saved during provider setup to the selected model.".into(),
        source: CommandSource::System,
        args: vec![],
    }
}

/// The command as the client sees it. Skills go to the model, everything else
/// runs in yolop.
pub(super) fn offered(command: &CommandDescriptor) -> AcpCommand {
    let kind = match command.source {
        CommandSource::System => CommandKind::Run,
        CommandSource::Skill => CommandKind::Prompt,
    };
    let arguments = command
        .args
        .iter()
        .map(|arg| CommandArgument {
            name: arg.name.clone(),
            description: arg.description.clone(),
            required: arg.required,
            suggestions: arg.suggestions.clone(),
        })
        .collect();
    AcpCommand::new(command.name.clone(), command.description.clone())
        .kind(kind)
        .arguments(arguments)
        .meta(command_meta(command))
}

fn command_meta(command: &CommandDescriptor) -> Option<serde_json::Map<String, Value>> {
    let source = match command.source {
        CommandSource::System => "system",
        CommandSource::Skill => "skill",
    };
    meta(json!({
        "yolop.dev/command": {
            "source": source,
            "args": command.args.iter().map(|arg| {
                json!({
                    "name": arg.name,
                    "description": arg.description,
                    "required": arg.required,
                    "suggestions": arg.suggestions,
                })
            }).collect::<Vec<_>>()
        }
    }))
}

/// Every `/name` is a command, so that a misspelled one is answered instead of
/// costing a turn; `!` runs a shell command.
pub(super) fn parse(prompt: &str) -> Option<CommandCall> {
    let trimmed = prompt.trim();
    match trimmed.strip_prefix('!') {
        Some(rest) => Some(parse_shell_shortcut(rest)),
        None => CommandCall::parse(trimmed),
    }
}

fn parse_shell_shortcut(rest: &str) -> CommandCall {
    let args = rest
        .trim_start()
        .strip_prefix("shell")
        .and_then(|tail| {
            tail.chars()
                .next()
                .is_none_or(char::is_whitespace)
                .then_some(tail)
        })
        .unwrap_or(rest)
        .trim();
    CommandCall::with_prefix("!", "shell", args)
}

/// Why a prompt with a key in it is refused; `None` for any other prompt.
pub(super) fn refuse_token(factory: &dyn RuntimeFactory, prompt: &str) -> Option<String> {
    let call = parse(prompt)?;
    if call.name != "setup" || call.arguments.split_whitespace().next() != Some("token") {
        return None;
    }
    if factory.simulation_enabled() {
        return Some(SIMULATION.to_string());
    }
    let remedy = if offers_setup_page(&factory.auth_methods()) {
        "open `/setup ui` or use `/setup login`"
    } else {
        "configure the provider key in the agent process environment"
    };
    Some(format!(
        "API keys cannot be entered over ACP because the protocol does not provide secure secret input; {remedy}"
    ))
}

const SIMULATION: &str = "Provider setup is disabled in simulation.";

fn offers_setup_page(methods: &[AuthMethod]) -> bool {
    methods
        .iter()
        .any(|method| method.id().to_string() == SETUP_PAGE_AUTH_METHOD)
}

/// Answer the parts of `/setup` and `/login` that sign in. `false` leaves the
/// command to run as usual.
pub(super) async fn sign_in(
    setup: &Arc<SetupPage>,
    active_provider: &str,
    call: &CommandCall,
    client: &ClientHandle,
) -> bool {
    let factory = setup.factory.as_ref();
    let name = call.name.as_str();
    // Slash commands must honor the same isolation as ACP authentication.
    if factory.simulation_enabled()
        && matches!(
            name,
            "setup" | "provider" | "login" | "logout" | "model" | "effort"
        )
    {
        client.say(SIMULATION);
        return true;
    }
    let arguments = match name {
        "setup" => call.arguments.clone(),
        "login" => format!("login {}", call.arguments),
        _ => return false,
    };
    let mut parts = arguments.split_whitespace();
    let (requested, device) = match parts.next() {
        None | Some("ui") => (Some(SETUP_PAGE_AUTH_METHOD), false),
        Some("login" | "reauthenticate") => {
            let rest = parts.collect::<Vec<_>>();
            let device = rest.contains(&"--device");
            (
                rest.into_iter().find(|part| !part.starts_with("--")),
                device,
            )
        }
        Some(_) => return false,
    };
    if device {
        // Same spelling as `yolop setup login codex --device`, so the hint a
        // rejected Codex login prints works in the editor too.
        if requested.is_some_and(|provider| provider != "codex") {
            client.say(
                "`--device` sign-in is only available for codex: `/setup login codex --device`",
            );
        } else {
            codex_device_login(factory, client).await;
        }
        return true;
    }
    let methods = factory.auth_methods();
    if requested == Some(SETUP_PAGE_AUTH_METHOD) && !offers_setup_page(&methods) {
        client.say("Web setup is disabled for this editor. Run `yolop setup ui` in a terminal.");
        return true;
    }
    if methods.is_empty() {
        return false;
    }
    let method_id = match select_setup_auth_method(&methods, requested, active_provider) {
        Ok(Some(method_id)) => method_id,
        Err(message) => {
            client.say(message);
            return true;
        }
        Ok(None) => {
            let available = methods
                .iter()
                .map(|method| method.id().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            client.say(format!(
                "choose an authentication method with `/setup login <method>`: {available}"
            ));
            return true;
        }
    };
    // A slash command should not hold the prompt open while a user edits settings.
    // The separate ACP authenticate request still waits for completion.
    if method_id == SETUP_PAGE_AUTH_METHOD {
        if let Some(url) = factory.setup_page_url().await {
            client.say(format!("Open local setup: {url}"));
            setup.watch(client.clone());
            #[cfg(not(test))]
            tokio::task::spawn_blocking(move || crate::auth::oauth_flow::open_browser(&url));
        } else {
            client.say("Could not start local setup. Run `yolop setup ui` in a terminal.");
        }
        return true;
    }
    let call_id = start_login_call(client, &method_id, "/setup login");
    let result = factory.authenticate(&method_id).await;
    finish_login_call(client, call_id, result, &method_id).await;
    true
}

/// `/setup login codex --device`: post the verification URL and code as soon
/// as the device flow issues them, then wait for the person to approve it.
async fn codex_device_login(factory: &dyn RuntimeFactory, client: &ClientHandle) {
    let call_id = start_login_call(client, "codex_device", "/setup login codex --device");
    let on_code: DeviceCodeSink = Box::new({
        let client = client.clone();
        move |verification_uri, user_code| {
            client.say(format!(
                "To sign in to Codex, open {verification_uri} and enter code {user_code}. \
                 Waiting for you to approve it..."
            ));
        }
    });
    let result = factory.codex_device_login(on_code).await;
    finish_login_call(client, call_id, result, "codex_device").await;
}

fn start_login_call(client: &ClientHandle, method_id: &str, title: &str) -> String {
    let call_id = client.next_call_id();
    client.update(SessionUpdate::ToolCall(
        ToolCall::new(call_id.clone(), title)
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::InProgress)
            .raw_input(json!({
                "command": "setup",
                "arguments": "login",
                "source": "system",
                "authenticationMethod": method_id,
            })),
    ));
    call_id
}

async fn finish_login_call(
    client: &ClientHandle,
    call_id: String,
    result: anyhow::Result<()>,
    method_id: &str,
) {
    let success = result.is_ok();
    let (status, message) = match result {
        Ok(()) => (ToolCallStatus::Completed, "Sign-in complete.".to_string()),
        Err(error) => (
            ToolCallStatus::Failed,
            format!("Authentication failed: {error}"),
        ),
    };
    let content = ContentBlock::Text(TextContent::new(message.clone()));
    client.update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        call_id,
        ToolCallUpdateFields::new()
            .status(status)
            .content(vec![ToolCallContent::Content(Content::new(content))])
            .raw_output(json!({ "success": success, "message": message })),
    )));
    if success {
        client.signed_in(method_id).await;
    }
}

/// Only explicit login requests may infer an authentication method from the active provider.
fn select_setup_auth_method(
    methods: &[AuthMethod],
    requested: Option<&str>,
    active_provider: &str,
) -> std::result::Result<Option<String>, String> {
    let available = methods
        .iter()
        .map(|method| method.id().to_string())
        .collect::<Vec<_>>();
    if let Some(id) = requested {
        // `/setup login codex` names the provider, as the CLI does; its
        // browser sign-in is the method that serves it.
        let browser = format!("{id}_browser");
        if !available.iter().any(|method| method == id) && available.contains(&browser) {
            return Ok(Some(browser));
        }
        if crate::runtime::SUPPORTED_PROVIDERS.contains(&id)
            && available.iter().any(|m| m == SETUP_PAGE_AUTH_METHOD)
        {
            return Ok(Some(SETUP_PAGE_AUTH_METHOD.into()));
        }
        return available
            .contains(&id.to_string())
            .then(|| Some(id.to_string()))
            .ok_or_else(|| {
                format!(
                    "unknown authentication method `{id}`; available: {}",
                    available.join(", ")
                )
            });
    }

    let active_method_id = format!("{active_provider}_browser");
    if available.contains(&active_method_id) {
        return Ok(Some(active_method_id));
    }
    // The setup page covers every provider, so it is the right default once the
    // active provider has no login of its own.
    if available.iter().any(|id| id == SETUP_PAGE_AUTH_METHOD) {
        return Ok(Some(SETUP_PAGE_AUTH_METHOD.to_string()));
    }
    if let [method_id] = available.as_slice() {
        return Ok(Some(method_id.clone()));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::super::advertised_auth_methods;
    use super::*;

    /// The page covers every provider, so it is the fallback once the active
    /// provider has no login of its own. It only exists when enabled.
    #[test]
    fn setup_page_is_the_fallback_method_only_when_enabled() {
        let with_page = advertised_auth_methods(true);
        assert_eq!(
            select_setup_auth_method(&with_page, None, "openai").unwrap(),
            Some(SETUP_PAGE_AUTH_METHOD.to_string())
        );
        assert_eq!(
            select_setup_auth_method(&with_page, None, "codex").unwrap(),
            Some("codex_browser".to_string())
        );

        assert_eq!(
            select_setup_auth_method(&with_page, Some("anthropic"), "codex").unwrap(),
            Some(SETUP_PAGE_AUTH_METHOD.into())
        );
        let without_page = advertised_auth_methods(false);
        assert_eq!(
            select_setup_auth_method(&without_page, None, "openai").unwrap(),
            None
        );
    }

    #[test]
    fn setup_login_accepts_a_provider_name_for_its_browser_sign_in() {
        let methods = advertised_auth_methods(false);
        assert_eq!(
            select_setup_auth_method(&methods, Some("codex"), "openai").unwrap(),
            Some("codex_browser".to_string())
        );
        assert_eq!(
            select_setup_auth_method(&methods, Some("codex_browser"), "openai").unwrap(),
            Some("codex_browser".to_string())
        );
        assert!(select_setup_auth_method(&methods, Some("openai"), "openai").is_err());
    }

    #[test]
    fn setup_authentication_prefers_the_active_provider() {
        let methods = advertised_auth_methods(false);

        assert_eq!(
            select_setup_auth_method(&methods, None, "codex").unwrap(),
            Some("codex_browser".to_string())
        );
        assert_eq!(
            select_setup_auth_method(&methods, None, "openrouter").unwrap(),
            Some("openrouter_browser".to_string())
        );
    }
}
