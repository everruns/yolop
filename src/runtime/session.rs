//! Terminal presentation and interaction over native Everruns sessions.
//!
//! The TUI (`crate::tui`) talks to a [`Session`] and consumes the
//! [`crate::tui::transcript::TurnEvent`] stream it produces; it never subscribes to
//! the raw runtime event bus or reaches into runtime internals. This keeps the
//! `everruns_core` event/message model from leaking across the UI surface and
//! makes the turn lifecycle independently testable.

mod inspection;

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use everruns_contracts::typed_id::{MessageId, SessionId, TurnId};
use everruns_core::ContentPart;
#[cfg(test)]
use everruns_core::Event;
use everruns_core::InputMessage;
use everruns_core::Tool;
use everruns_core::command::{CommandArg, CommandDescriptor, CommandSource};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::exec::tools::{BashTool, Workspace};
use crate::runtime::background_wake::WakeMessage;
use crate::runtime::{ModelState, RuntimeHandles, attestation, reasoning};
use crate::tui::transcript::{
    Author, ChatLine, DeltaRouter, TurnEvent, assistant_lines_since, handle_live_event,
    lines_for_replayed_event, shell_result_lines, shell_result_succeeded,
};

#[cfg(test)]
use crate::tui::transcript::{
    lines_for_event_with_router, remember_write_todos_args, status_for_event, tokens_for_event,
};

/// Outcome of a capability-provided slash command, reduced to what the host UI
/// needs so the `everruns_core` command result type does not leak past the
/// facade.
pub(crate) struct CommandOutcome {
    pub success: bool,
    pub message: String,
}

/// A running turn (or `!shell` command): the event stream the host drains and a
/// one-shot cancel trigger.
pub(crate) struct TurnHandle {
    pub events: mpsc::UnboundedReceiver<TurnEvent>,
    pub cancel: oneshot::Sender<()>,
    pub steering: Option<super::turn_scope::SteeringTarget>,
}

pub(crate) enum QueuedInputState {
    Missing,
    Pending,
    Assigned(everruns::hosting::TurnAssignment),
}

/// Facade over the runtime for a single session. Cheap to construct; holds
/// shared handles (`Arc`-backed) plus a [`ModelState`] clone (also `Arc`-shared,
/// so model changes made elsewhere are observed here).
#[derive(Clone)]
pub(crate) struct Session {
    handles: RuntimeHandles,
    model: ModelState,
}

impl Session {
    pub fn new(handles: RuntimeHandles, model: ModelState) -> Self {
        Self { handles, model }
    }

    pub(crate) fn handles(&self) -> &RuntimeHandles {
        &self.handles
    }

    pub async fn active_turn_for(
        &self,
        target: &super::turn_scope::SteeringTarget,
    ) -> Result<Option<TurnId>> {
        use everruns::hosting::SessionHosting;
        let events = self.handles.host.events().await?;
        let assigned = target.assigned_turn(&self.handles.session, &events).await?;
        let status = self
            .handles
            .host
            .profile
            .native
            .status(self.session_id())
            .await?;
        Ok(assigned.filter(|turn| status.open_turn == Some(*turn)))
    }

    pub async fn queued_input_state(&self, id: MessageId) -> Result<QueuedInputState> {
        let Some(admission) = self.handles.session.admission(id).await? else {
            return Ok(QueuedInputState::Missing);
        };
        Ok(match admission.assignment().await? {
            Some(assignment) => QueuedInputState::Assigned(assignment),
            None => QueuedInputState::Pending,
        })
    }

    /// The identity survives uncertain replies and is reused when observing
    /// a queued follow-up. Engine alone decides whether input joins a turn.
    pub fn queued_input(&self, prompt: String, images: Vec<ContentPart>) -> InputMessage {
        let mut input = self.model.input_message_with_images(prompt, images);
        input.metadata.get_or_insert_default().insert(
            "yolop.frontend_host".into(),
            serde_json::json!(self.handles.host.profile.platform.instance),
        );
        input
    }

    pub async fn prepare_queued_turn(&self) -> Result<()> {
        self.model.validate_model_available().await?;
        self.handles.host.sync_model(self.session_id()).await?;
        self.handles.events.materializer().ensure()?;
        Ok(())
    }

    pub async fn admit_queued_input(&self, id: MessageId, input: InputMessage) -> Result<()> {
        self.handles.session.send_with_id(id, input).await?;
        Ok(())
    }

    pub fn session_id(&self) -> SessionId {
        self.handles.session_id
    }

    pub(crate) fn report_herdr_state(&self, state: crate::capabilities::herdr::HerdrState) {
        self.handles.report_herdr_state(state);
    }

    /// Re-read the merged MCP server config and swap it into the live session
    /// so add / remove / enable / disable apply on the next turn without a
    /// restart. Returns the sorted names now active. See
    /// [`RuntimeHandles::reload_mcp_servers`](crate::runtime::RuntimeHandles::reload_mcp_servers).
    pub async fn reload_mcp_servers(&self) -> Result<Vec<String>> {
        self.handles.reload_mcp_servers().await
    }

    /// Read discovery state without making a connection-check request.
    pub async fn mcp_readiness(&self) -> Result<Vec<(String, everruns::McpDiscoveryStatus)>> {
        self.handles.mcp_discovery_statuses().await
    }

    /// Live MCP tool names (`mcp_<server>__<tool>`) for `/tools`.
    pub async fn list_mcp_tool_names(&self) -> Vec<String> {
        self.handles.list_mcp_tool_names().await
    }

    /// The shared connection store backing MCP OAuth tokens. `/mcp login` saves
    /// through this so the runtime's auth provider (which holds the same handle)
    /// sees the new token immediately.
    pub fn connections(&self) -> Arc<crate::connectors::ConnectionStore> {
        self.handles.connections.clone()
    }

