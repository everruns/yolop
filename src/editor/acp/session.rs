//! One yolop session behind the shared ACP server.

use crate::session_state::checkpoint::RestoreMode;
use everruns::hosting::SessionHosting;
use everruns_core::RuntimeMessage;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use everruns::acp::agent_client_protocol::Error as AcpError;
use everruns::acp::agent_client_protocol::v1::schema::{
    Meta, SessionConfigId, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOption, SessionModeState,
};
use everruns::acp::host::{
    AcpCommand, AcpSession, ClientHandle, CommandCall, EventFeed, FeedItem, HostError, TurnFailure,
    TurnRequest, TurnText, Wake, WakeSource,
};
use everruns_contracts::typed_id::MessageId;
use everruns_core::command::{CommandDescriptor, CommandSource};
use everruns_core::events::Event;
use everruns_core::session_services::SessionScheduleStore;
use everruns_core::session_task::{SessionTask, SessionTaskRegistry, TASK_KIND_MONITOR};
use everruns_core::{ContentPart, InputMessage};
use serde_json::json;
use tokio::sync::broadcast;

use super::host::{SetupPage, meta};
use super::words::Words;
use super::{commands, modes};
use crate::capabilities::herdr::HerdrState;
use crate::capabilities::model_discovery;
use crate::config::SettingsStore;
use crate::exec::worktree::WorktreeManager;
use crate::runtime::background_wake::{
    WakeHandoff, WakeMessage, WakeReceiver, coalesce_pending_wakes, completion_already_observed,
    input_for_wake, task_handoff,
};
use crate::runtime::credit_exhaustion::CreditExhaustion;
use crate::runtime::session::{command_descriptors, turn_failure_hints, turn_failure_message};
use crate::runtime::{BuiltRuntime, ModelState, RuntimeHandles};
use crate::session_state::task_completion;

const MODEL_CONFIG_ID: &str = "model";
/// The model option's value while no model is picked.
const SETUP_MODEL: &str = "setup";
const REASONING_EFFORT_CONFIG_ID: &str = "reasoning_effort";
/// The approval level as a `mode`-category option. ACP v2 removed session
/// modes for exactly this, and v1 clients that understand config options
/// prefer them over `modes`, which v1 keeps sending for older clients.
const MODE_CONFIG_ID: &str = "mode";

/// Names an admitted message whose turn [`RuntimeHandles::execute_input`]
/// should wait for instead of sending the message again.
const OBSERVE_ADMISSION: &str = "yolop.observe_admission";

pub(super) struct YolopSession {
    quiet: AtomicBool,
    handles: RuntimeHandles,
    model: ModelState,
    settings: Arc<SettingsStore>,
    worktree: Arc<WorktreeManager>,
    setup: Arc<SetupPage>,
    readiness: Arc<Readiness>,
    /// The latest message sent before a model was ready. Kept in memory only.
    draft: Mutex<Option<InputMessage>>,
    /// What the runtime listed while it started; read once.
    startup_commands: Mutex<Option<Vec<CommandDescriptor>>>,
    skill_commands: Vec<CommandDescriptor>,
    background: Arc<Background>,
    wakes: Mutex<Option<WakeReceiver>>,
}

/// Whether the session can send a message to a model.
struct Readiness {
    /// Off for scripted replies, which answer without a provider.
    implicit_setup: bool,
    model: ModelState,
    settings: Arc<SettingsStore>,
}

impl Readiness {
    fn needs_setup(&self) -> bool {
        self.implicit_setup
            && (self.model.provider_name() == "llmsim"
                || self
                    .model
                    .provider_choice()
                    .model_with_provider(&self.settings.snapshot())
                    .is_err())
    }

    fn connected(&self) -> bool {
        model_discovery::any_provider_connected(&self.settings.snapshot())
    }
}

/// Background work of a session, shared with its wake source.
struct Background {
    readiness: Arc<Readiness>,
    handles: RuntimeHandles,
    settings: Arc<SettingsStore>,
    registry: Arc<dyn SessionTaskRegistry>,
    schedules: Arc<dyn SessionScheduleStore>,
    /// Task ids already surfaced to the client (wake notice, wake turn, or
    /// next-turn reconcile), so the reconcile backstop never repeats them.
    reported: Mutex<HashSet<String>>,
}

