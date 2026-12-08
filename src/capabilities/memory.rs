//! Yolop's durable memory runs on everruns' `agent_memory` capability.
//!
//! Yolop mounts two stores into every session: `/memory/user` (global, in the
//! config dir beside `settings.toml`) and `/memory/agent` (this repository's
//! `.yolop/memory/`, resolved through the main checkout for worktrees). The
//! upstream capability owns the tools (`remember`, `recall`, `forget`,
//! `resolve`, `accept`), the memory card and the file format.
//!
//! What stays here:
//! - a one-time import of the earlier `MEMORY.md` (global) and
//!   `.yolop/memories.json` (repository) files into those stores, after which
//!   the old file is renamed to `*.imported`;
//! - the approval gate: every memory mutation, through the memory tools or a
//!   file tool writing under `/memory/`, asks the person first, as yolop's
//!   memory always did. Upstream has no such gate.
//!
//! See knowledge/specs/memory.md.

use crate::sandbox_approval::{ApprovalGate, ApprovalRequest, ApprovalScope};
use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use everruns_contracts::runtime::memory::{
    MemoryEntry, MemoryEntryKind, MemoryStoreKey, MemoryStoreScope, NewMemoryEntry, entry_path,
    render_entry_file,
};
use everruns_contracts::{ToolCall, ToolDefinition};
use everruns_core::tool_hooks::{PreToolUseDecision, PreToolUseHook};
use everruns_core::{Capability, CapabilityStatus, ToolContext};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) use everruns_core::builtins::agent_memory::{
    AGENT_MEMORY_CAPABILITY_ID, AgentMemoryCapability,
};

/// Capability id of the yolop memory approval gate.
pub(crate) const MEMORY_APPROVAL_CAPABILITY_ID: &str = "yolop_memory_approval";
/// The capability id earlier yolop sessions retained; upstream aliases it.
pub(crate) const LEGACY_MEMORY_CAPABILITY_ID: &str = "memory";

/// The earlier global memory file, beside `settings.toml`.
const LEGACY_GLOBAL_FILE: &str = "MEMORY.md";
/// The earlier repository memory file, under the repository's `.yolop/`.
const LEGACY_REPOSITORY_FILE: &str = "memories.json";
/// Tools of `agent_memory` that change memory.
const MUTATING_TOOLS: &[&str] = &["remember", "forget", "resolve", "accept"];
/// Where the stores are mounted in the session filesystem.
const MEMORY_MOUNT: &str = "/memory";

/// The global (`user`) store directory, beside `settings.toml`.
pub(crate) fn user_memory_dir(settings_path: &Path) -> PathBuf {
    settings_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("memory")
}

/// The repository (`agent`) store directory under `<repo>/.yolop/`.
pub(crate) fn repository_memory_dir(repository_root: &Path) -> PathBuf {
    repository_root.join(".yolop").join("memory")
}

/// The stores to mount, as `(name, directory)`. Each directory is created
/// owner-only and the earlier memory file imported into it once. Both steps
/// are best effort: a failed import is logged and retried on the next start,
/// and a store whose directory cannot be created is left unmounted, so a
/// damaged memory file never stops a session from starting.
pub(crate) fn prepare_stores(
    settings_path: &Path,
    repository_root: &Path,
) -> Vec<(&'static str, PathBuf)> {
    let config_dir = settings_path.parent().unwrap_or_else(|| Path::new("."));
    let stores = [
        (
            "user",
            user_memory_dir(settings_path),
            config_dir.join(LEGACY_GLOBAL_FILE),
            MemoryStoreScope::User,
        ),
        (
            "agent",
            repository_memory_dir(repository_root),
            repository_root.join(".yolop").join(LEGACY_REPOSITORY_FILE),
            MemoryStoreScope::Agent,
        ),
    ];
    let mut ready = Vec::new();
    for (name, dir, legacy, scope) in stores {
        if let Err(error) = create_private_dir(&dir) {
            tracing::warn!(store = name, error = %format!("{error:#}"), "memory store unavailable");
            continue;
        }
        if let Err(error) = import_legacy_file(&legacy, &dir, scope) {
            tracing::warn!(
                file = %legacy.display(),
                error = %format!("{error:#}"),
                "earlier memory not imported; will retry next start"
            );
        }
        ready.push((name, dir));
    }
    ready
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict {}", dir.display()))?;
    }
    Ok(())
}

