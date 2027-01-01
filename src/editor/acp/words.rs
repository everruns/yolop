//! Yolop's words for a turn: sign-in advice instead of raw provider errors,
//! notices of the engine's own checks, and the same tool summaries as the TUI.

use everruns::acp::host::TurnText;
use everruns_core::events::Event;
use everruns_core::{EventData, OutputMessageCompletedData, ToolCompletedData};

use crate::interaction::Recovery;
use crate::runtime::attestation::{could_be_provider_apology, is_generic_provider_apology};

pub(super) struct Words {
    provider: String,
    recovery: Option<Recovery>,
}

impl Words {
    pub fn new(provider: String) -> Self {
        Self {
            provider,
            recovery: None,
        }
    }
}

impl TurnText for Words {
    fn message_started(&mut self) {
        self.recovery = None;
    }

    /// Hold a possible provider apology. On divergence the whole prefix goes
    /// out once, then deltas stream normally.
    fn hold(&mut self, text: &str) -> bool {
        could_be_provider_apology(text) || is_generic_provider_apology(text)
    }

    fn message_completed(&mut self, message: &OutputMessageCompletedData) -> Option<String> {
        self.recovery = Recovery::for_output(message, &self.provider);
        self.recovery
            .map(Recovery::editor)
            .or_else(|| message.message.text())
            .map(str::trim)
            .filter(|text| !text.is_empty() && !is_generic_provider_apology(text))
            .map(str::to_string)
    }

    /// The engine's completion check says when it continued the turn, ran out
    /// of continuations, or could not review; its credit wait says so too.
    fn notice(&mut self, event: &Event) -> Option<String> {
        match &event.data {
            EventData::TurnCompletionChecked(data) => {
                crate::session_state::task_completion::notice(data)
            }
            EventData::TurnCreditShortfall(data) => {
                crate::runtime::credit_exhaustion::shortfall_notice(data)
            }
            _ => None,
        }
    }

    /// The actionable message is in the chat already, so the error needs no
    /// second one.
    fn explains(&self, error: &str) -> Option<String> {
        self.recovery
            .filter(|recovery| recovery.explains(error))
            .map(|recovery| recovery.editor().to_string())
    }

