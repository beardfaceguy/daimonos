//! Fresh-session handoffs (ADR-009 amendment, "Fresh-session handoffs").
//!
//! A handoff is a note one agent leaves for an agent that does not exist yet:
//! a title and a Markdown body that becomes the FIRST PROMPT of a fresh agent
//! session (`daimonos agent --handoff <id|latest>`), instead of a person
//! copy-pasting a handoff prompt from one session into another.
//!
//! Handoffs live in the same per-workspace coordination DB as agent mail, in an
//! additive `handoff` table (created `IF NOT EXISTS` by `store::init`, so the
//! schema version is unchanged and an older binary simply ignores the table).
//!
//! Claiming is the only state change after creation, and it is a single
//! `UPDATE ... WHERE claimed_ts IS NULL`, so two processes racing for the same
//! handoff (or for `latest`) can never both win (ADR-009 D7). Every read is a
//! bounded `SELECT ... LIMIT` (constraint 1) and every method is
//! `Result`-typed (constraint 2).

use anyhow::{Context, Result};
use rusqlite::{params, OptionalExtension};

use super::store::CoordinationStore;

/// One stored handoff. `body` is only returned by the single-record reads
/// (`handoff`, `claim_*`); listings carry metadata only (see [`HandoffSummary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffRecord {
    pub id: i64,
    pub sender: String,
    pub title: String,
    pub body: String,
    pub created_ts: String,
    pub claimed_ts: Option<String>,
    pub claimed_by: Option<String>,
}

/// Listing row: everything but the body, so a list stays small however long
/// the handoffs are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffSummary {
    pub id: i64,
    pub sender: String,
    pub title: String,
    pub created_ts: String,
    pub claimed_ts: Option<String>,
    pub claimed_by: Option<String>,
}

/// Result of claiming one handoff by id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// This call claimed it; the record carries the new claim.
    Claimed(HandoffRecord),
    /// Someone claimed it earlier; the record carries the FIRST claim, which a
    /// later claim never overwrites.
    AlreadyClaimed(HandoffRecord),
    /// No handoff with that id.
    NotFound,
}

/// Which handoff to take: one id, or the newest unclaimed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffSelector {
    Id(i64),
    Latest,
}

impl HandoffSelector {
    /// Parse `latest` or a positive id, as typed on the command line.
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("latest") {
            return Ok(Self::Latest);
        }
        match raw.parse::<i64>() {
            Ok(id) if id > 0 => Ok(Self::Id(id)),
            _ => Err(format!(
                "handoff id must be a positive number or 'latest', got '{raw}'"
            )),
        }
    }

    /// Parse a tool argument: a positive integer or the string `latest`.
    pub fn from_json(value: Option<&serde_json::Value>) -> std::result::Result<Self, String> {
        match value {
            Some(serde_json::Value::Number(n)) => match n.as_i64() {
                Some(id) if id > 0 => Ok(Self::Id(id)),
                _ => Err(format!("handoff id must be a positive number, got {n}")),
            },
            Some(serde_json::Value::String(s)) => Self::parse(s),
            Some(other) => Err(format!(
                "handoff id must be a number or 'latest', got {other}"
            )),
            None => Err("handoff 'id' is required (a number or 'latest')".to_string()),
        }
    }
}

/// The `handoff` table. Called from `CoordinationStore::init`.
pub(super) const HANDOFF_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS handoff (
    id          INTEGER PRIMARY KEY,
    sender      TEXT NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    created_ts  TEXT NOT NULL,
    claimed_ts  TEXT,
    claimed_by  TEXT
 );
 CREATE INDEX IF NOT EXISTS handoff_pending ON handoff(claimed_ts, id);";

const RECORD_COLUMNS: &str = "id, sender, title, body, created_ts, claimed_ts, claimed_by";

impl CoordinationStore {
    /// Store a new, unclaimed handoff and return its id.
    pub fn create_handoff(&self, sender: &str, title: &str, body: &str, now: &str) -> Result<i64> {
        self.conn()
            .execute(
                "INSERT INTO handoff (sender, title, body, created_ts) VALUES (?1, ?2, ?3, ?4)",
                params![sender, title, body, now],
            )
            .context("create_handoff")?;
        Ok(self.conn().last_insert_rowid())
    }

    /// One handoff with its body, without claiming it.
    pub fn handoff(&self, id: i64) -> Result<Option<HandoffRecord>> {
        self.conn()
            .query_row(
                &format!("SELECT {RECORD_COLUMNS} FROM handoff WHERE id = ?1"),
                params![id],
                row_to_record,
            )
            .optional()
            .context("read handoff")
    }

