//! Translation from everruns runtime events into ACP `session/update`s.
//!
//! The runtime emits a rich event stream (reasoning deltas and summaries,
//! message deltas, tool lifecycle, todo writes). ACP wants a narrower
//! vocabulary: assistant message chunks, thought chunks, tool calls,
//! tool-call updates, plans, and session metadata.
//! [`Translator`] is the pure, per-turn state machine that performs that
//! mapping. Keeping it free of I/O is what makes the wire behaviour fully
//! unit-testable without a live model.

use std::collections::HashSet;

use everruns_core::events::Event as RuntimeEvent;
use everruns_core::{ContentPart, RuntimeMessageRole};
use everruns_core::{EventData, ToolCompletedData};
use serde_json::Value;

use super::protocol::{
    self, ContentBlock, ImageContent, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus,
    SessionInfoUpdate, SessionUpdate, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};

/// The runtime's todo tool. write_todos updates are surfaced as ACP plans
/// rather than opaque tool calls so editors render them in their plan UI.
const WRITE_TODOS: &str = "write_todos";

/// Per-turn translator. Construct one per `session/prompt` so the
/// per-message streaming flag and event-dedup set reset between turns.
#[derive(Default)]
pub struct Translator {
    /// v2 already sends shell output through an agent-owned terminal.
    pub(super) terminal_updates: bool,
    pub(super) provider: String,
    pub(super) recovery: Option<crate::interaction::Recovery>,
    /// Whether the in-flight assistant message has streamed any delta. When
    /// a provider streams (Anthropic), we forward deltas and suppress the
    /// terminal full-text chunk to avoid duplication. When it does not
    /// (fixed llmsim, some OpenAI paths), we synthesise one chunk from the
    /// completed message instead.
    current_message_streamed: bool,
    /// Event ids already translated. The runtime can redeliver the same
    /// event across the live broadcast and the catch-up drain; dedup keeps
    /// the client from seeing doubles.
    seen: HashSet<String>,
    /// Tool calls already introduced to the client. Persisted history keeps
    /// completed assistant messages and tool completions, but not the
    /// transient `tool.started` events used by the live bridge.
    started_tool_calls: HashSet<String>,
    previewed_shell_calls: HashSet<String>,
    running: std::collections::BTreeMap<String, String>,
    /// Replay mode is used only for `session/load`, where ACP requires the
    /// agent to stream the historical user turns back to the client. Live
    /// `session/prompt` handling leaves this off because the client already
    /// has the prompt it just sent.
    replay_history: bool,
}

