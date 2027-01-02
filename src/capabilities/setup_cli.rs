use async_trait::async_trait;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::host::SetupController;
use crate::auth::{codex, openrouter};
use crate::config::SettingsStore;
use crate::control::{
    CliCapability, ControlCapability, ControlRequest, ControlResponse, ControlRoute,
};
use crate::runtime::{Provider, SETUP_PROVIDERS};
use crate::tui::host_ui::{HostUi, UiCommand};
use everruns_core::{Capability, CapabilityStatus, ToolExecutionResult};
use std::io::{IsTerminal, Write};
use std::sync::Arc;

pub(crate) const SETUP_CONTROL_ROUTE: &str = "setup";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum SetupAction {
    Guided,
    Web,
    Status,
    Login {
        provider: String,
        #[serde(default)]
        device: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    Reauthenticate {
        provider: String,
        #[serde(default)]
        device: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    /// Non-interactive logout: clear the provider's saved credential.
    Logout {
        provider: String,
    },
}

pub(crate) struct SetupCliCapability {
    settings: Option<Arc<SettingsStore>>,
    controller: Option<SetupController>,
    ui: Option<Arc<dyn HostUi>>,
}

impl SetupCliCapability {
    pub(crate) fn detached(settings: Arc<SettingsStore>) -> Self {
        Self {
            settings: Some(settings),
            controller: None,
            ui: None,
        }
    }

    pub(crate) fn live(controller: SetupController, ui: Option<Arc<dyn HostUi>>) -> Self {
        Self {
            settings: None,
            controller: Some(controller),
            ui,
        }
    }

    fn command() -> Command {
        Command::new(SETUP_CONTROL_ROUTE)
            .about("Set up provider authentication")
            .subcommand(Command::new("ui").about("Open local provider and model settings in a browser").after_help("Examples:\n  Open the setup page:\n    yolop setup ui"))
            .after_help("Examples:\n  Replace an expired OpenAI credential:\n    yolop setup reauthenticate openai\n\n  Authenticate Codex using its device-code flow:\n    yolop setup login codex --device")
            .subcommand(
                Command::new("status")
                    .about("Show setup status")
                    .after_help("Examples:\n  See which providers have credentials:\n    yolop setup status"),
            )
            .subcommand(
                Command::new("login")
                    .about("Authenticate a provider in the terminal (no setup screen)")
                    .after_help("Examples:\n  Save an OpenAI API key without a prompt:\n    yolop setup login openai --api-key $OPENAI_API_KEY\n\n  Sign in to Codex from a headless machine:\n    yolop setup login codex --device")
                    .arg(
                        Arg::new("provider")
                            .help("Provider to authenticate (codex, openai, anthropic, openrouter, ...)")
                            .required(true),
                    )
                    .arg(
                        Arg::new("device")
                            .long("device")
                            .help("Use device authorization instead of opening a browser (codex)")
                            .action(ArgAction::SetTrue),
                    )
                    .arg(
                        Arg::new("api-key")
                            .long("api-key")
                            .help("API key for key-based providers; avoids the interactive prompt")
                            .action(ArgAction::Set),
                    ),
            )
            .subcommand(
                Command::new("reauthenticate")
                    .about("Replace the saved credential for a provider in the terminal")
                    .after_help("Examples:\n  Replace an expired Anthropic key:\n    yolop setup reauthenticate anthropic")
                    .arg(Arg::new("provider").help("Provider to reauthenticate").required(true))
                    .arg(
                        Arg::new("device")
                            .long("device")
                            .help("Use device authorization instead of opening a browser (codex)")
                            .action(ArgAction::SetTrue),
                    )
                    .arg(
                        Arg::new("api-key")
                            .long("api-key")
                            .help("API key for key-based providers; avoids the interactive prompt")
                            .action(ArgAction::Set),
                    ),
            )
            .subcommand(
                Command::new("logout")
                    .about("Log out of a provider")
                    .after_help("Examples:\n  Log out of Codex:\n    yolop setup logout codex")
                    .arg(Arg::new("provider").help("Provider to log out").required(true)),
            )
    }

    fn action(matches: &ArgMatches) -> anyhow::Result<SetupAction> {
        Ok(match matches.subcommand() {
            None => SetupAction::Guided,
            Some(("ui", _)) => SetupAction::Web,
            Some(("status", _)) => SetupAction::Status,
            Some(("login", matches)) => SetupAction::Login {
                provider: matches
                    .get_one::<String>("provider")
                    .expect("provider is required")
                    .clone(),
                device: matches.get_flag("device"),
                api_key: matches.get_one::<String>("api-key").cloned(),
            },
            Some(("reauthenticate", matches)) => SetupAction::Reauthenticate {
                provider: matches
                    .get_one::<String>("provider")
                    .expect("provider is required")
                    .clone(),
                device: matches.get_flag("device"),
                api_key: matches.get_one::<String>("api-key").cloned(),
            },
            Some(("logout", matches)) => SetupAction::Logout {
                provider: matches
                    .get_one::<String>("provider")
                    .expect("provider is required")
                    .clone(),
            },
            Some((action, _)) => anyhow::bail!("unsupported setup action: {action}"),
        })
    }

    fn open_setup(&self, provider: Option<String>, reauthenticate: bool) -> ToolExecutionResult {
        let Some(ui) = &self.ui else {
            return ToolExecutionResult::tool_error(
                "setup requires an interactive attached session; run `yolop` without --prompt for the setup screen, or `yolop setup login <provider>` for headless login",
            );
        };
        ui.send(UiCommand::OpenSetup {
            provider,
            reauthenticate,
        });
        ToolExecutionResult::Success(json!({ "message": "setup opened" }))
    }

    fn detached_settings(&self) -> Result<&SettingsStore, ToolExecutionResult> {
        self.settings.as_deref().ok_or_else(|| {
            ToolExecutionResult::tool_error(
                "setup status is unavailable: settings store is not configured",
            )
        })
    }

    /// Terminal-native status for headless `yolop setup status`. Mirrors the
    /// attached `SetupController::status_result` shape but reports the saved
    /// default as the current provider: there is no live session here.
    fn detached_status(&self) -> ToolExecutionResult {
        let settings = match self.detached_settings() {
            Ok(settings) => settings,
            Err(err) => return err,
        };
        let snapshot = settings.snapshot();
        let saved = snapshot
            .default_provider
            .clone()
            .unwrap_or_else(|| "<unset>".to_string());
        let model = snapshot
            .default_models
            .get(&saved)
            .cloned()
            .unwrap_or_else(|| "<default>".to_string());
        let mut lines = vec![
            format!("provider={saved} saved={saved} model={model}"),
            format!(
                "attribution={} approval={}",
                on_off(snapshot.attribution),
                snapshot.approval_mode
            ),
        ];
        for provider in SETUP_PROVIDERS {
            let stored = if *provider == "codex" {
                snapshot.has_codex_auth()
            } else {
                snapshot.tokens.contains_key(*provider)
            };
            lines.push(format!(
                "{provider}: stored={} env={}",
                on_off(stored),
                on_off(detached_env_present(provider))
            ));
        }
        ToolExecutionResult::Success(json!({ "message": lines.join("\n") }))
    }

    pub(crate) async fn terminal_login(&self, provider: Option<String>) -> anyhow::Result<()> {
        let providers: Vec<_> = SETUP_PROVIDERS
            .iter()
            .copied()
            .filter(|p| !matches!(*p, "local" | "custom" | "ollama"))
            .collect();
        let name = match provider {
            Some(name) => name,
            None => {
                println!("Connect a provider");
                for (index, provider) in providers.iter().enumerate() {
                    println!("  {}. {provider}", index + 1);
                }
                let input = prompt_for_value("login", "Provider name or number")
                    .map_err(anyhow::Error::msg)?;
                input
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| providers.get(i))
                    .map(|p| p.to_string())
                    .unwrap_or(input)
            }
        };
        let name = name.trim().to_lowercase();
        anyhow::ensure!(
            providers.contains(&name.as_str()),
            "Choose a login provider from {}",
            providers.join(", ")
        );
        let response = ControlResponse::from_tool_result(
            self.detached_login(&name, name == "codex", None).await,
        );
        let message = self.render_control(&Value::Null, &response);
        anyhow::ensure!(response.ok, "{message}");
        println!("{message}");
        Ok(())
    }

    /// Terminal-native login for headless `yolop setup login <provider>`.
    /// Browser and device OAuth flows print to stdout and block there instead
    /// of opening the setup overlay.
    async fn detached_login(
        &self,
        provider_raw: &str,
        device: bool,
        api_key: Option<String>,
    ) -> ToolExecutionResult {
        let settings = match self.detached_settings() {
            Ok(settings) => settings,
            Err(err) => return err,
        };
        let normalized = provider_raw.trim().to_lowercase();
        let Some(provider) = Provider::from_name(&normalized) else {
            return ToolExecutionResult::tool_error(format!(
                "unknown provider '{provider_raw}'. Supported providers: {}",
                SETUP_PROVIDERS.join(", ")
            ));
        };
        let name = provider.as_str();
        match provider {
            Provider::Codex => {
                if let Some(key) = api_key {
                    let key = key.trim().to_string();
                    if key.is_empty() {
                        return ToolExecutionResult::tool_error("no API key entered for codex");
                    }
                    let auth = codex::auth_from_access_token(key);
                    if let Err(err) = settings.set_codex_auth(auth) {
                        return ToolExecutionResult::tool_error(format!(
                            "failed to save Codex credentials: {err}"
                        ));
                    }
                } else if device {
                    let client_id = match codex::device_sign_in_client_id(&settings.snapshot()) {
                        Ok(client_id) => client_id,
                        Err(err) => return ToolExecutionResult::tool_error(format!("{err:#}")),
                    };
                    let pending = match codex::start_device_login(&client_id).await {
                        Ok(pending) => pending,
                        Err(err) => {
                            return ToolExecutionResult::tool_error(format!(
                                "failed to start Codex device login: {err}"
                            ));
                        }
                    };
                    println!(
                        "Open {} and enter code {}",
                        pending.verification_uri, pending.user_code
                    );
                    let auth = match codex::complete_device_login(pending).await {
                        Ok(auth) => auth,
                        Err(err) => {
                            return ToolExecutionResult::tool_error(format!(
                                "Codex device login failed: {err}"
                            ));
                        }
                    };
                    if let Err(err) = settings.set_codex_auth(auth) {
                        return ToolExecutionResult::tool_error(format!(
                            "failed to save Codex credentials: {err}"
                        ));
                    }
                } else {
                    println!("Opening browser for ChatGPT sign-in...");
                    let auth = match codex::sign_in_with_browser(settings).await {
                        Ok(auth) => auth,
                        Err(err) => {
                            return ToolExecutionResult::tool_error(format!(
                                "Codex browser login failed: {err}. Retry with `yolop setup login codex --device`."
                            ));
                        }
                    };
                    if let Err(err) = settings.set_codex_auth(auth) {
                        return ToolExecutionResult::tool_error(format!(
                            "failed to save Codex credentials: {err}"
                        ));
                    }
                }
                if let Err(err) = settings.set_default_provider(Some(name.to_string())) {
                    return ToolExecutionResult::tool_error(format!(
                        "Codex login succeeded but saving the default provider failed: {err}"
                    ));
                }
                ToolExecutionResult::Success(
                    json!({ "message": "logged in to codex; default provider is now codex" }),
                )
            }
            Provider::OpenAi
            | Provider::Anthropic
            | Provider::Meta
            | Provider::Google
            | Provider::Mistral
            | Provider::Fireworks
            | Provider::Vercel
            | Provider::Cloudflare
            | Provider::Mai => {
                // A passed --api-key stays non-interactive; otherwise the key
                // itself was just prompted for.
                let interactive = api_key.is_none();
                let key = match api_key {
                    Some(key) => {
                        let key = key.trim().to_string();
                        if key.is_empty() {
                            return ToolExecutionResult::tool_error(format!(
                                "no API key entered for {name}"
                            ));
                        }
                        key
                    }
                    None => match prompt_for_api_key(name) {
                        Ok(key) => key,
                        Err(err) => return ToolExecutionResult::tool_error(err),
                    },
                };
                if let Err(err) = settings.set_token(name.to_string(), key) {
                    return ToolExecutionResult::tool_error(format!(
                        "failed to save {name} API key: {err}"
                    ));
                }
                // Cloudflare also needs the account ID and MAI the endpoint:
                // collect and store them alongside the key when this login is
                // already interactive (a passed --api-key stays non-interactive
                // and reads both from the environment instead).
                if interactive {
                    let snapshot = settings.snapshot();
                    if name == "cloudflare"
                        && std::env::var("CLOUDFLARE_ACCOUNT_ID")
                            .ok()
                            .filter(|v| !v.trim().is_empty())
                            .is_none()
                        && snapshot.base_url_for("cloudflare").is_none()
                    {
                        match prompt_for_value(name, "Cloudflare account ID") {
                            Ok(account) => {
                                let url = format!(
                                    "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
                                    account.trim()
                                );
                                if let Err(err) = settings.set_base_url(name.to_string(), url) {
                                    return ToolExecutionResult::tool_error(format!(
                                        "failed to save {name} endpoint: {err}"
                                    ));
                                }
                            }
                            Err(err) => return ToolExecutionResult::tool_error(err),
                        }
                    }
                    if name == "mai"
                        && std::env::var("AZURE_AI_ENDPOINT")
                            .ok()
                            .filter(|v| !v.trim().is_empty())
                            .is_none()
                        && snapshot.base_url_for("mai").is_none()
                    {
                        match prompt_for_value(name, "Azure AI endpoint URL") {
                            Ok(endpoint) => {
                                if !endpoint.starts_with("http") {
                                    return ToolExecutionResult::tool_error(
                                        "endpoint URL must start with http".to_string(),
                                    );
                                }
                                if let Err(err) = settings.set_base_url(name.to_string(), endpoint)
                                {
                                    return ToolExecutionResult::tool_error(format!(
                                        "failed to save {name} endpoint: {err}"
                                    ));
                                }
                            }
                            Err(err) => return ToolExecutionResult::tool_error(err),
                        }
                    }
                }
                if let Err(err) = settings.set_default_provider(Some(name.to_string())) {
                    return ToolExecutionResult::tool_error(format!(
                        "{name} key saved but setting the default provider failed: {err}"
                    ));
                }
                ToolExecutionResult::Success(json!({ "message": format!(
                    "saved {name} API key; default provider is now {name}"
                ) }))
            }
            Provider::OpenRouter => {
                if let Some(key) = api_key {
                    let key = key.trim().to_string();
                    if key.is_empty() {
                        return ToolExecutionResult::tool_error(
                            "no API key entered for openrouter",
                        );
                    }
                    if let Err(err) = settings.set_token(name.to_string(), key) {
                        return ToolExecutionResult::tool_error(format!(
                            "failed to save openrouter API key: {err}"
                        ));
                    }
                } else {
                    println!("Opening browser for OpenRouter login...");
                    let api_key = match openrouter::login_with_browser().await {
                        Ok(api_key) => api_key,
                        Err(err) => {
                            return ToolExecutionResult::tool_error(format!(
                                "OpenRouter browser login failed: {err}. Retry with `yolop setup login openrouter --api-key <key>`."
                            ));
                        }
                    };
                    if let Err(err) = settings.set_token(name.to_string(), api_key) {
                        return ToolExecutionResult::tool_error(format!(
                            "failed to save openrouter API key: {err}"
                        ));
                    }
                }
                if let Err(err) = settings.set_default_provider(Some(name.to_string())) {
                    return ToolExecutionResult::tool_error(format!(
                        "openrouter login succeeded but setting the default provider failed: {err}"
                    ));
                }
                ToolExecutionResult::Success(
                    json!({ "message": "logged in to openrouter; default provider is now openrouter" }),
                )
            }
            Provider::Ollama | Provider::Local | Provider::Custom | Provider::Sim => {
                ToolExecutionResult::Success(json!({ "message": format!(
                    "provider '{name}' needs no login; it is ready to use"
                ) }))
            }
        }
    }

    /// Name of the token env var keeping `provider` signed in, if any.
    fn logout_env_name(provider: &str) -> Option<String> {
        let runtime_provider = crate::runtime::Provider::from_name(provider)?;
        runtime_provider
            .presence_env_vars()
            .iter()
            .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
            .map(|name| name.to_string())
    }

    /// Clear one provider's saved credential without the TUI picker.
    /// Codex clears its OAuth file, the custom endpoint clears its base URL
    /// plus token, every other keyed provider clears its saved token. A set
    /// env var keeps the provider connected after the saved credential is
    /// gone, so the message names it instead of claiming a logout the status
    /// row would contradict. Logging out also drops the default provider when
    /// it points at the provider being cleared.
    async fn detached_logout(&self, provider: &str) -> ToolExecutionResult {
        let settings = match self.detached_settings() {
            Ok(settings) => settings,
            Err(error) => return error,
        };
        match Self::logout(settings, provider).await {
            Ok(message) => ToolExecutionResult::Success(json!({"message":message})),
            Err(message) => ToolExecutionResult::tool_error(message),
        }
    }

    pub(crate) async fn logout(settings: &SettingsStore, provider: &str) -> Result<String, String> {
        let provider = Provider::from_name(provider)
            .ok_or_else(|| {
                format!("unknown provider '{provider}'; run `yolop setup status` to list providers")
            })?
            .as_str();
        if matches!(provider, "llmsim" | "ollama" | "local") {
            return Ok("setup: needs no login, nothing to clear".into());
        }
        let failure = |err: anyhow::Error| format!("setup: logout failed: {err}");
        let cleared = match provider {
            "codex" => crate::auth::siwc::clear_login(settings)
                .await
                .map_err(failure)?,
            "custom" => {
                let token = settings.clear_token(provider).map_err(failure)?;
                settings.clear_base_url(provider).map_err(failure)? || token
            }
            _ => settings.clear_token(provider).map_err(failure)?,
        };
        if cleared {
            Self::reset_default_provider(settings, provider);
        }
        let (label, item) = match provider {
            "codex" => ("Codex", "login"),
            "custom" => ("custom", "endpoint"),
            _ => (provider, "saved key"),
        };
        let message = match (cleared, Self::logout_env_name(provider)) {
            (true, Some(env)) => format!(
                "logged out of {label} (cleared {item}) · still signed in via {env} (unset it to fully sign out)"
            ),
            (true, None) => format!("logged out of {label} (cleared {item})"),
            (false, Some(env)) => format!(
                "{label} is signed in via {env} (no saved key to clear, unset it to sign out)"
            ),
            (false, None) => format!("{label} is not logged in"),
        };
        Ok(format!("setup: {message}"))
    }

    /// Drop the default provider when logout cleared the provider it points at.
    fn reset_default_provider(settings: &crate::config::SettingsStore, provider: &str) {
        if settings.snapshot().default_provider.as_deref() == Some(provider) {
            let _ = settings.set_default_provider(None);
        }
    }
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// Env-var side of the detached status rows. Same mapping as
/// `model_discovery::provider_env_present`, duplicated so the headless setup
/// path does not depend on the TUI overlay.
fn detached_env_present(provider: &str) -> bool {
    let names: &[&str] = match provider {
        "openai" => &["OPENAI_API_KEY"],
        "codex" => &["CODEX_ACCESS_TOKEN"],
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "meta" => &["MODEL_API_KEY"],
        "google" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "fireworks" => &["FIREWORKS_API_KEY"],
        "vercel" => &["AI_GATEWAY_API_KEY"],
        "cloudflare" => &["CLOUDFLARE_API_TOKEN"],
        "mai" => &["AZURE_AI_API_KEY"],
        "ollama" => &["OLLAMA_BASE_URL", "OLLAMA_API_KEY"],
        "custom" => &["CUSTOM_API_KEY"],
        _ => &[],
    };
    names.iter().any(|name| {
        std::env::var(name)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    })
}

fn prompt_for_value(provider: &str, label: &str) -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "no {label} provided for {provider}; run interactively to enter it"
        ));
    }
    eprint!("{label} for {provider}: ");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|err| format!("failed to read {label}: {err}"))?;
    let value = input.trim().to_string();
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    Ok(value)
}

