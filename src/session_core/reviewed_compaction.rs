//! Context: docs/contexts/session-durability/CONTEXT.md and proposed ADR-040.
use super::*;
use crate::session_store::{compaction::ApplyError, PersistedSession, SESSION_PERSIST_VERSION};

#[derive(Debug)]
pub(crate) struct ReviewBase {
    pub seq: u64,
    generation: u64,
    cut: usize,
}

impl SessionCore {
    /// One speculative request per session, not a lock on prompts or edits. The
    /// event watermark is conservative: unrelated updates may invalidate a draft.
    pub(crate) async fn preview_compaction(
        &self,
    ) -> Result<(ReviewBase, usize, String), &'static str> {
        let _permit =
            SessionMutationPermit::acquire(&self.preview_active).map_err(|_| "session_busy")?;
        let (seq, generation, request) = {
            let session = self.session.try_lock().map_err(|_| "session_busy")?;
            if self.turn_is_active() || self.mutation_active.load(Ordering::Acquire) {
                return Err("session_busy");
            }
            let seq = self.events.latest_sequence();
            (
                seq,
                self.persistence_generation.load(Ordering::Acquire),
                session
                    .summary_request("manual_preview")
                    .ok_or("nothing_to_compact")?,
            )
        };
        let preview = request.preview().await.ok_or("summary_failed")?;
        if self.turn_is_active() || self.events.latest_sequence() != seq {
            return Err("preview_stale");
        }
        Ok((
            ReviewBase {
                seq,
                generation,
                cut: preview.0,
            },
            preview.1,
            preview.2,
        ))
    }

    pub(crate) fn can_apply_compaction(&self) -> bool {
        self.persistence.is_some()
    }

    /// Called by an owned task holding daemon admission. Never abandon a committed
    /// replacement between disk and memory, even if the requester disconnects.
    pub(crate) async fn apply_review(
        &self,
        base: ReviewBase,
        edited: String,
        max_entries: usize,
    ) -> Result<(), &'static str> {
        let persistence = self.persistence.clone().ok_or("apply_unavailable")?;
        let _mutation =
            SessionMutationPermit::acquire(&self.mutation_active).map_err(|_| "session_busy")?;
        let _save_gate = self.persistence_gate.lock().await;
        let life = self.lifecycle.lock().await;
        if self.turn_is_active() {
            return Err("session_busy");
        }
        let mut session = self.session.lock().await;
        let mut ids = self.client_user_message_ids.lock().await;
        if base.seq != self.events.latest_sequence()
            || base.generation != self.persistence_generation.load(Ordering::Acquire)
        {
            return Err("preview_stale");
        }
        if self.persistence_completed.load(Ordering::Acquire)
            != self.persistence_requested.load(Ordering::Acquire)
        {
            return Err("session_not_saved");
        }
        let system = session
            .refreshed_review_system()
            .await
            .map_err(|_| "instruction_reload_failed")?;
        let original = PersistedSession {
            version: SESSION_PERSIST_VERSION,
            generation: base.generation,
            session_id: persistence.session_id.clone(),
            model: self.current_model(),
            thinking: Some(self.current_thinking().as_str().to_owned()),
            cwd: Some(self.cwd.clone()),
            client_user_message_ids: ids.clone(),
            assistant_outcomes: self
                .assistant_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            prefix: None,
            messages: session.history().to_vec(),
        };
        let generation = base
            .generation
            .checked_add(1)
            .ok_or("generation_exhausted")?;
        let mut tools = session.lock_review_tools().await;
        let catalog = persistence.catalog_writer.clone();
        let (write, saved) = tokio::task::spawn_blocking(move || {
            let mut state = persistence.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.deleted || state.superseded {
                return Err(ApplyError::SupersededWriter);
            }
            if state.health != PersistenceHealth::Clean {
                return Err(ApplyError::StaleBase);
            }
            let limit = persistence
                .catalog_writer
                .as_ref()
                .map_or(usize::MAX, |w| w.max_preview_bytes());
            let (write, replacement) = persistence.store.apply_reviewed_compaction(
                &persistence.writer,
                &original,
                base.cut,
                &edited,
                generation,
                limit,
            )?;
            state.last_saved_generation = Some(generation);
            Ok((write, replacement))
        })
        .await
        .map_err(|_| "apply_worker_failed")?
        .map_err(|err| match err {
            ApplyError::StaleBase => "preview_stale",
            ApplyError::SupersededWriter => "writer_superseded",
            ApplyError::InvalidInput(_) => "invalid_compaction",
            ApplyError::Storage(_) => "archive_write_failed",
        })?;
        // All async guards are acquired before the transaction. Publish the new generation
        // only after the infallible in-memory moves. No await, allocation or callback in between.
        session.install_reviewed_history(saved.messages, system);
        tools.read_cache.clear();
        *ids = saved.client_user_message_ids;
        *self
            .assistant_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = saved.assistant_outcomes;
        self.persistence_generation
            .store(generation, Ordering::Release);
        drop(tools);
        if let Some(catalog) = catalog {
            catalog.enqueue_saved(write);
        }
        let preview = session.estimated_context();
        let mut usage = self
            .context_usage(
                preview.total(),
                self.compaction.display_window(
                    self.context_windows
                        .lock()
                        .await
                        .get(&self.current_model())
                        .copied(),
                ),
            )
            .mark_estimated();
        usage.last_request = Some(Box::new(preview));
        *self
            .current_context_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(usage);
        drop(ids);
        drop(session);
        drop(life);
        let snapshot = self.initial_snapshot(saved.session_id, max_entries).await;
        self.events
            .emit(SessionEvent::HistoryReplaced(Box::new(snapshot)))
            .map_err(|_| "applied_snapshot_error")?;
        Ok(())
    }
}
