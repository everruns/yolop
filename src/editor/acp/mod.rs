//! Agent Client Protocol (ACP) support.
//!
//! ACP lets editors such as Zed drive yolop as an external agent over stdio
//! using newline-delimited JSON-RPC 2.0. Run it with `yolop --acp`; the editor
//! spawns that process, performs the `initialize` handshake, opens sessions
//! with `session/new`, and sends turns with `session/prompt`. yolop streams the
//! turn back as `session/update` notifications.
//!
//! See `knowledge/specs/acp.md` for the full surface and `README.md` for editor setup.
//!
//! The protocol is served by the Everruns Framework (`everruns::acp`), which
//! yolop shares with every Framework agent. Protocol work belongs there; here is
//! only what is yolop's own:
//!   * [`host`]: how sessions are built, saved and listed, and the setup page.
//!   * [`session`]: one session's turns, settings and background work.
//!   * [`commands`]: slash commands and `/setup` sign-in.
//!   * [`words`]: the text of a turn.
//!   * [`modes`]: approval levels as session modes.

mod commands;
mod host;
mod modes;
mod session;
pub(crate) mod setup_page;
mod words;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::capabilities::ClientUiContext;
use crate::capabilities::host::EditorClientIdentity;
use crate::config::SettingsStore;
use crate::runtime::session_log::session_dir_path;
use crate::runtime::{BuildOptions, BuiltRuntime, ProviderChoice, build_with_options};
use everruns::acp::agent_client_protocol::v1::schema::{AuthMethod, AuthMethodAgent};
use everruns::acp::host::SavedSession;
use everruns_contracts::typed_id::SessionId as RuntimeSessionId;
use everruns_core::ScopedMcpServers;

pub use host::{RuntimeFactory, SessionExtras, serve};

/// Id of the agent-handled method that opens the loopback setup page.
/// Advertised only when the page is enabled; `/setup` then treats it as the
/// generic fallback for providers with no browser login of their own.
pub(crate) const SETUP_PAGE_AUTH_METHOD: &str = "local_setup_page";

/// `setup_page` is on unless `--no-acp-setup-page` or `acp_setup_page = false`
/// turns it off. With it off the method is never advertised and no listener is
/// ever bound.
pub(crate) fn advertised_auth_methods(setup_page: bool) -> Vec<AuthMethod> {
    let mut methods = vec![
        AuthMethod::Agent(
            AuthMethodAgent::new("codex_browser", "Sign in with ChatGPT")
                .description("Open a browser to connect the Codex provider."),
        ),
        AuthMethod::Agent(
            AuthMethodAgent::new("openrouter_browser", "Sign in with OpenRouter")
                .description("Open a browser to create an OpenRouter API key."),
        ),
    ];
    if setup_page {
        methods.push(AuthMethod::Agent(
            AuthMethodAgent::new(SETUP_PAGE_AUTH_METHOD, "Open the yolop setup page")
                .description(
                    "Open a page served on localhost to connect a provider with an API key, a custom endpoint, or a model.",
                ),
        ));
    }
    methods
}

// The client appends these arguments to its configured launch, including
// --acp. Keep terminal-only IDs out of the protocol login dispatch table.
fn terminal_methods() -> impl Iterator<Item = (&'static str, &'static str, Vec<String>)> {
    [
        (
            "terminal_login",
            "Connect a provider in the terminal",
            vec!["login".into()],
        ),
        (
            "codex_terminal",
            "Sign in with ChatGPT using a device code",
            vec!["login".into(), "codex".into()],
        ),
    ]
    .into_iter()
}

/// Production [`RuntimeFactory`]: builds a real provider-backed runtime rooted
/// at the client-supplied `cwd` for each `session/new`. The provider, settings,
/// and session-log directory come from the CLI invocation and are shared
/// across every session the client opens.
struct ConfigRuntimeFactory {
    simulation: crate::simulation::Options,
    provider: ProviderChoice,
    provider_was_explicit: bool,
    settings: Arc<SettingsStore>,
    sessions_dir: PathBuf,
    /// `None` when the setup page is off, so nothing can bind a listener.
    setup_page: Option<setup_page::SetupPageService>,
    /// Operator `--env-context` defaults, shared across sessions.
    extra_environment_context: Vec<(String, String)>,
    /// `--coordinator`: every session on this connection coordinates threads.
    coordinator: bool,
    /// Editor identity from `initialize`, shared across sessions on this
    /// connection. `None` until the client initializes.
    client_identity: std::sync::Mutex<Option<EditorClientIdentity>>,
}

impl ConfigRuntimeFactory {
    // A client can authenticate before creating its first session. Resolve
    // the default again on the same connection, respecting pinned launches.
    fn current_provider(&self, settings: &crate::config::Settings) -> ProviderChoice {
        if self.provider_was_explicit || self.simulation.enabled() {
            return self.provider.clone();
        }
        let name = settings
            .default_provider
            .as_deref()
            .unwrap_or_else(|| ProviderChoice::from_env_or_settings(settings).provider_name());
        // Match startup's offline recovery for suspended local inference.
        if name == "local" {
            return ProviderChoice::Sim;
        }
        if name == self.provider.provider_name() {
            return self.provider.clone();
        }
        crate::runtime::resolve_for_settings(name, settings)
            .map(|resolved| resolved.choice)
            .unwrap_or_else(|_| self.provider.clone())
    }

    // A successful login should repair an unusable default without changing
    // the choice of a user who is connecting an additional account.
    fn activate_login(&self, name: &str) -> Result<()> {
        let settings = self.settings.snapshot();
        let current = self.current_provider(&settings);
        if !self.provider_was_explicit
            && (matches!(current, ProviderChoice::Sim)
                || current.model_with_provider(&settings).is_err())
        {
            self.settings.set_default_provider(Some(name.to_string()))?;
        }
        Ok(())
    }
}

#[async_trait]
impl RuntimeFactory for ConfigRuntimeFactory {
    async fn session_exists(&self, session_id: RuntimeSessionId) -> bool {
        let session_dir = session_dir_path(&self.sessions_dir, session_id);
        crate::runtime::saved_sessions::exists(&session_dir, session_id).await
    }

    fn implicit_setup(&self) -> bool {
        !(self.simulation.enabled()
            || self.provider_was_explicit && matches!(self.provider, ProviderChoice::Sim))
    }

    fn simulation_enabled(&self) -> bool {
        self.simulation.enabled()
    }

    fn auth_status(&self) -> everruns::acp::agent_client_protocol::v1::schema::AuthStatusResponse {
        use crate::capabilities::model_discovery::provider_is_usable;
        use everruns::acp::agent_client_protocol::v1::schema::{
            AuthAccount, AuthState, AuthStatusResponse,
        };
        if !self.implicit_setup() {
            return AuthStatusResponse::new(AuthState::NotRequired);
        }
        let settings = self.settings.snapshot();
        let provider = self.current_provider(&settings);
        let active = provider.provider_name();
        let keyless = |name: &str| {
            matches!(name, "ollama" | "custom")
                && !settings.has_token(name)
                && !crate::runtime::Provider::from_name(name).is_some_and(|p| {
                    p.token_env_vars()
                        .iter()
                        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
                })
        };
        let state = if active == "llmsim" || provider.model_with_provider(&settings).is_err() {
            AuthState::Unauthenticated
        } else if keyless(active) {
            AuthState::NotRequired
        } else {
            AuthState::Authenticated
        };
        // Only static provider labels cross the wire. No identifiers from
        // stored credentials, custom endpoint URLs or profile names.
        let accounts = crate::runtime::SETUP_PROVIDERS
            .iter()
            .copied()
            .filter(|name| provider_is_usable(&settings, name))
            .filter(|name| !keyless(name))
            .map(|name| AuthAccount::new(name).active(name == active))
            .collect();
        AuthStatusResponse::new(state).accounts(accounts)
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        if self.simulation.enabled() {
            return Vec::new();
        }
        advertised_auth_methods(self.setup_page.is_some())
    }

    async fn authenticate(&self, method_id: &str) -> Result<()> {
        anyhow::ensure!(
            !self.simulation.enabled(),
            "authentication is disabled in simulation"
        );
        match method_id {
            "codex_browser" => {
                let auth = crate::auth::codex::sign_in_with_browser(&self.settings).await?;
                self.settings.set_codex_auth(auth)?;
                self.activate_login("codex")
            }
            "openrouter_browser" => {
                let key = crate::auth::openrouter::login_with_browser().await?;
                self.settings.set_token("openrouter".to_string(), key)?;
                self.activate_login("openrouter")
            }
            SETUP_PAGE_AUTH_METHOD if self.setup_page.is_some() => self
                .setup_page
                .as_ref()
                .expect("checked by the guard")
                .run_to_completion()
                .await
                .map(|_| ()),
            _ => anyhow::bail!("unknown authentication method `{method_id}`"),
        }
    }

    async fn codex_device_login(&self, on_code: host::DeviceCodeSink) -> Result<()> {
        anyhow::ensure!(
            !self.simulation.enabled(),
            "authentication is disabled in simulation"
        );
        let client_id = crate::auth::codex::device_sign_in_client_id(&self.settings.snapshot())?;
        let pending = crate::auth::codex::start_device_login(&client_id).await?;
        on_code(&pending.verification_uri, &pending.user_code);
        let auth = crate::auth::codex::complete_device_login(pending).await?;
        self.settings.set_codex_auth(auth)?;
        self.activate_login("codex")
    }

    async fn logout(&self) -> Result<()> {
        anyhow::ensure!(
            !self.simulation.enabled(),
            "authentication is disabled in simulation"
        );
        // ACP logout has no provider parameter. Only sign out the active
        // default, preserving other saved credentials and custom endpoints.
        let settings = self.settings.snapshot();
        let provider = self.current_provider(&settings);
        let name = provider.provider_name();
        if matches!(name, "custom" | "ollama") {
            self.settings.clear_token(name)?;
        } else {
            crate::capabilities::setup_cli::SetupCliCapability::logout(&self.settings, name)
                .await
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    async fn delete_session(&self, session_id: RuntimeSessionId) -> Result<()> {
        host::delete_saved_session(&self.sessions_dir, session_id).await
    }

    async fn list_sessions(&self, cwd: Option<&std::path::Path>) -> Vec<SavedSession> {
        let sessions_dir = self.sessions_dir.clone();
        let cwd = cwd.map(std::path::Path::to_path_buf);
        tokio::task::spawn_blocking(move || {
            host::list_saved_sessions(&sessions_dir, cwd.as_deref())
        })
        .await
        .unwrap_or_default()
    }

    async fn setup_page_url(&self) -> Option<String> {
        match self.setup_page.as_ref()?.url().await {
            Ok(url) => Some(url),
            Err(err) => {
                tracing::warn!(%err, "acp: could not start the setup page");
                None
            }
        }
    }

    async fn wait_for_setup_page(&self) -> bool {
        let Some(page) = self.setup_page.as_ref() else {
            return false;
        };
        match page.wait().await {
            Ok(summary) => summary.starts_with("setup: provider="),
            Err(err) => {
                tracing::debug!(%err, "acp: setup page closed without saving");
                false
            }
        }
    }

    async fn build(
        &self,
        cwd: PathBuf,
        resume_session_id: Option<RuntimeSessionId>,
        client_mcp_servers: ScopedMcpServers,
        ask_user: Arc<dyn everruns_core::builtins::ask_user::AskUser>,
        extras: SessionExtras,
    ) -> Result<BuiltRuntime> {
        // ACP sessions always carry the editor entry: detected identity, or
        // `unknown` when the client never identified itself. It wins over a
        // CLI `--env-context editor=...` default on the reserved key.
        let editor_context_value = Some(
            self.client_identity
                .lock()
                .expect("acp client identity poisoned")
                .clone()
                .unwrap_or_else(EditorClientIdentity::unknown)
                .context_value(),
        );
        build_with_options(
            cwd,
            self.current_provider(&self.settings.snapshot()),
            resume_session_id,
            self.sessions_dir.clone(),
            self.settings.clone(),
            BuildOptions {
                simulation: self.simulation.clone(),
                client_ui: ClientUiContext::Acp,
                ask_user_responder: Some(ask_user),
                acp_restore_session_model: !self.provider_was_explicit,
                client_mcp_servers,
                tool_observer: extras.tool_observer,
                client_system_prompt: extras.system_prompt,
                additional_directories: extras.additional_directories,
                extra_environment_context: self.extra_environment_context.clone(),
                editor_context_value,
                coordinator: self.coordinator,
                ..BuildOptions::default()
            },
        )
        .await
    }

    fn note_client_identity(&self, identity: EditorClientIdentity) {
        *self
            .client_identity
            .lock()
            .expect("acp client identity poisoned") = Some(identity);
    }
}

/// Serve the ACP agent over this process's stdin/stdout until the client
/// disconnects. Tracing still writes to stderr, keeping stdout clean for the
/// protocol.
#[allow(clippy::too_many_arguments)]
pub async fn run_stdio(
    provider: ProviderChoice,
    provider_was_explicit: bool,
    settings: Arc<SettingsStore>,
    sessions_dir: PathBuf,
    setup_page: bool,
    extra_environment_context: Vec<(String, String)>,
    coordinator: bool,
    simulation: crate::simulation::Options,
) -> Result<()> {
    let factory = Arc::new(ConfigRuntimeFactory {
        simulation,
        provider,
        provider_was_explicit,
        setup_page: setup_page.then(|| setup_page::SetupPageService::new(settings.clone())),
        settings,
        sessions_dir,
        extra_environment_context,
        coordinator,
        client_identity: std::sync::Mutex::new(None),
    });
    serve(tokio::io::stdin(), tokio::io::stdout(), factory).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        InitializeRequest, InitializeResponse, NewSessionRequest, PromptRequest, SessionId,
        SessionModeId, SessionNotification, SessionUpdate, SetSessionModeRequest, StopReason,
    };
    use agent_client_protocol::v1::{ConnectionTo, SessionMessage};
    use agent_client_protocol::{Agent, ByteStreams, Client, JsonRpcRequest};
    use everruns::acp::agent_client_protocol;
    use everruns::acp::agent_client_protocol::schema::ProtocolVersion;
    use everruns_llmsim::{LlmSimConfig, SimToolCall, SimTurn};
    use futures::Future;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    /// Scripted [`RuntimeFactory`] for tests: each session gets its own
    /// offline llmsim runtime rooted at the supplied `cwd`. The session-log
    /// directory is a kept tempdir (OS cleans `/tmp`) so it outlives the
    /// runtime, which canonicalizes and retains its paths.
    struct ScriptedFactory {
        config: LlmSimConfig,
        sessions_dir: PathBuf,
        settings: Arc<SettingsStore>,
    }

    struct AdmissionFactory {
        inner: ScriptedFactory,
        session: Arc<std::sync::Mutex<Option<everruns::Session>>>,
    }

    #[async_trait]
    impl RuntimeFactory for AdmissionFactory {
        async fn session_exists(&self, id: RuntimeSessionId) -> bool {
            self.inner.session_exists(id).await
        }

        async fn build(
            &self,
            cwd: PathBuf,
            resume_session_id: Option<RuntimeSessionId>,
            client_mcp_servers: ScopedMcpServers,
            ask_user: Arc<dyn everruns_core::builtins::ask_user::AskUser>,
            extras: SessionExtras,
        ) -> Result<BuiltRuntime> {
            let built = self
                .inner
                .build(cwd, resume_session_id, client_mcp_servers, ask_user, extras)
                .await?;
            *self.session.lock().unwrap() = Some(built.handles.session.clone());
            Ok(built)
        }
    }

    #[async_trait]
    impl RuntimeFactory for ScriptedFactory {
        async fn session_exists(&self, session_id: RuntimeSessionId) -> bool {
            let session_dir = session_dir_path(&self.sessions_dir, session_id);
            crate::runtime::saved_sessions::exists(&session_dir, session_id).await
        }

        async fn list_sessions(&self, cwd: Option<&std::path::Path>) -> Vec<SavedSession> {
            host::list_saved_sessions(&self.sessions_dir, cwd)
        }

        async fn delete_session(&self, session_id: RuntimeSessionId) -> Result<()> {
            host::delete_saved_session(&self.sessions_dir, session_id).await
        }

        fn auth_methods(&self) -> Vec<AuthMethod> {
            vec![AuthMethod::Agent(AuthMethodAgent::new(
                "test_connect_openai",
                "Connect OpenAI for tests",
            ))]
        }

        async fn authenticate(&self, method_id: &str) -> Result<()> {
            anyhow::ensure!(
                method_id == "test_connect_openai",
                "unknown test auth method"
            );
            self.settings
                .set_token("openai".to_string(), "test-token".to_string())
        }

        async fn codex_device_login(&self, on_code: host::DeviceCodeSink) -> Result<()> {
            on_code("https://auth.example/codex/device", "TEST-CODE");
            self.settings
                .set_token("openai".to_string(), "test-token".to_string())
        }

        async fn build(
            &self,
            cwd: PathBuf,
            resume_session_id: Option<RuntimeSessionId>,
            client_mcp_servers: ScopedMcpServers,
            ask_user: Arc<dyn everruns_core::builtins::ask_user::AskUser>,
            extras: SessionExtras,
        ) -> Result<BuiltRuntime> {
            build_with_options(
                cwd,
                ProviderChoice::Sim,
                resume_session_id,
                self.sessions_dir.clone(),
                self.settings.clone(),
                BuildOptions {
                    llmsim_override: Some(self.config.clone().with_model("llmsim-yolop")),
                    client_ui: ClientUiContext::Acp,
                    ask_user_responder: Some(ask_user),
                    client_mcp_servers,
                    tool_observer: extras.tool_observer,
                    client_system_prompt: extras.system_prompt,
                    additional_directories: extras.additional_directories,
                    ..BuildOptions::default()
                },
            )
            .await
        }
    }

    /// Like [`ScriptedFactory`], but after each build it records the MCP server
    /// names actually wired into the session, so a wire-level `session/new` test
    /// can assert the client's `mcpServers` reached the runtime end to end.
    struct RecordingFactory {
        config: LlmSimConfig,
        sessions_dir: PathBuf,
        settings: Arc<SettingsStore>,
        seen_servers: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl RuntimeFactory for RecordingFactory {
        async fn session_exists(&self, session_id: RuntimeSessionId) -> bool {
            let session_dir = session_dir_path(&self.sessions_dir, session_id);
            crate::runtime::saved_sessions::exists(&session_dir, session_id).await
        }

        async fn build(
            &self,
            cwd: PathBuf,
            resume_session_id: Option<RuntimeSessionId>,
            client_mcp_servers: ScopedMcpServers,
            ask_user: Arc<dyn everruns_core::builtins::ask_user::AskUser>,
            extras: SessionExtras,
        ) -> Result<BuiltRuntime> {
            let built = build_with_options(
                cwd,
                ProviderChoice::Sim,
                resume_session_id,
                self.sessions_dir.clone(),
                self.settings.clone(),
                BuildOptions {
                    llmsim_override: Some(self.config.clone().with_model("llmsim-yolop")),
                    client_ui: ClientUiContext::Acp,
                    ask_user_responder: Some(ask_user),
                    client_mcp_servers,
                    tool_observer: extras.tool_observer,
                    client_system_prompt: extras.system_prompt,
                    additional_directories: extras.additional_directories,
                    ..BuildOptions::default()
                },
            )
            .await?;
            *self.seen_servers.lock().unwrap() = built
                .handles
                .configured_mcp_servers()
                .keys()
                .cloned()
                .collect();
            Ok(built)
        }
    }

    /// Like [`ScriptedFactory`], but advertising a loopback setup page so the
    /// no-provider hint has something to link to. Stands in for an
    /// run with the page enabled without binding a real port.
    struct SetupHintFactory {
        inner: ScriptedFactory,
        url: String,
    }

    #[async_trait]
    impl RuntimeFactory for SetupHintFactory {
        fn auth_methods(&self) -> Vec<AuthMethod> {
            advertised_auth_methods(true)
        }

        async fn session_exists(&self, session_id: RuntimeSessionId) -> bool {
            self.inner.session_exists(session_id).await
        }

        async fn setup_page_url(&self) -> Option<String> {
            Some(self.url.clone())
        }

        async fn build(
            &self,
            cwd: PathBuf,
            resume_session_id: Option<RuntimeSessionId>,
            client_mcp_servers: ScopedMcpServers,
            ask_user: Arc<dyn everruns_core::builtins::ask_user::AskUser>,
            extras: SessionExtras,
        ) -> Result<BuiltRuntime> {
            self.inner
                .build(cwd, resume_session_id, client_mcp_servers, ask_user, extras)
                .await
        }
    }

    struct SdkClient {
        cx: ConnectionTo<Agent>,
        init: InitializeResponse,
    }

    impl SdkClient {
        async fn new_session(
            &self,
        ) -> agent_client_protocol::Result<agent_client_protocol::v1::ActiveSession<'static, Agent>>
        {
            let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
            self.new_session_at(cwd).await
        }

        async fn new_session_at(
            &self,
            cwd: PathBuf,
        ) -> agent_client_protocol::Result<agent_client_protocol::v1::ActiveSession<'static, Agent>>
        {
            self.cx
                .build_session_from(NewSessionRequest::new(cwd))
                .block_task()
                .start_session()
                .await
                .map(|setup| setup.session)
        }

        async fn prompt(
            session: &mut agent_client_protocol::v1::ActiveSession<'static, Agent>,
            prompt: &str,
        ) -> agent_client_protocol::Result<PromptRun> {
            session.send_prompt(prompt)?;
            collect_prompt_run(session).await
        }
    }

    struct PromptRun {
        stop_reason: StopReason,
        updates: Vec<Value>,
    }

    impl PromptRun {
        fn updates_of_kind(&self, kind: &str) -> Vec<&Value> {
            self.updates
                .iter()
                .filter(|u| u.get("sessionUpdate").and_then(Value::as_str) == Some(kind))
                .collect()
        }

        fn assistant_text(&self) -> String {
            self.updates_of_kind("agent_message_chunk")
                .iter()
                .filter_map(|u| {
                    u.get("content")
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                })
                .collect::<Vec<_>>()
                .join("")
        }
    }

    async fn with_sdk_client<T, F, Fut>(config: LlmSimConfig, op: F) -> T
    where
        F: FnOnce(SdkClient) -> Fut + Send + 'static,
        Fut: Future<Output = agent_client_protocol::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        with_sdk_client_completion(config, op).await
    }

    async fn with_sdk_client_completion<T, F, Fut>(config: LlmSimConfig, op: F) -> T
    where
        F: FnOnce(SdkClient) -> Fut + Send + 'static,
        Fut: Future<Output = agent_client_protocol::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let settings = Arc::new(SettingsStore::open(sessions.join("settings.toml")));
        let factory = Arc::new(ScriptedFactory {
            config,
            sessions_dir: sessions,
            settings,
        });
        with_factory(factory, op).await
    }

