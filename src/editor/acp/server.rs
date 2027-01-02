//! ACP server: SDK transport/dispatch plus yolop session execution.
//!
//! yolop acts as an ACP *agent*: it reads newline-delimited JSON-RPC 2.0
//! messages from a client (an editor such as Zed) through the upstream ACP SDK
//! and drives the everruns runtime in response. [`serve`] is generic over byte
//! streams and a [`RuntimeFactory`], so the production binary wires it to real
//! stdin/stdout while tests drive it over in-memory pipes with a scripted
//! runtime.
//!
//! Concurrency model:
//!   * The SDK serialises outbound lines, dispatches typed requests, and
//!     correlates responses.
//!   * `session/prompt` runs in its own Tokio task, so `session/cancel`
//!     keeps flowing while a turn is in progress.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use agent_client_protocol::v1::{ConnectionTo, Responder, schema as v1s};
use agent_client_protocol::{Agent, Client, ConnectTo, Lines};
use anyhow::Result;
use async_trait::async_trait;
use everruns_contracts::typed_id::SessionId as RuntimeSessionId;
use everruns_core::ContentPart;
use everruns_core::builtins::ask_user::AskUser;
use everruns_core::command::{CommandArg, CommandDescriptor, CommandSource};
use everruns_core::{InputMessage, ScopedMcpServers};
use everruns_core::{McpServerTransportType, ScopedMcpServer};
use futures::{AsyncBufReadExt, AsyncWriteExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::config::{ApprovalMode, SettingsStore};
use crate::runtime::background_wake::{
    WakeHandoff, WakeMessage, WakeReceiver, coalesce_pending_wakes,
};
use crate::runtime::{BuiltRuntime, ModelState, RuntimeHandles};
use crate::tui::input::image_input::{MAX_IMAGE_BYTES, image_part_from_base64};

pub(super) mod v2;

use super::bridge::Translator;
use super::modes;
use super::protocol::{
    self, AgentCapabilities, AuthMethod, AuthenticateParams, AuthenticateResult, AvailableCommand,
    AvailableCommandInput, ConfigOptionUpdate, CurrentModeUpdate, Implementation, InitializeParams,
    InitializeResult, LoadSessionParams, LoadSessionResult, McpCapabilities, McpServer, Meta,
    NewSessionParams, NewSessionResult, PromptCapabilities, PromptParams, PromptResult,
    SessionConfigId, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeParams, SetSessionModeResult, StopReason,
    ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    UnstructuredCommandInput,
};
use crate::capabilities::host::{
    ACP_CLIENT_ENV_OVERRIDE, EDITOR_CONTEXT_UNKNOWN, EditorClientIdentity,
};

/// How often the prompt loop wakes to check whether the turn task finished,
/// in case the final event was already drained from the broadcast.
const TURN_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// What a v2 client adds to a session beyond v1: an observer that sees each
/// tool call before it runs (file snapshots for diffs), its own system
/// prompt and additional workspace folders. v1 sessions use the default.
#[derive(Clone, Default)]
pub struct SessionExtras {
    pub tool_observer: Option<crate::capabilities::ToolObserver>,
    pub system_prompt: Option<crate::runtime::ClientSystemPrompt>,
    pub additional_directories: Vec<PathBuf>,
}

/// Receives `(verification_uri, user_code)` once a device sign-in starts.
pub type DeviceCodeSink = Box<dyn FnOnce(&str, &str) + Send>;

/// Builds a runtime for a freshly opened ACP session. Abstracted so tests can
/// substitute a scripted llmsim runtime for the real provider wiring.
#[async_trait]
pub trait RuntimeFactory: Send + Sync + 'static {
    async fn session_exists(&self, session_id: RuntimeSessionId) -> bool;

    /// URL of a live loopback setup page, when this run serves one (the
    /// default, unless `--no-acp-setup-page` or `acp_setup_page = false`). `None`
    /// disables the no-provider hint.
    async fn setup_page_url(&self) -> Option<String> {
        None
    }

    /// Resolve once the live setup page finishes; `true` when it connected a
    /// provider, so open sessions should refresh their model options.
    async fn wait_for_setup_page(&self) -> bool {
        false
    }

    // Test runtimes and explicit simulations intentionally run scripted replies.
    fn implicit_setup(&self) -> bool {
        false
    }

    fn simulation_enabled(&self) -> bool {
        false
    }

    fn auth_status(&self) -> v1s::AuthStatusResponse {
        v1s::AuthStatusResponse::new(v1s::AuthState::NotRequired)
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        Vec::new()
    }

    async fn authenticate(&self, method_id: &str) -> Result<()> {
        anyhow::bail!("unknown authentication method `{method_id}`")
    }

    /// Codex device-code sign-in (`/setup login codex --device`), the Codex
    /// client route that a browser sign-in on the default open-source route
    /// cannot reach. ACP `authenticate` has nowhere to show a code, so this is
    /// not an advertised method: only the slash command runs it, and
    /// `on_code` posts the verification URL and code into the chat.
    async fn codex_device_login(&self, _on_code: DeviceCodeSink) -> Result<()> {
        anyhow::bail!("Codex device sign-in is not available in this agent")
    }

    /// End the current login for v1 logout and v2 auth/logout.
    async fn logout(&self) -> Result<()> {
        Ok(())
    }

    /// v2 `session/delete`: remove a saved session from disk. The caller has
    /// already closed it if it was open.
    async fn delete_session(&self, _session_id: RuntimeSessionId) -> Result<()> {
        anyhow::bail!("deleting sessions is not supported")
    }

    /// Saved sessions for v2 `session/list`, newest first, optionally only
    /// those rooted at `cwd`.
    async fn list_sessions(&self, _cwd: Option<&std::path::Path>) -> Vec<v2::SavedSession> {
        Vec::new()
    }

    async fn build(
        &self,
        cwd: PathBuf,
        resume_session_id: Option<RuntimeSessionId>,
        client_mcp_servers: ScopedMcpServers,
        ask_user: Arc<dyn AskUser>,
        extras: SessionExtras,
    ) -> Result<BuiltRuntime>;

    /// Record the editor identity from `initialize`, so later `session/new`
    /// calls render the reserved `editor` context entry. The default is a
    /// no-op, which leaves the entry at `unknown`.
    fn note_client_identity(&self, _identity: EditorClientIdentity) {}
}

/// Detect the connecting editor for one ACP `initialize` call.
/// Priority: `client_info.name`, then `_meta` vendor keys, then the
/// `YOLOP_ACP_CLIENT` process env override (tests and manual launches).
fn detect_client_identity(
    client_info: Option<&Implementation>,
    meta: Option<&Meta>,
) -> EditorClientIdentity {
    if let Some(info) = client_info {
        let identity = EditorClientIdentity::new(&info.name, Some(&info.version));
        if identity.raw_name != EDITOR_CONTEXT_UNKNOWN {
            return identity;
        }
    }
    if let Some(meta) = meta {
        // Vendor-namespaced hints, e.g. `_meta: {"paseo": {"version": "x"}}`
        // or `_meta: {"client": "paseo"}` from proxies that strip client_info.
        for key in ["paseo", "client", "editor"] {
            if let Some(value) = meta.get(key) {
                let (name, version) = match value {
                    serde_json::Value::String(name) => (name.as_str(), None),
                    serde_json::Value::Object(map) => (
                        map.get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(key),
                        map.get("version").and_then(serde_json::Value::as_str),
                    ),
                    _ => continue,
                };
                let identity = EditorClientIdentity::new(name, version);
                if identity.raw_name != EDITOR_CONTEXT_UNKNOWN {
                    return identity;
                }
            }
        }
    }
    std::env::var(ACP_CLIENT_ENV_OVERRIDE)
        .ok()
        .and_then(|raw| EditorClientIdentity::from_override(&raw))
        .unwrap_or_else(EditorClientIdentity::unknown)
}

/// Translate the ACP `mcpServers` list into the runtime's scoped MCP config.
///
/// yolop advertises `mcp_capabilities.http` and the always-mandatory stdio
/// transport, so only `http` and `stdio` entries are expected. An `sse` (or any
/// other) transport is rejected with `InvalidParams` rather than silently
/// dropped, so a client that ignored our capabilities gets a clear error
/// instead of a server that quietly went missing. Values are passed through
/// literally — the client already resolved any of its own placeholders.
fn scoped_mcp_servers_from_acp(
    servers: &[McpServer],
) -> std::result::Result<ScopedMcpServers, agent_client_protocol::Error> {
    let mut scoped = ScopedMcpServers::new();
    for server in servers {
        let (name, entry) = match server {
            McpServer::Http(http) => (
                http.name.clone(),
                ScopedMcpServer {
                    transport_type: McpServerTransportType::Http,
                    url: http.url.clone(),
                    headers: http
                        .headers
                        .iter()
                        .map(|h| (h.name.clone(), h.value.clone()))
                        .collect(),
                    ..ScopedMcpServer::default()
                },
            ),
            McpServer::Stdio(stdio) => (
                stdio.name.clone(),
                ScopedMcpServer {
                    transport_type: McpServerTransportType::Stdio,
                    command: Some(stdio.command.to_string_lossy().into_owned()),
                    args: stdio.args.clone(),
                    env: stdio
                        .env
                        .iter()
                        .map(|e| (e.name.clone(), e.value.clone()))
                        .collect(),
                    ..ScopedMcpServer::default()
                },
            ),
            other => {
                return Err(invalid_params(format!(
                    "unsupported mcp transport for server: {other:?}"
                )));
            }
        };
        scoped.insert(name, entry);
    }
    Ok(scoped)
}

/// SDK connection wrapper plus yolop-local ids for synthetic command tool calls.
///
/// Decision: the session core speaks protocol v1 types and the link decides
/// what reaches the wire. A v1 link sends them as they are; a v2 link
/// translates each one (see [`v2::Link`]), so both protocols share one
/// runtime path instead of two copies of the turn loop.
struct Peer {
    link: PeerLink,
    next_id: Arc<AtomicI64>,
}

#[derive(Clone)]
pub(super) enum PeerLink {
    V1(ConnectionTo<Client>),
    V2(Arc<v2::Link>),
}

impl Peer {
    fn v1(cx: ConnectionTo<Client>, next_id: Arc<AtomicI64>) -> Self {
        Self {
            link: PeerLink::V1(cx),
            next_id,
        }
    }

    fn session_update(&self, session_id: &str, update: SessionUpdate) {
        match &self.link {
            PeerLink::V1(cx) => {
                let notification = SessionNotification::new(session_id.to_string(), update);
                if let Err(err) = cx.send_notification(notification) {
                    tracing::warn!(%err, "acp: failed to send session update");
                }
            }
            PeerLink::V2(link) => link.session_update(session_id, update),
        }
    }

    fn before_event(&self, session_id: &str, event: &everruns_core::events::Event) {
        if let PeerLink::V2(link) = &self.link {
            link.before_event(session_id, event);
        }
    }

