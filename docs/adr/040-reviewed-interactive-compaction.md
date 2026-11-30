# ADR-040: Replace interactive history only after reviewing a draft

- **Status:** Proposed. The private preview and storage transaction have implementation slices. The local interactive editor can explicitly apply a complete draft. Undo is not available.
- **Date:** 2026-11-28
- **Deciders:** Repository maintainer. The owner confirmed the threshold, retention, undo, and instruction-source policies in [Vikunja #1629](https://vikunja.wint3rmute.com/tasks/1629).
- **Spec:** #1629. Related: [read-only context breakdown, #1567](https://vikunja.wint3rmute.com/tasks/1567).
- **Dependencies:** [ADR-002](002-context-window-compaction.md), [ADR-014](014-sqlite-session-memory.md), [ADR-033](033-live-session-owner-lock.md), [ADR-036](036-oneshot-sessions-and-json-result.md).
- **Supersedes / superseded by:** None. This proposal changes the interactive application step, not the existing headless summary algorithm.

## Context

`AgentSession::compact` chooses complete turns, calls the summary model, and replaces the evicted prefix. If summarization repeatedly fails, it can replace that prefix with a truncation marker. That is not a safe implementation of a **draft** command. A client can also disconnect or review an old draft while another client submits a turn. How can a reviewer inspect and edit a proposed history without silently committing it or undoing later work?

## Decision drivers

The daemon owns history, not the terminal that renders it. A review must survive ordinary client behavior without losing or corrupting the original messages. The archive can contain private tool results. A successful summary call can cost tokens even when the user rejects the result.

## Proposed decision

We will stage a draft separately from canonical history. Bind it to the session, the reviewed history generation, the selected complete-turn range, and the writer epoch. Draft, edit, regenerate and cancel do not write a replacement to canonical history. A failed interactive summary leaves the draft unavailable and keeps the original history. Keep ADR-002's model selection and tool-pair-safe boundaries.

Apply under the daemon's mutation permit and writer fence. Refuse to apply an obsolete generation. Persist the original and the replacement together; publish success only after the transaction commits. Store the original in the session's private storage. Do not put transcript or draft contents in metrics. Undo restores the archived messages, their ordering, and associated turn metadata. Keep the archive for the session lifetime, but expire the undo right when the next model turn starts. Session deletion must remove its archives under the same ownership rules.

At the interactive hard threshold, the default is to block the next model turn for approval. A client disconnect does not silently change that policy. In headless modes that already compact, preserve automatic behavior. Do not enable compaction in named one-shot sessions. Preserve launch-time instruction-source authority when rebuilding the prompt. For example, explicit-only mode must never acquire a home or workspace file through compaction. Failure to read a required source must not partially apply the draft.

## Alternatives and consequences

- **Compact immediately and let the TUI undo it:** a disconnect, crash or new turn could expose an unapproved history. The TUI also cannot enforce the writer epoch.
- **Save a transcript file, then replace the session in a separate write:** a crash between the writes could leave a replacement without a restorable original. A separate file also needs its own privacy and deletion rules.
- **Block every mode for review:** unattended jobs could never progress. Enabling compaction in named one-shot sessions would break ADR-036's saved-prefix contract.
- **Keep undo active after a subsequent model turn:** a restore could silently erase new tool results. Archive inspection remains useful after undo expires.

The storage slice compares JSON values and generation under the writer epoch, not the serialized byte order. It normalizes documented optional record fields but does not discard unknown fields when comparing. It refuses a mismatch, including an unsaved live turn. The caller must persist the current state and revalidate the draft under mutation admission; it must not substitute an older disk read. A stale base, invalid cut, superseded writer, and storage failure are distinct outcomes. The transaction archives the exact stored bytes. A session deletion trigger removes that session’s archive rows even when an older schema-v1 process performs the deletion. This is logical deletion, not a secure-erasure guarantee. The extension is created on first Apply; normal sessions, exports and named one-shot records need no format migration.

Archiving costs disk space. Regenerating drafts costs model usage. Avoid creating archives for cancelled or superseded drafts. Count actual summary calls even when a draft is rejected. Do not charge an archive or summary to `/context`.

## Confirmation and revisit

Use a loopback provider and a restartable real daemon. Capture old history, issue draft and cancel, and compare stored and outgoing messages byte for byte. Apply an edited summary; inspect the next request for the edit, intact pins and tool-call/result pairs. Exercise undo both before and after a model turn starts. Fail a store transaction and kill the daemon around commit; require fully old or fully new history, not a mix. Try a stale draft from a second client. Test instruction changes with explicit-only and confined launch policies. Verify a headless caller never waits for approval and named sessions keep their previous contract.

Revisit if archives exhaust the state directory, if one session needs competing review drafts, or if undo must branch after a model turn. Open implementation questions include negotiated Apply/Undo protocol fields and routing review capabilities across clients. Hooks, pin selection, partial ranges and threshold metrics are tracked in #1629; this ADR does not claim those features exist.

_Anchors:_ src/session_store/compaction.rs::SessionStore::apply_reviewed_compaction, src/agent.rs::AgentSession::compact, src/compaction.rs::choose_cut, src/session_core.rs::SessionCore::clear_history, src/session_store.rs::SessionStore::save_acp_generation_result, src/session_store.rs::SessionStore::delete_writer, src/prompts.rs::load_agent_instructions_explicit_only
