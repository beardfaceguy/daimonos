//! Private storage for approved compaction (ADR-040). No protocol or UI authority here.
use super::*;

#[derive(Debug)]
pub(crate) enum ApplyError {
    InvalidInput(&'static str),
    SupersededWriter,
    StaleBase,
    Storage(std::io::Error),
}

impl From<std::io::Error> for ApplyError {
    fn from(error: std::io::Error) -> Self {
        Self::Storage(error)
    }
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(reason) => f.write_str(reason),
            Self::SupersededWriter => f.write_str("compaction writer superseded"),
            Self::StaleBase => f.write_str("compaction base no longer matches durable history"),
            Self::Storage(err) => write!(f, "compaction storage failed: {err}"),
        }
    }
}

impl SessionStore {
    /// Store-side compare and swap for ADR-040. The daemon must hold mutation admission
    /// and supply its own complete live capture. Never accept a client-authored pre-image.
    #[allow(dead_code)] // The authenticated interactive Apply handler is the next slice of #1629.
    pub(crate) fn apply_reviewed_compaction(
        &self,
        writer: &SessionWriter,
        original: &PersistedSession,
        cut: usize,
        edited: &str,
        generation: u64,
        max_preview_bytes: usize,
    ) -> Result<PersistedWrite, ApplyError> {
        if original.session_id != writer.session_id
            || original.prefix.is_some()
            || original.version != SESSION_PERSIST_VERSION
            || edited.trim().is_empty()
            || generation <= original.generation
            || cut == 0
            || !crate::compaction::turn_starts(&original.messages).contains(&cut)
        {
            return Err(ApplyError::InvalidInput("invalid reviewed compaction"));
        }
        // A turn boundary alone is not sufficient for malformed/imported history:
        // never leave a tool result whose call was removed (or vice versa).
        let removed_ids: std::collections::HashSet<_> = original.messages[..cut]
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(tool_interaction_id)
            .collect();
        if original.messages[cut..]
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(tool_interaction_id)
            .any(|id| removed_ids.contains(id))
        {
            return Err(ApplyError::InvalidInput(
                "compaction crosses a tool interaction",
            ));
        }
        let evicted = original.messages[..cut]
            .iter()
            .filter(|m| crate::agent::is_user_turn_message(m))
            .count();
        let turns = original
            .messages
            .iter()
            .filter(|m| crate::agent::is_user_turn_message(m))
            .count();
        // A legacy session can have no metadata. Reject ambiguous partial alignment;
        // never assign a removed turn's id or outcome to its surviving neighbor.
        if evicted == 0
            || evicted >= turns
            || [
                original.client_user_message_ids.len(),
                original.assistant_outcomes.len(),
            ]
            .into_iter()
            .any(|n| n != 0 && n != turns)
        {
            return Err(ApplyError::InvalidInput(
                "unaligned compaction turn metadata",
            ));
        }
        let expected = serde_json::to_value(original).map_err(std::io::Error::other)?;
        let mut replacement = original.clone();
        replacement
            .messages
            .splice(..cut, [crate::compaction::summary_message(edited)]);
        if !replacement.client_user_message_ids.is_empty() {
            replacement.client_user_message_ids.drain(..evicted);
        }
        if !replacement.assistant_outcomes.is_empty() {
            replacement.assistant_outcomes.drain(..evicted);
        }
        let mut connection = self.connection().map_err(std::io::Error::other)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(std::io::Error::other)?;
        if writer_epoch(&tx, &writer.session_id)?.as_deref() != Some(writer.epoch.as_str()) {
            return Err(ApplyError::SupersededWriter);
        }
        let row: Option<(u64, Vec<u8>)> = tx
            .query_row(
                "SELECT generation, payload FROM sessions WHERE session_id=?1",
                [&writer.session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(std::io::Error::other)?;
        let (stored_generation, archive) = row.ok_or(ApplyError::StaleBase)?;
        if stored_generation != original.generation {
            return Err(ApplyError::StaleBase);
        }
        let parsed = decode_persisted_session(&archive).map_err(std::io::Error::other)?;
        if parsed.generation != stored_generation || parsed.session_id != writer.session_id {
            return Err(ApplyError::Storage(std::io::Error::other(
                "session index and payload disagree",
            )));
        }
        // Normalize only documented serde defaults. Preserve unknown fields in the
        // comparison so this writer never silently drops an extension it cannot read.
        let mut durable: serde_json::Value =
            serde_json::from_slice(&archive).map_err(std::io::Error::other)?;
        if let Some(obj) = durable.as_object_mut() {
            obj.entry("generation").or_insert(0.into());
            for field in ["prefix", "cwd", "thinking"] {
                if obj.get(field).is_some_and(serde_json::Value::is_null) {
                    obj.remove(field);
                }
            }
            for field in ["client_user_message_ids", "assistant_outcomes"] {
                if obj
                    .get(field)
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    obj.remove(field);
                }
            }
        }
        if durable != expected {
            return Err(ApplyError::StaleBase);
        }
        // Only create archive storage on Apply. The persistent deletion trigger also
        // cleans up when an older v1 daemon deletes the session (no FK pragma required).
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS compaction_archives (
            session_id TEXT NOT NULL, applied_generation INTEGER NOT NULL, original BLOB NOT NULL,
            PRIMARY KEY(session_id, applied_generation));
            CREATE TRIGGER IF NOT EXISTS delete_compaction_archives AFTER DELETE ON sessions
            BEGIN DELETE FROM compaction_archives WHERE session_id=OLD.session_id; END;",
        )
        .map_err(std::io::Error::other)?;
        let archived=tx.execute("INSERT INTO compaction_archives (session_id, applied_generation, original) VALUES (?1,?2,?3)",params![writer.session_id, generation, archive]).map_err(std::io::Error::other)?;
        if archived != 1 {
            return Err(ApplyError::Storage(std::io::Error::other(
                "archive insert did not write one row",
            )));
        }
        let write = upsert_record(&tx, replacement, generation, max_preview_bytes)?;
        #[cfg(all(test, unix))]
        tests::crash_child_at("before_commit");
        tx.commit().map_err(std::io::Error::other)?;
        #[cfg(all(test, unix))]
        tests::crash_child_at("after_commit");
        Ok(write)
    }
}