fn read_hidden_key(provider: &str) -> std::io::Result<String> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
            println!();
        }
    }
    enable_raw_mode()?;
    let _restore = Restore;
    // Disable echo before announcing that the prompt is ready.
    print!("Enter API key for {provider}: ");
    std::io::stdout().flush()?;
    let mut input = String::new();
    loop {
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        match key.code {
            KeyCode::Enter => return Ok(input),
            KeyCode::Esc => break,
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) if !c.is_control() => input.push(c),
            _ => {}
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "login cancelled",
    ))
}

fn prompt_for_api_key(provider: &str) -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "no API key provided for {provider}; pass --api-key <key> or run interactively"
        ));
    }
    let input = read_hidden_key(provider)
        .map_err(|err| format!("failed to read {provider} API key: {err}"))?;
    let trimmed = input.trim().to_string();
    if trimmed.is_empty() {
        return Err(format!("no API key entered for {provider}"));
    }
    Ok(trimmed)
}

#[async_trait]
impl CliCapability for SetupCliCapability {
    fn cli_command(&self) -> Command {
        Self::command()
    }

    fn control_request_from_cli(&self, matches: &ArgMatches) -> anyhow::Result<ControlRequest> {
        Ok(ControlRequest::new(
            SETUP_CONTROL_ROUTE,
            serde_json::to_value(Self::action(matches)?)?,
        )?)
    }

