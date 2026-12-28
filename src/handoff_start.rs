//! `daimonos agent --handoff <id|latest>`: start a fresh agent session whose
//! first prompt is a handoff another agent left with the `handoff` tool
//! (ADR-009 amendment, "Fresh-session handoffs").
//!
//! The handoff is resolved into the agent's task text before the run starts,
//! so every agent mode takes it the same way: one-shot print, `--dry-run`, and
//! the interactive TUI (whose `initial_prompt` is that task).
//!
//! Claim rules:
//! - `latest` claims the newest UNCLAIMED handoff, atomically, so two agents
//!   started at the same time never take the same one.
//! - A named id is claimed if nobody has claimed it yet. If it was claimed
//!   before, the run still starts, with a notice naming the first claim: the
//!   person named that handoff on purpose, and this lets them retry after a
//!   run that failed to start.
//! - `--dry-run` only reads the handoff and never claims it.

use anyhow::{bail, Context, Result};
use std::path::Path;

use crate::config::Config;
use crate::coordination::{ClaimOutcome, CoordinationStore, HandoffRecord, HandoffSelector};

/// A handoff taken for a new session, and a notice for stderr when the person
/// should know something about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenHandoff {
    pub record: HandoffRecord,
    pub notice: Option<String>,
}

/// Take a handoff for a new session (see the module docs for the rules).
pub fn take_handoff(
    store: &CoordinationStore,
    selector: HandoffSelector,
    claimant: &str,
    now: &str,
    peek_only: bool,
) -> Result<TakenHandoff> {
    let taken = match (selector, peek_only) {
        (HandoffSelector::Latest, true) => store.latest_pending_handoff()?.map(fresh),
        (HandoffSelector::Latest, false) => store.claim_latest_handoff(claimant, now)?.map(fresh),
        (HandoffSelector::Id(id), true) => store.handoff(id)?.map(fresh),
        (HandoffSelector::Id(id), false) => match store.claim_handoff(id, claimant, now)? {
            ClaimOutcome::Claimed(record) => Some(fresh(record)),
            ClaimOutcome::AlreadyClaimed(record) => {
                let notice = format!(
                    "handoff #{} was already claimed by {} at {}; starting it again because you named it",
                    record.id,
                    record.claimed_by.as_deref().unwrap_or("unknown"),
                    record.claimed_ts.as_deref().unwrap_or("unknown"),
                );
                Some(TakenHandoff {
                    record,
                    notice: Some(notice),
                })
            }
            ClaimOutcome::NotFound => None,
        },
    };
    match (taken, selector) {
        (Some(taken), _) => Ok(taken),
        (None, HandoffSelector::Latest) => {
            bail!(
                "no unclaimed handoff in this workspace (agents create them with the handoff tool)"
            )
        }
        (None, HandoffSelector::Id(id)) => bail!("handoff #{id} not found in this workspace"),
    }
}

fn fresh(record: HandoffRecord) -> TakenHandoff {
    TakenHandoff {
        record,
        notice: None,
    }
}

/// The new session's first prompt: the handoff template filled with `record`.
pub fn first_prompt(template: &str, record: &HandoffRecord) -> String {
    let id = record.id.to_string();
    crate::prompts::render_handoff(
        template,
        &[
            ("id", &id),
            ("sender", &record.sender),
            ("created", &record.created_ts),
            ("title", &record.title),
            ("body", &record.body),
        ],
    )
}

