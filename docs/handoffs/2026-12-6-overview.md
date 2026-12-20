> **Superseded, kept as a record.** Written 2026-12-06/07. The state it
> describes has moved on: the version is no longer 0.1.8 (0.2.0 and 0.2.1 have
> both shipped), task #1734 landed, and #1727 is closed. Its orientation,
> conventions and Vikunja-hygiene sections still hold; its "current state" and
> "what to tackle next" sections do not. For the current position see
> `2026-12-19-1637-machine-switch.md` in this directory.

You are taking over development of daimonos, a Rust "bare-metal OS for AI agents"
currently in its Phase 1 user-space prototype. Repo: /home/beardface/lab/daimonos
(public as beardfaceguy/daimonos).

ORIENT IN THIS ORDER. Do not start by reading source.

1. Read AGENTS.md in the repo root, fully. It is the authoritative guide to repo
   layout, conventions, the opcode/plugin boundary, test requirements and release
   mechanics.
2. Read the Vikunja projects before touching code. They are the system of record
   for status, not the code or git history:
     - project 30  "daimonos working code"  — primary; core tool server
     - project 183 "daimonos-agent"         — agent harness, ACP engine, providers
     - project 25  "Daimonos Documentation"
     - project 12  "Daimonos" (umbrella)
   Vikunja caveats: filters are server-side and trustworthy, but per_page is
   silently capped at 50, so read total_pages and page through. Join operators are
   && and || (never and/or) and must be passed literally.
   Note: in project 183 nearly every task has priority 0 (unset). Do not read the
   priority field as a ranking there.
3. Skim .cursor/rules/ and .cursor/strategies/ (bounded collections, configurable
   limits, env inheritance, no thread-spawn in callbacks, resource lifecycle,
   full-lifecycle tests; Rust collection patterns, memory-safety checklist).
4. Read docs/runtime-modes.md and the accepted ADRs in docs/adr/ relevant to your
   task. ADR-001 (provider boundary) and ADR-002 (compaction) constrain most
   agent-harness work.

CURRENT STATE (verified 2026-12-06/07)

master is clean and green: cargo build clean, cargo test 2355 passed / 0 failed,
clippy -D warnings clean, cargo fmt --check clean, pytest 1052 passed / 18 skipped
/ 0 failed in about 10 minutes. Version is 0.1.8 and has not moved, so nothing has
been released.

Five PRs merged in the last session: 272 (startup cargo probe no longer lets rustup
install a toolchain), 277 (flaky terminate-group test), 302 and 303 (ADR-041), and
297 (the compaction review/Apply slice).

ADR-041 "Usage is reported in tokens, not cost" is Accepted and merged. Monetary
cost is now REMOVED from all active code, not nulled: the Cost struct, the
hardcoded $/M pricing tables in the Anthropic and OpenAI providers, cost_usd in
analytics and the session wire protocol, the TUI and /usage cost lines, the
Android SessionUsage field, the whole benchmark cost chain, and the swebench
experiment spend caps. The project judges performance on TOKENS, not dollars.
Do not reintroduce a dollar figure anywhere, including as a convenience or an
estimate. If a spend ceiling is ever wanted, it is a token ceiling.

Running the pytest suite: the default /tmp is correct now. Do NOT set a long
TMPDIR as a workaround — sockaddr_un.sun_path gives only 107 usable bytes, and a
long prefix makes the Unix-socket tests fail with a misleading
"socket file never appeared".

WHAT TO TACKLE NEXT, in this order