impl Translator {
    pub fn progress(&self, elapsed: u64) -> Option<String> {
        if self.running.is_empty() || self.current_message_streamed {
            return None;
        }
        let names = self
            .running
            .values()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "\n\nTurn elapsed {elapsed}s. Running tools ({}): {names}.\n\n",
            self.running.len()
        ))
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_replay(provider: String) -> Self {
        Self {
            provider,
            replay_history: true,
            ..Self::default()
        }
    }

    /// Whether this event was already translated (live and drained copies of
    /// one event arrive twice).
    pub fn has_seen(&self, event: &RuntimeEvent) -> bool {
        self.seen.contains(&event.id.to_string())
    }

    /// Translate a single runtime event into zero or more ACP updates.
    /// Returns an empty vec for events with no client-visible mapping.
    pub fn on_event(&mut self, event: &RuntimeEvent) -> Vec<SessionUpdate> {
        if !self.seen.insert(event.id.to_string()) {
            return Vec::new();
        }
        match &event.data {
            EventData::InputMessage(data) => {
                if !self.replay_history {
                    return Vec::new();
                }
                if data.message.role != RuntimeMessageRole::User
                    || data.message.is_turn_continuation()
                {
                    return Vec::new();
                }
                data.message
                    .content
                    .iter()
                    .filter_map(|part| {
                        let block = match part {
                            ContentPart::Text(text) if !text.text.is_empty() => {
                                protocol::text_block(&text.text)
                            }
                            ContentPart::Image(image) => ContentBlock::Image(ImageContent::new(
                                image.base64.clone()?,
                                image.media_type.clone()?,
                            )),
                            _ => return None,
                        };
                        Some(SessionUpdate::UserMessageChunk(
                            protocol::ContentChunk::new(block).message_id(
                                agent_client_protocol::v1::schema::MessageId::new(
                                    data.message.id.to_string(),
                                ),
                            ),
                        ))
                    })
                    .collect()
            }
            // The engine's completion check: say when it continued the turn,
            // ran out of continuations, or could not review.
            EventData::TurnCompletionChecked(data) => {
                crate::session_state::task_completion::notice(data)
                    .map(|text| {
                        vec![SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                            format!("\n\n{text}\n\n"),
                        ))]
                    })
                    .unwrap_or_default()
            }
            EventData::TurnCreditShortfall(data) => {
                crate::runtime::credit_exhaustion::shortfall_notice(data)
                    .map(|text| {
                        vec![SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                            format!("\n\n{text}\n\n"),
                        ))]
                    })
                    .unwrap_or_default()
            }
            EventData::OutputMessageStarted(_) => {
                self.recovery = None;
                self.current_message_streamed = false;
                Vec::new()
            }
            EventData::OutputMessageDelta(data) => {
                if data.delta.is_empty() {
                    return Vec::new();
                }
                // Hold only a possible apology prefix. On divergence send the
                // whole prefix once, then stream subsequent deltas normally.
                let text = if self.current_message_streamed || data.accumulated.is_empty() {
                    &data.delta
                } else {
                    if crate::runtime::attestation::could_be_provider_apology(&data.accumulated)
                        || crate::runtime::attestation::is_generic_provider_apology(
                            &data.accumulated,
                        )
                    {
                        return Vec::new();
                    }
                    &data.accumulated
                };
                self.current_message_streamed = true;
                vec![SessionUpdate::AgentMessageChunk(
                    protocol::text_chunk(text).message_id(
                        agent_client_protocol::v1::schema::MessageId::new(
                            data.message_id.to_string(),
                        ),
                    ),
                )]
            }
            EventData::OutputMessageCompleted(data) => {
                if data.message.role != RuntimeMessageRole::Agent {
                    return Vec::new();
                }
                self.recovery = crate::interaction::Recovery::for_output(data, &self.provider);
                if self.current_message_streamed {
                    return Vec::new();
                }
                let mut updates = self
                    .recovery
                    .map(|action| action.editor())
                    .or_else(|| data.message.text())
                    .map(str::trim)
                    .filter(|text| {
                        !text.is_empty()
                            && !crate::runtime::attestation::is_generic_provider_apology(text)
                    })
                    .map(|text| {
                        vec![SessionUpdate::AgentMessageChunk(
                            protocol::text_chunk(text).message_id(
                                agent_client_protocol::v1::schema::MessageId::new(
                                    data.message.id.to_string(),
                                ),
                            ),
                        )]
                    })
                    .unwrap_or_default();
                if data.message.has_tool_calls() {
                    if !self.replay_history {
                        return updates;
                    }
                    updates.extend(data.message.content.iter().filter_map(|part| {
                        match part {
                            ContentPart::ToolCall(call) if call.name == WRITE_TODOS => {
                                plan_from_value(&call.arguments)
                                    .map(|entries| SessionUpdate::Plan(Plan::new(entries)))
                            }
                            ContentPart::ToolCall(call)
                                if self.started_tool_calls.insert(call.id.clone()) =>
                            {
                                Some(SessionUpdate::ToolCall(
                                    ToolCall::new(call.id.clone(), call.name.clone())
                                        .name(call.name.clone())
                                        .kind(tool_kind(&call.name))
                                        .status(ToolCallStatus::InProgress)
                                        .raw_input(non_null(call.arguments.clone())),
                                ))
                            }
                            _ => None,
                        }
                    }));
                }
                updates
            }
            EventData::ReasonThinkingDelta(data) => {
                if data.delta.is_empty() {
                    return Vec::new();
                }
                vec![SessionUpdate::AgentThoughtChunk(protocol::text_chunk(
                    &data.delta,
                ))]
            }
            EventData::ReasonItem(data) => {
                // Provider-curated summaries are displayable reasoning, while
                // opaque continuation content remains private.
                let summary = data
                    .summary
                    .iter()
                    .map(|segment| segment.trim())
                    .filter(|segment| !segment.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                if summary.is_empty() {
                    Vec::new()
                } else {
                    vec![SessionUpdate::AgentThoughtChunk(protocol::text_chunk(
                        summary,
                    ))]
                }
            }
            EventData::SessionTitleUpdated(data) => vec![SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new().title(data.title.clone()),
            )],
            EventData::ToolStarted(data) => {
                let name = data.tool_call.name.as_str();
                if name == WRITE_TODOS {
                    return plan_from_value(&data.tool_call.arguments)
                        .map(|entries| vec![SessionUpdate::Plan(Plan::new(entries))])
                        .unwrap_or_default();
                }
                if !self.started_tool_calls.insert(data.tool_call.id.clone()) {
                    return Vec::new();
                }
                self.running
                    .insert(data.tool_call.id.clone(), name.to_string());
                let title = data
                    .narration
                    .as_deref()
                    .or(data.display_name.as_deref())
                    .unwrap_or(name)
                    .to_string();
                vec![SessionUpdate::ToolCall(
                    ToolCall::new(data.tool_call.id.clone(), title)
                        .name(name.to_string())
                        .kind(tool_kind(name))
                        .status(ToolCallStatus::InProgress)
                        .raw_input(non_null(data.tool_call.arguments.clone())),
                )]
            }
            // V1 has replacement updates, not a terminal stream. Show the
            // first output promptly without resending a growing log every tick.
            EventData::ToolOutputDelta(data)
                if !self.terminal_updates
                    && !self.replay_history
                    && data.tool_name == "bash"
                    && !data.delta.trim().is_empty()
                    && self.started_tool_calls.contains(&data.tool_call_id)
                    && self.previewed_shell_calls.insert(data.tool_call_id.clone()) =>
            {
                let preview = data.delta.chars().take(1024).collect::<String>();
                let fields = ToolCallUpdateFields::new()
                    .content(vec![protocol::content(preview.trim_end())]);
                vec![SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    data.tool_call_id.clone(),
                    fields,
                ))]
            }
            EventData::ToolCompleted(data) => {
                self.running.remove(&data.tool_call_id);
                if data.tool_name == WRITE_TODOS {
                    // The result echoes the authoritative todo list with
                    // updated statuses; re-emit the plan so the client's view
                    // reflects completion.
                    return result_value(data)
                        .as_ref()
                        .and_then(plan_from_value)
                        .map(|entries| vec![SessionUpdate::Plan(Plan::new(entries))])
                        .unwrap_or_default();
                }
                let result = result_value(data);
                let command_failed = result.as_ref().is_some_and(|value| {
                    value.get("success").and_then(Value::as_bool) == Some(false)
                });
                let status = if data.success && !command_failed {
                    ToolCallStatus::Completed
                } else {
                    ToolCallStatus::Failed
                };
                let shell = (data.tool_name == "bash" && !self.terminal_updates)
                    .then_some(result.as_ref())
                    .flatten();
                let content = tool_result_content(data, shell)
                    .into_iter()
                    .map(|block| ToolCallContent::Content(protocol::Content::new(block)))
                    .collect::<Vec<_>>();
                let title = data
                    .narration
                    .as_deref()
                    .or(data.display_name.as_deref())
                    .unwrap_or(&data.tool_name)
                    .to_string();
                let mut updates = Vec::new();
                if self.replay_history && self.started_tool_calls.insert(data.tool_call_id.clone())
                {
                    updates.push(SessionUpdate::ToolCall(
                        ToolCall::new(data.tool_call_id.clone(), title.clone())
                            .name(data.tool_name.clone())
                            .kind(tool_kind(&data.tool_name))
                            .status(ToolCallStatus::InProgress),
                    ));
                }
                let mut fields = ToolCallUpdateFields::new().status(status).content(content);
                if let Some(raw) = result
                    .as_ref()
                    .and_then(|v| structured_result(&data.tool_name, v))
                {
                    fields = fields.raw_output(raw);
                }
                if let Some(error) = data.error.as_deref() {
                    // ACP clients may derive the failure reason from rawOutput
                    // separately from the human-facing summary content.
                    let mut raw = fields
                        .raw_output
                        .take()
                        .unwrap_or_else(|| serde_json::json!({}));
                    raw["message"] = error.into();
                    fields = fields.raw_output(raw);
                }
                if self.replay_history {
                    fields = fields.title(title);
                }
                updates.push(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    data.tool_call_id.clone(),
                    fields,
                )));
                updates
            }
            _ => Vec::new(),
        }
    }
}