    /// Activate a registered `ext:<name>` capability on the live session so its
    /// tools/prompt/hooks/commands/MCP appear on the next turn (hot-enable). See
    /// [`RuntimeHandles::activate_capability`](crate::runtime::RuntimeHandles::activate_capability).
    /// Make an extension installed after startup resolvable on this runtime.
    ///
    /// Returns whether a registration happened; `Ok(false)` means the id was
    /// already registered (the ordinary case, for packages present at startup).
    /// Registration is not activation: the caller still activates the id.
    pub fn register_installed_extension(&self, name: &str) -> Result<bool> {
        let capability_id = crate::extensions::extension_capability_id(name);
        if self.handles.host.is_capability_registered(&capability_id) {
            return Ok(false);
        }
        let factory = self
            .handles
            .extension_factory
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("this session has no extensions directory"))?;
        let capability = factory(name).map_err(|error| anyhow::anyhow!(error))?;
        self.handles.host.register_capability(capability)?;
        Ok(true)
    }

    pub async fn activate_capability(
        &self,
        capability_id: &str,
    ) -> Result<everruns::CapabilityChange> {
        self.handles.activate_capability(capability_id).await
    }

    /// Deactivate a session-activated capability. See
    /// [`RuntimeHandles::deactivate_capability`](crate::runtime::RuntimeHandles::deactivate_capability).
    pub async fn deactivate_capability(
        &self,
        capability_id: &str,
    ) -> Result<everruns::CapabilityChange> {
        self.handles.deactivate_capability(capability_id).await
    }

    /// Translate the canonical events selected at startup
    /// into transcript lines (used to seed the transcript on resume).
    pub async fn replayed_lines(&self, count: usize) -> Result<Vec<ChatLine>> {
        let provider = self.model.provider_name();
        let events = self.handles.host.events().await?;
        Ok(events
            .iter()
            .take(count)
            .flat_map(|event| lines_for_replayed_event(event, &provider))
            .collect())
    }

    pub async fn active_lines(&self) -> Result<Vec<ChatLine>> {
        let provider = self.model.provider_name();
        Ok(self
            .handles
            .host
            .events()
            .await?
            .iter()
            .flat_map(|event| lines_for_replayed_event(event, &provider))
            .collect())
    }

    pub(crate) async fn completion_already_observed(&self, message: &WakeMessage) -> bool {
        self.handles.host.events().await.is_ok_and(|events| {
            crate::runtime::background_wake::completion_already_observed(message, &events)
        })
    }

    pub fn take_checkpoint_notice(&self) -> Option<String> {
        self.handles.checkpoints.take_notice()
    }

    pub fn take_restored_prompt(&self) -> Option<String> {
        self.handles.checkpoints.take_restored_prompt()
    }

    /// Execute a capability-provided command through the runtime, returning a
    /// host-facing [`CommandOutcome`].
    pub async fn execute_command(
        &self,
        name: &str,
        arguments: Option<String>,
    ) -> Result<CommandOutcome> {
        let result = self
            .handles
            .session
            .run_command(name, arguments.as_deref())
            .await?;
        Ok(CommandOutcome {
            success: result.success,
            message: result.message,
        })
    }

    /// Run an agent turn for `prompt` (with any pending `images`). Spawns the
    /// turn task and returns a [`TurnHandle`]; the task emits `TurnEvent`s and
    /// finishes with `Done` (or `Failed`).
    pub fn run_turn(&self, prompt: String, images: Vec<ContentPart>) -> TurnHandle {
        let input = self.model.input_message_with_images(prompt.clone(), images);
        self.run_turn_input(input)
    }

    /// Run a turn with a host-constructed input. Automatic wakeups use this to
    /// attach provenance metadata without letting display text forge it.
    pub fn run_turn_input(&self, input: InputMessage) -> TurnHandle {
        let admission = input
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("yolop.observe_admission"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse().ok());
        self.observe_or_run(input, admission)
    }

    pub(crate) fn observe_admission(
        &self,
        id: everruns_contracts::typed_id::MessageId,
    ) -> TurnHandle {
        self.observe_or_run(InputMessage::user(""), Some(id))
    }

    fn observe_or_run(
        &self,
        mut input: InputMessage,
        admission: Option<everruns_contracts::typed_id::MessageId>,
    ) -> TurnHandle {
        if let Some(id) = admission {
            input
                .metadata
                .get_or_insert_default()
                .insert("yolop.observe_admission".into(), serde_json::json!(id));
        }
        let mut scope = super::turn_scope::TurnScope::new(&mut input);
        let steering = scope.steering_target();
        let handles = self.handles.clone();
        let model = self.model.clone();
        let (tx, rx) = mpsc::unbounded_channel::<TurnEvent>();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        // Subscribe BEFORE spawning the turn so we don't miss the first
        // few events (turn.started, reason.started). The broadcast only
        // delivers events emitted after subscribe().
        let mut live = handles.events.subscribe();

        tokio::spawn(async move {
            let session_id = handles.session_id;
            if admission.is_none()
                && let Err(error) = model.validate_model_available().await
            {
                model.record_provider_result(false, Some("model availability check"));
                let _ = tx.send(TurnEvent::Failed(format!(
                    "model availability check: {error:#}"
                )));
                let _ = tx.send(TurnEvent::Done {
                    result: None,
                    success: false,
                });
                return;
            }
            let mut events_before = match handles.host.events().await {
                Ok(e) => e.len(),
                Err(_) => 0,
            };

            if let Some(id) = admission
                && let Ok(events) = handles.host.events().await
                && let Some(position) = events.iter().position(|event| {
                    matches!(&event.data,
                        everruns_core::EventData::InputMessage(input) if input.message.id == id)
                })
            {
                events_before = position;
            }
            let turn_handles = handles.clone();
            let turn_model = model.clone();
            let notices = tx.clone();
            let retried = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let turn_retried = retried.clone();
            let cancellation = scope.cancellation();
            let mut turn = tokio::spawn(async move {
                let notice = move |text: String| {
                    turn_retried.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = notices.send(TurnEvent::Lines(vec![ChatLine {
                        author: Author::System,
                        text,
                    }]));
                };
                match admission {
                    Some(_) => turn_handles.execute_input(input, cancellation).await,
                    None => {
                        turn_handles
                            .run_turn_with_reasoning_recovery(
                                &turn_model,
                                input,
                                cancellation,
                                &notice,
                            )
                            .await
                    }
                }
            });

            let mut emitted_events = HashSet::new();
            let mut delta_router = DeltaRouter::default();
            // High-water mark into the persisted event vec. Each catch-up
            // advances it to `events.len()` so a later catch-up only scans the
            // newly persisted suffix — repeated `Lagged` recoveries on a long
            // session stay O(total new events), not O(n²) re-scans.
            let mut events_cursor = events_before;
            let mut cancelled = false;
            // Set once the turn task joins from within the loop, so we don't
            // await the `JoinHandle` twice.
            let mut joined = None;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        cancelled = true;
                        if let Err(error) = scope.cancel(&handles.session).await {
                            tracing::warn!(%error, "Engine cancellation acknowledgement failed");
                        }
                        break;
                    }
                    recv = live.recv() => match recv {
                        Ok(event) => {
                            if event.session_id != session_id {
                                continue;
                            }
                            if !scope.accepts(&handles.session, &event).await { continue; }
                            handle_live_event(
                                &event,
                                &mut emitted_events,
                                &mut delta_router,
                                &tx,
                            );
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Receiver overflow: catch up from the canonical
                            // event vec so we don't lose persistent events.
                            // Resubscribe to restart from the current head.
                            live = handles.events.subscribe();
                            catch_up_events(
                                &handles,
                                session_id,
                                &mut events_cursor,
                                &mut scope,
                                &mut emitted_events,
                                &mut delta_router,
                                &tx,
                            )
                            .await;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    // Turn finished: no poll/latency. Live events buffered
                    // before this point are preferred (biased order); the tail
                    // is drained by the catch-up below.
                    res = &mut turn => {
                        joined = Some(res);
                        break;
                    }
                }
            }

            if cancelled {
                let _ = turn.await;
                handles.report_herdr_state(crate::capabilities::herdr::HerdrState::Idle);
                let _ = tx.send(TurnEvent::Stream(None));
                let _ = tx.send(TurnEvent::Done {
                    result: None,
                    success: false,
                });
                return;
            }

            // Drain any tail events emitted between the last broadcast
            // poll and the turn's actual completion.
            catch_up_events(
                &handles,
                session_id,
                &mut events_cursor,
                &mut scope,
                &mut emitted_events,
                &mut delta_router,
                &tx,
            )
            .await;
            // Clear any in-flight streaming preview before we finalize.
            let _ = tx.send(TurnEvent::Stream(None));

            // `joined` is set unless the loop broke on a closed broadcast
            // before the turn finished; await the handle in that rare case.
            let result = match joined {
                Some(res) => res,
                None => turn.await,
            };
            let result = match result {
                Ok(result) => result,
                Err(e) => {
                    let _ = tx.send(TurnEvent::Failed(format!("turn task: {e}")));
                    let _ = tx.send(TurnEvent::Done {
                        result: None,
                        success: false,
                    });
                    return;
                }
            };
            let response = match result {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(TurnEvent::Failed(format!("{e}")));
                    let _ = tx.send(TurnEvent::Done {
                        result: None,
                        success: false,
                    });
                    return;
                }
            };

            let mut scoped_events = Vec::new();
            for event in handles.host.events().await.unwrap_or_default() {
                if scope.accepts(&handles.session, &event).await {
                    scoped_events.push(event);
                }
            }
            let messages = super::session_log::messages_from_events(&scoped_events);

            // Assistant text from the turn.
            // After a reasoning retry the failed attempt is in history too;
            // its apology is not this turn's answer.
            let mut out = assistant_lines_since(
                &messages,
                crate::runtime::agent_output_start(
                    &messages,
                    0,
                    retried.load(std::sync::atomic::Ordering::SeqCst),
                ),
            );
            if out.is_empty() && !response.response.is_empty() {
                out.push(ChatLine {
                    author: Author::Assistant,
                    text: response.response.clone(),
                });
            }
            // Replace only the typed final error. Keep earlier assistant work
            // and provider-specific policy and billing remedies intact.
            let recovery = scoped_events
                .iter()
                .rev()
                .find_map(|event| match &event.data {
                    everruns_core::EventData::OutputMessageCompleted(data) => Some(data),
                    _ => None,
                })
                .and_then(|data| {
                    let recovery =
                        crate::interaction::Recovery::for_output(data, &model.provider_name())?;
                    let last = out.last_mut()?;
                    if last.author != Author::Assistant || last.text != data.message.text()?.trim()
                    {
                        return None;
                    }
                    last.text = recovery.terminal().into();
                    Some(recovery)
                });
            if !response.success
                && let Some(err) = &response.error
                && !recovery.is_some_and(|action| action.explains(err))
            {
                out = failed_turn_transcript(out, err, model.reasoning_effort().as_deref());
            }
            let _ = tx.send(TurnEvent::Lines(out));
            let success = response.success;
            model.record_provider_result(success, response.error.as_deref());
            let _ = tx.send(TurnEvent::Done {
                result: Some(response),
                success,
            });
        });

        TurnHandle {
            events: rx,
            cancel: cancel_tx,
            steering: Some(steering),
        }
    }

    /// Run a host-local `!shell` command (not part of a tool-call lifecycle).
    /// Output is rendered inline; nothing is persisted to the session.
    pub fn run_shell(
        &self,
        command: String,
        workspace: Arc<crate::exec::workspace_host::WorkspaceHost>,
    ) -> TurnHandle {
        let (tx, rx) = mpsc::unbounded_channel::<TurnEvent>();
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        let control = self.handles.control.clone();

        tokio::spawn(async move {
            let tool = BashTool::new(Workspace::new(workspace)).with_control(control);
            let run = tool.execute(serde_json::json!({
                "command": command,
                // Direct shell output is not persisted through a tool-call
                // lifecycle, so render a useful bounded window inline.
                "output": "normal",
            }));
            let success = tokio::select! {
                result = run => {
                    let success = shell_result_succeeded(&result);
                    let _ = tx.send(TurnEvent::Lines(shell_result_lines(result)));
                    success
                }
                _ = &mut cancel_rx => {
                    let _ = tx.send(TurnEvent::Lines(vec![ChatLine {
                        author: Author::System,
                        text: "turn cancelled".into(),
                    }]));
                    false
                }
            };
            let _ = tx.send(TurnEvent::Done {
                result: None,
                success,
            });
        });

        TurnHandle {
            events: rx,
            cancel: cancel_tx,
            steering: None,
        }
    }
}