impl YolopSession {
    async fn live_tasks(&self) -> Result<Vec<SessionTask>, HostError> {
        Ok(self
            .background
            .tasks()
            .await?
            .into_iter()
            .filter(|task| !task.state.is_terminal())
            .collect())
    }

    async fn cancel_tasks(&self, live: &[SessionTask]) -> Result<usize, HostError> {
        let Background {
            registry,
            schedules,
            ..
        } = self.background.as_ref();
        for task in live {
            if task.kind == TASK_KIND_MONITOR {
                crate::capabilities::monitor_cancel::cancel_monitor_task(
                    task,
                    registry.as_ref(),
                    schedules.as_ref(),
                )
                .await?;
            } else if task.cancel_requested_at.is_none() {
                registry.request_cancel(task.session_id, &task.id).await?;
            }
        }
        Ok(live.len())
    }

    pub fn new(built: BuiltRuntime, setup: Arc<SetupPage>) -> Self {
        let readiness = Arc::new(Readiness {
            implicit_setup: setup.factory.implicit_setup(),
            model: built.model.clone(),
            settings: built.settings.clone(),
        });
        Self {
            readiness: readiness.clone(),
            draft: Mutex::new(None),
            quiet: AtomicBool::new(false),
            background: Arc::new(Background {
                readiness,
                handles: built.handles.clone(),
                settings: built.settings.clone(),
                registry: built.task_registry,
                schedules: built.task_schedule_store,
                reported: Mutex::new(HashSet::new()),
            }),
            handles: built.handles,
            model: built.model,
            settings: built.settings,
            worktree: built.worktree,
            setup,
            startup_commands: Mutex::new(Some(built.startup.capability_commands)),
            skill_commands: built.startup.skill_commands,
            wakes: Mutex::new(Some(built.background_wake)),
        }
    }

    fn set_approval_mode(&self, id: &str) -> Result<(), AcpError> {
        let mode = modes::approval_mode_from_id(id)
            .ok_or_else(|| invalid_params(format!("unknown session mode `{id}`")))?;
        self.settings
            .set_approval_mode(mode)
            .map_err(|error| AcpError::internal_error().data(format!("set approval mode: {error}")))
    }