    async fn execute_cli(&self, request: &ControlRequest) -> anyhow::Result<()> {
        let response =
            ControlResponse::from_tool_result(self.execute_control(&request.action).await);
        let rendered = self.render_control(&request.action, &response);
        if response.ok {
            println!("{rendered}");
            Ok(())
        } else {
            anyhow::bail!(rendered)
        }
    }
}

#[async_trait]
impl Capability for SetupCliCapability {
    fn id(&self) -> &str {
        SETUP_CONTROL_ROUTE
    }

    fn name(&self) -> &str {
        "Setup"
    }

    fn description(&self) -> &str {
        "Provider setup and authentication."
    }

    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }
}

#[async_trait]
impl ControlCapability for SetupCliCapability {
    fn control_route(&self) -> ControlRoute {
        ControlRoute {
            resource: SETUP_CONTROL_ROUTE,
            cli_subcommand: SETUP_CONTROL_ROUTE,
            summary: "provider setup and authentication",
        }
    }

    async fn execute_control(&self, action: &Value) -> ToolExecutionResult {
        let action = match serde_json::from_value::<SetupAction>(action.clone()) {
            Ok(action) => action,
            Err(error) => return ToolExecutionResult::tool_error(error.to_string()),
        };
        match action {
            SetupAction::Web => {
                let Some(settings) = &self.settings else {
                    return ToolExecutionResult::tool_error(
                        "Use /setup ui in the running session.",
                    );
                };
                let page = crate::editor::acp::setup_page::SetupPageService::new(settings.clone());
                match page.url().await {
                    Ok(url) => {
                        eprintln!("Open local setup: {url}");
                        let _ = crate::auth::oauth_flow::open_browser(&url);
                    }
                    Err(err) => return ToolExecutionResult::tool_error(err.to_string()),
                }
                match page.wait_closed().await {
                    Ok(message) => ToolExecutionResult::Success(json!({"message":message})),
                    Err(err) => ToolExecutionResult::tool_error(err.to_string()),
                }
            }
            SetupAction::Guided => {
                if self.ui.is_some() {
                    self.open_setup(None, false)
                } else {
                    let status = self.detached_status();
                    match status {
                        ToolExecutionResult::Success(value) => {
                            let message = value
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            ToolExecutionResult::Success(json!({ "message": format!(
                                "{message}\n\nOpen settings with `yolop setup ui` or run `yolop setup login <provider>` to authenticate."
                            ) }))
                        }
                        other => other,
                    }
                }
            }
            SetupAction::Status => {
                if let Some(controller) = &self.controller {
                    let result = controller.status_result();
                    return ToolExecutionResult::Success(json!({ "message": result.message }));
                }
                self.detached_status()
            }
            SetupAction::Login {
                provider,
                device,
                api_key,
            } => {
                if self.ui.is_some() {
                    self.open_setup(Some(provider), false)
                } else {
                    self.detached_login(&provider, device, api_key).await
                }
            }
            SetupAction::Reauthenticate {
                provider,
                device,
                api_key,
            } => {
                if self.ui.is_some() {
                    self.open_setup(Some(provider), true)
                } else {
                    self.detached_login(&provider, device, api_key).await
                }
            }
            SetupAction::Logout { provider } => self.detached_logout(&provider).await,
        }
    }