    fn after_event(&self, session_id: &str, event: &everruns_core::events::Event) {
        if let PeerLink::V2(link) = &self.link {
            link.after_event(session_id, event);
        }
    }

    /// Foreground work began for this session: a client prompt or a
    /// background wake turn. v1 has no session state, so only v2 reports it.
    async fn work_started(&self, session_id: &str) {
        if let PeerLink::V2(link) = &self.link {
            link.work_started(session_id).await;
        }
    }

    /// Foreground work ended; v2 reports `idle` once nothing else is queued.
    async fn work_finished(&self, session_id: &str, stop: StopReason) {
        if let PeerLink::V2(link) = &self.link {
            link.work_finished(session_id, stop).await;
        }
    }

    /// A background task finished. v2 lists running background work on its
    /// state updates; v1 has nowhere to put it.
    async fn background_changed(&self, session_id: &str) {
        if let PeerLink::V2(link) = &self.link {
            link.background_changed(session_id).await;
        }
    }
}

/// State for one open ACP session: the runtime handles plus a one-shot cancel
/// channel armed for the duration of each in-flight prompt.
struct Session {
    acp_id: String,
    handles: RuntimeHandles,
    model: ModelState,
    implicit_setup: bool,
    // Only the most recent unsent message lives in memory, scoped to this session.
    draft: StdMutex<Option<InputMessage>>,
    commands: StdMutex<Vec<CommandDescriptor>>,
    skill_commands: Vec<CommandDescriptor>,
    cancel: StdMutex<Option<oneshot::Sender<()>>>,
    /// Settings source, read for the `proactive_wake` opt-out and the
    /// approval-level ↔ session-mode mapping.
    settings: Arc<SettingsStore>,
    /// Last approval level reported to the client as the current session mode.
    /// Compared after each turn so a level changed out of band (the
    /// `set_approval_mode` tool, `/setup approval`) surfaces as a
    /// `current_mode_update` instead of silently drifting from the picker.
    last_mode: StdMutex<ApprovalMode>,
    /// The options actually sent to the client. Seeding from a later settings
    /// snapshot can lose an edit made just after the new/load response.
    last_config_options: StdMutex<Option<Vec<SessionConfigOption>>>,
    /// Retained for the ACP session lifetime so due local schedules keep polling.
    task_registry: Arc<dyn everruns_core::session_task::SessionTaskRegistry>,
    task_schedule_store: Arc<dyn everruns_core::session_services::SessionScheduleStore>,
    /// Serializes turns for this session. Both a client prompt and a background
    /// wake turn take it, so two `run_turn`s never overlap.
    turn_lock: tokio::sync::Mutex<()>,
    /// Background task ids already surfaced to the client (wake notice, wake
    /// turn, or next-turn reconcile), so the reconcile backstop never repeats
    /// them. Only touched while `turn_lock` is held.
    reported_background_tasks: StdMutex<HashSet<String>>,
    /// Set by v2 `session/close`: queued prompts and wake turns stop instead
    /// of running against a session the client has let go of.
    closed: AtomicBool,
}

impl Session {
    /// Arm a fresh cancel channel for a new prompt, returning the receiver the
    /// prompt loop selects on. Replaces any stale sender.
    fn arm_cancel(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        *self.cancel.lock().unwrap() = Some(tx);
        rx
    }

