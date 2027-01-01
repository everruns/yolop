//! ACP cursors point immediately before a visible user input. Only native
//! checkpoint boundaries qualify, never a guessed index in the transcript.
use super::*;
use crate::session_state::checkpoint::RestoreMode;
use everruns::hosting::SessionHosting;
use everruns_core::{EventData, RuntimeMessage, RuntimeMessageRole};

type RpcResult<T> = Result<T, agent_client_protocol::Error>;

impl Session {
    pub(super) async fn announce_cursors(&self, peer: &Peer, replay: bool) {
        let features = self.view.features;
        if !features.cursors || (!replay && matches!(peer.link, PeerLink::V1(_))) {
            return;
        }
        let Ok(events) = self
            .handles
            .host
            .session_events(self.handles.session_id)
            .await
        else {
            return;
        };
        let checkpoints = self.handles.checkpoints.active_boundaries();
        let mut announced = self.cursors.lock().unwrap();
        if replay {
            announced.clear();
        }
        for event in events {
            let EventData::InputMessage(input) = event.data else {
                continue;
            };
            if input.message.role != RuntimeMessageRole::User
                || input.message.is_turn_continuation()
            {
                continue;
            }
            let Some(checkpoint) = event.sequence.and_then(|seq| checkpoints.get(&seq)) else {
                continue;
            };
            if announced.contains_key(checkpoint) {
                continue;
            }
            let id = input.message.id.to_string();
            let mut caps =
                wire::CursorCapabilities::new().fork(wire::CursorForkCapabilities::new());
            if features.rewind {
                caps = caps.rewind(wire::CursorRewindCapabilities::new());
            }
            let anchor = wire::CursorAnchor::UserMessage(wire::CursorMessageAnchor::new(
                id.clone(),
                wire::CursorAnchorPosition::Before,
            ));
            peer.session_update(
                &self.acp_id,
                SessionUpdate::CursorUpdate(
                    wire::CursorUpdate::new(checkpoint.clone())
                        .anchor(anchor)
                        .capabilities(caps),
                ),
            );
            announced.insert(checkpoint.clone(), id);
        }
    }

    fn cursor(&self, id: &str) -> RpcResult<String> {
        self.cursors
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| invalid_params("unknown or stale cursor"))
    }

    pub(super) async fn rewind(&self, peer: &Peer, cursor: String) -> RpcResult<()> {
        if !self.view.features.rewind {
            return Err(invalid_params("client did not negotiate rewind"));
        }
        self.cursor(&cursor)?;
        if let PeerLink::V2(link) = &peer.link {
            link.cancel_pending(&self.acp_id);
        }
        self.trigger_cancel();
        let _turn = self.turn_lock.lock().await;
        self.cursor(&cursor)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(invalid_params("closed session"));
        }
        // The checkpoint controller rejects restore with active tasks. Never
        // cancel unrelated work that predates this cursor.
        let manager = &self.handles.checkpoints;
        let boundary = manager
            .list()
            .into_iter()
            .find(|c| c.id == cursor)
            .ok_or_else(|| invalid_params("stale cursor"))?;
        v2::stop_tasks(self, Some(boundary.created_at)).await?;
        let preview = manager
            .prepare_rewind(&cursor, RestoreMode::Conversation)
            .map_err(|e| invalid_params(e.to_string()))?;
        manager
            .confirm(&preview.token)
            .await
            .map_err(|e| internal_error(e.to_string()))?;
        let active = manager.active_boundaries();
        self.cursors
            .lock()
            .unwrap()
            .retain(|key, _| active.values().any(|id| id == key));
        peer.session_update(
            &self.acp_id,
            SessionUpdate::SessionRewound(wire::SessionRewound::new(cursor)),
        );
        Ok(())
    }

    async fn conversation(&self, cursor: Option<String>) -> RpcResult<Vec<RuntimeMessage>> {
        let _turn = self
            .turn_lock
            .try_lock()
            .map_err(|_| invalid_params("session is busy"))?;
        let until = cursor.as_deref().map(|id| self.cursor(id)).transpose()?;
        let mut messages = self
            .handles
            .host
            .messages(self.handles.session_id)
            .await
            .map_err(|e| internal_error(e.to_string()))?;
        if let Some(id) = until {
            let boundary = messages
                .iter()
                .position(|m| m.id.to_string() == id)
                .ok_or_else(|| invalid_params("stale cursor"))?;
            messages.truncate(boundary);
        }
        // The native seed API accepts conversation only. Do not carry over
        // tool calls without results, provider state, control flags or receipts.
        let history: Vec<_> = messages
            .into_iter()
            .filter_map(|m| {
                if m.is_turn_continuation() {
                    return None;
                }
                let mut copy = match m.role {
                    RuntimeMessageRole::User => RuntimeMessage::user(""),
                    RuntimeMessageRole::Agent => RuntimeMessage::assistant(""),
                    _ => return None,
                };
                copy.content = m
                    .content
                    .into_iter()
                    .filter(|part| matches!(part, ContentPart::Text(_) | ContentPart::Image(_)))
                    .collect();
                (!copy.content.is_empty()).then_some(copy)
            })
            .collect();
        if history.len() > 4096
            || serde_json::to_vec(&history)
                .map_err(|e| internal_error(e.to_string()))?
                .len()
                > 4 * 1024 * 1024
        {
            return Err(invalid_params("fork exceeds native conversation limits"));
        }
        Ok(history)
    }
}

pub(super) async fn fork<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    peer: &Arc<Peer>,
    source: String,
    cursor: Option<String>,
    cwd: PathBuf,
    mcp: ScopedMcpServers,
    mut extras: SessionExtras,
) -> RpcResult<Arc<Session>> {
    let parent = server
        .session(&source)
        .ok_or_else(|| invalid_params("load the source session before forking"))?;
    let history = parent.conversation(cursor).await?;
    let view = Presentation::attach(*server.features.lock().unwrap(), &mut extras);
    let built = server
        .factory
        .build(cwd, None, mcp, server.questioner(peer), extras)
        .await
        .map_err(|e| internal_error(e.to_string()))?;
    let host = &built.handles.host;
    if !history.is_empty() {
        let inserted = host
            .profile
            .seed_history(built.handles.session_id, uuid::Uuid::new_v4(), history)
            .await
            .map_err(|e| internal_error(e.to_string()))?;
        if !inserted {
            return Err(internal_error("fork destination is not empty"));
        }
        host.synchronize()
            .await
            .map_err(|e| internal_error(e.to_string()))?;
    }
    let id = register_session(server, peer, built, view);
    server
        .session(&id)
        .ok_or_else(|| internal_error("fork was not registered"))
}
