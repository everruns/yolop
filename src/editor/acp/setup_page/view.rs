//! Server-rendered views. Switching providers never submits a credential.
use super::{PAGE_PATH, SETUP_PROVIDERS, html_escape as esc, provider_is_usable, provider_label};
use crate::config::Settings;
use std::fmt::Write;

// Partner marks from Everruns' integration cards (Simple Icons 13.21.0, CC0).
fn logo(provider: &str) -> String {
    let mark = match provider {
        "openai" => include_str!("logos/openai.svg"),
        "anthropic" => include_str!("logos/anthropic.svg"),
        "meta" => include_str!("logos/meta.svg"),
        "google" => include_str!("logos/gemini.svg"),
        "vercel" => include_str!("logos/vercel.svg"),
        "cloudflare" => include_str!("logos/cloudflare.svg"),
        "codex" => {
            r##"<svg viewBox="0 0 24 24"><rect width="24" height="24" rx="7" fill="#2267eb"/><path d="m6 8 4 4-4 4m6 0h6" stroke="white" stroke-width="2" fill="none"/></svg>"##
        }
        "openrouter" => {
            r#"<svg viewBox="0 0 24 24"><path stroke="currentColor" stroke-width="2.5" fill="none" d="M2 12h4c5 0 4-7 10-7h4m-14 7c5 0 4 7 10 7h4M16 1l5 4-5 4m0 6 5 4-5 4"/></svg>"#
        }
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

fn status(s: &Settings, p: &str) -> &'static str {
    if provider_is_usable(s, p) {
        if s.default_provider.as_deref() == Some(p) {
            "Default"
        } else {
            "Connected"
        }
    } else if p == "local" {
        "Unavailable"
    } else {
        ""
    }
}

fn fields(s: &Settings, p: &str, action: &str) -> String {
    let title = provider_label(p);
    let connected = provider_is_usable(s, p);
    let mut text = format!(
        r#"<div class="identity">{}<div><h2>{title}</h2><small>{}</small></div></div>"#,
        logo(p),
        match p {
            "codex" => "ChatGPT subscription",
            "custom" => "OpenAI-compatible server",
            "ollama" => "Local model server",
            "local" => "In-process engine",
            _ if connected => "Connection settings",
            _ => "Connect with an API key",
        }
    );
    if p == "local" {
        text.push_str("<p>Local inference is suspended. Use Ollama or a custom endpoint to run a local model.</p>");
        return text;
    }
    if p == "codex" && !connected {
        text.push_str("<h3>Sign in with ChatGPT</h3><p>Close setup with Done, then run this command in your terminal. A browser window will open for sign-in.</p><code>yolop setup login codex</code>");
        return text;
    }
    if p == "ollama" && !connected {
        text.push_str("<p>Start Ollama and set <code>OLLAMA_BASE_URL</code> before starting Yolop. You can also use Custom endpoint with your local server URL.</p>");
        return text;
    }
    write!(text,r#"<form method="post" action="{action}" autocomplete="off"><input type="hidden" name="provider" value="{p}">"#).unwrap();
    if p == "custom" {
        text.push_str(r#"<label>Base URL<input type="url" name="base_url" placeholder="http://localhost:8080/v1" spellcheck="false"></label>"#);
        if connected {
            text.push_str("<small>Leave blank to keep the current endpoint.</small>");
        }
    }
    if !matches!(p, "codex" | "ollama") {
        let optional = if connected || p == "custom" {
            "<em>Optional</em>"
        } else {
            ""
        };
        let hint = if connected {
            "Leave blank to keep your current key"
        } else {
            "Paste your API key"
        };
        write!(text,r#"<label>API key {optional}<input name="token" type="password" autocomplete="new-password" spellcheck="false" placeholder="{hint}"></label>"#).unwrap();
    }
    let model = esc(s.model_for(p).unwrap_or("Provider default"));
    let save = if connected {
        "Save changes"
    } else {
        "Connect provider"
    };
    write!(text,r#"<label>Default model <em>Optional</em><input name="model" placeholder="{model}" spellcheck="false"></label>
    <small>Leave blank to keep the default. You can switch later with <b>/model</b>.</small>
    <div class="bottom"><span>Sets the provider for new sessions.</span><button class="primary" name="operation" value="save">{save} <span aria-hidden="true">→</span></button></div></form>"#).unwrap();
    if s.has_token(p)
        || (p == "codex" && s.has_codex_auth())
        || (p == "custom" && s.base_url_for(p).is_some())
    {
        write!(text,r#"<details class="logout"><summary>Disconnect {title}</summary><form method="post" action="{action}"><input type="hidden" name="provider" value="{p}"><p>This removes the saved connection on this machine. Environment variables stay in place.</p><button name="operation" value="logout">Confirm logout</button></form></details>"#).unwrap();
    }
    text
}

fn providers(
    s: &Settings,
    layout: &str,
    selected: Option<&str>,
    action: &str,
    token: &str,
) -> String {
    let mut providers = SETUP_PROVIDERS.to_vec();
    providers.sort_by_key(|p| (*p == "local", !provider_is_usable(s, p)));
    let active = selected
        .or(s.default_provider.as_deref())
        .filter(|p| providers.contains(p))
        .unwrap_or(providers[0]);
    let mut html = String::new();
    if layout == "grid" && selected.is_some() {
        return format!(
            r#"<section class="card focus"><a href="{action}">← All providers</a>{}</section>"#,
            fields(s, active, action)
        );
    }
    if layout != "list" {
        write!(html,r##"<form class="picker" action="{PAGE_PATH}#settings" method="get"><input type="hidden" name="view" value="{layout}">"##).unwrap();
    }
    for p in providers {
        let name = provider_label(p);
        let info = status(s, p);
        let tile = format!(
            r#"<span class="name">{}</span><span class="status">{info}</span>"#,
            name
        );
        if layout == "list" {
            let open = if selected == Some(p) { " open" } else { "" };
            write!(html,r#"<details class="row {p}"{open}><summary>{}{tile}<span class="plus">+</span></summary><section>{}</section></details>"#,logo(p),fields(s,p,action)).unwrap();
        } else {
            let current = layout == "split" && p == active;
            write!(
                html,
                r#"<button name="provider" value="{p}" aria-pressed="{current}">{}{tile}</button>"#,
                logo(p)
            )
            .unwrap();
        }
    }
    if layout != "list" {
        write!(
            html,
            r#"<input type="hidden" name="t" value="{token}"></form>"#
        )
        .unwrap();
    }
    if layout == "split" {
        write!(
            html,
            r#"<section class="card" id="settings">{}</section>"#,
            fields(s, active, action)
        )
        .unwrap();
    }
    html
}

fn models(s: &Settings, action: &str) -> String {
    let mut html = format!(
        r#"<section class="card"><form class="add" method="post" action="{action}"><input name="target" aria-label="Model reference" placeholder="provider/model" required><button class="primary" name="operation" value="add">+ Add model</button></form>"#
    );
    let entries = s.model_list();
    for (index, entry) in entries.iter().enumerate() {
        let id = esc(&format!("{}/{}", entry.provider, entry.model));
        write!(
            html,
            r#"<div class="entry">{}<b>{id}</b>"#,
            logo(&entry.provider)
        )
        .unwrap();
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
    write!(html,r#"<h3>Search the catalog</h3><form class="add" method="post" action="{action}"><input aria-label="Search query" name="target" required placeholder="Model name"><select name="source" aria-label="Catalog provider">"#).unwrap();
    for &p in SETUP_PROVIDERS {
        let selected = if s.default_provider.as_deref() == Some(p) {
            "selected"
        } else {
            ""
        };
        write!(
            html,
            r#"<option value="{p}" {selected}>{}</option>"#,
            provider_label(p)
        )
        .unwrap();
    }
    write!(html,r#"</select><button name="operation" value="search">Search</button></form>
    <details><summary>Test a model</summary><p>This sends a real request and may incur charges.</p>
    <form class="add" method="post" action="{action}"><input name="target" aria-label="Model to test" required placeholder="provider/model"><button name="operation" value="test">Send paid test</button></form></details></section>"#).unwrap();
    html
}

pub(super) fn page(
    s: &Settings,
    token: &str,
    view: &str,
    selected: Option<&str>,
    notice: Option<Result<String, String>>,
) -> String {
    let token = esc(token);
    let selected = selected.filter(|p| SETUP_PROVIDERS.contains(p));
    let layout = match view {
        "grid" | "list" | "models" => view,
        _ => "split",
    };
    let url = |v: &str| format!("{PAGE_PATH}?view={v}&amp;t={token}");
    let action = url(layout);
    let is_menu = layout == "models";
    let mut switches = String::new();
    if !is_menu {
        for (v, label, icon) in [
            ("split", "Split", "M3 4h18v16H3zM10 4v16"),
            (
                "grid",
                "Grid",
                "M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h7v7h-7z",
            ),
            ("list", "List", "M3 5h18M3 12h18M3 19h18"),
        ] {
            write!(switches,r#"<a href="{}" aria-current="{}"><svg viewBox="0 0 24 24"><path d="{icon}"/></svg>{label}</a>"#,url(v),v==layout).unwrap();
        }
    }
    let (title, subtitle, body) = if is_menu {
        (
            "Model menu",
            "Choose what appears in /model. Changes save immediately.",
            models(s, &action),
        )
    } else {
        (
            "Connect a provider",
            "Choose the service Yolop will use for new sessions.",
            providers(s, layout, selected, &action, &token),
        )
    };
    let banner = match notice {
        Some(Err(e)) => format!(
            r#"<div class="notice error" role="alert">{}</div>"#,
            esc(&e)
        ),
        Some(Ok(msg)) => format!(r#"<div class="notice" role="status">{}</div>"#, esc(&msg)),
        None => String::new(),
    };
    let style = include_str!("style.css");
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yolop · Setup</title><style>{style}</style></head>
<body class="{layout}"><header><div class="bar"><strong><i>›_</i>yolop</strong><nav><a href="{}" aria-current="{}">Providers</a><a href="{}" aria-current="{is_menu}">Model menu</a></nav><form method="post" action="{action}"><button name="operation" value="done">Done</button></form></div></header>
<main><div class="intro"><div><h1>{title}</h1><p>{subtitle}</p></div><nav class="views" aria-label="Provider layout">{switches}</nav></div>
{banner}<div class="content">{body}</div>
<footer><svg viewBox="0 0 24 24"><path d="M6 10h12v10H6zM8 10V7a4 4 0 0 1 8 0v3"/></svg> Local setup · Credentials are saved on this device.</footer>
</main></body></html>"#,
        url("split"),
        !is_menu,
        url("models")
    )
}