    fn trigger_cancel(&self) {
        if let Some(tx) = self.cancel.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

struct Server<F: RuntimeFactory> {
    factory: Arc<F>,
    sessions: StdMutex<HashMap<String, Arc<Session>>>,
    /// Flipped to `true` when the connection winds down, so each session's wake
    /// poller exits instead of looping against a dead client.
    shutdown: watch::Receiver<bool>,
    /// Handles to the per-session wake pollers. `serve` awaits these on teardown
    /// so each poller drops its `Arc<Session>` (and the runtime it keeps alive)
    /// *before* `serve` returns. Without that join, a poller could outlive the
    /// connection and hold the session open while a later `serve` loads the same
    /// session id from disk — a data race on the session's on-disk state.
    poller_handles: StdMutex<HashMap<String, JoinHandle<()>>>,
    /// Whether a task is already awaiting the loopback setup page, so several
    /// sessions opened with nothing connected share one watcher.
    setup_page_watch: AtomicBool,
    /// Whether the settings-file watcher below is already running: one per
    /// process, so every open session is pushed fresh config options when
    /// another yolop (or a hand edit) changes settings on disk.
    settings_watch: AtomicBool,
    /// Whether the client advertised form elicitation in `initialize`, which
    /// is what lets structured questions reach the person.
    elicitation_forms: Arc<AtomicBool>,
}

impl<F: RuntimeFactory> Server<F> {
    fn questioner(&self, peer: &Peer) -> Arc<dyn AskUser> {
        Arc::new(super::questions::AcpQuestioner {
            link: peer.link.clone(),
            forms: self.elicitation_forms.clone(),
        })
    }

    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions.lock().unwrap().values().cloned().collect()
    }
}

/// Run the ACP agent over the given byte streams until the client closes its
/// end (EOF on `reader`). Returns once the SDK connection winds down.
pub async fn serve<R, W, F>(reader: R, writer: W, factory: Arc<F>) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    F: RuntimeFactory,
{
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = Arc::new(Server {
        factory,
        sessions: StdMutex::new(HashMap::new()),
        shutdown: shutdown_rx,
        poller_handles: StdMutex::new(HashMap::new()),
        setup_page_watch: AtomicBool::new(false),
        settings_watch: AtomicBool::new(false),
        elicitation_forms: Arc::new(AtomicBool::new(false)),
    });
    let next_tool_id = Arc::new(AtomicI64::new(1));
    let incoming = futures::io::BufReader::new(reader.compat()).lines();
    let outgoing = futures::sink::unfold(
        writer.compat_write(),
        async move |mut writer, line: String| {
            writer.write_all(line.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
            Ok::<_, std::io::Error>(writer)
        },
    );
    let transport = Lines::new(outgoing, incoming);

    let v2_agent = v2::agent(server.clone(), next_tool_id.clone());
    let v1_agent = Agent
        .v1()
        .name("yolop")
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |params: InitializeParams, responder, cx: ConnectionTo<Client>| {
                    let identity =
                        detect_client_identity(params.client_info.as_ref(), params.meta.as_ref());
                    server.factory.note_client_identity(identity);
                    let forms = params
                        .client_capabilities
                        .elicitation
                        .as_ref()
                        .is_some_and(|elicitation| elicitation.supports_form());
                    server.elicitation_forms.store(forms, Ordering::Release);
                    responder.respond(handle_initialize(params, server.factory.auth_methods()))?;
                    let peer = Arc::new(Peer::v1(cx, next_tool_id.clone()));
                    maybe_spawn_settings_watcher(&server, &peer);
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                async move |_: v1s::AuthStatusRequest, responder, _cx| {
                    responder.respond(server.factory.auth_status())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |_: v1s::LogoutRequest, responder, cx: ConnectionTo<Client>| match server
                    .factory
                    .logout()
                    .await
                {
                    Ok(()) => {
                        responder.respond(v1s::LogoutResponse::new())?;
                        let peer = Peer::v1(cx, next_tool_id.clone());
                        for session in server.sessions() {
                            emit_config_options(&peer, &session).await;
                        }
                        Ok(())
                    }
                    Err(err) => {
                        responder.respond_with_error(internal_error(format!("logout: {err}")))
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |params: AuthenticateParams, responder, cx| {
                    let method_id = params.method_id.to_string();
                    if !server
                        .factory
                        .auth_methods()
                        .iter()
                        .any(|method| method.id().to_string() == method_id)
                    {
                        responder.respond_with_error(invalid_params(format!(
                            "unknown authentication method `{method_id}`"
                        )))?;
                        return Ok(());
                    }
                    match server.factory.authenticate(&method_id).await {
                        Ok(()) => {
                            responder.respond(AuthenticateResult::new())?;
                            let peer = Peer::v1(cx.clone(), next_tool_id.clone());
                            for session in server.sessions() {
                                session.activate_saved_model(&peer, &method_id).await;
                                emit_config_options(&peer, &session).await;
                            }
                        }
                        Err(err) => responder
                            .respond_with_error(internal_error(format!("authenticate: {err}")))?,
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |params: NewSessionParams, responder, cx| {
                    let peer = Arc::new(Peer::v1(cx.clone(), next_tool_id.clone()));
                    match handle_new_session(&server, &peer, params).await {
                        Ok(result) => {
                            let session_id = result.session_id.to_string();
                            let config_options = result.config_options.clone();
                            responder.respond(result)?;
                            if let Some(session) = server.session(&session_id) {
                                *session.last_config_options.lock().unwrap() = config_options;
                                let commands = session.commands.lock().unwrap().clone();
                                notify_available_commands(&peer, &session_id, &commands);
                                offer_setup_page(&server, &peer, &session).await;
                            }
                        }
                        Err(err) => responder.respond_with_error(err)?,
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |params: LoadSessionParams, responder, cx| {
                    let peer = Arc::new(Peer::v1(cx.clone(), next_tool_id.clone()));
                    match handle_load_session(&server, &peer, params).await {
                        Ok((result, session_id)) => {
                            let config_options = result.config_options.clone();
                            responder.respond(result)?;
                            if let Some(session) = server.session(&session_id) {
                                *session.last_config_options.lock().unwrap() = config_options;
                                let commands = session.commands.lock().unwrap().clone();
                                notify_available_commands(&peer, &session_id, &commands);
                                if session.needs_setup() {
                                    offer_setup_page(&server, &peer, &session).await;
                                }
                            }
                        }
                        Err(err) => responder.respond_with_error(err)?,
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                let next_tool_id = next_tool_id.clone();
                async move |params: PromptParams, responder, cx| {
                    let peer = Arc::new(Peer::v1(cx.clone(), next_tool_id.clone()));
                    tokio::spawn({
                        let server = server.clone();
                        async move {
                            respond_prompt(&server, peer, params, responder).await;
                        }
                    });
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                async move |params: SetSessionModeParams, responder, _cx| {
                    match apply_set_mode(&server, &params) {
                        Ok(()) => responder.respond(SetSessionModeResult::new())?,
                        Err(err) => responder.respond_with_error(err)?,
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server = server.clone();
                async move |params: SetSessionConfigOptionRequest, responder, _cx| {
                    match apply_set_config_option(&server, &params).await {
                        Ok(result) => responder.respond(result)?,
                        Err(err) => responder.respond_with_error(err)?,
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let server = server.clone();
                async move |params: protocol::CancelNotification, _cx| {
                    if let Some(session) = server.session(&params.session_id.to_string()) {
                        session.trigger_cancel();
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        );
    // The router reads the first `initialize` and hands the connection to the
    // implementation for the requested version: v2 and newer to `v2_agent`,
    // everything else (v1 clients such as Zed today) to `v1_agent` unchanged.
    let result = Agent
        .protocol_router()
        .with_v1(v1_agent)
        .with_v2(v2_agent)
        .connect_to(transport)
        .await;

    // The connection has wound down: stop every session's wake poller so no
    // detached task keeps polling (and sending to a dead client) after return,
    // then join them so each drops its `Arc<Session>` — and the runtime it holds
    // open — before `serve` returns.
    let _ = shutdown_tx.send(true);
    let pollers: Vec<JoinHandle<()>> = server
        .poller_handles
        .lock()
        .unwrap()
        .drain()
        .map(|(_, handle)| handle)
        .collect();
    for poller in pollers {
        let _ = poller.await;
    }
    // Same teardown contract as the TUI and `--print`: let each session's trace
    // extensions export their final events before the runtimes drop and their
    // servers are killed.
    let sessions: Vec<Arc<Session>> = server.sessions.lock().unwrap().values().cloned().collect();
    for session in sessions {
        session.handles.flush_trace_exporters().await;
    }

    match result {
        Ok(()) => Ok(()),
        Err(err) if is_client_disconnect_error(&err) => {
            tracing::debug!(%err, "acp: client disconnected while transport was closing");
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

fn invalid_params(message: impl Into<String>) -> agent_client_protocol::Error {
    agent_client_protocol::Error::invalid_params().data(message.into())
}

fn internal_error(message: impl Into<String>) -> agent_client_protocol::Error {
    agent_client_protocol::Error::internal_error().data(message.into())
}

fn is_client_disconnect_error(err: &agent_client_protocol::Error) -> bool {
    err.code == agent_client_protocol::ErrorCode::INTERNAL_ERROR
        && err.data.as_ref().is_some_and(value_mentions_broken_pipe)
}

fn value_mentions_broken_pipe(value: &Value) -> bool {
    match value {
        Value::String(text) => text.to_ascii_lowercase().contains("broken pipe"),
        Value::Array(values) => values.iter().any(value_mentions_broken_pipe),
        Value::Object(map) => map.values().any(value_mentions_broken_pipe),
        _ => false,
    }
}

fn handle_initialize(params: InitializeParams, auth_methods: Vec<AuthMethod>) -> InitializeResult {
    // Echo a supported version: honour the client's request when it is one we
    // speak, otherwise advertise our own.
    let version = match params.protocol_version {
        v if v == protocol::PROTOCOL_VERSION => v,
        _ => protocol::PROTOCOL_VERSION,
    };
    let mut auth_methods = auth_methods;
    if params.client_capabilities.auth.terminal && !auth_methods.is_empty() {
        for (id, name, args) in super::terminal_methods() {
            auth_methods.push(AuthMethod::Terminal(
                v1s::AuthMethodTerminal::new(id, name).args(args),
            ));
        }
    }
    let mut auth = v1s::AgentAuthCapabilities::new().status(v1s::AuthStatusCapabilities::new());
    if !auth_methods.is_empty() {
        auth = auth.logout(v1s::LogoutCapabilities::new());
    }
    InitializeResult::new(version)
        .auth_methods(auth_methods)
        .agent_capabilities(
            AgentCapabilities::new()
                .auth(auth)
                .load_session(true)
                .prompt_capabilities(
                    PromptCapabilities::new()
                        .image(true)
                        .audio(false)
                        .embedded_context(true),
                )
                // Client-configured MCP servers: `http` is advertised; the `stdio`
                // transport is mandatory for all agents and needs no flag. `sse` is
                // not advertised (the runtime has no SSE transport).
                .mcp_capabilities(McpCapabilities::new().http(true))
                .meta(protocol::meta(json!({
                    "yolop.dev/acp": {
                        "commandMetadata": true,
                        "commandArgSuggestions": true,
                        "commandToolLifecycle": true
                    }
                }))),
        )
}

async fn handle_new_session<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    params: NewSessionParams,
) -> std::result::Result<NewSessionResult, agent_client_protocol::Error> {
    let client_mcp_servers = scoped_mcp_servers_from_acp(&params.mcp_servers)?;
    let session = open_session(
        server,
        peer,
        params.cwd,
        client_mcp_servers,
        SessionExtras::default(),
    )
    .await?;
    let mode = session.settings.snapshot().approval_mode();
    Ok(NewSessionResult::new(session.acp_id.clone())
        .modes(modes::session_mode_state(mode))
        .config_options(session_config_options(&session).await))
}

/// Build and register a fresh session. Shared by v1 `session/new` and v2.
async fn open_session<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    cwd: PathBuf,
    client_mcp_servers: ScopedMcpServers,
    extras: SessionExtras,
) -> std::result::Result<Arc<Session>, agent_client_protocol::Error> {
    let built = server
        .factory
        .build(
            cwd,
            None,
            client_mcp_servers,
            server.questioner(peer),
            extras,
        )
        .await
        .map_err(|e| internal_error(format!("build runtime: {e}")))?;

    let acp_id = register_session(server, peer, built);
    server
        .session(&acp_id)
        .ok_or_else(|| internal_error("new session was not registered"))
}

async fn handle_load_session<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    params: LoadSessionParams,
) -> std::result::Result<(LoadSessionResult, String), agent_client_protocol::Error> {
    let client_mcp_servers = scoped_mcp_servers_from_acp(&params.mcp_servers)?;
    let session = reopen_session(
        server,
        peer,
        &params.session_id.to_string(),
        params.cwd,
        client_mcp_servers,
        SessionExtras::default(),
    )
    .await?;
    replay_session_history(peer, &session).await?;
    let mode = session.settings.snapshot().approval_mode();
    Ok((
        LoadSessionResult::new()
            .modes(modes::session_mode_state(mode))
            .config_options(session_config_options(&session).await),
        session.acp_id.clone(),
    ))
}

/// Find an open session or rehydrate a saved one from disk. Shared by v1
/// `session/load` and v2 `session/resume`; replay is the caller's choice.
async fn reopen_session<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    requested_id: &str,
    cwd: PathBuf,
    client_mcp_servers: ScopedMcpServers,
    extras: SessionExtras,
) -> std::result::Result<Arc<Session>, agent_client_protocol::Error> {
    let resume_session_id = requested_id
        .parse::<RuntimeSessionId>()
        .map_err(|e| invalid_params(format!("invalid session id `{requested_id}`: {e}")))?;

    if let Some(session) = server.session(requested_id) {
        return Ok(session);
    }
    if !server.factory.session_exists(resume_session_id).await {
        return Err(invalid_params(format!(
            "unknown session id `{requested_id}`"
        )));
    }
    let built = server
        .factory
        .build(
            cwd,
            Some(resume_session_id),
            client_mcp_servers,
            server.questioner(peer),
            extras,
        )
        .await
        .map_err(|e| internal_error(format!("load runtime: {e}")))?;
    let acp_id = register_session(server, peer, built);
    server
        .session(&acp_id)
        .ok_or_else(|| internal_error("loaded session was not registered"))
}

fn register_session<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    built: BuiltRuntime,
) -> String {
    let acp_id = built.handles.session_id.to_string();
    let mut commands = built.startup.capability_commands.clone();
    let skill_commands = built.startup.skill_commands;
    add_setup_commands(&mut commands);
    if server.factory.implicit_setup() && built.model.provider_name() == "llmsim" {
        add_send_command(&mut commands);
    }
    commands.extend(skill_commands.clone());
    let task_registry = built.task_registry.clone();
    let session = Arc::new(Session {
        acp_id: acp_id.clone(),
        handles: built.handles,
        model: built.model,
        implicit_setup: server.factory.implicit_setup(),
        draft: StdMutex::new(None),
        commands: StdMutex::new(commands.clone()),
        skill_commands,
        cancel: StdMutex::new(None),
        last_mode: StdMutex::new(built.settings.snapshot().approval_mode()),
        last_config_options: StdMutex::new(None),
        settings: built.settings,
        task_registry,
        task_schedule_store: built.task_schedule_store.clone(),
        turn_lock: tokio::sync::Mutex::new(()),
        reported_background_tasks: StdMutex::new(HashSet::new()),
        closed: AtomicBool::new(false),
    });
    server
        .sessions
        .lock()
        .unwrap()
        .insert(acp_id.clone(), session.clone());

    if let PeerLink::V2(link) = &peer.link {
        link.register(
            &acp_id,
            built.worktree.clone(),
            session.task_registry.clone(),
        );
    }
    let wake_drain = spawn_background_wake_drain(
        session,
        peer.clone(),
        built.background_wake,
        server.shutdown.clone(),
    );
    server
        .poller_handles
        .lock()
        .unwrap()
        .insert(acp_id.clone(), wake_drain);

    acp_id
}

/// Drain this session's everruns `spawn_background` completion wakes and drive a
/// streamed turn for each. The ACP request/response loop only runs turns while a
/// client prompt is in flight, so — unlike the TUI's idle event loop — nothing
/// otherwise reacts to a background task finishing between prompts. This closes
/// that gap: it awaits the wake channel (fed by the platform-store wake seam,
/// Record a wake message's tasks as surfaced so the reconcile backstop never
/// repeats them. Call after the completion is announced to the client.
fn mark_background_reported(session: &Session, message: &WakeMessage) {
    let ids = message.task_ids();
    if ids.is_empty() {
        return;
    }
    let mut reported = session.reported_background_tasks.lock().unwrap();
    reported.extend(ids);
}

/// Backstop for completions that never got a wake announcement: terminal
/// background tasks the agent has not observed (via `list_tasks`/`get_task`)
/// and this session has not reported yet. Returns one deterministic summary
/// per task; the caller sends each as a chunk and adds it to the model input.
/// Runs under `turn_lock`, so it never races the wake drain.
async fn reconcile_finished_background_tasks(session: &Arc<Session>) -> Vec<String> {
    let tasks = match session
        .task_registry
        .list(session.handles.session_id, None)
        .await
    {
        Ok(tasks) => tasks,
        Err(err) => {
            tracing::debug!(%err, "acp: reconcile list background tasks failed");
            return Vec::new();
        }
    };
    let events = match session.handles.host.events().await {
        Ok(events) => events,
        Err(err) => {
            tracing::debug!(%err, "acp: reconcile load events failed");
            return Vec::new();
        }
    };
    let mut pending: Vec<WakeMessage> = Vec::new();
    {
        let reported = session.reported_background_tasks.lock().unwrap();
        for task in &tasks {
            if !task.state.is_terminal() {
                continue;
            }
            let Some(single) = crate::runtime::background_wake::task_handoff(task.clone()) else {
                continue;
            };
            if reported.contains(&single.task_id) {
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
            if crate::runtime::background_wake::completion_already_observed(&message, &events) {
                continue;
            }
            pending.push(message);
        }
    }
    let mut texts = Vec::with_capacity(pending.len());
    for message in &pending {
        // Record first so a failed send still leaves the model input below as
        // the delivery path.
        mark_background_reported(session, message);
        texts.push(message.notice_text());
    }
    texts
}

/// `crate::runtime::background_wake`) and takes the same `turn_lock` as client prompts so
/// a wake turn never overlaps one. Stops on connection teardown or when the
/// runtime (and its wake sender) drops. See knowledge/specs/background.md.
fn spawn_background_wake_drain(
    session: Arc<Session>,
    peer: Arc<Peer>,
    mut wake_rx: WakeReceiver,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                _ = shutdown.changed() => break,
                recv = wake_rx.recv() => match recv {
                    Some(message) => message,
                    None => break,
                },
            };
            if *shutdown.borrow() {
                break;
            }
            // Serialize with client prompts so two turns never overlap.
            let _turn = session.turn_lock.lock().await;
            if session.closed.load(Ordering::Acquire) {
                break;
            }
            // Completions that accumulated while the foreground turn held the
            // lock are one observation point, not separate model obligations.
            let message = coalesce_pending_wakes(message, &mut wake_rx)
                .resolve_artifacts(session.handles.host.files.clone().as_ref());
            peer.background_changed(&session.acp_id).await;
            if let Some(id) = message.admission()
                && let Ok(engine_session) = session
                    .handles
                    .host
                    .engine
                    .resume(session.handles.session_id)
                    .await
                && let Ok(Some(admission)) = engine_session.admission(id).await
                && admission
                    .assignment()
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|assignment| assignment.steered)
            {
                peer.session_update(
                    &session.acp_id,
                    SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                        "{}\n✓ background task completion already handled",
                        message.notice_text()
                    ))),
                );
                continue;
            }
            if message.already_observed()
                || (message.admission().is_none()
                    && !message.is_coordination()
                    && session.handles.host.events().await.is_ok_and(|events| {
                        crate::runtime::background_wake::completion_already_observed(
                            &message, &events,
                        )
                    }))
            {
                peer.session_update(
                    &session.acp_id,
                    SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                        "{}\n✓ background task completion already handled",
                        message.notice_text()
                    ))),
                );
                continue;
            }
            if !message.is_coordination() && !session.settings.snapshot().proactive_wake_enabled() {
                peer.session_update(
                    &session.acp_id,
                    SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                        "✓ background task finished — see /background (proactive wake off)",
                    )),
                );
                continue;
            }
            peer.session_update(
                &session.acp_id,
                SessionUpdate::AgentMessageChunk(protocol::text_chunk(message.notice_text())),
            );
            // Specific notice first: the client shows facts even when the wake
            // turn below emits no text of its own.
            mark_background_reported(&session, &message);
            if session.needs_setup() {
                continue;
            }
            let input = crate::runtime::background_wake::input_for_wake(&message);
            peer.work_started(&session.acp_id).await;
            let stop = run_prompt(peer.clone(), session.clone(), input).await;
            peer.work_finished(&session.acp_id, stop).await;
        }
    })
}

async fn replay_session_history(
    peer: &Arc<Peer>,
    session: &Arc<Session>,
) -> std::result::Result<(), agent_client_protocol::Error> {
    let events = session
        .handles
        .host
        .events()
        .await
        .map_err(|e| internal_error(format!("load session history: {e}")))?;
    let mut translator = Translator::for_replay(session.model.provider_name());
    for event in events {
        if event.session_id != session.handles.session_id {
            continue;
        }
        forward_event(peer, &session.acp_id, &mut translator, &event);
    }
    Ok(())
}

const MODEL_CONFIG_ID: &str = "model";
const REASONING_EFFORT_CONFIG_ID: &str = "reasoning_effort";
/// The approval level as a `mode`-category option. ACP v2 removed session
/// modes for exactly this, and v1 clients that understand config options
/// prefer them over `modes`, which v1 keeps sending for older clients.
const MODE_CONFIG_ID: &str = "mode";

impl Session {
    fn needs_setup(&self) -> bool {
        self.implicit_setup
            && (self.model.provider_name() == "llmsim"
                || self
                    .model
                    .provider_choice()
                    .model_with_provider(&self.settings.snapshot())
                    .is_err())
    }

    fn say(&self, peer: &Peer, text: impl Into<String>) {
        peer.session_update(
            &self.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(text.into())),
        );
    }

    async fn activate_saved_model(&self, peer: &Peer, method: &str) {
        if !self.needs_setup() {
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
            self.say(peer, format!("Selected {value}.{next}"));
        } else {
            self.say(peer, "Choose a model in the model picker to finish setup.");
        }
    }
}

async fn session_config_options(session: &Session) -> Vec<SessionConfigOption> {
    let mut options = model_config_options(session).await;
    let state = modes::session_mode_state(session.settings.snapshot().approval_mode());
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
    options
}

async fn model_config_options(session: &Session) -> Vec<SessionConfigOption> {
    let model = &session.model;
    // Keep the editor's selected identity separate from turn readiness.
    // A disconnected selection is valid for local commands and effort changes.
    let current = model.provider_choice();
    let waiting = session.implicit_setup && current.provider_name() == "llmsim";
    let settings = session.settings.snapshot();
    let mut connected = false;
    let mut model_options = model
        .model_options()
        .await
        .into_iter()
        .filter(|(_, _, group)| {
            !session.implicit_setup || !matches!(group.as_str(), "llmsim" | "local")
        })
        .map(|(value, name, group)| {
            let suffix =
                if crate::capabilities::model_discovery::provider_is_usable(&settings, &group) {
                    connected = true;
                    ""
                } else {
                    " (sign in required)"
                };
            SessionConfigSelectOption::new(value, format!("{group}: {name}{suffix}"))
        })
        .collect::<Vec<_>>();
    let selected_model = if waiting {
        let label = if !connected {
            "Connect a provider"
        } else {
            "Choose a model"
        };
        model_options.insert(0, SessionConfigSelectOption::new("setup", label));
        "setup".to_string()
    } else {
        format!("{}:{}", current.provider_name(), current.model_id())
    };
    let mut options = vec![
        SessionConfigOption::select(
            SessionConfigId::new(MODEL_CONFIG_ID),
            "Model",
            selected_model,
            model_options,
        )
        .category(SessionConfigOptionCategory::Model),
    ];

    let efforts = model.reasoning_effort_options();
    if !waiting && !efforts.is_empty() {
        let selected = model
            .reasoning_effort()
            .or_else(|| model.default_reasoning_effort())
            .unwrap_or_else(|| efforts[0].value.clone());
        let effort_options = efforts
            .into_iter()
            .map(|effort| SessionConfigSelectOption::new(effort.value, effort.label))
            .collect::<Vec<_>>();
        options.push(
            SessionConfigOption::select(
                SessionConfigId::new(REASONING_EFFORT_CONFIG_ID),
                "Reasoning effort",
                selected,
                effort_options,
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        );
    }
    options
}

async fn apply_set_config_option<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    params: &SetSessionConfigOptionRequest,
) -> std::result::Result<SetSessionConfigOptionResponse, agent_client_protocol::Error> {
    let session = server
        .session(&params.session_id.to_string())
        .ok_or_else(|| invalid_params("unknown session id"))?;
    let value = params
        .value
        .as_value_id()
        .ok_or_else(|| invalid_params("session config option requires a value id"))?;
    set_config_value(&session, params.config_id.0.as_ref(), value.0.as_ref()).await?;
    Ok(SetSessionConfigOptionResponse::new(
        session_config_options(&session).await,
    ))
}

/// Apply one select option; shared by both protocol versions.
async fn set_config_value(
    session: &Session,
    config_id: &str,
    value: &str,
) -> std::result::Result<(), agent_client_protocol::Error> {
    match config_id {
        MODEL_CONFIG_ID if value == "setup" && session.needs_setup() => Ok(()),
        MODEL_CONFIG_ID if session.implicit_setup && value.starts_with("llmsim:") => {
            return Err(invalid_params("Choose a connected model."));
        }
        MODEL_CONFIG_ID => session.model.select_model_id(value).await,
        REASONING_EFFORT_CONFIG_ID => session.model.select_reasoning_effort(value).await,
        MODE_CONFIG_ID => {
            let mode = modes::approval_mode_from_id(value)
                .ok_or_else(|| invalid_params(format!("unknown session mode `{value}`")))?;
            session
                .settings
                .set_approval_mode(mode)
                .map_err(|e| internal_error(format!("set approval mode: {e}")))?;
            *session.last_mode.lock().unwrap() = mode;
            Ok(())
        }
        other => Err(anyhow::anyhow!("unknown session config option `{other}`")),
    }
    .map_err(|err| invalid_params(err.to_string()))
}

async fn handle_prompt<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: Arc<Peer>,
    params: PromptParams,
) -> std::result::Result<PromptResult, agent_client_protocol::Error> {
    let session = server
        .session(&params.session_id.to_string())
        .ok_or_else(|| invalid_params("unknown session id"))?;
    let input = prompt_input(&session.model, &params.prompt)
        .map_err(|err| invalid_params(format!("invalid prompt image: {err}")))?;
    let stop_reason = run_client_turn(server, peer, session, &params.prompt, input).await;
    Ok(PromptResult::new(stop_reason))
}

/// Run one accepted client prompt to its stop reason. Shared by v1, where the
/// stop reason answers `session/prompt`, and v2, where it ends in `idle`.
async fn run_client_turn<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: Arc<Peer>,
    session: Arc<Session>,
    blocks: &[protocol::ContentBlock],
    input: InputMessage,
) -> StopReason {
    // Serialize with any proactive background wake turn (and any other in-flight
    // prompt) so two turns never run for one session at once. Held for the whole
    // dispatch; `run_prompt` does not take the lock itself, so the poller can
    // reuse it under its own guard.
    let _turn = session.turn_lock.lock().await;
    run_client_turn_locked(server, peer, session.clone(), blocks, input).await
}

/// The v2 prompt queue holds this lock through admission and final state.
async fn run_client_turn_locked<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: Arc<Peer>,
    session: Arc<Session>,
    blocks: &[protocol::ContentBlock],
    input: InputMessage,
) -> StopReason {
    let mut prompt = protocol::prompt_text(blocks);
    if session.closed.load(Ordering::Acquire) {
        return StopReason::Cancelled;
    }
    // Backstop for completions that finished without a wake announcement
    // (missed wake, notice-only opt-out, session gap): surface each once as a
    // deterministic chunk and give the model the same facts.
    for text in reconcile_finished_background_tasks(&session).await {
        prompt.push_str("\n\n[background completion]\n");
        prompt.push_str(&text);
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(text)),
        );
    }
    let mode_peer = peer.clone();
    let observed = input
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.contains_key("yolop.observe_admission"));
    let parsed_command = (!observed).then(|| parse_command_prompt(&prompt)).flatten();
    // Slash commands refresh options themselves when they change the model.
    let model_before = parsed_command.is_none().then(|| {
        (
            session.model.provider_name(),
            session.model.model_id(),
            session.model.reasoning_effort(),
        )
    });
    let stop_reason = match parsed_command {
        Some(command) => run_slash_command(server, peer, session.clone(), command).await,
        None if !observed && session.needs_setup() => {
            let replaced = session.draft.lock().unwrap().replace(input).is_some();
            let action = if replaced {
                "Replaced the previous unsent message."
            } else {
                "Message saved in this session."
            };
            let setup = if crate::capabilities::model_discovery::any_provider_connected(
                &session.settings.snapshot(),
            ) {
                "Choose a model in the picker.".to_string()
            } else if let Some(url) = server.factory.setup_page_url().await {
                watch_setup_page(server, &peer);
                format!("[Connect a provider]({url}).")
            } else {
                "Run `/login openrouter` or `/login codex`.".to_string()
            };
            session.say(
                &peer,
                format!("{action} {setup} Then use `/send` to send it."),
            );
            StopReason::EndTurn
        }
        None => {
            session.draft.lock().unwrap().take();
            run_prompt(peer, session.clone(), input).await
        }
    };
    // A level changed mid-turn (the `set_approval_mode` tool, `/setup approval`)
    // must reach the client's mode picker, not just the settings file.
    let mode_changed = emit_mode_change_if_needed(&mode_peer, &session);
    let model_changed = model_before.is_some_and(|before| {
        before
            != (
                session.model.provider_name(),
                session.model.model_id(),
                session.model.reasoning_effort(),
            )
    });
    if mode_changed || model_changed {
        emit_config_options(&mode_peer, &session).await;
    }
    stop_reason
}