/// Import an earlier `MEMORY.md`-format file into `store` as note entries,
/// one per memory, then rename it to `<name>.imported`. Existing entry files
/// are never overwritten, so a retried import after a crash is harmless.
/// Returns how many entries were written.
pub(crate) fn import_legacy_file(
    legacy: &Path,
    store: &Path,
    scope: MemoryStoreScope,
) -> Result<usize> {
    let content = match std::fs::read_to_string(legacy) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).with_context(|| format!("read {}", legacy.display())),
    };
    let mut written = 0;
    for memory in parse(&content) {
        let entry = NewMemoryEntry {
            kind: MemoryEntryKind::Note,
            subject: Some(memory.title.clone()),
            statement: memory.body.clone(),
            quote: None,
            source: None,
            occurred_at: Some(memory.created),
        };
        let base = entry_path(&entry, memory.created, false);
        // An entry already at that path is either this memory from an earlier,
        // interrupted import (same content: done) or a different entry (keep
        // both under a numbered name). Nothing is dropped, so the old file can
        // be retired once every memory has a file.
        let mut attempt = 1;
        loop {
            let relative = if attempt == 1 {
                base.clone()
            } else {
                format!("{}-{attempt}.md", base.trim_end_matches(".md"))
            };
            let file = render_entry_file(&MemoryEntry {
                store: MemoryStoreKey::scope(scope),
                path: relative.clone(),
                kind: entry.kind,
                subject: entry.subject.clone(),
                statement: entry.statement.clone(),
                quote: None,
                source: None,
                occurred_at: memory.created,
                recorded_at: memory.updated,
                recorded_by: "person".to_string(),
                resolved_at: None,
                resolution: None,
                proposed: false,
            });
            let target = store.join(relative.trim_start_matches('/'));
            if let Some(parent) = target.parent() {
                create_private_dir(parent)?;
            }
            match write_private(&target, &file) {
                Ok(()) => {
                    written += 1;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if std::fs::read_to_string(&target).is_ok_and(|existing| existing == file) {
                        break;
                    }
                    attempt += 1;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("write {}", target.display()));
                }
            }
        }
    }
    let mut imported = legacy.as_os_str().to_owned();
    imported.push(".imported");
    std::fs::rename(legacy, &imported)
        .with_context(|| format!("retire imported {}", legacy.display()))?;
    Ok(written)
}

fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

// ---------- approval ----------

/// Puts every memory mutation to the person before it runs.
pub(crate) struct MemoryApprovalCapability {
    pub(crate) gate: Arc<ApprovalGate>,
}

#[async_trait]
impl Capability for MemoryApprovalCapability {
    fn id(&self) -> &str {
        MEMORY_APPROVAL_CAPABILITY_ID
    }

    fn name(&self) -> &str {
        "Memory approval"
    }

    fn description(&self) -> &str {
        "Asks the person before durable memory is written, changed or deleted."
    }

    fn status(&self) -> CapabilityStatus {
        CapabilityStatus::Available
    }

    fn category(&self) -> Option<&str> {
        Some("Safety")
    }

    fn is_guardrail(&self) -> bool {
        true
    }

    fn pre_tool_use_hooks(&self) -> Vec<Arc<dyn PreToolUseHook>> {
        vec![Arc::new(MemoryApprovalHook {
            gate: self.gate.clone(),
        })]
    }
}

struct MemoryApprovalHook {
    gate: Arc<ApprovalGate>,
}

/// Whether `tool_call` changes memory: one of the mutating memory tools, or
/// any other tool (file writes, edits, moves, deletes) naming a path under
/// `/memory`. Reads are left alone.
pub(crate) fn mutates_memory(tool_call: &ToolCall) -> bool {
    if MUTATING_TOOLS.contains(&tool_call.name.as_str()) {
        return true;
    }
    if is_read_only_tool(&tool_call.name) {
        return false;
    }
    path_arguments_name_memory(&tool_call.arguments)
}

fn path_arguments_name_memory(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            (is_path_key(key) && names_memory_path(value)) || path_arguments_name_memory(value)
        }),
        Value::Array(items) => items.iter().any(path_arguments_name_memory),
        _ => false,
    }
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "recall"
            | "read_file"
            | "read_many_files"
            | "list_directory"
            | "grep_files"
            | "glob"
            | "stat_file"
    )
}

/// Argument keys that name a location, as opposed to content or free text.
fn is_path_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("path")
        || key.contains("file")
        || key.contains("dir")
        || matches!(
            key.as_str(),
            "from" | "to" | "source" | "destination" | "target" | "src" | "dest"
        )
}