    /// Drive `serve` over duplex pipes with an arbitrary factory. Shared by the
    /// scripted-runtime fixtures and by tests that need a factory of their own.
    async fn with_factory<T, Fa, F, Fut>(factory: Arc<Fa>, op: F) -> T
    where
        Fa: RuntimeFactory,
        F: FnOnce(SdkClient) -> Fut + Send + 'static,
        Fut: Future<Output = agent_client_protocol::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let (client_w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let _ = serve(agent_r, agent_w, factory).await;
        });
        let transport = ByteStreams::new(client_w.compat_write(), client_r.compat());

        Client
            .v1()
            .name("test-client")
            .connect_with(transport, async move |cx| {
                let init = cx
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                op(SdkClient { cx, init }).await
            })
            .await
            .expect("SDK ACP client run")
    }

    async fn collect_prompt_run(
        session: &mut agent_client_protocol::v1::ActiveSession<'static, Agent>,
    ) -> agent_client_protocol::Result<PromptRun> {
        let mut updates = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(15), session.read_update()).await {
                Ok(Ok(SessionMessage::Message(dispatch))) => {
                    let message = dispatch.to_untyped_message()?;
                    if message.method() == "session/update" {
                        let notification: SessionNotification =
                            serde_json::from_value(message.params().clone())?;
                        updates.push(serde_json::to_value(notification.update)?);
                    }
                }
                Ok(Ok(SessionMessage::PromptResponse(response))) => {
                    return Ok(PromptRun {
                        stop_reason: response?.stop_reason,
                        updates,
                    });
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(err),
                Err(_) => {
                    return Err(agent_client_protocol::Error::internal_error()
                        .data("timed out waiting for prompt update"));
                }
            }
        }
    }

    /// Whether the session emits the no-provider setup link. Returns as soon as
    /// the link arrives, or once the stream goes quiet.
    async fn collect_setup_hint(
        session: &mut agent_client_protocol::v1::ActiveSession<'static, Agent>,
        url: &str,
    ) -> bool {
        let deadline = Duration::from_secs(3);
        loop {
            let update = match tokio::time::timeout(deadline, session.read_update()).await {
                Ok(Ok(SessionMessage::Message(dispatch))) => {
                    let Ok(message) = dispatch.to_untyped_message() else {
                        continue;
                    };
                    if message.method() != "session/update" {
                        continue;
                    }
                    let Ok(notification) =
                        serde_json::from_value::<SessionNotification>(message.params().clone())
                    else {
                        continue;
                    };
                    notification.update
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => return false,
            };
            if let SessionUpdate::AgentMessageChunk(chunk) = update
                && serde_json::to_value(&chunk)
                    .map(|value| value.to_string().contains(url))
                    .unwrap_or(false)
            {
                return true;
            }
        }
    }

    async fn collect_available_commands(
        session: &mut agent_client_protocol::v1::ActiveSession<'static, Agent>,
    ) -> agent_client_protocol::Result<Vec<Value>> {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let update = match session.read_update().await {
                    Ok(SessionMessage::Message(dispatch)) => {
                        let message = dispatch.to_untyped_message()?;
                        if message.method() != "session/update" {
                            continue;
                        }
                        let notification: SessionNotification =
                            serde_json::from_value(message.params().clone())?;
                        notification.update
                    }
                    Ok(_) => continue,
                    Err(err) => return Err(err),
                };
                if matches!(update, SessionUpdate::AvailableCommandsUpdate(_)) {
                    return Ok(vec![serde_json::to_value(update)?]);
                }
            }
        })
        .await
        .map_err(|_| {
            agent_client_protocol::Error::internal_error()
                .data("timed out waiting for available_commands_update")
        })?
    }

    async fn send_json(w: &mut DuplexStream, value: Value) {
        let line = value.to_string();
        w.write_all(line.as_bytes()).await.unwrap();
        w.write_all(b"\n").await.unwrap();
        w.flush().await.unwrap();
    }

    async fn next_json(reader: &mut Lines<BufReader<DuplexStream>>) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(30), reader.next_line())
            .await
            .expect("timed out")
            .expect("read line")
            .expect("stream open");
        serde_json::from_str(&line).expect("valid json")
    }

    async fn collect_until_response_id(
        reader: &mut Lines<BufReader<DuplexStream>>,
        id: i64,
    ) -> (Value, Vec<Value>) {
        let mut updates = Vec::new();
        loop {
            let msg = next_json(reader).await;
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                updates.push(msg);
                continue;
            }
            if msg.get("id").and_then(Value::as_i64) == Some(id)
                && (msg.get("result").is_some() || msg.get("error").is_some())
            {
                return (msg, updates);
            }
        }
    }

    fn start_raw_server(
        config: LlmSimConfig,
        sessions_dir: PathBuf,
    ) -> (
        DuplexStream,
        Lines<BufReader<DuplexStream>>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let settings = Arc::new(SettingsStore::open(sessions_dir.join("settings.toml")));
        start_raw_server_with_settings(config, sessions_dir, settings)
    }

    fn start_raw_server_with_settings(
        config: LlmSimConfig,
        sessions_dir: PathBuf,
        settings: Arc<SettingsStore>,
    ) -> (
        DuplexStream,
        Lines<BufReader<DuplexStream>>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (client_w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        let factory = Arc::new(ScriptedFactory {
            config,
            sessions_dir,
            settings,
        });
        let server = tokio::spawn(async move { serve(agent_r, agent_w, factory).await });
        (client_w, BufReader::new(client_r).lines(), server)
    }

    fn update_texts(updates: &[Value], kind: &str) -> Vec<String> {
        updates
            .iter()
            .filter_map(|msg| msg.get("params")?.get("update")?.as_object())
            .filter(|update| update.get("sessionUpdate").and_then(Value::as_str) == Some(kind))
            .filter_map(|update| update.get("content")?.get("text").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }

    #[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
    #[request(method = "does/not/exist", response = Value)]
    struct UnknownRequest {}

    /// The protocol lives in the Framework. A direct dependency on the SDK
    /// would be the start of a second implementation here.
    #[test]
    fn the_protocol_sdk_comes_only_through_the_framework() {
        let manifest = include_str!("../../../Cargo.toml");
        assert!(!manifest.contains("agent-client-protocol"));
    }

    fn fixed(text: &str) -> LlmSimConfig {
        LlmSimConfig::fixed(text)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn initialize_advertises_protocol_version_and_capabilities() {
        let init = with_sdk_client(fixed("hi"), |client| async move { Ok(client.init) }).await;
        assert_eq!(init.protocol_version, ProtocolVersion::V1);
        assert!(init.agent_capabilities.load_session);
        assert!(init.agent_capabilities.prompt_capabilities.embedded_context);
        // Client-provided MCP servers over `http` are accepted (#1).
        assert!(init.agent_capabilities.mcp_capabilities.http);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_new_wires_client_mcp_servers_into_session() {
        // End to end over the wire: a `session/new` carrying `mcpServers`
        // (one http, one stdio) must land both servers on the built session.
        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let settings = Arc::new(SettingsStore::open(sessions.join("settings.toml")));
        let seen_servers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = Arc::new(RecordingFactory {
            config: fixed("hi"),
            sessions_dir: sessions,
            settings,
            seen_servers: seen_servers.clone(),
        });

        let (client_w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        let _server = tokio::spawn(async move {
            let _ = serve(agent_r, agent_w, factory).await;
        });
        let mut w = client_w;
        let mut reader = BufReader::new(client_r).lines();

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "session/new",
                "params": {
                    "cwd": cwd,
                    "mcpServers": [
                        { "type": "http", "name": "docs", "url": "https://example.com/mcp", "headers": [] },
                        { "name": "fs", "command": "/usr/bin/mcp-fs", "args": [], "env": [] }
                    ]
                }
            }),
        )
        .await;
        let (resp, _) = collect_until_response_id(&mut reader, 1).await;
        assert!(resp.get("result").is_some(), "session/new failed: {resp}");

        let names = seen_servers.lock().unwrap().clone();
        assert!(
            names.contains(&"docs".to_string()) && names.contains(&"fs".to_string()),
            "client mcpServers must reach the session; wired: {names:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_mcp_server_is_discovered_and_its_tool_executes() {
        // Live round-trip: a real stdio MCP server (the Python echo fixture)
        // supplied via `session/new` `mcpServers` must be discovered and its
        // tool actually executed. The server writes a marker file on each call,
        // so the filesystem proves execution — nothing is mocked but the LLM.
        let test = "client_mcp_server_is_discovered_and_its_tool_executes";
        let Some(python) = crate::testing::mcp_e2e::require_python3(test) else {
            return;
        };
        let marker = tempfile::tempdir().expect("marker tempdir").keep();
        let tool = crate::testing::mcp_e2e::mcp_tool("echo", "echo");
        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        // The scripted model calls the client-supplied server's tool on the turn.
        let (mut w, mut reader, _server) = start_raw_server(
            crate::testing::mcp_e2e::script(&tool, "hello-acp-mcp"),
            sessions,
        );

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        let fixture = crate::testing::mcp_e2e::fixture_server();
        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "session/new",
                "params": {
                    "cwd": cwd,
                    "mcpServers": [{
                        "name": "echo",
                        "command": python.to_str().unwrap(),
                        "args": [ fixture.to_str().unwrap(), marker.to_str().unwrap() ],
                        "env": []
                    }]
                }
            }),
        )
        .await;
        let (new_resp, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        // Approval off keeps the soft-approval prompt out, so this test
        // isolates MCP discovery and execution.
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/set_mode",
                    "params": { "sessionId": session_id, "modeId": "off" } }),
        )
        .await;
        collect_until_response_id(&mut reader, 2).await;

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "use the echo tool" }] }
            }),
        )
        .await;
        collect_until_response_id(&mut reader, 3).await;

        let called = marker.join("echo.called");
        assert!(
            called.exists(),
            "the client-supplied MCP server must be discovered and its tool executed (marker missing)"
        );
        let body = std::fs::read_to_string(&called).unwrap();
        assert!(
            body.contains("hello-acp-mcp"),
            "the server should receive the call arguments: {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertises_modes_and_set_mode_switches_level() {
        with_sdk_client(fixed("hi"), |client| async move {
            // A new session advertises the three approval levels, defaulting to
            // `normal`.
            let cwd1 = tempfile::tempdir().expect("cwd tempdir").keep();
            let s1 = client
                .cx
                .send_request(NewSessionRequest::new(cwd1))
                .block_task()
                .await?;
            let modes1 = s1.modes.clone().expect("modes advertised");
            assert_eq!(modes1.current_mode_id.to_string(), "normal");
            let ids: Vec<String> = modes1
                .available_modes
                .iter()
                .map(|m| m.id.to_string())
                .collect();
            assert_eq!(ids, vec!["protective", "normal", "off"]);

            // Switching the mode persists the approval level.
            client
                .cx
                .send_request(SetSessionModeRequest::new(
                    s1.session_id.clone(),
                    SessionModeId::new("protective"),
                ))
                .block_task()
                .await?;

            // A fresh session (the level is a shared setting) now reports the
            // switched level as current.
            let cwd2 = tempfile::tempdir().expect("cwd tempdir").keep();
            let s2 = client
                .cx
                .send_request(NewSessionRequest::new(cwd2))
                .block_task()
                .await?;
            assert_eq!(
                s2.modes
                    .expect("modes advertised")
                    .current_mode_id
                    .to_string(),
                "protective"
            );
            Ok(())
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_mode_with_unknown_id_is_invalid_params() {
        let err = with_sdk_client(fixed("hi"), |client| async move {
            let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
            let session = client
                .cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let result = client
                .cx
                .send_request(SetSessionModeRequest::new(
                    session.session_id.clone(),
                    SessionModeId::new("whenever"),
                ))
                .block_task()
                .await;
            Ok(result.expect_err("unknown mode must be rejected"))
        })
        .await;
        assert_eq!(err.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    }

    /// Collect the tool-call statuses (from `tool_call` and `tool_call_update`)
    /// seen for a raw prompt. Yolop has no hard tool gate, so any
    /// `session/request_permission` fails the test.
    async fn statuses_for_prompt(
        w: &mut DuplexStream,
        reader: &mut Lines<BufReader<DuplexStream>>,
        session_id: &str,
        prompt_id: i64,
    ) -> Vec<String> {
        send_json(
            w,
            json!({
                "jsonrpc": "2.0", "id": prompt_id, "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "go" }] }
            }),
        )
        .await;

        let mut statuses = Vec::new();
        loop {
            let msg = next_json(reader).await;
            match msg.get("method").and_then(Value::as_str) {
                Some("session/request_permission") => {
                    panic!("yolop must not hard-gate tools: {msg}")
                }
                Some("session/update") => {
                    if let Some(status) = msg["params"]["update"]
                        .get("status")
                        .and_then(Value::as_str)
                    {
                        statuses.push(status.to_string());
                    }
                }
                _ => {
                    if msg.get("id").and_then(Value::as_i64) == Some(prompt_id)
                        && (msg.get("result").is_some() || msg.get("error").is_some())
                    {
                        return statuses;
                    }
                }
            }
        }
    }

    /// Drive initialize → new session → set protective, returning the raw
    /// channel plus the session id, ready for a prompt.
    async fn protective_session(
        config: LlmSimConfig,
        sessions_dir: PathBuf,
    ) -> (
        DuplexStream,
        Lines<BufReader<DuplexStream>>,
        tokio::task::JoinHandle<Result<()>>,
        String,
    ) {
        let (mut w, mut reader, server) = start_raw_server(config, sessions_dir);
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_resp, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/set_mode",
                    "params": { "sessionId": session_id, "modeId": "protective" } }),
        )
        .await;
        collect_until_response_id(&mut reader, 2).await;

        (w, reader, server, session_id)
    }

    fn one_decision() -> LlmSimConfig {
        LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "ask_user".to_string(),
                arguments: json!({ "questions": [{
                    "kind": "choice", "id": "deploy", "header": "Deploy",
                    "question": "Ship it now?", "allow_other": false,
                    "options": [
                        { "label": "Ship", "description": "deploy now" },
                        { "label": "Wait", "description": "hold until Monday" }
                    ]
                }] }),
                id: Some("call_ask".to_string()),
            }]),
            SimTurn::Assistant("done".to_string()),
        ])
    }

    /// Run one prompt whose model asks a decision, answering any
    /// `elicitation/create` with `answer`. Returns the elicitation request (if
    /// one came) and every session update seen.
    async fn ask_decision_over_acp(
        client_capabilities: Value,
        answer: Value,
    ) -> (Option<Value>, String) {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(one_decision(), sessions.path().to_path_buf());
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                    "params": { "protocolVersion": 1, "clientCapabilities": client_capabilities } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;
        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_resp, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_resp["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "go" }] } }),
        )
        .await;
        let mut elicitation = None;
        loop {
            let msg = next_json(&mut reader).await;
            match msg.get("method").and_then(Value::as_str) {
                Some("elicitation/create") => {
                    send_json(
                        &mut w,
                        json!({ "jsonrpc": "2.0", "id": msg["id"], "result": answer }),
                    )
                    .await;
                    elicitation = Some(msg["params"].clone());
                }
                _ if msg.get("id").and_then(Value::as_i64) == Some(2) => {
                    let id = session_id.parse().expect("session id");
                    let mut records = Vec::new();
                    crate::runtime::saved_sessions::visit_records(
                        &session_dir_path(sessions.path(), id),
                        id,
                        |record| records.push(record.to_string()),
                    )
                    .unwrap();
                    return (elicitation, records.join("\n"));
                }
                _ => {}
            }
        }
    }

    fn tool_result_line(log: &str) -> &str {
        log.lines()
            .find(|line| line.contains("call_ask") && line.contains(r#""type":"tool.completed""#))
            .unwrap_or_else(|| panic!("no ask_user result in {log}"))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_decision_is_asked_through_a_form_and_the_answer_reaches_the_model() {
        let (elicitation, log) = ask_decision_over_acp(
            json!({ "elicitation": { "form": {} } }),
            json!({ "action": "accept", "content": { "deploy": "Wait" } }),
        )
        .await;
        let elicitation = elicitation.expect("the editor is asked");
        assert_eq!(elicitation["mode"], "form");
        assert_eq!(elicitation["message"], "Ship it now?");
        assert_eq!(elicitation["toolCallId"], "call_ask");
        let field = &elicitation["requestedSchema"]["properties"]["deploy"];
        assert_eq!(field["oneOf"][1]["const"], "Wait");
        let result = tool_result_line(&log);
        assert!(result.contains(r#"\"answered\""#), "{result}");
        assert!(result.contains(r#"[\"Wait\"]"#), "{result}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_form_support_a_decision_declines_without_asking() {
        let (elicitation, log) =
            ask_decision_over_acp(json!({}), json!({ "action": "decline" })).await;
        assert!(
            elicitation.is_none(),
            "a client without forms is never asked"
        );
        assert!(tool_result_line(&log).contains("declined"), "{log}");
    }

    fn one_bash_call() -> LlmSimConfig {
        LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": "printf gated" }),
                id: Some("call_1".to_string()),
            }]),
            SimTurn::Assistant("done".to_string()),
        ])
    }

    /// A bash call that runs until `gate` exists, so a test can hold a turn
    /// mid-tool and release it on its own schedule.
    fn held_bash_call(gate: &std::path::Path) -> LlmSimConfig {
        let command = format!(
            "while [ ! -e '{}' ]; do sleep 0.05; done; printf held",
            gate.display()
        );
        LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": command }),
                id: Some("call_1".to_string()),
            }]),
            SimTurn::Assistant("done".to_string()),
        ])
    }

    /// Read until the held bash call is announced as a running terminal.
    async fn until_terminal_started(reader: &mut Lines<BufReader<DuplexStream>>) {
        loop {
            let msg = next_json(reader).await;
            assert_ne!(
                msg["method"], "session/request_permission",
                "yolop must not hard-gate tools"
            );
            if msg["params"]["update"]["sessionUpdate"] == "terminal_update" {
                return;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn standard_config_options_select_the_live_session_model() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let settings = SettingsStore::open(sessions.path().join("settings.toml"));
        settings.mock_catalog("ollama", &["llama3.2", "qwen2.5-coder"]);
        settings
            .set_token("ollama".to_string(), "local".to_string())
            .expect("mark Ollama configured");
        // ACP is offered the user's model list, not every model every
        // credentialed provider advertises, so Ollama appears here because it
        // is listed — a credential alone no longer puts a model on the menu.
        settings
            .set_models(vec![
                crate::config::model_list::ModelEntry::new("ollama", "llama3.2"),
                crate::config::model_list::ModelEntry {
                    provider: "ollama".to_string(),
                    model: "qwen2.5-coder".to_string(),
                    effort: Some("high".to_string()),
                    label: None,
                },
            ])
            .expect("write the model list");
        let (mut w, mut reader, _server) = start_raw_server_with_settings(
            fixed("unused"),
            sessions.path().to_path_buf(),
            Arc::new(settings),
        );
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId");
        let options = new_session["result"]["configOptions"]
            .as_array()
            .expect("standard configOptions");
        let model = options
            .iter()
            .find(|option| option["id"] == "model")
            .expect("model config option");
        assert_eq!(model["category"], "model");
        assert_eq!(model["currentValue"], "llmsim:llmsim-yolop");
        let selected_model = model["options"]
            .as_array()
            .expect("model options")
            .iter()
            .find_map(|option| {
                option["value"]
                    .as_str()
                    .filter(|value| value.starts_with("ollama:"))
            })
            .expect("Ollama model option")
            .to_owned();
        assert_eq!(
            selected_model, "ollama:llama3.2",
            "the offered option is the listed entry"
        );
        let offered_name = model["options"]
            .as_array()
            .expect("model options")
            .iter()
            .find(|option| option["value"] == "ollama:llama3.2")
            .and_then(|option| option["name"].as_str())
            .expect("named option");
        assert_eq!(
            offered_name, "ollama: llama3.2",
            "ACP prefixes the provider group itself, so the name must not repeat it"
        );
        // A pinned effort never leaks into the name: effort lives in the
        // separate reasoning-effort option, and the entry's effort is applied
        // as the default when that model is selected. The value stays
        // `provider:model` so the client's "selected" echo matches.
        let with_effort = model["options"]
            .as_array()
            .expect("model options")
            .iter()
            .find(|option| option["value"] == "ollama:qwen2.5-coder")
            .expect("effort-bearing option");
        assert_eq!(with_effort["name"], "ollama: qwen2.5-coder");

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "model",
                    "value": selected_model
                }
            }),
        )
        .await;
        let (changed, _) = collect_until_response_id(&mut reader, 2).await;
        assert!(
            changed.get("error").is_none(),
            "selection failed: {changed}"
        );
        let changed_model = changed["result"]["configOptions"]
            .as_array()
            .expect("updated configOptions")
            .iter()
            .find(|option| option["id"] == "model")
            .expect("updated model config option");
        assert_eq!(changed_model["currentValue"], selected_model);

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "model",
                    "value": "unknown:model"
                }
            }),
        )
        .await;
        let (invalid, _) = collect_until_response_id(&mut reader, 3).await;
        assert_eq!(invalid["error"]["code"], -32602);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn openrouter_muse_accepts_xhigh_before_discovery() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        settings.mock_catalog("openrouter", &["other/model"]);
        settings
            .set_token("openrouter".to_string(), "test-token".to_string())
            .expect("mark OpenRouter configured");
        settings
            .set_models(vec![crate::config::model_list::ModelEntry::new(
                "openrouter",
                "meta/muse-spark-1.3-contributor",
            )])
            .expect("list Muse");
        let (mut w, mut reader, _server) = start_raw_server_with_settings(
            fixed("unused"),
            sessions.path().to_path_buf(),
            settings,
        );
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId");

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "model",
                    "value": "openrouter:meta/muse-spark-1.3-contributor"
                }
            }),
        )
        .await;
        let (selected, _) = collect_until_response_id(&mut reader, 2).await;
        assert!(
            selected.get("error").is_none(),
            "model selection failed: {selected}"
        );
        let efforts = selected["result"]["configOptions"]
            .as_array()
            .expect("updated configOptions")
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .expect("reasoning effort config")["options"]
            .as_array()
            .expect("reasoning effort options");
        assert!(
            efforts.iter().any(|option| option["value"] == "xhigh"),
            "cold Muse options must include xhigh: {efforts:?}"
        );

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "reasoning_effort",
                    "value": "xhigh"
                }
            }),
        )
        .await;
        let (xhigh, _) = collect_until_response_id(&mut reader, 3).await;
        assert!(xhigh.get("error").is_none(), "xhigh failed: {xhigh}");
        let current = xhigh["result"]["configOptions"]
            .as_array()
            .expect("updated configOptions")
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .expect("reasoning effort config")["currentValue"]
            .as_str();
        assert_eq!(current, Some("xhigh"));

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session_id,
                    "configId": "reasoning_effort",
                    "value": "extreme"
                }
            }),
        )
        .await;
        let (invalid, _) = collect_until_response_id(&mut reader, 4).await;
        assert_eq!(invalid["error"]["code"], -32602);
        assert!(
            invalid["error"]["data"]
                .as_str()
                .is_some_and(|message| message.contains("reasoning effort `extreme`")),
            "error must name the rejected value: {invalid}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_credential_change_pushes_refreshed_model_options() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        let (mut w, mut reader, _server) = start_raw_server_with_settings(
            fixed("unused"),
            sessions.path().to_path_buf(),
            settings.clone(),
        );
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId");
        let initial_options = new_session["result"]["configOptions"][0]["options"]
            .as_array()
            .expect("initial model options");
        assert!(
            !initial_options.iter().any(|option| option["value"]
                .as_str()
                .is_some_and(|value| value.starts_with("openai:"))),
            "disconnected OpenAI must not be advertised"
        );

        settings
            .set_token("openai".to_string(), "test-token".to_string())
            .expect("connect OpenAI outside the ACP prompt channel");
        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "/setup status" }]
                }
            }),
        )
        .await;
        let (_, updates) = collect_until_response_id(&mut reader, 2).await;
        let refreshed = updates
            .iter()
            .filter_map(|message| message.get("params")?.get("update"))
            .find(|update| update["sessionUpdate"] == "config_option_update")
            .expect("config_option_update after credential change");
        let model = refreshed["configOptions"]
            .as_array()
            .expect("refreshed options")
            .iter()
            .find(|option| option["id"] == "model")
            .expect("model config option");
        assert!(
            model["options"]
                .as_array()
                .expect("model choices")
                .iter()
                .any(|option| option["value"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("openai:"))),
            "connected OpenAI must be advertised after the settings change: {model}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_token_is_rejected_without_echoing_the_secret() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("unused"), sessions.path().to_path_buf());
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;
        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId");

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": "/setup token openai top-secret" }]
                }
            }),
        )
        .await;
        let (_, updates) = collect_until_response_id(&mut reader, 2).await;
        let serialized = serde_json::to_string(&updates).expect("updates serialize");
        assert!(serialized.contains("cannot be entered over ACP"));
        assert!(!serialized.contains("top-secret"));
        let settings_file =
            std::fs::read_to_string(sessions.path().join("settings.toml")).unwrap_or_default();
        assert!(!settings_file.contains("top-secret"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn authenticate_refreshes_model_options_for_open_sessions() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("unused"), sessions.path().to_path_buf());
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        let (initialize, _) = collect_until_response_id(&mut reader, 0).await;
        assert_eq!(
            initialize["result"]["authMethods"][0]["id"],
            "test_connect_openai"
        );

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd, "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId");

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "authenticate",
                "params": { "methodId": "unknown" }
            }),
        )
        .await;
        let (unknown, _) = collect_until_response_id(&mut reader, 2).await;
        assert_eq!(unknown["error"]["code"], -32602);

        send_json(
            &mut w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "authenticate",
                "params": { "methodId": "test_connect_openai" }
            }),
        )
        .await;
        collect_until_response_id(&mut reader, 3).await;
        let update = next_json(&mut reader).await;
        let refreshed = update
            .get("params")
            .filter(|params| {
                params["sessionId"] == session_id
                    && params["update"]["sessionUpdate"] == "config_option_update"
            })
            .expect("open session receives config option refresh after authentication");
        assert!(
            refreshed["update"]["configOptions"][0]["options"]
                .as_array()
                .expect("model choices")
                .iter()
                .any(|option| option["value"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("openai:")))
        );
    }

    /// Approval is soft only: even the protective level lets the model ask in
    /// conversation, and never turns a tool call into a permission request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protective_mode_runs_tools_without_a_permission_request() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let (mut w, mut reader, _server, session_id) =
            protective_session(one_bash_call(), sessions.path().to_path_buf()).await;

        let statuses = statuses_for_prompt(&mut w, &mut reader, &session_id, 3).await;

        assert!(
            statuses.iter().any(|s| s == "completed"),
            "the tool must run to completion; saw {statuses:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_session_replays_history_and_continues_turns() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let sessions_dir = sessions.path().to_path_buf();
        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        let first_config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": "printf replayed-tool" }),
                id: Some("call_replayed".to_string()),
            }]),
            SimTurn::Assistant("first answer".to_string()),
        ]);

        let (mut first_w, mut first_reader, first_server) =
            start_raw_server(first_config, sessions_dir.clone());
        send_json(
            &mut first_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        let (init, _) = collect_until_response_id(&mut first_reader, 0).await;
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);

        send_json(
            &mut first_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut first_reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        send_json(
            &mut first_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "first prompt" }] },
            }),
        )
        .await;
        let (prompt_response, first_updates) =
            collect_until_response_id(&mut first_reader, 2).await;
        assert!(prompt_response.get("result").is_some());
        assert!(
            update_texts(&first_updates, "agent_message_chunk")
                .concat()
                .contains("first answer"),
            "expected first prompt response in updates: {first_updates:?}"
        );

        drop(first_w);
        drop(first_reader);
        tokio::time::timeout(Duration::from_secs(10), first_server)
            .await
            .expect("first server must stop")
            .expect("first server joins")
            .expect("first server returns Ok");

        let (mut second_w, mut second_reader, second_server) =
            start_raw_server(fixed("second answer"), sessions_dir);
        send_json(
            &mut second_w,
            json!({ "jsonrpc": "2.0", "id": 10, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        let _ = collect_until_response_id(&mut second_reader, 10).await;

        send_json(
            &mut second_w,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "session/load",
                "params": { "sessionId": session_id, "cwd": cwd.to_str().unwrap(), "mcpServers": [] },
            }),
        )
        .await;
        let (load_response, replay_updates) =
            collect_until_response_id(&mut second_reader, 11).await;
        assert!(load_response.get("result").is_some());
        assert!(
            update_texts(&replay_updates, "user_message_chunk")
                .iter()
                .any(|text| text.contains("first prompt")),
            "expected replayed user message, got: {replay_updates:?}"
        );
        assert!(
            update_texts(&replay_updates, "agent_message_chunk")
                .concat()
                .contains("first answer"),
            "expected replayed agent message, got: {replay_updates:?}"
        );
        let replayed_tool_updates = |kind: &str| {
            replay_updates
                .iter()
                .filter_map(|message| message.get("params")?.get("update")?.as_object())
                .filter(|update| update.get("sessionUpdate").and_then(Value::as_str) == Some(kind))
                .collect::<Vec<_>>()
        };
        assert!(
            replayed_tool_updates("tool_call").iter().any(|update| {
                update.get("toolCallId").and_then(Value::as_str) == Some("call_replayed")
                    && update["rawInput"]["command"] == "printf replayed-tool"
            }),
            "expected reconstructed tool call before completion: {replay_updates:?}"
        );
        assert!(
            replayed_tool_updates("tool_call_update")
                .iter()
                .any(|update| {
                    update.get("toolCallId").and_then(Value::as_str) == Some("call_replayed")
                        && update["status"] == "completed"
                }),
            "expected replayed tool completion: {replay_updates:?}"
        );

        send_json(
            &mut second_w,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "second prompt" }] },
            }),
        )
        .await;
        let (second_prompt, second_updates) =
            collect_until_response_id(&mut second_reader, 12).await;
        assert!(second_prompt.get("result").is_some());
        assert!(
            update_texts(&second_updates, "agent_message_chunk")
                .concat()
                .contains("second answer"),
            "expected loaded session to accept a new prompt, got: {second_updates:?}"
        );

        drop(second_w);
        drop(second_reader);
        tokio::time::timeout(Duration::from_secs(10), second_server)
            .await
            .expect("second server must stop")
            .expect("second server joins")
            .expect("second server returns Ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_handshake_then_prompt_streams_text_and_ends_turn() {
        let run = with_sdk_client(fixed("hello from acp"), |client| async move {
            let mut session = client.new_session().await?;
            SdkClient::prompt(&mut session, "say hi").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        assert!(
            run.assistant_text().contains("hello from acp"),
            "expected streamed assistant text, got updates: {:?}",
            run.updates
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_session_advertises_available_commands() {
        let workspace = tempfile::tempdir().expect("workspace tempdir");
        let skill_dir = workspace.path().join(".agents/skills/release");
        std::fs::create_dir_all(&skill_dir).expect("create skill directory");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: release\ndescription: Prepare a release.\nuser-invocable: true\n---\n\nRelease instructions.\n",
        )
        .expect("write user-invocable skill");
        let workspace = workspace.keep();

        let command_workspace = workspace.clone();
        let command_updates = with_sdk_client(fixed("hi"), move |client| {
            let workspace = command_workspace.clone();
            async move {
                let mut session = client.new_session_at(workspace).await?;
                collect_available_commands(&mut session).await
            }
        })
        .await;
        assert!(
            !command_updates.is_empty(),
            "expected available_commands_update"
        );
        let commands = command_updates[0]["availableCommands"]
            .as_array()
            .expect("availableCommands array");
        assert!(
            commands.iter().any(|c| c["name"] == "setup"),
            "expected /setup to be advertised, got: {commands:?}"
        );
        assert!(
            commands.iter().any(|c| c["name"] == "shell"),
            "expected /shell to be advertised, got: {commands:?}"
        );
        for command in commands {
            let name = command["name"].as_str().expect("command name");
            let description = command["description"]
                .as_str()
                .expect("command description");
            assert!(
                !description.trim().is_empty() && description.trim() != name,
                "/{name} needs a description that explains what it does, got: {description:?}"
            );
        }
        for name in ["rewind", "undo", "redo"] {
            assert!(
                commands.iter().any(|command| command["name"] == name),
                "expected /{name} to be advertised, got: {commands:?}"
            );
        }
        let release = commands
            .iter()
            .find(|c| c["name"] == "release")
            .expect("user-invocable /release skill command");
        assert_eq!(
            release["_meta"]["yolop.dev/command"]["source"], "skill",
            "skills must remain identifiable when ACP has no first-class skill type"
        );

        let run = with_sdk_client(fixed("release model response"), move |client| {
            let workspace = workspace.clone();
            async move {
                let mut session = client.new_session_at(workspace).await?;
                SdkClient::prompt(&mut session, "/release").await
            }
        })
        .await;
        assert_eq!(run.stop_reason, StopReason::EndTurn);
        assert!(
            run.assistant_text().contains("release model response"),
            "expected scoped skill to proceed as a normal model turn, got updates: {:?}",
            run.updates
        );

        let setup = commands
            .iter()
            .find(|c| c["name"] == "setup")
            .expect("setup command");
        assert_eq!(
            setup["description"],
            "Manage providers and models. Arguments: action (optional): ui | status | help"
        );
        assert_eq!(setup["input"]["hint"], "<action>");
        let suggestions = setup["_meta"]["yolop.dev/command"]["args"][0]["suggestions"]
            .as_array()
            .expect("setup suggestions");
        assert_eq!(
            suggestions,
            &vec![json!("ui"), json!("status"), json!("help")]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slash_system_command_executes_without_model_turn() {
        let run = with_sdk_client(fixed("model should not run"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup status").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        let tool_calls = run.updates_of_kind("tool_call");
        assert!(
            tool_calls
                .iter()
                .any(|u| u["title"] == "/setup status" && u["rawInput"]["command"] == "setup"),
            "expected command tool_call, got updates: {:?}",
            run.updates
        );
        let tool_updates = run.updates_of_kind("tool_call_update");
        let completed = tool_updates
            .iter()
            .find(|u| u["status"] == "completed")
            .expect("completed command tool update");
        assert!(
            completed["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("setup: provider=")),
            "expected setup status in command output, got: {completed:?}"
        );
        assert_eq!(completed["rawOutput"]["success"], true);
        assert!(
            !run.assistant_text().contains("model should not run"),
            "slash command should not invoke the model"
        );
        assert!(!run.updates_of_kind("available_commands_update").is_empty());
    }

    /// The client cannot type an API key, so a session opened with nothing
    /// connected would silently be an llmsim session. The expectation follows
    /// the machine: a host with a provider key in its environment is already
    /// connected and must not be nagged, one without it must get the link.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_with_no_connected_provider_is_offered_the_setup_page() {
        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let settings = Arc::new(SettingsStore::open(sessions.join("settings.toml")));
        let expected =
            !crate::capabilities::model_discovery::any_provider_connected(&settings.snapshot());
        let url = "http://127.0.0.1:65000/setup?t=hint-test".to_string();
        let factory = Arc::new(SetupHintFactory {
            inner: ScriptedFactory {
                config: LlmSimConfig::fixed("hi"),
                sessions_dir: sessions,
                settings,
            },
            url: url.clone(),
        });

        let offered = with_factory(factory, |client| async move {
            let mut session = client.new_session().await?;
            Ok(collect_setup_hint(&mut session, &url).await)
        })
        .await;

        assert_eq!(
            offered, expected,
            "setup link should be offered exactly when no provider is connected"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disabled_web_setup_gives_a_shell_command_without_inference() {
        let run = with_sdk_client(fixed("unwanted inference"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup ui").await
        })
        .await;
        assert!(run.assistant_text().contains("yolop setup ui"));
        assert!(!run.assistant_text().contains("unwanted inference"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_setup_shows_the_link_in_the_editor() {
        let sessions = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        settings
            .set_token("openai".into(), "fixture".into())
            .unwrap();
        let url = "http://127.0.0.1:65000/setup?t=explicit";
        let factory = Arc::new(SetupHintFactory {
            inner: ScriptedFactory {
                config: fixed("unwanted inference"),
                sessions_dir: sessions.path().into(),
                settings,
            },
            url: url.into(),
        });
        let run = with_factory(factory, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup").await
        })
        .await;
        assert!(run.assistant_text().contains(url));
        assert!(!run.assistant_text().contains("unwanted inference"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn management_commands_do_not_call_the_model() {
        let runs = with_sdk_client(fixed("unwanted inference"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            let mut runs = Vec::new();
            for command in [
                "/provider",
                "/model add openrouter/vendor/demo:free",
                "/model move openrouter/vendor/demo:free 1",
                "/model remove openrouter/vendor/demo:free",
                "/logout openrouter",
            ] {
                runs.push(SdkClient::prompt(&mut session, command).await?);
            }
            Ok(runs)
        })
        .await;
        for run in runs {
            assert!(!run.assistant_text().contains("unwanted inference"));
            assert!(
                run.updates_of_kind("tool_call_update")
                    .iter()
                    .any(|u| u["status"] == "completed"),
                "{:?}",
                run.updates_of_kind("tool_call_update")
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_setup_login_runs_advertised_acp_authentication() {
        let run = with_sdk_client(fixed("model should not run"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup login").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        let completed = run
            .updates_of_kind("tool_call_update")
            .into_iter()
            .find(|update| update["status"] == "completed")
            .expect("completed setup login");
        assert_eq!(completed["rawOutput"]["success"], true);
        assert!(
            completed["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|text| text == "Sign-in complete."),
            "expected authentication recovery output, got: {completed:?}"
        );
        let config_update = run
            .updates_of_kind("config_option_update")
            .into_iter()
            .next()
            .expect("model options refreshed after setup login");
        assert!(
            config_update["configOptions"][0]["options"]
                .as_array()
                .expect("model options")
                .iter()
                .any(|option| option["value"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("openai:"))),
            "authenticated provider must become selectable: {config_update:?}"
        );
        assert!(!run.assistant_text().contains("model should not run"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_login_codex_device_shows_the_code_in_the_chat() {
        let run = with_sdk_client(fixed("model should not run"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup login codex --device").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        let text = run.assistant_text();
        assert!(
            text.contains("https://auth.example/codex/device") && text.contains("TEST-CODE"),
            "device code must reach the chat, got: {text}"
        );
        let started = run
            .updates_of_kind("tool_call")
            .into_iter()
            .find(|update| update["title"] == "/setup login codex --device")
            .expect("device login tool call");
        assert_eq!(started["rawInput"]["authenticationMethod"], "codex_device");
        let completed = run
            .updates_of_kind("tool_call_update")
            .into_iter()
            .find(|update| update["status"] == "completed")
            .expect("completed device login");
        assert_eq!(completed["rawOutput"]["success"], true);
        assert!(
            !run.updates_of_kind("config_option_update").is_empty(),
            "model options must refresh after a device login"
        );
        assert!(!text.contains("model should not run"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_login_device_is_codex_only() {
        let run = with_sdk_client(fixed("model should not run"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "/setup login openai --device").await
        })
        .await;

        let text = run.assistant_text();
        assert!(text.contains("only available for codex"), "got: {text}");
        assert!(run.updates_of_kind("tool_call").is_empty());
        assert!(!text.contains("model should not run"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provider_authentication_failure_has_actionable_recovery() {
        use everruns_llmsim::SimError;

        let config = LlmSimConfig::scripted(vec![SimTurn::Error(SimError::Authentication)]);
        let run = with_sdk_client(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "continue the task").await
        })
        .await;

        let text = run.assistant_text();
        assert_eq!(
            text.trim(),
            crate::interaction::Recovery::Simulated.editor()
        );
        assert!(text.contains("Send another prompt"));
        assert!(!text.contains("credentials"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bang_shell_command_executes_without_model_turn() {
        let run = with_sdk_client(fixed("model should not run"), |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "!printf acp-shell").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        let tool_calls = run.updates_of_kind("tool_call");
        assert!(
            tool_calls
                .iter()
                .any(|u| u["title"] == "!shell printf acp-shell"
                    && u["rawInput"]["command"] == "shell"),
            "expected shell command tool_call, got updates: {:?}",
            run.updates
        );
        let tool_updates = run.updates_of_kind("tool_call_update");
        let completed = tool_updates
            .iter()
            .find(|u| u["status"] == "completed")
            .expect("completed command tool update");
        assert!(
            completed["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("acp-shell")),
            "expected shell output in command content, got: {completed:?}"
        );
        assert_eq!(completed["rawOutput"]["success"], true);
        assert!(
            !run.assistant_text().contains("model should not run"),
            "bang shell command should not invoke the model"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_method_returns_method_not_found() {
        let err = with_sdk_client(fixed("hi"), |client| async move {
            match client.cx.send_request(UnknownRequest {}).block_task().await {
                Ok(_) => panic!("unknown method unexpectedly succeeded"),
                Err(err) => Ok(err),
            }
        })
        .await;
        assert_eq!(err.code, agent_client_protocol::ErrorCode::METHOD_NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_to_unknown_session_is_invalid_params() {
        let err = with_sdk_client(fixed("hi"), |client| async move {
            let request = PromptRequest::new(
                SessionId::new("session_does_not_exist"),
                vec!["hello".to_string().into()],
            );
            match client.cx.send_request(request).block_task().await {
                Ok(_) => panic!("unknown session unexpectedly succeeded"),
                Err(err) => Ok(err),
            }
        })
        .await;
        assert_eq!(err.code, agent_client_protocol::ErrorCode::INVALID_PARAMS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn load_unknown_session_is_invalid_params() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        let (mut client_w, mut reader, server) =
            start_raw_server(fixed("hi"), sessions.path().to_path_buf());

        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        let _ = collect_until_response_id(&mut reader, 0).await;

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session/load",
                "params": { "sessionId": "session_does_not_exist", "cwd": cwd.to_str().unwrap(), "mcpServers": [] },
            }),
        )
        .await;
        let (response, updates) = collect_until_response_id(&mut reader, 1).await;
        assert!(
            updates.is_empty(),
            "unknown load should not replay: {updates:?}"
        );
        assert_eq!(response["error"]["code"], -32602);

        drop(client_w);
        drop(reader);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("server must stop")
            .expect("server joins")
            .expect("server returns Ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scripted_tool_call_streams_tool_updates() {
        // First scripted turn writes a marker file via bash; second closes
        // the loop with plain text. The bash write runs autonomously.
        let marker = "acp_tool_ran.marker";
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": format!("touch {marker}") }),
                id: None,
            }]),
            SimTurn::Assistant("tool done".to_string()),
        ]);
        let run = with_sdk_client(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "run the tool").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        let tool_calls = run.updates_of_kind("tool_call");
        assert!(
            !tool_calls.is_empty(),
            "expected a tool_call update, got: {:?}",
            run.updates
        );
        assert_eq!(tool_calls[0]["kind"], "execute");
        let updates = run.updates_of_kind("tool_call_update");
        assert!(
            updates.iter().any(|u| u["status"] == "completed"),
            "expected a completed tool_call_update, got: {:?}",
            run.updates
        );
        assert!(run.assistant_text().contains("tool done"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn title_tool_updates_acp_session_info() {
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "write_session_title".to_string(),
                arguments: json!({ "title": "ACP host policy" }),
                id: None,
            }]),
            SimTurn::Assistant("titled".to_string()),
        ]);
        let run = with_sdk_client(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "apply the ACP host policy").await
        })
        .await;

        assert!(
            run.updates_of_kind("session_info_update")
                .iter()
                .any(|update| update["title"] == "ACP host policy")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn text_only_final_keeps_the_exact_reply() {
        use everruns_llmsim::OnExhausted;

        // Under `Always` the engine reviews a plain answer too; an achieved
        // verdict leaves the reply exactly as written, with no notice.
        let config = LlmSimConfig::scripted(vec![
            SimTurn::Assistant("exact".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"answered"}"#.into()),
        ])
        .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "reply exactly: exact").await
        })
        .await;

        assert_eq!(run.assistant_text(), "exact");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_using_final_pays_one_bounded_semantic_evaluator_call() {
        use everruns_llmsim::OnExhausted;

        // Baseline trivial fixture above consumes one scripted generation.
        // This mutation fixture consumes two agent-loop generations plus
        // exactly one evaluator generation; exhaustion makes any regression
        // beyond that explicit three-call budget fail.
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": "true" }),
                id: None,
            }]),
            SimTurn::Assistant("candidate final".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"validated"}"#.to_string()),
        ])
        .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "make and validate the change").await
        })
        .await;

        assert_eq!(run.assistant_text(), "candidate final");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn body_transport_failure_resumes_without_repeating_completed_tools() {
        use everruns_llmsim::{OnExhausted, SimError};

        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": "printf 'once\\n' >> marker" }),
                id: None,
            }]),
            SimTurn::Error(SimError::Other(
                "Codex stream error: Transport error: error decoding response body".to_string(),
            )),
            SimTurn::Assistant("recovered verdict".to_string()),
            SimTurn::Assistant(
                r#"{"state":"achieved","reason":"marker written once and reported"}"#.into(),
            ),
        ])
        .with_message_capture(captured.clone())
        .with_on_exhausted(OnExhausted::Error);
        let (run, marker) = with_sdk_client(config, |client| async move {
            let cwd = tempfile::tempdir().expect("workspace");
            let mut session = client.new_session_at(cwd.path().to_path_buf()).await?;
            let _ = collect_available_commands(&mut session).await?;
            let run = SdkClient::prompt(&mut session, "write the marker once and report").await?;
            Ok((
                run,
                std::fs::read_to_string(cwd.path().join("marker")).unwrap(),
            ))
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        assert!(run.assistant_text().contains("recovered verdict"));
        assert_eq!(marker, "once\n", "settled shell work must not repeat");
        let messages = captured.lock().unwrap();
        assert_eq!(
            messages.len(),
            4,
            "one fresh continuation and its review, no retry loop"
        );
        assert!(
            messages[2]
                .iter()
                .any(|message| message.role == everruns_contracts::MessageRole::Tool),
            "the continuation must retain the completed tool result"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn persistent_body_transport_failure_stops_after_one_continuation() {
        use everruns_llmsim::{OnExhausted, SimError};

        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure = SimTurn::Error(SimError::Other(
            "Stream error: Transport error: error decoding response body".to_string(),
        ));
        let config = LlmSimConfig::scripted(vec![failure.clone(), failure])
            .with_message_capture(captured.clone())
            .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "do the work").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        assert!(
            run.assistant_text()
                .contains("error decoding response body")
        );
        assert_eq!(captured.lock().unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permanent_provider_failure_is_failed_without_continuation() {
        use everruns_llmsim::{OnExhausted, SimError};

        let config = LlmSimConfig::scripted(vec![SimTurn::Error(SimError::Other(
            "permanent provider failure".to_string(),
        ))])
        .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "do the work").await
        })
        .await;

        assert!(
            run.assistant_text().contains("permanent provider failure"),
            "{}",
            run.assistant_text()
        );
        assert!(!run.assistant_text().contains("budget exhausted"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clarification_is_blocked_and_not_auto_continued() {
        use everruns_llmsim::OnExhausted;

        let config = LlmSimConfig::scripted(vec![SimTurn::Assistant(
            "I need the target path. Which file should I edit?".to_string(),
        )])
        .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "edit the file").await
        })
        .await;

        assert_eq!(
            run.assistant_text(),
            "I need the target path. Which file should I edit?",
            "ACP must preserve the clarification without appending host status"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuation_exhaustion_says_so_and_the_next_message_resumes() {
        use everruns_llmsim::OnExhausted;
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut turns = vec![SimTurn::ToolCalls(vec![SimToolCall {
            name: "bash".into(),
            arguments: json!({"command":"true"}),
            id: None,
        }])];
        for _ in 0..6 {
            turns.push(SimTurn::Assistant("Work remains.".into()));
            turns.push(SimTurn::Assistant(
                r#"{"state":"in_progress","reason":"verification remains"}"#.into(),
            ));
        }
        turns.push(SimTurn::Assistant("Verification complete.".into()));
        turns.push(SimTurn::Assistant(
            r#"{"state":"achieved","reason":"verified"}"#.into(),
        ));
        let config = LlmSimConfig::scripted(turns)
            .with_on_exhausted(OnExhausted::Error)
            .with_message_capture(captured.clone());
        let (paused, resumed) = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let paused = SdkClient::prompt(&mut session, "Finish verification.").await?;
            let resumed = SdkClient::prompt(&mut session, "yes").await?;
            Ok((paused, resumed))
        })
        .await;
        assert!(
            paused.assistant_text().contains("after 5 continuations"),
            "{}",
            paused.assistant_text()
        );
        assert!(paused.assistant_text().contains("Send a message to resume"));
        assert!(resumed.assistant_text().contains("Verification complete."));
        assert!(!resumed.assistant_text().contains("budget exhausted"));
        assert_eq!(
            captured.lock().unwrap().len(),
            15,
            "tool step, six reviewed candidates, then the reviewed resumed answer"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_command_evidence_reaches_provider_and_unfinished_work_continues() {
        use everruns_llmsim::OnExhausted;
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall { name: "bash".into(), arguments: json!({"command":"printf FAILURE_STDOUT; printf ASSERTION_STDERR >&2; exit 101"}), id: None }]),
            SimTurn::Assistant("Tests failed. Work remains unfinished.".into()),
            SimTurn::Assistant(r#"{"state":"in_progress","reason":"diagnose and fix the failed test"}"#.into()),
            SimTurn::ToolCalls(vec![SimToolCall { name: "bash".into(), arguments: json!({"command":"printf VERIFIED_REPAIR"}), id: None }]),
            SimTurn::Assistant("Repair verified.".into()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"repair verified"}"#.into()),
        ]).with_on_exhausted(OnExhausted::Error).with_message_capture(captured.clone());
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            SdkClient::prompt(&mut session, "Fix the failing test and verify the repair.").await
        })
        .await;
        assert!(
            run.assistant_text().contains("Repair verified."),
            "{}",
            run.assistant_text()
        );
        assert!(
            !run.assistant_text()
                .contains("Completion review unavailable")
        );
        let updates = run.updates_of_kind("tool_call_update");
        assert!(
            updates.iter().any(|update| update["status"] == "failed"),
            "command failure must reach ACP as failure"
        );
        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 6, "four work generations plus two reviews");
        assert!(
            calls.iter().flatten().any(|message| {
                let text = message.content_as_text();
                text.contains("FAILURE_STDOUT")
                    && text.contains("ASSERTION_STDERR")
                    && text.contains("101")
                    && text.contains("false")
            }),
            "the exact failure evidence must reach the provider"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_promise_after_tool_work_is_continued_by_the_engine() {
        use everruns_llmsim::OnExhausted;
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".into(),
                arguments: json!({"command":"true"}),
                id: None,
            }]),
            SimTurn::Assistant("I will run the check now.".into()),
            SimTurn::Assistant(
                r#"{"state":"in_progress","reason":"promised check has not run"}"#.into(),
            ),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".into(),
                arguments: json!({"command":"true"}),
                id: None,
            }]),
            SimTurn::Assistant("Check passed.".into()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"check ran"}"#.into()),
        ])
        .with_on_exhausted(OnExhausted::Error);
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            SdkClient::prompt(&mut session, "Run the check.").await
        })
        .await;
        assert!(run.assistant_text().contains("Check passed."));
        assert!(
            run.assistant_text()
                .contains("Continuing automatically (1/5)"),
            "{}",
            run.assistant_text()
        );
        assert_eq!(run.updates_of_kind("tool_call").len(), 2);
        assert!(
            !run.assistant_text()
                .contains("Completion review unavailable")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_completion_review_prevents_automatic_repair() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".into(),
                arguments: json!({"command":"true"}),
                id: None,
            }]),
            SimTurn::Assistant("I will run the check.".into()),
            SimTurn::Assistant(r#"{"state":"in_progress","reason":"check remains undone"}"#.into()),
            SimTurn::Assistant("SHOULD_NOT_RUN".into()),
        ])
        .with_response_delay(Duration::from_millis(500))
        .with_message_capture(captured.clone());
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let (mut w, mut reader, _server) = start_raw_server(config, sessions.path().to_path_buf());
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0", "id":0, "method":"initialize", "params":{"protocolVersion":1}}),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;
        send_json(&mut w, json!({"jsonrpc":"2.0", "id":1, "method":"session/new", "params":{"cwd":cwd.path(), "mcpServers":[]}})).await;
        let (session, _) = collect_until_response_id(&mut reader, 1).await;
        let id = session["result"]["sessionId"].as_str().unwrap();
        send_json(&mut w, json!({"jsonrpc":"2.0", "id":2, "method":"session/prompt", "params":{"sessionId":id, "prompt":[{"type":"text","text":"Run the check"}]}})).await;
        // This admission follows two native generations and a real shell launch.
        // Allow loaded workspace runs to reach it; the cancellation assertions
        // still require exactly three generations and no repair.
        tokio::time::timeout(Duration::from_secs(20), async {
            while captured.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("review started");
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":id}}),
        )
        .await;
        let (response, _) = collect_until_response_id(&mut reader, 2).await;
        assert_eq!(response["result"]["stopReason"], "cancelled");
        assert_eq!(
            captured.lock().unwrap().len(),
            3,
            "cancel must prevent the repair generation"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_reply_is_continued_once_to_a_real_answer() {
        // The engine continues an empty final without a review call, then
        // reviews the real answer; the host adds no loop of its own.
        use everruns_llmsim::OnExhausted;
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::Assistant(String::new()),
            SimTurn::Assistant("finished".into()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"answered"}"#.into()),
        ])
        .with_on_exhausted(OnExhausted::Error)
        .with_message_capture(captured.clone());
        let run = with_sdk_client_completion(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "finish this").await
        })
        .await;

        assert_eq!(run.stop_reason, StopReason::EndTurn);
        assert!(run.assistant_text().contains("finished"));
        assert!(!run.assistant_text().contains("budget exhausted"));
        assert_eq!(captured.lock().unwrap().len(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn write_todos_tool_call_streams_plan_update() {
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "write_todos".to_string(),
                arguments: json!({
                    "todos": [
                        { "content": "step one", "status": "in_progress", "activeForm": "doing one" },
                        { "content": "step two", "status": "pending", "activeForm": "doing two" },
                    ]
                }),
                id: None,
            }]),
            SimTurn::Assistant("planned".to_string()),
        ]);
        let run = with_sdk_client(config, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;
            SdkClient::prompt(&mut session, "make a plan").await
        })
        .await;

        let plans = run.updates_of_kind("plan");
        assert!(
            !plans.is_empty(),
            "expected a plan update, got: {:?}",
            run.updates
        );
        let entries = plans[0]["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["content"], "step one");
        assert_eq!(entries[0]["status"], "in_progress");
    }

    /// Regression: if the client disconnects mid-turn, `serve` must still
    /// return rather than deadlock. The EOF signal winds the agent process
    /// down even while a turn task is in flight.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_mid_turn_lets_serve_return() {
        // First turn issues a bash tool call; we disconnect as soon as the
        // agent starts streaming the turn back.
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({ "command": "true" }),
                id: None,
            }]),
            SimTurn::Assistant("after".to_string()),
        ]);

        let (mut client_w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let settings = Arc::new(SettingsStore::open(sessions.join("settings.toml")));
        let factory = Arc::new(ScriptedFactory {
            config,
            sessions_dir: sessions,
            settings,
        });
        let server = tokio::spawn(async move { serve(agent_r, agent_w, factory).await });
        let mut reader = BufReader::new(client_r).lines();

        async fn send(w: &mut DuplexStream, value: Value) {
            let line = value.to_string();
            w.write_all(line.as_bytes()).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            w.flush().await.unwrap();
        }
        async fn next(reader: &mut Lines<BufReader<DuplexStream>>) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(15), reader.next_line())
                .await
                .expect("timed out")
                .expect("read line")
                .expect("stream open");
            serde_json::from_str(&line).expect("valid json")
        }
        async fn await_id(reader: &mut Lines<BufReader<DuplexStream>>, id: i64) -> Value {
            loop {
                let msg = next(reader).await;
                if msg.get("id").and_then(Value::as_i64) == Some(id)
                    && (msg.get("result").is_some() || msg.get("error").is_some())
                {
                    return msg;
                }
            }
        }

        send(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        await_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let session_id = await_id(&mut reader, 1).await["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        // Send a prompt but never read its response: we want to disconnect
        // mid-turn, while the turn task is still running.
        send(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "go" }] },
            }),
        )
        .await;

        // Wait until the agent starts streaming the turn back, then drop the
        // client's write half to simulate a disconnect mid-turn.
        loop {
            let msg = next(&mut reader).await;
            if msg.get("method").and_then(Value::as_str) == Some("session/update") {
                break;
            }
        }
        drop(client_w);
        drop(reader);

        // The server must wind down: the turn finishes and `serve` returns.
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("serve must return after disconnect, not hang")
            .expect("serve task joins")
            .expect("serve returns Ok");
    }

    /// The everruns-native path: a `spawn_background` run that finishes while the
    /// ACP session is idle must wake the agent through the platform-store wake
    /// seam (`background_wake`), with no client prompt. Proves the seam delivers
    /// everruns background completions, not just the legacy yolop registry.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_background_completion_wakes_agent() {
        // Turn 1: spawn_background wrapping bash `true`. Turn 2 closes the user
        // turn. Turn 3 is what the seam-driven wake turn asks for once the run
        // completes and signals the session.
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::Assistant("recorded long parent context".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"done"}"#.into()),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "while [ ! -e release-native-wake ]; do sleep 0.01; done; printf decisive-validation" },
                    "title": "validate compact wake",
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::Assistant("spawned background bash".to_string()),
            SimTurn::Assistant("reviewed spawn_background result".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"done"}"#.into()),
        ])
        .with_message_capture(captured.clone());

        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let (mut client_w, mut reader, _server) = start_raw_server(config, sessions.clone());

        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        let long_parent = format!(
            "Primary ask: prove compact background continuation. {}",
            "LONG_PARENT_HISTORY_MARKER".repeat(2_000)
        );
        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": long_parent.clone() }] },
            }),
        )
        .await;
        collect_until_response_id(&mut reader, 2).await;

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "run the requested validation in the background, then finish the primary ask" }] },
            }),
        )
        .await;
        let (_prompt_response, prompt_updates) = collect_until_response_id(&mut reader, 3).await;
        assert!(
            update_texts(&prompt_updates, "agent_message_chunk")
                .concat()
                .contains("spawned background bash"),
            "expected the user turn to run spawn_background, got: {prompt_updates:?}"
        );

        std::fs::write(cwd.join("release-native-wake"), "release").unwrap();

        let woke = tokio::time::timeout(Duration::from_secs(20), async {
            let mut text = String::new();
            loop {
                let msg = next_json(&mut reader).await;
                if msg.get("method").and_then(Value::as_str) != Some("session/update") {
                    continue;
                }
                if let Some(chunk) = msg
                    .get("params")
                    .and_then(|p| p.get("update"))
                    .and_then(|u| u.get("content"))
                    .and_then(|c| c.get("text"))
                    .and_then(Value::as_str)
                {
                    text.push_str(chunk);
                    if text.contains("reviewed spawn_background result") {
                        return true;
                    }
                }
            }
        })
        .await;
        assert!(
            woke.unwrap_or(false),
            "expected a proactive wake turn after spawn_background finished (via the wake seam)"
        );
        assert!(
            sessions.join(&session_id).join("background").is_dir(),
            "background artifacts should live in the session directory"
        );
        assert!(
            !cwd.join("background").exists(),
            "background execution must not create .background in the workspace"
        );
        let session_dir = sessions.join(&session_id);
        let run_dir = std::fs::read_dir(session_dir.join("background"))
            .expect("list durable background artifacts")
            .next()
            .expect("one background run")
            .expect("read background run entry")
            .path();
        let result = std::fs::read_to_string(run_dir.join("result.json"))
            .expect("retrieve durable background result on demand");
        assert!(
            result.contains("decisive-validation"),
            "background result must retain the command output: {result}"
        );
        assert!(run_dir.join("result.json").is_file());

        let calls = captured.lock().expect("captured provider messages");
        let candidate = calls
            .iter()
            .find(|messages| {
                messages.iter().any(|message| {
                    message
                        .content_as_text()
                        .contains("Background work you started has finished:")
                })
            })
            .expect("automatic wake provider call");
        let candidate_text = candidate
            .iter()
            .map(|message| message.content_as_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(candidate_text.contains("Primary ask: prove compact background continuation."));
        assert!(candidate_text.contains("LONG_PARENT_HISTORY_MARKER"));
        assert!(candidate_text.contains("run the requested validation"));
        assert!(candidate_text.contains("validate compact wake"));
        assert!(candidate_text.contains("result.json"));
        assert!(
            candidate_text.contains(run_dir.to_str().unwrap()),
            "wake paths must be accessible from the shell as well as file tools; expected {}, got {}",
            run_dir.display(),
            candidate_text
                .lines()
                .filter(|line| line.contains("result_path") || line.contains("log_path"))
                .collect::<Vec<_>>()
                .join("\n")
        );

        let mut records = Vec::new();
        crate::runtime::saved_sessions::visit_records(
            &session_dir,
            session_id.parse().unwrap(),
            |record| records.push(record),
        )
        .unwrap();
        let durable_events = serde_json::to_string(&records).unwrap();
        assert!(!session_dir.join("events.jsonl").exists());
        assert!(
            durable_events.contains("LONG_PARENT_HISTORY_MARKER"),
            "compaction must not rewrite durable parent history"
        );
        assert!(
            durable_events.contains("yolop.background_handoff"),
            "authenticated handoff provenance must survive session replay"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wake_notice_carries_task_title_and_outcome() {
        // The pre-turn wake notice must name the finished task and its outcome,
        // so the client shows facts even when the wake model turn emits no text.
        let config = LlmSimConfig::scripted(vec![
            SimTurn::Assistant("recorded long parent context".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"done"}"#.into()),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "while [ ! -e release-notice ]; do sleep 0.01; done; printf validated" },
                    "title": "validate notice content",
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::Assistant("spawned background bash".to_string()),
            SimTurn::Assistant("reviewed spawn_background result".to_string()),
            SimTurn::Assistant(r#"{"state":"achieved","reason":"done"}"#.into()),
        ]);

        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let (mut client_w, mut reader, _server) = start_raw_server(config, sessions.clone());

        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        // Two prompts: the spawn prompt consumes the tool-call turn and its
        // closing text, leaving the final scripted turn for the wake.
        let mut seen: Vec<serde_json::Value> = Vec::new();
        for (id, text) in [(2, "record context"), (3, "spawn")] {
            send_json(
                &mut client_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] },
                }),
            )
            .await;
            let (_, updates) = collect_until_response_id(&mut reader, id).await;
            seen.extend(updates);
        }
        // Released only after the spawn turn ends, so that turn ends with
        // detached work pending (no review) and the wake gets the last answer.
        std::fs::write(cwd.join("release-notice"), "release").unwrap();
        let woke = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let msg = next_json(&mut reader).await;
                if msg.get("method").and_then(Value::as_str) != Some("session/update") {
                    continue;
                }
                seen.push(msg);
                if update_texts(&seen, "agent_message_chunk")
                    .concat()
                    .contains("reviewed spawn_background result")
                {
                    return true;
                }
            }
        })
        .await;
        assert!(
            woke.unwrap_or(false),
            "expected a proactive wake turn after spawn_background finished"
        );
        let texts = update_texts(&seen, "agent_message_chunk").concat();
        assert!(
            texts.contains("spawned background bash"),
            "expected the spawn turn text, got: {texts}"
        );
        assert!(
            texts.contains("validate notice content"),
            "wake updates must name the finished task, got: {texts}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn next_prompt_reconciles_completion_when_proactive_wake_off() {
        // With proactive wake off the drain only points at /background. The next
        // user turn must still surface the specific finished task and outcome.
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "printf reconciled" },
                    "title": "reconcile me",
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::Assistant("spawned background task".to_string()),
            SimTurn::Assistant("nothing new".to_string()),
        ]);

        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        std::fs::write(sessions.join("settings.toml"), "proactive_wake = false\n").unwrap();
        let (mut client_w, mut reader, _server) = start_raw_server(config, sessions.clone());

        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "spawn" }] },
            }),
        )
        .await;
        let (_, spawn_updates) = collect_until_response_id(&mut reader, 2).await;
        let spawn_texts = update_texts(&spawn_updates, "agent_message_chunk").concat();
        assert!(
            spawn_texts.contains("spawned background task"),
            "expected the spawn turn text, got: {spawn_texts}"
        );
        assert!(
            !spawn_texts.contains("reconcile me"),
            "proactive-off notice must not carry specifics yet, got: {spawn_texts}"
        );

        let noticed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let msg = next_json(&mut reader).await;
                if msg.get("method").and_then(Value::as_str) != Some("session/update") {
                    continue;
                }
                if update_texts(std::slice::from_ref(&msg), "agent_message_chunk")
                    .iter()
                    .any(|t| t.contains("proactive wake off"))
                {
                    return true;
                }
            }
        })
        .await;
        assert!(
            noticed.unwrap_or(false),
            "expected the proactive-off completion notice"
        );

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "anything new?" }] },
            }),
        )
        .await;
        let (_, second_updates) = collect_until_response_id(&mut reader, 3).await;
        let second_texts = update_texts(&second_updates, "agent_message_chunk").concat();
        assert!(
            second_texts.contains("nothing new"),
            "expected the second turn text, got: {second_texts}"
        );
        assert!(
            second_texts.contains("reconcile me"),
            "next turn must reconcile the unreported completion, got: {second_texts}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn observed_terminal_background_task_does_not_wake_agent_again() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "exit 1" },
                    "title": "expected failure",
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "bash".to_string(),
                arguments: json!({"command": "sleep 0.2"}),
                id: None,
            }]),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "list_tasks".to_string(),
                arguments: json!({}),
                id: None,
            }]),
            SimTurn::Assistant("BACKGROUND_FAILED".to_string()),
            SimTurn::Assistant("DUPLICATE_WAKE".to_string()),
        ])
        .with_message_capture(captured.clone());

        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let (mut client_w, mut reader, _server) = start_raw_server(config, sessions.clone());
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (created, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "run and inspect the expected failure" }] }
            }),
        )
        .await;
        let (_, updates) = collect_until_response_id(&mut reader, 2).await;
        assert!(
            update_texts(&updates, "agent_message_chunk")
                .iter()
                .any(|text| text.contains("BACKGROUND_FAILED")),
            "foreground turn should consume the terminal task: {updates:?}"
        );

        let notice = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let message = next_json(&mut reader).await;
                let text = message
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.contains("background task completion already handled") {
                    return;
                }
                assert!(!text.contains("DUPLICATE_WAKE"));
            }
        })
        .await;
        assert!(
            notice.is_ok(),
            "expected host-side duplicate wake suppression"
        );
        assert_eq!(
            captured.lock().expect("captured provider messages").len(),
            5,
            "one completion review is allowed; a consumed task must not create another agent generation"
        );
        let mut events = Vec::new();
        crate::runtime::saved_sessions::visit_records(
            &sessions.join(&session_id),
            session_id.parse().unwrap(),
            |record| events.push(record),
        )
        .unwrap();
        let started = events
            .iter()
            .filter(|event| event["type"] == "turn.started")
            .count();
        assert_eq!(
            started, 1,
            "an already-consumed completion must not start another turn"
        );
    }

    /// A persisted local schedule must wake an ACP session at its due time,
    /// let that turn start the requested background command, then deliver the
    /// command's ordinary completion wake through the same serialized channel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scheduled_background_run_wakes_agent_through_completion() {
        let scheduled_at = (chrono::Utc::now() + chrono::Duration::seconds(3)).to_rfc3339();
        let config = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "true" },
                    "title": "scheduled ACP wake regression",
                    "schedule": { "scheduled_at": scheduled_at },
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::Assistant("scheduled background bash".to_string()),
            SimTurn::Assistant(
                r#"{"state":"achieved","reason":"requested schedule is configured"}"#.into(),
            ),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".to_string(),
                arguments: json!({
                    "tool": "bash",
                    "args": { "command": "sleep 1" },
                    "title": "scheduled ACP wake regression",
                    "signal_on_completion": true,
                }),
                id: None,
            }]),
            SimTurn::Assistant("scheduled monitor fired and started run".to_string()),
            SimTurn::Assistant("scheduled run completed".to_string()),
            SimTurn::Assistant(
                r#"{"state":"achieved","reason":"scheduled validation completed"}"#.into(),
            ),
        ]);

        let sessions = tempfile::tempdir().expect("sessions tempdir").keep();
        let (mut client_w, mut reader, _server) = start_raw_server(config, sessions);

        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": 1 } }),
        )
        .await;
        collect_until_response_id(&mut reader, 0).await;

        let cwd = tempfile::tempdir().expect("cwd tempdir").keep();
        send_json(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd.to_str().unwrap(), "mcpServers": [] } }),
        )
        .await;
        let (new_session, _) = collect_until_response_id(&mut reader, 1).await;
        let session_id = new_session["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        send_json(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "session/prompt",
                "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "check CI in a moment" }] },
            }),
        )
        .await;
        let (_prompt_response, prompt_updates) = collect_until_response_id(&mut reader, 2).await;
        assert!(
            update_texts(&prompt_updates, "agent_message_chunk")
                .concat()
                .contains("scheduled background bash"),
            "expected the foreground turn to create the schedule, got: {prompt_updates:?}"
        );

        // Schedule and completion notifications may precede the foreground
        // response. Keep those already consumed while awaiting its acknowledgement.
        let mut messages = update_texts(&prompt_updates, "agent_message_chunk");
        let messages = tokio::time::timeout(Duration::from_secs(25), async {
            while !messages.concat().contains("scheduled run completed") {
                let msg = next_json(&mut reader).await;
                if msg.get("method").and_then(Value::as_str) != Some("session/update") {
                    continue;
                }
                if let Some(text) = msg
                    .get("params")
                    .and_then(|params| params.get("update"))
                    .and_then(|update| update.get("content"))
                    .and_then(|content| content.get("text"))
                    .and_then(Value::as_str)
                {
                    messages.push(text.to_string());
                }
            }
            messages
        })
        .await
        .expect("scheduled run and its completion wake must arrive");

        let messages = messages.concat();
        assert!(
            messages.contains("scheduled monitor fired and started run"),
            "expected the due schedule to start a wake turn, got: {messages:?}"
        );
        assert!(
            messages.contains("scheduled run completed"),
            "expected the scheduled run completion to wake the session, got: {messages:?}"
        );
    }

    // ACP protocol v2: what Zed's Delta requires of external agents.

    /// Read messages until the response for `id`. Returns the response and
    /// every notification.
    async fn v2_until_response(
        reader: &mut Lines<BufReader<DuplexStream>>,
        id: i64,
    ) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        loop {
            let msg = next_json(reader).await;
            assert_ne!(
                msg["method"], "session/request_permission",
                "yolop must not hard-gate tools"
            );
            if msg.get("method").is_some() {
                seen.push(msg);
                continue;
            }
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return (msg, seen);
            }
        }
    }

    /// Read updates until the session reports `idle`.
    async fn v2_until_idle(reader: &mut Lines<BufReader<DuplexStream>>) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let msg = next_json(reader).await;
            assert_ne!(
                msg["method"], "session/request_permission",
                "yolop must not hard-gate tools"
            );
            let idle = msg["params"]["update"]["sessionUpdate"] == "state_update"
                && msg["params"]["update"]["state"] == "idle";
            seen.push(msg);
            if idle {
                return seen;
            }
        }
    }

    fn v2_updates<'a>(seen: &'a [Value], kind: &str) -> Vec<&'a Value> {
        seen.iter()
            .filter(|msg| msg["method"] == "session/update")
            .map(|msg| &msg["params"]["update"])
            .filter(|update| update["sessionUpdate"] == kind)
            .collect()
    }

    fn v2_states(seen: &[Value]) -> Vec<String> {
        v2_updates(seen, "state_update")
            .into_iter()
            .filter_map(|update| update["state"].as_str().map(str::to_string))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editor_v1_list_edit_plan_and_fork() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().canonicalize().unwrap();
        let file = root.join("notes.txt");
        std::fs::write(&file, "before").unwrap();
        let script = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "read_file".into(),
                arguments: json!({"path":"notes.txt"}),
                id: Some("read".into()),
            }]),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "write_file".into(),
                arguments: json!({"path":"notes.txt","content":"after","expected_hash":"sha256:6db7d803e74f1ffa7d8f5adc0bf95b3e15bf4c8373fffadf546227cc6c6742cb"}),
                id: Some("edit".into()),
            }]),
            SimTurn::Assistant("done".into()),
        ]);
        let (mut w, mut reader, _server) = start_raw_server(script, sessions.path().into());
        send_json(&mut w,json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"plan":{}}}})).await;
        let init = v2_until_response(&mut reader, 0).await.0;
        assert!(
            init["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
            "{init}"
        );
        send_json(&mut w,json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":root,"mcpServers":[]}})).await;
        let created = v2_until_response(&mut reader, 1).await.0;
        let id = &created["result"]["sessionId"];
        send_json(&mut w,json!({"jsonrpc":"2.0","id":11,"method":"session/set_config_option","params":{"sessionId":id,"configId":"progress","value":"quiet"}})).await;
        let options = v2_until_response(&mut reader, 11).await.0;
        assert!(
            options["result"]["configOptions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|option| option["id"] == "progress" && option["currentValue"] == "quiet")
        );
        send_json(&mut w,json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":"edit"}]}})).await;
        let (_, seen) = v2_until_response(&mut reader, 2).await;
        let edit = v2_updates(&seen, "tool_call")[1];
        assert_eq!(edit["name"], "write_file");
        assert_eq!(edit["locations"][0]["path"], json!(file));
        assert_eq!(
            v2_updates(&seen, "tool_call_update")[1]["content"][0],
            json!({"type":"diff","path":file,"oldText":"before","newText":"after"}),
            "{seen:?}"
        );
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/list","params":{"cwd":root}}),
        )
        .await;
        let listed = v2_until_response(&mut reader, 3).await.0;
        assert_eq!(
            listed["result"]["sessions"][0]["sessionId"], *id,
            "{listed}"
        );
        send_json(&mut w,json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":"/editor-plan # Design"}]}})).await;
        let (_, seen) = v2_until_response(&mut reader, 4).await;
        assert_eq!(
            v2_updates(&seen, "plan_update")[0]["plan"]["content"],
            "# Design"
        );
        send_json(&mut w,json!({"jsonrpc":"2.0","id":5,"method":"session/fork","params":{"sessionId":id,"cwd":root,"mcpServers":[]}})).await;
        let fork = v2_until_response(&mut reader, 5).await.0;
        assert!(fork["result"]["sessionId"].is_string(), "{fork}");
        assert_ne!(fork["result"]["sessionId"], *id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editor_v2_fork_and_rewind_preserve_independent_history() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().canonicalize().unwrap();
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("answer"), sessions.path().into());
        send_json(&mut w,json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"zed","version":"test"},"capabilities":{"session":{"rewind":{}}}}})).await;
        v2_until_response(&mut reader, 0).await;
        let created = v2_new_session(&mut w, &mut reader, &root).await;
        let id = &created["result"]["sessionId"];
        let mut cursor = Value::Null;
        for text in ["alpha", "beta"] {
            send_json(&mut w,json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":text}]}})).await;
            let (accepted, mut seen) = v2_until_response(&mut reader, 2).await;
            seen.extend(v2_until_idle(&mut reader).await);
            let updates = v2_updates(&seen, "cursor_update");
            assert_eq!(updates.len(), 1, "{seen:?}");
            assert_eq!(
                updates[0]["anchor"]["messageId"],
                accepted["result"]["messageId"]
            );
            cursor = updates[0]["cursorId"].clone();
        }
        send_json(&mut w,json!({"jsonrpc":"2.0","id":3,"method":"session/fork","params":{"sessionId":id,"cwd":root}})).await;
        let fork = v2_until_response(&mut reader, 3).await.0;
        let other = &fork["result"]["sessionId"];
        assert!(other.is_string(), "{fork}");
        assert_ne!(other, id);
        // A cursor is scoped to the source session. Fork at the second input
        // to distinguish the prefix from the complete copy made above.
        let at_cursor = |source: &Value| {
            json!({
                "jsonrpc":"2.0", "id":6, "method":"session/fork",
                "params":{"sessionId":source,"cwd":root,"cursorId":cursor}
            })
        };
        send_json(&mut w, at_cursor(other)).await;
        let rejected = v2_until_response(&mut reader, 6).await.0;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
        send_json(&mut w, at_cursor(id)).await;
        let prefix = v2_until_response(&mut reader, 6).await.0;
        let branch = &prefix["result"]["sessionId"];
        assert!(branch.is_string(), "{prefix}");
        assert_ne!(branch, id);
        assert_ne!(branch, other);
        send_json(&mut w,json!({"jsonrpc":"2.0","id":4,"method":"session/rewind","params":{"sessionId":id,"cursorId":cursor}})).await;
        let (result, seen) = v2_until_response(&mut reader, 4).await;
        assert!(result["result"].is_object(), "{result}");
        assert_eq!(v2_updates(&seen, "session_rewound")[0]["cursorId"], cursor);
        for target in [id, other, branch] {
            send_json(&mut w,json!({"jsonrpc":"2.0","id":5,"method":"session/resume","params":{"sessionId":target,"cwd":root,"replayFrom":{"type":"start"}}})).await;
            let (result, seen) = v2_until_response(&mut reader, 5).await;
            assert!(result["result"].is_object(), "{result}");
            let history = json!(v2_updates(&seen, "user_message_chunk")).to_string();
            assert!(history.contains("alpha"), "{seen:?}");
            assert_eq!(history.contains("beta"), target == other, "{history}");
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editor_v2_announces_child_before_its_messages() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let root = cwd.path().canonicalize().unwrap();
        let script = LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_agent".into(),
                arguments: json!({"name":"Scout","instructions":"Check the workspace.","wait":true}),
                id: None,
            }]),
            SimTurn::Assistant("Workspace inspected.".into()),
            SimTurn::Assistant("Scout completed.".into()),
        ]);
        let (mut w, mut reader, _server) = start_raw_server(script, sessions.path().into());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, &root).await;
        let id = &created["result"]["sessionId"];
        send_json(&mut w,json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":"Delegate the inspection"}]}})).await;
        let (_, mut seen) = v2_until_response(&mut reader, 2).await;
        seen.extend(v2_until_idle(&mut reader).await);
        let index = seen
            .iter()
            .position(|m| m["params"]["update"]["sessionUpdate"] == "subagent_update")
            .unwrap_or_else(|| panic!("{seen:?}"));
        let child = &seen[index]["params"]["update"]["sessionId"];
        assert_ne!(child, id);
        assert!(
            seen[..index]
                .iter()
                .all(|m| m["params"]["sessionId"] != *child)
        );
        assert!(
            seen[index + 1..]
                .iter()
                .any(|m| m["params"]["sessionId"] == *child
                    && m["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
            "{seen:?}"
        );
    }
    async fn v2_initialize(
        w: &mut DuplexStream,
        reader: &mut Lines<BufReader<DuplexStream>>,
    ) -> Value {
        send_json(
            w,
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize",
                    "params": { "protocolVersion": 2, "info": { "name": "delta", "version": "0.1.0" },
                                "capabilities": {} } }),
        )
        .await;
        v2_until_response(reader, 0).await.0
    }

    async fn v2_new_session(
        w: &mut DuplexStream,
        reader: &mut Lines<BufReader<DuplexStream>>,
        cwd: &std::path::Path,
    ) -> Value {
        send_json(
            w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new", "params": { "cwd": cwd } }),
        )
        .await;
        v2_until_response(reader, 1).await.0
    }

    fn watcher_script() -> LlmSimConfig {
        LlmSimConfig::scripted(vec![
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "spawn_background".into(),
                id: None,
                arguments: json!({"tool":"bash","args":{"command":"printf started > watcher-started; while :; do sleep 1; done"},"title":"watcher","signal_on_completion":false}),
            }]),
            SimTurn::Assistant("The watcher is running.".into()),
            SimTurn::Assistant(
                r#"{"state":"waiting_on_background","reason":"watcher running"}"#.into(),
            ),
            SimTurn::Assistant("Still watching.".into()),
            SimTurn::Assistant(
                r#"{"state":"waiting_on_background","reason":"watcher running"}"#.into(),
            ),
        ])
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn editor_v2_rewind_protects_older_tasks_and_stops_later_ones() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let (mut w, mut reader, _server) =
            start_raw_server(watcher_script(), sessions.path().into());
        send_json(
            &mut w,
            json!({
                "jsonrpc":"2.0","id":0,"method":"initialize",
                "params":{"protocolVersion":2,"info":{"name":"test","version":"1"},
                          "capabilities":{"session":{"rewind":{}}}}
            }),
        )
        .await;
        v2_until_response(&mut reader, 0).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let id = &created["result"]["sessionId"];
        let mut cursors = Vec::new();
        for text in ["start a watcher", "is it running?"] {
            send_json(
                &mut w,
                json!({
                    "jsonrpc":"2.0","id":2,"method":"session/prompt",
                    "params":{"sessionId":id,"prompt":[{"type":"text","text":text}]}
                }),
            )
            .await;
            let (_, mut seen) = v2_until_response(&mut reader, 2).await;
            seen.extend(v2_until_idle(&mut reader).await);
            let idle = v2_updates(&seen, "state_update").pop().unwrap();
            assert!(!idle["background"].as_array().unwrap().is_empty(), "{idle}");
            cursors.push(v2_updates(&seen, "cursor_update")[0]["cursorId"].clone());
        }
        let rewind = |cursor: &Value| {
            json!({
                "jsonrpc":"2.0","id":3,"method":"session/rewind",
                "params":{"sessionId":id,"cursorId":cursor}
            })
        };
        send_json(&mut w, rewind(&cursors[1])).await;
        let (rejected, seen) = v2_until_response(&mut reader, 3).await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
        assert!(rejected.to_string().contains("before the rewind point"));
        assert!(v2_updates(&seen, "session_rewound").is_empty());
        send_json(&mut w, rewind(&cursors[0])).await;
        let (restored, seen) = v2_until_response(&mut reader, 3).await;
        assert!(restored["result"].is_object(), "{restored}");
        assert_eq!(
            v2_updates(&seen, "session_rewound")[0]["cursorId"],
            cursors[0]
        );
        assert_eq!(
            v2_updates(&seen, "state_update").last().unwrap()["background"],
            json!([])
        );
        assert!(
            v2_updates(&seen, "tool_call_update")
                .iter()
                .any(|update| update["status"] == "cancelled")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_close_stops_listed_background_work_before_responding() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let config = watcher_script();
        let (mut w, mut reader, _server) = start_raw_server(config, sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let id = &created["result"]["sessionId"];
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt",
            "params":{"sessionId":id,"prompt":[{"type":"text","text":"start a watcher"}]}}),
        )
        .await;
        let (_, mut seen) = v2_until_response(&mut reader, 2).await;
        seen.extend(v2_until_idle(&mut reader).await);
        let idle = v2_updates(&seen, "state_update").pop().unwrap().clone();
        assert!(
            idle["background"]
                .as_array()
                .is_some_and(|items| !items.is_empty()),
            "{seen:#?}"
        );
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/close","params":{"sessionId":id}}),
        )
        .await;
        let (closed, seen) = v2_until_response(&mut reader, 3).await;
        assert!(closed.get("result").is_some(), "{closed}");
        assert!(
            v2_updates(&seen, "tool_call_update")
                .iter()
                .any(|update| update["status"] == "cancelled"),
            "{seen:#?}"
        );
        assert_eq!(
            v2_updates(&seen, "state_update").last().unwrap()["background"],
            json!([])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_cancel_discards_held_prompts_and_all_their_retries() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        // The gate is never created: the turn stays in its tool until cancel.
        let gate = cwd.path().join("never");
        let (mut w, mut reader, _server) =
            start_raw_server(held_bash_call(&gate), sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let id = &created["result"]["sessionId"];
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":id,"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        v2_until_response(&mut reader, 3).await;
        // Keep the first turn busy in its tool while two attempts queue.
        until_terminal_started(&mut reader).await;
        for request in [4, 5] {
            send_json(&mut w, json!({"jsonrpc":"2.0","id":request,"method":"session/prompt",
                "params":{"sessionId":id,"idempotencyKey":"held","prompt":[{"type":"text","text":"later"}]}})).await;
        }
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
        )
        .await;
        let mut cancelled = std::collections::HashSet::new();
        let mut idle = false;
        while cancelled.len() < 2 || !idle {
            let message = next_json(&mut reader).await;
            if let Some(request @ (4 | 5)) = message["id"].as_i64() {
                assert_eq!(message["error"]["code"], -32800, "{message}");
                cancelled.insert(request);
            }
            let update = &message["params"]["update"];
            assert_ne!(
                update["sessionUpdate"], "user_message",
                "held input was never inserted"
            );
            if update["sessionUpdate"] == "state_update" && update["state"] == "idle" {
                assert_eq!(update["stopReason"], "cancelled");
                idle = true;
            }
        }
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":id}}),
        )
        .await;
        let (closed, _) = v2_until_response(&mut reader, 6).await;
        assert!(closed.get("result").is_some(), "{closed}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_queued_retries_recheck_native_admission_before_echoing() {
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let gate = cwd.path().join("release");
        let captured = Arc::new(std::sync::Mutex::new(None));
        let factory = Arc::new(AdmissionFactory {
            inner: ScriptedFactory {
                config: held_bash_call(&gate),
                sessions_dir: sessions.path().to_path_buf(),
                settings: Arc::new(SettingsStore::open(sessions.path().join("settings.toml"))),
            },
            session: captured.clone(),
        });
        let (mut w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        let _server = tokio::spawn(async move { serve(agent_r, agent_w, factory).await });
        let mut reader = BufReader::new(client_r).lines();
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let id = &created["result"]["sessionId"];
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt",
            "params":{"sessionId":id,"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        v2_until_response(&mut reader, 3).await;
        until_terminal_started(&mut reader).await;

        // The retry-capacity rejection proves the earlier 64 attempts have
        // reached the held queue, without relying on a scheduler delay.
        for request in 10..75 {
            send_json(
                &mut w,
                json!({"jsonrpc":"2.0","id":request,"method":"session/prompt",
                "params":{"sessionId":id,"idempotencyKey":"external-insertion",
                "prompt":[{"type":"text","text":"held retry"}]}}),
            )
            .await;
        }
        loop {
            let message = next_json(&mut reader).await;
            if message.get("error").is_some() {
                assert!(
                    message["error"]["data"]
                        .as_str()
                        .unwrap()
                        .contains("capacity"),
                    "{message}"
                );
                break;
            }
        }
        let native = captured.lock().unwrap().clone().unwrap();
        let namespace = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            b"https://everruns.com/admission/v1",
        );
        let namespace = uuid::Uuid::new_v5(&namespace, native.session_id().uuid().as_bytes());
        let message_id: everruns::MessageId =
            uuid::Uuid::new_v5(&namespace, b"external-insertion").into();
        native
            .send_with_id(message_id, "Inserted outside the held ACP queue")
            .await
            .unwrap();
        std::fs::write(&gate, b"").unwrap();

        let mut responses = 0;
        let mut idle = false;
        while responses < 64 || !idle {
            let message = next_json(&mut reader).await;
            if message["id"]
                .as_i64()
                .is_some_and(|n| (10..75).contains(&n))
            {
                assert_eq!(
                    message["result"]["messageId"],
                    message_id.to_string(),
                    "{message}"
                );
                responses += 1;
            }
            let update = &message["params"]["update"];
            assert_ne!(
                update["sessionUpdate"], "user_message",
                "held retry duplicated the native insertion: {message}"
            );
            idle |= update["sessionUpdate"] == "state_update" && update["state"] == "idle";
        }
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":80,"method":"session/close","params":{"sessionId":id}}),
        )
        .await;
        assert!(
            v2_until_response(&mut reader, 80)
                .await
                .0
                .get("result")
                .is_some()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_resume_replaces_client_mcp_servers_on_an_open_session() {
        let sessions = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        let seen_servers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory = Arc::new(RecordingFactory {
            config: fixed("hi"),
            sessions_dir: sessions.path().to_path_buf(),
            settings,
            seen_servers: seen_servers.clone(),
        });
        let (mut w, agent_r) = tokio::io::duplex(64 * 1024);
        let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
        let _server = tokio::spawn(async move { serve(agent_r, agent_w, factory).await });
        let mut reader = BufReader::new(client_r).lines();
        let cwd = tempfile::tempdir().unwrap();
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":9,"method":"session/prompt",
            "params":{"sessionId":created["result"]["sessionId"],"idempotencyKey":"local-command",
            "prompt":[{"type":"text","text":"/setup status"}]}}),
        )
        .await;
        let (command, _) = v2_until_response(&mut reader, 9).await;
        assert!(command["result"]["messageId"].is_string());
        v2_until_idle(&mut reader).await;

        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":2,"method":"session/resume",
            "params":{"sessionId":created["result"]["sessionId"],"cwd":cwd.path(),
            "mcpServers":[{"type":"http","name":"replacement","url":"http://127.0.0.1:1/mcp"}]}}),
        )
        .await;
        let (resumed, _) = v2_until_response(&mut reader, 2).await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        assert_eq!(*seen_servers.lock().unwrap(), vec!["replacement"]);
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":10,"method":"session/prompt",
            "params":{"sessionId":created["result"]["sessionId"],"idempotencyKey":"local-command",
            "prompt":[{"type":"text","text":"/setup status"}]}}),
        )
        .await;
        let (retry, updates) = v2_until_response(&mut reader, 10).await;
        assert_eq!(retry["result"]["messageId"], command["result"]["messageId"]);
        assert!(v2_updates(&updates, "user_message").is_empty());
        assert!(v2_updates(&updates, "tool_call_update").is_empty());

        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":3,"method":"session/resume",
            "params":{"sessionId":created["result"]["sessionId"],"cwd":cwd.path()}}),
        )
        .await;
        let (resumed, _) = v2_until_response(&mut reader, 3).await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        assert!(seen_servers.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_rejects_unsupported_input_without_insertion() {
        for setup_page in [false, true] {
            let sessions = tempfile::tempdir().unwrap();
            let cwd = tempfile::tempdir().unwrap();
            let (mut w, mut reader, _server) = if setup_page {
                let factory = Arc::new(SetupHintFactory {
                    inner: ScriptedFactory {
                        config: fixed("hello"),
                        sessions_dir: sessions.path().to_path_buf(),
                        settings: Arc::new(SettingsStore::open(
                            sessions.path().join("settings.toml"),
                        )),
                    },
                    url: "http://127.0.0.1:65000/setup?t=guidance-test".into(),
                });
                let (client_w, agent_r) = tokio::io::duplex(64 * 1024);
                let (agent_w, client_r) = tokio::io::duplex(64 * 1024);
                let server = tokio::spawn(async move { serve(agent_r, agent_w, factory).await });
                (client_w, BufReader::new(client_r).lines(), server)
            } else {
                start_raw_server(fixed("hello"), sessions.path().to_path_buf())
            };
            v2_initialize(&mut w, &mut reader).await;
            let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
            let id = &created["result"]["sessionId"];
            for (request, prompt) in [
                (2, json!([])),
                (
                    3,
                    json!([{"type":"audio","data":"","mimeType":"audio/wav"}]),
                ),
                (
                    6,
                    json!([{"type":"text","text":"/setup token openai sk-fixture-do-not-log"}]),
                ),
            ] {
                send_json(
                    &mut w,
                    json!({"jsonrpc":"2.0","id":request,"method":"session/prompt",
                "params":{"sessionId":id,"idempotencyKey":"not-inserted","prompt":prompt}}),
                )
                .await;
                let (rejected, seen) = v2_until_response(&mut reader, request).await;
                assert_eq!(rejected["error"]["code"], -32602);
                if request == 6 {
                    let guidance = rejected["error"]["data"].as_str().unwrap();
                    assert_eq!(guidance.contains("/setup login"), setup_page, "{guidance}");
                    assert_eq!(
                        guidance.contains("agent process environment"),
                        !setup_page,
                        "{guidance}"
                    );
                }
                assert!(v2_updates(&seen, "user_message").is_empty());
                assert!(
                    !serde_json::to_string(&(rejected, seen))
                        .unwrap()
                        .contains("sk-fixture-do-not-log")
                );
            }
            send_json(&mut w, json!({"jsonrpc":"2.0","id":4,"method":"session/prompt",
            "params":{"sessionId":id,"idempotencyKey":"not-inserted","prompt":[{"type":"text","text":"hi"}]}})).await;
            let (accepted, _) = v2_until_response(&mut reader, 4).await;
            assert!(accepted["result"]["messageId"].is_string());
            v2_until_idle(&mut reader).await;
            send_json(
                &mut w,
                json!({"jsonrpc":"2.0","id":5,"method":"terminal/cancel",
            "params":{"sessionId":"missing","terminalId":"missing"}}),
            )
            .await;
            let (rejected, _) = v2_until_response(&mut reader, 5).await;
            assert_eq!(rejected["error"]["code"], -32002);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_failed_work_has_an_error_stop_reason() {
        use everruns_llmsim::SimError;
        let sessions = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let config = LlmSimConfig::scripted(vec![SimTurn::Error(SimError::Other(
            "permanent test failure".into(),
        ))]);
        let (mut w, mut reader, _server) = start_raw_server(config, sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        send_json(&mut w, json!({"jsonrpc":"2.0","id":2,"method":"session/prompt",
            "params":{"sessionId":created["result"]["sessionId"],"prompt":[{"type":"text","text":"hi"}]}})).await;
        let (accepted, mut seen) = v2_until_response(&mut reader, 2).await;
        assert!(accepted["result"]["messageId"].is_string());
        seen.extend(v2_until_idle(&mut reader).await);
        let idle = v2_updates(&seen, "state_update").pop().unwrap().clone();
        assert_eq!(idle["stopReason"], "error", "{seen:#?}");
        assert_eq!(idle["error"]["code"], -32603);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_initialize_negotiates_protocol_two() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("hi"), sessions.path().to_path_buf());
        let init = v2_initialize(&mut w, &mut reader).await;
        let result = &init["result"];
        assert_eq!(result["protocolVersion"], 2, "{init}");
        assert_eq!(result["info"]["name"], "yolop");
        let session = &result["capabilities"]["session"];
        assert!(session["prompt"]["image"].is_object(), "{init}");
        assert!(session["prompt"]["embeddedContext"].is_object(), "{init}");
        assert!(session["mcp"]["http"].is_object(), "{init}");
        assert!(session["mcp"]["stdio"].is_object(), "{init}");
        assert!(session["additionalDirectories"].is_object(), "{init}");
        for method in result["authMethods"].as_array().expect("auth methods") {
            assert_eq!(method["type"], "agent", "{method}");
            assert!(method["methodId"].is_string(), "{method}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_sessions_take_additional_folders_and_refuse_unknown_cancels() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let other = tempfile::tempdir().expect("other folder");
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("hi"), sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/new",
                    "params": { "cwd": cwd.path(),
                                "additionalDirectories": [other.path().join("missing")] } }),
        )
        .await;
        let (missing, _) = v2_until_response(&mut reader, 1).await;
        assert_eq!(missing["error"]["code"], -32602, "{missing}");

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/new",
                    "params": { "cwd": cwd.path(), "additionalDirectories": [other.path()] } }),
        )
        .await;
        let (created, _) = v2_until_response(&mut reader, 2).await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_string();

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tool_call/cancel",
                    "params": { "sessionId": session_id, "toolCallId": "nope" } }),
        )
        .await;
        let (unknown, _) = v2_until_response(&mut reader, 3).await;
        assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "terminal/cancel",
                    "params": { "sessionId": session_id, "terminalId": "nope" } }),
        )
        .await;
        let (unknown, _) = v2_until_response(&mut reader, 4).await;
        assert_eq!(unknown["error"]["code"], -32602, "{unknown}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_prompt_answers_with_a_message_id_then_reports_state() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(fixed("hello from yolop"), sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("id")
            .to_string();
        let options = created["result"]["configOptions"]
            .as_array()
            .expect("options");
        let mode = options
            .iter()
            .find(|option| option["configId"] == "mode")
            .expect("approval level is a mode config option");
        assert_eq!(mode["category"], "mode");
        assert!(created["result"].get("modes").is_none(), "v2 has no modes");

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "hi" }] } }),
        )
        .await;
        let (response, mut seen) = v2_until_response(&mut reader, 2).await;
        let message_id = response["result"]["messageId"]
            .as_str()
            .expect("prompt answers with a message id")
            .to_string();
        seen.extend(v2_until_idle(&mut reader).await);

        let echo = v2_updates(&seen, "user_message");
        assert_eq!(echo.len(), 1, "{seen:#?}");
        assert_eq!(echo[0]["messageId"], message_id);
        assert_eq!(echo[0]["content"][0]["text"], "hi");

        let chunks = v2_updates(&seen, "agent_message_chunk");
        let text: String = chunks
            .iter()
            .filter_map(|chunk| chunk["content"]["text"].as_str())
            .collect();
        assert!(text.contains("hello from yolop"), "{seen:#?}");
        assert!(chunks.iter().all(|chunk| chunk["messageId"].is_string()));

        assert_eq!(v2_states(&seen), vec!["running", "idle"], "{seen:#?}");
        let idle = v2_updates(&seen, "state_update").pop().unwrap().clone();
        assert_eq!(idle["stopReason"], "end_turn", "{idle}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_bash_runs_as_an_agent_terminal_without_asking() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let (mut w, mut reader, _server) =
            start_raw_server(one_bash_call(), sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, cwd.path()).await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("id")
            .to_string();

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/set_config_option",
                    "params": { "sessionId": session_id, "configId": "mode",
                                "type": "id", "value": "protective" } }),
        )
        .await;
        let (set, _) = v2_until_response(&mut reader, 2).await;
        let mode = set["result"]["configOptions"]
            .as_array()
            .expect("options")
            .iter()
            .find(|option| option["configId"] == "mode")
            .cloned()
            .expect("mode option");
        assert_eq!(mode["currentValue"], "protective", "{set}");

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "go" }] } }),
        )
        .await;
        let (_, mut seen) = v2_until_response(&mut reader, 3).await;
        seen.extend(v2_until_idle(&mut reader).await);

        // Protective is a soft level: the helpers fail on any
        // `session/request_permission`, so reaching here means none was sent.

        // The command runs as an agent-owned terminal: announced with its
        // command, then settled with its output and exit status.
        let terminals = v2_updates(&seen, "terminal_update");
        assert_eq!(
            terminals.first().map(|t| &t["command"]),
            Some(&json!("printf gated")),
            "{seen:#?}"
        );
        let last = terminals.last().expect("terminal updates");
        assert_eq!(last["exitStatus"]["exitCode"], 0, "{last}");
        use base64::Engine as _;
        let output = base64::engine::general_purpose::STANDARD
            .decode(last["output"]["data"].as_str().expect("output"))
            .unwrap();
        assert!(String::from_utf8_lossy(&output).contains("gated"), "{last}");
        assert!(
            v2_updates(&seen, "tool_call_update").iter().any(|update| {
                update["toolCallId"] == "call_1" && update["content"][0]["type"] == "terminal"
            }),
            "{seen:#?}"
        );

        assert_eq!(v2_states(&seen), vec!["running", "idle"], "{seen:#?}");
        let statuses: Vec<&str> = v2_updates(&seen, "tool_call_update")
            .into_iter()
            .filter(|update| update["toolCallId"] == "call_1")
            .filter_map(|update| update["status"].as_str())
            .collect();
        assert_eq!(statuses.last(), Some(&"completed"), "{seen:#?}");
        assert!(
            v2_updates(&seen, "tool_call").is_empty(),
            "v2 has no tool_call"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_file_edits_report_a_structured_diff() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cwd_path = cwd.path().canonicalize().expect("canonical cwd");
        std::fs::write(cwd_path.join("notes.txt"), "one\ntwo\n").unwrap();
        let script = LlmSimConfig::scripted(vec![
            // `write_file` replaces only a file the model has read.
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "read_file".to_string(),
                arguments: json!({ "path": "notes.txt" }),
                id: Some("call_0".to_string()),
            }]),
            SimTurn::ToolCalls(vec![SimToolCall {
                name: "write_file".to_string(),
                arguments: json!({
                    "path": "notes.txt",
                    "content": "one\nTWO\n",
                    "expected_hash": "sha256:c3f9c8c283a2b1f2f1896f27a01cbe3cddc0c9d93f752e4639035a0f5b36f6e8",
                }),
                id: Some("call_1".to_string()),
            }]),
            SimTurn::Assistant("done".to_string()),
        ]);
        let (mut w, mut reader, _server) = start_raw_server(script, sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        let created = v2_new_session(&mut w, &mut reader, &cwd_path).await;
        let session_id = created["result"]["sessionId"]
            .as_str()
            .expect("id")
            .to_string();
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                    "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "edit" }] } }),
        )
        .await;
        let (_, mut seen) = v2_until_response(&mut reader, 2).await;
        seen.extend(v2_until_idle(&mut reader).await);
        assert_eq!(
            std::fs::read_to_string(cwd_path.join("notes.txt")).unwrap(),
            "one\nTWO\n"
        );
        let diff = v2_updates(&seen, "tool_call_update")
            .into_iter()
            .filter(|update| update["toolCallId"] == "call_1")
            .find_map(|update| {
                update["content"]
                    .as_array()?
                    .iter()
                    .find(|content| content["type"] == "diff")
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a diff for the edit: {seen:#?}"));
        assert_eq!(diff["changes"][0]["operation"], "modify", "{diff}");
        assert_eq!(
            diff["changes"][0]["path"],
            json!(cwd_path.join("notes.txt")),
            "{diff}"
        );
        let patch = diff["patch"]["text"].as_str().expect("patch");
        assert!(patch.contains("-two\n+TWO"), "{patch}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_list_and_resume_replay_a_saved_session() {
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let cwd_path = cwd.path().canonicalize().expect("canonical cwd");
        let (session_id, message_id) = {
            let (mut w, mut reader, server) =
                start_raw_server(fixed("first answer"), sessions.path().to_path_buf());
            v2_initialize(&mut w, &mut reader).await;
            let created = v2_new_session(&mut w, &mut reader, &cwd_path).await;
            let session_id = created["result"]["sessionId"]
                .as_str()
                .expect("id")
                .to_string();
            send_json(
                &mut w,
                json!({ "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                        "params": { "sessionId": session_id,
                                    "idempotencyKey": "private-retry-key", "prompt": [{ "type": "text", "text": "remember me" }] } }),
            )
            .await;
            let (accepted, _) = v2_until_response(&mut reader, 2).await;
            let message_id = accepted["result"]["messageId"].clone();
            v2_until_idle(&mut reader).await;
            send_json(
                &mut w,
                json!({"jsonrpc":"2.0","id":20,"method":"session/prompt",
                "params":{"sessionId":session_id,"idempotencyKey":"private-retry-key",
                "prompt":[{"type":"text","text":"remember me"}]}}),
            )
            .await;
            let (retry, updates) = v2_until_response(&mut reader, 20).await;
            assert_eq!(retry["result"]["messageId"], message_id);
            assert!(v2_updates(&updates, "user_message").is_empty());
            send_json(
                &mut w,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "session/close",
                        "params": { "sessionId": session_id } }),
            )
            .await;
            let (closed, _) = v2_until_response(&mut reader, 3).await;
            assert!(closed.get("result").is_some(), "{closed}");
            send_json(
                &mut w,
                json!({ "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
                        "params": { "sessionId": session_id,
                                    "prompt": [{ "type": "text", "text": "again" }] } }),
            )
            .await;
            let (after_close, _) = v2_until_response(&mut reader, 4).await;
            assert_eq!(after_close["error"]["code"], -32002, "{after_close}");
            drop(w);
            drop(reader);
            let _ = server.await;
            (session_id, message_id)
        };

        let (mut w, mut reader, _server) =
            start_raw_server(fixed("second answer"), sessions.path().to_path_buf());
        v2_initialize(&mut w, &mut reader).await;
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "session/list",
                    "params": { "cwd": cwd_path } }),
        )
        .await;
        let (listed, _) = v2_until_response(&mut reader, 1).await;
        let listed = listed["result"]["sessions"]
            .as_array()
            .expect("sessions")
            .clone();
        assert!(
            listed.iter().any(|info| info["sessionId"] == session_id),
            "{listed:#?}"
        );

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "session/resume",
                    "params": { "sessionId": session_id, "cwd": cwd_path,
                                "replayFrom": { "type": "start" } } }),
        )
        .await;
        let (resumed, seen) = v2_until_response(&mut reader, 2).await;
        assert!(resumed.get("result").is_some(), "{resumed}");
        let replayed: String = v2_updates(&seen, "user_message_chunk")
            .iter()
            .filter_map(|chunk| chunk["content"]["text"].as_str())
            .collect();
        assert!(replayed.contains("remember me"), "{seen:#?}");
        // Replayed chunked messages open with an empty whole message.
        let first_chunk = &v2_updates(&seen, "user_message_chunk")[0];
        assert_eq!(first_chunk["messageId"], message_id);
        let replay_end = seen
            .iter()
            .position(|message| message["params"]["update"]["sessionUpdate"] == "replay_complete")
            .expect("replay completion marker");
        let snapshot = seen
            .iter()
            .position(|message| message["params"]["update"]["sessionUpdate"] == "state_update")
            .unwrap();
        assert!(replay_end < snapshot);
        assert!(
            !serde_json::to_string(&seen)
                .unwrap()
                .contains("private-retry-key")
        );
        send_json(
            &mut w,
            json!({"jsonrpc":"2.0","id":20,"method":"session/prompt",
            "params":{"sessionId":session_id,"idempotencyKey":"private-retry-key",
            "prompt":[{"type":"text","text":"remember me"}]}}),
        )
        .await;
        let (retry, updates) = v2_until_response(&mut reader, 20).await;
        assert_eq!(retry["result"]["messageId"], message_id);
        assert!(v2_updates(&updates, "user_message").is_empty());
        assert!(
            v2_updates(&seen, "user_message")
                .iter()
                .any(|marker| marker["messageId"] == first_chunk["messageId"]),
            "{seen:#?}"
        );
        assert_eq!(
            v2_states(&seen),
            vec!["idle"],
            "a current-state snapshot: {seen:#?}"
        );
        assert!(
            resumed["result"]["configOptions"]
                .as_array()
                .is_some_and(|options| options.iter().any(|o| o["configId"] == "mode")),
            "{resumed}"
        );

        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "session/delete",
                    "params": { "sessionId": session_id } }),
        )
        .await;
        let (deleted, _) = v2_until_response(&mut reader, 3).await;
        assert!(deleted.get("result").is_some(), "{deleted}");
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "session/list", "params": {} }),
        )
        .await;
        let (listed, _) = v2_until_response(&mut reader, 4).await;
        assert!(
            !listed["result"]["sessions"]
                .as_array()
                .is_some_and(|list| list.iter().any(|info| info["sessionId"] == session_id)),
            "{listed}"
        );
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "session/delete",
                    "params": { "sessionId": session_id } }),
        )
        .await;
        let (again, _) = v2_until_response(&mut reader, 5).await;
        assert_eq!(again["error"]["code"], -32002, "{again}");
        send_json(
            &mut w,
            json!({ "jsonrpc": "2.0", "id": 6, "method": "session/resume",
                    "params": { "sessionId": session_id, "cwd": cwd_path } }),
        )
        .await;
        let (gone, _) = v2_until_response(&mut reader, 6).await;
        assert_eq!(gone["error"]["code"], -32002, "{gone}");
    }

    fn production_factory(
        sessions: &std::path::Path,
        settings: Arc<SettingsStore>,
        provider_was_explicit: bool,
    ) -> ConfigRuntimeFactory {
        ConfigRuntimeFactory {
            simulation: Default::default(),
            provider: ProviderChoice::Sim,
            provider_was_explicit,
            setup_page: Some(setup_page::SetupPageService::new(settings.clone())),
            settings,
            sessions_dir: sessions.into(),
            extra_environment_context: Vec::new(),
            coordinator: false,
            client_identity: std::sync::Mutex::new(None),
        }
    }

    async fn said(
        session: &mut agent_client_protocol::v1::ActiveSession<'static, Agent>,
        text: &str,
    ) -> bool {
        collect_setup_hint(session, text).await
    }

    /// The whole first run in an editor: a message typed before any provider is
    /// connected waits, the setup page connects one, and the chat picks it up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_message_waits_for_the_setup_page_and_the_chat_picks_up_the_model() {
        let sessions = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        if crate::capabilities::model_discovery::any_provider_connected(&settings.snapshot()) {
            return; // A provider key in this environment skips first-run setup.
        }
        settings.mock_catalog("openrouter", &["vendor/fixture"]);
        let factory = Arc::new(production_factory(sessions.path(), settings.clone(), false));
        let page = factory.setup_page_url().await.expect("setup page");
        with_factory(factory, |client| async move {
            let mut session = client.new_session().await?;
            let _ = collect_available_commands(&mut session).await?;

            let run = SdkClient::prompt(&mut session, "/send").await?;
            assert!(run.assistant_text().contains("before sending"));
            let run = SdkClient::prompt(&mut session, "first thought").await?;
            let text = run.assistant_text();
            assert!(text.contains("Message saved in this session."), "{text}");
            assert!(text.contains(&page), "{text}");
            let run = SdkClient::prompt(&mut session, "better thought").await?;
            assert!(
                run.assistant_text()
                    .contains("Replaced the previous unsent message.")
            );

            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(&page)
                .form(&[
                    ("provider", "openrouter"),
                    ("token", "fixture-key"),
                    ("model", "vendor/fixture"),
                ])
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            assert!(
                said(
                    &mut session,
                    "Selected openrouter:vendor/fixture. Use `/send`"
                )
                .await,
                "the open chat selects the connected model and keeps the message"
            );
            Ok(())
        })
        .await;
        assert_eq!(
            settings.snapshot().default_provider.as_deref(),
            Some("openrouter")
        );
    }

    #[tokio::test]
    async fn a_login_repairs_an_unusable_default_but_keeps_a_working_one() {
        use agent_client_protocol::v1::schema::AuthState;
        let sessions = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        let factory = production_factory(sessions.path(), settings.clone(), false);
        settings.set_default_provider(Some("local".into())).unwrap();
        assert_eq!(factory.auth_status().state, AuthState::Unauthenticated);

        settings
            .set_token("openrouter".into(), "fixture".into())
            .unwrap();
        factory.activate_login("openrouter").unwrap();
        let default = || settings.snapshot().default_provider;
        assert_eq!(default().as_deref(), Some("openrouter"));
        let status = factory.auth_status();
        assert_eq!(status.state, AuthState::Authenticated);
        let wire = serde_json::to_string(&status).unwrap();
        assert!(wire.contains("openrouter") && !wire.contains("fixture"));

        settings
            .set_token("anthropic".into(), "fixture".into())
            .unwrap();
        factory.activate_login("anthropic").unwrap();
        assert_eq!(default().as_deref(), Some("openrouter"));

        factory.logout().await.unwrap();
        assert!(!settings.snapshot().has_token("openrouter"));
        assert!(settings.snapshot().has_token("anthropic"));
    }

    #[tokio::test]
    async fn a_local_server_needs_no_account_and_a_scripted_run_needs_no_sign_in() {
        use agent_client_protocol::v1::schema::AuthState;
        let sessions = tempfile::tempdir().unwrap();
        let settings = Arc::new(SettingsStore::open(sessions.path().join("settings.toml")));
        let scripted = production_factory(sessions.path(), settings.clone(), true);
        assert_eq!(scripted.auth_status().state, AuthState::NotRequired);

        if std::env::var_os("CUSTOM_API_KEY").is_some()
            || std::env::var_os("CUSTOM_BASE_URL").is_some()
        {
            return;
        }
        settings
            .set_base_url("custom".into(), "http://private.example:9/v1".into())
            .unwrap();
        settings
            .set_model("custom".into(), "fixture".into())
            .unwrap();
        settings
            .set_default_provider(Some("custom".into()))
            .unwrap();
        let factory = production_factory(sessions.path(), settings.clone(), false);
        let status = factory.auth_status();
        assert_eq!(status.state, AuthState::NotRequired);
        assert!(
            !serde_json::to_string(&status)
                .unwrap()
                .contains("private.example")
        );

        // Signing out of a custom server drops its key, not its address.
        settings.set_token("custom".into(), "key".into()).unwrap();
        assert_eq!(factory.auth_status().state, AuthState::Authenticated);
        factory.logout().await.unwrap();
        assert!(!settings.snapshot().has_token("custom"));
        assert!(settings.snapshot().base_url_for("custom").is_some());
    }
}
