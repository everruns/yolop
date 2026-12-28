//! Human-readable, argument-aware narration for yolop-owned tools.
//!
//! everruns falls back to `"Ran {display_name}"` when a tool does not implement
//! [`everruns_core::tools::Tool::narrate`]. These helpers keep transcript lines
//! stable across started/completed phases and include safe argument detail.

use everruns_contracts::ToolCall;
use everruns_core::tool_narration::{ToolNarrationPhase, arg_str, labeled_phrase, truncate};
use serde_json::Value;

/// Present-tense label for started and completed; explicit failure wording.
pub fn stable_labeled(verb: &str, detail: Option<String>, phase: ToolNarrationPhase) -> String {
    let failed = format!("Could not {}", verb.to_lowercase());
    labeled_phrase(verb, verb, &failed, detail, phase)
}

/// Everruns `spawn_background` otherwise falls back to "Running Spawn Background".
pub fn narrate_spawn_background(tool_call: &ToolCall, phase: ToolNarrationPhase) -> String {
    stable_labeled(
        "Spawn background",
        spawn_background_detail(&tool_call.arguments),
        phase,
    )
}

fn spawn_background_detail(arguments: &Value) -> Option<String> {
    if let Some(title) = arg_str(arguments, &["title"]) {
        return Some(truncate(title, 48));
    }
    let tool = arg_str(arguments, &["tool"])?;
    let scheduled = arguments
        .get("schedule")
        .is_some_and(|value| !value.is_null());
    let command = arguments
        .get("args")
        .and_then(|args| arg_str(args, &["command", "commands"]))
        .map(|command| truncate(command, 40));
    match (scheduled, command) {
        (true, Some(command)) => Some(format!("schedule {tool} `{command}`")),
        (true, None) => Some(format!("schedule {tool}")),
        (false, Some(command)) => Some(format!("{tool} `{command}`")),
        (false, None) => Some(tool.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use everruns_contracts::ToolCall;
    use serde_json::json;

    #[test]
    fn stable_labeled_avoids_ran_prefix_on_completed() {
        assert_eq!(
            stable_labeled(
                "Run command",
                Some("/help".to_string()),
                ToolNarrationPhase::Completed
            ),
            "Run command: /help"
        );
    }

    #[test]
    fn spawn_background_narration_prefers_title_then_command() {
        let titled = ToolCall {
            id: "call-1".to_owned(),
            name: "spawn_background".to_owned(),
            arguments: json!({
                "tool": "bash",
                "title": "Wait for CI",
                "args": { "command": "gh pr checks --watch" }
            }),
        };
        assert_eq!(
            narrate_spawn_background(&titled, ToolNarrationPhase::Started),
            "Spawn background: Wait for CI"
        );

        let with_command = ToolCall {
            id: "call-2".to_owned(),
            name: "spawn_background".to_owned(),
            arguments: json!({
                "tool": "bash",
                "args": { "command": "gh pr checks --watch" }
            }),
        };
        assert_eq!(
            narrate_spawn_background(&with_command, ToolNarrationPhase::Completed),
            "Spawn background: bash `gh pr checks --watch`"
        );
    }
}
