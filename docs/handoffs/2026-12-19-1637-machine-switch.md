# Handoff: continuing daimonos on a new machine

**Written** 2026-12-19 16:37 PST, by a Claude Code session in
`/home/beardface/lab/daimonos`, because work moves to a different laptop.
**Written for** the next agent, on the new machine, with no memory of this
session.

Everything below was verified against the repository and the GitHub API on the
date above. Re-verify anything load-bearing before you act on it — the tree
moves.

---

## 1. Read these first, in this order

1. `AGENTS.md` at the repo root. It is the real onboarding document: repo
   layout, conventions, the opcode/plugin boundary, the test requirements, the
   release rule, and the Vikunja project id map. Do not skip to source code.
2. Vikunja. It is the system of record for status, not the repo. Project
   **30 (`daimonos working code`)** holds most core-server work; project
   **183 (`daimonos-agent`)** holds the agent harness, ACP engine and
   providers. The umbrella is **12**.
3. `.cursor/rules/` and `.cursor/strategies/`, then `docs/adr/` for the
   accepted architecture decisions.

Only then read source.

## 2. Where the tree stands

- `master` is at `606a678` ("Merge pull request #314 …"), which is also
  `origin/master`.
- `Cargo.toml` version is **`0.2.1`**, and 0.2.1 is released. `CHANGELOG.md`
  has one entry under `## [Unreleased]` — the `background list` work below.
- The pinned toolchain is **Rust 1.96.0** (`rust-toolchain.toml`).

**Release rule, because it fires automatically:** a merge to `master` that
changes the version in `Cargo.toml` creates the tag and publishes a release.
A PR that leaves the version alone releases nothing and its changelog entries
belong under `## [Unreleased]`. `Cargo.toml`, `Cargo.lock`, `server.json` and
`CHANGELOG.md` must all agree, and `tests/test_release_version.py` checks it.

## 3. The one thing actually in flight