    async fn model_options(&self) -> Vec<SessionConfigOption> {
        let model = &self.model;
        let implicit_setup = self.readiness.implicit_setup;
        // Keep the editor's selected identity separate from turn readiness.
        // A disconnected selection is valid for local commands and effort changes.
        let current = model.provider_choice();
        let waiting = implicit_setup && current.provider_name() == "llmsim";
        let settings = self.settings.snapshot();
        let mut connected = false;
        let mut choices = model
            .model_options()
            .await
            .into_iter()
            .filter(|(_, _, group)| {
                !implicit_setup || !matches!(group.as_str(), "llmsim" | "local")
            })
            .map(|(value, name, group)| {
                let suffix = if model_discovery::provider_is_usable(&settings, &group) {
                    connected = true;
                    ""
                } else {
                    " (sign in required)"
                };
                SessionConfigSelectOption::new(value, format!("{group}: {name}{suffix}"))
            })
            .collect::<Vec<_>>();
        let selected = if waiting {
            let label = if connected {
                "Choose a model"
            } else {
                "Connect a provider"
            };
            choices.insert(0, SessionConfigSelectOption::new(SETUP_MODEL, label));
            SETUP_MODEL.to_string()
        } else {
            format!("{}:{}", current.provider_name(), current.model_id())
        };
        let mut options = vec![
            SessionConfigOption::select(
                SessionConfigId::new(MODEL_CONFIG_ID),
                "Model",
                selected,
                choices,
            )
            .category(SessionConfigOptionCategory::Model),
        ];
        let efforts = model.reasoning_effort_options();
        if !waiting && !efforts.is_empty() {
            let selected = model
                .reasoning_effort()
                .or_else(|| model.default_reasoning_effort())
                .unwrap_or_else(|| efforts[0].value.clone());
            let choices = efforts
                .into_iter()
                .map(|effort| SessionConfigSelectOption::new(effort.value, effort.label))
                .collect::<Vec<_>>();
            options.push(
                SessionConfigOption::select(
                    SessionConfigId::new(REASONING_EFFORT_CONFIG_ID),
                    "Reasoning effort",
                    selected,
                    choices,
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        options
    }

    /// Pick the model a sign-in made available, when the session waits for one.
    async fn activate_saved_model(&self, method: &str, client: &ClientHandle) {
        if !self.readiness.needs_setup() {
            return;
        }
        let settings = self.settings.snapshot();
        let provider = match method {
            "codex_browser" | "codex_device" => "codex",
            "openrouter_browser" => "openrouter",
            super::SETUP_PAGE_AUTH_METHOD => match settings.default_provider.as_deref() {
                Some(provider) => provider,
                None => return,
            },
            _ => return,
        };
        if provider == "llmsim" {
            return;
        }
        let Ok(resolved) = crate::runtime::resolve_for_settings(provider, &settings) else {
            return;
        };
        let value = format!("{provider}:{}", resolved.choice.model_id());
        if self.model.select_model_id(&value).await.is_ok() {
            let next = if self.draft.lock().unwrap().is_some() {
                " Use `/send` to send your saved message or type a new one to replace it."
            } else {
                ""
            };
            client.say(format!("Selected {value}.{next}"));
        } else {
            client.say("Choose a model in the model picker to finish setup.");
        }
    }

    /// Whether `/send` is ours: a skill of that name wins.
    fn sends_draft(&self, call: &CommandCall) -> bool {
        call.name == "send"
            && call.arguments.is_empty()
            && self.readiness.implicit_setup
            && !self.skill_commands.iter().any(|skill| skill.name == "send")
    }
}

fn internal_error(error: impl std::fmt::Display) -> AcpError {
    AcpError::internal_error().data(error.to_string())
}

fn invalid_params(message: impl Into<String>) -> AcpError {
    AcpError::invalid_params().data(message.into())
}

#[async_trait]
impl AcpSession for YolopSession {
    fn show_progress(&self) -> bool {
        !self.quiet.load(Ordering::Relaxed)
    }
    fn context_usage(&self, event: &Event) -> Option<(u64, u64)> {
        let used = match &event.data {
            everruns_core::EventData::ContextCompacted(data) => data.tokens_after?,
            _ => crate::event_usage::context_tokens_for_event(event)?.into(),
        };
        Some((
            used,
            crate::event_usage::context_window(&self.model)?.into(),
        ))
    }
    async fn child_events(
        &self,
        child: everruns_contracts::typed_id::SessionId,
    ) -> Result<Vec<Event>, HostError> {
        Ok(self.handles.host.session_events(child).await?)
    }
    async fn cancel_child(&self, task: &str) -> Result<(), HostError> {
        self.background
            .registry
            .request_cancel(self.handles.session_id, task)
            .await?;
        Ok(())
    }
    fn checkpoints(&self) -> std::collections::BTreeMap<i32, String> {
        self.handles.checkpoints.active_boundaries()
    }
    async fn rewind(&self, cursor: &str) -> Result<(), AcpError> {
        let manager = &self.handles.checkpoints;
        let boundary = manager
            .list()
            .into_iter()
            .find(|c| c.id == cursor)
            .ok_or_else(|| invalid_params("stale cursor"))?;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let live = self.live_tasks().await.map_err(internal_error)?;
                if live
                    .iter()
                    .any(|task| task.created_at < boundary.created_at)
                {
                    return Err(invalid_params(
                        "a task from before the rewind point is still running",
                    ));
                }
                if self.cancel_tasks(&live).await.map_err(internal_error)? == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Ok::<_, AcpError>(())
        })
        .await
        .map_err(|_| AcpError::internal_error())??;
        let preview = manager
            .prepare_rewind(cursor, RestoreMode::Conversation)
            .map_err(internal_error)?;
        manager
            .confirm(&preview.token)
            .await
            .map_err(internal_error)?;

        Ok(())
    }
    async fn fork_history(&self, until: Option<String>) -> Result<Vec<RuntimeMessage>, AcpError> {
        use everruns_core::RuntimeMessageRole;
        let mut messages = self
            .handles
            .host
            .messages(self.handles.session_id)
            .await
            .map_err(internal_error)?;
        if let Some(id) = until {
            let boundary = messages
                .iter()
                .position(|m| m.id.to_string() == id)
                .ok_or_else(|| invalid_params("stale cursor"))?;
            messages.truncate(boundary);
        }
        // The native seed API accepts conversation only. Do not carry over
        // tool calls without results, provider state, control flags or receipts.
        let history: Vec<_> = messages
            .into_iter()
            .filter_map(|m| {
                if m.is_turn_continuation() {
                    return None;
                }
                let mut copy = match m.role {
                    RuntimeMessageRole::User => RuntimeMessage::user(""),
                    RuntimeMessageRole::Agent => RuntimeMessage::assistant(""),
                    _ => return None,
                };
                copy.content = m
                    .content
                    .into_iter()
                    .filter(|part| matches!(part, ContentPart::Text(_) | ContentPart::Image(_)))
                    .collect();
                (!copy.content.is_empty()).then_some(copy)
            })
            .collect();
        if history.len() > 4096
            || serde_json::to_vec(&history).map_err(internal_error)?.len() > 4 * 1024 * 1024
        {
            return Err(invalid_params("fork exceeds native conversation limits"));
        }
        Ok(history)
    }
    async fn seed_history(&self, history: Vec<RuntimeMessage>) -> Result<(), HostError> {
        let host = &self.handles.host;
        if !history.is_empty() {
            if !host
                .profile
                .seed_history(self.handles.session_id, uuid::Uuid::new_v4(), history)
                .await?
            {
                return Err("fork destination is not empty".into());
            }
            host.synchronize().await?;
        }
        Ok(())
    }

    fn session(&self) -> &everruns::Session {
        &self.handles.session
    }

    fn workspace_root(&self) -> Option<PathBuf> {
        Some(self.worktree.active_root())
    }

    async fn opened(&self, client: ClientHandle) {
        let needs_setup = self.readiness.needs_setup();
        if self.readiness.implicit_setup && !needs_setup {
            return;
        }
        self.setup
            .offer(needs_setup, self.readiness.connected(), client)
            .await;
    }

    async fn reopened(&self, client: ClientHandle) {
        if self.readiness.needs_setup() {
            self.opened(client).await;
        }
    }

    async fn signed_in(&self, method_id: Option<&str>, client: &ClientHandle) {
        // A sign-in noticed from outside saved its provider as the default,
        // as the setup page does.
        let method = method_id.unwrap_or(super::SETUP_PAGE_AUTH_METHOD);
        self.activate_saved_model(method, client).await;
    }

    async fn close(&self) {
        // Same teardown contract as the TUI and `--print`: let the trace
        // extensions export their final events before the runtime drops and
        // their servers are killed.
        if let Err(error) = self.handles.host.stop_supervisor().await {
            tracing::warn!(%error, "session supervisor failed");
        }
        self.handles.flush_trace_exporters().await;
    }

    async fn watch_events(&self) -> Box<dyn EventFeed> {
        Box::new(LiveEvents(self.handles.events.subscribe()))
    }

    // Use the Framework's high-water mark for log_position. Durable
    // sequences keep their meaning across rewinds and transient diagnostics.
    async fn events_since(&self, position: u64) -> Result<Vec<Event>, HostError> {
        Ok(self
            .handles
            .host
            .events_after(i32::try_from(position)?)
            .await?)
    }

    fn prompt_input(&self, text: String, images: Vec<ContentPart>) -> InputMessage {
        self.model.input_message_with_images(text, images)
    }

    fn reject_prompt(&self, text: &str) -> Option<String> {
        commands::refuse_token(self.setup.factory.as_ref(), text)
    }

    async fn admit(&self, id: MessageId, input: InputMessage) -> Result<(), HostError> {
        self.handles.admit_input(id, input).await?;
        // A message that reaches the model replaces an unsent one.
        self.draft.lock().unwrap().take();
        Ok(())
    }

    fn holds_prompts(&self) -> bool {
        self.readiness.needs_setup()
    }

    async fn hold_prompt(&self, input: &InputMessage, client: &ClientHandle) -> bool {
        if !self.readiness.needs_setup() {
            self.draft.lock().unwrap().take();
            return false;
        }
        let replaced = self.draft.lock().unwrap().replace(input.clone()).is_some();
        let action = if replaced {
            "Replaced the previous unsent message."
        } else {
            "Message saved in this session."
        };
        let setup = if self.readiness.connected() {
            "Choose a model in the picker.".to_string()
        } else if let Some(url) = self.setup.factory.setup_page_url().await {
            self.setup.watch(client.clone());
            format!("[Connect a provider]({url}).")
        } else {
            "Run `/login openrouter` or `/login codex`.".to_string()
        };
        client.say(format!("{action} {setup} Then use `/send` to send it."));
        true
    }

    async fn before_prompt(&self) -> Vec<String> {
        self.background.unannounced().await
    }

    async fn run_turn(
        &self,
        turn: TurnRequest,
        say: &(dyn Fn(String) + Send + Sync),
    ) -> Result<everruns::Turn, HostError> {
        let mut input = turn.input;
        if let Some(id) = turn.admission {
            input
                .metadata
                .get_or_insert_default()
                .insert(OBSERVE_ADMISSION.into(), json!(id));
        }
        Ok(self
            .handles
            .run_turn_with_reasoning_recovery(&self.model, input, turn.cancellation, say)
            .await?)
    }

    fn continuation_input(&self, text: &str) -> InputMessage {
        task_completion::tag_continuation(self.model.input_message(text))
    }

    fn turn_text(&self) -> Box<dyn TurnText> {
        Box::new(Words::new(self.model.provider_name()))
    }

    fn take_notice(&self) -> Option<String> {
        self.handles.checkpoints.take_notice()
    }

    fn failure(&self, error: &str) -> TurnFailure {
        let summary = turn_failure_message(error);
        // One markdown block with blank-line separated paragraphs so Paseo
        // renders clickable links instead of gluing the raw provider text, the
        // key URL, and the hint into one run. The engine's credit wait reports
        // itself through its own `turn.credit_shortfall` notice.
        let messages = match CreditExhaustion::detect(error) {
            Some(exhaustion) => vec![exhaustion.markdown_block(&summary)],
            None => {
                let effort = self.model.reasoning_effort();
                let mut messages = vec![format!("\n\nturn error: {summary}\n\n")];
                messages.extend(turn_failure_hints(error, effort.as_deref()));
                messages
            }
        };
        TurnFailure { summary, messages }
    }

    /// A turn that ended on a question only the person can answer marks the
    /// session blocked for herdr.
    async fn turn_finished(&self, turn: &everruns::Turn) {
        self.model
            .record_provider_result(turn.success, turn.error.as_deref());
        let events = match self.handles.host.events().await {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(%error, "acp: cannot read the completion check");
                return;
            }
        };
        let background = self
            .tasks()
            .await
            .is_some_and(|tasks| task_completion::has_pending_execution(&tasks));
        if task_completion::ended_blocked(&events, turn, background) {
            self.handles.report_herdr_state(HerdrState::Blocked);
        }
    }

