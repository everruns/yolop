//! Hold prompts in receive order until native admission commits. The Engine
//! owns keyed deduplication; only local slash commands have live-only receipts.
use super::*;
use everruns::MessageId;

pub(super) struct PendingPrompt {
    id: MessageId,
    keyed: bool,
    content: Vec<s::ContentBlock>,
    blocks: Vec<v1s::ContentBlock>,
    input: everruns_core::InputMessage,
    generation: u64,
    cancellation: tokio_util::sync::CancellationToken,
}

pub(super) async fn enqueue<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    link: Arc<Link>,
    peer: Arc<Peer>,
    session: Arc<super::super::Session>,
    params: s::PromptRequest,
    responder: acp2::Responder<s::PromptResponse>,
) {
    if session.closed.load(Ordering::Acquire) {
        let _ = responder.respond_with_error(session_not_found(&session.acp_id));
        return;
    }
    // Receipt reads may yield. Serialize admission preparation as well as the
    // worker so later requests cannot overtake an earlier key lookup.
    let (gate, generation, cancellation) = link.with_state(&session.acp_id, |state| {
        (
            state.enqueue_gate.clone(),
            state.cancel_generation,
            state.prompt_cancellation.clone(),
        )
    });
    let _enqueue = gate.lock().await;
    if cancellation.is_cancelled() {
        let _ = responder.respond_with_error(agent_client_protocol::Error::request_cancelled());
        return;
    }
    let keyed = params.idempotency_key.is_some();
    let id = params
        .idempotency_key
        .as_ref()
        .map(|key| submission_id(session.handles.session_id, key.as_str()))
        .unwrap_or_default();
    if keyed {
        match already_inserted(&link, &session, id).await {
            Ok(true) => {
                let _ = responder.respond(s::PromptResponse::new(id.to_string()));
                return;
            }
            Ok(false) => {}
            Err(error) => {
                let _ = responder.respond_with_error(error);
                return;
            }
        }
    }
    let blocks = match prompt_blocks(&params.prompt) {
        Ok(blocks) => blocks,
        Err(error) => {
            let _ = responder.respond_with_error(error);
            return;
        }
    };
    // The client has no secure credential-input surface. Reject before the
    // insertion echo, which would otherwise retain the supplied secret.
    if let Some(command) =
        super::super::parse_command_prompt(&super::super::protocol::prompt_text(&blocks))
        && command.name == "setup"
        && command.args.split_whitespace().next() == Some("token")
    {
        let _ = responder
            .respond_with_error(invalid_params(super::super::setup_token_guidance(server)));
        return;
    }
    let input = match prompt_input(&session.model, &blocks) {
        Ok(input) => input,
        Err(error) => {
            let _ = responder.respond_with_error(invalid_params(error.to_string()));
            return;
        }
    };
    let start = link.with_state(&session.acp_id, |state| {
        if session.closed.load(Ordering::Acquire) {
            let _ = responder.respond_with_error(session_not_found(&session.acp_id));
            return false;
        }
        if state.cancel_generation != generation {
            let _ = responder.respond_with_error(agent_client_protocol::Error::request_cancelled());
            return false;
        }
        // Bound both held submissions and concurrent retries of one submission.
        if state.prompts.len() >= 64
            || state
                .prompt_responses
                .get(&(id, state.cancel_generation))
                .is_some_and(|r| r.len() >= 64)
        {
            let _ = responder.respond_with_error(internal_error("prompt queue capacity reached"));
            return false;
        }
        if let Some(responses) = state
            .prompt_responses
            .get_mut(&(id, state.cancel_generation))
        {
            responses.push(responder);
            return false;
        }
        state
            .prompt_responses
            .insert((id, state.cancel_generation), vec![responder]);
        state.prompts.push_back(PendingPrompt {
            id,
            keyed,
            content: params.prompt,
            blocks,
            input,
            generation: state.cancel_generation,
            cancellation: state.prompt_cancellation.clone(),
        });
        let start = !state.prompt_worker;
        state.prompt_worker = true;
        start
    });
    if start {
        let server = server.clone();
        tokio::spawn(async move {
            loop {
                let pending = link.with_state(&session.acp_id, |state| {
                    let pending = state.prompts.pop_front();
                    if pending.is_none() {
                        state.prompt_worker = false;
                        state.worker_done.notify_waiters();
                    }
                    pending
                });
                let Some(pending) = pending else {
                    break;
                };
                let _turn = session.turn_lock.lock().await;
                process(&server, &link, &peer, &session, pending).await;
            }
        });
    }
}