/// Persist a client `session/set_mode` by mapping the mode id to an approval
/// level (globally — see [`modes`]). Refreshes `last_mode` so the change the
/// client just made is not re-echoed as an out-of-band `current_mode_update`.
fn apply_set_mode<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    params: &SetSessionModeParams,
) -> std::result::Result<(), agent_client_protocol::Error> {
    let session = server
        .session(&params.session_id.to_string())
        .ok_or_else(|| invalid_params("unknown session id"))?;
    let mode = modes::approval_mode_from_id(&params.mode_id.to_string())
        .ok_or_else(|| invalid_params(format!("unknown session mode `{}`", params.mode_id)))?;
    session
        .settings
        .set_approval_mode(mode)
        .map_err(|e| internal_error(format!("set approval mode: {e}")))?;
    *session.last_mode.lock().unwrap() = mode;
    Ok(())
}

/// Push a `current_mode_update` when the approval level changed out of band
/// since it was last reported (the `set_approval_mode` tool, `/setup approval`),
/// so the client's mode picker stays in sync with the setting. Returns whether
/// it changed, since the `mode` config option then needs a refresh too.
fn emit_mode_change_if_needed(peer: &Peer, session: &Session) -> bool {
    let current = session.settings.snapshot().approval_mode();
    let changed = {
        let mut last = session.last_mode.lock().unwrap();
        let changed = *last != current;
        *last = current;
        changed
    };
    if changed {
        peer.session_update(
            &session.acp_id,
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(modes::mode_id(current))),
        );
    }
    changed
}

