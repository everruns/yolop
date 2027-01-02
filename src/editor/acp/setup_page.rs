//! Loopback setup page, on by default; off per run (`--no-acp-setup-page`) or
//! per user (`acp_setup_page = false`).
//!
//! ACP has no secure way for an agent to ask for free text, let alone a secret:
//! the client owns every input surface, and the only agent-initiated ask is
//! `session/request_permission`, which is a fixed list of options. Providers
//! that need an API key, a base URL, or a custom model spec therefore have no
//! in-conversation path over ACP (see `knowledge/specs/acp.md`).
//!
//! What ACP *does* have is agent-handled authentication: `authenticate` hands
//! control to the agent, which is free to run any out-of-band flow. This module
//! is that flow, generalised past OAuth. It binds a loopback listener, serves a
//! small form, and the browser becomes the input surface the protocol lacks.
//! The secret travels over `127.0.0.1` into the settings store, never through
//! the ACP transcript or the session log.
//!
//! Same trust boundary as the OAuth callback listeners in `crate::auth`: bound
//! to loopback only, guarded by an unguessable one-page token, `Host` checked
//! so a hostile page cannot drive it by DNS rebinding, and torn down when
//! settings are closed or after [`PAGE_LIFETIME`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::auth::oauth_flow::open_browser;
use crate::capabilities::model_discovery::provider_is_usable;
use crate::config::SettingsStore;
use crate::runtime::SETUP_PROVIDERS;
use crate::web::html_escape;

mod login;
mod preferences;
mod view;

#[derive(Default)]
struct PageState {
    login: Option<login::Login>,
    selected: Option<String>,
}

fn setup_token() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    // Linkifiers can strip a trailing '-' or '_'. 33 base62 characters
    // retain at least the original 192 bits without punctuation.
    Alphanumeric.sample_string(&mut rand::rng(), 33)
}

/// The only path the page answers on; everything else is a 404.
const PAGE_PATH: &str = "/setup";
/// How long an unused page stays open before the listener is dropped.
const PAGE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Keep one idle peer from monopolizing the serial loopback request handler.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
/// Cap on a single request. The form is a handful of short fields; anything
/// larger is a client bug or an attempt to grow the process, not a submission.
const MAX_REQUEST_BYTES: usize = 32 * 1024;

/// Owns the process's current setup page, if any.
///
/// One page is shared by every ACP session: the settings it writes are global,
/// so a second listener would only add a second port to guard.
pub(crate) struct SetupPageService {
    settings: Arc<SettingsStore>,
    live: Mutex<Option<LivePage>>,
}

#[derive(Clone)]
enum PageEvent {
    Open,
    Saved(String),
    Closed(std::result::Result<String, String>),
}

struct LivePage {
    url: String,
    outcome: watch::Receiver<PageEvent>,
    task: JoinHandle<()>,
}

impl SetupPageService {
    pub(crate) fn new(settings: Arc<SettingsStore>) -> Self {
        Self {
            settings,
            live: Mutex::new(None),
        }
    }