    fn tool_summary(&mut self, result: &ToolCompletedData) -> String {
        crate::tui::transcript::summarize_tool_result(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use everruns::acp::agent_client_protocol::v1::schema::{
        self, ContentBlock, ContentChunk, SessionUpdate, TextContent, ToolCallContent,
        ToolCallStatus,
    };
    use everruns::acp::host::Translator;
    use everruns_contracts::typed_id::{EventId, MessageId, SessionId, TurnId};
    use everruns_core::{ContentPart, EventContext, OutputMessageDeltaData, RuntimeMessage};
    use serde_json::json;

    fn translator(provider: &str) -> Translator {
        Translator::new(Box::new(Words::new(provider.into())))
    }

    fn text(text: &str) -> ContentBlock {
        ContentBlock::Text(TextContent::new(text))
    }

    fn text_chunk(chunk: &str) -> ContentChunk {
        ContentChunk::new(text(chunk))
    }

    fn event(data: EventData) -> Event {
        Event {
            id: EventId::new(),
            event_type: data.event_type().to_string(),
            ts: Utc::now(),
            session_id: SessionId::new(),
            context: EventContext::empty(),
            data,
            metadata: None,
            tags: None,
            sequence: None,
        }
    }

    #[test]
    fn streamed_apology_is_hidden_but_a_shared_prefix_is_delivered_once() {
        for (parts, expected) in [
            (
                [
                    "I encountered ",
                    "an error while processing your request.",
                    " Please try again later.",
                ],
                "",
            ),
            (
                ["I encountered ", "a build problem", "."],
                "I encountered a build problem.",
            ),
        ] {
            let mut translator = translator("");
            let message_id = MessageId::new();
            let mut accumulated = String::new();
            let mut received = String::new();
            for delta in parts {
                accumulated.push_str(delta);
                let updates = translator.on_event(&event(EventData::OutputMessageDelta(
                    OutputMessageDeltaData {
                        turn_id: TurnId::new(),
                        message_id,
                        delta: delta.into(),
                        accumulated: accumulated.clone(),
                        phase: None,
                    },
                )));
                for update in updates {
                    let json = serde_json::to_value(update).unwrap();
                    received.push_str(json["content"]["text"].as_str().unwrap());
                }
            }
            assert_eq!(received, expected);
            assert!(
                translator
                    .on_event(&event(EventData::OutputMessageCompleted(
                        OutputMessageCompletedData {
                            message: RuntimeMessage::assistant(accumulated),
                            metadata: None,
                            usage: None,
                            error_code: None,
                            error_fields: None,
                            error_disclosure: None,
                        }
                    )))
                    .is_empty()
            );
        }
    }

    #[test]
    fn streamed_failure_records_recovery_even_when_the_text_was_already_sent() {
        let mut t = translator("llmsim");
        let mut data = OutputMessageCompletedData::new(RuntimeMessage::assistant("Access denied"));
        data.error_code =
            Some(everruns_contracts::user_facing_error::codes::PROVIDER_MISCONFIGURED.into());
        let delta = OutputMessageDeltaData {
            turn_id: TurnId::new(),
            message_id: data.message.id,
            delta: "Access denied".into(),
            accumulated: "Access denied".into(),
            phase: None,
        };
        assert_eq!(
            t.on_event(&event(EventData::OutputMessageDelta(delta)))
                .len(),
            1
        );
        let completed = event(EventData::OutputMessageCompleted(data));
        assert!(t.on_event(&completed).is_empty());

        let mut replay = Translator::for_replay(Box::new(Words::new("llmsim".into())));
        assert_eq!(replay.on_event(&completed).len(), 1);

        let EventData::OutputMessageCompleted(data) = &completed.data else {
            unreachable!()
        };
        let mut words = Words::new("llmsim".into());
        words.message_completed(data);
        assert_eq!(words.recovery, Some(Recovery::Simulated));
        assert!(words.explains("Access denied").is_some());
    }

    #[test]
    fn provider_authentication_failure_points_to_acp_setup() {
        let mut t = translator("");
        let message = RuntimeMessage::assistant(
            "There is a misconfiguration with the AI provider. Please contact support.",
        );
        let message_id = message.id;
        let updates = t.on_event(&event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message,
                metadata: None,
                usage: None,
                error_code: Some(
                    everruns_contracts::user_facing_error::codes::PROVIDER_MISCONFIGURED
                        .to_string(),
                ),
                error_fields: Some(std::collections::BTreeMap::from([(
                    "provider".to_string(),
                    json!("openai-codex"),
                )])),
                error_disclosure: None,
            },
        )));

        assert_eq!(
            updates,
            vec![SessionUpdate::AgentMessageChunk(text_chunk(
                "Codex authentication failed. Run `/setup` to sign in again, or choose another connected model."
            ).message_id(schema::MessageId::new(message_id.to_string())))]
        );
    }

    #[test]
    fn api_key_authentication_failure_explains_acp_secret_boundary() {
        let fields = std::collections::BTreeMap::from([("provider".to_string(), json!("openai"))]);

        assert!(
            Recovery::provider(Some(&fields), "")
                .editor()
                .contains("cannot be entered securely over ACP")
        );
    }

    #[test]
    fn openrouter_authentication_failure_points_to_acp_setup() {
        let fields =
            std::collections::BTreeMap::from([("provider".to_string(), json!("openrouter"))]);

        assert!(
            Recovery::provider(Some(&fields), "")
                .editor()
                .contains("Run `/setup`")
        );
    }

    #[test]
    fn checkpoint_outcome_is_completed_with_its_reason_visible() {
        let mut translator = translator("");
        let message =
            "no progress checkpoint has been requested; continue with the next useful action";
        let updates = translator.on_event(&event(EventData::ToolCompleted(
            ToolCompletedData::success(
                "checkpoint".into(),
                "progress_checkpoint".into(),
                vec![ContentPart::text(
                    json!({
                        "accepted": false,
                        "status": "not_needed",
                        "message": message,
                    })
                    .to_string(),
                )],
                None,
            ),
        )));
        assert_eq!(updates.len(), 1);
        let SessionUpdate::ToolCallUpdate(update) = &updates[0] else {
            panic!("expected checkpoint completion");
        };
        assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(
            update.fields.content,
            Some(vec![ToolCallContent::Content(schema::Content::new(text(
                message
            )))])
        );
    }
}