fn tool_interaction_id(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::ToolCall { id, .. }
        | ContentBlock::ToolResult {
            tool_use_id: id, ..
        } => Some(id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    pub(super) fn crash_child_at(point: &str) {
        if std::env::var_os("DAIMONOS_TEST_ARCHIVE_CHILD_DIR").is_some()
            && std::env::var("DAIMONOS_TEST_ARCHIVE_CRASH_POINT").as_deref() == Ok(point)
        {
            // SAFETY: no pointers; signal only this isolated test process.
            unsafe { libc::raise(libc::SIGKILL) };
            panic!("SIGKILL returned to crash fixture");
        }
    }

    fn review_fixture() -> (
        tempfile::TempDir,
        SessionStore,
        SessionWriter,
        PersistedSession,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_owned());
        let writer = store.claim_writer("review", None).unwrap();
        let history = [
            Message::user("old question"),
            Message::assistant("old answer"),
            Message::user("recent question"),
            Message::assistant("recent answer"),
        ];
        store
            .save_acp_generation_result(
                &writer,
                4,
                "model",
                "medium",
                &history,
                dir.path(),
                &["old-id".into(), "recent-id".into()],
                &[AssistantOutcome::Refused, AssistantOutcome::Completed],
                20,
            )
            .unwrap();
        let record = store.load_result("review").unwrap();
        (dir, store, writer, record)
    }

    #[test]
    fn compaction_archive_reopens_with_exact_original_and_edited_history() {
        let (dir, store, writer, original) = review_fixture();
        let original_bytes: Vec<u8> = store
            .connection()
            .unwrap()
            .query_row(
                "SELECT payload FROM sessions WHERE session_id='review'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        store
            .apply_reviewed_compaction(&writer, &original, 2, "my edited summary", 9, 12)
            .unwrap();
        drop(writer);
        drop(store);
        let reopened = SessionStore::new(dir.path().to_owned());
        let record = reopened.load_result("review").unwrap();
        assert_eq!(record.generation, 9);
        assert_eq!(record.client_user_message_ids, ["recent-id"]);
        assert_eq!(record.assistant_outcomes, [AssistantOutcome::Completed]);
        assert_eq!(record.messages.len(), 3);
        assert!(
            matches!(&record.messages[0].content[..],[ContentBlock::Text(t)] if t=="[Summary of earlier conversation: my edited summary]")
        );
        assert_eq!(
            serde_json::to_vec(&record.messages[1..]).unwrap(),
            serde_json::to_vec(&original.messages[2..]).unwrap()
        );
        let bytes:Vec<u8> = reopened.connection().unwrap().query_row(
            "SELECT original FROM compaction_archives WHERE session_id='review' AND applied_generation=9",
            [], |row|row.get(0),
        ).unwrap();
        assert_eq!(bytes, original_bytes);
    }

    #[test]
    fn compaction_archive_accepts_equivalent_json_and_keeps_the_original_bytes() {
        let (dir, store, writer, mut base) = review_fixture();
        base.messages[1].content.push(ContentBlock::ProviderState {
            provider: "test".into(),
            data: serde_json::json!({"tool": {"b": [0.5, 9007199254740993u64],"a":true}}),
        });
        store
            .save_acp_generation_result(
                &writer,
                5,
                "model",
                "medium",
                &base.messages,
                dir.path(),
                &base.client_user_message_ids,
                &base.assistant_outcomes,
                64,
            )
            .unwrap();
        base.generation = 5;
        let mut reordered = serde_json::to_value(&base).unwrap();
        reordered["prefix"] = serde_json::Value::Null;
        let original = serde_json::to_string_pretty(&reordered)
            .unwrap()
            .replace("0.5", "5e-1")
            .into_bytes();
        store
            .connection()
            .unwrap()
            .execute(
                "UPDATE sessions SET payload=?1 WHERE session_id='review'",
                [&original],
            )
            .unwrap();
        store
            .apply_reviewed_compaction(&writer, &base, 2, "approved", 6, 64)
            .unwrap();
        let bytes:Vec<u8>=store.connection().unwrap().query_row("SELECT original FROM compaction_archives WHERE session_id='review' AND applied_generation=6",[],|r|r.get(0)).unwrap();
        assert_eq!(bytes, original);
    }

    #[test]
    fn compaction_archive_distinguishes_stale_extensions_from_corrupt_data() {
        let (_dir, store, writer, base) = review_fixture();
        let conn = store.connection().unwrap();
        let mut extended = serde_json::to_value(&base).unwrap();
        extended["future_metadata"] = serde_json::json!({"source":"unknown to this binary"});
        let bytes = serde_json::to_vec(&extended).unwrap();
        conn.execute(
            "UPDATE sessions SET payload=?1 WHERE session_id='review'",
            [bytes],
        )
        .unwrap();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &base, 2, "approved", 5, 12),
            Err(ApplyError::StaleBase)
        ));
        conn.execute(
            "UPDATE sessions SET payload=?1 WHERE session_id='review'",
            [b"not a record".as_slice()],
        )
        .unwrap();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &base, 2, "approved", 5, 12),
            Err(ApplyError::Storage(_))
        ));
        let (generation, bytes): (u64, Vec<u8>) = conn
            .query_row(
                "SELECT generation,payload FROM sessions WHERE session_id='review'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((generation, bytes), (4, b"not a record".to_vec()));
    }

    #[test]
    fn compaction_archive_rolls_back_if_replacement_is_skipped_after_archiving() {
        let (_dir, store, writer, base) = review_fixture();
        // RAISE(IGNORE) returns success from the SQL statement but updates zero rows.
        store.connection().unwrap().execute_batch("CREATE TRIGGER ignore_replacement BEFORE UPDATE ON sessions BEGIN SELECT RAISE(IGNORE); END").unwrap();
        assert!(store
            .apply_reviewed_compaction(&writer, &base, 2, "edited", 5, 12)
            .is_err());
        let current = store.load_result("review").unwrap();
        assert_eq!(
            serde_json::to_vec(&current).unwrap(),
            serde_json::to_vec(&base).unwrap()
        );
        // A retry at the very same generation must work: no orphan archive row.
        store
            .connection()
            .unwrap()
            .execute_batch("DROP TRIGGER ignore_replacement")
            .unwrap();
        store
            .apply_reviewed_compaction(&writer, &base, 2, "retry", 5, 12)
            .unwrap();
    }

    #[test]
    fn compaction_archive_refuses_unsaved_turns_changed_metadata_and_late_writers() {
        let (dir, store, writer, base) = review_fixture();
        let mut live = base.clone();
        live.messages.push(Message::user("not on disk"));
        live.client_user_message_ids.push("pending".into());
        live.assistant_outcomes.push(AssistantOutcome::Completed);
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &live, 2, "edit", 5, 64),
            Err(ApplyError::StaleBase)
        ));
        let mut changed = base.clone();
        changed.assistant_outcomes[1] = AssistantOutcome::Aborted;
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &changed, 2, "edit", 5, 64),
            Err(ApplyError::StaleBase)
        ));
        // Same messages, newer durable generation. A still newer target is not permission to compact it.
        store
            .save_acp_generation_result(
                &writer,
                7,
                "model",
                "medium",
                &base.messages,
                dir.path(),
                &base.client_user_message_ids,
                &base.assistant_outcomes,
                64,
            )
            .unwrap();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &base, 2, "edit", 9, 64),
            Err(ApplyError::StaleBase)
        ));
        let current = store.load_result("review").unwrap();
        writer.release_owner_lock_for_test();
        let next = store.claim_writer("review", Some(7)).unwrap();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &current, 2, "edit", 9, 64),
            Err(ApplyError::SupersededWriter)
        ));
        store
            .apply_reviewed_compaction(&next, &current, 2, "edit", 9, 64)
            .unwrap();
        let delayed = store
            .save_acp_generation_result(
                &next,
                8,
                "model",
                "medium",
                &base.messages,
                dir.path(),
                &[],
                &[],
                64,
            )
            .unwrap();
        assert!(matches!(
            delayed,
            SessionWriteOutcome::Stale {
                stored_generation: 9
            }
        ));
        assert_eq!(store.load_result("review").unwrap().generation, 9);
    }

    #[test]
    fn compaction_archive_rejects_invalid_scope_before_any_archive_is_created() {
        let (dir, store, writer, base) = review_fixture();
        for (cut, edited, next) in [
            (0, "text", 5),
            (1, "text", 5),
            (4, "text", 5),
            (2, "  ", 5),
            (2, "text", 4),
        ] {
            assert!(matches!(
                store.apply_reviewed_compaction(&writer, &base, cut, edited, next, 12),
                Err(ApplyError::InvalidInput(_))
            ));
        }
        let mut wrong = base.clone();
        wrong.session_id = "other".into();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &wrong, 2, "edited", 5, 12),
            Err(ApplyError::InvalidInput(_))
        ));
        let prefix = crate::oneshot_session::PrefixRecord {
            provider: "test".into(),
            endpoint: String::new(),
            system: "saved system".into(),
            tools: vec![],
        };
        store
            .save_oneshot_generation_result(
                &writer,
                5,
                "model",
                "medium",
                &base.messages,
                dir.path(),
                &prefix,
            )
            .unwrap();
        let named = store.load_result("review").unwrap();
        assert!(matches!(
            store.apply_reviewed_compaction(&writer, &named, 2, "edited", 6, 12),
            Err(ApplyError::InvalidInput(_))
        ));
        assert_eq!(
            store
                .connection()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name='compaction_archives'",
                    [],
                    |r| r.get::<_, usize>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(store.load_result("review").unwrap().prefix, Some(prefix));
    }

    #[test]
    fn compaction_archive_never_separates_a_tool_result_from_its_call() {
        let (dir, store, writer, base) = review_fixture();
        let call = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                id: "t1".into(),
                name: "ls".into(),
                input: serde_json::json!({}),
            }],
        };
        let result = Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "evidence".into(),
                is_error: false,
            }],
        };
        // Imported/interrupted records can contain a delayed result across a user boundary.
        let mut history = vec![
            Message::user("old"),
            call,
            Message::user("recent"),
            result,
            Message::assistant("last"),
        ];
        let save = |generation, history: &[Message]| {
            store
                .save_acp_generation_result(
                    &writer,
                    generation,
                    "model",
                    "medium",
                    history,
                    dir.path(),
                    &base.client_user_message_ids,
                    &base.assistant_outcomes,
                    64,
                )
                .unwrap();
            store.load_result("review").unwrap()
        };
        let malformed = save(5, &history);
        assert!(store
            .apply_reviewed_compaction(&writer, &malformed, 2, "edited", 6, 12)
            .is_err());
        // Move the call into the surviving turn. The whole pair must survive unchanged.
        history.swap(1, 2);
        let valid = save(7, &history);
        store
            .apply_reviewed_compaction(&writer, &valid, 1, "edited", 8, 12)
            .unwrap();
        let current = store.load_result("review").unwrap();
        assert_eq!(
            serde_json::to_vec(&current.messages[1..]).unwrap(),
            serde_json::to_vec(&history[1..]).unwrap()
        );
    }

    #[test]
    #[cfg(unix)]
    fn compaction_archive_recovers_on_both_sides_of_commit() {
        use std::os::unix::process::ExitStatusExt;
        // The child terminates without unwinding the writer, transaction or SQLite connection.
        // Restrict the fault injection to this named test in the unit-test binary.
        if let Some(dir) = std::env::var_os("DAIMONOS_TEST_ARCHIVE_CHILD_DIR") {
            let store = SessionStore::new(dir.into());
            let writer = store.claim_writer("review", Some(4)).unwrap();
            let base = store.load_result("review").unwrap();
            store
                .apply_reviewed_compaction(&writer, &base, 2, "edited before crash", 5, 64)
                .unwrap();
            panic!("child returned without reaching the crash point");
        }
        for (point, expected) in [("before_commit", 4), ("after_commit", 5)] {
            let (dir, store, writer, original) = review_fixture();
            let bytes: Vec<u8> = store
                .connection()
                .unwrap()
                .query_row(
                    "SELECT payload FROM sessions WHERE session_id='review'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            drop(writer);
            drop(store);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","session_store::compaction::tests::compaction_archive_recovers_on_both_sides_of_commit"])
                .env("DAIMONOS_TEST_ARCHIVE_CHILD_DIR",dir.path()).env("DAIMONOS_TEST_ARCHIVE_CRASH_POINT",point)
                .output().unwrap().status;
            assert_eq!(
                status.signal(),
                Some(libc::SIGKILL),
                "{point}: child did not crash at requested boundary: {status}"
            );
            let reopened = SessionStore::new(dir.path().to_owned());
            let next = reopened.claim_writer("review", Some(expected)).unwrap();
            let restored = reopened.load_result("review").unwrap();
            assert_eq!(restored.generation, expected);
            if expected == 4 {
                assert_eq!(
                    serde_json::to_value(&restored).unwrap(),
                    serde_json::to_value(&original).unwrap()
                );
                // Same key and generation must be available for retry after rollback.
                reopened
                    .apply_reviewed_compaction(&next, &restored, 2, "edited before crash", 5, 64)
                    .unwrap();
            }
            let latest = reopened.load_result("review").unwrap();
            assert_eq!(latest.client_user_message_ids, ["recent-id"]);
            assert_eq!(latest.assistant_outcomes, [AssistantOutcome::Completed]);
            assert_eq!(
                serde_json::to_value(&latest.messages).unwrap(),
                serde_json::to_value([
                    crate::compaction::summary_message("edited before crash"),
                    original.messages[2].clone(),
                    original.messages[3].clone()
                ])
                .unwrap()
            );
            let archived:Vec<u8>=reopened.connection().unwrap().query_row("SELECT original FROM compaction_archives WHERE session_id='review' AND applied_generation=5",[],|row|row.get(0)).unwrap();
            assert_eq!(archived, bytes);
        }
    }

    #[test]
    fn compaction_archives_follow_session_lifetime_on_both_delete_paths() {
        for admin in [false, true] {
            let (_dir, store, writer, original) = review_fixture();
            store
                .apply_reviewed_compaction(&writer, &original, 2, "edited", 6, 20)
                .unwrap();
            writer.release_owner_lock_for_test();
            let next = store.claim_writer("review", Some(6)).unwrap();
            assert_eq!(store.delete_writer(&writer).unwrap(), None);
            let count = || {
                store
                    .connection()
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM compaction_archives WHERE session_id='review'",
                        [],
                        |r| r.get::<_, usize>(0),
                    )
                    .unwrap()
            };
            assert_eq!(count(), 1);
            if admin {
                assert!(store.delete_unconditionally("review").unwrap());
            } else {
                assert_eq!(store.delete_writer(&next).unwrap(), Some(true));
            }
            assert_eq!(count(), 0);
            assert!(store.load("review").is_none());
        }
    }
}