    fn render_control(&self, _action: &Value, response: &ControlResponse) -> String {
        response
            .value
            .as_ref()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| response.render_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingUi {
        commands: Mutex<Vec<UiCommand>>,
    }

    impl HostUi for RecordingUi {
        fn send(&self, command: UiCommand) {
            self.commands.lock().expect("commands lock").push(command);
        }

        fn request(&self, command: UiCommand) -> tokio::sync::oneshot::Receiver<Vec<String>> {
            self.send(command);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(Vec::new());
            rx
        }
    }
    fn parse(args: &[&str]) -> SetupAction {
        let matches = SetupCliCapability::command()
            .try_get_matches_from(args)
            .unwrap();
        SetupCliCapability::action(&matches).unwrap()
    }

    #[test]
    fn bare_setup_opens_guided_setup_and_status_reports_status() {
        assert_eq!(parse(&["setup"]), SetupAction::Guided);
        assert_eq!(parse(&["setup", "ui"]), SetupAction::Web);
        assert_eq!(parse(&["setup", "status"]), SetupAction::Status);
    }

    #[test]
    fn login_and_reauthenticate_capture_provider() {
        assert_eq!(
            parse(&["setup", "login", "codex"]),
            SetupAction::Login {
                provider: "codex".to_string(),
                device: false,
                api_key: None,
            }
        );
        assert_eq!(
            parse(&["setup", "reauthenticate", "codex"]),
            SetupAction::Reauthenticate {
                provider: "codex".to_string(),
                device: false,
                api_key: None,
            }
        );
        assert_eq!(
            parse(&["setup", "login", "codex", "--device"]),
            SetupAction::Login {
                provider: "codex".to_string(),
                device: true,
                api_key: None,
            }
        );
    }

    #[test]
    fn login_requires_provider() {
        assert!(
            SetupCliCapability::command()
                .try_get_matches_from(["setup", "login"])
                .is_err()
        );
    }

    #[tokio::test]
    async fn guided_and_provider_actions_reuse_setup_ui() {
        let ui = Arc::new(RecordingUi::default());
        let capability = SetupCliCapability {
            settings: None,
            controller: None,
            ui: Some(ui.clone()),
        };

        let guided = capability
            .execute_control(&serde_json::to_value(SetupAction::Guided).unwrap())
            .await;
        let login = capability
            .execute_control(
                &serde_json::to_value(SetupAction::Login {
                    provider: "openai".to_owned(),
                    device: false,
                    api_key: None,
                })
                .unwrap(),
            )
            .await;
        let reauthenticate = capability
            .execute_control(
                &serde_json::to_value(SetupAction::Reauthenticate {
                    provider: "anthropic".to_owned(),
                    device: false,
                    api_key: None,
                })
                .unwrap(),
            )
            .await;

        assert!(matches!(guided, ToolExecutionResult::Success(_)));
        assert!(matches!(login, ToolExecutionResult::Success(_)));
        assert!(matches!(reauthenticate, ToolExecutionResult::Success(_)));
        let commands = ui.commands.lock().expect("commands lock");
        assert!(matches!(
            commands[0],
            UiCommand::OpenSetup {
                provider: None,
                reauthenticate: false
            }
        ));
        assert!(matches!(
            &commands[1],
            UiCommand::OpenSetup { provider: Some(provider), reauthenticate: false } if provider == "openai"
        ));
        assert!(matches!(
            &commands[2],
            UiCommand::OpenSetup { provider: Some(provider), reauthenticate: true } if provider == "anthropic"
        ));
    }

    fn test_settings() -> Arc<SettingsStore> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::mem::forget(dir);
        Arc::new(SettingsStore::open(path))
    }

