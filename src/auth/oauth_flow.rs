use crate::web::html_escape;
use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use rand::RngExt;
use sha2::{Digest, Sha256};

/// Open `url` in the user's default browser. Shared by the interactive OAuth
/// login flows (Codex provider auth, MCP server auth).
pub fn open_browser(url: &str) -> Result<()> {
    // Detach the opener's stdio: a browser launcher that prints to the inherited
    // terminal (some `xdg-open` shims are chatty) would corrupt the TUI frame.
    let mut command = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    } else if cfg!(target_os = "windows") {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    let status = crate::exec::proc::detach_stdio(&mut command)
        .status()
        .context("open browser for login")?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("browser opener exited with {status}"))
    }
}

pub fn random_pkce_verifier() -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::rng();
    (0..64)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect()
}

pub fn random_token(bytes: usize) -> String {
    let mut data = vec![0u8; bytes];
    rand::rng().fill(data.as_mut_slice());
    base64_url(&data)
}

pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64_url(&digest)
}

pub fn base64_url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Keep provider error codes and untrusted callback data out of the browser copy.
pub(super) fn authorization_error(code: &str) -> &'static str {
    match code {
        "access_denied" => {
            "Access wasn’t granted. Check the account and permissions before trying again."
        }
        "expired_token" => "Your sign-in session expired. Start a new sign-in.",
        "temporarily_unavailable" | "server_error" => {
            "The provider is unavailable. Try again later."
        }
        _ => "The provider could not complete authorization.",
    }
}

pub fn callback_page(status: &str, message: &str, connection_label: &str) -> String {
    callback_page_with_details(status, message, connection_label, &[])
}

pub fn callback_page_with_details(
    status: &str,
    message: &str,
    connection_label: &str,
    details: &[(&str, &str)],
) -> String {
    let ok = status.starts_with("200");
    // Provider callbacks precede token exchange and may still require a save
    // in setup. Only MCP reports success after exchanging the code.
    let (headline, next, class) = if ok {
        (
            format!("{connection_label} authorization received"),
            "Return to Yolop to finish signing in. You can close this tab.",
            "notice",
        )
    } else {
        (
            format!("Couldn’t sign in to {connection_label}"),
            "Return to Yolop to try again. You can close this tab.",
            "notice error",
        )
    };
    let mut details_html = String::new();
    if !details.is_empty() {
        details_html.push_str("<dl class=\"details\">");
        for (label, value) in details {
            details_html.push_str("<div><dt>");
            details_html.push_str(&html_escape(label));
            details_html.push_str("</dt><dd>");
            details_html.push_str(&html_escape(value));
            details_html.push_str("</dd></div>");
        }
        details_html.push_str("</dl>");
    }
    let body = format!(
        r#"<h1>{}</h1><p>{}</p>{details_html}<div class="{class}">{next}</div>"#,
        html_escape(&headline),
        html_escape(message)
    );
    crate::web::page(&headline, "", &body, true, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_pkce_verifier_is_valid_length_and_charset() {
        let verifier = random_pkce_verifier();
        assert_eq!(verifier.len(), 64);
        assert!(
            verifier
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'.' | b'_' | b'~'))
        );
    }

    #[test]
    fn random_token_uses_unpadded_base64_url() {
        let token = random_token(32);
        assert!(!token.contains('='));
        assert!(!token.contains('+'));
        assert!(!token.contains('/'));
    }

    #[test]
    fn jwt_payload_decodes_middle_segment() {
        let payload = serde_json::json!({"sub": "user_123"});
        let token = format!(
            "header.{}.sig",
            base64_url(&serde_json::to_vec(&payload).unwrap())
        );
        assert_eq!(jwt_payload(&token), Some(payload));
    }

    #[test]
    fn html_escape_escapes_callback_message_characters() {
        assert_eq!(html_escape("<&>\"ok"), "&lt;&amp;&gt;&quot;ok");
    }

    #[test]
    fn authorization_errors_explain_recovery_without_echoing_the_query() {
        assert!(authorization_error("access_denied").contains("permissions"));
        assert!(authorization_error("expired_token").contains("expired"));
        assert!(!authorization_error("private-data").contains("private-data"));
    }

    #[test]
    fn callback_page_renders_connection_and_escapes_content() {
        let page = callback_page("200 OK", "Connected to <tools>.", "MCP server");

        assert!(page.contains(include_str!("../../logo.svg")));
        assert!(page.contains("MCP server authorization received"));
        assert!(page.contains("Connected to &lt;tools&gt;."));
        assert!(!page.contains("Connected to <tools>."));
        assert!(page.contains("Return to Yolop"));
        assert!(!page.contains("terminal"));
        let denied = callback_page("400 Bad Request", "Denied.", "MCP server");
        assert!(denied.contains("Return to Yolop to try again."));
    }

    #[test]
    fn callback_page_with_details_renders_server_and_escapes_values() {
        let page = callback_page_with_details(
            "200 OK",
            "MCP login complete.",
            "MCP server",
            &[("Server", "https://mcp.example.com/mcp")],
        );

        assert!(page.contains("MCP server authorization received"));
        assert!(page.contains("https://mcp.example.com/mcp"));
        assert!(page.contains("<dl class=\"details\">"));

        let plain = callback_page("200 OK", "MCP login complete.", "MCP server");
        assert!(!plain.contains("<dl class=\"details\">"));

        let escaped = callback_page_with_details(
            "200 OK",
            "MCP login complete.",
            "MCP server",
            &[("Server", "https://example.com/<mcp>&")],
        );
        assert!(escaped.contains("https://example.com/&lt;mcp&gt;&amp;"));
        assert!(!escaped.contains("https://example.com/<mcp>&"));
    }
}
