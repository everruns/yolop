//! Yolop as an ACP host: what the shared server asks, answered from a
//! [`RuntimeFactory`].
//!
//! Decision: the protocol itself lives in the Everruns Framework
//! (`everruns::acp`), which serves Framework agents and yolop with one
//! implementation. This module and its siblings hold only what is yolop's own:
//! how sessions are built and saved, its settings, its commands and its words.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use everruns::acp::agent_client_protocol::v1::schema::{
    AuthMethod, AuthMethodTerminal, AuthState, AuthStatusResponse, Meta,
};
use everruns::acp::host::{
    AcpHost, AcpSession, AgentInfo, ClientHandle, ClientInfo, HostError, HostFeatures, OpenError,
    OpenSession, SavedSession, ToolObserver,
};
use everruns_contracts::typed_id::SessionId;
use everruns_core::ScopedMcpServers;
use everruns_core::builtins::ask_user::AskUser;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};

use super::session::YolopSession;
use crate::capabilities::host::{
    ACP_CLIENT_ENV_OVERRIDE, EDITOR_CONTEXT_UNKNOWN, EditorClientIdentity,
};
use crate::runtime::{BuiltRuntime, ClientSystemPrompt};

/// How often open sessions look for settings changed by another yolop or by
/// hand. Each look is a settings snapshot (parsed again only when the file
/// changed) plus a filter over the model list.
const SETTINGS_REFRESH: Duration = Duration::from_secs(1);

/// What a client adds to a session beyond its workspace: an observer that
/// sees each tool call before it runs (file snapshots for diffs), its own
/// system prompt and additional workspace folders.
#[derive(Clone, Default)]
pub struct SessionExtras {
    pub tool_observer: Option<ToolObserver>,
    pub system_prompt: Option<ClientSystemPrompt>,
    pub additional_directories: Vec<PathBuf>,
}

/// Receives `(verification_uri, user_code)` once a device sign-in starts.
pub type DeviceCodeSink = Box<dyn FnOnce(&str, &str) + Send>;

/// Builds a runtime for a freshly opened ACP session. Abstracted so tests can
/// substitute a scripted llmsim runtime for the real provider wiring.
#[async_trait]
pub trait RuntimeFactory: Send + Sync + 'static {
    async fn session_exists(&self, session_id: SessionId) -> bool;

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

    fn auth_status(&self) -> AuthStatusResponse {
        AuthStatusResponse::new(AuthState::NotRequired)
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

    /// Remove a saved session from disk. It is closed already.
    async fn delete_session(&self, _session_id: SessionId) -> Result<()> {
        anyhow::bail!("deleting sessions is not supported")
    }

    /// Saved sessions, newest first, optionally only those rooted at `cwd`.
    async fn list_sessions(&self, _cwd: Option<&Path>) -> Vec<SavedSession> {
        Vec::new()
    }

    async fn build(
        &self,
        cwd: PathBuf,
        resume_session_id: Option<SessionId>,
        client_mcp_servers: ScopedMcpServers,
        ask_user: Arc<dyn AskUser>,
        extras: SessionExtras,
    ) -> Result<BuiltRuntime>;

    /// Record the editor identity from `initialize`, so later `session/new`
    /// calls render the reserved `editor` context entry. The default is a
    /// no-op, which leaves the entry at `unknown`.
    fn note_client_identity(&self, _identity: EditorClientIdentity) {}
}

/// Run the ACP agent over the given byte streams until the client closes its
/// end (EOF on `reader`). Returns once the connection winds down.
pub async fn serve<R, W>(reader: R, writer: W, factory: Arc<dyn RuntimeFactory>) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let host = Arc::new(YolopHost {
        paseo: AtomicBool::new(false),
        setup: Arc::new(SetupPage {
            factory,
            watched: AtomicBool::new(false),
        }),
    });
    Ok(everruns::acp::host::serve(host, reader, writer).await?)
}

struct YolopHost {
    paseo: AtomicBool,
    setup: Arc<SetupPage>,
}

#[async_trait]
impl AcpHost for YolopHost {
    fn info(&self) -> AgentInfo {
        AgentInfo::new("yolop", env!("CARGO_PKG_VERSION")).title("Yolop")
    }

    fn features(&self) -> HostFeatures {
        HostFeatures::new()
            .load_sessions(true)
            .history(true)
            .children(true)
            .editor_activity(true)
            .delete_sessions(true)
            .system_prompt(true)
            .additional_directories(true)
    }

    fn capabilities_meta(&self) -> Option<Meta> {
        meta(json!({
            "yolop.dev/acp": {
                "commandMetadata": true,
                "commandArgSuggestions": true,
                "commandToolLifecycle": true
            }
        }))
    }