    #[tokio::test]
    async fn detached_status_reports_saved_default() {
        let settings = test_settings();
        settings
            .set_default_provider(Some("openai".to_string()))
            .expect("default provider");
        settings
            .set_token("openai".to_string(), "sk-test".to_string())
            .expect("token");
        let result = SetupCliCapability::detached(settings)
            .execute_control(&serde_json::to_value(SetupAction::Status).unwrap())
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected status success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(message.contains("provider=openai"), "message: {message}");
        assert!(message.contains("openai: stored=on"), "message: {message}");
    }

    #[tokio::test]
    async fn detached_guided_shows_status_with_hint() {
        let result = SetupCliCapability::detached(test_settings())
            .execute_control(&serde_json::to_value(SetupAction::Guided).unwrap())
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected guided status success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("yolop setup login <provider>"),
            "message: {message}"
        );
    }

    #[tokio::test]
    async fn detached_login_rejects_unknown_provider() {
        let result = SetupCliCapability::detached(test_settings())
            .execute_control(
                &serde_json::to_value(SetupAction::Login {
                    provider: "nope".to_string(),
                    device: false,
                    api_key: None,
                })
                .unwrap(),
            )
            .await;
        assert!(matches!(result, ToolExecutionResult::ToolError { .. }));
    }

    #[tokio::test]
    async fn detached_token_login_saves_without_prompt() {
        let settings = test_settings();
        let result = SetupCliCapability::detached(settings.clone())
            .execute_control(
                &serde_json::to_value(SetupAction::Login {
                    provider: "openai".to_string(),
                    device: false,
                    api_key: Some("sk-headless".to_string()),
                })
                .unwrap(),
            )
            .await;
        assert!(matches!(result, ToolExecutionResult::Success(_)));
        let snapshot = settings.snapshot();
        assert_eq!(snapshot.default_provider.as_deref(), Some("openai"));
        assert!(snapshot.tokens.contains_key("openai"));
    }

    #[tokio::test]
    async fn detached_local_provider_needs_no_login() {
        let result = SetupCliCapability::detached(test_settings())
            .execute_control(
                &serde_json::to_value(SetupAction::Login {
                    provider: "llmsim".to_string(),
                    device: false,
                    api_key: None,
                })
                .unwrap(),
            )
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected no-login success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(message.contains("needs no login"), "message: {message}");
    }

    #[tokio::test]
    async fn setup_logout_action_captures_provider() {
        let action = parse(&["setup", "logout", "codex"]);
        assert!(
            matches!(action, SetupAction::Logout { provider } if provider == "codex"),
            "logout must capture the provider"
        );
    }

    #[tokio::test]
    async fn detached_logout_clears_saved_token_and_default() {
        let settings = test_settings();
        settings
            .set_token("openrouter".to_string(), "sk-test".to_string())
            .expect("save token");
        settings
            .set_default_provider(Some("openrouter".to_string()))
            .expect("set default");
        let result = SetupCliCapability::detached(settings.clone())
            .execute_control(
                &serde_json::to_value(SetupAction::Logout {
                    provider: "openrouter".to_string(),
                })
                .unwrap(),
            )
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected logout success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(message.contains("logged out"), "message: {message}");
        assert!(
            !settings.snapshot().has_token("openrouter"),
            "saved key should be gone after logout"
        );
        assert!(
            settings.snapshot().default_provider.is_none(),
            "default must not point at the logged-out provider"
        );
    }

    #[tokio::test]
    async fn detached_logout_reports_env_after_clearing_saved_key() {
        let previous = std::env::var_os("OPENROUTER_API_KEY");
        unsafe { std::env::set_var("OPENROUTER_API_KEY", "sk-env") };
        let settings = test_settings();
        settings
            .set_token("openrouter".to_string(), "sk-saved".to_string())
            .expect("save token");
        let result = SetupCliCapability::detached(settings.clone())
            .execute_control(
                &serde_json::to_value(SetupAction::Logout {
                    provider: "openrouter".to_string(),
                })
                .unwrap(),
            )
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected logout success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            message.contains("still signed in via OPENROUTER_API_KEY"),
            "logout must warn that the env var keeps the provider signed in: {message}"
        );
        assert!(
            !settings.snapshot().has_token("openrouter"),
            "saved key should be gone after logout"
        );
        if let Some(value) = previous {
            unsafe { std::env::set_var("OPENROUTER_API_KEY", value) };
        } else {
            unsafe { std::env::remove_var("OPENROUTER_API_KEY") };
        }
    }

    #[test]
    fn custom_logout_warns_about_an_inherited_endpoint() {
        let _guard = crate::testing::test_env::lock();
        let old = std::env::var_os("CUSTOM_BASE_URL");
        unsafe {
            std::env::set_var("CUSTOM_BASE_URL", "https://fixture.test/v1");
        }
        let name = SetupCliCapability::logout_env_name("custom");
        unsafe {
            match old {
                Some(value) => std::env::set_var("CUSTOM_BASE_URL", value),
                None => std::env::remove_var("CUSTOM_BASE_URL"),
            }
        }
        assert_eq!(name.as_deref(), Some("CUSTOM_BASE_URL"));
    }

    #[tokio::test]
    async fn detached_logout_clears_custom_endpoint() {
        let settings = test_settings();
        settings
            .set_token("custom".to_string(), "sk-test".to_string())
            .expect("save token");
        settings
            .set_base_url("custom".to_string(), "https://example.test/v1".to_string())
            .expect("save base url");
        let result = SetupCliCapability::detached(settings.clone())
            .execute_control(
                &serde_json::to_value(SetupAction::Logout {
                    provider: "custom".to_string(),
                })
                .unwrap(),
            )
            .await;
        let ToolExecutionResult::Success(value) = result else {
            panic!("expected logout success");
        };
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(message.contains("logged out"), "message: {message}");
        let snapshot = settings.snapshot();
        assert!(
            !snapshot.has_token("custom"),
            "saved custom key should be gone after logout"
        );
        assert!(
            crate::runtime::custom_base_url(&snapshot).is_none(),
            "custom base URL should be gone after logout"
        );
    }

    #[tokio::test]
    async fn detached_logout_rejects_unknown_provider() {
        let result = SetupCliCapability::detached(test_settings())
            .execute_control(
                &serde_json::to_value(SetupAction::Logout {
                    provider: "nope".to_string(),
                })
                .unwrap(),
            )
            .await;
        assert!(
            matches!(result, ToolExecutionResult::ToolError { .. }),
            "unknown provider should fail"
        );
        assert!(
            format!("{result:?}").contains("unknown provider"),
            "error should name the problem: {result:?}"
        );
    }
}