async fn emit_config_options(peer: &Peer, session: &Session) {
    let options = session_config_options(session).await;
    *session.last_config_options.lock().unwrap() = Some(options.clone());
    peer.session_update(
        &session.acp_id,
        SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options)),
    );
}

async fn respond_prompt<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: Arc<Peer>,
    params: PromptParams,
    responder: Responder<PromptResult>,
) {
    match handle_prompt(server, peer, params).await {
        Ok(result) => {
            let _ = responder.respond(result);
        }
        Err(err) => {
            let _ = responder.respond_with_error(err);
        }
    }
}

fn add_send_command(commands: &mut Vec<CommandDescriptor>) {
    commands.push(CommandDescriptor {
        name: "send".into(),
        description: "Send the message saved during provider setup to the selected model.".into(),
        source: CommandSource::System,
        args: vec![],
    });
}

fn add_setup_commands(commands: &mut Vec<CommandDescriptor>) {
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

fn available_commands(commands: &[CommandDescriptor]) -> Vec<AvailableCommand> {
    commands
        .iter()
        .map(|command| {
            AvailableCommand::new(command.name.clone(), command_description(command))
                .input(command_input(command))
                .meta(command_meta(command))
        })
        .collect()
}

fn command_description(command: &CommandDescriptor) -> String {
    if command.args.is_empty() {
        return command.description.clone();
    }

    let args = command
        .args
        .iter()
        .map(|arg| {
            let required = if arg.required { "required" } else { "optional" };
            format!("{} ({required}): {}", arg.name, arg.description)
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!("{} Arguments: {args}", command.description)
}

fn command_input(command: &CommandDescriptor) -> Option<AvailableCommandInput> {
    if command.args.is_empty() {
        return None;
    }
    let hint = command
        .args
        .iter()
        .map(|arg| format!("<{}>", arg.name))
        .collect::<Vec<_>>()
        .join(" ");
    Some(AvailableCommandInput::Unstructured(
        UnstructuredCommandInput::new(hint),
    ))
}

fn notify_available_commands(peer: &Arc<Peer>, session_id: &str, commands: &[CommandDescriptor]) {
    peer.session_update(
        session_id,
        SessionUpdate::AvailableCommandsUpdate(
            protocol::AvailableCommandsUpdate::new(available_commands(commands)).meta(
                protocol::meta(json!({
                    "yolop.dev/acp": {
                        "argSuggestions": true
                    }
                })),
            ),
        ),
    );
}

fn command_meta(command: &CommandDescriptor) -> Option<serde_json::Map<String, Value>> {
    let source = match command.source {
        CommandSource::System => "system",
        CommandSource::Skill => "skill",
    };
    protocol::meta(json!({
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

#[derive(Debug, PartialEq, Eq)]
struct ParsedCommand {
    name: String,
    args: String,
    title: String,
}

fn parse_command_prompt(prompt: &str) -> Option<ParsedCommand> {
    let trimmed = prompt.trim();
    if let Some(rest) = trimmed.strip_prefix('/') {
        return parse_slash_command(rest.trim_start());
    }
    if let Some(rest) = trimmed.strip_prefix('!') {
        return Some(parse_shell_shortcut(rest));
    }
    None
}

fn parse_slash_command(rest: &str) -> Option<ParsedCommand> {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let args = parts.next().unwrap_or_default().trim();
    Some(ParsedCommand {
        name: name.to_string(),
        args: args.to_string(),
        title: command_title("/", name, args),
    })
}

fn parse_shell_shortcut(rest: &str) -> ParsedCommand {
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
    ParsedCommand {
        name: "shell".to_string(),
        args: args.to_string(),
        title: command_title("!", "shell", args),
    }
}

fn setup_token_guidance<F: RuntimeFactory>(server: &Server<F>) -> &'static str {
    let setup_page_offered = server
        .factory
        .auth_methods()
        .iter()
        .any(|method| method.id().to_string() == super::SETUP_PAGE_AUTH_METHOD);
    if setup_page_offered {
        "API keys cannot be entered over ACP because the protocol does not provide secure secret input; open `/setup ui` or use `/setup login`"
    } else {
        "API keys cannot be entered over ACP because the protocol does not provide secure secret input; configure the provider key in the agent process environment"
    }
}

async fn run_slash_command<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: Arc<Peer>,
    session: Arc<Session>,
    command: ParsedCommand,
) -> StopReason {
    if command.name == "send"
        && command.args.is_empty()
        && session.implicit_setup
        && !session
            .skill_commands
            .iter()
            .any(|skill| skill.name == "send")
    {
        if session.needs_setup() {
            session.say(&peer, "Choose a model or run `/setup` before sending.");
        } else {
            let draft = session.draft.lock().unwrap().take();
            if let Some(input) = draft {
                refresh_available_commands(&peer, &session).await;
                return run_prompt(peer, session, input).await;
            }
            session.say(&peer, "No unsent message in this session.");
        }
        return StopReason::EndTurn;
    }
    let name = command.name;
    let args = command.args;
    let title = command.title;
    // Slash commands must honor the same isolation as ACP authentication.
    if server.factory.simulation_enabled()
        && matches!(
            name.as_str(),
            "setup" | "provider" | "login" | "logout" | "model" | "effort"
        )
    {
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                "Provider setup is disabled in simulation.",
            )),
        );
        return StopReason::EndTurn;
    }
    let login_args = if name == "login" {
        format!("login {args}")
    } else {
        args.clone()
    };
    if matches!(name.as_str(), "setup" | "login")
        && let Some(stop_reason) = run_setup_login(server, &peer, &session, &login_args).await
    {
        return stop_reason;
    }
    if name == "setup" && args.split_whitespace().next() == Some("token") {
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(setup_token_guidance(server))),
        );
        return StopReason::EndTurn;
    }
    let commands = session.commands.lock().unwrap().clone();
    let Some(descriptor) = commands.iter().find(|c| c.name == name).cloned() else {
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                "unknown command: /{name}"
            ))),
        );
        return StopReason::EndTurn;
    };

    let required_missing = descriptor
        .args
        .iter()
        .any(|a| a.required && args.is_empty());
    if required_missing {
        let needed = descriptor
            .args
            .iter()
            .filter(|a| a.required)
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                "/{name} requires: {needed}"
            ))),
        );
        return StopReason::EndTurn;
    }

    match descriptor.source {
        CommandSource::System => {
            let tool_call_id = format!("command_{}", peer.next_id.fetch_add(1, Ordering::Relaxed));
            peer.session_update(
                &session.acp_id,
                SessionUpdate::ToolCall(
                    ToolCall::new(tool_call_id.clone(), title)
                        .kind(ToolKind::Execute)
                        .status(ToolCallStatus::InProgress)
                        .raw_input(json!({
                        "command": descriptor.name,
                        "arguments": if args.is_empty() { Value::Null } else { Value::String(args.clone()) },
                        "source": "system",
                    })),
                ),
            );

            let setup_args = match name.as_str() {
                "model" => Some(format!("menu {args}")),
                "effort" => Some(format!("effort {args}")),
                _ => None,
            };
            let (success, message, raw_output) = match session
                .handles
                .session
                .run_command(
                    if setup_args.is_some() {
                        "setup"
                    } else {
                        &descriptor.name
                    },
                    setup_args
                        .as_deref()
                        .or_else(|| (!args.is_empty()).then_some(args.as_str())),
                )
                .await
            {
                Ok(result) => {
                    let prefix = if result.success { "" } else { "error: " };
                    (
                        result.success,
                        format!("{prefix}{}", result.message),
                        json!({ "success": result.success, "message": result.message, "error_code": result.error_code, "error_fields": Value::Null }),
                    )
                }
                Err(err) => (
                    false,
                    format!("/{name} failed: {err}"),
                    json!({ "success": false, "message": format!("{err}") }),
                ),
            };
            peer.session_update(
                &session.acp_id,
                SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    tool_call_id,
                    ToolCallUpdateFields::new()
                        .status(if success {
                            ToolCallStatus::Completed
                        } else {
                            ToolCallStatus::Failed
                        })
                        .content(vec![protocol::content(message)])
                        .raw_output(raw_output),
                )),
            );
            if name == "provider"
                && args.is_empty()
                && let Some(url) = server.factory.setup_page_url().await
            {
                session.say(&peer, format!("[Manage providers]({url})"));
                watch_setup_page(server, &peer);
            }
            refresh_available_commands(&peer, &session).await;
            if matches!(
                name.as_str(),
                "model" | "logout" | "provider" | "setup" | "effort"
            ) {
                for open in server.sessions() {
                    emit_config_options(&peer, &open).await;
                }
            } else {
                emit_config_options(&peer, &session).await;
            }
            StopReason::EndTurn
        }
        CommandSource::Skill if session.needs_setup() => {
            session.say(
                &peer,
                "Connect a provider with `/setup` before running a skill.",
            );
            StopReason::EndTurn
        }
        CommandSource::Skill => {
            let text = if args.is_empty() {
                format!("/{name}")
            } else {
                format!("/{name} {args}")
            };
            let input = session.model.input_message(text.clone());
            run_prompt(peer, session, input).await
        }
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
            && available.iter().any(|m| m == super::SETUP_PAGE_AUTH_METHOD)
        {
            return Ok(Some(super::SETUP_PAGE_AUTH_METHOD.into()));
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
    if available
        .iter()
        .any(|id| id == super::SETUP_PAGE_AUTH_METHOD)
    {
        return Ok(Some(super::SETUP_PAGE_AUTH_METHOD.to_string()));
    }
    if let [method_id] = available.as_slice() {
        return Ok(Some(method_id.clone()));
    }
    Ok(None)
}

