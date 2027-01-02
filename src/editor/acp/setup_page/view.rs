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
        if p == "local" {
            continue;
        }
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

pub(super) const MANAGE: &str = r#"<input type="hidden" name="manage" value="1">"#;

pub(super) fn shell(header: &str, body: &str, compact: bool, extra: &str) -> String {
    let class = if compact { "compact" } else { "" };
    let style = include_str!("style.css");
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">{extra}<title>Yolop · Setup</title><style>{style}</style></head><body><main class="{class}"><header><strong><b>›_</b> yolop</strong>{header}</header><article>{body}</article></main></body></html>"#
    )
}

pub(super) fn closed(saved: bool) -> String {
    let (title, detail) = if saved {
        (
            "Connection saved",
            "Return to Yolop. Send your message when ready. No test request was sent.",
        )
    } else {
        (
            "Setup closed",
            "You can close this tab and return to Yolop.",
        )
    };
    shell("", &format!("<h1>{title}</h1><p>{detail}</p>"), true, "")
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
        "Save and return to Yolop"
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
        html.push_str("<small>Leave blank to keep the model shown.</small>");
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
    let mut html = format!(r#"<h1 class="flex">{}{name}</h1>"#, logo(p));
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
) -> String {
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
            body.push_str(r#"<div class="eyebrow">Welcome to Yolop</div><h1>How do you want to connect?</h1><p>Choose the access you already have.</p>"#);
            for (p, title, detail) in [
                (
                    "codex",
                    "Use my ChatGPT subscription",
                    "Sign in with your browser",
                ),
                (
                    "openrouter",
                    "Sign in with OpenRouter",
                    "Authorize in your browser with OAuth",
                ),
                (
                    "key",
                    "Use an API key",
                    "Anthropic, OpenAI, Gemini or OpenRouter",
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
            let next = if keys {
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
            let menu = view == "models";
            write!(body,r#"<div class="between"><div><h1>Model settings</h1><small>Local configuration · New sessions</small></div><a class="primary" href="{}">＋ Add provider</a></div>"#,url("add")).unwrap();
            if let Some((p, id)) = failed.filter(|(p, _)| SETUP_PROVIDERS.contains(&p.as_str())) {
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
            write!(body,r#"<nav><a href="{manage}" aria-current="{}">Providers</a><a href="{}" aria-current="{menu}">Favorite models</a></nav>"#,!menu,url("models")).unwrap();
            if menu {
                body.push_str(&models(s, &url("models")));
            } else if !connected {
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
    shell(&header, &body, compact, "")
}
