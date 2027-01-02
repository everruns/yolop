//! Shared shell for local browser pages. Keep all assets inline for loopback use.

/// The header, body and head fragments are trusted markup. Escape dynamic text
/// before inserting it into those fragments.
pub(crate) fn page(title: &str, header: &str, body: &str, compact: bool, extra: &str) -> String {
    let class = if compact { "compact" } else { "" };
    let style = include_str!("style.css");
    let logo = include_str!("../../logo.svg");
    let title = html_escape(title);
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">{extra}
<title>Yolop · {title}</title><style>{style}</style></head>
<body><main class="{class}">
<header><strong><span class="brand" aria-hidden="true">{logo}</span>yolop</strong>{header}</header>
<article>{body}</article></main></body></html>"#
    )
}

pub fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