/// Map built-in and dynamically prefixed MCP tool names to ACP's semantic
/// categories. Unknown tools are executable actions, which is more useful to
/// clients than ACP's omitted `other` default.
pub(super) fn tool_kind(name: &str) -> ToolKind {
    let name = everruns_core::parse_mcp_tool_name(name)
        .map(|(_, tool)| tool)
        .unwrap_or_else(|| name.to_string());
    let normalized = name.to_ascii_lowercase();
    if normalized == "progress_checkpoint" {
        return ToolKind::Think;
    }
    let tokens = normalized
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    let has = |values: &[&str]| tokens.iter().any(|token| values.contains(token));

    if has(&["delete", "remove", "unlink"]) {
        ToolKind::Delete
    } else if has(&["move", "rename"]) {
        ToolKind::Move
    } else if has(&[
        "search", "find", "grep", "query", "lookup", "map", "symbols",
    ]) {
        ToolKind::Search
    } else if has(&["fetch", "browse", "download", "http", "web"]) {
        ToolKind::Fetch
    } else if has(&["read", "list", "stat", "get", "show", "inspect", "view"]) {
        ToolKind::Read
    } else if has(&[
        "edit", "write", "create", "update", "set", "upsert", "patch", "replace", "insert",
        "enable", "disable",
    ]) {
        ToolKind::Edit
    } else if has(&["think", "plan", "todo"]) {
        ToolKind::Think
    } else if has(&["switch"]) {
        ToolKind::SwitchMode
    } else {
        ToolKind::Execute
    }
}

/// Text summary plus any image parts from a finished tool call, so
/// screenshots stay viewable instead of surfacing as
/// `No additional details available`.
///
/// Images over `MAX_TOOL_IMAGE_BASE64_LEN` are skipped: the engine already
/// drops images over ~5 MiB per tool result, and forwarding a larger payload
/// stalls the turn until the transcript repairs it as interrupted.
const MAX_TOOL_IMAGE_BASE64_LEN: usize = 6_000_000;