    async fn turn_cancelled(&self) {
        self.handles.report_herdr_state(HerdrState::Idle);
    }

    fn wakes(&self) -> Option<Box<dyn WakeSource>> {
        let receiver = self.wakes.lock().unwrap().take()?;
        Some(Box::new(Wakes {
            receiver,
            next: None,
            background: self.background.clone(),
        }))
    }

    async fn tasks(&self) -> Option<Vec<SessionTask>> {
        self.background.tasks().await.ok()
    }

    async fn stop_tasks(&self) -> Result<usize, HostError> {
        self.cancel_tasks(&self.live_tasks().await?).await
    }

    async fn config_options(&self) -> Vec<SessionConfigOption> {
        let mut options = self.model_options().await;
        let state = modes::session_mode_state(self.settings.snapshot().approval_mode());
        options.push(
            SessionConfigOption::select(
                SessionConfigId::new(MODE_CONFIG_ID),
                "Approval",
                state.current_mode_id.to_string(),
                state
                    .available_modes
                    .into_iter()
                    .map(|mode| {
                        SessionConfigSelectOption::new(mode.id.to_string(), mode.name)
                            .description(mode.description)
                    })
                    .collect::<Vec<_>>(),
            )
            .category(SessionConfigOptionCategory::Mode),
        );
        options.push(SessionConfigOption::select(
            SessionConfigId::new("progress"),
            "Progress",
            if self.quiet.load(Ordering::Relaxed) {
                "quiet"
            } else {
                "normal"
            },
            vec![
                SessionConfigSelectOption::new("normal", "Normal"),
                SessionConfigSelectOption::new("quiet", "Quiet"),
            ],
        ));
        options
    }
    async fn set_config_option(&self, config_id: &str, value: &str) -> Result<(), AcpError> {
        match config_id {
            "progress" if matches!(value, "normal" | "quiet") => {
                self.quiet.store(value == "quiet", Ordering::Relaxed);
                Ok(())
            }
            MODEL_CONFIG_ID if value == SETUP_MODEL && self.readiness.needs_setup() => Ok(()),
            MODEL_CONFIG_ID if self.readiness.implicit_setup && value.starts_with("llmsim:") => {
                return Err(invalid_params("Choose a connected model."));
            }
            MODEL_CONFIG_ID => self.model.select_model_id(value).await,
            REASONING_EFFORT_CONFIG_ID => self.model.select_reasoning_effort(value).await,
            MODE_CONFIG_ID => return self.set_approval_mode(value),
            other => Err(anyhow::anyhow!("unknown session config option `{other}`")),
        }
        .map_err(|error| invalid_params(error.to_string()))
    }

