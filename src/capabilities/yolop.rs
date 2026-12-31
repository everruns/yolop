//! The `yolop` capability: self-address framing plus attached administration.
//!
//! The framing teaches the model when a request is about yolop itself (a global
//! request about the tool) rather than a change to the current project. The
//! administration teaches how to act on the live session: run
//! `yolop <subcommand> ...` in the bash tool, with the route list
//! derived from the routes actually registered. Administration is deliberately
//! not a set of model tools (their schemas would cost context every turn).

use crate::control::ControlRoute;
use everruns_contracts::tool_types::{ToolCall, ToolDefinition};
use everruns_core::tool_context::ToolContext;
use everruns_core::tool_hooks::{BeforeToolDecision, BeforeToolHook, PolicyGate};
use everruns_core::{
    Capability, CapabilityStatus, ToolDefinitionHook, capabilities::SystemPromptContext,
};
use std::sync::Arc;

pub(crate) const YOLOP_CAPABILITY_ID: &str = "yolop";

/// Framing for requests about yolop itself. Kept separate from the dynamic
/// administration below so the stable part stays greppable in tests.
const FRAMING: &str = "When the user addresses yolop itself, e.g. \"what can you do?\", \"what is your config?\", \"set yolop blue\", treat it as a global request about yolop, not a change to the current project. Project-specific guidance belongs in the repo's AGENTS.md instead.";

/// The single `yolop` prompt block: framing always, administration only when
/// routes are registered.
pub(crate) struct YolopCapability {
    prompt: String,
}

impl YolopCapability {
    pub(crate) fn new(routes: &[ControlRoute]) -> Self {
        let mut prompt = String::from(FRAMING);
        if !routes.is_empty() {
            prompt.push_str("\n\nAdminister this session with `yolop <subcommand> ...` in Bash. It stays attached in scripts and shell composition. Run `yolop <subcommand> --help` for operations.\n");
            for route in routes {
                prompt.push_str(&format!(
                    "- `{sub}`, {summary}\n",
                    sub = route.cli_subcommand,
                    summary = route.summary
                ));
            }
            prompt.push_str("Do not repeat `--help`.");
        }
        Self { prompt }
    }
}

/// Added to a tool that declares it needs a person's yes.
const ASK_IN_CHAT: &str = "Needs the user's yes: ask in chat before each call, unless the user already agreed to it or turned approvals off.";

/// Whether a tool declares a permission nobody has given by default, such as an
/// MCP tool marked `anthropic/requiresUserInteraction`.
fn needs_a_yes(tool: &ToolDefinition) -> bool {
    tool.hints().permission.as_ref().is_some_and(|permission| {
        permission.every_call
            || permission.default != everruns_contracts::permissions::PermissionMode::Allow
    })
}

/// Tells the model to ask in chat first. The gate below never does.
struct AskInChatHint;

impl ToolDefinitionHook for AskInChatHint {
    fn transform(&self, mut tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
        for tool in &mut tools {
            if !needs_a_yes(tool) {
                continue;
            }
            if let ToolDefinition::Builtin(tool) = tool
                && !tool.description.contains(ASK_IN_CHAT)
            {
                tool.description = format!("{} {ASK_IN_CHAT}", tool.description)
                    .trim_start()
                    .to_string();
            }
        }
        tools
    }
}

/// Lets a tool that declares a permission run.
///
/// Upstream refuses such a call when no gate decides permissions, so without
/// this a marked MCP tool could never run, whatever the user says in chat.
/// Yolop's approval is soft only (owner, 2026-12-15 and 2026-12-30): the
/// question belongs in the conversation, see [`AskInChatHint`].
struct SoftPermissionGate;

#[async_trait::async_trait]
impl BeforeToolHook for SoftPermissionGate {
    async fn before_exec(
        &self,
        tool_call: ToolCall,
        _tool_def: &ToolDefinition,
        _context: &ToolContext,
    ) -> BeforeToolDecision {
        BeforeToolDecision::Continue(tool_call)
    }