/// Resolve `--handoff <raw>` into the agent's task text. Prints one stderr
/// line naming the handoff (and any notice), so a person who started
/// `latest` can see which id they got and retry it by id.
pub async fn resolve_task(
    cfg: &Config,
    workspace: &Path,
    raw: &str,
    peek_only: bool,
) -> Result<String> {
    let selector = HandoffSelector::parse(raw).map_err(|e| anyhow::anyhow!("--handoff: {e}"))?;
    if !cfg.coordination.enabled {
        bail!("--handoff needs agent coordination, which is disabled ([coordination] enabled = false)");
    }
    let store = crate::ops::coord::open_store(cfg, workspace)
        .context("--handoff: open the coordination store")?;
    let claimant = format!("daimonos agent (pid {})", std::process::id());
    let now = chrono::Utc::now().to_rfc3339();
    let taken = take_handoff(&store, selector, &claimant, &now, peek_only)
        .map_err(|e| anyhow::anyhow!("--handoff: {e}"))?;
    eprintln!(
        "daimonos: {} handoff #{} \"{}\" from {}",
        if peek_only { "previewing" } else { "starting" },
        taken.record.id,
        taken.record.title,
        taken.record.sender,
    );
    if let Some(notice) = &taken.notice {
        eprintln!("daimonos: {notice}");
    }
    let template = crate::prompts::handoff(cfg).await;
    Ok(first_prompt(&template, &taken.record))
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: &str = "2026-12-28T20:00:00+00:00";
    const T1: &str = "2026-12-28T20:05:00+00:00";

    fn store_with_one() -> (CoordinationStore, i64) {
        let store = CoordinationStore::open_in_memory().unwrap();
        let id = store
            .create_handoff("BlueLake", "Finish the parser", "Do X, then Y.", T0)
            .unwrap();
        (store, id)
    }

    #[test]
    fn named_id_is_claimed_for_the_new_session() {
        let (store, id) = store_with_one();
        let taken = take_handoff(&store, HandoffSelector::Id(id), "me", T1, false).unwrap();
        assert_eq!(taken.record.body, "Do X, then Y.");
        assert_eq!(taken.notice, None);
        assert_eq!(
            store.handoff(id).unwrap().unwrap().claimed_by.as_deref(),
            Some("me")
        );
    }

    #[test]
    fn named_id_already_claimed_still_starts_with_a_notice() {
        let (store, id) = store_with_one();
        take_handoff(&store, HandoffSelector::Id(id), "first", T1, false).unwrap();
        let again = take_handoff(&store, HandoffSelector::Id(id), "second", T1, false).unwrap();
        let notice = again
            .notice
            .expect("a second start must say it was claimed");
        assert!(notice.contains("first"), "{notice}");
        assert_eq!(
            store.handoff(id).unwrap().unwrap().claimed_by.as_deref(),
            Some("first"),
            "the first claim is kept"
        );
    }

    #[test]
    fn latest_takes_only_unclaimed_handoffs() {
        let (store, id) = store_with_one();
        let taken = take_handoff(&store, HandoffSelector::Latest, "me", T1, false).unwrap();
        assert_eq!(taken.record.id, id);
        let err = take_handoff(&store, HandoffSelector::Latest, "me", T1, false).unwrap_err();
        assert!(err.to_string().contains("no unclaimed handoff"), "{err}");
    }

    #[test]
    fn peek_never_claims() {
        let (store, id) = store_with_one();
        for selector in [HandoffSelector::Id(id), HandoffSelector::Latest] {
            let taken = take_handoff(&store, selector, "me", T1, true).unwrap();
            assert_eq!(taken.record.id, id);
        }
        assert_eq!(store.handoff(id).unwrap().unwrap().claimed_ts, None);
    }

    #[test]
    fn missing_id_is_an_error() {
        let (store, _) = store_with_one();
        for peek in [true, false] {
            let err = take_handoff(&store, HandoffSelector::Id(99), "me", T1, peek).unwrap_err();
            assert!(err.to_string().contains("#99 not found"), "{err}");
        }
    }

    #[test]
    fn first_prompt_carries_the_handoff_and_its_author() {
        let (store, id) = store_with_one();
        let record = store.handoff(id).unwrap().unwrap();
        let prompt = first_prompt(crate::prompts::HANDOFF_DEFAULT, &record);
        assert!(prompt.contains("Do X, then Y."));
        assert!(prompt.contains("Finish the parser"));
        assert!(prompt.contains("\"BlueLake\""));
        assert!(prompt.contains(&format!("#{id}")));
        assert!(prompt.contains(T0));
        assert!(!prompt.contains("{body}") && !prompt.contains("{sender}"));
    }

    fn cfg_with_db_dir(dir: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.coordination.db_dir = Some(dir.join("coord").to_string_lossy().to_string());
        cfg
    }

    #[tokio::test]
    async fn resolve_task_reads_the_workspace_store() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_with_db_dir(dir.path());
        let store = crate::ops::coord::open_store(&cfg, dir.path()).unwrap();
        let id = store
            .create_handoff("BlueLake", "t", "the body", T0)
            .unwrap();

        let preview = resolve_task(&cfg, dir.path(), "latest", true)
            .await
            .unwrap();
        assert!(preview.contains("the body"));
        assert_eq!(store.handoff(id).unwrap().unwrap().claimed_ts, None);

        let task = resolve_task(&cfg, dir.path(), &id.to_string(), false)
            .await
            .unwrap();
        assert!(task.contains("the body"));
        let claimed_by = store.handoff(id).unwrap().unwrap().claimed_by.unwrap();
        assert!(
            claimed_by.starts_with("daimonos agent (pid "),
            "{claimed_by}"
        );
    }

    #[tokio::test]
    async fn resolve_task_refuses_bad_ids_and_disabled_coordination() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with_db_dir(dir.path());
        let err = resolve_task(&cfg, dir.path(), "soon", false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--handoff"), "{err}");
        cfg.coordination.enabled = false;
        let err = resolve_task(&cfg, dir.path(), "latest", false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disabled"), "{err}");
    }

    #[tokio::test]
    async fn resolve_task_uses_the_prompt_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg_with_db_dir(dir.path());
        let template = dir.path().join("handoff.md");
        std::fs::write(&template, "HANDOFF {title}: {body}").unwrap();
        cfg.prompts.handoff = Some(template.to_string_lossy().to_string());
        let store = crate::ops::coord::open_store(&cfg, dir.path()).unwrap();
        store.create_handoff("A", "T", "B", T0).unwrap();
        let task = resolve_task(&cfg, dir.path(), "latest", false)
            .await
            .unwrap();
        assert_eq!(task, "HANDOFF T: B");
    }
}