    fn modes(&self) -> Option<SessionModeState> {
        Some(modes::session_mode_state(
            self.settings.snapshot().approval_mode(),
        ))
    }

    fn set_mode(&self, mode_id: &str) -> Result<(), AcpError> {
        self.set_approval_mode(mode_id)
    }

    async fn commands(&self) -> Result<Vec<AcpCommand>, HostError> {
        let startup = self.startup_commands.lock().unwrap().take();
        let mut list = match startup {
            Some(list) => list,
            None => command_descriptors(self.handles.session.commands().await?),
        };
        commands::add_editor_commands(&mut list);
        if self.readiness.needs_setup() || self.draft.lock().unwrap().is_some() {
            list.push(commands::send_command());
        }
        list.extend(self.skill_commands.clone());
        Ok(list.iter().map(commands::offered).collect())
    }

    fn commands_meta(&self) -> Option<Meta> {
        meta(json!({ "yolop.dev/acp": { "argSuggestions": true } }))
    }

    fn parse_command(&self, prompt: &str, _commands: &[AcpCommand]) -> Option<CommandCall> {
        commands::parse(prompt)
    }

    async fn handle_command(&self, call: &CommandCall, client: &ClientHandle) -> bool {
        if call.name == "editor-plan" && !call.arguments.is_empty() {
            client.plan(&call.arguments);
            return true;
        }
        if self.sends_draft(call) {
            if self.readiness.needs_setup() {
                client.say("Choose a model or run `/setup` before sending.");
                return true;
            }
            if self.draft.lock().unwrap().is_none() {
                client.say("No unsent message in this session.");
                return true;
            }
            return false;
        }
        if self.readiness.needs_setup()
            && self.skill_commands.iter().any(|skill| {
                skill.name == call.name && matches!(skill.source, CommandSource::Skill)
            })
        {
            client.say("Connect a provider with `/setup` before running a skill.");
            return true;
        }
        let provider = self.model.provider_name();
        if commands::sign_in(&self.setup, &provider, call, client).await {
            return true;
        }
        // `run_command` adds the page's link to the provider list.
        if call.name == "provider"
            && call.arguments.is_empty()
            && self.setup.factory.setup_page_url().await.is_some()
        {
            self.setup.watch(client.clone());
        }
        false
    }