fn names_memory_path(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            trimmed == MEMORY_MOUNT || trimmed.starts_with("/memory/")
        }
        Value::Array(items) => items.iter().any(names_memory_path),
        Value::Object(map) => map.values().any(names_memory_path),
        _ => false,
    }
}

#[async_trait]
impl PreToolUseHook for MemoryApprovalHook {
    async fn before_exec(
        &self,
        tool_call: ToolCall,
        _tool_def: &ToolDefinition,
        _context: &ToolContext,
    ) -> PreToolUseDecision {
        if !mutates_memory(&tool_call) {
            return PreToolUseDecision::Continue(tool_call);
        }
        let request = ApprovalRequest {
            command: format!("{} memory: {}", tool_call.name, tool_call.arguments),
            reason: format!("{} durable memory", tool_call.name),
            scope: ApprovalScope::Memory,
        };
        if self.gate.approve(request).await {
            PreToolUseDecision::Continue(tool_call)
        } else {
            PreToolUseDecision::Block {
                reason: "memory change was not approved".to_string(),
                user_message: Some(format!(
                    "Denied `{}`: memory change not approved.",
                    tool_call.name
                )),
                tool_call,
            }
        }
    }
}

// ---------- earlier MEMORY.md format ----------

/// One durable memory: a titled, timestamped note. `title` doubles as the
/// memory's human description and is what search boosts and disclosure shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Memory {
    pub id: String,
    pub title: String,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub body: String,
}

/// Generate a short, unique-within-store id like `m-1a2b3c`.
fn generate_id(existing: &[Memory], seed: &str, now: DateTime<Utc>) -> String {
    use std::hash::{Hash, Hasher};
    let mut counter: u64 = 0;
    loop {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        seed.hash(&mut hasher);
        now.timestamp_nanos_opt().unwrap_or(0).hash(&mut hasher);
        counter.hash(&mut hasher);
        let id = format!("m-{:06x}", hasher.finish() & 0xFFFFFF);
        if !existing.iter().any(|m| m.id == id) {
            return id;
        }
        counter += 1;
    }
}

/// Parse the structured `MEMORY.md` into memories. Robust by design:
/// - Section boundaries are `## ` headings *anchored* by the `<!-- id: … -->`
///   metadata line we always write directly beneath them. This keeps round-trips
///   lossless even when a memory body itself contains a `## ` markdown heading:
///   such a body line is not metadata-anchored, so it stays in the body.
/// - If no heading is anchored (a hand-authored file), every `## ` is treated as
///   a boundary, and a missing metadata comment gets a generated id / `now`.
/// - A legacy flat-bullet file (no `## ` sections) is imported wholesale as a
///   single "Imported notes" memory so an upgrade never loses a user's notes.
fn parse(content: &str) -> Vec<Memory> {
    let lines: Vec<&str> = content.lines().collect();
    let is_heading = |l: &str| l.starts_with("## ");
    // Prefer metadata-anchored headings so a `## ` line inside a body never
    // splits a memory. Fall back to every heading only when nothing is anchored.
    let anchored: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| {
            is_heading(l)
                && lines
                    .get(i + 1)
                    .map(|n| looks_like_metadata(n))
                    .unwrap_or(false)
        })
        .map(|(i, _)| i)
        .collect();
    let heads: Vec<usize> = if anchored.is_empty() {
        lines
            .iter()
            .enumerate()
            .filter(|(_, l)| is_heading(l))
            .map(|(i, _)| i)
            .collect()
    } else {
        anchored
    };

    if heads.is_empty() {
        return import_legacy(&lines);
    }

    let mut memories = Vec::new();
    for (n, &start) in heads.iter().enumerate() {
        let end = heads.get(n + 1).copied().unwrap_or(lines.len());
        let title = lines[start].trim_start_matches("## ").trim().to_string();
        let mut id = None;
        let mut created = None;
        let mut updated = None;
        let mut body_lines: Vec<&str> = Vec::new();
        for &line in &lines[start + 1..end] {
            // Only consume a comment as metadata when it actually looks like our
            // metadata line; a hand-authored body that opens with an unrelated
            // HTML comment is kept verbatim rather than silently dropped.
            if id.is_none() && created.is_none() && updated.is_none() && looks_like_metadata(line) {
                let (i, c, u) = parse_meta(line.trim());
                id = i;
                created = c;
                updated = u;
                continue;
            }
            body_lines.push(line);
        }
        let body = body_lines.join("\n").trim().to_string();
        let now = Utc::now();
        let created = created.unwrap_or_else(|| updated.unwrap_or(now));
        let updated = updated.unwrap_or(created);
        let id = id.unwrap_or_else(|| generate_id(&memories, &title, created));
        memories.push(Memory {
            id,
            title,
            created,
            updated,
            body,
        });
    }
    memories
}