async fn run_setup_login<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    session: &Arc<Session>,
    args: &str,
) -> Option<StopReason> {
    let mut parts = args.split_whitespace();
    let (requested, device) = match parts.next() {
        None | Some("ui") => (Some(super::SETUP_PAGE_AUTH_METHOD), false),
        Some("login" | "reauthenticate") => {
            let rest = parts.collect::<Vec<_>>();
            let device = rest.contains(&"--device");
            (
                rest.into_iter().find(|part| !part.starts_with("--")),
                device,
            )
        }
        Some(_) => return None,
    };
    if device {
        // Same spelling as `yolop setup login codex --device`, so the hint a
        // rejected Codex login prints works in the editor too.
        if requested.is_some_and(|provider| provider != "codex") {
            peer.session_update(
                &session.acp_id,
                SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                    "`--device` sign-in is only available for codex: `/setup login codex --device`",
                )),
            );
            return Some(StopReason::EndTurn);
        }
        return Some(run_codex_device_login(server, peer, session).await);
    }
    let methods = server.factory.auth_methods();
    if requested == Some(super::SETUP_PAGE_AUTH_METHOD)
        && !methods
            .iter()
            .any(|m| m.id().to_string() == super::SETUP_PAGE_AUTH_METHOD)
    {
        peer.session_update(
            &session.acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                "Web setup is disabled for this editor. Run `yolop setup ui` in a terminal.",
            )),
        );
        return Some(StopReason::EndTurn);
    }
    if methods.is_empty() {
        return None;
    }
    let method_id =
        match select_setup_auth_method(&methods, requested, &session.model.provider_name()) {
            Ok(Some(method_id)) => method_id,
            Err(message) => {
                peer.session_update(
                    &session.acp_id,
                    SessionUpdate::AgentMessageChunk(protocol::text_chunk(message)),
                );
                return Some(StopReason::EndTurn);
            }
            Ok(None) => {
                peer.session_update(
                    &session.acp_id,
                    SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                        "choose an authentication method with `/setup login <method>`: {}",
                        methods
                            .iter()
                            .map(|method| method.id().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))),
                );
                return Some(StopReason::EndTurn);
            }
        };

    // A slash command should not hold the prompt open while a user edits settings.
    // The separate ACP authenticate request still waits for completion.
    if method_id == super::SETUP_PAGE_AUTH_METHOD {
        if let Some(url) = server.factory.setup_page_url().await {
            session.say(peer, format!("Open local setup: {url}"));
            watch_setup_page(server, peer);
            #[cfg(not(test))]
            tokio::task::spawn_blocking(move || crate::auth::oauth_flow::open_browser(&url));
        } else {
            session.say(
                peer,
                "Could not start local setup. Run `yolop setup ui` in a terminal.",
            );
        }
        return Some(StopReason::EndTurn);
    }
    let tool_call_id = start_setup_login_call(peer, session, json!(method_id), "/setup login");
    let result = server.factory.authenticate(&method_id).await;
    finish_setup_login_call(server, peer, session, tool_call_id, result, &method_id).await;
    Some(StopReason::EndTurn)
}

/// `/setup login codex --device`: post the verification URL and code as soon
/// as the device flow issues them, then wait for the person to approve it.
async fn run_codex_device_login<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    session: &Arc<Session>,
) -> StopReason {
    let tool_call_id = start_setup_login_call(
        peer,
        session,
        json!("codex_device"),
        "/setup login codex --device",
    );
    let on_code: DeviceCodeSink = Box::new({
        let peer = peer.clone();
        let acp_id = session.acp_id.clone();
        move |verification_uri, user_code| {
            peer.session_update(
                &acp_id,
                SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                    "To sign in to Codex, open {verification_uri} and enter code {user_code}. \
                     Waiting for you to approve it..."
                ))),
            );
        }
    });
    let result = server.factory.codex_device_login(on_code).await;
    finish_setup_login_call(server, peer, session, tool_call_id, result, "codex_device").await;
    StopReason::EndTurn
}

fn start_setup_login_call(
    peer: &Arc<Peer>,
    session: &Arc<Session>,
    method_id: Value,
    title: &str,
) -> String {
    let tool_call_id = format!("command_{}", peer.next_id.fetch_add(1, Ordering::Relaxed));
    peer.session_update(
        &session.acp_id,
        SessionUpdate::ToolCall(
            ToolCall::new(tool_call_id.clone(), title)
                .kind(ToolKind::Execute)
                .status(ToolCallStatus::InProgress)
                .raw_input(json!({
                    "command": "setup",
                    "arguments": "login",
                    "source": "system",
                    "authenticationMethod": method_id,
                })),
        ),
    );
    tool_call_id
}

async fn finish_setup_login_call<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    session: &Arc<Session>,
    tool_call_id: String,
    result: Result<()>,
    method: &str,
) {
    let (success, message) = match &result {
        Ok(()) => (true, "Sign-in complete.".to_string()),
        Err(err) => (false, format!("Authentication failed: {err}")),
    };
    peer.session_update(
        &session.acp_id,
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            tool_call_id,
            ToolCallUpdateFields::new()
                .status(if success {
                    ToolCallStatus::Completed
                } else {
                    ToolCallStatus::Failed
                })
                .content(vec![protocol::content(message.clone())])
                .raw_output(json!({ "success": success, "message": message })),
        )),
    );
    if success {
        session.activate_saved_model(peer, method).await;
        for open_session in server.sessions() {
            emit_config_options(peer, &open_session).await;
        }
    }
}

/// With nothing connected, an ACP session can only run the offline `llmsim`
/// model, and the protocol gives the client no way to type an API key. Post the
/// local setup page so the conversation itself carries a way out. A run with the
/// page turned off serves no URL, so this is a no-op there.
async fn offer_setup_page<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    session: &Arc<Session>,
) {
    if session.implicit_setup && !session.needs_setup() {
        return;
    }
    if crate::capabilities::model_discovery::any_provider_connected(&session.settings.snapshot()) {
        if session.needs_setup() {
            session.say(peer, "Your previous provider is unavailable. Choose a connected model in the picker or run `/setup`.");
        }
        return;
    }
    let Some(url) = server.factory.setup_page_url().await else {
        return;
    };
    peer.session_update(
        &session.acp_id,
        SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
            "[Connect a provider]({url}) to start chatting. You can also use `/login codex` or `/login openrouter`."
        ))),
    );
    watch_setup_page(server, peer);
}

fn watch_setup_page<F: RuntimeFactory>(server: &Arc<Server<F>>, peer: &Arc<Peer>) {
    // One watcher per process, not per session: the page writes global settings,
    // and every open session is refreshed when it saves.
    if server.setup_page_watch.swap(true, Ordering::Relaxed) {
        return;
    }
    tokio::spawn({
        let server = server.clone();
        let peer = peer.clone();
        let mut shutdown = server.shutdown.clone();
        async move {
            // The page outlives a turn by design (it waits on a human), so the
            // watcher also drops out on teardown. Otherwise it would hold the
            // session map open for the page's whole lifetime, and a later
            // `serve` could load the same session id from disk underneath it.
            let connected = tokio::select! {
                connected = server.factory.wait_for_setup_page() => connected,
                _ = shutdown.wait_for(|done| *done) => false,
            };
            server.setup_page_watch.store(false, Ordering::Relaxed);
            if connected {
                for session in server.sessions() {
                    session
                        .activate_saved_model(&peer, super::SETUP_PAGE_AUTH_METHOD)
                        .await;
                    emit_config_options(&peer, &session).await;
                }
            }
        }
    });
}

/// How often the settings watcher re-resolves config options per session.
/// Each tick is a settings snapshot (re-parsed only when the file changed)
/// plus a pure model-list filter, so idling costs a few file stats.
const SETTINGS_WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// Starts the settings-file watcher once per process. Whenever settings change
/// on disk, every open session re-resolves its config options and the host is
/// pushed `ConfigOptionUpdate` for the ones that changed. Compare with the
/// options sent in the new/load response, even when the file changes before
/// this task first runs. Sessions without a response are not observed yet.
/// Mirrors the setup-page watcher above and drops out on teardown.
fn maybe_spawn_settings_watcher<F: RuntimeFactory>(server: &Arc<Server<F>>, peer: &Arc<Peer>) {
    if server.settings_watch.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut status = server.factory.auth_status();
    tokio::spawn({
        let server = server.clone();
        let peer = peer.clone();
        let mut shutdown = server.shutdown.clone();
        async move {
            let mut interval = tokio::time::interval(SETTINGS_WATCH_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.wait_for(|done| *done) => break,
                    _ = interval.tick() => {},
                }
                if *shutdown.borrow() {
                    break;
                }
                let current_status = server.factory.auth_status();
                let changed = current_status != status;
                if changed {
                    status = current_status;
                    match &peer.link {
                        PeerLink::V1(cx) => {
                            let update =
                                v1s::AuthStatusUpdateNotification::new(status.state.clone())
                                    .accounts(status.accounts.clone());
                            if let Err(err) = cx.send_notification(update) {
                                tracing::warn!(%err, "acp: auth status update failed");
                            }
                        }
                        PeerLink::V2(link) => link.auth_update(&status),
                    }
                }
                for session in server.sessions() {
                    if changed && status.state == v1s::AuthState::Authenticated {
                        session
                            .activate_saved_model(&peer, super::SETUP_PAGE_AUTH_METHOD)
                            .await;
                    }
                    let current = session_config_options(&session).await;
                    let mut previous = session.last_config_options.lock().unwrap();
                    if previous.as_ref().is_some_and(|options| options != &current) {
                        *previous = Some(current.clone());
                        peer.session_update(
                            &session.acp_id,
                            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(current)),
                        );
                    }
                }
            }
            server.settings_watch.store(false, Ordering::Relaxed);
        }
    });
}