    async fn command_prompt(&self, call: &CommandCall) -> Option<InputMessage> {
        if !self.sends_draft(call) {
            return None;
        }
        self.draft.lock().unwrap().take()
    }

    async fn run_command(
        &self,
        name: &str,
        arguments: Option<&str>,
    ) -> Result<everruns::CommandOutput, HostError> {
        let session = &self.handles.session;
        // `/model` is the model menu of `/setup`.
        if name == "model" {
            let menu = format!("menu {}", arguments.unwrap_or_default());
            return Ok(session.run_command("setup", Some(&menu)).await?);
        }
        if name == "effort" {
            let effort = format!("effort {}", arguments.unwrap_or_default());
            return Ok(session.run_command("setup", Some(&effort)).await?);
        }
        let mut output = session.run_command(name, arguments).await?;
        if name == "provider"
            && arguments.is_none()
            && let Some(url) = self.setup.factory.setup_page_url().await
        {
            output
                .message
                .push_str(&format!("\n\n[Manage providers]({url})"));
        }
        Ok(output)
    }

    fn command_changes_all_sessions(&self, name: &str) -> bool {
        matches!(name, "model" | "logout" | "provider" | "setup" | "effort")
    }
}

struct LiveEvents(broadcast::Receiver<Event>);

#[async_trait]
impl EventFeed for LiveEvents {
    async fn next(&mut self) -> FeedItem {
        match self.0.recv().await {
            Ok(event) => FeedItem::Event(Box::new(event)),
            Err(broadcast::error::RecvError::Lagged(_)) => FeedItem::Lagged,
            Err(broadcast::error::RecvError::Closed) => FeedItem::Closed,
        }
    }
}