fn tool_result_content(data: &ToolCompletedData, shell: Option<&Value>) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    let mut summary = crate::tui::transcript::summarize_tool_result(data);
    if let Some(shell) = shell {
        // A v1 tool update replaces its content. Send one bounded snapshot
        // per call so expanding a command in Paseo reveals its actual output.
        for key in ["stdout", "stderr"] {
            if let Some(text) = crate::interaction::shell_stream(shell, key) {
                summary.push_str(if key == "stderr" { "\nstderr:\n" } else { "\n" });
                summary.push_str(&text);
            }
        }
    }
    let trimmed = summary.trim();
    if !trimmed.is_empty() {
        blocks.push(protocol::text_block(trimmed));
    }
    if let Some(parts) = data.result.as_ref() {
        for part in parts {
            if let ContentPart::Image(image) = part
                && let (Some(base64), Some(media_type)) =
                    (image.base64.clone(), image.media_type.clone())
                && base64.len() <= MAX_TOOL_IMAGE_BASE64_LEN
            {
                blocks.push(ContentBlock::Image(ImageContent::new(base64, media_type)));
            }
        }
    }
    blocks
}

/// Parse the runtime's `{ "todos": [...] }` shape (used by both the
/// write_todos arguments and its result) into ACP plan entries.
fn plan_from_value(value: &Value) -> Option<Vec<PlanEntry>> {
    let todos = value.get("todos")?.as_array()?;
    let entries = todos
        .iter()
        .filter_map(|todo| {
            let content = todo.get("content").and_then(Value::as_str)?;
            if content.trim().is_empty() {
                return None;
            }
            let status = match todo.get("status").and_then(Value::as_str) {
                Some("completed") => PlanEntryStatus::Completed,
                Some("in_progress") => PlanEntryStatus::InProgress,
                _ => PlanEntryStatus::Pending,
            };
            Some(PlanEntry::new(content, PlanEntryPriority::Medium, status))
        })
        .collect::<Vec<_>>();
    Some(entries)
}

// Keep the diagnostic and stream limits intact. Never export an arbitrary tool payload.
fn structured_result(name: &str, result: &Value) -> Option<Value> {
    use serde_json::json;
    match name {
        "grep" | "grep_files" => {
            let hits = result["matches"]
                .as_array()?
                .iter()
                .filter_map(|hit| {
                    let (path, line) = if let Some(text) = hit.as_str() {
                        let mut pieces = text.splitn(3, ':');
                        (pieces.next()?, pieces.next()?.parse::<u32>().ok()?)
                    } else {
                        (
                            hit["path"].as_str()?,
                            u32::try_from(hit["line_number"].as_u64()?).ok()?,
                        )
                    };
                    (!path.is_empty() && path.len() <= 4096 && line > 0)
                        .then(|| json!({"path":path,"line":line}))
                })
                .take(64)
                .collect::<Vec<_>>();
            (!hits.is_empty()).then(|| json!({"matches":hits}))
        }
        "bash" => Some(json!({"exitCode": result["exit_code"].as_i64()?})),
        "web_fetch" => Some(json!({"status":result["status"].as_u64()?})),
        "web_search" | "search_web" | "duckduckgo_instant_answer" => {
            let rows = result
                .get("results")
                .or_else(|| result.get("sources"))
                .unwrap_or(result)
                .as_array()?;
            let sources = rows
                .iter()
                .filter_map(|row| {
                    let url = row["url"].as_str()?;
                    if url.len() > 2048
                        || !url.starts_with("https://") && !url.starts_with("http://")
                    {
                        return None;
                    }
                    let title = row
                        .get("title")
                        .unwrap_or(&row["text"])
                        .as_str()
                        .unwrap_or(url)
                        .chars()
                        .take(256)
                        .collect::<String>();
                    Some(json!({"url":url,"title":title}))
                })
                .take(32)
                .collect::<Vec<_>>();
            (!sources.is_empty()).then(|| json!({"sources":sources}))
        }
        _ => None,
    }
}

/// Decode the JSON payload a tool returned, if any. Mirrors the runtime's
/// convention of stashing structured results as JSON text in the first
/// content part.
fn result_value(data: &ToolCompletedData) -> Option<Value> {
    let parts = data.result.as_ref()?;
    for part in parts {
        if let ContentPart::Text(t) = part
            && let Ok(v) = serde_json::from_str::<Value>(&t.text)
        {
            return Some(v);
        }
    }
    None
}

