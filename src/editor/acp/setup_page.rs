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
//! so a hostile page cannot drive it by DNS rebinding, and torn down once a
//! provider is saved (or after [`PAGE_LIFETIME`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

use crate::auth::oauth_flow::{callback_page, html_escape, open_browser, random_token};
use crate::capabilities::model_discovery::provider_is_usable;
use crate::config::SettingsStore;
use crate::runtime::SUPPORTED_PROVIDERS;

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

struct LivePage {
    url: String,
    /// `None` while the page is still open; `Some` once it saved a provider,
    /// failed, or timed out.
    outcome: watch::Receiver<Option<std::result::Result<String, String>>>,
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
        if let Some(existing) = live.as_ref()
            && !existing.task.is_finished()
        {
            return Ok(existing.url.clone());
        }

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind the yolop setup page")?;
        let port = listener
            .local_addr()
            .context("resolve the yolop setup page port")?
            .port();
        let token = random_token(24);
        let url = format!("http://127.0.0.1:{port}{PAGE_PATH}?t={token}");

        let (tx, rx) = watch::channel(None);
        let settings = self.settings.clone();
        let task = tokio::spawn(async move {
            let served =
                tokio::time::timeout(PAGE_LIFETIME, serve_until_saved(listener, token, settings))
                    .await;
            let outcome = match served {
                Ok(Ok(summary)) => Ok(summary),
                Ok(Err(err)) => Err(err.to_string()),
                Err(_) => Err("the setup page timed out".to_string()),
            };
            let _ = tx.send(Some(outcome));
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
        let mut outcome = {
            let live = self.live.lock().await;
            live.as_ref()
                .map(|page| page.outcome.clone())
                .ok_or_else(|| anyhow!("no setup page is running"))?
        };
        loop {
            let settled = outcome.borrow_and_update().clone();
            if let Some(result) = settled {
                return result.map_err(|message| anyhow!(message));
            }
            outcome
                .changed()
                .await
                .map_err(|_| anyhow!("the setup page stopped without a result"))?;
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

async fn serve_until_saved(
    listener: TcpListener,
    token: String,
    settings: Arc<SettingsStore>,
) -> Result<String> {
    loop {
        let (mut socket, _) = listener
            .accept()
            .await
            .context("accept a yolop setup page request")?;
        match handle_connection(&mut socket, &token, &settings).await {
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

/// Serve one request. `Ok(Some(summary))` means a provider was saved and the
/// page is done; `Ok(None)` means the page stays open.
async fn handle_connection(
    socket: &mut TcpStream,
    token: &str,
    settings: &Arc<SettingsStore>,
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
    match request.method.as_str() {
        "GET" => {
            let page = form_page(&snapshot, token, None);
            write_page(socket, "200 OK", &page).await?;
            Ok(None)
        }
        "POST" => {
            let form = parse_form(&request.body);
            if form.get("operation").is_some_and(|op| op == "done") {
                write_page(
                    socket,
                    "200 OK",
                    &callback_page("200 OK", "Setup closed", "provider setup"),
                )
                .await?;
                return Ok(Some("Setup closed".to_string()));
            }
            if let Some(operation) = form.get("operation").filter(|op| *op != "save") {
                let provider = form.get("provider").map(String::as_str).unwrap_or_default();
                let result = if operation == "logout" {
                    crate::capabilities::setup_cli::SetupCliCapability::logout(settings, provider)
                        .await
                } else {
                    let target = form
                        .get("target")
                        .map(String::as_str)
                        .unwrap_or_default()
                        .trim();
                    let choice = crate::runtime::ProviderChoice::from_env_or_settings(&snapshot);
                    let menu = crate::capabilities::model_list::ModelListCapability::new(
                        settings.clone(),
                        None,
                    );
                    match operation.as_str() {
                        "add" | "remove" | "move" | "search" | "test" if !target.is_empty() => {
                            menu.manage(&format!("{operation} {target}"), &choice).await
                        }
                        _ => Err("Enter a model reference or search query.".into()),
                    }
                };
                let message = result.unwrap_or_else(|err| err);
                let page = form_page(&settings.snapshot(), token, Some(&message));
                write_page(socket, "200 OK", &page).await?;
                return Ok(None);
            }
            match apply_setup(settings, &form).await {
                Ok(summary) => {
                    let page = callback_page("200 OK", &summary, "provider setup");
                    write_page(socket, "200 OK", &page).await?;
                    Ok(Some(summary))
                }
                Err(message) => {
                    let page = form_page(&settings.snapshot(), token, Some(&message));
                    write_page(socket, "200 OK", &page).await?;
                    Ok(None)
                }
            }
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
async fn apply_setup(
    settings: &Arc<SettingsStore>,
    form: &HashMap<String, String>,
) -> std::result::Result<String, String> {
    apply_setup_with(settings, form, provider_is_usable).await
}

/// The body of [`apply_setup`], parameterised on the connectivity predicate so
/// tests can judge it without depending on which provider keys happen to be in
/// the process environment.
async fn apply_setup_with(
    settings: &Arc<SettingsStore>,
    form: &HashMap<String, String>,
    is_usable: impl Fn(&crate::config::Settings, &str) -> bool,
) -> std::result::Result<String, String> {
    let field = |name: &str| form.get(name).map(|v| v.trim()).unwrap_or_default();
    let provider = field("provider");
    if !SUPPORTED_PROVIDERS.contains(&provider) {
        return Err(format!("unknown provider `{provider}`"));
    }
    let token = field("token");
    let base_url = field("base_url");
    let model = field("model");

    let mut candidate = settings.snapshot();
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
        .save_provider_form(provider, token, base_url, model)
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
        "codex" => "Codex subscription",
        "anthropic" => "Anthropic",
        "meta" => "Meta Model API",
        "google" => "Google Gemini",
        "openrouter" => "OpenRouter",
        "mistral" => "Mistral AI",
        "fireworks" => "Fireworks AI",
        "vercel" => "Vercel AI Gateway",
        "cloudflare" => "Cloudflare Workers AI",
        "mai" => "Microsoft MAI",
        "ollama" => "Ollama local",
        "local" => "Local (in-process)",
        "custom" => "Custom OpenAI-compatible endpoint",
        "llmsim" => "Offline demo mode",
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
    callback_page("400 Bad Request", reason, "provider setup")
}

/// The form itself. Kept deliberately plain: one select, three fields, no
/// scripts, nothing fetched from the network.
fn form_page(settings: &crate::config::Settings, token: &str, error: Option<&str>) -> String {
    let options = SUPPORTED_PROVIDERS
        .iter()
        .map(|provider| {
            let connected = if provider_is_usable(settings, provider) {
                " (connected)"
            } else {
                ""
            };
            format!(
                r#"<option value="{provider}">{label}{connected}</option>"#,
                provider = html_escape(provider),
                label = html_escape(provider_label(provider)),
            )
        })
        .collect::<Vec<_>>()
        .join("\n        ");
    let banner = error
        .map(|message| format!(r#"<p class="notice">{}</p>"#, html_escape(message)))
        .unwrap_or_default();
    let action = format!("{PAGE_PATH}?t={}", html_escape(token));
    let menu = settings
        .model_list()
        .iter()
        .map(|entry| {
            format!(
                "<li>{}/{}</li>",
                html_escape(&entry.provider),
                html_escape(&entry.model)
            )
        })
        .collect::<String>();

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="referrer" content="no-referrer">
  <title>Yolop provider setup</title>
  <style>
    :root {{ color-scheme: light dark; --ink: #12131a; --muted: #626776; --line: rgba(18,19,26,.16); --bad: #b74747; }}
    * {{ box-sizing: border-box; }}
    body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 32px;
      font: 16px/1.5 ui-sans-serif, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      color: var(--ink); background: linear-gradient(135deg, #fbfaf7 0%, #eef1f7 100%); }}
    main {{ width: min(560px, 100%); background: rgba(255,255,255,.9); border: 1px solid var(--line);
      border-radius: 24px; padding: clamp(24px, 5vw, 44px); box-shadow: 0 24px 80px rgba(10,22,54,.16); }}
    h1 {{ font-size: 1.4rem; margin: 0 0 4px; }}
    p.lede {{ margin: 0 0 24px; color: var(--muted); }}
    label {{ display: block; font-weight: 600; margin: 16px 0 6px; }}
    input, select {{ width: 100%; padding: 10px 12px; border-radius: 12px; border: 1px solid var(--line);
      background: #fff; color: var(--ink); font: inherit; }}
    small {{ display: block; color: var(--muted); margin-top: 6px; }}
    button {{ margin-top: 24px; width: 100%; padding: 12px; border: 0; border-radius: 999px;
      background: #0a1636; color: #fff; font: inherit; font-weight: 600; cursor: pointer; }}
    ol {{overflow-wrap:anywhere;}}
    button + button {{margin-top:8px;background:white;color:var(--ink);border:1px solid var(--line);}}
    .notice {{ white-space:pre-wrap;overflow-wrap:anywhere; margin: 0 0 16px; padding: 12px 14px; border-radius: 12px; color: var(--bad);
      border: 1px solid var(--bad); background: rgba(183,71,71,.08); }}
  </style>
</head>
<body>
  <main>
    <h1>Connect a provider</h1>
    <p class="lede">Keys stay on this machine. For ChatGPT sign-in use /login codex.</p>
    {banner}
    <form method="post" action="{action}" autocomplete="off">
      <label for="provider">Provider</label>
      <select id="provider" name="provider">
        {options}
      </select>
      <label for="token">API key</label>
      <input id="token" name="token" type="password" autocomplete="off" spellcheck="false"
        placeholder="leave empty to keep the saved key">
      <label for="base_url">Base URL (custom only)</label>
      <input id="base_url" name="base_url" type="url" autocomplete="off" spellcheck="false"
        placeholder="optional; required for a custom endpoint">
      <label for="model">Model</label>
      <input id="model" name="model" type="text" autocomplete="off" spellcheck="false"
        placeholder="optional; defaults to this provider's model">
      <small>Save the default for new sessions. Leave Model empty to save credentials without testing.</small>
      <button type="submit" name="operation" value="save">Save provider</button>
      <button type="submit" name="operation" value="logout" formnovalidate>Log out selected provider</button>
    </form>
    <h2>Model menu</h2>
    <ol>{menu}</ol>
    <form method="post" action="{action}">
      <label for="target">Provider/model or search query</label>
      <input id="target" name="target" required placeholder="provider/model">
      <small>Search accepts query --provider name. For Move, append a position starting at 1.</small>
      <button name="operation" value="search">Search catalog</button>
      <button name="operation" value="add">Add model</button>
      <button name="operation" value="move">Move model</button>
      <button name="operation" value="remove">Remove from menu</button>
      <button name="operation" value="test">Send a paid test request</button>
      <button name="operation" value="done" formnovalidate>Done</button>
    </form>
  </main>
</body>
</html>"#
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

    #[test]
    fn form_lists_every_supported_provider_and_never_echoes_a_key() {
        let (_dir, store) = store();
        store
            .set_token("openai".to_string(), "sk-secret-value".to_string())
            .expect("save token");
        let page = form_page(&store.snapshot(), "page-token", None);
        for provider in SUPPORTED_PROVIDERS {
            assert!(
                page.contains(&format!(r#"value="{provider}""#)),
                "provider {provider} missing from the form"
            );
            assert_ne!(
                provider_label(provider),
                "Provider",
                "provider {provider} has no label"
            );
        }
        assert!(page.contains("OpenAI (connected)"));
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
        let summary = apply_setup_with(&store, &form, |_, _| true)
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
            apply_setup_with(&store, &form, |_, _| true)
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
        let error = apply_setup_with(&store, &form, |_, _| false)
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
            apply_setup_with(&store, &form, |_, _| true)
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
            ("search", "fixture --provider openrouter", "vendor/fixture"),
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
        assert!(
            form.text()
                .await
                .expect("body")
                .contains("Connect a provider")
        );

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
}