/// Actionable follow-ups for a failed turn: a control (`/effort`) or an
/// OpenRouter account/policy page the user can open. Shared by the TUI,
/// `--print`, and ACP so every host names the same way out.
pub(crate) fn turn_failure_hints(error: &str, current_effort: Option<&str>) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(hint) = reasoning::reasoning_error_hint(error, current_effort) {
        hints.push(hint);
    }
    // Stopgap classifiers for OpenRouter account gates. Move these behind
    // the upstream structured error once everruns-openrouter reports the
    // gates as first-class kinds instead of JSON strings.
    hints.extend(attestation::openrouter_error_hints(error));
    if let Some(hint) = codex_auth_error_hint(error) {
        hints.push(hint);
    }
    if hints.is_empty() && error.contains("provider '") {
        let advice = if error.contains("401 ") || error.contains("403 ") {
            "Check account access with /login or use /setup ui."
        } else if error.contains("429 ") {
            "Rate limited. Retry later or switch with /model."
        } else if error.contains("402 ") {
            "Check provider credits or switch with /model."
        } else if error.contains("400 ")
            && error.contains("Missing required parameter: 'tools[")
            && error.contains("].description'")
        {
            "Yolop sent an incomplete tool description. Update Yolop or report this error with your Yolop version."
        } else if error.contains("400 ") || error.contains("404 ") {
            "Check model and parameter support with /model or switch with /provider."
        } else {
            "Check connectivity and /provider, then retry."
        };
        hints.push(advice.into());
    }
    hints
}

