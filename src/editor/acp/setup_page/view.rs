//! Server-rendered views. Switching providers never submits a credential.
use super::{PAGE_PATH, SETUP_PROVIDERS, html_escape as esc, provider_is_usable, provider_label};
use crate::config::Settings;
use std::fmt::Write;

// Everruns provider-icon.tsx and integration cards. OpenRouter via lobehub/lobe-icons (MIT).
fn logo(provider: &str) -> String {
    let mark = match provider {
        "anthropic" => include_str!("logos/anthropic.svg"),
        "meta" => include_str!("logos/meta.svg"),
        "google" => include_str!("logos/gemini.svg"),
        "vercel" => include_str!("logos/vercel.svg"),
        "cloudflare" => include_str!("logos/cloudflare.svg"),
        "codex" | "openai" => include_str!("logos/openai.svg"),
        "openrouter" => include_str!("logos/openrouter.svg"),
        "custom" => include_str!("logos/server.svg"),
        "key" => include_str!("logos/key.svg"),
        "mistral" => {
            r##"<svg viewBox="0 0 20 20"><path fill="#ff7900" d="M0 18V2h4v4h4v4h4V6h4V2h4v16h-4v-8h-4v4H8v-4H4v8z"/></svg>"##
        }
        "fireworks" => {
            r##"<svg viewBox="0 0 24 24"><path stroke="#8150df" stroke-width="3" d="M12 1v22M1 12h22M4 4l16 16M4 20 20 4"/></svg>"##
        }
        "mai" => {
            r##"<svg viewBox="0 0 22 22"><path fill="#f34e23" d="M0 0h10v10H0z"/><path fill="#80ba01" d="M12 0h10v10H12z"/><path fill="#01a4ef" d="M0 12h10v10H0z"/><path fill="#ffb902" d="M12 12h10v10H12z"/></svg>"##
        }
        "ollama" => {
            r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="1.6" fill="none"><path d="M6 10Q2 -5 9 6Q12 5 15 6Q22 -5 18 10C28 25 -4 25 6 10Z"/><path d="M8 12v2m8-2v2m-6 2h4m-2 0v2"/></svg>"#
        }
        _ => {
            r#"<svg viewBox="0 0 24 24" stroke="currentColor" stroke-width="2" fill="none"><path d="m7 6-6 6 6 6m10-12 6 6-6 6M14 3l-4 18"/></svg>"#
        }
    };
    format!(r#"<span class="logo" aria-hidden="true">{mark}</span>"#)
}

fn models(s: &Settings, action: &str, catalog: &str) -> String {
    let mut html = format!(
        r#"<div class="between"><div><h2>Favorite models</h2><small>Arrange the model picker in Yolop and your editor. Changing the order keeps your default.</small></div><a class="primary" href="{catalog}">Add model</a></div>"#
    );
    let entries = s.model_list();
    if entries.is_empty() {
        html.push_str("<p>No favorites yet. Choose Add model to find your first one.</p>");
    }
    for (index, entry) in entries.iter().enumerate() {
        let id = esc(&format!("{}/{}", entry.provider, entry.model));
        let status = if provider_is_usable(s, &entry.provider) {
            ""
        } else {
            " · Disconnected"
        };
        let title = entry.label.as_deref().unwrap_or(&entry.model);
        let subtitle = if entry.label.is_some() {
            format!("{} · {}", provider_label(&entry.provider), entry.model)
        } else {
            provider_label(&entry.provider).to_owned()
        };
        write!(html,r#"<div class="entry">{}<div class="grow"><strong>{}</strong><small>{}{status}</small></div>"#,logo(&entry.provider),esc(title),esc(&subtitle)).unwrap();
        for (op, target, label, icon) in [
            ("move", format!("{id} {index}"), "Move up", "↑"),
            ("move", format!("{id} {}", index + 2), "Move down", "↓"),
            ("remove", id.clone(), "Remove", "×"),
        ] {
            let disabled =
                if (icon == "↑" && index == 0) || (icon == "↓" && index + 1 == entries.len()) {
                    "disabled"
                } else {
                    ""
                };
            write!(html,r#"<form method="post" action="{action}"><input type="hidden" name="target" value="{target}"><button name="operation" value="{op}" title="{label}" aria-label="{label} {id}" {disabled}>{icon}</button></form>"#).unwrap();
        }
        html.push_str("</div>");
    }
    write!(html,r#"<details><summary>Test a model</summary><p>This sends a real request and may incur charges.</p>
    <form class="add" method="post" action="{action}"><select name="target" aria-label="Model to test" required><option value="">Choose a favorite</option>"#).unwrap();
    for entry in entries
        .iter()
        .filter(|m| provider_is_usable(s, &m.provider))
    {
        write!(
            html,
            r#"<option value="{}/{}">{} · {}</option>"#,
            esc(&entry.provider),
            esc(&entry.model),
            provider_label(&entry.provider),
            esc(&entry.model)
        )
        .unwrap();
    }
    html.push_str(r#"</select><button name="operation" value="test">Send paid test</button></form></details>"#);
    html
}

pub(super) fn catalog(
    s: &Settings,
    token: &str,
    provider: Option<&str>,
    query: &str,
    results: Option<Result<&serde_json::Value, &str>>,
) -> String {
    let token = esc(token);
    let action = format!("{PAGE_PATH}?view=catalog&amp;t={token}");
    let mut html = format!(
        r#"<a class="back" href="{PAGE_PATH}?view=models&amp;t={token}">← Favorite models</a><h1>Add a favorite</h1><p>Choose a provider and search by name. You can also enter an exact model ID.</p>"#
    );
    let mut options = String::new();
    for &p in SETUP_PROVIDERS {
        if p == "local" {
            continue;
        }
        let selected = if provider.or(s.default_provider.as_deref()) == Some(p) {
            "selected"
        } else {
            ""
        };
        let state = if provider_is_usable(s, p) {
            ""
        } else {
            " · Disconnected"
        };
        write!(
            options,
            r#"<option value="{p}" {selected}>{}{state}</option>"#,
            provider_label(p)
        )
        .unwrap();
    }
    write!(html,r#"<form method="post" action="{action}" class="catalog"><label>Provider<select name="source">{options}</select></label>
<label>Model name or ID<input name="target" required placeholder="e.g. sonnet" value="{}"></label>
<div class="flex"><button class="primary" name="operation" value="search">Search</button><button name="operation" value="add">Add exact ID</button></div></form>"#,esc(query)).unwrap();
    match results {
        Some(Ok(data)) => {
            let matches = data["matches"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if matches.is_empty() {
                html.push_str("<p>No matches. Try a shorter name or add the exact ID above.</p>");
            }
            let favorites = s.model_list();
            for item in matches {
                let (Some(p), Some(id)) = (item["provider"].as_str(), item["model"].as_str())
                else {
                    continue;
                };
                let saved = favorites.iter().any(|m| m.provider == p && m.model == id);
                let button = if saved {
                    "<small class=\"badge\">In favorites</small>".to_string()
                } else {
                    format!(
                        r#"<form method="post" action="{action}"><input type="hidden" name="target" value="{}/{}"><button name="operation" value="add">Add</button></form>"#,
                        esc(p),
                        esc(id)
                    )
                };
                let name = item["name"].as_str().filter(|v| !v.is_empty() && *v != id);
                let subtitle = if name.is_some() {
                    id
                } else {
                    provider_label(p)
                };
                write!(html,r#"<div class="line">{}<div class="grow"><strong>{}</strong><small>{}</small></div>{button}</div>"#,logo(p),esc(name.unwrap_or(id)),esc(subtitle)).unwrap();
            }
        }
        Some(Err(e)) => html.push_str(&notice(Some(Err(e.into())))),
        None => {}
    }
    shell("", &html, true, "")
}
pub(super) const MANAGE: &str = r#"<input type="hidden" name="manage" value="1">"#;

pub(super) fn shell(header: &str, body: &str, compact: bool, extra: &str) -> String {
    crate::web::page("Setup", header, body, compact, extra)
}

pub(super) fn closed() -> String {
    shell(
        "",
        "<h1>Setup closed</h1><p>You can close this tab and return to Yolop.</p>",
        true,
        "",
    )
}

pub(super) fn notice(result: Option<Result<String, String>>) -> String {
    match result {
        Some(Err(e)) => format!(
            r#"<div class="notice error" role="alert">{}</div>"#,
            esc(&e)
        ),
        Some(Ok(m)) => format!(r#"<div class="notice" role="status">{}</div>"#, esc(&m)),
        None => String::new(),
    }
}

fn model(s: &Settings, p: &str) -> String {
    s.model_for(p)
        .map(str::to_owned)
        .or_else(|| {
            crate::runtime::ProviderChoice::default_for_provider_name(p)
                .ok()
                .map(|c| c.model_id().to_owned())
        })
        .unwrap_or_default()
}

pub(super) fn save_label(manage: bool) -> &'static str {
    if manage {
        "Save changes"
    } else {
        "Save connection"
    }
}

pub(super) fn model_fields(s: &Settings, p: &str, manage: bool, op: &str, save: &str) -> String {
    let current = esc(&model(s, p));
    let required = if p == "custom" && current.is_empty() {
        "required"
    } else {
        ""
    };
    let mut options = String::new();
    for entry in s.model_list().iter().filter(|e| e.provider == p) {
        write!(
            options,
            r#"<option value="{}"></option>"#,
            esc(&entry.model)
        )
        .unwrap();
    }
    let mut html = format!(
        r#"<label>Model<input name="model" placeholder="{current}" list="favorites" spellcheck="false" {required}></label><datalist id="favorites">{options}</datalist>"#
    );
    if required.is_empty() {
        html.push_str("<small>Leave this blank to use the suggested model.</small>");
    }
    if manage {
        if s.default_provider.as_deref() == Some(p) {
            html.push_str("<p>This provider is already the default for new sessions.</p>");
        } else {
            html.push_str(
                r#"<label><input type="checkbox" name="default"> Use for new sessions</label>"#,
            );
        }
    } else {
        html.push_str("<p>This sets the default for new sessions.</p>");
    }
    write!(
        html,
        r#"<button class="primary" name="operation" value="{op}">{save}</button>"#
    )
    .unwrap();
    html
}

fn fields(s: &Settings, p: &str, manage: bool, action: &str) -> String {
    let name = provider_label(p);
    let connected = provider_is_usable(s, p);
    let flag = if manage { MANAGE } else { "" };
    let form = format!(
        r#"<form method="post" action="{action}" autocomplete="off">{flag}<input type="hidden" name="provider" value="{p}">"#
    );
    let verb = if connected { "Manage" } else { "Connect" };
    let mut html = format!(r#"<h1 class="flex">{}{verb} {name}</h1>"#, logo(p));
    if p == "local" {
        return format!(
            "{html}<p>In-process inference is suspended. Use an Ollama or OpenAI-compatible server.</p>"
        );
    }
    if p == "ollama" && !connected {
        return format!(
            "{html}<p>Set OLLAMA_BASE_URL before starting Yolop or use a custom endpoint.</p>"
        );
    }
    if matches!(p, "openrouter" | "codex") {
        let service = if p == "codex" {
            "ChatGPT"
        } else {
            "OpenRouter"
        };
        write!(html,r#"<p>Approve access in your browser, then return here to choose a model.</p>{form}<button class="primary" name="operation" value="oauth">Sign in with {service}</button></form>"#).unwrap();
        if p == "codex" && crate::auth::codex::device_sign_in_client_id(s).is_ok() {
            write!(
                html,
                r#"{form}<button name="operation" value="device">Use a device code</button></form>"#
            )
            .unwrap();
        }
        if p == "codex" && !connected {
            return html;
        }
        if p == "openrouter" {
            html.push_str("<h3>Or use an API key</h3>");
        }
    }
    html.push_str(&form);
    if p == "custom" {
        let required = if connected { "" } else { "required" };
        write!(html,r#"<label>Base URL<input type="url" name="base_url" placeholder="http://localhost:11434/v1" spellcheck="false" {required}></label>"#).unwrap();
        if connected {
            html.push_str("<small>Leave blank to keep the current endpoint.</small>");
        }
    }
    if !matches!(p, "codex" | "ollama") {
        let label = if connected {
            "Replace API key"
        } else {
            "API key"
        };
        let hint = if connected {
            "Leave blank to keep your current key"
        } else {
            "Paste your API key"
        };
        let attr = if connected || p == "custom" {
            ""
        } else {
            "required"
        };
        write!(html,r#"<label>{label}<input name="token" type="password" autocomplete="new-password" spellcheck="false" placeholder="{hint}" {attr}></label>"#).unwrap();
    }
    html.push_str(&model_fields(s, p, manage, "save", save_label(manage)));
    html.push_str("</form>");
    if s.has_token(p)
        || (p == "codex" && s.has_codex_auth())
        || (p == "custom" && s.base_url_for(p).is_some())
    {
        write!(html,r#"<details class="logout"><summary>Disconnect {name}</summary>{form}<p>This removes the saved connection on this machine. Favorites and environment variables stay in place.</p><button name="operation" value="logout">Confirm logout</button></form></details>"#).unwrap();
    }
    html
}

fn row(url: &str, p: &str, title: &str, detail: &str) -> String {
    format!(
        r#"<a class="row" href="{url}">{}<span><strong>{title}</strong><small>{detail}</small></span></a>"#,
        logo(p)
    )
}

fn connection(s: &Settings, p: &str) -> &'static str {
    if !provider_is_usable(s, p) {
        return "Disconnected";
    }
    if crate::runtime::Provider::from_name(p).is_some_and(|v| {
        v.presence_env_vars()
            .iter()
            .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
    }) {
        return "Environment variable";
    }
    match p {
        "codex" => "ChatGPT sign-in",
        "custom" => "Saved endpoint",
        _ => "Saved API key",
    }
}

pub(super) fn page(
    s: &Settings,
    token: &str,
    view: &str,
    selected: Option<&str>,
    result: Option<Result<String, String>>,
    failed: Option<&(String, String)>,
    profile: Option<&str>,
) -> String {
    if view == "catalog" {
        return catalog(s, token, None, "", None);
    }
    let token = esc(token);
    let url = |v: &str| format!("{PAGE_PATH}?view={v}&amp;t={token}");
    let edit = |p: &str| url(&format!("edit&amp;provider={p}"));
    let connected = crate::capabilities::model_discovery::any_provider_connected(s);
    let view = match view {
        "auto" if !connected => "welcome",
        v => v,
    };
    let mut body = notice(result);
    let done = format!(
        r#"<form method="post" action="{}"><button name="operation" value="done">Done</button></form>"#,
        url("manage")
    );
    let mut header = done;
    let mut compact = true;
    let manage = url("manage");
    let back = |label: &str, v: &str| format!(r#"<a class="back" href="{}">← {label}</a>"#, url(v));
    match view {
        "welcome" => {
            header = format!(r#"<a href="{manage}">Manage settings</a>"#);
            body.push_str(r#"<div class="eyebrow">Welcome to Yolop</div><h1>How do you want to connect?</h1><p>Start with one provider. You can add others and change your default in Settings.</p><div class="onboard">"#);
            for (p, title, detail) in [
                (
                    "codex",
                    "Use my ChatGPT subscription",
                    "Continue with your existing account",
                ),
                (
                    "openrouter",
                    "Sign in with OpenRouter",
                    "Use your OpenRouter account or API key",
                ),
                (
                    "key",
                    "Use an API key",
                    "Anthropic, OpenAI, Gemini and more",
                ),
                (
                    "custom",
                    "Use a local server",
                    "Ollama or an OpenAI-compatible endpoint",
                ),
            ] {
                let dest = if p == "key" {
                    url("keys")
                } else {
                    url(&format!("connect&amp;provider={p}"))
                };
                body.push_str(&row(&dest, p, title, detail));
            }
            body.push_str("</div>");
        }
        "keys" | "add" | "choose" => {
            let keys = view == "keys";
            let choose = view == "choose";
            body.push_str(&back("Back", if keys { "welcome" } else { "manage" }));
            body.push_str(if choose {
                "<h1>Choose a default</h1><p>Select a connection to review its model.</p>"
            } else {
                "<h1>Connect a provider</h1>"
            });
            let next = if keys || (!choose && !connected) {
                "connect"
            } else if choose {
                "default"
            } else {
                "edit"
            };
            for &p in SETUP_PROVIDERS {
                if p == "local"
                    || (keys && matches!(p, "codex" | "ollama" | "custom"))
                    || (choose && !provider_is_usable(s, p))
                {
                    continue;
                }
                let detail = if choose {
                    esc(&model(s, p))
                } else if provider_is_usable(s, p) {
                    "Connected".into()
                } else {
                    match p {
                        "codex" => "Browser sign-in",
                        "custom" => "OpenAI-compatible server",
                        "ollama" => "Local server",
                        "openrouter" => "OAuth or API key",
                        _ => "API key",
                    }
                    .to_string()
                };
                body.push_str(&row(
                    &url(&format!("{next}&amp;provider={p}")),
                    p,
                    provider_label(p),
                    &detail,
                ));
            }
        }
        "default"
            if selected
                .is_some_and(|p| SETUP_PROVIDERS.contains(&p) && provider_is_usable(s, p)) =>
        {
            let p = selected.unwrap();
            body.push_str(&back("Back", "choose"));
            write!(body,r#"<h1>Use {} by default</h1><form method="post" action="{manage}">{MANAGE}<input type="hidden" name="default" value="1"><input type="hidden" name="provider" value="{p}">{}</form>"#,provider_label(p),model_fields(s,p,false,"save","Set default")).unwrap();
        }
        "connect" | "edit" if selected.is_some_and(|p| SETUP_PROVIDERS.contains(&p)) => {
            let p = selected.unwrap();
            let manage = view == "edit";
            header.clear();
            body.push_str(&back(
                "Back",
                if manage {
                    "manage"
                } else if matches!(p, "codex" | "openrouter" | "custom") {
                    "welcome"
                } else {
                    "keys"
                },
            ));
            body.push_str(&fields(s, p, manage, &url(view)));
        }
        _ => {
            compact = false;
            let section = match view {
                "models" | "agent" | "app" => view,
                _ => "manage",
            };
            let message = std::mem::take(&mut body);
            body.push_str("<h1>Settings</h1>");
            body.push_str("<nav aria-label='Settings'>");
            for (dest, label) in [
                ("manage", "Providers"),
                ("models", "Favorite models"),
                ("agent", "Agent"),
                ("app", "App"),
            ] {
                write!(
                    body,
                    r#"<a href="{}" aria-current="{}">{label}</a>"#,
                    url(dest),
                    section == dest
                )
                .unwrap();
            }
            body.push_str("</nav>");
            body.push_str(&message);
            if section == "models" {
                body.push_str(&models(s, &url("models"), &url("catalog")));
            } else if section != "manage" {
                body.push_str(&super::preferences::editor(
                    s,
                    section,
                    &url(section),
                    profile,
                ));
            } else {
                write!(body,r#"<div class="between"><div><h2>Providers</h2><small>Choose the default for new conversations or manage a connection.</small></div><a class="primary" href="{}">＋ Add provider</a></div>"#,url("add")).unwrap();
                if let Some((p, id)) = failed.filter(|(p, _)| SETUP_PROVIDERS.contains(&p.as_str()))
                {
                    write!(body,r#"<div class="warning"><strong>A turn failed with {}</strong><p>Check access or choose a different model. Setup won’t resend your message.</p><div class="between"><a href="{}">Inspect {}</a><a href="{}">Choose replacement</a></div></div>"#,esc(id),edit(p),provider_label(p),url(if connected {"choose"} else {"add"})).unwrap();
                }
                if let Some(p) = s
                    .default_provider
                    .as_deref()
                    .filter(|p| SETUP_PROVIDERS.contains(p))
                {
                    let label = if provider_is_usable(s, p) {
                        "Default model"
                    } else {
                        "Default provider disconnected"
                    };
                    write!(body,r#"<div class="box between"><div class="flex">{}<div><small>{label}</small><strong>{}</strong> · {}</div></div><a class="button" href="{}">Change</a></div>"#,logo(p),esc(&model(s,p)),provider_label(p),url(if connected {"choose"} else {"add"})).unwrap();
                } else if connected {
                    write!(body,r#"<div class="box between">Automatic provider selection<a href="{}">Choose a default</a></div>"#,url("choose")).unwrap();
                }
                if !connected {
                    body.push_str(&row(
                        &url("welcome"),
                        "key",
                        "Start setup",
                        "No providers connected",
                    ));
                } else {
                    for &p in SETUP_PROVIDERS {
                        if !provider_is_usable(s, p) {
                            continue;
                        }
                        let badge = if s.default_provider.as_deref() == Some(p) {
                            r#"<small class="badge">Default</small>"#
                        } else {
                            ""
                        };
                        write!(body,r#"<div class="line">{}<div class="grow"><strong>{}</strong><small>{}</small></div>{badge}<a class="button" aria-label="Manage {}" href="{}">Manage</a></div>"#,logo(p),provider_label(p),connection(s,p),provider_label(p),edit(p)).unwrap();
                    }
                }
            }
        }
    }
    shell(&header, &body, compact, "")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{SettingsStore, model_list::ModelEntry};
    use serde_json::json;

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(dir.path().join("settings.toml"));
        (dir, store)
    }

    fn show(s: &Settings, view: &str, provider: Option<&str>) -> String {
        page(s, "tok", view, provider, None, None, None)
    }

    #[test]
    fn first_run_offers_four_ways_in_and_api_keys_list_only_key_providers() {
        let (_dir, store) = store();
        let s = store.snapshot();
        let welcome = show(&s, "welcome", None);
        assert!(welcome.contains("How do you want to connect?"));
        for dest in [
            "provider=codex",
            "provider=openrouter",
            "view=keys",
            "provider=custom",
        ] {
            assert!(welcome.contains(dest), "{dest}");
        }
        let keys = show(&s, "keys", None);
        assert!(keys.contains("connect&amp;provider=anthropic"));
        for other in ["codex", "ollama", "custom", "local"] {
            assert!(!keys.contains(&format!("provider={other}&amp;")), "{other}");
        }
    }

    #[test]
    fn connecting_asks_only_for_what_each_provider_needs() {
        let (_dir, store) = store();
        let s = store.snapshot();
        let anthropic = show(&s, "connect", Some("anthropic"));
        assert!(anthropic.contains(r#"name="token" type="password""#));
        assert!(anthropic.contains("This sets the default for new sessions."));
        assert!(
            !anthropic.contains(r#"name="base_url""#) && !anthropic.contains(r#"value="oauth""#)
        );
        let router = show(&s, "connect", Some("openrouter"));
        assert!(router.contains("Sign in with OpenRouter") && router.contains("Or use an API key"));
        let custom = show(&s, "connect", Some("custom"));
        assert!(custom.contains(r#"name="base_url""#) && custom.contains(r#"name="token""#));
        let codex = show(&s, "connect", Some("codex"));
        assert!(codex.contains("Sign in with ChatGPT") && !codex.contains(r#"name="token""#));
        assert!(show(&s, "edit", Some("local")).contains("In-process inference is suspended"));
        // An unknown provider falls back to Settings.
        assert!(show(&s, "edit", Some("nope")).contains("<h1>Settings</h1>"));
    }

    #[test]
    fn managing_a_connection_never_shows_the_key_and_offers_disconnect() {
        let (_dir, store) = store();
        for p in ["anthropic", "openrouter"] {
            store.set_token(p.into(), "sk-private".into()).unwrap();
        }
        store
            .set_base_url("custom".into(), "http://localhost:9/v1".into())
            .unwrap();
        store
            .set_codex_auth(crate::auth::codex::auth_from_access_token(
                "sk-private".into(),
            ))
            .unwrap();
        store
            .set_default_provider(Some("anthropic".into()))
            .unwrap();
        store
            .set_models(vec![ModelEntry::new("anthropic", "a<b")])
            .unwrap();
        let s = store.snapshot();
        for p in ["anthropic", "openrouter", "custom", "codex"] {
            let html = show(&s, "edit", Some(p));
            assert!(
                html.contains(&format!("Manage {}", provider_label(p))),
                "{p}"
            );
            assert!(
                html.contains("Confirm logout") && html.contains(MANAGE),
                "{p}"
            );
            assert!(!html.contains("sk-private"), "{p}");
        }
        let default = show(&s, "edit", Some("anthropic"));
        assert!(default.contains("already the default") && default.contains("a&lt;b"));
        assert!(show(&s, "edit", Some("openrouter")).contains("Use for new sessions"));
        assert!(show(&s, "edit", Some("custom")).contains("keep the current endpoint"));

        let home = show(&s, "manage", None);
        assert!(home.contains("Default model") && home.contains(">Default</small>"));
        assert!(home.contains("Manage Custom endpoint") && !home.contains("sk-private"));
        let choose = show(&s, "choose", None);
        assert!(choose.contains("default&amp;provider=openrouter"));
        assert!(!choose.contains("provider=local&amp;"));
        let confirm = show(&s, "default", Some("openrouter"));
        assert!(confirm.contains("Use OpenRouter by default") && confirm.contains("Set default"));
    }

    #[test]
    fn favorites_can_be_reordered_within_the_list_and_tested_when_connected() {
        let (_dir, store) = store();
        store.set_token("openrouter".into(), "key".into()).unwrap();
        let mut named = ModelEntry::new("openrouter", "vendor/one");
        named.label = Some("One & only".into());
        store
            .set_models(vec![named, ModelEntry::new("openrouter", "vendor/two")])
            .unwrap();
        let html = show(&store.snapshot(), "models", None);
        assert!(html.contains("One &amp; only") && html.contains("OpenRouter · vendor/one"));
        assert!(html.contains(r#"aria-label="Move up openrouter/vendor/one" disabled"#));
        assert!(html.contains(r#"aria-label="Move down openrouter/vendor/two" disabled"#));
        assert!(
            html.contains(r#"value="openrouter/vendor/one 2""#),
            "down moves to 2"
        );
        assert!(html.contains(r#"<option value="openrouter/vendor/two">"#));
        assert!(html.contains("Send paid test"));
    }

    #[test]
    fn catalog_marks_favorites_and_reports_empty_or_failed_searches() {
        let (_dir, store) = store();
        store.set_token("openrouter".into(), "key".into()).unwrap();
        store
            .set_models(vec![ModelEntry::new("openrouter", "vendor/kept")])
            .unwrap();
        let s = store.snapshot();
        let found = json!({"matches": [
            {"provider": "openrouter", "model": "vendor/kept"},
            {"provider": "openrouter", "model": "vendor/new", "name": "New <one>"},
            {"provider": "openrouter"},
        ]});
        let html = catalog(&s, "tok", Some("openrouter"), "a\"b", Some(Ok(&found)));
        assert_eq!(html.matches("In favorites").count(), 1);
        assert_eq!(html.matches(r#"class="line""#).count(), 2);
        assert!(html.contains(r#"value="openrouter/vendor/new""#));
        assert!(html.contains("New &lt;one&gt;") && !html.contains("a\"b"));
        assert!(html.contains(r#"<option value="openrouter" selected>"#));
        let none = json!({"matches": []});
        assert!(catalog(&s, "tok", None, "x", Some(Ok(&none))).contains("No matches"));
        assert!(
            catalog(&s, "tok", None, "x", Some(Err("offline"))).contains(r#"role="alert">offline"#)
        );
        assert!(show(&s, "catalog", None).contains("Add a favorite"));
    }
}