async fn already_inserted(
    link: &Link,
    session: &super::super::Session,
    id: MessageId,
) -> Result<bool, agent_client_protocol::Error> {
    if link.with_state(&session.acp_id, |state| {
        state.command_messages.contains(&id)
    }) {
        return Ok(true);
    }
    session
        .handles
        .session
        .admission(id)
        .await
        .map(|admission| admission.is_some())
        .map_err(|error| internal_error(error.to_string()))
}

async fn process<F: RuntimeFactory>(
    server: &Arc<Server<F>>,
    link: &Link,
    peer: &Arc<Peer>,
    session: &Arc<super::super::Session>,
    mut pending: PendingPrompt,
) {
    let generation = pending.generation;
    let cancelled = || {
        session.closed.load(Ordering::Acquire)
            || link.with_state(&session.acp_id, |state| {
                state.cancel_generation != generation
            })
    };
    if cancelled() {
        link.answer_prompt(
            &session.acp_id,
            pending.id,
            pending.generation,
            Err(agent_client_protocol::Error::request_cancelled()),
        );
        return;
    }
    if pending.keyed {
        // A native submitter can accept this identity while it is held. The
        // enqueue-time lookup cannot authorize another echo or observation.
        match already_inserted(link, session, pending.id).await {
            Ok(false) => {}
            accepted => {
                link.answer_prompt(
                    &session.acp_id,
                    pending.id,
                    pending.generation,
                    accepted.map(|_| ()),
                );
                return;
            }
        }
    }
    // Native admission can start work immediately, including permission asks.
    // Establish foreground state before any of those updates can arrive.
    peer.work_started(&session.acp_id).await;
    if cancelled() {
        link.answer_prompt(
            &session.acp_id,
            pending.id,
            pending.generation,
            Err(agent_client_protocol::Error::request_cancelled()),
        );
        peer.work_finished(&session.acp_id, StopReason::Cancelled)
            .await;
        return;
    }
    // Setup drafts must never reach native admission (which starts execution).
    let command = session.needs_setup()
        || super::super::parse_command_prompt(&super::super::protocol::prompt_text(
            &pending.blocks,
        ))
        .is_some_and(|command| {
            !session.commands.lock().unwrap().iter().any(|descriptor| {
                descriptor.name == command.name
                    && descriptor.source == everruns_core::command::CommandSource::Skill
            })
        });
    if !command {
        let admitted = tokio::select! {
            biased;
            _ = pending.cancellation.cancelled() => {
                // Dropping local preparation prevents an uncommitted insert.
                // If the authority committed just before cancellation, retain
                // its successful acknowledgement and cancel the admitted work.
                match session.handles.session.admission(pending.id).await {
                    Ok(Some(_)) => Ok(()),
                    Ok(None) => Err(agent_client_protocol::Error::request_cancelled()),
                    Err(error) => Err(internal_error(error.to_string())),
                }
            }
            accepted = session.handles.admit_input(pending.id, pending.input.clone()) => {
                match accepted {
                    Ok(_) => Ok(()),
                    Err(error) => match session.handles.session.admission(pending.id).await {
                        // Another connection may have committed the same key.
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => Err(internal_error(error.to_string())),
                        Err(read_error) => Err(internal_error(read_error.to_string())),
                    },
                }
            }
        };
        if let Err(error) = admitted {
            let stop = if error.code == agent_client_protocol::ErrorCode::REQUEST_CANCELLED {
                StopReason::Cancelled
            } else {
                link.failed(&session.acp_id, error.message.clone());
                StopReason::EndTurn
            };
            link.answer_prompt(&session.acp_id, pending.id, pending.generation, Err(error));
            peer.work_finished(&session.acp_id, stop).await;
            return;
        }
        pending
            .input
            .metadata
            .get_or_insert_default()
            .insert("yolop.observe_admission".into(), json!(pending.id));
    } else if pending.keyed
        && let Err(error) =
            link.with_state(&session.acp_id, |state| state.remember_command(pending.id))
    {
        link.failed(&session.acp_id, error.message.clone());
        link.answer_prompt(&session.acp_id, pending.id, pending.generation, Err(error));
        peer.work_finished(&session.acp_id, StopReason::EndTurn)
            .await;
        return;
    }
    // Insertion is now authoritative (or explicitly live-only for a local command).
    link.user_message(&session.acp_id, &pending.id.to_string(), pending.content);
    link.answer_prompt(&session.acp_id, pending.id, pending.generation, Ok(()));
    let stop = if cancelled() {
        if !command && let Ok(Some(admission)) = session.handles.session.admission(pending.id).await
        {
            let _ = admission.cancel(uuid::Uuid::new_v4()).await;
            let _ = admission.wait().await;
        }
        StopReason::Cancelled
    } else {
        let work = super::super::run_client_turn_locked(
            server,
            peer.clone(),
            session.clone(),
            &pending.blocks,
            pending.input,
        );
        tokio::pin!(work);
        let cancel_admission = async {
            pending.cancellation.cancelled().await;
            if !command
                && let Ok(Some(admission)) = session.handles.session.admission(pending.id).await
            {
                let _ = admission.cancel(uuid::Uuid::new_v4()).await;
            }
        };
        tokio::select! {
            biased;
            _ = cancel_admission => {
                // Also covers cancellation before the observer arms its
                // frontend cancel channel. The native receipt is authoritative.
                session.trigger_cancel();
                let _ = work.await;
                StopReason::Cancelled
            }
            stop = &mut work => stop,
        }
    };
    // Keep the turn lock until the final state is on the wire. Close and the
    // next queued prompt cannot overtake the cancelled/idle boundary.
    peer.work_finished(&session.acp_id, stop).await;
}