/// Completions of `spawn_background` work and due schedules. The protocol only
/// runs turns while a prompt is in flight, so nothing else would react to a
/// task that finishes between prompts. See knowledge/specs/background.md.
struct Wakes {
    receiver: WakeReceiver,
    next: Option<WakeMessage>,
    background: Arc<Background>,
}

#[async_trait]
impl WakeSource for Wakes {
    async fn ready(&mut self) -> bool {
        if self.next.is_none() {
            self.next = self.receiver.recv().await;
        }
        self.next.is_some()
    }

    async fn take(&mut self) -> Wake {
        let Some(message) = self.next.take() else {
            return Wake::default();
        };
        // Completions that accumulated while the foreground turn held the
        // lock are one observation point, not separate model obligations.
        let message = coalesce_pending_wakes(message, &mut self.receiver)
            .resolve_artifacts(self.background.handles.host.files.clone().as_ref());
        self.background.wake(&message).await
    }
}

impl Background {
    async fn tasks(&self) -> everruns_contracts::error::Result<Vec<SessionTask>> {
        self.registry.list(self.handles.session_id, None).await
    }

    async fn wake(&self, message: &WakeMessage) -> Wake {
        let mut wake = Wake::default();
        if self.already_handled(message).await {
            wake.notice = Some(format!(
                "{}\n✓ background task completion already handled",
                message.notice_text()
            ));
        } else if !message.is_coordination() && !self.settings.snapshot().proactive_wake_enabled() {
            wake.notice = Some(
                "✓ background task finished — see /background (proactive wake off)".to_string(),
            );
        } else {
            self.mark_reported(message);
            wake.notice = Some(message.notice_text());
            if self.readiness.needs_setup() {
                return wake;
            }
            wake.input = Some(input_for_wake(message));
            wake.admission = message.admission();
        }
        wake
    }

    /// Whether a turn has read this completion already.
    async fn already_handled(&self, message: &WakeMessage) -> bool {
        if message.already_observed() {
            return true;
        }
        let host = &self.handles.host;
        let Some(id) = message.admission() else {
            return !message.is_coordination()
                && host
                    .events()
                    .await
                    .is_ok_and(|events| completion_already_observed(message, &events));
        };
        if let Ok(session) = host.engine.resume(self.handles.session_id).await
            && let Ok(Some(admission)) = session.admission(id).await
            && let Ok(Some(assignment)) = admission.assignment().await
        {
            return assignment.steered;
        }
        false
    }

    fn mark_reported(&self, message: &WakeMessage) {
        self.reported.lock().unwrap().extend(message.task_ids());
    }

    /// Backstop for completions that never got a wake announcement (missed
    /// wake, notice-only opt-out, session gap): finished background tasks the
    /// agent has not observed (via `list_tasks`/`get_task`) and this session
    /// has not reported. Returns one summary per task.
    async fn unannounced(&self) -> Vec<String> {
        let tasks = match self.tasks().await {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::debug!(%error, "acp: reconcile list background tasks failed");
                return Vec::new();
            }
        };
        let events = match self.handles.host.events().await {
            Ok(events) => events,
            Err(error) => {
                tracing::debug!(%error, "acp: reconcile load events failed");
                return Vec::new();
            }
        };
        let mut texts = Vec::new();
        for task in tasks.into_iter().filter(|task| task.state.is_terminal()) {
            let Some(single) = task_handoff(task) else {
                continue;
            };
            if self.reported.lock().unwrap().contains(&single.task_id) {
                continue;
            }
            let message = WakeMessage::handoff_message(
                format!("background task {} finished", single.task_id),
                WakeHandoff {
                    version: 1,
                    tasks: vec![single],
                    omitted_tasks: 0,
                },
            );
            if completion_already_observed(&message, &events) {
                continue;
            }
            self.mark_reported(&message);
            texts.push(message.notice_text());
        }
        texts
    }
}
