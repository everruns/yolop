//! Client-specific projections. Keep filesystem access outside the event translator.
use super::v2::activity::{self, Snapshot};
use super::*;
use crate::exec::worktree::WorktreeManager;
use agent_client_protocol::v1::schema as wire;
use everruns_core::EventData;
use std::sync::OnceLock;

#[derive(Clone, Copy, Default)]
pub(super) struct Features {
    pub notices: bool,
    pub compaction: bool,
    pub plans: bool,
    pub cursors: bool,
    pub rewind: bool,
    pub children: bool,
    pub paseo: bool,
}

#[derive(Default)]
pub(super) struct Presentation {
    pub features: Features,
    pub worktree: OnceLock<Arc<WorktreeManager>>,
    pub quiet: AtomicBool,
    pub live_children: AtomicBool,
    snapshots: StdMutex<HashMap<String, Vec<(PathBuf, Snapshot)>>>,
    compaction: StdMutex<Option<String>>,
}

impl Presentation {
    pub fn attach(features: Features, extras: &mut SessionExtras) -> Arc<Self> {
        let view = Arc::new(Self {
            features,
            ..Default::default()
        });
        if extras.tool_observer.is_none() {
            let weak = Arc::downgrade(&view);
            extras.tool_observer = Some(Arc::new(move |_, call| {
                let Some(view) = weak.upgrade() else { return };
                let Some(tree) = view.worktree.get() else {
                    return;
                };
                let root = tree.active_root();
                if let Some(paths) = activity::edited_paths(&call.name, &call.arguments, &root) {
                    let snapshots = paths
                        .into_iter()
                        .take(32)
                        .filter_map(|path| Some((path.clone(), snapshot(&root, &path)?)))
                        .collect();
                    view.snapshots
                        .lock()
                        .unwrap()
                        .insert(call.id.clone(), snapshots);
                }
            }));
        }
        use crate::runtime::ClientSystemPrompt;
        if !matches!(extras.system_prompt, Some(ClientSystemPrompt::Override(_))) {
            let mut text = String::from(
                "In editor chat, use Markdown tables for comparisons or verification reports when useful. Separate checked results from pending checks. Use fenced mermaid for architecture, flows or state transitions when clearer than prose. Link relevant workspace artifacts with Markdown links. Keep progress concise and explain long waits. Use write_todos for task status. If structured questions are unavailable, ask a concise question in chat with options and wait before dependent work. Never infer consent from a declined form.",
            );
            if features.paseo {
                text.push_str(" In Paseo, use the connected Paseo MCP tools when asked to coordinate across existing agents or workspaces. Discover targets first, distinguish queued messages from completed work and verify replies. Do not contact other agents without authorization.");
            }
            if let Some(ClientSystemPrompt::Append(client)) = extras.system_prompt.take() {
                text.push_str("\n\n");
                text.push_str(&client);
            }
            extras.system_prompt = Some(ClientSystemPrompt::Append(text));
        }
        view
    }

    fn diffs(&self, id: &str) -> Vec<wire::ToolCallContent> {
        let Some(files) = self.snapshots.lock().unwrap().remove(id) else {
            return vec![];
        };
        let root = self.worktree.get().unwrap().active_root();
        let mut remaining = 2 * 1024 * 1024;
        files
            .into_iter()
            .filter_map(|(path, before)| {
                let after = snapshot(&root, &path)?;
                if before == after {
                    return None;
                }
                let old = match before {
                    Snapshot::Text(t) => Some(t),
                    Snapshot::Missing => None,
                    _ => return None,
                };
                let new = match after {
                    Snapshot::Text(t) => t,
                    Snapshot::Missing => String::new(),
                    _ => return None,
                };
                remaining =
                    usize::checked_sub(remaining, old.as_ref().map_or(0, String::len) + new.len())?;
                Some(wire::Diff::new(path, new).old_text(old).into())
            })
            .collect()
    }