    /// The newest unclaimed handoff with its body, without claiming it.
    pub fn latest_pending_handoff(&self) -> Result<Option<HandoffRecord>> {
        self.conn()
            .query_row(
                &format!(
                    "SELECT {RECORD_COLUMNS} FROM handoff WHERE claimed_ts IS NULL \
                     ORDER BY id DESC LIMIT 1"
                ),
                [],
                row_to_record,
            )
            .optional()
            .context("read latest pending handoff")
    }

    /// Handoffs newest-first, metadata only, at most `limit` rows.
    pub fn list_handoffs(&self, pending_only: bool, limit: i64) -> Result<Vec<HandoffSummary>> {
        let sql = if pending_only {
            "SELECT id, sender, title, created_ts, claimed_ts, claimed_by FROM handoff \
             WHERE claimed_ts IS NULL ORDER BY id DESC LIMIT ?1"
        } else {
            "SELECT id, sender, title, created_ts, claimed_ts, claimed_by FROM handoff \
             ORDER BY id DESC LIMIT ?1"
        };
        let mut stmt = self.conn().prepare(sql).context("prepare list_handoffs")?;
        let rows = stmt
            .query_map(params![limit.max(1)], |row| {
                Ok(HandoffSummary {
                    id: row.get(0)?,
                    sender: row.get(1)?,
                    title: row.get(2)?,
                    created_ts: row.get(3)?,
                    claimed_ts: row.get(4)?,
                    claimed_by: row.get(5)?,
                })
            })
            .context("query list_handoffs")?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.context("decode handoff row")?);
        }
        Ok(out)
    }

    /// Claim one handoff by id. Exactly one caller ever sees `Claimed` for a
    /// given id; the first claim is kept.
    pub fn claim_handoff(&self, id: i64, claimant: &str, now: &str) -> Result<ClaimOutcome> {
        let changed = self
            .conn()
            .execute(
                "UPDATE handoff SET claimed_ts = ?2, claimed_by = ?3 \
                 WHERE id = ?1 AND claimed_ts IS NULL",
                params![id, now, claimant],
            )
            .context("claim_handoff")?;
        let record = match self.handoff(id)? {
            Some(record) => record,
            None => return Ok(ClaimOutcome::NotFound),
        };
        Ok(if changed == 1 {
            ClaimOutcome::Claimed(record)
        } else {
            ClaimOutcome::AlreadyClaimed(record)
        })
    }

    /// Claim the newest unclaimed handoff, if any. One statement, so two
    /// racing callers get two different handoffs (or one gets `None`).
    pub fn claim_latest_handoff(&self, claimant: &str, now: &str) -> Result<Option<HandoffRecord>> {
        let id: Option<i64> = self
            .conn()
            .query_row(
                "UPDATE handoff SET claimed_ts = ?1, claimed_by = ?2 \
                 WHERE id = (SELECT id FROM handoff WHERE claimed_ts IS NULL \
                             ORDER BY id DESC LIMIT 1) \
                   AND claimed_ts IS NULL \
                 RETURNING id",
                params![now, claimant],
                |row| row.get(0),
            )
            .optional()
            .context("claim_latest_handoff")?;
        match id {
            Some(id) => self.handoff(id),
            None => Ok(None),
        }
    }
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<HandoffRecord> {
    Ok(HandoffRecord {
        id: row.get(0)?,
        sender: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        created_ts: row.get(4)?,
        claimed_ts: row.get(5)?,
        claimed_by: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> CoordinationStore {
        CoordinationStore::open_in_memory().unwrap()
    }

    const T0: &str = "2026-12-28T20:00:00+00:00";
    const T1: &str = "2026-12-28T20:05:00+00:00";

    #[test]
    fn create_then_read_round_trip() {
        let s = store();
        let id = s
            .create_handoff("BlueLake", "Finish the parser", "Do X then Y.", T0)
            .unwrap();
        let rec = s.handoff(id).unwrap().unwrap();
        assert_eq!(rec.sender, "BlueLake");
        assert_eq!(rec.title, "Finish the parser");
        assert_eq!(rec.body, "Do X then Y.");
        assert_eq!(rec.created_ts, T0);
        assert_eq!(rec.claimed_ts, None);
        assert_eq!(rec.claimed_by, None);
    }

    #[test]
    fn missing_handoff_reads_none() {
        assert_eq!(store().handoff(42).unwrap(), None);
    }

    #[test]
    fn claim_by_id_is_exclusive_and_keeps_first_claim() {
        let s = store();
        let id = s.create_handoff("BlueLake", "t", "b", T0).unwrap();
        match s.claim_handoff(id, "first", T1).unwrap() {
            ClaimOutcome::Claimed(rec) => {
                assert_eq!(rec.claimed_by.as_deref(), Some("first"));
                assert_eq!(rec.claimed_ts.as_deref(), Some(T1));
                assert_eq!(rec.body, "b");
            }
            other => panic!("expected Claimed, got {other:?}"),
        }
        match s.claim_handoff(id, "second", T0).unwrap() {
            ClaimOutcome::AlreadyClaimed(rec) => {
                assert_eq!(rec.claimed_by.as_deref(), Some("first"));
                assert_eq!(rec.claimed_ts.as_deref(), Some(T1));
            }
            other => panic!("expected AlreadyClaimed, got {other:?}"),
        }
    }

    #[test]
    fn claim_missing_id_is_not_found() {
        assert_eq!(
            store().claim_handoff(9, "me", T0).unwrap(),
            ClaimOutcome::NotFound
        );
    }

    #[test]
    fn claim_latest_takes_newest_unclaimed_then_older_then_none() {
        let s = store();
        let older = s.create_handoff("A", "older", "1", T0).unwrap();
        let newer = s.create_handoff("A", "newer", "2", T0).unwrap();
        assert_eq!(s.claim_latest_handoff("c", T1).unwrap().unwrap().id, newer);
        assert_eq!(s.claim_latest_handoff("c", T1).unwrap().unwrap().id, older);
        assert_eq!(s.claim_latest_handoff("c", T1).unwrap(), None);
    }

    #[test]
    fn latest_pending_peeks_without_claiming() {
        let s = store();
        let id = s.create_handoff("A", "t", "b", T0).unwrap();
        assert_eq!(s.latest_pending_handoff().unwrap().unwrap().id, id);
        assert_eq!(s.handoff(id).unwrap().unwrap().claimed_ts, None);
        s.claim_handoff(id, "c", T1).unwrap();
        assert_eq!(s.latest_pending_handoff().unwrap(), None);
    }

    #[test]
    fn list_is_newest_first_bounded_and_filterable() {
        let s = store();
        let a = s.create_handoff("A", "a", "body a", T0).unwrap();
        let b = s.create_handoff("A", "b", "body b", T0).unwrap();
        let c = s.create_handoff("A", "c", "body c", T0).unwrap();
        s.claim_handoff(b, "x", T1).unwrap();

        let all: Vec<i64> = s
            .list_handoffs(false, 10)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(all, vec![c, b, a]);

        let pending: Vec<i64> = s
            .list_handoffs(true, 10)
            .unwrap()
            .iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(pending, vec![c, a]);

        assert_eq!(s.list_handoffs(false, 2).unwrap().len(), 2);
        // A zero/negative limit still returns at most one row, never unbounded.
        assert_eq!(s.list_handoffs(false, 0).unwrap().len(), 1);
        assert_eq!(s.list_handoffs(false, -5).unwrap().len(), 1);
    }

    #[test]
    fn two_connections_racing_for_latest_never_share_a_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coord.db");
        let one = CoordinationStore::open_with(&path, 5_000).unwrap();
        let two = CoordinationStore::open_with(&path, 5_000).unwrap();
        let first = one.create_handoff("A", "only", "b", T0).unwrap();
        let won_one = one.claim_latest_handoff("one", T1).unwrap();
        let won_two = two.claim_latest_handoff("two", T1).unwrap();
        assert_eq!(won_one.map(|h| h.id), Some(first));
        assert_eq!(
            won_two, None,
            "a claimed handoff must not be handed out twice"
        );
        match two.claim_handoff(first, "two", T1).unwrap() {
            ClaimOutcome::AlreadyClaimed(rec) => assert_eq!(rec.claimed_by.as_deref(), Some("one")),
            other => panic!("expected AlreadyClaimed, got {other:?}"),
        }
    }

    #[test]
    fn selector_parses_ids_and_latest_only() {
        assert_eq!(HandoffSelector::parse("7"), Ok(HandoffSelector::Id(7)));
        assert_eq!(
            HandoffSelector::parse(" latest "),
            Ok(HandoffSelector::Latest)
        );
        assert_eq!(
            HandoffSelector::parse("LATEST"),
            Ok(HandoffSelector::Latest)
        );
        for bad in ["0", "-3", "soon", "", "1.5"] {
            assert!(HandoffSelector::parse(bad).is_err(), "{bad:?}");
        }
        use serde_json::json;
        assert_eq!(
            HandoffSelector::from_json(Some(&json!(3))),
            Ok(HandoffSelector::Id(3))
        );
        assert_eq!(
            HandoffSelector::from_json(Some(&json!("latest"))),
            Ok(HandoffSelector::Latest)
        );
        assert!(HandoffSelector::from_json(None).is_err());
        assert!(HandoffSelector::from_json(Some(&json!(0))).is_err());
        assert!(HandoffSelector::from_json(Some(&json!(true))).is_err());
    }

    #[test]
    fn handoff_table_does_not_change_the_schema_version() {
        assert_eq!(
            store().schema_version().unwrap(),
            Some(crate::coordination::store::SCHEMA_VERSION)
        );
    }
}