/// Parse a `<!-- id: … · created: … · updated: … -->` metadata line. Each field
/// is optional and order-independent.
fn parse_meta(comment: &str) -> (Option<String>, Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let inner = comment
        .trim_start_matches("<!--")
        .trim_end_matches("-->")
        .trim();
    let mut id = None;
    let mut created = None;
    let mut updated = None;
    for part in inner.split('·') {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "id" => id = (!value.is_empty()).then(|| value.to_string()),
            "created" => created = parse_ts(value),
            "updated" => updated = parse_ts(value),
            _ => {}
        }
    }
    (id, created, updated)
}

fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Whether a line is one of our memory metadata comments: an HTML comment that
/// actually carries id/created/updated, not just any `<!-- … -->`.
fn looks_like_metadata(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("<!--")
        && t.ends_with("-->")
        && (t.contains("id:") || t.contains("created:") || t.contains("updated:"))
}

/// Import a pre-structure file (flat bullets, free text) as one memory so an
/// upgrade is lossless. Only the generated file header is dropped: a leading
/// `# yolop memory` title and a leading HTML comment block (e.g. the header
/// comment). Everything after the header, including any user headings, is kept
/// verbatim. Returns empty when nothing but a header remains.
fn import_legacy(lines: &[&str]) -> Vec<Memory> {
    let mut i = 0;
    loop {
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        // Drop only the known generated H1 title, never an arbitrary `#` line.
        if lines
            .get(i)
            .map(|l| l.trim().eq_ignore_ascii_case("# yolop memory"))
            .unwrap_or(false)
        {
            i += 1;
            continue;
        }
        // Drop a leading HTML comment block (single- or multi-line).
        if lines.get(i).map(|l| l.trim_start().starts_with("<!--")) == Some(true) {
            while i < lines.len() {
                let closes = lines[i].contains("-->");
                i += 1;
                if closes {
                    break;
                }
            }
            continue;
        }
        break;
    }
    let body = lines[i..].join("\n").trim().to_string();
    if body.is_empty() {
        return Vec::new();
    }
    let now = Utc::now();
    vec![Memory {
        id: generate_id(&[], "imported notes", now),
        title: "Imported notes".to_string(),
        created: now,
        updated: now,
        body,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments,
        }
    }

    #[test]
    fn memory_tools_and_memory_paths_need_approval_but_reads_do_not() {
        assert!(mutates_memory(&call("remember", json!({}))));
        assert!(mutates_memory(&call("forget", json!({"path": "x"}))));
        assert!(mutates_memory(&call(
            "write_file",
            json!({"path": "/memory/user/notes/a.md", "content": "x"})
        )));
        assert!(mutates_memory(&call(
            "move_file",
            json!({"source": "/workspace/a.md", "destination": "/memory/agent/notes/a.md"})
        )));
        assert!(mutates_memory(&call(
            "apply_edits",
            json!({"edits": [{"file_path": "/memory/user/notes/a.md"}]})
        )));
        // Content that merely mentions a memory path is not a memory write.
        assert!(!mutates_memory(&call(
            "write_file",
            json!({"path": "/workspace/notes.md", "content": "/memory/user/notes/a.md"})
        )));
        assert!(!mutates_memory(&call(
            "read_many_files",
            json!({"paths": ["/memory/user/notes/a.md"]})
        )));
        assert!(!mutates_memory(&call("recall", json!({"query": "x"}))));
        assert!(!mutates_memory(&call(
            "read_file",
            json!({"path": "/memory/user/notes/a.md"})
        )));
        assert!(!mutates_memory(&call(
            "write_file",
            json!({"path": "/workspace/memory/a.md"})
        )));
    }

    #[test]
    fn import_turns_each_memory_into_a_note_and_retires_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("MEMORY.md");
        std::fs::write(
            &legacy,
            "# yolop memory\n\n\
             ## Prefer terse answers\n\
             <!-- id: m-1 · created: 2026-06-13T03:54:00Z · updated: 2026-06-14T03:54:00Z -->\n\n\
             The user prefers terse answers.\n\n\
             ## Run cargo fmt\n\
             <!-- id: m-2 · created: 2026-06-15T03:54:00Z · updated: 2026-06-15T03:54:00Z -->\n\n\
             Always run cargo fmt before committing.\n",
        )
        .unwrap();
        let store = dir.path().join("memory");
        create_private_dir(&store).unwrap();
        assert_eq!(
            import_legacy_file(&legacy, &store, MemoryStoreScope::User).unwrap(),
            2
        );
        assert!(!legacy.exists());
        assert!(dir.path().join("MEMORY.md.imported").exists());
        let note = store.join("notes/2026-06-13-prefer-terse-answers.md");
        let text = std::fs::read_to_string(&note).unwrap();
        let parsed = everruns_contracts::runtime::memory::parse_entry_file(
            &MemoryStoreKey::scope(MemoryStoreScope::User),
            "/notes/2026-06-13-prefer-terse-answers.md",
            &text,
        )
        .expect("entry parses");
        assert_eq!(parsed.kind, MemoryEntryKind::Note);
        // Upstream normalizes subjects; the title survives case-insensitively.
        assert!(
            parsed
                .subject
                .as_deref()
                .is_some_and(|subject| subject.eq_ignore_ascii_case("Prefer terse answers"))
        );
        assert_eq!(parsed.statement, "The user prefers terse answers.");
        // A second run finds nothing to import.
        assert_eq!(
            import_legacy_file(&legacy, &store, MemoryStoreScope::User).unwrap(),
            0
        );
    }

    #[test]
    fn a_colliding_entry_is_kept_and_the_memory_imported_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("memory");
        let legacy = dir.path().join("MEMORY.md");
        let body = "## Title\n<!-- id: m-1 · created: 2026-06-13T03:54:00Z -->\n\nold body\n";
        std::fs::write(&legacy, body).unwrap();
        let existing = store.join("notes/2026-06-13-title.md");
        std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
        std::fs::write(&existing, "kept").unwrap();
        assert_eq!(
            import_legacy_file(&legacy, &store, MemoryStoreScope::User).unwrap(),
            1
        );
        assert_eq!(std::fs::read_to_string(existing).unwrap(), "kept");
        let beside = std::fs::read_to_string(store.join("notes/2026-06-13-title-2.md")).unwrap();
        assert!(beside.contains("old body"), "{beside}");
        assert!(!legacy.exists());
    }

    #[test]
    fn an_interrupted_import_resumes_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("memory");
        let legacy = dir.path().join("MEMORY.md");
        let body = "## Title\n<!-- id: m-1 · created: 2026-06-13T03:54:00Z -->\n\nold body\n";
        std::fs::write(&legacy, body).unwrap();
        import_legacy_file(&legacy, &store, MemoryStoreScope::User).unwrap();
        // The rename did not happen (crash): the same file imports again.
        std::fs::rename(dir.path().join("MEMORY.md.imported"), &legacy).unwrap();
        assert_eq!(
            import_legacy_file(&legacy, &store, MemoryStoreScope::User).unwrap(),
            0
        );
        assert_eq!(std::fs::read_dir(store.join("notes")).unwrap().count(), 1);
    }

    #[test]
    fn an_unreadable_import_does_not_stop_the_stores() {
        let config = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        // A directory where the file should be cannot be read as text.
        std::fs::create_dir(config.path().join("MEMORY.md")).unwrap();
        let stores = prepare_stores(&config.path().join("settings.toml"), repo.path());
        assert_eq!(
            stores.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ["user", "agent"]
        );
    }

    #[test]
    fn prepare_stores_imports_both_files_into_their_stores() {
        let config = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join("MEMORY.md"), "- flat legacy note\n").unwrap();
        std::fs::create_dir_all(repo.path().join(".yolop")).unwrap();
        std::fs::write(
            repo.path().join(".yolop/memories.json"),
            "## Repo fact\n<!-- id: m-9 · created: 2026-06-13T03:54:00Z -->\n\nUses nextest.\n",
        )
        .unwrap();
        let stores = prepare_stores(&config.path().join("settings.toml"), repo.path());
        let (user, agent) = (stores[0].1.clone(), stores[1].1.clone());
        assert_eq!(user, config.path().join("memory"));
        assert_eq!(agent, repo.path().join(".yolop/memory"));
        assert_eq!(std::fs::read_dir(user.join("notes")).unwrap().count(), 1);
        assert!(agent.join("notes/2026-06-13-repo-fact.md").exists());
    }
}
