// Clipboard and terminal paste limits for the interactive TUI.
//
// A paste above `LARGE_PASTE_CHAR_THRESHOLD` characters becomes a tuika text
// chip in the composer (`[Pasted N chars]`): drawn as its label, edited as one
// character, and submitted as the full text. See `App::composer`.

/// Pastes longer than this become a chip instead of inline text.
pub const LARGE_PASTE_CHAR_THRESHOLD: usize = 1000;

/// Upper bound on a paste's size (512 KiB).
pub const MAX_PASTE_ATTACHMENT_BYTES: usize = 512 * 1024;

/// Normalize line endings from clipboard or terminal paste events.
pub fn normalize_pasted_text(pasted: &str) -> String {
    pasted.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_pasted_text_unifies_line_endings() {
        assert_eq!(normalize_pasted_text("a\r\nb\rc"), "a\nb\nc");
    }
}