impl Link {
    fn answer_prompt(
        &self,
        session: &str,
        id: MessageId,
        generation: u64,
        result: Result<(), agent_client_protocol::Error>,
    ) {
        let responses = self.with_state(session, |state| {
            state
                .prompt_responses
                .remove(&(id, generation))
                .unwrap_or_default()
        });
        for response in responses {
            let _ = match &result {
                Ok(()) => response.respond(s::PromptResponse::new(id.to_string())),
                Err(error) => response.respond_with_error(error.clone()),
            };
        }
    }

    pub(super) fn cancel_pending(&self, session: &str) {
        let queued = {
            let mut sessions = self.sessions.lock().unwrap();
            let Some(state) = sessions.get_mut(session) else {
                return;
            };
            state.cancel_generation += 1;
            state.prompt_cancellation.cancel();
            state.prompt_cancellation = tokio_util::sync::CancellationToken::new();
            state
                .prompts
                .drain(..)
                .map(|pending| (pending.id, pending.generation))
                .collect::<Vec<_>>()
        };
        for (id, generation) in queued {
            self.answer_prompt(
                session,
                id,
                generation,
                Err(agent_client_protocol::Error::request_cancelled()),
            );
        }
    }
}

// Compatibility with the published Everruns family: this is the persistence
// mapping owned by everruns_contracts::IdempotencyKey. Use that type directly
// once the native API is published and the dependency family is upgraded.
fn submission_id(session: everruns::SessionId, key: &str) -> MessageId {
    let namespace = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        b"https://everruns.com/admission/v1",
    );
    let namespace = uuid::Uuid::new_v5(&namespace, session.uuid().as_bytes());
    uuid::Uuid::new_v5(&namespace, key.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_admission_mapping_matches_native_key_contract() {
        assert_eq!(
            submission_id(everruns::SessionId::from_seed(1), " / opaque 🔑 ").to_string(),
            "message_85535668e4775be6ba1848e6c2f8db08"
        );
    }
}
