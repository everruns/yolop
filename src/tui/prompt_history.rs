//! Where composer prompt history lives between sessions.
//!
//! Recall and reverse search are tuika's [`InputHistory`]: Up and Down from the
//! composer's edge rows keep the draft and bring it back past the newest entry,
//! and `Ctrl+R` runs a reverse incremental search. tuika does no file I/O, so
//! this module is only the [`HistoryStore`] behind it.
//!
//! Entries persist in a JSONL file under the platform data dir (next to the
//! session logs). The file is a plain append log of `{"text": "..."}` lines;
//! startup reads it and keeps the most recent [`MAX_ENTRIES`]. Persistence is
//! best-effort: any I/O error degrades to in-memory history rather than
//! surfacing to the user, because losing composer recall must never block a
//! turn.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use tuika::components::{HistoryStore, InputHistory};

/// Keep recall bounded so a long-lived history file never slows startup. The
/// newest entries are the ones worth recalling.
const MAX_ENTRIES: usize = 1000;

/// In-memory history (no persistence), for tests and hosts without a data dir.
pub(crate) fn in_memory() -> InputHistory {
    InputHistory::new().with_limit(MAX_ENTRIES)
}

/// History seeded from, and appended to, the default data-dir log.
pub(crate) fn load() -> InputHistory {
    match default_history_path() {
        Some(path) => InputHistory::with_store(JsonlStore { path }).with_limit(MAX_ENTRIES),
        None => in_memory(),
    }
}

/// The append-only JSONL log.
struct JsonlStore {
    path: PathBuf,
}

impl HistoryStore for JsonlStore {
    fn load(&mut self) -> Vec<String> {
        read_entries(&self.path)
    }

    fn save(&mut self, entry: &str) {
        // Best-effort: create the parent dir and append one JSON line. Any error
        // is swallowed; recall still works for the rest of this session.
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let line = serde_json::json!({ "text": entry }).to_string();
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

/// Default persistence path: `<data_dir>/yolop/prompt_history.jsonl`, alongside
/// the per-session logs.
fn default_history_path() -> Option<PathBuf> {
    crate::config::paths::data_dir().map(|p| p.join("prompt_history.jsonl"))
}

/// Read `{"text": "..."}` lines from the log, skipping blank or malformed lines.
fn read_entries(path: &PathBuf) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(line)
            && let Some(serde_json::Value::String(text)) = obj.get("text")
            && !text.is_empty()
        {
            entries.push(text.clone());
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_round_trips_entries_through_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("history.jsonl");
        {
            let mut history =
                InputHistory::with_store(JsonlStore { path: path.clone() }).with_limit(MAX_ENTRIES);
            history.push("first");
            history.push("first"); // repeat of the newest: not stored
            history.push("multi\nline");
        }
        let history = InputHistory::with_store(JsonlStore { path }).with_limit(MAX_ENTRIES);
        assert_eq!(history.entries(), ["first", "multi\nline"]);
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        std::fs::write(&path, "not json\n\n{\"text\":\"ok\"}\n{\"text\":\"\"}\n").unwrap();
        assert_eq!(read_entries(&path), ["ok"]);
    }

    #[test]
    fn load_keeps_only_the_newest_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let lines: String = (0..MAX_ENTRIES + 5)
            .map(|i| format!("{{\"text\":\"p{i}\"}}\n"))
            .collect();
        std::fs::write(&path, lines).unwrap();
        let history = InputHistory::with_store(JsonlStore { path }).with_limit(MAX_ENTRIES);
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries()[0], "p5");
    }
}