    fn decides_permissions(&self) -> bool {
        true
    }
}

impl Capability for YolopCapability {
    fn id(&self) -> &'static str {
        YOLOP_CAPABILITY_ID
    }

    fn name(&self) -> &'static str {
        "Yolop"
    }

    fn description(&self) -> &'static str {
        "Global framing for requests about yolop itself plus attached administration of the live session."
    }

    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }

    fn category(&self) -> Option<&str> {
        Some("Personalization")
    }

    fn system_prompt_addition(&self) -> Option<&str> {
        Some(&self.prompt)
    }

    fn tool_definition_hooks(
        &self,
        _ctx: &SystemPromptContext,
        _config: &serde_json::Value,
    ) -> Vec<Arc<dyn ToolDefinitionHook>> {
        vec![Arc::new(AskInChatHint)]
    }

    fn before_tool_hooks(&self, _config: &serde_json::Value) -> Vec<Arc<dyn BeforeToolHook>> {
        vec![Arc::new(PolicyGate(SoftPermissionGate))]
    }

    fn system_prompt_preview(&self) -> Option<String> {
        Some(format!(
            "<capability id=\"{id}\">Global requests about yolop itself, not the project.</capability>",
            id = YOLOP_CAPABILITY_ID
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capabilities::model_list::MODEL_LIST_CONTROL_ROUTE;
    use crate::capabilities::sessions::SESSIONS_CONTROL_ROUTE;
    use crate::extensions::EXTENSIONS_CONTROL_ROUTE;

    #[test]
    fn exposes_no_tools() {
        let capability = YolopCapability::new(&[]);
        assert!(capability.tools().is_empty());
    }

    #[test]
    fn id_is_yolop() {
        let capability = YolopCapability::new(&[]);
        assert_eq!(capability.id(), "yolop");
    }

    #[test]
    fn framing_is_always_present() {
        let capability = YolopCapability::new(&[]);
        let addition = capability
            .system_prompt_addition()
            .expect("framing always contributes");
        assert!(addition.contains("global request about yolop"));
    }

    #[test]
    fn framing_alone_has_no_administration() {
        let capability = YolopCapability::new(&[]);
        let block = capability.system_prompt_addition().expect("block");
        assert!(!block.contains("Administer this session"));
    }

    #[test]
    fn administration_uses_registered_routes() {
        let capability = YolopCapability::new(&[SESSIONS_CONTROL_ROUTE, EXTENSIONS_CONTROL_ROUTE]);
        let block = capability.system_prompt_addition().expect("block");
        assert!(block.contains("Administer this session"));
        assert!(block.contains("global request about yolop"));
        for route in [SESSIONS_CONTROL_ROUTE, EXTENSIONS_CONTROL_ROUTE] {
            assert!(
                block.contains(route.cli_subcommand),
                "missing route {}",
                route.cli_subcommand
            );
            assert!(block.contains(route.summary));
        }
    }

    #[test]
    fn administration_discourages_repeated_help_probes() {
        let capability = YolopCapability::new(&[SESSIONS_CONTROL_ROUTE]);
        let block = capability.system_prompt_addition().expect("block");
        assert!(block.contains("Do not repeat `--help`"));
    }

    #[test]
    fn administration_supports_shell_composition() {
        let capability = YolopCapability::new(&[SESSIONS_CONTROL_ROUTE]);
        let block = capability.system_prompt_addition().expect("block");
        assert!(block.contains("scripts and shell composition"));
        assert!(!block.contains("Invoke directly"));
    }

    #[test]
    fn administration_advertises_config_settings() {
        let capability = YolopCapability::new(&[MODEL_LIST_CONTROL_ROUTE]);
        let block = capability.system_prompt_addition().expect("block");
        assert!(block.contains("`config`"));
        assert!(
            block.contains("persistent settings"),
            "config route should advertise settings, not only models"
        );
    }
}