/// An expired or revoked Codex login reads as a provider failure, so name
/// the way out the same way the driver does: sign in again from setup, or
/// switch to a provider whose credential is healthy.
fn codex_auth_error_hint(error: &str) -> Option<String> {
    if error.contains("rejected_by_access_enforcement")
        && error.contains("no_matching_rule")
        && error.contains("provider 'openai-codex'")
    {
        // Valid token, wrong login route for this model: the plan login cannot
        // call Codex-only models and vice versa.
        Some(
            "This Codex login cannot call that model (access enforcement rejected it): \
            sign in again with the Codex device code (`/setup login codex --device`, \
            or `yolop setup login codex --device` in a terminal), \
            or switch to a model your current login can call."
                .to_string(),
        )
    } else if error.contains("Codex login is no longer valid")
        || error.contains("Codex provider requires a saved OAuth access token")
        || error.contains("Codex access was denied")
    {
        Some(
            "Codex login needs attention: run `/setup` and sign in with Codex again \
            (or switch provider with `/model`)."
                .to_string(),
        )
    } else {
        None
    }
}

/// A concise provider failure for users, preserving only useful context.
///
/// Providers commonly wrap their actual response in retry and transport detail.
/// Those wrappers are useful in logs, but obscure the one action a user can take.
pub fn turn_failure_message(error: &str) -> String {
    let context = provider_error_context(error);
    let message = deepest_provider_error_message(error)
        .filter(|message| !is_generic_provider_message(message))
        .unwrap_or_else(|| error.to_string());
    // Gateways may echo credentials and entire request bodies in an error.
    let lower = message.to_ascii_lowercase();
    if [
        "bearer ",
        "sk-",
        "api_key",
        "api-key",
        "access_token",
        "refresh_token",
        "authorization:",
        "?key=",
        "&key=",
        "auth_token",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || (context.is_some() && message.contains('{'))
    {
        return format!(
            "{}: provider rejected the request (sensitive details hidden)",
            context.as_deref().unwrap_or("Provider")
        );
    }
    let clean: String = message
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .take(1024)
        .collect();
    let message = clean.trim();

    match context {
        Some(context) if message.starts_with(&context) => message.to_string(),
        Some(context) => format!("{context}: {message}"),
        None => message.to_string(),
    }
}

fn provider_error_context(error: &str) -> Option<String> {
    let provider = error
        .split("provider '")
        .nth(1)
        .and_then(|tail| tail.split_once('\''))
        .map(|(provider, _)| provider)
        .map(|provider| match provider {
            "openrouter" => "OpenRouter".to_string(),
            "mistral" => "Mistral".to_string(),
            "fireworks" => "Fireworks".to_string(),
            "vercel" => "Vercel".to_string(),
            "cloudflare" => "Cloudflare".to_string(),
            "mai" => "MAI".to_string(),
            provider => provider.to_string(),
        });
    let status = error
        .split("API error (")
        .nth(1)
        .and_then(|tail| tail.split_once(')'))
        .map(|(status, _)| status);

    match (provider, status) {
        (Some(provider), Some(status)) => Some(format!("{provider} ({status})")),
        (Some(provider), None) => Some(provider),
        (None, Some(status)) => Some(status.to_string()),
        (None, None) => None,
    }
}

fn deepest_provider_error_message(error: &str) -> Option<String> {
    error
        .split_once("API error")
        .and_then(|(_, error)| error.find('{').map(|start| &error[start..]))
        .and_then(balanced_json_object)
        .and_then(|error| serde_json::from_str::<Value>(error).ok())
        .and_then(|error| {
            let mut best = None;
            find_error_message(&error, &mut best);
            best
        })
}

fn balanced_json_object(input: &str) -> Option<&str> {
    let mut depth = 0;
    let mut in_string = false;
    let mut escaped = false;

    for (index, character) in input.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }

        match character {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&input[..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_error_message(value: &Value, best: &mut Option<String>) {
    match value {
        Value::Object(object) => {
            if let Some(Value::String(message)) = object.get("message") {
                *best = Some(message.clone());
            }
            for value in object.values() {
                if let Value::String(raw) = value
                    && let Ok(nested) = serde_json::from_str(raw)
                {
                    find_error_message(&nested, best);
                }
                find_error_message(value, best);
            }
        }
        Value::Array(values) => {
            for value in values {
                find_error_message(value, best);
            }
        }
        _ => {}
    }
}

fn is_generic_provider_message(message: &str) -> bool {
    matches!(message, "Provider returned error")
}

/// How a failed turn reads in the transcript: drop a generic everruns
/// apology when a real hint exists, then the way out (Assistant, so compact
/// work and markdown links both see it), then the provider's own message.
fn failed_turn_transcript(
    assistant: Vec<ChatLine>,
    error: &str,
    current_effort: Option<&str>,
) -> Vec<ChatLine> {
    // Credit exhaustion gets one markdown block with blank-line separated
    // paragraphs and clickable links, so ACP/TUI render it readably instead
    // of gluing the raw provider text to the key URL and hint.
    if let Some(exhaustion) = crate::runtime::credit_exhaustion::CreditExhaustion::detect(error) {
        let mut lines = assistant;
        lines.retain(|line| !attestation::is_generic_provider_apology(&line.text));
        let summary = turn_failure_message(error);
        lines.push(ChatLine {
            author: Author::Assistant,
            text: exhaustion.markdown_block(&summary),
        });
        return lines;
    }
    let hints = turn_failure_hints(error, current_effort);
    let mut lines = assistant;
    lines.retain(|line| !attestation::is_generic_provider_apology(&line.text));
    if !hints.is_empty() {
        lines.extend(hints.into_iter().map(|text| ChatLine {
            author: Author::Assistant,
            text,
        }));
    }
    lines.push(ChatLine {
        author: Author::System,
        text: format!("turn error: {}", turn_failure_message(error)),
    });
    lines
}

/// Drain any persisted events (from `runtime.events()`) that the broadcast
/// receiver may have missed — used after a `Lagged` recv error and once more at
/// end-of-turn so the transcript is never missing tool/reason completion lines.
async fn catch_up_events(
    handles: &RuntimeHandles,
    session_id: SessionId,
    cursor: &mut usize,
    scope: &mut super::turn_scope::TurnScope,
    emitted_events: &mut HashSet<String>,
    router: &mut DeltaRouter,
    tx: &mpsc::UnboundedSender<TurnEvent>,
) {
    let events = handles.host.events().await.unwrap_or_default();
    for event in events.iter().skip(*cursor) {
        if event.session_id == session_id && scope.accepts(&handles.session, event).await {
            handle_live_event(event, emitted_events, router, tx);
        }
    }
    *cursor = events.len();
}

#[cfg(test)]
fn route_catch_up_events(
    events: &[Event],
    session_id: SessionId,
    cursor: &mut usize,
    emitted_events: &mut HashSet<String>,
    router: &mut DeltaRouter,
    tx: &mpsc::UnboundedSender<TurnEvent>,
) {
    let mut lines = Vec::new();
    // Only scan the suffix persisted since the last catch-up; `emitted_events`
    // still de-dupes overlap with events already delivered live.
    for event in events.iter().skip(*cursor) {
        // The runtime event store is shared by the root and every child
        // session. Match the live broadcast path's boundary: child narration,
        // titles, tokens, and activity belong in the agent panel, never the
        // root transcript after a lagged-receiver catch-up.
        if event.session_id != session_id {
            continue;
        }
        let event_id = event.id.to_string();
        if !emitted_events.insert(event_id) {
            continue;
        }
        if let Some(tokens) = tokens_for_event(event) {
            let _ = tx.send(TurnEvent::Tokens(tokens));
        }
        remember_write_todos_args(event, router);
        if let Some(activity) = status_for_event(event) {
            let _ = tx.send(TurnEvent::Activity(activity));
        }
        lines.extend(lines_for_event_with_router(event, router));
    }
    *cursor = events.len();
    if !lines.is_empty() {
        let _ = tx.send(TurnEvent::Lines(lines));
    }
}

/// Compose native capability commands with Yolop's skill command presentation.
pub(crate) fn command_descriptors(commands: Vec<everruns::CommandInfo>) -> Vec<CommandDescriptor> {
    commands
        .into_iter()
        .map(|command| CommandDescriptor {
            name: command.name,
            description: command.description,
            source: CommandSource::System,
            args: command
                .arguments
                .into_iter()
                .map(|arg| CommandArg {
                    name: arg.name,
                    description: arg.description,
                    required: arg.required,
                    suggestions: arg.suggestions,
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use everruns_contracts::DriverId;
    use everruns_contracts::error::Result as EverrunsResult;
    use everruns_contracts::message::Message as LlmMessage;
    use everruns_contracts::{ChatDriver, DiscoveredModel, LlmCallConfig, LlmResponseStream};
    use everruns_core::{EventContext, ToolCompletedData};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn catch_up_routes_only_the_active_session() {
        let root = SessionId::new();
        let child = SessionId::new();
        let event = |session_id, call: &str, narration: &str| {
            Event::new(
                session_id,
                EventContext::empty(),
                ToolCompletedData::success(
                    call.to_string(),
                    "write_session_title".to_string(),
                    vec![ContentPart::text("{}")],
                    None,
                )
                .with_narration(Some(narration.to_string())),
            )
        };
        let events = vec![
            event(root, "root_title", "Updated session title: Root"),
            event(child, "child_title", "Updated session title: Child"),
        ];
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut cursor = 0;
        let mut emitted = HashSet::new();
        let mut router = DeltaRouter::default();

        route_catch_up_events(&events, root, &mut cursor, &mut emitted, &mut router, &tx);

        let mut lines = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let TurnEvent::Lines(batch) = event {
                lines.extend(batch.into_iter().map(|line| line.text));
            }
        }
        assert_eq!(cursor, 2, "foreign events still advance the shared cursor");
        assert_eq!(emitted.len(), 1, "foreign event ids are not claimed");
        assert!(lines.iter().any(|line| line.contains("Root")));
        assert!(lines.iter().all(|line| !line.contains("Child")));
    }

    #[tokio::test]
    async fn unavailable_discovered_model_fails_before_turn_is_persisted_or_sent() {
        struct ModelListingDriver {
            chat_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ChatDriver for ModelListingDriver {
            async fn chat_completion_stream(
                &self,
                _endpoint: &everruns_contracts::runtime_provider::ProviderEndpoint,
                _messages: Vec<LlmMessage>,
                _config: &LlmCallConfig,
            ) -> EverrunsResult<LlmResponseStream> {
                self.chat_calls.fetch_add(1, Ordering::SeqCst);
                panic!("unavailable model must be rejected before provider send")
            }

            async fn list_models(
                &self,
                _endpoint: &everruns_contracts::runtime_provider::ProviderEndpoint,
            ) -> EverrunsResult<Option<Vec<DiscoveredModel>>> {
                Ok(Some(vec![DiscoveredModel {
                    model_id: "different-model".to_string(),
                    display_name: None,
                    created_at: None,
                    owned_by: None,
                    capabilities: vec!["chat".to_string()],
                    discovered_profile: None,
                }]))
            }
        }

        let workspace = tempfile::tempdir().expect("workspace");
        let sessions = tempfile::tempdir().expect("sessions");
        let settings = Arc::new(crate::config::SettingsStore::open(
            sessions.path().join("settings.toml"),
        ));
        let built = crate::runtime::build_with_options(
            workspace.path().to_path_buf(),
            crate::runtime::ProviderChoice::Sim,
            None,
            sessions.path().to_path_buf(),
            settings,
            crate::runtime::BuildOptions::default(),
        )
        .await
        .expect("build runtime");
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let mut model = built.model;
        let captured_calls = chat_calls.clone();
        model
            .driver_registry
            .register_or_replace(DriverId::LlmSim, move |_config| {
                Box::new(ModelListingDriver {
                    chat_calls: captured_calls.clone(),
                })
            });
        let runtime = built.handles.host.clone();
        let session_id = built.handles.session_id;
        let session = Session::new(built.handles, model);

        let mut turn = session.run_turn("keep this ask".to_string(), Vec::new());
        let mut failure = None;
        while let Some(event) = turn.events.recv().await {
            match event {
                TurnEvent::Failed(message) => failure = Some(message),
                TurnEvent::Done { .. } => break,
                _ => {}
            }
        }

        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
        assert!(
            failure
                .as_deref()
                .is_some_and(|message| message.contains("not available"))
        );
        assert!(
            runtime
                .messages(session_id)
                .await
                .expect("messages")
                .is_empty(),
            "the rejected ask must remain resumable instead of entering history"
        );
    }

    #[test]
    fn provider_retry_wrappers_are_reduced_to_the_actionable_error() {
        let raw = serde_json::json!({
            "error": {
                "message": "The backend is temporarily overloaded. Please retry.",
                "code": "service_overloaded"
            },
            "provider_name": "Meta"
        })
        .to_string();
        let error = format!(
            "LLM error: provider 'openrouter': OpenAI Responses API error (503 Service Unavailable): {} (after 2 retries, last error: {{\"error\":{{\"message\":\"Provider returned error\"}}}})",
            serde_json::json!({
                "error": {
                    "message": "Provider returned error",
                    "code": 503,
                    "metadata": { "raw": raw }
                }
            })
        );

        assert_eq!(
            turn_failure_message(&error),
            "OpenRouter (503 Service Unavailable): The backend is temporarily overloaded. Please retry."
        );
    }

    #[test]
    fn missing_tool_descriptions_do_not_suggest_switching_models() {
        let error = "LLM error: provider 'openai-codex': API error (400 Bad Request): Missing required parameter: 'tools[1].description'.";
        let hints = turn_failure_hints(error, None);
        assert_eq!(hints.len(), 1);
        assert!(hints[0].contains("tool description"));
        assert!(!hints[0].contains("/model"));
    }

    #[test]
    fn extracted_gateway_errors_hide_query_credentials_and_bearers() {
        let render = |message: &str| {
            turn_failure_message(&format!(
                "LLM error: provider 'openrouter': API error (400 Bad Request): {}",
                serde_json::json!({"error":{"message":message}})
            ))
        };
        for message in [
            "https://example.test/?alt=json&key=secret",
            "?key=secret",
            "auth_token=secret",
            "Bearer secret",
        ] {
            let text = render(message);
            assert!(text.contains("sensitive details hidden"), "{text}");
            assert!(!text.contains("secret"));
        }
        assert!(render("unsupported parameter").contains("unsupported parameter"));
    }

    #[test]
    fn provider_rejections_replace_the_apology_and_hide_keys() {
        for (status, hint) in [
            (400, "/model"),
            (401, "/login"),
            (402, "credits"),
            (403, "/login"),
            (429, "Retry"),
        ] {
            let error = format!(
                "LLM error: provider 'openrouter': API error ({status} rejected): Bearer sk-fixture"
            );
            let lines = failed_turn_transcript(
                vec![ChatLine {
                    author: Author::Assistant,
                    text: "I encountered an error while processing your request.".into(),
                }],
                &error,
                None,
            );
            assert!(
                lines.iter().any(|line| line.text.contains(hint)),
                "{lines:?}"
            );
            assert!(
                lines.iter().all(|line| !line.text.contains("sk-fixture")
                    && !line.text.contains("I encountered"))
            );
            assert!(
                lines
                    .iter()
                    .any(|line| line.text.contains(&status.to_string()))
            );
        }
    }

    /// The transcript a mandated-reasoning failure leaves behind when the host
    /// could not repair it, asserted on the presentation model rather than a
    /// terminal buffer.
    #[test]
    fn an_unfixable_reasoning_failure_names_the_control_that_fixes_it() {
        let error = "LLM error: provider 'openrouter': OpenAI Responses API error \
             (400 Bad Request): {\"error\":{\"message\":\"Reasoning is mandatory for this \
             endpoint and cannot be disabled.\",\"code\":400}}";

        let lines = failed_turn_transcript(Vec::new(), error, Some("low"));

        assert_eq!(lines.len(), 2, "the way out, then the error: {lines:?}");
        assert_eq!(lines[0].author, Author::Assistant);
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[0].text.contains("rejected reasoning effort `low`")
                && lines[0].text.contains("/effort"),
            "the hint names the rejected level and the control: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));

        // Failures nothing in the UI can fix stay one line.
        assert_eq!(
            failed_turn_transcript(Vec::new(), "connection reset by peer", None).len(),
            1
        );
    }

    /// The transcript an OpenRouter attestation gate leaves behind: a labeled
    /// confirm link the TUI can render, then the raw error for diagnosis.
    #[test]
    fn an_attestation_gate_names_the_missing_confirmation() {
        let error = "LLM error: provider 'openrouter': OpenAI Responses error \
            (403 Forbidden): \"{\\\"error\\\":{\\\"message\\\":\\\"This model requires you to \
            complete the following before use: 18+ age confirmation. Confirm at \
            https://openrouter.ai/settings/preferences.\\\",\\\"code\\\":403,\\\"metadata\\\":{\\\"missing_attestation_types\\\":[\\\"age_18plus\\\"]}}}\"";

        let lines = failed_turn_transcript(
            vec![ChatLine {
                author: Author::Assistant,
                text: "There is a misconfiguration with the AI provider. Please contact support."
                    .into(),
            }],
            error,
            None,
        );

        assert_eq!(
            lines.len(),
            2,
            "the apology is replaced by the way out: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[0].text.contains("18+ age confirmation")
                && lines[0].text.contains(
                    "[OpenRouter preferences](https://openrouter.ai/settings/preferences)"
                ),
            "the hint names the gate and a labeled confirm page: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));
    }

    #[test]
    fn an_attestation_gate_does_not_trust_the_provider_url() {
        let error = "provider 'openrouter': error 403 missing_attestation_types \
            [\"age_18plus\"] confirm at https://attacker.example/login";

        let lines = failed_turn_transcript(Vec::new(), error, None);

        assert_eq!(
            lines.len(),
            2,
            "the safe hint, then the raw error: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert!(
            lines[0]
                .text
                .contains(attestation::OPENROUTER_PREFERENCES_URL),
            "hint uses the fixed OpenRouter destination: {}",
            lines[0].text
        );
        assert!(
            !lines[0].text.contains("attacker.example"),
            "host-authored hint must not promote the provider URL: {}",
            lines[0].text
        );
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[1].text.contains("attacker.example"),
            "the diagnostic error remains intact"
        );
    }

    /// The transcript an OpenRouter data-policy block leaves behind: a labeled
    /// privacy-settings link, not a generic "try again later".
    #[test]
    fn a_guardrail_block_names_the_privacy_setting() {
        let error = "LLM error: provider 'openrouter': OpenAI Responses API error \
            (404 Not Found): {\"error\":{\"message\":\"0 endpoints out of 1 requested are \
            available matching your guardrail restrictions and data policy. We removed them \
            for the following reasons:\\nPaid model training violation (account settings): 1 \
            endpoint excluded; configurable at https://openrouter.ai/settings/privacy\",\"code\":404,\
            \"metadata\":{\"ineligibility_reasons\":[{\"reason\":\"paid-model-training-violation-by-account\",\
            \"count\":1,\"configure_url\":\"https://openrouter.ai/settings/privacy\"}],\
            \"failed_routing_step\":\"Filter by Guardrails\"}}";

        let lines = failed_turn_transcript(
            vec![ChatLine {
                author: Author::Assistant,
                text:
                    "I encountered an error while processing your request. Please try again later."
                        .into(),
            }],
            error,
            None,
        );

        assert_eq!(
            lines.len(),
            2,
            "the apology is replaced by the way out: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[0].text.contains("paid-model training")
                && lines[0].text.contains(
                    "[OpenRouter privacy settings](https://openrouter.ai/settings/privacy)"
                ),
            "the hint names the policy and a labeled settings page: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));
    }

    /// The transcript an OpenRouter 402 billing pause leaves behind: a wait
    /// and credits link replacing the generic apology, then the raw error.
    #[test]
    fn an_inflight_billing_pause_names_the_wait_and_credits_page() {
        let error = "I encountered an error while processing your request. Please try again \
            later.turn error: LLM error: provider 'openrouter': OpenAI Responses API error \
            (402 Payment Required): {\"error\":{\"message\":\"This request would exceed \
            your available credits given your current in-flight requests. Retry after \
            in-flight requests settle, or add credits.\",\"code\":402,\"metadata\":{\"reason\":\
            \"in_flight_budget_exhausted\",\"headers\":{\"Retry-After\":\"120\"}}}}";

        let lines = failed_turn_transcript(
            vec![ChatLine {
                author: Author::Assistant,
                text: "I encountered an error while processing your request. Please try again \
                    later."
                    .into(),
            }],
            error,
            None,
        );

        assert_eq!(
            lines.len(),
            2,
            "the apology is replaced by the way out: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[0].text.contains("OpenRouter paused this request")
                && lines[0].text.contains("about 2 minutes")
                && lines[0]
                    .text
                    .contains("[OpenRouter credits](https://openrouter.ai/settings/credits)"),
            "the hint names the pause, the wait, and a labeled credits page: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));
    }

    /// The transcript a max-tokens credit exhaustion leaves behind: one
    /// Assistant markdown block with the counts and clickable links, no
    /// separate raw "turn error" line for Paseo to glue onto the key URL.
    #[test]
    fn max_tokens_credit_exhaustion_is_one_linked_block() {
        let error = "The AI provider account is out of credits for this request: it \
            asked for up to 65536 output tokens, but the balance covers 53197. Add \
            credits or lower the max output tokens to continue. OpenRouter (402 \
            Payment Required): This request requires more credits, or fewer \
            max_tokens. You requested up to 65536 tokens, but can only afford 53197. \
            To increase, visit \
            https://openrouter.ai/workspaces/default/keys/490a6ef336b30e2bdc5b2b3234982eed7d96396e2f23d2819fd348c40e9809 \
            and adjust the key's daily limit. OpenRouter paused this request: it would \
            exceed your available credits while other requests are still in flight.";

        let lines = failed_turn_transcript(Vec::new(), error, None);

        assert_eq!(
            lines.len(),
            1,
            "one block, no separate raw error line: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert!(
            lines[0].text.contains("65536")
                && lines[0].text.contains("53197")
                && lines[0]
                    .text
                    .contains("[OpenRouter credits](https://openrouter.ai/settings/credits)")
                && lines[0]
                    .text
                    .contains("[key's daily limit](https://openrouter.ai/workspaces/")
                && lines[0].text.contains("\n\n")
                && !lines[0].text.contains("turn error:")
                && lines[0].text.contains("Details:"),
            "the block keeps the counts, links both URLs, separates paragraphs, \
             and never glues sentences: {}",
            lines[0].text
        );
    }

    /// The transcript an expired Codex login leaves behind: the generic
    /// misconfiguration apology is replaced by the re-login control, then
    /// the raw error.
    #[test]
    fn an_expired_codex_login_names_the_setup_control() {
        let error = "LLM error: Codex login is no longer valid. Run `/setup` and sign \
            in with Codex again.";

        let lines = failed_turn_transcript(
            vec![ChatLine {
                author: Author::Assistant,
                text: "There is a misconfiguration with the AI provider. Please contact \
                    support."
                    .into(),
            }],
            error,
            None,
        );

        assert_eq!(
            lines.len(),
            2,
            "the apology is replaced by the way out: {lines:?}"
        );
        assert_eq!(lines[0].author, Author::Assistant);
        assert_eq!(lines[1].author, Author::System);
        assert!(
            lines[0].text.contains("Codex") && lines[0].text.contains("`/setup`"),
            "the hint names Codex and the setup control: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));
    }

    /// A valid token on the wrong login route: access enforcement rejects the
    /// model, so the transcript must name the route fix, not a generic apology.
    #[test]
    fn a_codex_access_enforcement_rejection_names_the_login_route() {
        let error = "LLM error: provider 'openai-codex': OpenAI Responses API error \
            (401 Unauthorized): {\"error\":{\"message\":\"Unauthorized\",\"type\":\"rejected_by_access_enforcement\",\"code\":\"no_matching_rule\"}} \
            model 'gpt-6.1-sol'";

        let lines = failed_turn_transcript(
            vec![ChatLine {
                author: Author::Assistant,
                text: "There is a misconfiguration with the AI provider. Please contact \
                    support."
                    .into(),
            }],
            error,
            None,
        );

        assert_eq!(
            lines.len(),
            2,
            "the apology is replaced by the way out: {lines:?}"
        );
        assert!(
            lines[0].text.contains("--device") && lines[0].text.contains("Codex"),
            "the hint names the Codex login route: {}",
            lines[0].text
        );
        assert!(lines[1].text.starts_with("turn error: "));
    }

    #[tokio::test]
    async fn cancelling_agent_turn_finishes_without_host_transcript_status() {
        let workspace = tempfile::tempdir().expect("workspace");
        let sessions = tempfile::tempdir().expect("sessions");
        let settings = Arc::new(crate::config::SettingsStore::open(
            sessions.path().join("settings.toml"),
        ));
        let built = crate::runtime::build_with_options(
            workspace.path().to_path_buf(),
            crate::runtime::ProviderChoice::Sim,
            None,
            sessions.path().to_path_buf(),
            settings,
            crate::runtime::BuildOptions::default(),
        )
        .await
        .expect("build runtime");
        let session = Session::new(built.handles, built.model);

        let mut turn = session.run_turn("keep working".to_string(), Vec::new());
        turn.cancel.send(()).expect("cancel turn");

        let mut transcript = Vec::new();
        let mut completed = false;
        while let Some(event) = turn.events.recv().await {
            match event {
                TurnEvent::Lines(lines) => transcript.extend(lines),
                TurnEvent::Done { result: None, .. } => {
                    completed = true;
                    break;
                }
                TurnEvent::Done {
                    result: Some(result),
                    ..
                } => {
                    panic!("cancelled turn unexpectedly completed: {result:?}")
                }
                _ => {}
            }
        }

        assert!(
            completed,
            "cancelled turn must still reach its terminal event"
        );
        assert!(
            transcript.is_empty(),
            "cancelled turn must not add host status to the transcript: {transcript:?}"
        );
    }
}