    /// URL of the live page, starting one if the last has finished. Callers
    /// hand this to the user; nothing happens until it is opened.
    pub(crate) async fn url(&self) -> Result<String> {
        let mut live = self.live.lock().await;
        if let Some(existing) = live.as_mut()
            && !existing.task.is_finished()
        {
            existing.outcome.borrow_and_update();
            return Ok(existing.url.clone());
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind the yolop setup page")?;
        let port = listener
            .local_addr()
            .context("resolve the yolop setup page port")?
            .port();
        let token = setup_token();
        let url = format!("http://127.0.0.1:{port}{PAGE_PATH}?t={token}");

        let (tx, rx) = watch::channel(PageEvent::Open);
        let settings = self.settings.clone();
        let task = tokio::spawn(async move {
            let served =
                tokio::time::timeout(PAGE_LIFETIME, serve(listener, token, settings, &tx)).await;
            let outcome = match served {
                Ok(Ok(summary)) => Ok(summary),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err("the setup page timed out".to_string()),
            };
            let _ = tx.send(PageEvent::Closed(outcome));
        });

        *live = Some(LivePage {
            url: url.clone(),
            outcome: rx,
            task,
        });
        Ok(url)
    }

    /// Resolve once the live page saves a provider, fails, or times out.
    /// Errors when no page is running.
    pub(crate) async fn wait(&self) -> Result<String> {
        self.wait_event(false).await
    }

    /// The standalone CLI owns the process and must keep serving after a save.
    pub(crate) async fn wait_closed(&self) -> Result<String> {
        self.wait_event(true).await
    }

    async fn wait_event(&self, closing: bool) -> Result<String> {
        let mut outcome = self
            .live
            .lock()
            .await
            .as_ref()
            .map(|page| page.outcome.clone())
            .ok_or_else(|| anyhow!("no setup page is running"))?;
        loop {
            outcome
                .changed()
                .await
                .map_err(|_| anyhow!("the setup page stopped without a result"))?;
            match outcome.borrow_and_update().clone() {
                PageEvent::Saved(summary) if !closing => return Ok(summary),
                PageEvent::Closed(result) => return result.map_err(|message| anyhow!(message)),
                _ => {}
            }
        }
    }

    /// The `authenticate` path: open the page and block until it is submitted,
    /// so the ACP client's own "authenticating" state tracks the real flow.
    pub(crate) async fn run_to_completion(&self) -> Result<String> {
        let url = self.url().await?;
        if let Err(err) = open_browser(&url) {
            // Headless hosts and remote clients cannot open a browser here; the
            // URL was already handed to the caller, so this is not fatal.
            tracing::debug!(%err, "acp: could not open the setup page automatically");
        }
        self.wait().await
    }
}

async fn serve(
    listener: TcpListener,
    token: String,
    settings: Arc<SettingsStore>,
    events: &watch::Sender<PageEvent>,
) -> Result<String> {
    let mut state = PageState::default();
    loop {
        let (mut socket, _) = listener
            .accept()
            .await
            .context("accept a yolop setup page request")?;
        match handle_connection(&mut socket, &token, &settings, &mut state, events).await {
            Ok(Some(summary)) => return Ok(summary),
            // A rejected or re-rendered request leaves the page open.
            Ok(None) => continue,
            Err(err) => {
                tracing::debug!(%err, "acp: setup page request failed");
                continue;
            }
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    host: Option<String>,
    body: String,
}

/// Only Done closes the listener. Provider saves notify clients independently.
async fn handle_connection(
    socket: &mut TcpStream,
    token: &str,
    settings: &Arc<SettingsStore>,
    state: &mut PageState,
    events: &watch::Sender<PageEvent>,
) -> Result<Option<String>> {
    let request = tokio::time::timeout(CONNECTION_TIMEOUT, read_request(socket)).await??;

    // A hostile page can make a browser POST to a known loopback port, but it
    // cannot read the token or forge the Host header, so both are checked.
    if !host_is_loopback(request.host.as_deref()) {
        write_page(
            socket,
            "403 Forbidden",
            &denied_page("unexpected Host header"),
        )
        .await?;
        return Ok(None);
    }
    if request.path != PAGE_PATH {
        write_page(socket, "404 Not Found", &denied_page("no such page")).await?;
        return Ok(None);
    }
    if request.query.get("t").map(String::as_str) != Some(token) {
        write_page(socket, "403 Forbidden", &denied_page("invalid setup link")).await?;
        return Ok(None);
    }

    let snapshot = settings.snapshot();
    let layout = request
        .query
        .get("view")
        .map(String::as_str)
        .unwrap_or("auto");
    let selected = request.query.get("provider").map(String::as_str);
    let failed = settings.last_failed_model.lock().unwrap().clone();
    let render = |view, provider, notice| {
        view::page(
            &settings.snapshot(),
            token,
            view,
            provider,
            notice,
            failed.as_ref(),
            settings.active_profile_name().as_deref(),
        )
    };
    match request.method.as_str() {
        "GET" => {
            let page = if let Some(id) = request.query.get("login") {
                login::status(&mut state.login, id, token, &snapshot, None)
            } else {
                render(layout, selected, None)
            };
            write_page(socket, "200 OK", &page).await?;
            Ok(None)
        }
        "POST" => {
            let form = parse_form(&request.body);
            let provider = form.get("provider").map(String::as_str).unwrap_or_default();
            let operation = form.get("operation").map(String::as_str).unwrap_or("save");
            let mut auth = None;
            let manage = form.contains_key("manage");
            let select = !manage || form.contains_key("default");
            match operation {
                "preferences" | "restore" => {
                    let result = preferences::save(settings, layout, &form);
                    let dest = if result.is_ok() { "manage" } else { layout };
                    let page = render(dest, None, Some(result));
                    write_page(socket, "200 OK", &page).await?;
                    return Ok(None);
                }
                "done" => {
                    let summary = state
                        .selected
                        .take()
                        .filter(|p| {
                            snapshot.default_provider.as_ref() == Some(p)
                                && provider_is_usable(&snapshot, p)
                        })
                        .unwrap_or_default();
                    write_page(socket, "200 OK", &view::closed()).await?;
                    return Ok(Some(if summary.is_empty() {
                        "Setup closed".to_string()
                    } else {
                        format!("setup: provider={summary}")
                    }));
                }
                "oauth" | "device"
                    if provider == "codex"
                        || (operation == "oauth" && provider == "openrouter") =>
                {
                    let login = login::Login::start(
                        provider,
                        settings.clone(),
                        manage,
                        operation == "device",
                    );
                    let page = login.waiting(token);
                    state.login = Some(login);
                    write_page(socket, "200 OK", &page).await?;
                    return Ok(None);
                }
                "cancel" | "confirm" => {
                    let id = form.get("login").map(String::as_str).unwrap_or_default();
                    if let Some(login) = state
                        .login
                        .as_mut()
                        .filter(|l| l.matches(id, provider, manage))
                    {
                        if operation == "cancel" {
                            state.login = None;
                            write_page(socket, "200 OK", &render("auto", None, None)).await?;
                            return Ok(None);
                        }
                        auth = login.credential();
                    }
                    if auth.is_none() {
                        write_page(
                            socket,
                            "200 OK",
                            &render(
                                "auto",
                                None,
                                Some(Err("Sign-in expired. Start again.".into())),
                            ),
                        )
                        .await?;
                        return Ok(None);
                    }
                }
                "save" => {}
                _ => {
                    if operation == "logout" {
                        state.login = None;
                    }
                    let result = if operation == "logout" {
                        crate::capabilities::setup_cli::SetupCliCapability::logout(
                            settings, provider,
                        )
                        .await
                    } else {
                        let target = form
                            .get("target")
                            .map(String::as_str)
                            .unwrap_or_default()
                            .trim();
                        let source = form
                            .get("source")
                            .map(String::as_str)
                            .filter(|p| SETUP_PROVIDERS.contains(p) && *p != "local");
                        let reference;
                        let target = if operation == "add"
                            && let Some(provider) = source
                            && !target.is_empty()
                        {
                            reference = format!("{provider}/{target}");
                            &reference
                        } else {
                            target
                        };
                        let choice =
                            crate::runtime::ProviderChoice::from_env_or_settings(&snapshot);
                        let menu = crate::capabilities::model_list::ModelListCapability::new(
                            settings.clone(),
                            None,
                        );
                        if operation == "search" && !target.is_empty() {
                            use crate::capabilities::model_list::ModelListAction;
                            let action = ModelListAction::Search {
                                query: target.to_string(),
                                provider: source.map(str::to_owned),
                            };
                            let response = menu.execute_action(&action).await;
                            let results = match &response {
                                everruns_core::ToolExecutionResult::Success(data) => Ok(data),
                                _ => Err(
                                    "Couldn’t load this catalog. Check the connection or use Add exact ID.",
                                ),
                            };
                            let page =
                                view::catalog(&snapshot, token, source, target, Some(results));
                            write_page(socket, "200 OK", &page).await?;
                            return Ok(None);
                        }
                        match operation {
                            "add" | "remove" | "move" | "test" if !target.is_empty() => menu
                                .manage(&format!("{operation} {target}"), &choice)
                                .await
                                .map(|text| match operation {
                                    "add" => "Model added to favorites.".into(),
                                    "remove" => "Model removed from favorites.".into(),
                                    "move" => "Model moved.".into(),
                                    _ => text,
                                }),
                            _ => Err("Enter a model reference or search query.".into()),
                        }
                    };
                    let view = if operation == "logout" {
                        "auto"
                    } else {
                        "models"
                    };
                    let page = render(view, None, Some(result));
                    write_page(socket, "200 OK", &page).await?;
                    return Ok(None);
                }
            }
            let result = apply_setup_with(settings, &form, provider_is_usable, auth).await;
            let page = match result {
                Ok(summary) => {
                    state.login = None;
                    if select {
                        state.selected = Some(provider.into());
                        *settings.last_failed_model.lock().unwrap() = None;
                        let _ = events.send(PageEvent::Saved(summary));
                    }
                    let message = if !manage {
                        "Connection saved. You can start a conversation now or keep editing settings."
                    } else if select {
                        "Default updated. Select the model in /model to switch an existing conversation."
                    } else {
                        "Connection saved. Default provider unchanged."
                    };
                    view::page(
                        &settings.snapshot(),
                        token,
                        "manage",
                        None,
                        Some(Ok(message.into())),
                        if select { None } else { failed.as_ref() },
                        settings.active_profile_name().as_deref(),
                    )
                }
                Err(message) if operation == "confirm" => login::status(
                    &mut state.login,
                    &form["login"],
                    token,
                    &snapshot,
                    Some(message),
                ),
                Err(message) => render(
                    if manage { "edit" } else { "connect" },
                    Some(provider),
                    Some(Err(message)),
                ),
            };
            write_page(socket, "200 OK", &page).await?;
            Ok(None)
        }
        _ => {
            write_page(
                socket,
                "405 Method Not Allowed",
                &denied_page("unsupported method"),
            )
            .await?;
            Ok(None)
        }
    }
}

/// Persist one submission. The returned summary is safe to echo over ACP: it
/// names the provider and model, never the credential.
#[cfg(test)]
async fn apply_setup(
    settings: &Arc<SettingsStore>,
    form: &HashMap<String, String>,
) -> std::result::Result<String, String> {
    apply_setup_with(settings, form, provider_is_usable, None).await
}

/// The body of [`apply_setup`], parameterised on the connectivity predicate so
/// tests can judge it without depending on which provider keys happen to be in
/// the process environment.
async fn apply_setup_with(
    settings: &Arc<SettingsStore>,
    form: &HashMap<String, String>,
    is_usable: impl Fn(&crate::config::Settings, &str) -> bool,
    auth: Option<&login::Credential>,
) -> std::result::Result<String, String> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let provider = field("provider");
    if !SETUP_PROVIDERS.contains(&provider) {
        return Err(format!("unknown provider `{provider}`"));
    }
    let token = match auth {
        Some(login::Credential::OpenRouter(key)) => key.as_str(),
        _ => field("token"),
    };
    let codex = match auth {
        Some(login::Credential::ChatGpt(auth)) => Some(auth.as_ref().clone()),
        _ => None,
    };
    let base_url = field("base_url");
    let model = field("model");

    let mut candidate = settings.snapshot();
    if let Some(auth) = &codex {
        candidate.codex_auth = Some(auth.clone());
    }
    if !base_url.is_empty() {
        let parsed = Url::parse(base_url).map_err(|err| format!("base URL is not a URL: {err}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("base URL must be http or https".to_string());
        }
        if provider != "custom"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.host().is_none()
        {
            return Err("Use a custom endpoint URL without embedded credentials.".into());
        }
        if candidate.base_url_for(provider) != Some(base_url) {
            if ["CUSTOM_API_KEY", "CUSTOM_BASE_URL"]
                .iter()
                .any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
            {
                return Err("Unset CUSTOM_API_KEY and CUSTOM_BASE_URL and restart Yolop before changing endpoints.".into());
            }
            if token.is_empty() && candidate.has_token(provider) {
                return Err("Enter the key for the new endpoint, or log out first.".into());
            }
        }
        candidate.base_urls.insert(provider.into(), base_url.into());
    }
    if !token.is_empty() {
        if provider == "codex" {
            return Err("Use /login codex for ChatGPT sign-in.".into());
        }
        candidate.tokens.insert(provider.into(), token.into());
    }
    if !is_usable(&candidate, provider) {
        return Err(missing_credential_message(provider));
    }
    if !model.is_empty() {
        let choice = crate::runtime::ProviderChoice::default_for_provider_name(provider)
            .and_then(|choice| choice.resolve_model_spec(model))
            .map_err(|e| e.to_string())?;
        crate::capabilities::model_discovery::validate_selection(&choice, &candidate, settings)
            .await
            .map_err(|err| err.to_string())?;
    }
    settings
        .save_provider_form(
            provider,
            token,
            base_url,
            model,
            !form.contains_key("manage") || form.contains_key("default"),
            codex,
        )
        .map_err(|err| format!("Could not save provider: {err}"))?;

    let model_note = if model.is_empty() {
        String::new()
    } else {
        format!(" model={model}")
    };
    Ok(format!("setup: provider={provider}{model_note}"))
}

fn missing_credential_message(provider: &str) -> String {
    match provider {
        "custom" | "ollama" => {
            format!("`{provider}` still needs a base URL (and a key if the endpoint requires one)")
        }
        "codex" => "`codex` needs a ChatGPT sign-in; use the Sign in with ChatGPT method instead"
            .to_string(),
        "local" => {
            "`local` needs the in-process engine compiled in and its weights downloaded".to_string()
        }
        _ => format!("`{provider}` still has no API key"),
    }
}

fn provider_label(provider: &str) -> &'static str {
    match provider {
        "openai" => "OpenAI",
        "codex" => "ChatGPT / Codex",
        "anthropic" => "Anthropic",
        "meta" => "Meta",
        "google" => "Google Gemini",
        "openrouter" => "OpenRouter",
        "mistral" => "Mistral AI",
        "fireworks" => "Fireworks AI",
        "vercel" => "Vercel AI Gateway",
        "cloudflare" => "Cloudflare Workers AI",
        "mai" => "Microsoft MAI",
        "ollama" => "Ollama",
        "local" => "Local (in-process)",
        "custom" => "Custom endpoint",
        _ => "Provider",
    }
}

fn host_is_loopback(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host.trim();
    // Strip the port; IPv6 literals keep their brackets.
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    matches!(name, "127.0.0.1" | "localhost" | "[::1]" | "::1")
}

fn parse_form(body: &str) -> HashMap<String, String> {
    // `Url` already owns percent- and `+`-decoding for query strings, which is
    // the same grammar as an urlencoded form body.
    match Url::parse(&format!("http://127.0.0.1/?{body}")) {
        Ok(url) => url.query_pairs().into_owned().collect(),
        Err(_) => HashMap::new(),
    }
}

async fn read_request(socket: &mut TcpStream) -> Result<HttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(end) = find_header_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_REQUEST_BYTES {
            return Err(anyhow!("setup page request headers were too large"));
        }
        let read = socket
            .read(&mut chunk)
            .await
            .context("read a setup page request")?;
        if read == 0 {
            return Err(anyhow!("setup page request ended before its headers"));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    let mut host = None;
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("host") {
            host = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().unwrap_or(0);
        }
    }
    if content_length > MAX_REQUEST_BYTES {
        return Err(anyhow!("setup page request body was too large"));
    }

    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let read = socket
            .read(&mut chunk)
            .await
            .context("read a setup page request body")?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .context("parse a setup page request target")?;
    Ok(HttpRequest {
        method,
        path: parsed.path().to_string(),
        query: parsed.query_pairs().into_owned().collect(),
        host,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
        .or_else(|| {
            buffer
                .windows(2)
                .position(|window| window == b"\n\n")
                .map(|at| at + 2)
        })
}

async fn write_page(socket: &mut TcpStream, status: &str, body: &str) -> Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::time::timeout(CONNECTION_TIMEOUT, socket.write_all(response.as_bytes()))
        .await?
        .context("write a setup page response")
}

fn denied_page(reason: &str) -> String {
    view::shell(
        "",
        &format!(
            "<h1>Can’t open setup</h1><p>{}</p><div class='notice'>Run /setup ui in Yolop for a new link.</div>",
            html_escape(reason)
        ),
        true,
        "",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SettingsStore;

    fn store() -> (tempfile::TempDir, Arc<SettingsStore>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SettingsStore::open(dir.path().join("settings.toml")));
        (dir, store)
    }

    #[tokio::test]
    async fn oauth_credentials_only_change_the_default_when_requested() {
        let (_dir, store) = store();
        store
            .set_default_provider(Some("anthropic".into()))
            .unwrap();
        let mut form = HashMap::from([
            ("manage".into(), "1".into()),
            ("provider".into(), "openrouter".into()),
        ]);
        let key = login::Credential::OpenRouter("sample-router-secret".into());
        let summary = apply_setup_with(&store, &form, provider_is_usable, Some(&key))
            .await
            .unwrap();
        assert!(!summary.contains("sample-router-secret"));
        assert_eq!(
            store.snapshot().token_for("openrouter"),
            Some("sample-router-secret")
        );
        assert_eq!(
            store.snapshot().default_provider.as_deref(),
            Some("anthropic")
        );
        form.insert("default".into(), "1".into());
        form.insert("provider".into(), "codex".into());
        let auth = login::Credential::ChatGpt(Box::new(
            crate::auth::codex::auth_from_access_token("sample-secret".into()),
        ));
        apply_setup_with(&store, &form, provider_is_usable, Some(&auth))
            .await
            .unwrap();
        let saved = store.snapshot();
        assert!(saved.has_codex_auth());
        assert_eq!(saved.default_provider.as_deref(), Some("codex"));
        let page = view::page(
            &saved,
            "test",
            "auto",
            None,
            None,
            Some(&("openrouter".into(), "<missing>".into())),
            None,
        );
        assert!(page.contains("Choose replacement") && page.contains("&lt;missing&gt;"));
        assert!(!page.contains("sample-secret") && !page.contains("sample-router-secret"));
    }

    #[test]
    fn setup_links_use_only_letters_and_digits() {
        for _ in 0..128 {
            let token = setup_token();
            assert_eq!(token.len(), 33);
            assert!(token.bytes().all(|c| c.is_ascii_alphanumeric()));
        }
    }

    #[test]
    fn form_lists_every_supported_provider_and_never_echoes_a_key() {
        let (_dir, store) = store();
        store
            .set_token("openai".to_string(), "sk-secret-value".to_string())
            .expect("save token");
        let page = view::page(
            &store.snapshot(),
            "page-token",
            "add",
            None,
            None,
            None,
            None,
        );
        assert!(!page.contains("llmsim"));
        for &provider in SETUP_PROVIDERS {
            if provider == "local" {
                continue;
            }
            assert!(
                page.contains(&format!("provider={provider}&amp;")),
                "provider {provider} missing from the form"
            );
            assert_ne!(
                provider_label(provider),
                "Provider",
                "provider {provider} has no label"
            );
        }
        assert!(page.contains("OpenAI"));
        assert!(!page.contains("sk-secret-value"));
    }

    #[tokio::test]
    async fn apply_setup_saves_a_key_and_selects_the_provider() {
        let (_dir, store) = store();
        let form = HashMap::from([
            ("provider".to_string(), "anthropic".to_string()),
            ("token".to_string(), "sk-ant-test".to_string()),
            ("model".to_string(), "claude-test".to_string()),
        ]);
        store.mock_catalog("anthropic", &["claude-test"]);
        let summary = apply_setup_with(&store, &form, |_, _| true, None)
            .await
            .expect("setup applies");
        assert_eq!(summary, "setup: provider=anthropic model=claude-test");
        assert!(!summary.contains("sk-ant-test"));
        let settings = store.snapshot();
        assert_eq!(settings.token_for("anthropic"), Some("sk-ant-test"));
        assert_eq!(settings.model_for("anthropic"), Some("claude-test"));
    }

    #[tokio::test]
    async fn rejected_model_does_not_replace_credentials_or_default() {
        let (_dir, store) = store();
        store.mock_catalog("anthropic", &["valid"]);
        store
            .set_token("anthropic".into(), "previous".into())
            .unwrap();
        let form = HashMap::from([
            ("provider".into(), "anthropic".into()),
            ("token".into(), "replacement".into()),
            ("model".into(), "missing".into()),
        ]);
        assert!(
            apply_setup(&store, &form)
                .await
                .unwrap_err()
                .contains("not available")
        );
        let disk = SettingsStore::open(store.path().into()).snapshot();
        assert_eq!(disk.token_for("anthropic"), Some("previous"));
        assert_eq!(disk.default_provider, None);
        assert_eq!(disk.model_for("anthropic"), None);
    }

    #[tokio::test]
    async fn changing_endpoint_cannot_forward_an_existing_key() {
        let (_dir, store) = store();
        store.set_token("custom".into(), "previous".into()).unwrap();
        let form = HashMap::from([
            ("provider".into(), "custom".into()),
            ("base_url".into(), "https://other.example/v1".into()),
        ]);
        assert!(apply_setup(&store, &form).await.is_err());
        assert_eq!(store.snapshot().base_url_for("custom"), None);
    }

    #[tokio::test]
    async fn apply_setup_rejects_an_unknown_provider() {
        let (_dir, store) = store();
        let form = HashMap::from([("provider".to_string(), "not-a-provider".to_string())]);
        assert_eq!(
            apply_setup_with(&store, &form, |_, _| true, None)
                .await
                .unwrap_err(),
            "unknown provider `not-a-provider`"
        );
    }

    #[tokio::test]
    async fn apply_setup_reports_a_provider_that_is_still_unconnected() {
        let (_dir, store) = store();
        let form = HashMap::from([
            ("provider".to_string(), "anthropic".to_string()),
            ("model".into(), "invalid".into()),
        ]);
        let error = apply_setup_with(&store, &form, |_, _| false, None)
            .await
            .unwrap_err();
        assert!(error.contains("still has no API key"), "got: {error}");
        assert_eq!(store.snapshot().default_provider, None);
        assert!(store.snapshot().model_for("anthropic").is_none());
    }

    #[tokio::test]
    async fn apply_setup_rejects_a_base_url_that_is_not_http() {
        let (_dir, store) = store();
        let form = HashMap::from([
            ("provider".to_string(), "custom".to_string()),
            ("base_url".to_string(), "file:///etc/passwd".to_string()),
        ]);
        assert_eq!(
            apply_setup_with(&store, &form, |_, _| true, None)
                .await
                .unwrap_err(),
            "base URL must be http or https"
        );
    }

    #[test]
    fn host_header_must_be_loopback() {
        assert!(host_is_loopback(Some("127.0.0.1:8123")));
        assert!(host_is_loopback(Some("localhost:8123")));
        assert!(host_is_loopback(Some("[::1]:8123")));
        assert!(!host_is_loopback(Some("evil.example.com:8123")));
        assert!(!host_is_loopback(None));
    }

    #[test]
    fn form_bodies_decode_percent_and_plus_escapes() {
        let form = parse_form("provider=custom&token=a%2Bb%20c&base_url=http%3A%2F%2Fx%2Fv1");
        assert_eq!(form.get("token").map(String::as_str), Some("a+b c"));
        assert_eq!(
            form.get("base_url").map(String::as_str),
            Some("http://x/v1")
        );
    }

    /// End to end over a real socket: the token gates the page, and a submitted
    /// form both persists the key and ends the page's life.

    #[tokio::test]
    async fn web_menu_search_move_logout_and_close_do_not_select_a_provider() {
        let (_dir, store) = store();
        store
            .set_token("openrouter".into(), "fixture-key".into())
            .unwrap();
        store.mock_catalog("openrouter", &["vendor/fixture"]);
        let service = SetupPageService::new(store.clone());
        let url = service.url().await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for (operation, target, expected) in [
            ("search", "fixture", "vendor/fixture"),
            ("add", "openrouter/vendor/fixture", "added"),
            ("move", "openrouter/vendor/fixture 1", "moved"),
            ("remove", "openrouter/vendor/fixture", "removed"),
            ("add", "", "Enter a model reference"),
            ("logout", "", "logged out"),
            ("done", "", "Setup closed"),
        ] {
            let body = client
                .post(&url)
                .form(&[
                    ("operation", operation),
                    ("target", target),
                    (
                        "source",
                        if operation == "search" {
                            "openrouter"
                        } else {
                            ""
                        },
                    ),
                    ("provider", "openrouter"),
                ])
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(
                body.contains(expected),
                "{operation} did not show {expected}"
            );
            assert!(!body.contains("fixture-key"));
            if operation == "move" {
                assert_eq!(store.snapshot().model_list()[0].model, "vendor/fixture");
            }
        }
        assert_eq!(service.wait().await.unwrap(), "Setup closed");
        let saved = store.snapshot();
        assert!(!saved.has_token("openrouter"));
        assert!(saved.default_provider.is_none());
        assert!(
            !saved
                .model_list()
                .iter()
                .any(|m| m.model == "vendor/fixture")
        );
    }

    #[tokio::test]
    async fn page_gates_on_the_token_and_saves_a_submission() {
        let (_dir, store) = store();
        let service = SetupPageService::new(store.clone());
        let url = service.url().await.expect("start the page");
        let base = url.split(PAGE_PATH).next().expect("base").to_string();
        let token = url.split("t=").nth(1).expect("token").to_string();
        assert!(token.bytes().all(|c| c.is_ascii_alphanumeric()));
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");

        let denied = client
            .get(format!("{base}{PAGE_PATH}?t=wrong"))
            .send()
            .await
            .expect("send");
        assert_eq!(denied.status(), 403);

        let form = client
            .get(format!("{base}{PAGE_PATH}?t={token}"))
            .send()
            .await
            .expect("send");
        assert_eq!(form.status(), 200);
        let html = form.text().await.expect("body");
        assert!(html.contains("How do you want to connect?") || html.contains("<h1>Settings</h1>"));

        let edited = client
            .post(&url)
            .form(&[
                ("operation", "add"),
                ("target", "openrouter/vendor/test:free"),
            ])
            .send()
            .await
            .unwrap();
        assert!(
            edited
                .text()
                .await
                .unwrap()
                .contains("openrouter/vendor/test:free")
        );
        assert!(
            store
                .snapshot()
                .model_list()
                .iter()
                .any(|m| m.model == "vendor/test:free")
        );
        let saved = client
            .post(format!("{base}{PAGE_PATH}?t={token}"))
            .form(&[("provider", "openai"), ("token", "sk-page-test")])
            .send()
            .await
            .expect("send");
        assert_eq!(saved.status(), 200);
        assert!(saved.text().await.unwrap().contains("<h1>Settings</h1>"));
        assert_eq!(client.get(&url).send().await.unwrap().status(), 200);

        assert_eq!(
            service.wait().await.expect("outcome"),
            "setup: provider=openai"
        );
        assert_eq!(store.snapshot().token_for("openai"), Some("sk-page-test"));
    }

    #[tokio::test]
    async fn idle_peer_does_not_block_a_valid_setup_request() {
        let (_dir, store) = store();
        let service = SetupPageService::new(store);
        let url = service.url().await.expect("start the page");
        let address = url
            .strip_prefix("http://")
            .and_then(|rest| rest.split('/').next())
            .expect("listener address");

        let mut idle = TcpStream::connect(address)
            .await
            .expect("connect idle peer");
        idle.write_all(b"G").await.expect("start partial request");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let response = tokio::time::timeout(
            CONNECTION_TIMEOUT + Duration::from_secs(1),
            client.get(url).send(),
        )
        .await
        .expect("valid request was blocked by idle peer")
        .expect("send valid request");

        assert_eq!(response.status(), 200);
    }

    async fn post(url: &str, form: &[(&str, &str)]) -> String {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .form(form)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    }

    /// One request against a page whose state the test owns.
    async fn exchange(
        store: &Arc<SettingsStore>,
        state: &mut PageState,
        request: &str,
    ) -> (Option<String>, String) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        client.write_all(request.as_bytes()).await.unwrap();
        let (events, _rx) = watch::channel(PageEvent::Open);
        let closed = handle_connection(&mut socket, "tok", store, state, &events)
            .await
            .unwrap();
        drop(socket);
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        (closed, response)
    }

    fn form_request(body: &str) -> String {
        format!(
            "POST /setup?t=tok HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn a_finished_sign_in_is_saved_only_when_confirmed() {
        let (_dir, store) = store();
        let (login, _code, id) = login::Login::scripted("openrouter", false, async {
            Ok(login::Credential::OpenRouter("sample-router-secret".into()))
        });
        let mut state = PageState {
            login: Some(login),
            ..Default::default()
        };
        let body = format!("operation=confirm&provider=openrouter&login={id}");
        let get = format!("GET /setup?t=tok&login={id} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !exchange(&store, &mut state, &get)
                .await
                .1
                .contains("Save OpenRouter connection")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the sign-in finishes");
        assert!(!store.snapshot().has_token("openrouter"));

        // A rejected model keeps the sign-in, so the user need not repeat it.
        let (_, page) = exchange(
            &store,
            &mut state,
            &form_request(&format!("{body}&model=+bad+model+spec+")),
        )
        .await;
        assert!(page.contains(r#"role="alert""#), "{page}");
        assert!(page.contains("Save OpenRouter connection"));
        assert!(!store.snapshot().has_token("openrouter"));

        let (closed, page) = exchange(&store, &mut state, &form_request(&body)).await;
        assert!(closed.is_none());
        assert!(page.contains("Connection saved") && !page.contains("sample-router-secret"));
        assert_eq!(
            store.snapshot().token_for("openrouter"),
            Some("sample-router-secret")
        );
        assert!(state.login.is_none());

        let (_, page) = exchange(&store, &mut state, &form_request(&body)).await;
        assert!(page.contains("Sign-in expired. Start again."));
        let (closed, _) = exchange(&store, &mut state, &form_request("operation=done")).await;
        assert_eq!(closed.as_deref(), Some("setup: provider=openrouter"));
    }

    #[tokio::test]
    async fn a_cancelled_sign_in_saves_nothing() {
        let (_dir, store) = store();
        // An invalid client ID fails before any request leaves the machine.
        store
            .set_chatgpt_client_id(Some("not a client id".into()))
            .unwrap();
        let mut state = PageState::default();
        let (_, page) = exchange(
            &store,
            &mut state,
            &form_request("operation=device&provider=codex"),
        )
        .await;
        assert!(page.contains("Waiting for ChatGPT / Codex"));
        let id = page
            .split(r#"name="login" value=""#)
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("login id")
            .to_string();
        exchange(
            &store,
            &mut state,
            &form_request(&format!("operation=cancel&provider=codex&login={id}")),
        )
        .await;
        assert!(state.login.is_none());
        assert!(!store.snapshot().has_codex_auth());
    }

    #[tokio::test]
    async fn managing_a_provider_keeps_the_default_and_bad_input_returns_to_the_form() {
        let (_dir, store) = store();
        store
            .set_token("openrouter".into(), "first".into())
            .unwrap();
        store
            .set_default_provider(Some("openrouter".into()))
            .unwrap();
        let service = SetupPageService::new(store.clone());
        let url = service.url().await.unwrap();
        let page = post(
            &url,
            &[
                ("manage", "1"),
                ("provider", "anthropic"),
                ("token", "key-a"),
            ],
        )
        .await;
        assert!(page.contains("Default provider unchanged"));
        assert_eq!(
            store.snapshot().default_provider.as_deref(),
            Some("openrouter")
        );
        let page = post(
            &url,
            &[
                ("manage", "1"),
                ("default", "1"),
                ("provider", "anthropic"),
                ("token", ""),
            ],
        )
        .await;
        assert!(page.contains("Default updated"));
        assert_eq!(
            store.snapshot().default_provider.as_deref(),
            Some("anthropic")
        );

        for (endpoint, expected) in [
            (
                "http://user:pw@localhost/v1",
                "without embedded credentials",
            ),
            ("nonsense", "base URL is not a URL"),
        ] {
            let page = post(&url, &[("provider", "custom"), ("base_url", endpoint)]).await;
            assert!(page.contains(expected), "{endpoint}");
            assert!(page.contains(r#"name="base_url""#), "{endpoint}");
        }
        let page = post(&url, &[("provider", "codex"), ("token", "pasted")]).await;
        assert!(page.contains("Use /login codex for ChatGPT sign-in."));

        // Preferences share the page; a stale revision is refused in place.
        let prefs = url.replace("/setup?", "/setup?view=app&");
        let page = post(&prefs, &[("operation", "restore"), ("revision", "0")]).await;
        assert!(page.contains("Settings changed elsewhere") && page.contains("Terminal theme"));

        post(&url, &[("operation", "done")]).await;
        assert_eq!(
            service.wait_closed().await.unwrap(),
            "setup: provider=anthropic",
            "the standalone command waits past the saves"
        );
    }

    #[tokio::test]
    async fn foreign_hosts_other_paths_and_methods_are_refused() {
        let (_dir, store) = store();
        let mut state = PageState::default();
        for (request, status) in [
            (
                "GET /setup?t=tok HTTP/1.1\r\nHost: evil.example\r\n\r\n",
                "403",
            ),
            (
                "GET /other?t=tok HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "404",
            ),
            (
                "PUT /setup?t=tok HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "405",
            ),
        ] {
            let (closed, response) = exchange(&store, &mut state, request).await;
            assert!(closed.is_none());
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{request}"
            );
            assert!(response.contains("Can’t open setup"));
        }
    }
}