    pub fn enrich(&self, update: &mut SessionUpdate) {
        match update {
            SessionUpdate::ToolCall(call) => {
                let Some(root) = self.worktree.get().map(|tree| tree.active_root()) else {
                    return;
                };
                let Some(args) = &call.raw_input else { return };
                let name = call.name.as_deref().unwrap_or_default();
                let paths = activity::edited_paths(name, args, &root).unwrap_or_else(|| {
                    if matches!(
                        name,
                        "read_file" | "grep" | "grep_files" | "list_directory" | "search_files"
                    ) {
                        args["path"]
                            .as_str()
                            .map(|p| activity::resolve(&root, p))
                            .into_iter()
                            .collect()
                    } else {
                        vec![]
                    }
                });
                let line = args["start_line"]
                    .as_u64()
                    .or_else(|| args["line"].as_u64())
                    .or_else(|| {
                        if name == "read_file" {
                            args["offset"].as_u64()?.checked_add(1)
                        } else {
                            None
                        }
                    })
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0);
                call.locations = paths
                    .into_iter()
                    .filter(|p| {
                        p.starts_with(&root)
                            && !p.components().any(|c| c == std::path::Component::ParentDir)
                    })
                    .map(|p| wire::ToolCallLocation::new(p).line(line))
                    .collect();
            }
            SessionUpdate::ToolCallUpdate(call)
                if call.fields.status == Some(protocol::ToolCallStatus::Completed) =>
            {
                if let Some(hits) = call
                    .fields
                    .raw_output
                    .as_ref()
                    .and_then(|r| r["matches"].as_array())
                    && let Some(tree) = self.worktree.get()
                {
                    let root = tree.active_root();
                    let locations = hits
                        .iter()
                        .filter_map(|hit| {
                            let path = activity::resolve(&root, hit["path"].as_str()?);
                            let line = u32::try_from(hit["line"].as_u64()?).ok()?;
                            (path.starts_with(&root)
                                && !path
                                    .components()
                                    .any(|c| c == std::path::Component::ParentDir))
                            .then(|| wire::ToolCallLocation::new(path).line(line))
                        })
                        .collect::<Vec<_>>();
                    if !locations.is_empty() {
                        call.fields.locations = Some(locations);
                    }
                }
                let diffs = self.diffs(&call.tool_call_id.to_string());
                if !diffs.is_empty() {
                    call.fields
                        .content
                        .get_or_insert_default()
                        .splice(..0, diffs);
                }
            }
            SessionUpdate::ToolCallUpdate(call)
                if call.fields.status == Some(protocol::ToolCallStatus::Failed) =>
            {
                self.snapshots
                    .lock()
                    .unwrap()
                    .remove(&call.tool_call_id.to_string());
            }
            _ => {}
        }
    }

    pub fn finish_turn(&self) -> Option<SessionUpdate> {
        self.snapshots.lock().unwrap().clear();
        let id = self.compaction.lock().unwrap().take()?;
        Some(SessionUpdate::CompactionUpdate(
            wire::CompactionUpdate::new(id, wire::CompactionStatus::Cancelled),
        ))
    }

    pub fn activity(
        &self,
        event: &everruns_core::Event,
        model: &ModelState,
    ) -> Option<SessionUpdate> {
        if let Some(used) = crate::event_usage::context_tokens_for_event(event) {
            let size = crate::event_usage::context_window(model)?;
            return Some(SessionUpdate::UsageUpdate(wire::UsageUpdate::new(
                used.into(),
                size.into(),
            )));
        }
        if !self.features.compaction {
            return None;
        }
        let mut current = self.compaction.lock().unwrap();
        let update = match &event.data {
            EventData::ContextCompacting(_) => wire::CompactionUpdate::new(
                current.get_or_insert_with(|| event.id.to_string()).clone(),
                wire::CompactionStatus::InProgress,
            ),
            EventData::ContextCompactionFailed(data) => wire::CompactionUpdate::new(
                current.take().unwrap_or_else(|| event.id.to_string()),
                wire::CompactionStatus::Failed,
            )
            .error(data.error.clone()),
            EventData::ContextCompactionSkipped(_) => {
                wire::CompactionUpdate::new(current.take()?, wire::CompactionStatus::Cancelled)
            }
            EventData::ContextCompacted(data) => wire::CompactionUpdate::new(
                current.take().unwrap_or_else(|| event.id.to_string()),
                wire::CompactionStatus::Completed,
            )
            .summary(vec![protocol::text_block(format!(
                "Context compacted from {} to {} messages.",
                data.messages_before, data.messages_after
            ))]),
            _ => return None,
        };
        Some(SessionUpdate::CompactionUpdate(update))
    }
}

// Never treat permission errors, symlinks or oversized files as empty files.
fn snapshot(root: &std::path::Path, path: &std::path::Path) -> Option<Snapshot> {
    use std::io::Read;
    let relative = path.strip_prefix(root).ok()?;
    let mut current = root.to_owned();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return None;
        }
        current.push(part);
        match current.symlink_metadata() {
            Ok(m) if m.is_symlink() => return None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Snapshot::Missing),
            Err(_) => return None,
            _ => {}
        }
    }
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > 1048576 {
        return None;
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(1048577)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 1048576 && !text.contains('\0')).then_some(Snapshot::Text(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ClientSystemPrompt;

    #[test]
    fn editor_guidance_preserves_client_override_and_scopes_paseo() {
        let mut extras = SessionExtras::default();
        Presentation::attach(Features::default(), &mut extras);
        let Some(ClientSystemPrompt::Append(text)) = extras.system_prompt else {
            panic!()
        };
        assert!(text.contains("mermaid") && !text.contains("Paseo"));
        let mut extras = SessionExtras {
            system_prompt: Some(ClientSystemPrompt::Override("keep".into())),
            ..Default::default()
        };
        Presentation::attach(
            Features {
                paseo: true,
                ..Default::default()
            },
            &mut extras,
        );
        assert_eq!(
            extras.system_prompt,
            Some(ClientSystemPrompt::Override("keep".into()))
        );
    }

    #[test]
    fn snapshots_reject_binary_oversize_and_parent_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = root.join("file");
        assert!(matches!(snapshot(root, &path), Some(Snapshot::Missing)));
        std::fs::write(&path, "a\0b").unwrap();
        assert!(snapshot(root, &path).is_none());
        std::fs::write(&path, vec![b'x'; 1048577]).unwrap();
        assert!(snapshot(root, &path).is_none());
        assert!(snapshot(root, &root.join("../other")).is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root, root.join("link")).unwrap();
            assert!(snapshot(root, &root.join("link/missing")).is_none());
        }
    }
}