    fn client_connected(&self, client: &ClientInfo) {
        let identity = detect_client_identity(client);
        self.paseo.store(identity.is_paseo, Ordering::Relaxed);
        self.setup.factory.note_client_identity(identity);
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        let mut methods = self.setup.factory.auth_methods();
        if !methods.is_empty() {
            methods.extend(super::terminal_methods().map(|(id, name, args)| {
                AuthMethod::Terminal(AuthMethodTerminal::new(id, name).args(args))
            }));
        }
        methods
    }

    fn auth_status(&self) -> Option<AuthStatusResponse> {
        Some(self.setup.factory.auth_status())
    }

    async fn authenticate(&self, method_id: &str) -> Result<(), HostError> {
        Ok(self.setup.factory.authenticate(method_id).await?)
    }

    async fn logout(&self) -> Result<(), HostError> {
        Ok(self.setup.factory.logout().await?)
    }

    async fn session_exists(&self, session_id: SessionId) -> bool {
        self.setup.factory.session_exists(session_id).await
    }

    async fn list_sessions(&self, cwd: Option<&Path>) -> Vec<SavedSession> {
        self.setup.factory.list_sessions(cwd).await
    }

    async fn delete_session(&self, session_id: SessionId) -> Result<(), HostError> {
        Ok(self.setup.factory.delete_session(session_id).await?)
    }

    async fn open(&self, open: OpenSession) -> Result<Arc<dyn AcpSession>, OpenError> {
        let built = self
            .setup
            .factory
            .build(
                open.cwd().to_path_buf(),
                open.resume(),
                open.scoped_mcp_servers().clone(),
                Arc::new(open.questions()),
                SessionExtras {
                    tool_observer: open.tool_observer(),
                    system_prompt: editor_prompt(
                        open.system_prompt().cloned(),
                        self.paseo.load(Ordering::Relaxed),
                    ),
                    additional_directories: open.additional_directories().to_vec(),
                },
            )
            .await?;
        Ok(Arc::new(YolopSession::new(built, self.setup.clone())))
    }

    fn config_refresh_interval(&self) -> Option<Duration> {
        Some(SETTINGS_REFRESH)
    }
}

/// The factory plus whether something already waits for its setup page.
pub(super) struct SetupPage {
    pub factory: Arc<dyn RuntimeFactory>,
    /// Several sessions opened with nothing connected share one watcher: the
    /// page writes global settings, and every open session is refreshed.
    watched: AtomicBool,
}

impl SetupPage {
    /// With nothing connected, the protocol gives the client no way to type an
    /// API key. Post the local setup page so the conversation itself carries a
    /// way out. A run with the page turned off serves no URL, so this is a no-op
    /// there.
    pub async fn offer(self: &Arc<Self>, needs_setup: bool, connected: bool, client: ClientHandle) {
        if connected {
            if needs_setup {
                client.say("Your previous provider is unavailable. Choose a connected model in the picker or run `/setup`.");
            }
            return;
        }
        let Some(url) = self.factory.setup_page_url().await else {
            return;
        };
        client.say(format!(
            "[Connect a provider]({url}) to start chatting. You can also use `/login codex` or `/login openrouter`."
        ));
        self.watch(client);
    }

    /// Tell every open session once the page connected a provider.
    pub fn watch(self: &Arc<Self>, client: ClientHandle) {
        if self.watched.swap(true, Ordering::Relaxed) {
            return;
        }
        let setup = self.clone();
        tokio::spawn(async move {
            // The page outlives a turn by design (it waits on a human), so the
            // watcher also drops out when the client leaves. Otherwise it would
            // hold every session open for the page's whole lifetime, and a later
            // `serve` could load the same session from disk underneath it.
            let connected = tokio::select! {
                connected = setup.factory.wait_for_setup_page() => connected,
                _ = client.closed() => false,
            };
            setup.watched.store(false, Ordering::Relaxed);
            if connected {
                client.signed_in(super::SETUP_PAGE_AUTH_METHOD).await;
            }
        });
    }
}