1. Task 1734 (project 183, "Usage parsing fabricates zeros when a provider omits
   the usage frame"). Do this first. parse_usage reads output, cache_read and
   cache_write with unwrap_or(0), so an absent provider usage frame is
   indistinguishable from a measured zero. ADR-041 made tokens the only unit of
   judgement, so a silently fabricated 0 is now the worst failure mode in the
   whole measurement path — there is no dollar figure left to cross-check it
   against. The fix shape already exists in-tree: Usage::prompt_reported (bool)
   and Usage::reasoning_output (Option<u64>) already carry exactly this
   distinction for two fields. Extend it to the rest and make the consumers render
   "unreported" as something other than 0. Keep the ADR-041 D3 invariant intact:
   input excludes cache reads so that input + cache_read + cache_write equals the
   provider's prompt total. The task carries the full measurement evidence.
2. Task 1727 (project 30). This is the original report that 1734 was split out of.
   Its cost half is already resolved by ADR-041. Once 1734 lands, narrow or close
   1727 rather than leaving a stale duplicate open.
3. Task 1726 (project 183, "agent --dry-run does not load the agent env"). Small,
   and it is the config-check surface callers depend on, so its being wrong is
   actively misleading.
4. Task 1619 (project 30, "Tests write to the real ~/.daimonos: give the test
   suite an isolated state directory"). Same class of defect as the toolchain-
   install bug just fixed in PR 272: production code reaching real user state from
   tests. Worth doing while that lesson is fresh.
5. Task 1626 (project 30, "Tool budget tests: four tests still depend on a 1 ms
   deadline race"). Pairs with the flaky-test fix in PR 277.

Larger committed streams, for when the above is clear: the dbunk integration work
(tasks 1575, 1577-1582, including two items marked P0 in their titles — explicit
internal state root, read-only workspace lifecycle) and the context-usage
breakdown chain (1609 then 1567, 1569, 1571, 1572). Ask Patrick before starting
either; they are multi-task streams, not single fixes.

NON-NEGOTIABLE CONVENTIONS

- Test-driven development is required. New functionality ships with tests in the
  SAME change: Rust unit tests in the module's #[cfg(test)] mod tests, plus a
  pytest case in tests/ when the behaviour is observable from outside the process.
  A bug fix ships with a regression test that would have caught it.
- Before declaring anything complete, all four must pass: cargo test,
  python3 -m pytest tests/ -v, cargo clippy -- -D warnings, cargo fmt --check.
  Read pytest's summary line, not just the exit code.
- No hardcoded tunables — they belong in daimonos.default.toml and config.rs.
  No model-facing string literals in Rust — prompts live in prompts/*.md and
  top-level tool descriptions in prompts/tool_descriptions.toml.
- Structured JSON responses only. Use Response::err(code, msg); no panics or
  unwrap() in request paths.
- Never add an opcode for an external binary; external tools are ToolPlugins.
- Provider modules own wire-format translation only (ADR-001). Loop control, tool
  dispatch, compaction and safety decisions live above the LlmProvider trait.
- A structural change to the agent harness gets a numbered ADR in docs/adr/,
  referenced from its Vikunja task.
- Flag any new crate dependency for confirmation rather than adding it.

VIKUNJA HYGIENE — this is part of the work, not paperwork

- Check for an existing task BEFORE starting, and check open PRs too. A full
  investigation was wasted last session by filing a task that duplicated a PR that
  had been open for three weeks. Look first.
- Reference the Vikunja numeric id in the commit subject, e.g.
  "fix(#1734): distinguish an omitted usage frame from a measured zero".
  These are Vikunja ids; this repo tracks no GitHub issues.
- Close the task when the work merges, with a comment recording the commit or PR.
  Shipped-but-still-open tasks are this project's most common drift.
- Never backfill a batch of tasks after the fact.

RELEASES

CI releases on a merge to master only when the version in Cargo.toml changes. To
ship, set the same new version in Cargo.toml, Cargo.lock (package daimonos) and
server.json, and add a ## [<version>] section to CHANGELOG.md. A PR that keeps the
version releases nothing — put its changelog entries under ## [Unreleased].
Konzern pins daimonos v0.1.8 by checksum and needs a release to pick up both
ADR-041 and the 1734 fix, so coordinate the version bump with Patrick rather than
deciding it alone.

Report honestly. If a test fails, say so with the output. If you skipped a step,
say which.