**[PR #315](https://github.com/beardfaceguy/daimonos/pull/315) — Vikunja
#1752, `background` gains a `list` action.**

- Branch `feat/1752-background-list`, head `32f5c13`, pushed and in sync.
- State as of writing: `OPEN`, `MERGEABLE`, `mergeStateStatus: CLEAN`, and
  **every CI job green** (Cargo test, check + clippy, Rustfmt, MCP integration,
  MCP smoke, musl build, Android APK). `Release on merge` shows `skipping`,
  which is correct — the PR does not change the version.
- What it adds: opcode **28** (`bg_list`), registered in all three required
  places (`protocol::op`, the `ops/mod.rs` dispatcher, `ops/schema.rs`); `list`
  on the `background` action enum and in `prompts/tool_descriptions.toml`;
  opcode 28 documented in `docs/protocol.md`.
- Design point worth preserving: **listing is observation only.** It neither
  reaps nor kills, because settling a finished child SIGKILLs its process
  group.
- If the signalled-job test ever flakes, read `bcf8263` (switched it to
  SIGKILL — a shell cannot be made to report a catchable signal reliably) and
  `5343a36` (stopped it running through two shells) before touching it.

**It is not merged, and merging is the maintainer's call, not yours.** When it
lands, close #1752 and record the commit there.

### One red CI result on `master`, probably a flake

The CI run for the `#314` merge (`606a678`, 2026-12-16) failed, and the only
failing job was **MCP integration tests**; every other job passed. The same
job passes on PR #315's branch, which is based on that exact commit, so this
looks like a flake rather than a real break in `master` — but **it was never
confirmed either way.** Check the latest `master` run before you assume the
tree is green, and if the failure repeats, it is real and needs a task.

Also open and stale: PRs **279** and **280**, both `DRAFT`, both CI
experiments on userns mount tests from November (#1578). #280's own title says
"do not merge".

## 4. What this session did, so you do not redo it

### Vikunja #1727 — closed, no code change

The report was that the `openrouter` provider reports zero token usage.
**It was already fixed**, and the investigation is worth not repeating:

- The `openrouter` provider is an OpenAI/OpenRouter-**dialect** driver, not an
  openrouter.ai-specific client. Pointing `DAIMONOS_AGENT_BASE_URL` at
  CheaperInference still uses that driver, so "openrouter" and
  "CheaperInference" were never two comparable cases.
- Two plausible root causes were **disproved by live probes, not by reading
  code**: streaming without `stream_options` still returns a usage frame, and
  `parse_usage` predates v0.1.8.
- A controlled A/B on the same gateway, same brief, minutes apart, found the
  cause: **v0.1.8 reported `0/0/0`; v0.2.1 reported `24935/112/null`.** The
  fix was the `*_reported` flags (#1734 / ADR-041) — "an unknown split is not
  a measured zero".
- Full evidence is in the comments on #1727.

Two defects fell out of it and are **open and unstarted**:

- **#1763** (project 30) — `analytics.rs` stores `0` where usage is unknown.
  Only `reasoning_output_tokens` is an `Option`; the rest are cast as plain
  values, so `cache_write_tokens` reads `null` in the run document and `0` in
  `analytics.db`. That is the same conflation ADR-041 removed from the
  provider layer, still present one layer down.
- **#1764** (project 30) — published binaries report `source_commit unknown`
  (`src/main.rs`, `option_env!("DAIMONOS_SOURCE_COMMIT")` is never set at
  release build time). Confirmed again on this machine's installed 0.2.1.
  This matters because a consumer is tracking latest rather than a pin, so
  per-run build provenance is the only way to say which build produced a
  result.

### Semantic caching — investigated, rejected, recorded

- **#1766** (project 55, closed) holds the finding in full. Short version: a
  cache hit means no provider call, so the tool call never runs; in chat, hit
  rate and correctness pull in opposite directions; konzern's harness would
  score a hit as `unknown_usage` rather than a win. Do not re-open this from
  scratch — read #1766 first.
- **#1765** (project 55, open) came out of it: investigate vLLM
  `--enable-prefix-caching` in **wintermute** (`~/lab/wintermute`). Exact
  block-level KV reuse, no false-positive risk. None of the three launch
  scripts sets it and `vllm` is unpinned, so the repo does not record whether
  the V1 default already enables it. That is step one of the task.

## 5. Local state that does NOT travel to the new laptop

Read this section before you assume something is missing.

- **Nothing in `docs/handoffs/`.** Four files there were untracked when this
  document was first written; all four were committed shortly afterwards at
  the maintainer's instruction, so the whole directory travels. Two notes on
  reading them:
  - Read `2026-12-17-addendum-usage-and-provenance.md` **before**
    `2026-12-16-daimonos-0.2.1-for-konzern.md`. The addendum supersedes the
    original's section 3, whose provenance advice does not work (#1764).
  - `2026-12-6-overview.md` opens with a notice saying which of its sections
    are stale. Its orientation and conventions still hold; its "current state"
    and "what to tackle next" do not.
- **14 local branches** fully merged into `origin/master` with deleted
  upstreams (`docs/1612-…`, `fix/1612-…`, `release/0.2.0`, `release/0.2.1`,
  and others). They were deliberately left in place rather than pruned. On the
  new machine you simply will not have them, which is fine.
- A scratchpad copy of the **v0.1.8 release binary**, kept as a rollback
  reference. Re-download from GitHub Releases if you need it again. Note it
  has no `--version` flag; identify it via `--help`.
- `/usr/local/bin/daimonos` was **0.2.1** on the old machine. You will need to
  build and install on the new one.

## 6. Setting the new machine up

1. `rustup default 1.96.0` — needed **even though `rust-toolchain.toml` pins
   it**, because the cargo-plugin tests run `cargo` in a temp directory
   outside the repo where the pin does not apply. Without a default, four
   tests fail with `ok: false`.
2. `pip install -r tests/requirements.txt` for the pytest MCP suite.
3. `socat` for manual Unix-socket testing.
4. An agent env file at `~/.config/daimonos/agent.env` with a provider API
   key, for the `agent` / `chat` / `acp` modes. The `mcp` and `daemon` modes
   need none. **Treat whatever key lands there as live** — never print it,
   never commit it, create it under `umask 077`, and mask it in any output.
   The key on the old machine was exposed in a transcript and rotation was
   advised; assume it needs rotating rather than copying.
5. Install the binary and **restart Zed** if you use the ACP engine. Zed
   spawns `daimonos acp` itself, so a stale binary silently keeps serving the
   old behaviour. This was outstanding on the old machine.

## 7. Traps that will cost you an hour each

- **Vikunja paging.** `per_page` is silently capped at 50 — asking for 500
  returns 50 and is *not* an error. Read `total_pages` and page through. Join
  operators are `&&` and `||`, never `and`/`or`, and must not be
  HTML-escaped. Some MCP clients also filter `done` **client-side, one page at
  a time**, which silently reports zero open tasks for projects whose open
  items fall on a later page; that hazard is tracked as **#1075**. Verify your
  client before trusting a filter. For reference, counted by hand on
  2026-12-17: project 30 had 53 open of 144, project 183 had 93 open of 308.
- **Tests are not optional.** New functionality without tests in the same
  change is incomplete, per `AGENTS.md`. Both `cargo test` and
  `python3 -m pytest tests/ -v` must pass, plus
  `cargo clippy -- -D warnings` and `cargo fmt`.
- **Review before every PR.** This project runs a rubber-ducky review of each
  change first; hand-checking your own diff does not count as review, and you
  must never write the reviewer response for your own change.
- **Never add an opcode for an external binary.** External tools go in
  `plugins/` as a `ToolPlugin`. `op::GIT` (15) is a reserved, undispatched
  leftover — do not build on it.
- **No model-facing string literals in Rust.** Prompts live in `prompts/*.md`
  and top-level tool descriptions in `prompts/tool_descriptions.toml`.
- **`DEFAULT_PARAMETER_DESCRIPTION_COUNT`** in `src/tool_descriptions.rs` is an
  independent literal that must be updated whenever a tool parameter changes.

## 8. Where to pick up

In rough order of readiness:

1. Watch **PR #315** and close **#1752** once the maintainer merges it.
2. **#1763** — the analytics zero-vs-unknown defect. Small, self-contained,
   and the evidence is already written down.
3. **#1764** — set `DAIMONOS_SOURCE_COMMIT` at release build time. Also small,
   and it unblocks per-run provenance for a consumer tracking latest.
4. **#1765** in wintermute — prefix caching. Different repo
   (`~/lab/wintermute`); measure before changing flags.
5. For anything larger, go to Vikunja project 30 and 183 and read the open
   queue rather than picking from this list. Priority-4 **#1741** (TUI hang
   with 25% CPU) and the fail-closed family (#1746/#1747/#1749) were the
   standouts when it was last surveyed.