fn command_title(prefix: &str, name: &str, args: &str) -> String {
    if args.is_empty() {
        format!("{prefix}{name}")
    } else {
        format!("{prefix}{name} {args}")
    }
}

async fn refresh_available_commands(peer: &Arc<Peer>, session: &Arc<Session>) {
    match session.handles.session.commands().await {
        Ok(commands) => {
            let mut commands = crate::runtime::session::command_descriptors(commands);
            add_setup_commands(&mut commands);
            if session.needs_setup() || session.draft.lock().unwrap().is_some() {
                add_send_command(&mut commands);
            }
            commands.extend(session.skill_commands.clone());
            *session.commands.lock().unwrap() = commands.clone();
            notify_available_commands(peer, &session.acp_id, &commands);
        }
        Err(err) => tracing::warn!(%err, "acp: command refresh failed"),
    }
}

fn prompt_input(model: &ModelState, blocks: &[protocol::ContentBlock]) -> Result<InputMessage> {
    Ok(model.input_message_with_images(
        protocol::prompt_model_text(blocks),
        prompt_image_parts(blocks)?,
    ))
}

fn prompt_image_parts(blocks: &[protocol::ContentBlock]) -> Result<Vec<ContentPart>> {
    prompt_image_parts_with_limit(blocks, MAX_IMAGE_BYTES)
}

fn prompt_image_parts_with_limit(
    blocks: &[protocol::ContentBlock],
    max_total_bytes: usize,
) -> Result<Vec<ContentPart>> {
    let mut total_bytes = 0usize;
    let mut parts = Vec::new();
    for block in blocks {
        let protocol::ContentBlock::Image(image) = block else {
            continue;
        };
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        let (part, image_bytes) = image_part_from_base64(
            &image.data,
            &image.mime_type,
            remaining.min(MAX_IMAGE_BYTES),
        )?;
        total_bytes = total_bytes
            .checked_add(image_bytes)
            .ok_or_else(|| anyhow::anyhow!("prompt image size overflow"))?;
        parts.push(part);
    }
    Ok(parts)
}

/// Drive one prompt turn: stream the runtime's events to the client as
/// `session/update`s and resolve a stop reason. Honours `session/cancel`.
async fn run_prompt(peer: Arc<Peer>, session: Arc<Session>, mut input: InputMessage) -> StopReason {
    let mut provider_interruption_followups = 0usize;
    let mut cancel_rx = session.arm_cancel();
    loop {
        let (stop, result) =
            run_prompt_once(peer.clone(), session.clone(), input, &mut cancel_rx).await;
        if stop == StopReason::Cancelled {
            return stop;
        }
        let Some(result) = result else {
            return stop;
        };
        let next = if let Some(next) =
            provider_interruption_followup(&result, provider_interruption_followups)
        {
            provider_interruption_followups = provider_interruption_followups.saturating_add(1);
            next
        } else {
            // The engine already reviewed the turn and continued it in place;
            // its notices streamed with the turn's events.
            session
                .model
                .record_provider_result(result.success, result.error.as_deref());
            report_completion_check(&session, &result).await;
            if !result.success
                && let PeerLink::V2(link) = &peer.link
            {
                link.failed(
                    &session.acp_id,
                    result
                        .error
                        .as_deref()
                        .map(crate::runtime::session::turn_failure_message)
                        .unwrap_or_else(|| "Agent work failed".to_string()),
                );
            }
            return stop;
        };
        input = crate::session_state::task_completion::tag_continuation(
            session.model.input_message(next),
        );
    }
}

async fn run_prompt_once(
    peer: Arc<Peer>,
    session: Arc<Session>,
    mut input: InputMessage,
    cancel_rx: &mut oneshot::Receiver<()>,
) -> (StopReason, Option<everruns::Turn>) {
    let mut scope = crate::runtime::turn_scope::TurnScope::new(&mut input);
    let handles = session.handles.clone();
    let session_id = handles.session_id;
    let acp_id = session.acp_id.clone();

    // Subscribe before launching the turn so no early events are missed; the
    // broadcast only delivers events emitted after `subscribe`.
    let mut live = handles.events.subscribe();
    let initial_events = handles.host.events().await.unwrap_or_default();
    let observed = input
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("yolop.observe_admission"))
        .and_then(Value::as_str);
    let events_before = observed
        .and_then(|id| {
            initial_events.iter().position(|event| {
                matches!(&event.data,
        everruns_core::EventData::InputMessage(input) if input.message.id.to_string() == id)
            })
        })
        .unwrap_or(initial_events.len());
    let turn_handles = handles.clone();
    let turn_model = session.model.clone();
    // Set when the turn was retried with a reasoning effort, so the client's
    // effort selector is refreshed to the level now in force.
    let recovered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let turn_recovered = recovered.clone();
    let turn_peer = peer.clone();
    let turn_acp_id = acp_id.clone();
    let cancellation = scope.cancellation();
    let turn = tokio::spawn(async move {
        let notice = move |text: String| {
            turn_recovered.store(true, std::sync::atomic::Ordering::SeqCst);
            turn_peer.session_update(
                &turn_acp_id,
                SessionUpdate::AgentMessageChunk(protocol::text_chunk(text)),
            );
        };
        turn_handles
            .run_turn_with_reasoning_recovery(&turn_model, input, cancellation, &notice)
            .await
    });

    let mut translator = Translator::new();
    translator.provider = session.model.provider_name();
    let mut cancelled = false;

    loop {
        tokio::select! {
            biased;
            _ = &mut *cancel_rx => {
                cancelled = true;
                if let Err(error) = scope.cancel(&handles.session).await {
                    tracing::warn!(%error, "Engine cancellation acknowledgement failed");
                }
                break;
            }
            recv = live.recv() => match recv {
                Ok(event) => {
                    if event.session_id == session_id && scope.accepts(&handles.session, &event).await {
                        forward_event(&peer, &acp_id, &mut translator, &event);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // Overflow: catch up from the canonical event log and
                    // resubscribe at the current head.
                    live = handles.events.subscribe();
                    drain_events(&peer, &handles, events_before, &mut scope, &mut translator, &acp_id).await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = tokio::time::sleep(TURN_POLL_INTERVAL) => {
                if turn.is_finished() {
                    break;
                }
            }
        }
    }

    // Flush any tail events emitted between the last poll and completion. The
    // translator dedups by event id, so already-streamed events are skipped.
    drain_events(
        &peer,
        &handles,
        events_before,
        &mut scope,
        &mut translator,
        &acp_id,
    )
    .await;

    if cancelled {
        // Reply only after native cancellation and lifecycle finalization commit.
        let _ = turn.await;
        handles.report_herdr_state(crate::capabilities::herdr::HerdrState::Idle);
        return (StopReason::Cancelled, None);
    }

    let outcome = turn.await;
    if recovered.load(std::sync::atomic::Ordering::SeqCst) {
        emit_config_options(&peer, &session).await;
    }
    if let Some(notice) = handles.checkpoints.take_notice() {
        peer.session_update(
            &acp_id,
            SessionUpdate::AgentMessageChunk(protocol::text_chunk(notice)),
        );
    }
    match outcome {
        Ok(Ok(result)) if result.success => (StopReason::EndTurn, Some(result)),
        Ok(Ok(result)) => {
            if let Some(error) = &result.error {
                if let Some(action) = translator.recovery.filter(|action| action.explains(error)) {
                    // The actionable message was already emitted by the translator.
                    // Keep the v2 error stop reason, without a second chat bubble.
                    let mut result = result;
                    result.error = Some(action.editor().into());
                    return (StopReason::EndTurn, Some(result));
                }
                if let Some(exhaustion) =
                    crate::runtime::credit_exhaustion::CreditExhaustion::detect(error)
                {
                    // One markdown block with blank-line separated paragraphs so
                    // Paseo renders clickable links instead of gluing the raw
                    // provider text, the key URL, and the hint into one run.
                    // The engine's credit wait reports itself through its own
                    // `turn.credit_shortfall` notice.
                    let summary = crate::runtime::session::turn_failure_message(error);
                    peer.session_update(
                        &acp_id,
                        SessionUpdate::AgentMessageChunk(protocol::text_chunk(
                            exhaustion.markdown_block(&summary),
                        )),
                    );
                } else {
                    peer.session_update(
                        &acp_id,
                        SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                            "\n\nturn error: {}\n\n",
                            crate::runtime::session::turn_failure_message(error)
                        ))),
                    );
                    for hint in crate::runtime::session::turn_failure_hints(
                        error,
                        session.model.reasoning_effort().as_deref(),
                    ) {
                        peer.session_update(
                            &acp_id,
                            SessionUpdate::AgentMessageChunk(protocol::text_chunk(hint)),
                        );
                    }
                }
            }
            (StopReason::EndTurn, Some(result))
        }
        Ok(Err(err)) => {
            if let PeerLink::V2(link) = &peer.link {
                link.failed(&acp_id, format!("Agent work failed: {err}"));
            }
            peer.session_update(
                &acp_id,
                SessionUpdate::AgentMessageChunk(protocol::text_chunk(format!(
                    "turn failed: {err}"
                ))),
            );
            (StopReason::EndTurn, None)
        }
        Err(_) => (StopReason::Cancelled, None),
    }
}

const PROVIDER_INTERRUPTION_CONTINUATION: &str = "The provider connection was interrupted during the previous model step. Continue the current task from the durable conversation state. Do not repeat completed tool calls or settled work.";

fn provider_interruption_followup(
    turn_result: &everruns::Turn,
    followups: usize,
) -> Option<String> {
    if followups == 0
        && !turn_result.success
        && turn_result
            .error
            .as_deref()
            .is_some_and(|error| {
                let error = error.to_ascii_lowercase();
                error.contains("provider stream stall")
                    // A body failure can arrive after harmless SSE metadata, beyond
                    // the shared driver's pre-first-event reconnect boundary.
                    // Resume the durable turn, never replay settled tool actions.
                    || error.ends_with("stream error: transport error: error decoding response body")
            })
    {
        Some(PROVIDER_INTERRUPTION_CONTINUATION.to_string())
    } else {
        None
    }
}

/// A turn that ended on a question only the person can answer marks the
/// session blocked for herdr.
async fn report_completion_check(session: &Arc<Session>, result: &everruns::Turn) {
    let events = match session.handles.host.events().await {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(%error, "acp: cannot read the completion check");
            return;
        }
    };
    let background = session
        .task_registry
        .list(session.handles.session_id, None)
        .await
        .is_ok_and(|tasks| crate::session_state::task_completion::has_pending_execution(&tasks));
    if crate::session_state::task_completion::ended_blocked(&events, result, background) {
        session
            .handles
            .report_herdr_state(crate::capabilities::herdr::HerdrState::Blocked);
    }
}

