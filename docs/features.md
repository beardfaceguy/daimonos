# Feature Reference

In-depth behaviour of individual daimonos features. These sections used to
live in [configuration.md](configuration.md); they describe how a feature
behaves rather than which keys configure it. For keys, defaults and file
locations see the [configuration reference](configuration.md); for the
opt-in run options several of these features interact with, see
[cli-options.md](cli-options.md).

## Contents

- [Confined filesystem access](#confined-filesystem-access)
- [No-follow symbolic links](#no-follow-symbolic-links)
- [File evidence digests](#file-evidence-digests)
- [Read-only git (`git_read`)](#read-only-git-git_read)
- [Active-turn crash recovery](#active-turn-crash-recovery)
- [Restricted local container (FR-10)](#restricted-local-container-fr-10)
- [Cooperative tool budgets (FR-19, ADR-031)](#cooperative-tool-budgets-fr-19-adr-031)
- [Fresh-session handoffs](#fresh-session-handoffs)

## Confined filesystem access

`--confine-paths` fixes local filesystem reads to the workspace.
`--confine-root PATH` selects a different root and also enables confinement.
The root remains fixed when
the logical working directory changes or an interactive agent starts a daemon.
The Linux implementation requires `openat2` and procfs. It fails closed when
those facilities are unavailable. Other platforms do not yet have an adapter.

Confinement governs filesystem access only. The raw native protocol opcode
`env_get` (17) stays available and can return a variable from the Daimonos
process environment. No MCP or agent tool exposes this opcode. Only the native
protocol client, which already supplies the process environment, can send it.
See ADR-022 and `FilesystemAuthority` in `src/path_policy.rs`.

Confined `read_file`, `ls`, `search`, `diff_files`, and skill reads use the
fixed authority. Native `stat` and `glob` use it too. Automatic walks skip
unsafe entries and report aggregate counts. The index walk limits and
`reviewer.tool_limits` in `daimonos.default.toml` bound traversal.

Tools without a confined adapter are not advertised and cannot run. Explicit
local CLI tools and local stdio MCP servers are refused. `--dump-prompts` and
`session export --output` are refused because their writes are not mediated.
Explicitly forwarded HTTP MCP
servers remain a separate trust boundary. This is not a sandbox for
external services or a read-only workspace; the read-only gate below is a
separate, independent option.

Workspace-discovered control files are read through the authority. Explicit
caller-selected control files remain separate inputs. An explicit `--config`
file is trusted caller input: the control paths it names, such as prompt
overrides, `[agent.mcp] servers_file`, and Zed settings, are also read without
the authority. A workspace `daimonos.toml` does not grant this trust. Do not
pass `--config` a file that the evidence can modify. OAuth credentials, request
tracing, and `--debug-thoughts` require `--state-dir` in confined mode. Global
ignore files outside the root are not read. Confined glob patterns with a parent
component after a wildcard are refused. Procfs symlink stat does not expose
target text.

## No-follow symbolic links

`--no-follow-symlinks` reports symbolic links as links and never reads or walks
through them. It is independent of confinement: it can be used alone, and it
can be combined with `--confine-paths` or `--confine-root`. When the option is
absent, behaviour is unchanged (links inside the root resolve normally).

With the option on, a `read_file` of any path containing a symlink component
— the final element or an intermediate directory — is refused with the
`symlink_refused` code and the link's literal, unresolved target text in the
`target` field. The target is never opened or resolved, so no linked content is
returned. Walks for `ls`, `search`, `glob`, and `find` list a link as a link
but do not descend into it.

No-follow is enforced through the same fixed-root filesystem authority as
confinement (`openat2`/procfs on Linux; it fails closed when those are
unavailable), so selecting it pins resolution to the workspace root and shares
confined mode's startup requirements. `git_read` reads git objects rather than
the filesystem, so a stored tree symlink is already reported as a `120000`
blob whose content is the literal target text, without resolving through it.
Operator configuration readers (skills, prompts, the agent environment file,
editor configuration, and ignore files) follow links by design even under
no-follow, because they read the operator's own startup files rather than
workspace evidence presented to the model.
See ADR-022 and `FilesystemAuthority` in `src/path_policy.rs`.

## File evidence digests

Pass `--read-sha256` to add a lowercase SHA-256 digest to `read_file` and `git_read` with `command: show_file`. The digest covers all stored bytes, including original line endings. The offset, line limit, output cap, and unchanged-file cache do not change its meaning.

A text result carries `sha256`. A binary `read_file` result carries `binary`, `size`, and `sha256` without content. A Git binary or output-limit refusal can carry `metadata.sha256`. The Git digest identifies the pinned blob bytes, not the current worktree or the Git object header. Strict-pinning rules still apply.

Supply `--tool-input-bytes` and `--tool-timeout-ms` to bound this work. A one-line page can require a full file read. A budget failure returns no digest. When `read_file` detects a change on the opened handle, it returns `file_changed`; retry the read. This check is not a filesystem snapshot. Large filesystem reads still buffer the file; use a byte limit for untrusted sizes.

Digest mode bypasses model-assisted reformatting for these two tools. A Git output cap too small for the complete metadata error stops startup with `digest_metadata_cap`. Without `--read-sha256`, the existing read shapes and Git cap behavior stay unchanged.

## Read-only git (`git_read`)

`git_read.strict_pinning` is false by default. Enable it to require explicit
40-character SHA-1 commit identifiers. `diff` and `ancestry` then require `a` and
`b`. Other permitted operations require `rev`. Names, ranges, implicit HEAD,
short hashes, and annotated-tag object identifiers are rejected. `refs` and
`worktree_status` are refused under this policy. Default revision resolution remains unchanged.

`log` and `show_commit` accept `include_body=true`. Only that opt-in adds the
`body` field to commit metadata. The existing response cap still applies.
Bodies preserve Git's body text, including any trailing newline. Do not trim them before comparisons.

The runner disables configured clean, smudge, and process filters in both modes.
This is an approved security-fix exception to the unchanged-default rule.
`worktree_status` does not apply those external transformations. It can report a
modified file where ordinary Git reports a clean filtered file, including Git LFS cases.
Do not interpret this result as filter-aware status. Built-in Git conversions can still apply.
[ADR-019](adr/019-ignore-repository-filters.md) records the reason and the human approval.
Status runs against private, frozen metadata with no filter definitions or include directives.
Later changes to repository configuration cannot add executable filters to that process.
`git_read.status_directory` can select an existing metadata directory outside the workspace.
The default is the system temporary directory. The private directory is removed after the call.
`git_read.max_status_metadata_bytes` defaults to 64 MiB and bounds the copied metadata.
Unsupported filter keys or oversized configuration fail closed before reads.
Strict pinning is not required for process hardening. It adds immutable input selection.


The `[git_read]` section bounds local, pinned git reads. `GitReadConfig` in
`src/config.rs` defines the defaults. `daimonos.default.toml` lists every key.
ADR-017 records the safety boundary.

| Key | Controls |
|-----|----------|
| `max_output_bytes` | Captured bytes per stream and serialized response bytes |
| `max_file_bytes` | Blob size before content reads |
| `max_lines` | Lines in `show_file` and `blame` |
| `max_entries` | Tree entries, refs, status entries, and changed files |
| `max_results` | Grep matches |
| `max_commits` | Log entries |
| `max_patch_bytes` | UTF-8 bytes in a patch preview |
| `max_input_bytes` | Request size and repository metadata size |
| `max_alternate_dirs` | Reachable alternate object stores |

Each value must be positive. File and patch caps must not exceed the output cap.
The output cap must fit the minimal structured error response.
The effective response cap is the smaller of `git_read.max_output_bytes` and `tool_output.max_bytes`.
Oversized responses fail before the shared output handler can spill them to disk.
Caller limits can reduce a cap, but cannot increase it.
`max_alternate_dirs` counts the primary store and its reachable alternate stores.
The tool name `git_read` is reserved. A generic CLI configuration cannot replace it.

`repo` names a repository root relative to the workspace, not the session's
current directory. Git directories and alternate stores must also stay inside
the workspace after symlink resolution. `worktree_status` ignores submodules.
The tool requires git with `--no-lazy-fetch` support. Older git does not register it.
History reads support bare repositories. `worktree_status` rejects them with `bare_repository`.
Grep rejects stderr diagnostics instead of reporting a potentially incomplete search as successful.
Malformed nested ranges return `rejected_argument`.

Every successful result includes `repo` and `commits`. Annotated tags retain
their object SHA and report their peeled commit SHA separately. Tags that name
non-commit objects report a null commit SHA. `log` accepts one revision or an
explicit `a..b` range. `diff` requires `a` and `b`, or `rev=a..b`.
`show_commit` compares a merge commit with its first parent.

`offset` starts at zero. `next_offset` continues a truncated page with the same
arguments. Blame uses one-based `start_line` and `end_line`. Its continuation
keeps those arguments and changes only `offset`. Patch previews do not support
continuation. A truncated preview is not a complete patch.

Failures return `error.kind` and `error.message`. Required kinds are
`unknown_revision`, `path_not_found`, `object_missing`, `binary_file`,
`repo_outside_workspace`, and `rejected_argument`. Binary errors include metadata,
not content. Additional kinds describe invalid repositories, I/O failures,
unavailable tools, and git errors. Oversized captures or responses return
`output_limit` with `truncated: true`. They never return partially parsed records.

Agent mode can grant `git_read` without granting `git`:

```dotenv
DAIMONOS_AGENT_ALLOWED_COMMANDS=read_file,search,workspace_info,git_read
```

MCP mode does not enforce this agent allowlist. MCP clients must expose only the
required read tools. Do not expose `exec`, `batch`, or `execute_script` to a
strictly read-only reviewer. Their internal calls do not apply the agent policy.

## Active-turn crash recovery

When chat persistence is enabled, SessionCore writes recovery projections at authoritative turn boundaries.
`DAIMONOS_CHAT_PERSIST` controls whether ACP sessions have persistence.
Checkpoint saves reuse the configured persistence retries and writer-generation guards.
They do not store individual streamed tokens or commit the live turn early.
The session file format remains unchanged.

ACP shutdown drains cancelled turns and MCP bridges within `[acp.mcp].teardown_timeout_secs`.
A timeout does not remove the latest completed recovery checkpoint.
Storage failures remain visible as degraded durability until a full save succeeds.

[ADR-020](adr/020-durable-turn-checkpoints.md) explains the design and rollback behavior.
[The glossary](contexts/session-durability/CONTEXT.md) defines checkpoint and canonical history.

## Restricted local container (FR-10)

Build from a pinned Git tree, not a dirty worktree. The build can download base images, packages, and locked Cargo dependencies. It does not publish an image. Run these commands at the repository root (Docker, Git, and Python 3.11+):

```sh
rev=$(git rev-parse HEAD)
version=$(git show "$rev:Cargo.toml" | python3 -c 'import sys,tomllib; print(tomllib.load(sys.stdin.buffer)["package"]["version"])')
git archive "$rev" Dockerfile .dockerignore Cargo.toml Cargo.lock daimonos.default.toml src prompts |
  docker build --build-arg SOURCE_COMMIT="$rev" --build-arg VERSION="$version" -t "daimonos-local:$rev" -
docker run --rm --pull=never --network none "daimonos-local:$rev" --version
```

After CLI syntax validation, `--version` prints identity and exits without starting even a selected subcommand. Invalid syntax still returns exit 2.

The OCI labels `org.opencontainers.image.version` and `org.opencontainers.image.revision` describe the executable. The MCP `serverInfo.version` still reports the package version. The tool contract has its own version. `source_commit` is fixed when the binary is built; `--version` does not query the runtime workspace:

- A release or container build reports the commit it was built from. The build fails if the binary does not contain it.
- A native build from a Git checkout reports its commit. `-dirty` after the commit means that a file that goes into the binary had an uncommitted change: `src`, `prompts`, `daimonos.default.toml`, `build.rs`, `Cargo.toml`, `Cargo.lock`, or `rust-toolchain.toml`.
- A build without Git metadata, such as from a source archive, reports `unknown`.
- To supply the commit yourself, set `DAIMONOS_SOURCE_COMMIT` to the full commit ID for the build.

Releases up to 0.2.3 report `unknown`.

Start the worker with a private, writable state mount. The UID and GID of that mount must match the process. Mount only the evidence the worker should see. Keep model credentials and the Docker socket outside the container.

```sh
docker run --rm -i --pull=never --read-only --network none --cap-drop ALL \
  --user 12345:12345 --security-opt no-new-privileges \
  --mount "type=bind,src=$PWD,dst=/review,readonly" \
  --tmpfs /state:rw,noexec,nosuid,nodev,uid=12345,gid=12345,mode=0700 \
  "daimonos-local:$rev" --workspace /review --state-dir /state \
  --workspace-read-only --ignore-config-files mcp
```

For `--worker-config`, use `docker` as the worker command and pass the arguments above as individual array entries. The host runs the model; the container serves the same MCP stdio protocol. Do not allocate a TTY. The no-argument image command still serves MCP in `/workspace`. A different workspace requires only CLI arguments, not an entrypoint override.

To verify an existing local image against the current checkout, set `DAIMONOS_TEST_IMAGE=daimonos-local:$rev` and run `python3 -m pytest tests/test_container_runtime.py tests/test_cli_modes.py`. Without the variable, pytest skips the Docker checks. A skip is not a successful container check.

## Cooperative tool budgets (FR-19, ADR-031)

Three default-off, global command-line options bound the resources a single
top-level tool call may consume. They are caller-owned (never read from
`daimonos.toml`) and, when none is set, every tool behaves exactly as before.

- **`--tool-timeout-ms N`** — an absolute deadline, in milliseconds, for the
  call. A hit returns the reviewed `tool_timeout` code with no partial result.
- **`--tool-input-bytes N`** — a logical input-byte ceiling for the call. It
  counts the file content that a tool reads or scans. For `git_read show_file`,
  it counts the complete pinned blob once per read, not the page or the JSON response.
  A hit returns `tool_input_limit`.
- **`--tool-max-entries N`** *(proposed)* — a directory-entry ceiling for the
  call (e.g. `ls` walking). A hit returns `tool_input_limit` naming
  `directory entries`. (The reviewed interface row has no separate code for the
  entry limit; integrator decision D56 reuses `tool_input_limit`.)

Each value must be a positive integer; `0` is rejected at startup (exit `2`).

**No partial success.** A limit hit is a typed tool failure naming which limit
was hit, the configured value, and the consumed value — never a truncated
"successful" result.

**One budget per call, shared by composites.** A `batch` and an
`execute_script` share one budget with their children: a child inherits the
remaining allowance and the same absolute deadline and cannot open a fresh
top-level budget, so delegation cannot multiply the allowance.

**Stopped work, not a stopped wait.** For `exec` and `git_read` the deadline is
handed to the managed subprocess, which reaps the whole process group
(`SIGTERM`, bounded grace, then `SIGKILL`) — so no child or grandchild outlives
the `tool_timeout` result. On non-Unix platforms the subprocess stop relies on
the managed lifecycle's `kill_on_drop`.

**Output truncation is separate.** `--no-output-spill` bounds the *displayed*
output of a result; it is not an input budget and a truncated result is never a
budget failure.

**Workers.** Worker-routed tool calls (`--worker-config`, WP10) run in a
separate process that this process's budget cannot observe, so the deadline
cannot stop that work and its input cannot be accounted. Rather than silently
ignore a budget option in worker mode, a budgeted worker route is refused at
startup with exit `2` (`run_configuration_invalid`, reason
`tool_budget_worker_unenforceable`). Worker mode with no budget option is
unchanged.

Every frontend that builds a session from configuration honours the budget
(the MCP server, `agent --print`, the interactive agent / session daemon,
`chat`, `acp`, `batch`, and `execute_script`). For the interactive agent the
budget is part of the session-daemon launch identity, so an attach to a daemon
started under a different (or absent) budget is refused.

See ADR-031 and `tests/test_tool_budgets.py`.

#### Tool budgets — enforcement scope (WP18, FR-19)

The default-off options `--tool-timeout-ms`, `--tool-input-bytes`, and
`--tool-max-entries` are cooperative:

- **Deadline.** Each tool call has the deadline. `read_file`, `ls`, and `search`
  check it at work boundaries: between files, and for each read chunk of a
  content search. A subprocess of `exec`, `git_read`, or a plugin is stopped at
  the deadline with its process group (Linux; on other platforms the process
  default timeout applies). A passed deadline returns `tool_timeout`. The check
  is not preemptive: one slow system call can pass the deadline before the next
  check.
- **Input bytes.** `search` in content mode charges the bytes that it scans and
  stops during the scan. `read_file` checks the file size before the read and
  charges the whole file, also when `offset` and `limit` select a part.
  `git_read show_file` resolves the commit and blob, obtains the stored size, and reserves that many bytes before reading the blob. This applies with or without `--read-sha256`. A failed reservation reports the attempted cumulative size and returns no content or digest. It takes precedence over display caps. The counter measures logical blob content, not physical I/O or Git metadata lookups. Each `show_file` call reserves the full size, even for another page of the same object. A later binary refusal, display cap, or read failure does not refund the reservation. A new top-level call starts a new budget.
- **Entries.** `ls` charges each directory entry during the walk and stops at
  the limit.
- **Refused under an input or entry limit.** With `--tool-input-bytes` or
  `--tool-max-entries`, a tool is admitted only when it meters its input or
  reads no workspace or external content. Each other tool is refused with
  `tool_policy_unsupported`: `exec`, the process plugins (`git`, `gh`, `cargo`,
  `npm`, `pytest`, `docker`, `shellcheck`, `curl`), `edit_file`, `snapshot`,
  `workspace_info`, tools from configuration, outbound MCP tools, and `search`
  in files mode (the index does not report the content that it reads). With
  `--confine-paths`, the offered tools `read_file`, `ls`, and `search` in
  content mode stay available.
  Only `show_file` supports Git reads under an input or entry limit. The other `git_read` commands return `tool_policy_unsupported` before repository discovery. A deadline alone does not restrict the choice of Git command. The generic native `tool_run` opcode has no input meter and refuses delegation under an input or entry limit; use the named `git_read` tool for a metered read.
- **Refused under each budget option.** `tool_pipeline`, and a run with
  `--worker-config` (at startup).

Output truncation (`--no-output-spill`, `tool_output`) is a separate mechanism,
never reported as a budget limit hit.

## Fresh-session handoffs

A handoff passes work from one agent to a new agent session, so nobody has to
copy a handoff prompt from one session and paste it into another. It is part of
agent mail ([ADR-009](adr/009-agent-coordination.md), amendment "Fresh-session
handoffs") and is stored in the same per-workspace coordination database.

1. The agent that is finishing calls the `handoff` tool with
   `action: "create"`, its agent name as `sender`, a one-line `title`, and a
   Markdown `body` written for an agent that has none of its memory. The tool
   returns `handoff_id` and `start_command`.
2. A person, a script, or a launcher runs the start command, for example
   `daimonos --workspace ~/src/app agent --handoff 7`, or
   `daimonos agent --handoff latest` for the newest unclaimed handoff. Add
   `-i` to open the session in the terminal UI. The new session's first prompt
   is `prompts/handoff.md` filled with the handoff, which names the author so
   the new agent can reply with `send_message`.
3. An agent in another runtime that uses Daimonos over MCP (Claude Code,
   Cursor) can take a handoff itself with `action: "claim"` (`id`, or
   `latest: true`) and read the body from the result.

`action: "list"` shows handoffs newest first, without bodies; `pending_only`
leaves out the claimed ones.

Claim rules:

- Each handoff is claimed once. `latest` and the `claim` action only take
  unclaimed handoffs, in one SQLite statement, so two agents started at the
  same moment never get the same one.
- `--handoff <id>` with an id that was claimed before still starts, and prints
  who claimed it first. That lets a person retry a run that failed to start.
- `--handoff ... --dry-run` prints the first prompt and claims nothing.

Limits are `[coordination] handoff_max_title_chars` (200) and
`handoff_max_body_chars` (65536). The first-prompt template can be replaced
with `[prompts] handoff`; its placeholders are `{id}`, `{sender}`, `{created}`,
`{title}`, and `{body}`, filled in one pass.

A handoff reaches agents on the same workspace only, because the workspace is
the trust boundary of agent mail. Nothing is started by the tool itself: a
handoff waits until someone runs the start command or an agent claims it.