fn non_null(value: Value) -> Option<Value> {
    if value.is_null() { None } else { Some(value) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use everruns_contracts::ExecutionPhase;
    use everruns_contracts::ToolCall;
    use everruns_contracts::typed_id::{EventId, MessageId, SessionId, TurnId};
    use everruns_core::ImageContentPart;
    use everruns_core::RuntimeMessage;
    use everruns_core::{
        Event, EventContext, OutputMessageCompletedData, OutputMessageDeltaData, ReasonItemData,
        ReasonThinkingDeltaData, SessionTitleUpdatedData, ToolCompletedData, ToolStartedData,
    };
    use serde_json::json;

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
    fn only_publish_safe_structured_fields() {
        assert_eq!(
            structured_result("bash", &json!({"exit_code":2,"stdout":"secret"})),
            Some(json!({"exitCode":2}))
        );
        let search = json!({"results":[{"title":"Docs","url":"https://example.com","internal":"omit"},{"url":"file:///private"}]});
        assert_eq!(
            structured_result("web_search", &search),
            Some(json!({"sources":[{"title":"Docs","url":"https://example.com"}]}))
        );
        assert!(structured_result("unknown", &search).is_none());
    }

    #[test]
    fn streaming_deltas_become_message_chunks() {
        let mut t = Translator::new();
        let message_id = MessageId::new();
        let updates = t.on_event(&event(EventData::OutputMessageDelta(
            OutputMessageDeltaData {
                turn_id: TurnId::new(),
                message_id,
                delta: "Hel".into(),
                accumulated: "Hel".into(),
                phase: None,
            },
        )));
        assert_eq!(
            updates,
            vec![SessionUpdate::AgentMessageChunk(
                protocol::text_chunk("Hel").message_id(
                    agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())
                )
            )]
        );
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
            let mut translator = Translator::new();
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
    fn completed_message_suppressed_after_streaming() {
        let mut t = Translator::new();
        let _ = t.on_event(&event(EventData::OutputMessageDelta(
            OutputMessageDeltaData {
                turn_id: TurnId::new(),
                message_id: MessageId::new(),
                delta: "Hi".into(),
                accumulated: "Hi".into(),
                phase: None,
            },
        )));
        let completed = t.on_event(&event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message: RuntimeMessage::assistant("Hi"),
                metadata: None,
                usage: None,
                error_code: None,
                error_fields: None,
                error_disclosure: None,
            },
        )));
        assert!(
            completed.is_empty(),
            "streamed text must not be re-sent: {completed:?}"
        );
    }

    #[test]
    fn completed_message_synthesised_when_not_streamed() {
        let mut t = Translator::new();
        let message = RuntimeMessage::assistant("full answer");
        let message_id = message.id;
        let updates = t.on_event(&event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message,
                metadata: None,
                usage: None,
                error_code: None,
                error_fields: None,
                error_disclosure: None,
            },
        )));
        assert_eq!(
            updates,
            vec![SessionUpdate::AgentMessageChunk(
                protocol::text_chunk("full answer").message_id(
                    agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())
                )
            )]
        );
    }

    #[test]
    fn streamed_failure_records_recovery_even_when_the_text_was_already_sent() {
        let mut t = Translator::new();
        t.provider = "llmsim".into();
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
        assert_eq!(t.recovery, Some(crate::interaction::Recovery::Simulated));

        let mut replay = Translator::for_replay("llmsim".into());
        assert_eq!(replay.on_event(&completed).len(), 1);
        assert_eq!(replay.recovery, t.recovery);
    }

    #[test]
    fn provider_authentication_failure_points_to_acp_setup() {
        let mut t = Translator::new();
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
            vec![SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                "Codex authentication failed. Run `/setup` to sign in again, or choose another connected model."
            ).message_id(agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())))]
        );
    }

    #[test]
    fn api_key_authentication_failure_explains_acp_secret_boundary() {
        let fields = std::collections::BTreeMap::from([("provider".to_string(), json!("openai"))]);

        assert!(
            crate::interaction::Recovery::provider(Some(&fields), "")
                .editor()
                .contains("cannot be entered securely over ACP")
        );
    }

    #[test]
    fn openrouter_authentication_failure_points_to_acp_setup() {
        let fields =
            std::collections::BTreeMap::from([("provider".to_string(), json!("openrouter"))]);

        assert!(
            crate::interaction::Recovery::provider(Some(&fields), "")
                .editor()
                .contains("Run `/setup`")
        );
    }

    #[test]
    fn completed_tool_call_message_keeps_public_commentary() {
        let mut t = Translator::new();
        let mut message = RuntimeMessage::assistant_with_tools(
            "I’ll inspect the event bridge next.",
            vec![ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: json!({ "path": "src/acp/bridge.rs" }),
            }],
        );
        let message_id = message.id;
        message.phase = Some(ExecutionPhase::Commentary);
        let updates = t.on_event(&event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message,
                metadata: None,
                usage: None,
                error_code: None,
                error_fields: None,
                error_disclosure: None,
            },
        )));

        assert_eq!(
            updates,
            vec![SessionUpdate::AgentMessageChunk(
                protocol::text_chunk("I’ll inspect the event bridge next.").message_id(
                    agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())
                )
            )]
        );
    }

    #[test]
    fn reasoning_summaries_render_as_thought_chunks() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ReasonItem(ReasonItemData {
            turn_id: TurnId::new(),
            provider: "openai".into(),
            model: Some("gpt-5".into()),
            item_id: "reason_1".into(),
            summary: vec![
                "**Investigating event semantics**".into(),
                " **Comparing ACP projections** ".into(),
            ],
            token_count: None,
        })));

        assert_eq!(
            updates,
            vec![SessionUpdate::AgentThoughtChunk(protocol::text_chunk(
                "**Investigating event semantics**\n\n**Comparing ACP projections**"
            ))]
        );
    }

    #[test]
    fn session_title_updates_session_info() {
        let mut translator = Translator::new();
        let updates = translator.on_event(&event(EventData::SessionTitleUpdated(
            SessionTitleUpdatedData {
                previous_title: None,
                title: "ACP tool policy".into(),
            },
        )));

        assert_eq!(
            updates,
            vec![SessionUpdate::SessionInfoUpdate(
                SessionInfoUpdate::new().title("ACP tool policy")
            )]
        );
        assert_eq!(
            serde_json::to_value(&updates[0]).unwrap(),
            json!({
                "sessionUpdate": "session_info_update",
                "title": "ACP tool policy"
            })
        );
    }

    #[test]
    fn thinking_deltas_become_thought_chunks() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ReasonThinkingDelta(
            ReasonThinkingDeltaData {
                turn_id: TurnId::new(),
                delta: "pondering".into(),
                accumulated: "pondering".into(),
            },
        )));
        assert_eq!(
            updates,
            vec![SessionUpdate::AgentThoughtChunk(protocol::text_chunk(
                "pondering"
            ))]
        );
    }

    #[test]
    fn tool_started_uses_in_progress_status_with_semantic_kind() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ToolStarted(ToolStartedData {
            tool_call: ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: json!({ "command": "ls" }),
            },
            tool_call_fingerprint: None,
            display_name: Some("Bash".into()),
            narration: Some("Listing files".into()),
            side_effect_class: None,
        })));
        assert_eq!(
            updates,
            vec![SessionUpdate::ToolCall(
                protocol::ToolCall::new("call_1", "Listing files")
                    .name("bash")
                    .kind(ToolKind::Execute)
                    .status(ToolCallStatus::InProgress)
                    .raw_input(json!({ "command": "ls" })),
            )]
        );
        let serialized = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(serialized["status"], "in_progress");
        assert_eq!(
            match &updates[0] {
                SessionUpdate::ToolCall(call) => call.kind,
                other => panic!("expected tool call, got {other:?}"),
            },
            ToolKind::Execute
        );
        assert_eq!(serialized["kind"], "execute");
    }

    #[test]
    fn tool_kind_classifies_builtin_and_mcp_tools() {
        assert_eq!(tool_kind("read_file"), ToolKind::Read);
        assert_eq!(tool_kind("repo_map"), ToolKind::Search);
        assert_eq!(tool_kind("web_fetch"), ToolKind::Fetch);
        assert_eq!(tool_kind("edit_file"), ToolKind::Edit);
        assert_eq!(tool_kind("bash"), ToolKind::Execute);
        assert_eq!(tool_kind("progress_checkpoint"), ToolKind::Think);
        assert_eq!(tool_kind("mcp_paseo__list_files"), ToolKind::Read);
        assert_eq!(tool_kind("mcp_paseo__search_files"), ToolKind::Search);
        assert_eq!(tool_kind("mcp_paseo__build_repo_map"), ToolKind::Search);
        assert_eq!(tool_kind("mcp_paseo__custom_action"), ToolKind::Execute);
    }

    #[test]
    fn mcp_tool_started_emits_semantic_kind_on_the_acp_update() {
        let mut translator = Translator::new();
        let updates = translator.on_event(&event(EventData::ToolStarted(ToolStartedData {
            tool_call: ToolCall {
                id: "call_1".into(),
                name: "mcp_paseo__build_repo_map".into(),
                arguments: json!({ "path": "src" }),
            },
            tool_call_fingerprint: None,
            display_name: Some("Build repo map".into()),
            narration: Some("Build repo map: src".into()),
            side_effect_class: None,
        })));

        assert!(
            translator
                .progress(60)
                .unwrap()
                .contains("mcp_paseo__build_repo_map")
        );
        let serialized = serde_json::to_value(&updates[0]).unwrap();
        assert_eq!(serialized["title"], "Build repo map: src");
        assert_eq!(serialized["kind"], "search");
    }

    #[test]
    fn tool_completed_failure_maps_to_failed_status() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ToolCompleted(ToolCompletedData {
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
            tool_call_fingerprint: None,
            tool_result_fingerprint: None,
            display_name: None,
            success: false,
            status: "error".into(),
            command_outcome: None,
            result: None,
            error: Some("boom".into()),
            duration_ms: None,
            capability_id: None,
            capability_name: None,
            narration: None,
            acted_as: None,
            executed_arguments: None,
            executed_arguments_truncated: false,
            details: None,
            severity: None,
            worker_thread_cpu_ns: None,
        })));
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            SessionUpdate::ToolCallUpdate(update) => {
                assert_eq!(update.tool_call_id.to_string(), "call_1");
                assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
                assert_eq!(
                    update.fields.content,
                    Some(vec![protocol::content("error: boom")])
                );
            }
            other => panic!("expected tool_call_update, got {other:?}"),
        }
    }

    #[test]
    fn shell_output_is_visible_once_on_v1_and_left_to_the_terminal_on_v2() {
        let result = json!({"exit_code": 1, "stdout": "partial", "stderr": "oops"});
        let completed = event(EventData::ToolCompleted(ToolCompletedData::success(
            "build".into(),
            "bash".into(),
            vec![ContentPart::text(result.to_string())],
            None,
        )));
        for terminal_updates in [false, true] {
            let mut translator = Translator::new();
            translator.terminal_updates = terminal_updates;
            let updates = translator.on_event(&completed);
            let message = serde_json::to_string(&updates).unwrap();
            for word in ["partial", "oops"] {
                assert_eq!(
                    message.matches(word).count(),
                    usize::from(!terminal_updates)
                );
            }
        }
    }

    #[test]
    fn checkpoint_outcome_is_completed_with_its_reason_visible() {
        let mut translator = Translator::new();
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
            Some(vec![protocol::content(message)])
        );
    }

    #[test]
    fn tool_completed_failure_with_result_payload_still_includes_error_content() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ToolCompleted(ToolCompletedData {
            tool_call_id: "call_1".into(),
            tool_name: "web_fetch".into(),
            tool_call_fingerprint: None,
            tool_result_fingerprint: None,
            display_name: Some("Web Fetch".into()),
            success: false,
            status: "error".into(),
            command_outcome: None,
            result: Some(vec![ContentPart::text(json!({ "ok": false }).to_string())]),
            error: Some("Invalid URL: must start with http:// or https://".into()),
            duration_ms: None,
            capability_id: None,
            capability_name: None,
            narration: None,
            acted_as: None,
            executed_arguments: None,
            executed_arguments_truncated: false,
            details: None,
            severity: None,
            worker_thread_cpu_ns: None,
        })));
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            SessionUpdate::ToolCallUpdate(update) => {
                assert_eq!(update.fields.status, Some(ToolCallStatus::Failed));
                assert_eq!(
                    update.fields.raw_output,
                    Some(json!({
                        "message": "Invalid URL: must start with http:// or https://"
                    }))
                );
                assert_eq!(
                    update.fields.content,
                    Some(vec![protocol::content(
                        "error: Invalid URL: must start with http:// or https://"
                    )])
                );
            }
            other => panic!("expected tool_call_update, got {other:?}"),
        }
    }

    #[test]
    fn write_todos_started_becomes_plan() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ToolStarted(ToolStartedData {
            tool_call: ToolCall {
                id: "call_todos".into(),
                name: "write_todos".into(),
                arguments: json!({
                    "todos": [
                        { "content": "first", "status": "completed" },
                        { "content": "second", "status": "in_progress" },
                        { "content": "third", "status": "pending" },
                    ]
                }),
            },
            tool_call_fingerprint: None,
            display_name: None,
            narration: None,
            side_effect_class: None,
        })));
        assert_eq!(
            updates,
            vec![SessionUpdate::Plan(Plan::new(vec![
                PlanEntry::new(
                    "first",
                    PlanEntryPriority::Medium,
                    PlanEntryStatus::Completed,
                ),
                PlanEntry::new(
                    "second",
                    PlanEntryPriority::Medium,
                    PlanEntryStatus::InProgress,
                ),
                PlanEntry::new("third", PlanEntryPriority::Medium, PlanEntryStatus::Pending,),
            ]))]
        );
    }

    #[test]
    fn duplicate_event_id_is_ignored() {
        let mut t = Translator::new();
        let ev = event(EventData::OutputMessageDelta(OutputMessageDeltaData {
            turn_id: TurnId::new(),
            message_id: MessageId::new(),
            delta: "x".into(),
            accumulated: "x".into(),
            phase: None,
        }));
        assert_eq!(t.on_event(&ev).len(), 1);
        assert_eq!(t.on_event(&ev).len(), 0, "second delivery must be ignored");
    }

    #[test]
    fn replay_mode_emits_user_messages() {
        let mut t = Translator::for_replay(String::new());
        let mut message = RuntimeMessage::user("prior prompt");
        message
            .content
            .push(ContentPart::Image(ImageContentPart::from_base64(
                "aGVsbG8=",
                "image/png",
            )));
        let message_id = message.id;
        let updates = t.on_event(&event(EventData::InputMessage(
            everruns_core::events::InputMessageData::new(message),
        )));
        assert_eq!(
            updates,
            vec![
                SessionUpdate::UserMessageChunk(protocol::text_chunk("prior prompt").message_id(
                    agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())
                )),
                SessionUpdate::UserMessageChunk(
                    protocol::ContentChunk::new(ContentBlock::Image(ImageContent::new(
                        "aGVsbG8=",
                        "image/png",
                    )))
                    .message_id(
                        agent_client_protocol::v1::schema::MessageId::new(message_id.to_string())
                    )
                ),
            ]
        );
    }

    #[test]
    fn replay_mode_reconstructs_tool_calls_from_completed_agent_messages() {
        let mut t = Translator::for_replay(String::new());
        let message = RuntimeMessage::assistant_with_tools(
            "",
            vec![ToolCall {
                id: "call_1".into(),
                name: "bash".into(),
                arguments: json!({ "command": "ls" }),
            }],
        );

        let updates = t.on_event(&event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message,
                metadata: None,
                usage: None,
                error_code: None,
                error_fields: None,
                error_disclosure: None,
            },
        )));

        assert_eq!(
            updates,
            vec![SessionUpdate::ToolCall(
                protocol::ToolCall::new("call_1", "bash")
                    .name("bash")
                    .kind(ToolKind::Execute)
                    .status(ToolCallStatus::InProgress)
                    .raw_input(json!({ "command": "ls" })),
            )]
        );
    }

    #[test]
    fn replay_mode_does_not_duplicate_a_reconstructed_tool_start() {
        let mut t = Translator::for_replay(String::new());
        let call = ToolCall {
            id: "call_1".into(),
            name: "bash".into(),
            arguments: json!({ "command": "ls" }),
        };
        let completed = event(EventData::OutputMessageCompleted(
            OutputMessageCompletedData {
                message: RuntimeMessage::assistant_with_tools("", vec![call.clone()]),
                metadata: None,
                usage: None,
                error_code: None,
                error_fields: None,
                error_disclosure: None,
            },
        ));
        let started = event(EventData::ToolStarted(ToolStartedData {
            tool_call: call,
            tool_call_fingerprint: None,
            display_name: Some("Bash".into()),
            narration: Some("Listing files".into()),
            side_effect_class: None,
        }));

        assert_eq!(t.on_event(&completed).len(), 1);
        assert!(t.on_event(&started).is_empty());
    }

    #[test]
    fn replay_mode_never_emits_an_orphaned_tool_completion() {
        let mut t = Translator::for_replay(String::new());
        let updates = t.on_event(&event(EventData::ToolCompleted(ToolCompletedData {
            tool_call_id: "call_1".into(),
            tool_name: "bash".into(),
            tool_call_fingerprint: None,
            tool_result_fingerprint: None,
            display_name: Some("Bash".into()),
            success: true,
            status: "success".into(),
            command_outcome: None,
            result: None,
            error: None,
            duration_ms: None,
            capability_id: None,
            capability_name: None,
            narration: Some("Listed files".into()),
            acted_as: None,
            executed_arguments: None,
            executed_arguments_truncated: false,
            details: None,
            severity: None,
            worker_thread_cpu_ns: None,
        })));

        assert_eq!(updates.len(), 2);
        match (&updates[0], &updates[1]) {
            (SessionUpdate::ToolCall(call), SessionUpdate::ToolCallUpdate(update)) => {
                assert_eq!(call.tool_call_id.to_string(), "call_1");
                assert_eq!(call.title, "Listed files");
                assert_eq!(update.tool_call_id.to_string(), "call_1");
                assert_eq!(update.fields.title.as_deref(), Some("Listed files"));
                assert_eq!(update.fields.status, Some(ToolCallStatus::Completed));
            }
            other => panic!("expected tool call followed by completion, got {other:?}"),
        }
    }

    #[test]
    fn live_mode_suppresses_user_messages() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::InputMessage(
            everruns_core::events::InputMessageData::new(RuntimeMessage::user("current prompt")),
        )));
        assert!(updates.is_empty());
    }

    #[test]
    fn tool_completed_image_is_forwarded_to_editor() {
        let mut t = Translator::new();
        let updates = t.on_event(&event(EventData::ToolCompleted(
            ToolCompletedData::success(
                "call_img".into(),
                "read_file".into(),
                vec![
                    ContentPart::text(
                        json!({
                            "path": "/tmp/shot.png",
                            "size_bytes": 12,
                            "mime_type": "image/png",
                            "kind": "image",
                        })
                        .to_string(),
                    ),
                    ContentPart::Image(ImageContentPart::from_base64(
                        "ZmFrZQ==".to_owned(),
                        "image/png".to_owned(),
                    )),
                ],
                None,
            ),
        )));
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            SessionUpdate::ToolCallUpdate(update) => {
                let content = update.fields.content.as_ref().expect("content");
                assert!(content.len() >= 2, "text plus image, got {content:?}");
                assert!(matches!(
                    &content[1],
                    ToolCallContent::Content(protocol_content)
                        if matches!(
                            protocol_content.content,
                            ContentBlock::Image(_)
                        )
                ));
            }
            other => panic!("expected tool_call_update, got {other:?}"),
        }
    }
}
