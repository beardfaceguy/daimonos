# CLI Run Options

Behaviour of the opt-in run options that change what a run is permitted to
do. Every option here is **default off**: omit it and behaviour is
unchanged. These sections used to live in
[configuration.md](configuration.md).

This is not the full flag list — run `daimonos --help` or
`daimonos <command> --help` for that. For configuration files and their
keys, see the [configuration reference](configuration.md); for how
individual features behave, [features.md](features.md).

## Contents

- [Global run options](#global-run-options)
  - [Caller-owned state (`--state-dir`)](#caller-owned-state---state-dir)
  - [Explicit-only configuration (`--ignore-config-files`)](#explicit-only-configuration---ignore-config-files)
  - [Read-only workspace (`--workspace-read-only`)](#read-only-workspace---workspace-read-only)
  - [Local run audit (`--audit-path`)](#local-run-audit---audit-path)
  - [`--tool-allowlist PATH` (FR-02, WP06)](#--tool-allowlist-path-fr-02-wp06)
- [`daimonos agent` options](#daimonos-agent-options)
  - [Structured final output (`--final-output`)](#structured-final-output---final-output)
  - [Same-tool capability probe (`--capability-probe-payload`)](#same-tool-capability-probe---capability-probe-payload)
  - [Credential-free worker execution (`--worker-config`)](#credential-free-worker-execution---worker-config)

## Global run options

Declared with `global = true` on the top-level CLI, so every subcommand
accepts them. A frontend that cannot honour one refuses it at startup
rather than accepting it and doing nothing.

### Caller-owned state (`--state-dir`)

Use `--state-dir PATH` to keep Daimonos-owned frontend state outside the
workspace and HOME. The caller must create a private, writable
state directory that does not overlap the workspace after symlink resolution.
See `StateAuthority` in `src/state_root.rs` and ADR-021 for the boundary.

Daimonos rejects an internal configuration destination outside that root.
It also rejects MCP client roots that overlap the selected state directory.
When selected, automatic HOME config discovery is disabled. Explicit and
workspace config files remain available.

This option does **not** make the workspace read-only or confine tool reads.
Without the option, existing state locations remain unchanged.
`mcp-config` rejects the option with reason `state_mode_unsupported`.

With selected state, agent frontends do not discover HOME agent environments,
user instructions, global skills, or Zed MCP settings. Explicit inputs remain
available. Use `--agent-env` or `DAIMONOS_AGENT_ENV` to select the agent file.
Pass an explicit output directory with `--dump-prompts`.
The session-store layout is defined by `StateAuthority::verify_session_store`.
To avoid HOME writes during startup, selected-state CLI registration checks
executable presence on `PATH` without running version probes. An executable can
still fail when a caller invokes it.

### Explicit-only configuration (`--ignore-config-files`)

`--ignore-config-files` refuses every *implicit* configuration source so a
hostile workspace or home file cannot configure an opted-in run. It is a global
run option and is default off: when it is absent, discovery is unchanged.

When it is set, these implicit sources are disabled:

- **Environment files:** a workspace `agent.env` and the
  `~/.config/daimonos/agent.env` (or `$XDG_CONFIG_HOME`) fallback are not read
  or applied.
- **Config files:** a workspace `daimonos.toml` and the HOME/XDG config are not
  read.
- **Agent instructions:** global and workspace `agent-instructions.md` are not
  read.
- **Skills:** the global (`~/.agents/skills`) and workspace (`.agents/skills`)
  roots are not discovered, and no skill executables are registered.
- **MCP servers:** the default Zed `context_servers` settings file is not
  opened.
- **Ignore files:** `.gitignore`, `.ignore`, `.git/info/exclude`, and
  global/parent ignore files do not steer any walker that an opted-in run can
  reach: content `search` and `search mode="files"` (the filename index),
  their confined `--confine-paths` equivalents, and `snapshot` create/restore.
  Built-in hidden-file filtering is not an ignore file and is unchanged.
- **CLI plugins:** only explicitly configured tools are registered; no
  workspace or user plugins.

Explicit, caller-supplied inputs remain honored: an explicit `--config PATH` and
the control paths it names (prompt overrides, `[agent.mcp] servers_file`, Zed
settings), together with `--agent-env`, `$DAIMONOS_AGENT_ENV`, and
`--agent-instructions`. An invalid explicit input fails the run rather than
falling back to another source (ADR-021).

At startup the run prints a one-line JSON effective-policy report to stderr that
names each ignored source by path, without reading its contents, for example:

```json
{"effective_policy":{"ignore_config_files":true,"ignored":[{"kind":"D01","label":"environment file","path":"/work/agent.env"}]}}
```

Under the option a hostile workspace `agent-instructions.md` (D04) is not
layered into the agent system prompt, so it never reaches the model request.
The index warm-up preflight (the over-broad-root guard) is covered by the
ignore-file suppression above, so a hostile `.gitignore` cannot change which
paths an opted-in run eagerly indexes.

The option is part of a session daemon's launch identity: a daemon started with
`--ignore-config-files` is distinct from one started without it, the same way
`--confine-paths` pins a daemon. Reusing a running daemon with a different
setting spawns a new one.

Live remote model discovery is governed separately (see controlled transport
and `DAIMONOS_AGENT_MODELS_DISCOVER`), not by this option.

See ADR-021 and `src/discovery_policy.rs`.

### Read-only workspace (`--workspace-read-only`)

`--workspace-read-only` prohibits every Daimonos-initiated workspace mutation
for the whole run — startup, tool calls, and teardown. It is independent of
`--confine-paths` and `--state-dir`; any combination is allowed. When absent,
behavior is unchanged (default off).

While it is on:

- Every requested workspace mutation is refused before it runs, with the named
  error `workspace_write_forbidden`. `write_file`, `edit_file`, and
  `append_file` are refused for **every target path** — including paths
  **outside** the workspace — and no write is relocated: a refused write writes
  nowhere. `snapshot restore` is always refused; `snapshot create`/`delete` are
  refused unless the snapshot store is relocated outside the workspace (then
  they only read the workspace and write the relocated store). `kgl_query` and
  `kgl_assert` are refused unless the KGL store is relocated (their store open
  would otherwise create `<workspace>/.kgl`). Refusals apply at every dispatch
  boundary, including each `batch` child.
- Opaque local tools whose effects cannot be mediated are refused with
  `tool_policy_unsupported`: arbitrary `exec`/background processes, the repair
  helper, tool pipelines/registration, `execute_script`, and the external CLI
  plugins (`git`, `gh`, `cargo`, `pytest`, `docker`, `curl`, `shellcheck`,
  `npm`, `discord`). An allowlist entry cannot override these refusals. This
  holds in every frontend: `execute_script` is refused before any Starlark runs
  over MCP and in `daimonos agent` / `chat` / `acp` (the shared agent run loop),
  not only on the MCP path.
- Read and metadata tools keep working: `read_file`, `ls`, `search`,
  `diff_files`, `git_read` (its private status scratch is relocated outside the
  workspace), `workspace_info`, `get_tool_schema`, `list_tool_signatures`,
  `list_all_tools`, `session_stats`, `set_verbosity`, and
  `set_external_session_id`.
- Internal state (logs, analytics, index, snapshots, KGL, checkpoints) is never
  written under the workspace. It uses `--state-dir` when provided. Without
  `--state-dir`, any internal writer whose configured or default destination
  resolves inside the workspace is refused at startup with
  `workspace_write_forbidden` rather than silently written or relocated — e.g.
  a `logging.directory`, `tool_output.directory`, snapshot/process/`git_read`
  status directory configured inside the workspace, enabled per-turn
  `checkpoint`s (whose shadow repo defaults to `<workspace>/.daimonos/
  checkpoints.git`), the structural request-trace directory
  (`DAIMONOS_OPENROUTER_TRACE_DIR`), or the KGL autoindex/observation
  (`DAIMONOS_KGL_AUTOINDEX` / `DAIMONOS_KGL_OBSERVE`). This refusal is
  independent of `--state-dir`. The guarded set is the single registry
  `run_policy::INTERNAL_WRITERS`, cross-checked against the reviewer-runtime
  INVENTORIES.md W-rows by a completeness test.
- Startup refusals use the reserved exit-2 taxonomy: the process prints
  `{"error":{"code":"run_configuration_invalid","reason":"workspace_write_forbidden",...}}`
  and exits 2 — the same shape as a state-authority failure — rather than a
  top-level tool-refusal code. The `DAIMONOS_OPENROUTER_TRACE_DIR` destination
  is resolved exactly as its writer resolves it (verbatim, no `~` expansion), so
  the guard and the writer agree on whether it lands inside the workspace.
- A session daemon carries `--workspace-read-only` as part of its launch
  identity: a read-only client spawns a read-only daemon and refuses to attach
  to a daemon that was started without the option, rather than being served by a
  long-lived process whose admission is not read-only.

The admission table lives in `src/run_policy.rs` (`ToolAdmission`,
`EffectClass`). See ADR-022.

### Local run audit (`--audit-path`)

`--audit-path PATH` turns on a caller-requested, privacy-preserving run audit
(WP08, FR-04). It is **default off**: without the option, behavior is unchanged
and no audit file is written. The audit is independent of optional analytics and
OTLP tracing, and works without controlled transport or a model profile.

The audit is one private JSONL file, one line per event. The file is created
with `O_CREAT | O_EXCL` and mode `0600`; an existing destination is **never**
appended to (that is a write failure, below). Every line is a versioned record
carrying `audit_version`, the shared `run_id`, a monotonic `sequence`, and a
`kind`. The lifecycle is `run_start` first and `run_end` last; in between come
`model_request`, `tool_call`, `tool_refusal`, and (wired by later packages)
`probe_result` and `limit_hit` events.

Privacy rules (ADR-006 D6, ADR-026) — the record never contains:

- a credential **value**; only the credential **variable name** is recorded;
- a model base URL's userinfo, port, path, or query; only its **host**;
- prompt text, request/response/error bodies, or headers;
- tool argument or result **contents**: arguments and results are recorded as
  SHA-256 hashes of their canonical (sorted-key) bytes, never cleartext and
  never a `Debug` string;
- evidence-file contents.

Unavailable metadata is recorded as explicit `null`, never invented.

**Required-write failure contract (fail-closed).** Unlike OTLP tracing, which
fails open, a requested audit is required: if the sink cannot be opened,
written, or finished, the run stops with exit code `23`
(`audit_write_failed`). An open failure stops the run **before any model
request**; a mid-run write failure poisons the sink and aborts before further
model or tool work. The diagnostic never echoes a secret.

**Destination.** The path is resolved before any model work. With an explicit
state root (`--state-dir`), the audit path must be **under** the state root; an
outside path fails startup with exit `2` (`run_configuration_invalid`) and the
error names both `--audit-path` and the offending path. Without `--state-dir`,
the path must be **outside** the workspace (it is private run evidence, not
workspace output). Event bounds come from `[reviewer.audit]` in the
[configuration reference](configuration.md#revieweraudit--local-run-audit-bounds).

**Supported frontend scope.** The audit is written only by the one-shot
`daimonos agent --print` frontend. Because a run must never falsely look
audited (ADR-026), every other frontend that accepts the global `--audit-path`
— `chat`, `acp`, the MCP server, the session daemon, the interactive agent, and
`agent --dry-run` — **refuses** the option at startup with exit `2`
(`run_configuration_invalid`, reason `audit_unsupported_frontend`) rather than
ignore it silently. The interactive agent refuses before any session-daemon
launch, so a daemon never runs a falsely-audited session.

### `--tool-allowlist PATH` (FR-02, WP06)

Enforce an explicit tool allowlist for a run. `PATH` is a JSON file holding an array of exact exported tool names, e.g. `["read_file", "search", "workspace_info"]`.

- **Default off.** Omitting the flag keeps legacy behavior (all tools allowed).
- An empty array `[]` grants no tools (deny-all), distinct from omitting the flag.
- The model sees **exactly** the allowlisted tools in every listing, including lazy/`list_all_tools` listings.
- Every call is checked before it runs, at every direct, batch, Starlark, `execute_script`, and remote/worker dispatch boundary; a composite must itself be listed and its inner calls are each checked.
- An entry matching no known tool fails the run at startup (exit 2, `run_configuration_invalid`, reason `tool_allowlist_unknown_entry`). With `--final-output`, the designated final-answer tool must be listed explicitly (never added automatically).
- Caller-owned: read only from this flag, never from workspace/user config or the environment; it can only narrow existing restrictions (the effective set is their intersection).
- At startup the effective allowlist is reported on stderr: `{"effective_tool_allowlist": [...]}`. This is the intersection with the run's active legacy restriction (the agent-env `allowed_commands`), i.e. the set the run will actually permit — not necessarily the raw list.
- Scope of the report (FR-02, ADR-023, r3 decision): the `effective_tool_allowlist` reflects the allowlist intersected with the agent-env `allowed_commands` only. The rest of `SafetyPolicy::gate` — `denied_commands`, permission-mode patterns, and approval mode — is NOT folded into this report (a session-free full-gate evaluation at startup is not a small change, and permission/approval yield an *ask*, not an exclusion). Those checks still refuse at the dispatch boundary regardless, so enforcement is unaffected; only the one-line report may list a name that `denied_commands` would additionally block.
- The policy filters every tool-name surface, not just execution: `tools/list`, `list_all_tools`, `get_tool_schema`, `list_tool_signatures`, the MCP server instructions, the session-daemon socket listing, and the agent's offered catalog. An unlisted tool is never served, probed, or dumped.
- Agent-family catalogs (r3 fix, ADR-023 R1/R2): the model-facing catalog of `agent --print`, `daimonos chat`, `daimonos acp`, and the interactive/session-daemon agent is built from one source (`tool_facade::active_schemas_for_policy`), which the allowlist filters — so every one of those frontends offers the model exactly the allowlist (no per-frontend filter). Forwarded/outbound MCP tools offered to the model obey the same allowlist. The embedded Starlark signature block inside the `execute_script` tool *description* is filtered too, so under an active allowlist it never names an unlisted tool (e.g. `write_file`).
- With `--final-output`, if the designated final-answer tool is omitted from the allowlist the run fails at startup (exit 2, `run_configuration_invalid`, reason `tool_allowlist_missing_final_output`). It is never added automatically.
- A config-registered custom local tool (`[tools.*]` in `daimonos.toml`) is a dispatchable name and may be allowlisted. Workspace/user config can neither set nor disable the allowlist (`--tool-allowlist` is the sole source).
- Refusals carry the `tool_not_allowed` code and are recorded in the `--audit-path` record.
- Honored on every frontend and carried in the session-daemon launch identity, so daemon reuse cannot bypass it.
- Composite delegation (r4 fix, ADR-023 R1): the composite opcodes `tool_pipeline` and `lint_repair` run an inner registered tool named by their `tool_id` argument. That inner name is now checked against the allowlist before the tool runs, so a *listed* `tool_pipeline`/`lint_repair` can never reach an *unlisted* registered `[tools.*]` tool (PM Q-FR-02-1). A refused inner tool never runs and the refusal carries `tool_not_allowed`, naming the inner tool.
- Remote and worker tool names (r4 note, R2): in this package the allowlist may name only native tools and config-registered `[tools.*]` local tools. Remote MCP (`server/tool`) forwarded names cannot be placed on the allowlist yet — listing one fails startup as an unknown entry. Caller-supplied worker tool names (`mcp__{worker}__{tool}`), however, MAY be allowlisted when `--worker-config` is set (WP10, FR-05): they are validated against the discovered worker catalog after discovery, and any allowlist entry that names no tool of the frozen run — including a native name such as `read_file`, which dispatches to nothing in worker mode — ends the run at startup (exit 2, `run_configuration_invalid` / `tool_allowlist_unknown_entry`, naming the entry) before the first model request. Consequently, while an allowlist is active every forwarded/outbound MCP tool is removed from the model catalog and refused at dispatch (there is no allowlist entry that could admit it).
- A malformed `--tool-allowlist` file (not valid JSON, or not a JSON array of strings) and an unreadable file both fail the run at startup (exit 2, `run_configuration_invalid`, reason `tool_allowlist_invalid`); the read/parse error is reported and the file is never silently treated as “no list”.

## `daimonos agent` options

Declared on `AgentArgs` in `src/cli.rs`, so only the `agent` subcommand
accepts them. Each one also requires the one-shot `--print` run described
in its section.

### Structured final output (`--final-output`)

Opt-in (FR-01 / ADR-024). `daimonos agent --final-output <PATH>` makes a one-shot `--print` run end with a single schema-validated JSON document on stdout. The control file is JSON with these keys:

- `schema` *or* `schema_path` (mutually exclusive; exactly one required) — the JSON Schema draft 2020-12 document for the final answer.
- `tool_name`, `tool_description` — the final-answer tool the model sees. The schema is offered unchanged (no strict-subset rewrite). `tool_name` must not collide with a registered tool (startup exit 2).
- `corrective_retries` — extra ending attempts after the first (dbunk uses 1).
- `max_model_requests` (optional) — inclusive ceiling on model requests for the whole run; exceeding it fails with reason `turn_limit` (exit 24).

Success emits only the validated argument JSON and one newline (exit 0). A failed ending writes a bounded JSON error object to stderr with `reason`, `validation_errors`, `attempts`, and `model_requests` (exit 20). An external schema reference is refused before any model request (`schema_unusable`, exit 20). Default off leaves agent mode unchanged.

### Same-tool capability probe (`--capability-probe-payload`)

Opt-in (FR-04 requirements 14–17 / ADR-027). `daimonos agent --print --capability-probe-payload <PATH>` sends **exactly one** unretried probe request before any evidence tool runs, to prove the endpoint can drive the *same* final-answer tool the run depends on. `PATH` is a JSON file holding one minimal, schema-valid payload for the final-answer tool.

- **Default off.** Without the flag, behavior is unchanged and no probe is sent.
- **Requires `--final-output` (FR-01) and `--model-profile` (controlled transport).** Omitting either is a startup refusal: exit `2`, `{"error":{"code":"run_configuration_invalid","reason":"capability_probe_requires_final_output"|"capability_probe_requires_model_profile",...}}`, naming the offending option. The probe flag is **agent-only**: `chat`, `acp`, and the session daemon reject it as an unexpected argument; `--dry-run` cannot send a probe and is refused (it already conflicts with `--final-output` at parse).
- **Local payload validation first.** The payload is parsed and validated against the final-answer schema **locally, before anything is sent**. An unreadable file, invalid JSON, or a payload that fails the schema is a caller configuration error (exit `2`, reason `capability_probe_payload_invalid`), and no request is sent.
- **Frozen catalog.** The probe offers the byte-equivalent frozen run tool catalog (the final-answer tool plus every tool the run will offer); no dummy substitute. It instructs the model to call the final-answer tool once with the payload. Text/reasoning beside the single final call is allowed.
- **One pass, everything else stops.** A pass is exactly one schema-valid call to the final-answer tool. Every other outcome — text only, the wrong tool, two or more calls, invalid arguments, or an endpoint error (a 503, a 3xx redirect, or a timeout) — yields the distinct `model_unsupported` exit (`21`) with `{"error":{"code":"model_unsupported","reason":...}}` on stderr and **no further work** (the agent loop never starts; no evidence tool and no returned probe call is executed). The probe is exactly one HTTP attempt even when the run's profile permits retries.
- **Counts against the ceiling.** The single probe request counts against the `--final-output` `max_model_requests` ceiling (the loop is seeded with the probe's request), so the probe cannot smuggle an extra request past the inclusive limit.
- **Audited.** With `--audit-path`, the verdict is recorded as one `probe_result` event (`status` `model_supported`/`model_unsupported`, plus `reason` on failure); the credential value never appears. No live credentialed endpoint is required. The probe request's `http_status`, `retry_index`, and the profile's `wire` are recorded on that same `probe_result` event (the probe is one request to the model endpoint). Its endpoint-reported token counts are recorded on that event as `usage` (the same `{input_tokens, output_tokens}` shape as `model_request.usage`, zero counts when the endpoint reports none). A failed probe also makes the terminal `run_end` record its `exit_code` 21 / `status` `model_unsupported`, matching the process exit. For the agent loop's own requests over the controlled transport, each `model_request` event carries the observed `http_status`, `retry_index`, and `wire`.

Model-facing probe wording lives in `prompts/capability_probe.md` (the system-turn framing) and `prompts/capability_probe_directive.md` (the user-turn directive template, into which only the final-tool name and the payload are interpolated as data). See `src/capability_probe.rs` and ADR-027.

### Credential-free worker execution (`--worker-config`)

Opt-in (FR-05 / ADR-028). `daimonos agent --worker-config <PATH>` makes a
one-shot `--print` run execute **no tool in the model-side process**. The
model-side process holds the credential and reaches the model endpoint; every
non-final tool call is routed to a caller-supplied MCP-stdio *worker* or
refused. There is no local/native/opcode/script fallback. The final-answer tool
(`--final-output`, FR-01) stays intercepted and validated model-side and is
never forwarded to a worker. Default off leaves agent mode byte-for-byte
unchanged (the legacy ACP bridge remains fail-open).

The control file is JSON:

```json
{ "workers": {
    "toolside": { "command": "/abs/daimonos", "args": ["--mcp", "-w", "/evidence"],
                  "env": { "PATH": "/usr/bin" } },
    "compute":  { "command": "/abs/compute", "env": {} }
} }
```

- `workers` — a required, non-empty map of worker name to definition. Each entry
  has a required `command` (string), optional `args` (array of strings), and
  optional `env` (object of string→string). Names are sorted for a deterministic
  catalog and worker order.
- **Credential-free by construction.** Each worker child is launched from a
  *cleared* environment (`env -i`) plus **only** its explicit `env` map, so no
  model credential, provider configuration, or inherited ambient variable
  reaches it (AC-05.1). Executable lookup is caller-controlled: pass an absolute
  `command`, or include `PATH` in `env`.
- **Discovery before freeze.** All workers are connected and their tools
  discovered (`initialize` + `tools/list`) before the model-visible catalog is
  frozen. Tools are exported as `mcp__{worker}__{tool}`, exactly like the
  forwarded bridge, so the `--tool-allowlist` (FR-02) and `--audit-path`
  (FR-04) treat them uniformly. The model-visible catalog is the
  worker-discovered tools only; no native in-process tool is offered.
- **Admission.** A worker tool's only run-policy gate is the `--tool-allowlist`
  check at the agent-loop dispatch boundary (`run_policy::ToolPolicy::allows`).
  Worker tools are the caller's sandbox: they are **not** path-checked and are
  **not** refused by `--workspace-read-only` (PM FR-05). The caller must
  separately sandbox the workers (stdio alone is not proof of confinement).
- **Fail-closed.** A malformed, unreadable, or empty control file fails at
  startup with `run_configuration_invalid` (exit 2) before any model request or
  worker launch. A required worker that cannot launch or handshake aborts the
  run with `worker_unavailable` (exit 22) and never falls back to a local tool.
- **No-fallback liveness.** A worker that exits, closes stdio, or stalls during
  a call ends the run with the distinct `worker_unavailable` failure (exit 22);
  the failed dispatch is recorded in the `--audit-path` record (under the
  `worker` route with reason `worker_unavailable`) and **no further tool runs**.
- **Agent-only.** `--worker-config` is honored only by the one-shot `--print`
  path. It conflicts with `--interactive` and `--dry-run` (refused at startup by
  the argument parser), and the `chat`, `acp`, and session-daemon frontends do
  not carry it at all (unexpected-argument error). An entry in `--tool-allowlist`
  that names a worker-scoped tool (`mcp__…`) is cross-checked after worker
  discovery and before the first model request: an entry that no worker serves
  fails the run at startup (exit 2, `run_configuration_invalid`, reason
  `tool_allowlist_unknown_entry`, naming the entry), never silently later at
  dispatch. Native and final-answer names are validated earlier at parse.
- **No credential disclosure.** Beyond the cleared environment, a worker whose
  explicit `env` value or `args` entry *discloses* the resolved model credential
  is refused before any worker starts (exit 2, `run_configuration_invalid`,
  reason `worker_credential_disclosure`). The diagnostic names the worker and
  the location (an env value, or `args[index]`) but never the credential value.
- **Launcher.** The cleared-environment launcher (`env`) is resolved by
  ABSOLUTE path (`/usr/bin/env`, then `/bin/env`), never through an inherited
  `PATH`. A `command` containing `=` is rejected at parse (it would be misparsed
  by `env` as an assignment). On a platform that ships no `env` at those paths,
  credential-free worker execution is unavailable and the launch fails with
  `worker_unavailable` (exit 22).
- **Reaping.** Every owned worker child is reaped through the managed lifecycle
  on every ending (normal, worker-abort, final-output failure): teardown signals
  the worker's process group `SIGTERM`, waits a bounded grace, then `SIGKILL`s
  the group — so no worker child (or descendant, e.g. an `unshare` wrapper)
  outlives the run even when a graceful `shut_down` cannot reap it. On non-Unix
  platforms reaping relies on the SDK's `kill_on_drop` at process exit.

See ADR-028 and `tests/test_worker_isolation.py`.