pub(super) fn meta(value: Value) -> Option<Meta> {
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Detect the connecting editor for one ACP `initialize` call.
/// Priority: the client's name, then `_meta` vendor keys, then the
/// `YOLOP_ACP_CLIENT` process env override (tests and manual launches).
fn detect_client_identity(client: &ClientInfo) -> EditorClientIdentity {
    if let Some(name) = &client.name {
        let identity = EditorClientIdentity::new(name, client.version.as_deref());
        if identity.raw_name != EDITOR_CONTEXT_UNKNOWN {
            return identity;
        }
    }
    if let Some(meta) = &client.meta {
        // Vendor-namespaced hints, e.g. `_meta: {"paseo": {"version": "x"}}`
        // or `_meta: {"client": "paseo"}` from proxies that strip client_info.
        for key in ["paseo", "client", "editor"] {
            if let Some(value) = meta.get(key) {
                let (name, version) = match value {
                    Value::String(name) => (name.as_str(), None),
                    Value::Object(map) => (
                        map.get("name").and_then(Value::as_str).unwrap_or(key),
                        map.get("version").and_then(Value::as_str),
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

/// Remove a saved session's directory.
pub(super) async fn delete_saved_session(sessions_dir: &Path, session_id: SessionId) -> Result<()> {
    let dir = crate::runtime::session_log::session_dir_path(sessions_dir, session_id);
    tokio::fs::remove_dir_all(&dir).await?;
    Ok(())
}

/// Saved sessions under `sessions_dir`, newest first, optionally only those
/// whose workspace is `cwd`. Sessions with no recorded workspace are skipped:
/// the protocol requires an absolute `cwd` for each.
pub(super) fn list_saved_sessions(sessions_dir: &Path, cwd: Option<&Path>) -> Vec<SavedSession> {
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut sessions = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let session_id = entry.file_name().to_str()?.parse::<SessionId>().ok()?;
            let dir = entry.path();
            let metadata = crate::runtime::session_log::read_session_workspace_metadata(&dir)
                .ok()
                .flatten()?;
            let workspace = metadata.active_root;
            if !workspace.is_absolute() || cwd.is_some_and(|cwd| cwd != workspace) {
                return None;
            }
            let modified = crate::runtime::saved_sessions::modified(&dir, session_id);
            Some(SavedSession {
                title: metadata.title,
                session_id,
                cwd: workspace,
                updated_at: Some(modified),
            })
        })
        .collect::<Vec<_>>();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    sessions
}

fn editor_prompt(
    client_prompt: Option<ClientSystemPrompt>,
    paseo: bool,
) -> Option<ClientSystemPrompt> {
    if matches!(client_prompt, Some(ClientSystemPrompt::Override(_))) {
        return client_prompt;
    }
    let mut text = String::from(
        "In editor chat, use Markdown tables for comparisons or verification reports when useful. Separate checked results from pending checks. Use fenced mermaid for architecture, flows or state transitions when clearer than prose. Link relevant workspace artifacts with Markdown links. Keep progress concise and explain long waits. Use write_todos for task status. If structured questions are unavailable, ask a concise question in chat with options and wait before dependent work. Never infer consent from a declined form.",
    );
    if paseo {
        text.push_str(" In Paseo, use the connected Paseo MCP tools when asked to coordinate across existing agents or workspaces. Discover targets first, distinguish queued messages from completed work and verify replies. Do not contact other agents without authorization.");
    }
    if let Some(ClientSystemPrompt::Append(client)) = client_prompt {
        text.push_str("\n\n");
        text.push_str(&client);
    }

    Some(ClientSystemPrompt::Append(text))
}
#[test]
fn editor_guidance_respects_the_client_prompt() {
    assert_eq!(
        editor_prompt(Some(ClientSystemPrompt::Override("keep".into())), true),
        Some(ClientSystemPrompt::Override("keep".into()))
    );
    for paseo in [true, false] {
        let Some(ClientSystemPrompt::Append(text)) =
            editor_prompt(Some(ClientSystemPrompt::Append("extra".into())), paseo)
        else {
            panic!()
        };
        assert!(text.contains("mermaid") && text.ends_with("extra"));
        assert_eq!(text.contains("Paseo"), paseo);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn client(info: Option<(&str, &str)>, meta: Option<Meta>) -> ClientInfo {
        let mut client = ClientInfo::default();
        client.name = info.map(|(name, _)| name.to_string());
        client.version = info.map(|(_, version)| version.to_string());
        client.meta = meta;
        client
    }

    #[test]
    fn detect_client_identity_prefers_client_info() {
        let paseo = client(Some(("Paseo", "dev")), None);
        let identity = detect_client_identity(&paseo);
        assert!(identity.is_paseo);
        assert_eq!(identity.context_value(), "paseo/dev");

        let identity = detect_client_identity(&client(Some(("Zed", "1.0")), None));
        assert!(!identity.is_paseo);
        assert_eq!(identity.context_value(), "zed/1.0");
    }

    #[test]
    fn detect_client_identity_falls_back_to_meta() {
        let mut meta = Meta::new();
        meta.insert("paseo".to_string(), serde_json::json!({"version": "9.9"}));
        let identity = detect_client_identity(&client(None, Some(meta)));
        assert!(identity.is_paseo);
        assert_eq!(identity.context_value(), "paseo/9.9");

        let mut meta = Meta::new();
        meta.insert(
            "client".to_string(),
            serde_json::Value::String("zed".to_string()),
        );
        let identity = detect_client_identity(&client(None, Some(meta)));
        assert!(!identity.is_paseo);
        assert_eq!(identity.context_value(), "zed");

        // client_info wins over meta.
        let mut meta = Meta::new();
        meta.insert("paseo".to_string(), serde_json::json!({"version": "9.9"}));
        let identity = detect_client_identity(&client(Some(("Zed", "1.0")), Some(meta)));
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
            detect_client_identity(&ClientInfo::default()).context_value(),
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
            detect_client_identity(&ClientInfo::default()),
            EditorClientIdentity::unknown()
        );
    }
}
