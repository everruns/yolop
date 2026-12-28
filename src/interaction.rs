//! Shared recovery decisions for live turns and history. The engine owns
//! delivery and completion. Each client exposes only actions it can perform.
use everruns_contracts::user_facing_error::{UserFacingErrorFields, codes};
use everruns_core::events::OutputMessageCompletedData;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
    Simulated,
    Codex,
    OpenRouter,
    Configure,
}

impl Recovery {
    pub fn for_output(data: &OutputMessageCompletedData, fallback: &str) -> Option<Self> {
        (data.error_code.as_deref() == Some(codes::PROVIDER_MISCONFIGURED))
            .then(|| Self::provider(data.error_fields.as_ref(), fallback))
    }

    pub fn provider(fields: Option<&UserFacingErrorFields>, fallback: &str) -> Self {
        match fields
            .and_then(|f| f.get("provider"))
            .and_then(|v| v.as_str())
            .unwrap_or(fallback)
        {
            "llmsim" => Self::Simulated,
            "codex" | "openai-codex" => Self::Codex,
            "openrouter" => Self::OpenRouter,
            _ => Self::Configure,
        }
    }

    /// The engine can repeat the same authentication error as a turn failure.
    /// Keep richer policy, access and billing diagnostics, even on a 401/403.
    pub fn explains(self, error: &str) -> bool {
        self == Self::Simulated || error.trim_end().ends_with("Invalid provider credentials")
    }

    pub fn cli(self) -> &'static str {
        match self {
            Self::Simulated => {
                "Simulated authentication failure. Use --simulate conversation for a successful run. No setup needed."
            }
            Self::Codex => "Codex authentication failed. Run yolop setup login codex and retry.",
            Self::OpenRouter => {
                "OpenRouter authentication failed. Run yolop setup login openrouter and retry."
            }
            Self::Configure => {
                "Provider authentication failed. Check your provider credentials or run yolop setup."
            }
        }
    }

    pub fn terminal(self) -> &'static str {
        match self {
            Self::Simulated => {
                "Simulated authentication failure. Send another prompt to continue. No setup needed."
            }
            Self::Codex => {
                "Codex authentication failed. Run /provider to sign in again or /model to switch."
            }
            Self::OpenRouter => {
                "OpenRouter authentication failed. Run /provider to sign in again or /model to switch."
            }
            Self::Configure => {
                "Provider authentication failed. Check /provider or switch with /model."
            }
        }
    }

    pub fn editor(self) -> &'static str {
        match self {
            Self::Simulated => self.terminal(),
            Self::Codex => {
                "Codex authentication failed. Run `/setup` to sign in again, or choose another connected model."
            }
            Self::OpenRouter => {
                "OpenRouter authentication failed. Run `/setup` to sign in again, or choose another connected model."
            }
            Self::Configure => {
                "AI provider authentication failed. API keys cannot be entered securely over ACP. Use `/setup web` if enabled, or update the agent environment and restart."
            }
        }
    }
}

/// Both transcript details and v1 tool cards retain bounded text per stream.
pub(crate) fn shell_stream<'a>(
    result: &'a serde_json::Value,
    key: &str,
) -> Option<std::borrow::Cow<'a, str>> {
    const LIMIT: usize = 32 * 1024;
    let text = result.get(key)?.as_str()?.trim_end();
    if text.is_empty() {
        None
    } else if text.len() > LIMIT {
        Some(
            format!(
                "{}\n… Output truncated.",
                &text[..text.floor_char_boundary(LIMIT)]
            )
            .into(),
        )
    } else {
        Some(text.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_offers_an_action_available_in_each_client() {
        for (provider, login) in [
            ("openai-codex", "yolop setup login codex"),
            ("openrouter", "yolop setup login openrouter"),
            ("custom", "yolop setup"),
        ] {
            let fields = serde_json::from_value(serde_json::json!({"provider": provider})).unwrap();
            let action = Recovery::provider(Some(&fields), "llmsim");
            assert!(action.cli().contains(login));
            assert!(action.terminal().contains("/provider"));
            assert!(action.editor().contains("/setup"));
            assert!(!action.editor().contains("/provider"));
        }
        let offline = Recovery::provider(None, "llmsim");
        assert!(offline.cli().contains("--simulate conversation"));
        assert!(offline.editor().contains("Send another prompt"));
    }

    #[test]
    fn shell_details_preserve_utf8_and_bound_each_stream_independently() {
        let prefix = "a".repeat(32 * 1024 - 1);
        let result = serde_json::json!({
            "stdout": format!("{prefix}🦀more"),
            "stderr": format!("{prefix}b\n"),
            "blank": " \n"
        });
        assert_eq!(
            shell_stream(&result, "stdout").unwrap(),
            format!("{prefix}\n… Output truncated.")
        );
        assert_eq!(
            shell_stream(&result, "stderr").unwrap(),
            format!("{prefix}b")
        );
        assert!(shell_stream(&result, "blank").is_none());
        assert!(shell_stream(&result, "absent").is_none());
    }

    #[test]
    fn authentication_guidance_preserves_distinct_provider_diagnostics() {
        let recovery = Recovery::OpenRouter;
        assert!(recovery.explains("provider 'openrouter': Invalid provider credentials"));
        assert!(!recovery.explains("403 missing_attestation_types"));
        assert!(!recovery.explains("401 rejected_by_access_enforcement"));
        assert!(!recovery.explains("402 insufficient credits"));
        assert!(recovery.editor().contains("/setup"));
        assert!(recovery.terminal().contains("/provider"));
    }
}
