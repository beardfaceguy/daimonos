# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- A request that the provider refuses because of the API key's monthly budget
  is no longer sent again. CheaperInference answers it with status 429, like a
  rate limit, so Daimonos sent it 9 times before the run ended. A configured
  backup model is still tried. ACP and the TUI now name the budget instead of a
  rate limit (vikunja #2295).

## [0.2.8] - 2026-12-31

### Added

- `append_file(path, content)` is a function in `execute_script`, like
  `write_file`. Before, only `tool("append_file", ...)` worked (vikunja #2188).

### Changed

- **The `anthropic` provider now sends the thinking level**
  (`DAIMONOS_AGENT_THINKING`) as `output_config.effort`. Before, every level
  above `off` sent the same request. Without the setting, `medium` is sent. This
  lowers the effort of models whose own default is `high`, such as Opus 5,
  Sonnet 5.5, and Fable. Set `high` to keep it. Opus 5.5, Opus 5.6, and Sonnet
  5.6 have `medium` as their default, so nothing changes for them without the
  setting. See `docs/configuration.md` for the levels of each model (vikunja
  #2187).
- With the level `off`, the `anthropic` provider sends the effort `low` to models
  that cannot turn thinking off. This also applies to the summary requests of
  compaction (vikunja #2187).
- `daimonos agent --resume` refuses a session that 0.2.7 saved, with
  `session_tools_changed`, because the tool descriptions changed. Start a new
  session after the update.

### Fixed

- `read_file` in `execute_script` returned no `content` when the file was read
  before and had not changed. It now always returns the content. A read in a
  script also no longer makes a later direct `read_file` answer `unchanged`,
  because the model has not seen the text (vikunja #2189).
- The level `off` did not turn off thinking for Sonnet 5 and Haiku 5.5 on the
  `anthropic` provider (vikunja #2187).
- Haiku 5.5 and Mythos models on the `anthropic` provider got the general output
  limit of 8,192 tokens, although they think by default. They now get the limit
  of the other thinking models, 32,000 (vikunja #2187).

## [0.2.7] - 2026-12-28

### Added

- Fresh-session handoffs. An agent leaves a handoff for a new agent with the
  new `handoff` tool (`create`, `list`, `claim`), and
  `daimonos agent --handoff <id|latest>` starts a session whose first prompt
  is that handoff, in place of copying a handoff prompt from one session into
  another. Handoffs are stored with agent mail, per workspace, and each is
  claimed once. The first prompt comes from the new `prompts/handoff.md`
  (`[prompts] handoff`); the size limits are `[coordination]
  handoff_max_title_chars` and `handoff_max_body_chars`. The tool contract is
  now 1.2.0. See the ADR-009 amendment and `docs/features.md`.
- An API error of the `anthropic` provider names the `request-id` of the reply
  when the error text does not have it (vikunja #2082).

### Changed

- `daimonos agent --resume` refuses a session that 0.2.6 saved, with
  `session_tools_changed`, because the new `handoff` tool changes the tool list.
  Start a new session after the update.

### Fixed

- A run on the `anthropic` provider ended when the API rejected the signature of
  earlier thinking ("Invalid `signature` in `thinking` block"), also when it had
  accepted the same signature before. Daimonos now leaves out that thinking and
  all thinking after it, and sends the request again once. The thinking stays
  out for the rest of the session. The log has a warning with the event
  `provider_rejected_thinking`. If the second request is rejected too, the run
  ends with the error as before (vikunja #2082).

## [0.2.6] - 2026-12-28

### Added

- The `anthropic` provider reports the thinking tokens that the API lists, as
  `reasoning_output_tokens` (vikunja #2078).

### Fixed

- The `anthropic` provider read the input and cache counts of a streamed reply
  only from its first event. Some gateways send zeros there and the real counts
  in the last event. A run then reported 0 input tokens and unknown cache
  counts. The counts of the last event are now used, and zeros in the first
  event are no longer reported when the stream breaks off. A reply that lists
  its cache writes only by lifetime (`cache_creation`) now has a cache write
  count, also when it is 0 (vikunja #2078).
- `claude-sonnet-5` models on the `anthropic` provider got the general output
  limit of 8,192 tokens, although they think by default. They now get the limit
  of the other thinking models, 32,000 (vikunja #2078).
- A run with a newer Claude model could end with the error "is bound to a
  different conversation". These models accept their signed thinking only when
  everything before it is unchanged, but Daimonos shortens old tool calls and
  results, compacts, and adds notices to the system prompt for one request. The
  `anthropic` and `openrouter` providers now leave out the signed thinking that
  such a change makes invalid. Signed thinking in a session saved by an earlier
  version is left out once on the `anthropic` provider (vikunja #2079).
- The summary request of compaction asked for a temperature and for no thinking,
  which newer Claude models reject. The old turns were then dropped without a
  summary. These settings are now left out for the models that reject them, on
  both providers (vikunja #2079).
- The `anthropic` provider lost `redacted_thinking` blocks. They are now sent
  back like other thinking (vikunja #2079).
- The `anthropic` provider counts a missing cache read as 0 when the same reply
  reports a cache write. Without this, a run that first writes the cache through
  CheaperInference had no total of cache reads (vikunja #2079).
- The `agent_runs` table of `analytics.db` stored a number for a token count that
  the result document of the same run reported as `null`: `0`, or the sum of the
  replies that did report it. Such a count is now NULL. An existing database is
  changed the first time this version records to it; 0.2.5 can still use it
  after that. Old rows keep their numbers, because nothing recorded which of
  them were unknown. `daimonos --stats` prints `unknown` for a total that no run
  reported, says how many runs left a count out, and calculates the cache hit
  rate only from runs that reported both the input and the cache reads
  (vikunja #1763).
- When an ACP session changed to the next model of `DAIMONOS_AGENT_MODELS`
  after a provider failure, the request to that model had an empty assistant
  message at the end, which a provider can reject. The message is now dropped.
  This affected the `openrouter` provider (vikunja #1882).

## [0.2.5] - 2026-12-25

### Fixed

- When a provider broke off the same reply three times in a row, `final_text`
  of a one-shot run could have only the end of the answer, with
  `stop_reason: "end_turn"` and exit code 0. The model was told to continue the
  partial text of the third reply. The partial text is now dropped and the whole
  reply is requested again. Only 0.2.4 has this defect (vikunja #1880).

## [0.2.4] - 2026-12-25

### Changed

- Daimonos starts faster: about 90 ms instead of 210 ms on a laptop with all
  supported tools installed. It now checks which tools are installed at the
  same time instead of one after another. The same tools are offered as before.
  A machine with no spare CPU gains little (vikunja #1836).

### Added

- The log has a `provider_usage_reported` event for each provider reply, with
  the token counts as the provider reported them and the names of the counts it
  left out. It has no prompt or reply text (vikunja #1870).
- The log has a `provider_error_ended_run` event when a provider error ends a
  run, and an `old_tool_results_dropped` warning when old tool results are
  removed from the context (vikunja #1875).

### Fixed

- A provider reply that ended without a finish reason ended the run at once,
  with `stop_reason: "error"` and no `error_message`. It is now retried like a
  lost connection, within the same limits, and each attempt counts in the token
  totals. Every error now has a message: it names a finish reason that Daimonos
  does not know, and with the `openrouter` provider it includes an error that
  the gateway sent inside the reply, which was ignored before (vikunja #1875).
- A token count in the `--output json` document is now a complete total or
  `null`. If one reply reported cache writes and the next left them out, the
  document gave the sum of the first as the total of the run, which made the run
  look cheaper than it was. **Meaning change:** `input_tokens`, `output_tokens`,
  `cache_read_tokens` and `cache_write_tokens` are now `null` when any reply left
  the count out, or when a request failed in a way that may have been charged,
  such as a broken stream that was then retried. A caller can therefore see
  `null` where it saw a number before. No field was renamed, and
  `schema_version` stays 1 (vikunja #1870).
- With the `anthropic` provider, a stream that ended early reported the
  placeholder output count from its start as the real one. It now reports none
  (vikunja #1870).
- `daimonos --version` reports the commit the binary was built from. Every
  published binary up to 0.2.3 reported `source_commit unknown`, because no
  release build set the value. A build from a Git checkout now reports its
  commit too, with `-dirty` if a file that goes into the binary had an
  uncommitted change. A build without Git metadata still reports `unknown`
  (vikunja #1764).

## [0.2.3] - 2026-12-24

### Added

- The `background` tool has a `list` action. `poll` and `kill` need the pid that
  `start` returned, so an agent that lost it, for example to context compaction,
  could not reach its own running job. `list` returns each job of the session
  with its pid, command, arguments and state: running, or the exit code or
  signal that ended it. It changes nothing: `poll` still collects the result.
  The new setting `process.background_command_max_chars` (default 500) limits
  the command text kept for each job (vikunja #1752).

## [0.2.2] - 2026-12-24

### Changed

- Releases no longer include macOS binaries for now. 0.2.1 is the last release
  that has them; for a newer version on macOS, build from source
  (vikunja #1818).

### Fixed

- With the `openrouter` provider, streamed replies now carry token counts from
  gateways that send them only on request. Such a run reported `null` for every
  token count, including `cache_read_tokens`, so a caller could not see whether
  prompt caching worked. Streaming requests now send
  `stream_options: {"include_usage": true}` (vikunja #1814).

- With the `openrouter` provider, a reply cut off at the output token limit is
  reported as `max_tokens` instead of `error` with "unknown error". Chat
  completions marks such a reply with `finish_reason: "length"`, which was not
  recognised, so `DAIMONOS_AGENT_AUTO_CONTINUE` never applied to it either
  (vikunja #1809).

- With the `openrouter` provider, `DAIMONOS_AGENT_PROMPT_CACHE=on` now applies to
  Claude models under any gateway's name, such as `claude-sonnet-5.6`. The cache
  marker was sent only for IDs that start with OpenRouter's `anthropic/` prefix,
  so other gateways got no marker and no caching, without a message. When
  caching is on and the selected model gets no marker, one warning per run now
  says so (vikunja #1813).

## [0.2.1] - 2026-12-15

<!-- Corrected 2026-12-16: the two vikunja #1612 entries were originally
     filed under [Unreleased]. They shipped in 0.2.1 -- the tag and master are
     the same commit -- so the copy distributed with the 0.2.1 artifacts
     understates that release. Entries are ordered by merge date. -->

### Added

- `execute_script` gains `try_tool(name, ...)`, which reports a failed call as
  `{ok: False, error: ...}` instead of ending the script. Starlark has no
  `try`/`except` and every failure inside `tool()` is fatal, so a script that
  probes anything it is not already sure of could not be written at all. It
  dispatches through the same policy gate as `tool()`, so it cannot reach a tool
  the run's allowlist refuses. `tool()` is unchanged and still fail-fast
  (vikunja #1751).

- `background`, a tool for a command that must outlive the call: actions
  `start`, `poll` and `kill`. The opcodes behind it (9, 10, 11) have always
  implemented background jobs, but were never exported, so no MCP or agent
  client could reach them -- leaving `exec`, whose child is killed on return, as
  the only way to run anything. A read-only session refuses it exactly as it
  refuses `exec`, since it spawns an arbitrary process (vikunja #1612).

### Fixed

- `exec` no longer reports plain success for a background process it destroyed.
  It owns its child's Unix process group and SIGKILLs the group once the call
  settles, which is deliberate and unchanged, but the result said only `exit 0` --
  so a `nohup ... &` job returned a valid-looking pid for a process that was
  dead moments later, and a reported incident lost a `pg_dump` and spent a
  session finding out why. A successful result now carries
  `retired_descendants` and a warning naming `background` as the supported path.
  Detection is Linux-only: elsewhere a signal probe cannot tell a running
  descendant from a zombie, and rather than accuse a successful command of
  destroying work that in fact finished, those platforms report nothing
  (vikunja #1612).

- A script whose inner tool call fails no longer discards the work it did first.
  Any failure inside `execute_script` ends the Starlark program, and the print
  log was captured only *after* the early return, so a batch that failed on its
  third of five probes answered with nothing at all — pushing agents back to one
  tool call per script, which is what batching exists to avoid. The failure now
  carries whatever `print` emitted before it. It is still a failure: carrying it
  as a field on a successful result was tried first and rejected, because a
  caller that did not know about the new field would read a failed script as a
  clean one.

- A tool call that carries no tool name is answered as the malformed call it is,
  instead of being dispatched as a tool lookup. An empty `function.name` reached
  the availability check and came back as `tool '' not available in agent mode`,
  which describes the final hop and reads as a mode-gating or allowlist fault. A
  live agent spent an entire session investigating gating, tier maps and resolver
  caching on the strength of that message, while the real fault — its own call
  carried no name, with the arguments intact — was never stated. Such a call now
  returns the `tool_name_missing` code, says to re-emit with the same arguments,
  and lists the valid tool names, so the next turn can recover. A name that is
  present but unknown keeps its existing answer, and the malformed call still
  receives a result for its `tool_call_id` as the dialect requires
  (vikunja #1750).

## [0.2.0] - 2026-12-15

### Added

- The local container accepts a caller-selected workspace and MCP arguments. `daimonos --version` reports its package, source revision, and independent tool-contract version.
- `--read-sha256` includes complete stored-byte digests on filesystem and pinned Git reads, including paged and bounded results.
- `--offline-tools` serves four local evidence tools over MCP stdio or a Unix socket. It refuses network-capable producers and subprocess tools.
- `--analytics-off` disables local analytics collection for a run and its session daemon. It leaves an explicitly requested local audit active.

### Fixed

- Confined path resolution retries a kernel resolution race instead of
  surfacing it as a refusal. `openat2(2)` fails with `EAGAIN` when a
  concurrent rename or mount means it cannot prove a `..` traversal stayed
  beneath the root, and documents the call as retryable; nothing retried it,
  and the errno fell through to a generic `path_read_failed`. That masked the
  real policy verdict — an escaping symlink was reported as an I/O error
  rather than `symlink_refused` — non-deterministically, under load. Every
  `openat2` call site now retries up to `[reviewer.tool_limits]
  max_resolve_retries` times in all (default 5), and a spent budget says so
  instead of reading as an unreadable path (vikunja #1742).

- TUI mode (`agent --interactive`) no longer repaints the transcript 20 times
  a second while idle. The 50 ms render tick drew unconditionally, with no
  dirty tracking anywhere in the event loop, so an idle session with a 90-turn
  transcript burned roughly half a core redrawing identical frames. The tick
  now draws only when a session update has arrived since the last draw;
  terminal input still draws immediately, as it always did (vikunja #1741).

- The agent logs every provider attempt before it is issued, and a turn logs
  that it started and how it ended. The retry loop recorded only *failed*
  attempts, so an attempt that hung was indistinguishable in the log from one
  that was never made, and no turn-lifecycle event was logged at all — a
  user-visible `[turn interrupted]` produced no line. Together these made a
  reported hang impossible to date or localize from its log. New events:
  `provider_attempt_started` (attempt, max_attempts, model, generation
  ordinal) on `daimonos::agent`, and `turn_started` / `turn_ended` (session
  id, and `idle` vs `cancelled`) on `daimonos::session_core`. All at INFO: a
  line nobody sees at the default level would not have helped (vikunja #1741).

- An omitted provider usage frame is no longer reported as a measured zero.
  `parse_usage` read the token fields with `unwrap_or(0)`, so "the gateway
  never sent usage" was indistinguishable downstream from "the model produced
  nothing" — and since usage is now reported in tokens only (ADR-041), no cost
  figure remained to contradict a fabricated zero. `Usage` tracks whether each
  count was reported, following the `prompt_reported` marker already in tree,
  and the ADR-036 one-shot result document renders an unreported count as
  `null` rather than `0`. Tracked per field, because the dialects differ: the
  native OpenAI Responses API has no cache-write field at all, and
  `prompt_tokens_details` is absent on vLLM, Ollama and most self-hosted
  gateways (vikunja #1734).

- `git_read show_file` now applies `--tool-input-bytes` to the full pinned blob even without a digest. Other Git reads refuse input or entry budgets they cannot enforce. Calls without those limits keep their previous behavior.
- Startup `cargo` availability probe no longer installs a Rust toolchain. The
  probe now sets `RUSTUP_AUTO_INSTALL=0`, so inside a project that pins a
  toolchain via `rust-toolchain.toml` the rustup shim fails fast as
  "toolchain is not installed" instead of downloading ~615 MB into
  `$HOME/.rustup` when the toolchain is absent.

## [0.1.8] - 2026-11-24

### Security

- **The agent frontends do not load the workspace `daimonos.toml`** (ADR-039).
  `agent`, `chat`, `acp`, and the session daemon took their configuration from
  `<workspace>/daimonos.toml` when it existed, before the user file. That file
  comes with the workspace, which can be a repository of another party, and
  the configuration names what an agent run starts and where its data goes.
  These modes now load the file that `--config` names, else
  `~/.config/daimonos/config.toml`, else the defaults. Startup prints one line
  when a workspace file exists and is not loaded. To use the workspace file,
  pass `--config <workspace>/daimonos.toml`. The MCP server modes are
  unchanged. Versions up to 0.1.7 are affected.

## [0.1.7] - 2026-11-24

This release has the reviewer-runtime options (#282), the agent env file and
ACP signal fixes (#288), and a security fix for the workspace `agent.env`.

### Security

- **The workspace `agent.env` cannot set connection, approval, or network
  settings** (ADR-038). `<workspace>/agent.env` comes with the workspace, which
  can be a repository of another party, and it ranked above the user file. It
  could set the provider endpoint that receives the requests and the API key
  of the user file, the approval mode and tool lists, and the proxy of the HTTP
  client. These lines are now ignored and reported on stderr:
  `DAIMONOS_AGENT_PROVIDER`, each `DAIMONOS_AGENT_*_BASE_URL` and
  `DAIMONOS_AGENT_*_API_KEY`, `DAIMONOS_AGENT_ENV`, the approval settings, the
  proxy and certificate variables, and the user directory variables (`HOME`,
  `XDG_*_HOME`). Set them in
  `~/.config/daimonos/agent.env`, in the file that `--agent-env` names, or in
  the real environment. Versions up to 0.1.6 are affected.

### Added

- **Cooperative tool budgets (FR-19, ADR-031).** Three default-off, global
  options limit one top-level tool call: `--tool-timeout-ms N` (a deadline),
  `--tool-input-bytes N` (a limit for the file and git content that the call
  reads or scans), and `--tool-max-entries N` (a limit for the directory
  entries that the call walks; the name is proposed).
  - A deadline hit returns `tool_timeout`. A byte or entry hit returns
    `tool_input_limit` with the limit, the configured value, and the consumed
    value. A hit returns no partial result and writes the `limit_hit` audit
    event.
  - `search` in content mode charges the bytes that it scans and stops during
    the scan. `ls` stops the walk at the entry limit.
  - `batch` and `execute_script` share one budget with their children.
  - A subprocess of `exec`, `git_read`, or a plugin is stopped at the deadline
    with its process group.
  - Under an input or entry limit, a tool that cannot meter its input is
    refused with `tool_policy_unsupported`: `exec`, the process plugins, the
    index search, and each tool that is not on the admission list.
    `tool_pipeline` is refused under each budget option. A budget option with
    `--worker-config` is refused at startup (exit `2`).
  - Without the options, each tool is unchanged.
- **`--capability-probe-payload` (FR-04).** A default-off `agent --print`
  option (ADR-027) that sends exactly one unretried capability probe before any
  evidence tool runs, proving the endpoint can drive the same final-answer tool
  the run depends on. It requires `--final-output` and `--model-profile`
  (omitting either is a startup refusal, exit `2`, naming the option) and is
  agent-only (`chat`, `acp`, the session daemon, and `--dry-run` refuse it).
  The caller's minimal payload is validated locally against the final-answer
  schema before anything is sent (invalid payload → exit `2`, no request). The
  probe offers the byte-equivalent frozen run tool catalog; a pass is exactly
  one schema-valid final-answer call and the run proceeds, while every other
  outcome — text only, the wrong tool, two or more calls, invalid arguments, or
  an endpoint error (503, 3xx redirect, timeout) — yields the distinct
  `model_unsupported` exit (`21`) with no further work and no returned call
  executed. The probe is one HTTP attempt regardless of the profile's retry
  setting, counts against the `--final-output` `max_model_requests` ceiling,
  and (with `--audit-path`) is recorded as one `probe_result` event that never
  contains the credential value. No live credentialed endpoint is required. New
  module `src/capability_probe.rs`; model-facing wording in
  `prompts/capability_probe.md`. See ADR-027 and `docs/configuration.md`.
- **Audit reconciliation for probes, limits, and controlled transport
  (FR-04).** The terminal `run_end` audit record now always matches the
  process exit through one source: a failed probe records `model_unsupported`
  / `21`, and a `--final-output` ending records `20`
  (`structured_output_failed`) or `24` (`model_request_limit`). When the
  controlled transport serves a request, its `model_request` audit event now
  carries the observed `http_status`, `retry_index`, and the profile's `wire`,
  and the probe's single endpoint request is recorded on its `probe_result`
  event with the same `http_status`/`retry_index`/`wire` and its
  endpoint-reported `usage` token counts (FR-04 req 19). An unset profile
  credential refuses the run identically with or without the probe flag, and
  sends no request.
- **`--worker-config` (FR-05).** An opt-in, default-off `agent --print` option
  for credential-free worker execution (ADR-028). The model-side process holds
  the credential and reaches the endpoint but executes no tool itself: every
  non-final tool call is routed to a caller-supplied MCP-stdio worker named in
  a JSON control file (`workers` map of name -> `{command, args, env}`) or
  refused, with no local/native/opcode/script fallback. Each worker child is
  launched from a cleared environment (`env -i`) plus only its explicit `env`
  map, so no credential, provider configuration, or inherited variable reaches
  its env, argv, or initialization. Worker tools are discovered before the
  catalog is frozen and exported as `mcp__{worker}__{tool}`, so `--tool-allowlist`
  and `--audit-path` treat them uniformly; the allowlist is their sole run-policy
  gate (worker tools are the caller's sandbox and are not path-checked or refused
  under `--workspace-read-only`). The final-answer tool (`--final-output`) stays
  intercepted and validated model-side and is never forwarded to a worker. A
  malformed/empty control file fails closed at startup (`run_configuration_invalid`,
  exit 2); a required worker that cannot launch, or that exits/stalls during a
  call, aborts the run with the distinct `worker_unavailable` (exit 22), records
  the failed dispatch in the audit under the `worker` route, and runs no later
  tool. Agent-only: refused in `--interactive`/`--dry-run` and absent from the
  `chat`, `acp`, and session-daemon frontends. New module `src/worker_runtime.rs`
  and `mcp_bridge::connect_worker`. See ADR-028 and `docs/configuration.md`.
- **`--audit-path` (FR-04).** A global, default-off option that writes a
  caller-requested, privacy-preserving run audit: one private JSONL file
  (`O_CREAT | O_EXCL`, mode `0600`, never appended) with a versioned
  lifecycle (`run_start` … `run_end`), `model_request`, `tool_call`, and
  `tool_refusal` records sharing one `run_id` and a monotonic `sequence`. It
  is independent of optional analytics and OTLP export and works without
  controlled transport or a model profile. Credentials, URL userinfo/path/
  query, prompts, bodies, headers, and tool argument/result contents never
  enter the record; arguments and results are SHA-256 hashes of canonical
  (sorted-key) bytes, only the credential variable name and base-URL host are
  recorded, and unavailable metadata is explicit `null`. Unlike OTLP's
  fail-open tracing, a requested audit is required: an open/write/finish
  failure (including an existing destination, or exceeding
  `[reviewer.audit]` `max_event_bytes`/`max_events`) stops the run with exit
  `23` (`audit_write_failed`) — an open failure before any model request, a
  mid-run failure before further model or tool work. With `--state-dir` the
  path must be under the state root (else exit `2`, naming the option and
  path); otherwise it must be outside the workspace. New module
  `src/run_audit.rs`. See ADR-026 and `docs/configuration.md`.
  The audit is written only by the one-shot `agent --print` frontend; every
  other frontend that accepts the global option (`chat`, `acp`, the MCP
  server, the session daemon, the interactive agent, and `agent --dry-run`)
  refuses `--audit-path` at startup with exit `2` (`run_configuration_invalid`,
  reason `audit_unsupported_frontend`) rather than run a falsely-audited
  session. The terminal `run_end` record is written before any assistant
  output is published, and its `status`/`exit_code` come from the same
  terminal source as the process exit. The typed `AuditEvent` renders the same
  JSON that is streamed to the file.
- **`--workspace-read-only` (FR-07).** A global, default-off option that
  prohibits every Daimonos-initiated workspace mutation end to end (startup,
  tool calls, teardown). Workspace mutations are refused with
  `workspace_write_forbidden` and opaque, unmediatable tools (`execute_script`,
  arbitrary `exec`, the repair helper, external CLI plugins) with
  `tool_policy_unsupported`, at every dispatch boundary; an allowlist cannot
  override the refusal. `execute_script` is refused before any Starlark runs in
  every frontend — over MCP/daemon and in `daimonos agent` / `chat` / `acp`
  (the shared agent run loop) — not only on the MCP path. Read tools, including
  `git_read`, keep working, and internal state uses `--state-dir`; the
  startup-guarded internal writers are a single registry
  (`run_policy::INTERNAL_WRITERS`, incl. the request-trace directory W11)
  cross-checked against the INVENTORIES.md W-rows by a completeness test.
  Central admission table in `src/run_policy.rs`. See ADR-022 and
  `docs/configuration.md`. Startup refusals use the reserved exit-2 shape
  (`code: run_configuration_invalid`, `reason: workspace_write_forbidden`), the
  same as a state-authority failure. `--workspace-read-only` is part of a
  session daemon's launch identity, so a read-only client spawns a read-only
  daemon and will not attach to one started without it. The request-trace
  startup guard resolves `DAIMONOS_OPENROUTER_TRACE_DIR` through the writer's
  own resolver, so the guard and the writer agree on the destination.
- **Controlled model transport** (`daimonos agent --model-profile <PATH>`,
  ADR-025, FR-04 transport requirements 1-13). An opt-in, profile-scoped request
  transport: one caller-owned JSON object supplies the five required values
  (`provider_label`, `model`, `base_url`, `wire`, `credential_env`) plus optional
  `max_tokens`, `timeout_ms`, `request_retries`, `proxy`, and `extra_body_fields`.
  A partial profile fails at startup naming the missing value(s). Requests carry
  only the fixed body/header set, set automatic tool choice explicitly (never a
  forced choice or provider `strict` flag), send no sampling parameters, use the
  stable endpoint path, and suppress ambient headers, telemetry, redirects, and
  ambient proxies. `max_tokens` is caller-owned with no built-in default:
  mandatory on the `messages` wire (a profile omitting it fails at startup) and
  omitted on the `chat` wire unless the caller set it. `extra_body_fields` are
  validated at startup and refused before any request if they overwrite a
  protected field or carry any sampling, forced-choice, strictness, streaming,
  or multi-choice parameter on either wire. Default off; legacy provider behavior is unchanged. The flag
  is honored only by the one-shot send path and fails closed when combined with
  `--interactive` (the interactive TUI routes through the session daemon, which
  carries no profile). Caller `request_retries` is bounded by the model-request
  ceiling (`100`, ADR-025).
- **Self-contained full tool schemas (FR-15).** A new global `--full-tool-schemas`
  flag (equivalent to `[mcp] full_tool_schemas = true` / `DAIMONOS_MCP_FULL_SCHEMAS=1`)
  turns on an opt-in mode that serves and exports a full, self-contained JSON
  Schema draft 2020-12 document for every tool instead of the default stripped
  placeholders. Before any model request, serving, or export, each schema is
  validated offline (`src/schema_contract.rs`, reusing the ADR-024 validator):
  external references, recursive reference cycles, non-2020-12 documents, and
  cross-tool definition-name collisions are refused with run reason
  `schema_unusable`; an endpoint-specific rejection stays a probe failure, never
  a guessed startup blacklist. Honored on every frontend (MCP server,
  `tool-contract`, agent, chat, ACP) and carried in the session-daemon launch
  identity. Default off; terse/lazy serving is unchanged. See
  [ADR-030](docs/adr/030-self-contained-full-schemas.md).
  - For an agent frontend the option does not change the model request (tool
    schemas are already full) and adds only the startup self-contained check;
    the three switches (`--full-tool-schemas`, `DAIMONOS_MCP_FULL_SCHEMAS`,
    `[mcp] full_tool_schemas`) all run that same check. The check now also covers
    the caller-supplied `--final-output` final-answer schema: it is offered
    unchanged but refused as `schema_unusable` (exit 20, final-output error
    shape) when it contains a recursive reference cycle. The self-contained
    check follows every in-document reference form with proper 2020-12
    URI/anchor semantics: a percent-/`~`-decoded JSON-pointer `$ref`, a
    plain-name `$anchor`, a `$dynamicRef` to a `$dynamicAnchor`, and a `$ref`
    naming the document's or an embedded resource's `$id` (absolute or relative
    to the base, with or without a fragment); a reference it cannot resolve
    inside the document is refused `schema_unusable` and named, never fetched
    (fail closed). Definition-name clash refusal applies only to Daimonos-owned
    definitions; a supplied schema is never refused for a definition name.
  - The self-contained check reads *schema positions only*: a `$ref`-shaped
    object that is the data of a `const`/`enum`/`default`/`examples` keyword is
    not a reference, so it is not followed and such a schema is accepted and
    offered unchanged; a reference under a keyword the check does not recognize
    is read conservatively (fail closed); and two schema positions declaring the
    same `$id` or anchor are refused as `schema_unusable` with the duplicate
    named (the static index never silently replaces an identifier).
  - The self-contained check follows local references *iteratively* (an explicit
    work list, not call recursion), so a large but finite, non-recursive `$ref`
    chain — hundreds of thousands of linked definitions — is analyzed without
    ending the process by a signal and is accepted (exit 0) just as the default
    mode accepts it; a chain that closes into a cycle is still refused
    `schema_unusable`. Only a pathological document with millions of schema
    positions exhausts the static-analysis budget and is refused
    `schema_unusable` (exit 20) — never a crash. That budget is a fixed internal
    guard of 10000000 steps, not a configuration key.
  - An explicit `--full-tool-schemas` flag now wins over the
    `DAIMONOS_MCP_FULL_SCHEMAS` variable for every value: a false-y variable
    (`0`/`false`/`off`/empty) no longer silently masks the flag. Without the
    flag the variable still wins over the `[mcp] full_tool_schemas` config key
    (precedence unchanged).
- **Tool contract (FR-13).** `daimonos tool-contract` prints a deterministic,
  session-free JSON dump of the effective tool contract (contract version,
  effective options, and the effective tools with their schemas), reusing the
  live MCP serving pipeline so the dump equals what the server serves for the
  same inputs. The contract carries its own version (`1.0.0`), reported over MCP
  initialization in `_meta["io.daimonos/tool-contract-version"]` and tracked in
  `docs/tool-contract-changelog.md`. See
  [ADR-029](docs/adr/029-effective-tool-contract.md).
- **Default behavior change (FR-13, no opt-out).** Every MCP `initialize`
  response now carries the additional `_meta` key
  `io.daimonos/tool-contract-version`; this is unconditional (required by
  AC-13.2) and has no option — the existing `server-kind` meta and
  `serverInfo.version` (binary version) are unchanged. The session-free
  `daimonos tool-contract` command also writes no state artifacts, including no
  secure log file in the resolved state directory.
- **Owned path annotations (FR-14).** Every Daimonos-owned tool argument whose
  value is a filesystem path, a glob, or a directory to walk — including the
  elements of path arrays — now carries the standard JSON Schema annotation
  `"x-daimonos-path": true` in the served and exported schemas, so a caller can
  enumerate a tool's path slots without a hand-written list. Opaque
  command/script/argv strings, agent-mail reservation glob patterns, URLs, and
  caller-provided worker / final-answer schemas are deliberately not marked.
- **Default behavior change (FR-14, no opt-out).** The path annotations above are
  added unconditionally to the served schemas (there is no option to disable
  them). They are purely additive metadata: no existing schema key, tool, or
  argument is changed or removed. Because a newly populated schema annotation is
  an additive contract change, the tool-contract version moves from `1.0.0` to
  `1.1.0` (`docs/tool-contract-changelog.md`); the binary version
  (`serverInfo.version`) is unchanged.
- **Scope of the path marks (FR-14).** The marks are caller-facing metadata:
  they are carried by the `tool-contract` dump, `tools/list`, and
  `get_tool_schema`, and are deliberately **not** sent to the model endpoint
  (the schemas handed to the model stay unchanged per FR-15). In the initial
  exposure tier the dump and `tools/list` serve a full schema for 21 of the 35
  tools, so the dump shows the marks only for those tools (6 of which have path
  arguments); for the other 14 tools whose initial-tier schema is stripped to
  `{"type": "object"}`, a caller reads the marks through `get_tool_schema`,
  which returns the complete annotated schema. FR-15 full self-contained schemas
  (WP17) will remove this limitation.
- **Structured final output** (`daimonos agent --final-output <control.json>`,
  ADR-024, FR-01). Opt-in, default off. A run ends only when the model makes a
  single call to a caller-designated final-answer tool whose arguments validate
  against the caller's Draft 2020-12 JSON Schema (validated offline with
  `jsonschema` 0.60.2, format assertion on, external references refused without
  I/O). On success the process emits exactly the validated argument JSON plus
  one newline on stdout and exits 0; a typed failure emits a bounded JSON error
  (`reason`, `validation_errors`, `attempts`, `model_requests`) on stderr and
  exits 20; the inclusive model-request ceiling emits reason `turn_limit` and
  exits 24. Corrective retries are bounded independently of the model-request
  count, a mixed ending executes none of its calls, and the flag is refused on
  frontends that cannot honor it (interactive, dry-run, chat, ACP, daemon).

- **Explicit-only configuration** (`--ignore-config-files`, FR-09, ADR-021).
  A global, default-off run option that refuses every implicit configuration
  source (environment files, config files, agent instructions, skills, default
  MCP/Zed settings, ignore files, and file-defined CLI plugins) so a hostile
  workspace or home file cannot configure an opted-in run. Explicit
  caller-supplied inputs (`--config` and the paths it names, `--agent-env`,
  `--agent-instructions`) remain honored, and each ignored source is reported
  by path at startup. The setting is pinned into a session daemon's launch
  identity.
  Ignore-file suppression (D08) covers every walker an opted-in run can reach:
  content `search`, `search mode="files"` (the filename index), their confined
  `--confine-paths` equivalents, and `snapshot` create/restore.
  The over-broad-root index warm-up preflight honors the policy too, so a
  hostile `.gitignore` cannot change which paths an opted-in run eagerly
  indexes. A process-level test confirms that under the option a hostile
  workspace `agent-instructions.md` never reaches the model request.

- **No-spill tool output** (`--no-output-spill`, config `tool_output.save_full_output = false`;
  ADR-021 / FR-11). Bounds oversized tool results in place: the producer writes
  no full-output spill file and emits no saved-file pointer, on the native,
  process, background-process, reformat, and old-result-pruning routes.
  Background processes (`bg`/`poll`) hold bounded output in memory instead of
  writing an artifact file and advertise no `log` path. Truncated results keep
  explicit truncation plus paging/narrowing guidance. Default behavior (a spill
  file and a `full output saved to` pointer) is unchanged when the flag is
  absent.

- **`--no-follow-symlinks`.** Independent no-follow filesystem policy (FR-12,
  ADR-022): every symlink is reported as a link with its literal target text and
  is never read or walked through, including intermediate directory links and
  links named as a tool/walk scope. Combines with `--confine-paths`; default off
  leaves behavior unchanged.

### Fixed

- **An explicit `--agent-env` file lost to the home `agent.env`** (ADR-037,
  vikunja #1623). Daimonos loads `<workspace>/agent.env` and
  `~/.config/daimonos/agent.env` into the process environment at startup, and
  their values then replaced the values of the file that `--agent-env` or
  `$DAIMONOS_AGENT_ENV` names. A run with `--agent-env` on a host with a home
  `agent.env` used the provider endpoint, the model, and the API key of the
  home file. The order is now: real environment, then the explicitly selected
  file, then the implicit files. With an explicitly selected file, the
  connection settings (provider, base URL, API key) never come from an implicit
  file. A run without an explicit selection does not change.
- **A signal during `daimonos acp` startup killed the process** (vikunja
  #1623). The handlers for SIGTERM, SIGINT, and SIGHUP were installed after the
  startup requests to the provider. They are now installed before those
  requests, and a signal during them ends the process with exit code 0.

### Changed

- **Releases start from CI.** A merge to `master` that changes the version in
  `Cargo.toml` creates the tag and starts the Release workflow. A merge that
  keeps the version releases nothing.

## [0.1.6] - 2026-11-22

This release has the 13 PRs that merged after v0.1.5 (#252 to #263, and #284).

### Added

- **One-shot sessions and a JSON result** (ADR-036, #284).
  - `daimonos agent --session-id <ID>` and `daimonos agent --resume <ID>`:
    named one-shot sessions that a later run continues on the same provider,
    endpoint, and model, with the same system prompt, tool list, and earlier
    messages.
  - `daimonos agent --output json`: one JSON result document on stdout for
    each run, with the outcome and the token usage of that invocation. It is
    also printed after a provider error and a context overflow.
  - `agent_runs.oneshot_session_id`: the named session of a one-shot run.
  - Reference: `docs/runtime-modes.md`, section "One-shot sessions and the
    JSON result".
- **`git_read` tool** (ADR-017, #253): a separate, read-only tool for pinned
  git reads. The `[git_read]` configuration section sets its limits.
- **Strict git pinning** (ADR-018, ADR-019, #254): `git_read.strict_pinning`
  requires explicit full commit identifiers. Status filters are isolated.
- **Caller-owned state root** (ADR-021, #257, #258): `--state-dir PATH` puts
  the state of a run under one root. It covers the MCP tool server, native
  tool mode, `agent`, `chat`, ACP, the session daemon, session import and
  export, OAuth status, and analytics statistics.
- **Path confinement for local reads** (ADR-022, #259): `--confine-paths`
  (root = workspace) and `--confine-root PATH`. The `[reviewer.tool_limits]`
  section sets the symlink limits.
- **ACP approval time limit and permission-mode lists** (ADR-034, #261).
  - `acp.approval_timeout_secs` (default 120) denies a permission request that
    the client does not answer.
  - `DAIMONOS_AGENT_PERMISSION_MODE` (`null`, `allow_list`, `deny_list`) and
    `DAIMONOS_AGENT_PERMISSION_LIST` in the agent env file.

### Changed

- **`exec` of git and gh uses the plugin policy** (#252). The argv form,
  unmapped subcommands, and ACP-streamed calls now run with the non-interactive
  environment of the plugin. Stdout and the exit code do not change.
- **Evidence fingerprint** (ADR-035, #262): the evidence ledger hashes file
  metadata and writes nothing. Before, it copied the workspace into a shadow
  git repository on each turn.

### Fixed

- **ACP thread history stopped saving** (ADR-033, #260). A second process that
  loaded a live session took its writer. One live process now owns a session,
  and a second process is refused.
- **ACP crash recovery** (#255): accepted prompts, completed provider messages,
  and completed tool results are saved at recovery boundaries.
- **ACP approval wait without a limit** (#261): a client that never answered a
  permission request held the session.
- **Leaked evidence store** (#262): killed turns left shadow repositories in
  the state directory. Each process now removes the legacy store once.

### Documentation

- Accepted ADRs 021 to 032 and the reviewer-runtime glossary (#256).
- Vikunja project URLs in `AGENTS.md` (#263).