/// Feed every not-yet-seen runtime event through the translator and emit the
/// resulting updates. Used to recover from broadcast lag and to flush the
/// turn's tail.
async fn drain_events(
    peer: &Arc<Peer>,
    handles: &RuntimeHandles,
    events_before: usize,
    scope: &mut crate::runtime::turn_scope::TurnScope,
    translator: &mut Translator,
    acp_id: &str,
) {
    let events = handles.host.events().await.unwrap_or_default();
    for event in events.iter().skip(events_before) {
        if event.session_id != handles.session_id || !scope.accepts(&handles.session, event).await {
            continue;
        }
        forward_event(peer, acp_id, translator, event);
    }
}

/// Send one runtime event's updates. A v2 link also sees the raw event on
/// either side of them, for what v1 has no update for (terminal output,
/// diffs, usage, message replacement).
fn forward_event(
    peer: &Peer,
    acp_id: &str,
    translator: &mut Translator,
    event: &everruns_core::events::Event,
) {
    if translator.has_seen(event) {
        return;
    }
    translator.terminal_updates = matches!(peer.link, PeerLink::V2(_));
    peer.before_event(acp_id, event);
    for update in translator.on_event(event) {
        peer.session_update(acp_id, update);
    }
    peer.after_event(acp_id, event);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_advertises_agent_handled_authentication() {
        let result = handle_initialize(
            InitializeParams::new(protocol::PROTOCOL_VERSION),
            super::super::advertised_auth_methods(false),
        );

        let value = serde_json::to_value(result).expect("serialize initialize response");
        assert_eq!(value["authMethods"][0]["id"], "codex_browser");
        assert_eq!(value["authMethods"][0]["name"], "Sign in with ChatGPT");
        assert_eq!(value["authMethods"][1]["id"], "openrouter_browser");
        assert_eq!(value["authMethods"][1]["name"], "Sign in with OpenRouter");
        assert_eq!(
            value["authMethods"].as_array().map(Vec::len),
            Some(2),
            "the setup page must not be advertised when it is off"
        );
    }

    #[test]
    fn detect_client_identity_prefers_client_info() {
        let paseo: Implementation = serde_json::from_value(serde_json::json!({
            "name": "Paseo",
            "version": "dev",
        }))
        .expect("paseo client_info");
        let identity = detect_client_identity(Some(&paseo), None);
        assert!(identity.is_paseo);
        assert_eq!(identity.context_value(), "paseo/dev");

        let zed: Implementation = serde_json::from_value(serde_json::json!({
            "name": "Zed",
            "version": "1.0",
        }))
        .expect("zed client_info");
        let identity = detect_client_identity(Some(&zed), None);
        assert!(!identity.is_paseo);
        assert_eq!(identity.context_value(), "zed/1.0");
    }

    #[test]
    fn detect_client_identity_falls_back_to_meta() {
        let mut meta = Meta::new();
        meta.insert("paseo".to_string(), serde_json::json!({"version": "9.9"}));
        let identity = detect_client_identity(None, Some(&meta));
        assert!(identity.is_paseo);
        assert_eq!(identity.context_value(), "paseo/9.9");

        let mut meta = Meta::new();
        meta.insert(
            "client".to_string(),
            serde_json::Value::String("zed".to_string()),
        );
        let identity = detect_client_identity(None, Some(&meta));
        assert!(!identity.is_paseo);
        assert_eq!(identity.context_value(), "zed");

        // client_info wins over meta.
        let zed: Implementation = serde_json::from_value(serde_json::json!({
            "name": "Zed",
            "version": "1.0",
        }))
        .expect("zed client_info");
        let mut meta = Meta::new();
        meta.insert("paseo".to_string(), serde_json::json!({"version": "9.9"}));
        let identity = detect_client_identity(Some(&zed), Some(&meta));
        assert_eq!(identity.context_value(), "zed/1.0");
    }

    #[test]
    fn detect_client_identity_env_override_then_unknown() {
        let key = crate::capabilities::host::ACP_CLIENT_ENV_OVERRIDE;
        let prior = std::env::var(key).ok();
        // SAFETY: single-threaded by test isolation; restored below.
        unsafe {
            std::env::set_var(key, "paseo:7.7");
        }
        assert_eq!(
            detect_client_identity(None, None).context_value(),
            "paseo/7.7"
        );
        // SAFETY: restoring the prior value before returning.
        unsafe {
            match prior {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert_eq!(
            detect_client_identity(None, None),
            EditorClientIdentity::unknown()
        );
    }

    /// The page covers every provider, so it is the fallback once the active
    /// provider has no login of its own. It only exists when enabled.
    #[test]
    fn setup_page_is_the_fallback_method_only_when_enabled() {
        let with_page = super::super::advertised_auth_methods(true);
        assert_eq!(
            select_setup_auth_method(&with_page, None, "openai").unwrap(),
            Some(super::super::SETUP_PAGE_AUTH_METHOD.to_string())
        );
        assert_eq!(
            select_setup_auth_method(&with_page, None, "codex").unwrap(),
            Some("codex_browser".to_string())
        );

        assert_eq!(
            select_setup_auth_method(&with_page, Some("anthropic"), "codex").unwrap(),
            Some(super::super::SETUP_PAGE_AUTH_METHOD.into())
        );
        let without_page = super::super::advertised_auth_methods(false);
        assert_eq!(
            select_setup_auth_method(&without_page, None, "openai").unwrap(),
            None
        );
    }

    #[test]
    fn setup_login_accepts_a_provider_name_for_its_browser_sign_in() {
        let methods = super::super::advertised_auth_methods(false);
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
        let methods = super::super::advertised_auth_methods(false);

        assert_eq!(
            select_setup_auth_method(&methods, None, "codex").unwrap(),
            Some("codex_browser".to_string())
        );
        assert_eq!(
            select_setup_auth_method(&methods, None, "openrouter").unwrap(),
            Some("openrouter_browser".to_string())
        );
    }

    fn turn_result(success: bool, error: Option<&str>) -> everruns::Turn {
        everruns_core::host::TurnResult {
            response: String::new(),
            iterations: 1,
            tool_calls_count: 0,
            success,
            error: error.map(str::to_string),
            stop_reason: if success {
                everruns_contracts::turn::TurnStopReason::EndTurn
            } else {
                everruns_contracts::turn::TurnStopReason::Error
            },
            turn_id: everruns_contracts::typed_id::TurnId::new(),
        }
        .into()
    }

    #[test]
    fn provider_stall_gets_one_fresh_continuation() {
        let stalled = turn_result(
            false,
            Some("LLM error: provider stream stall: no tokens for 120s"),
        );

        assert_eq!(
            provider_interruption_followup(&stalled, 0).as_deref(),
            Some(PROVIDER_INTERRUPTION_CONTINUATION)
        );
        assert_eq!(provider_interruption_followup(&stalled, 1), None);
    }

    #[test]
    fn provider_interruption_followup_ignores_other_turn_results() {
        assert_eq!(
            provider_interruption_followup(&turn_result(true, None), 0),
            None
        );
        for error in [
            "permanent provider error",
            "Stream error: Parser error: invalid SSE frame",
            "Failed to parse event: error decoding response body",
            "Stream error: Utf8 error",
            "Invalid provider credentials",
            "Provider quota exhausted",
        ] {
            assert_eq!(
                provider_interruption_followup(&turn_result(false, Some(error)), 0),
                None,
                "{error}"
            );
        }
    }

    #[test]
    fn prompt_image_parts_preserve_acp_inline_images() {
        let blocks = vec![
            protocol::ContentBlock::Text(protocol::TextContent::new("look")),
            protocol::ContentBlock::Image(protocol::ImageContent::new("ZmFrZQ==", "image/png")),
        ];

        let parts = prompt_image_parts(&blocks).expect("valid image");

        assert_eq!(parts.len(), 1);
        match &parts[0] {
            ContentPart::Image(image) => {
                assert_eq!(image.media_type.as_deref(), Some("image/png"));
                assert_eq!(image.base64.as_deref(), Some("ZmFrZQ=="));
                assert!(image.url.is_none());
            }
            other => panic!("expected image content part, got {other:?}"),
        }
    }

    #[test]
    fn prompt_image_parts_ignores_text_only_prompts() {
        let blocks = vec![protocol::ContentBlock::Text(protocol::TextContent::new(
            "hello",
        ))];

        assert!(
            prompt_image_parts(&blocks)
                .expect("text-only prompt")
                .is_empty()
        );
    }

    #[test]
    fn prompt_image_parts_enforce_aggregate_decoded_limit() {
        let blocks = vec![
            protocol::ContentBlock::Image(protocol::ImageContent::new("Zm9v", "image/png")),
            protocol::ContentBlock::Image(protocol::ImageContent::new("YmFy", "image/jpeg")),
        ];

        let err = prompt_image_parts_with_limit(&blocks, 5).expect_err("images exceed total limit");
        assert!(err.to_string().contains("max 2"));
    }
    #[test]
    fn translates_http_and_stdio_mcp_servers() {
        let servers: Vec<McpServer> = serde_json::from_value(json!([
            {
                "type": "http",
                "name": "docs",
                "url": "https://example.com/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t" }]
            },
            {
                "name": "fs",
                "command": "/usr/bin/mcp-fs",
                "args": ["--root", "/tmp"],
                "env": [{ "name": "RUST_LOG", "value": "info" }]
            }
        ]))
        .expect("valid ACP mcp servers");

        let scoped = scoped_mcp_servers_from_acp(&servers).expect("translated");

        let docs = scoped.get("docs").expect("http server present");
        assert_eq!(docs.transport_type, McpServerTransportType::Http);
        assert_eq!(docs.url, "https://example.com/mcp");
        assert_eq!(
            docs.headers.get("Authorization").map(String::as_str),
            Some("Bearer t")
        );

        let fs = scoped.get("fs").expect("stdio server present");
        assert_eq!(fs.transport_type, McpServerTransportType::Stdio);
        assert_eq!(fs.command.as_deref(), Some("/usr/bin/mcp-fs"));
        assert_eq!(fs.args, vec!["--root".to_string(), "/tmp".to_string()]);
        assert_eq!(fs.env.get("RUST_LOG").map(String::as_str), Some("info"));
    }

    #[test]
    fn rejects_unsupported_sse_mcp_transport() {
        let servers: Vec<McpServer> = serde_json::from_value(json!([
            { "type": "sse", "name": "stream", "url": "https://example.com/sse", "headers": [] }
        ]))
        .expect("valid ACP sse server");

        let error =
            scoped_mcp_servers_from_acp(&servers).expect_err("sse transport must be rejected");
        assert_eq!(error.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    }
}
