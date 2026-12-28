use crate::plugins::generic_cli::GenericCliPlugin;
use crate::plugins::x07::X07Plugin;
use crate::tool_runner::ToolRegistry;
use crate::verbosity::Verbosity;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Read-only git bounds. Context: docs/adr/017-git-read-tool.md.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct GitReadConfig {
    pub strict_pinning: bool,
    pub status_directory: Option<String>,
    pub max_status_metadata_bytes: usize,
    pub max_output_bytes: usize,
    pub max_file_bytes: usize,
    pub max_lines: usize,
    pub max_entries: usize,
    pub max_results: usize,
    pub max_commits: usize,
    pub max_patch_bytes: usize,
    pub max_input_bytes: usize,
    pub max_alternate_dirs: usize,
}

impl Default for GitReadConfig {
    fn default() -> Self {
        Self {
            strict_pinning: false,
            status_directory: None,
            max_status_metadata_bytes: 64 * 1024 * 1024,
            max_output_bytes: 1024 * 1024,
            max_file_bytes: 512 * 1024,
            max_lines: 1000,
            max_entries: 1000,
            max_results: 200,
            max_commits: 100,
            max_patch_bytes: 64 * 1024,
            max_input_bytes: 16 * 1024,
            max_alternate_dirs: 32,
        }
    }
}

impl GitReadConfig {
    fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("max_output_bytes", self.max_output_bytes),
            ("max_file_bytes", self.max_file_bytes),
            ("max_lines", self.max_lines),
            ("max_entries", self.max_entries),
            ("max_results", self.max_results),
            ("max_commits", self.max_commits),
            ("max_patch_bytes", self.max_patch_bytes),
            ("max_input_bytes", self.max_input_bytes),
            ("max_alternate_dirs", self.max_alternate_dirs),
            ("max_status_metadata_bytes", self.max_status_metadata_bytes),
        ] {
            if value == 0 {
                return Err(format!("git_read.{name} must be greater than zero"));
            }
        }
        if self.max_output_bytes
            < crate::plugins::git_read::output_limit_response()
                .to_string()
                .len()
        {
            return Err("git_read.max_output_bytes must fit the minimal structured error".into());
        }
        if self.max_file_bytes > self.max_output_bytes
            || self.max_patch_bytes > self.max_output_bytes
        {
            return Err("git_read file and patch caps must not exceed max_output_bytes".into());
        }
        Ok(())
    }
}

/// Limits for the confined filesystem authority (ADR-022).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ToolLimitsConfig {
    pub max_symlinks: u32,
    pub max_symlink_target_bytes: usize,
    /// Total `openat2` attempts for one confined resolution before a kernel
    /// resolution race (EAGAIN) is surfaced. See `path_policy` and vikunja
    /// #1742. A value below 2 never retries; 0 still makes one attempt.
    pub max_resolve_retries: u32,
}

impl Default for ToolLimitsConfig {
    fn default() -> Self {
        Self {
            max_symlinks: 40,
            max_symlink_target_bytes: 65536,
            max_resolve_retries: 5,
        }
    }
}

/// Bounds for the caller-requested local run audit (WP08, FR-04 reqs 18-20).
/// Context: ADR-026, reviewer-runtime INTERFACES.md `reviewer.audit`.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ReviewerAuditConfig {
    /// Maximum serialized bytes for one audit event. A larger event is a
    /// required-audit failure, never a silent truncation.
    pub max_event_bytes: usize,
    /// Maximum number of audit events for one run.
    pub max_events: u64,
}

impl Default for ReviewerAuditConfig {
    fn default() -> Self {
        Self {
            max_event_bytes: 65536,
            max_events: 100_000,
        }
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default)]
pub struct ReviewerConfig {
    pub tool_limits: ToolLimitsConfig,
    pub audit: ReviewerAuditConfig,
}

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    /// ADR-032: assigned before producer initialization. Not configurable by the workspace.
    #[serde(skip)]
    pub(crate) network: crate::offline_tools::NetworkAuthority,
    /// Caller-owned state authority. Never deserialized from workspace config.
    #[serde(skip)]
    pub(crate) state_authority: Option<Arc<crate::state_root::StateAuthority>>,
    #[serde(skip)]
    pub(crate) snapshot_directory: Option<std::path::PathBuf>,
    pub index: IndexConfig,
    pub search: SearchConfig,
    pub git_read: GitReadConfig,
    /// Caller-owned read evidence option (ADR-031).
    #[serde(skip)]
    pub read_sha256: bool,
    pub process: ProcessConfig,
    pub tool_output: ToolOutputConfig,
    pub loop_detector: LoopDetectorConfig,
    /// Automatic per-turn workspace checkpoints (#1239). Off by default.
    pub checkpoint: CheckpointConfig,
    /// Bounded provider HTTP/SSE deadlines (#1107).
    pub provider_timeouts: ProviderTimeoutConfig,
    pub logging: LoggingConfig,
    pub observability: ObservabilityConfig,
    pub analytics: AnalyticsConfig,
    pub pipeline_cache: PipelineCacheConfig,
    pub mcp: McpConfig,
    pub acp: AcpConfig,
    /// `[agent.*]` — daimonos's own agent frontends (TUI, one-shot, chat
    /// REPL, session daemon), as opposed to `[acp.*]` which configures the
    /// ACP server this binary exposes to Zed.
    pub agent: AgentModeConfig,
    pub session: SessionRuntimeConfig,
    pub tui: TuiConfig,
    pub discord: DiscordConfig,
    pub kgl: KglConfig,
    pub coordination: CoordinationConfig,
    pub prompts: PromptsConfig,
    pub reviewer: ReviewerConfig,
    /// Whether the caller explicitly selected the configuration file.
    #[serde(skip)]
    pub explicit_control_paths: bool,
    /// Agent-env path inherited from the caller before workspace env loading.
    #[serde(skip)]
    pub caller_agent_env: Option<std::path::PathBuf>,
    /// Pinned at startup and shared across sessions (ADR-022).
    #[serde(skip)]
    pub filesystem_authority: Option<std::sync::Arc<crate::path_policy::FilesystemAuthority>>,
    /// `--workspace-read-only` (FR-07, ADR-022): prohibit every workspace
    /// mutation. Caller-owned; never deserialized from workspace config.
    #[serde(skip)]
    pub workspace_read_only: bool,
    /// `--audit-path` (WP08, FR-04): the caller-requested local audit
    /// destination, already validated and resolved (outside evidence; under
    /// the state root when an explicit state root is selected). Caller-owned;
    /// never deserialized from workspace config.
    #[serde(skip)]
    pub audit_path: Option<std::path::PathBuf>,
    /// `--tool-allowlist` (FR-02, WP06, ADR-023): the caller's explicit
    /// allowlist of exact exported tool names, already loaded and validated at
    /// startup. `None` keeps legacy behavior (all tools allowed); `Some(vec)`
    /// is an explicit selection and `Some(empty)` grants no tools. Caller-owned;
    /// never deserialized from workspace/user config, so nothing the caller did
    /// not pass explicitly can widen or disable it (requirement 6).
    #[serde(skip)]
    pub tool_allowlist: Option<Vec<String>>,
    /// The original `--tool-allowlist` file path, kept so the interactive
    /// session daemon can be spawned with the same flag and carry it in its
    /// launch identity (FR-02, WP06; mirrors `workspace_read_only`). Caller-owned.
    #[serde(skip)]
    pub tool_allowlist_path: Option<std::path::PathBuf>,
    /// Caller-owned configuration discovery policy (ADR-021, FR-09). Never
    /// deserialized from a config file; set once at startup from the CLI.
    #[serde(skip)]
    pub discovery_policy: crate::discovery_policy::DiscoveryPolicy,
    /// `--tool-timeout-ms` / `--tool-input-bytes` / `--tool-max-entries`
    /// (FR-19, WP18, ADR-031): the caller's cooperative per-call tool budgets.
    /// Caller-owned; never deserialized from workspace/user config, so nothing
    /// the caller did not pass explicitly can set or widen a limit. All-absent
    /// keeps legacy behavior (no budget installed).
    #[serde(skip)]
    pub tool_budget: crate::tool_budget::ToolBudgetConfig,
    #[serde(default)]
    pub tools: HashMap<String, ToolConfig>,
}

impl Config {
    pub fn fs_limits(&self) -> crate::path_policy::FsLimits {
        crate::path_policy::FsLimits {
            max_walk_depth: Some(self.index.max_depth),
            max_walk_entries: self.index.max_walk_entries,
            max_symlinks: self.reviewer.tool_limits.max_symlinks,
            max_symlink_target_bytes: self.reviewer.tool_limits.max_symlink_target_bytes,
            max_resolve_retries: self.reviewer.tool_limits.max_resolve_retries,
        }
    }
}

/// `[agent]` — settings for daimonos's own agent frontends.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(default)]
pub struct AgentModeConfig {
    pub mcp: AgentMcpConfig,
    pub skills: AgentSkillsConfig,
}

/// `[agent.skills]` — bounded portable Agent Skills discovery and prompt catalog.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AgentSkillsConfig {
    #[serde(skip)]
    pub global_dir: Option<std::path::PathBuf>,
    /// Fixed filesystem authority for skill discovery (ADR-022).
    #[serde(skip)]
    pub filesystem_authority: Option<std::sync::Arc<crate::path_policy::FilesystemAuthority>>,
    /// Explicit-only discovery (ADR-021, FR-09): skip every implicit skill root.
    #[serde(skip)]
    pub explicit_only: bool,
    pub max_skills: usize,
    pub max_file_bytes: u64,
    pub catalog_max_bytes: usize,
    pub description_warning_bytes: usize,
}

impl Default for AgentSkillsConfig {
    fn default() -> Self {
        Self {
            global_dir: None,
            filesystem_authority: None,
            explicit_only: false,
            max_skills: 128,
            max_file_bytes: 100 * 1024,
            catalog_max_bytes: 16 * 1024,
            description_warning_bytes: 1024,
        }
    }
}

impl AgentSkillsConfig {
    fn validate(&self) -> Result<(), String> {
        if self.max_skills == 0 {
            return Err("agent.skills.max_skills must be greater than zero".to_string());
        }
        if self.max_file_bytes == 0 {
            return Err("agent.skills.max_file_bytes must be greater than zero".to_string());
        }
        if self.catalog_max_bytes < 256 {
            return Err("agent.skills.catalog_max_bytes must be at least 256".to_string());
        }
        if self.description_warning_bytes == 0 {
            return Err(
                "agent.skills.description_warning_bytes must be greater than zero".to_string(),
            );
        }
        Ok(())
    }
}

/// `[agent.mcp]` — outbound MCP servers for non-ACP agent frontends
/// (vikunja #1289). On the ACP path the *client* (Zed) forwards the server
/// list per session; the TUI / one-shot / chat / daemon frontends have no
/// client to do that, so they read a Claude-style `mcpServers` JSON file
/// instead — the same format Claude Desktop and Claude Code use, so one
/// file can feed every harness. Bridge tuning (timeouts, per-server caps,
/// allow_stdio/allow_http gates, self-connection refusal) is shared with
/// `[acp.mcp]`.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AgentMcpConfig {
    /// Master switch. When false the servers file is never read.
    pub enabled: bool,
    /// Path to the Claude-style `mcpServers` JSON file. A missing file is
    /// not an error — agent mode simply runs with native tools only.
    pub servers_file: Option<String>,
}

impl Default for AgentMcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            servers_file: None,
        }
    }
}

/// Runtime overrides for the model-facing prompts (vikunja #974). Each field is
/// an optional path to a file whose contents replace the embedded default in
/// `src/prompts.rs`. `None`/empty → the embedded default. See `prompts/README.md`.
///
/// WARNING: these steer agent behavior and token cost. `summary` also honors the
/// agent-env `DAIMONOS_AGENT_SUMMARY_PROMPT`, which takes precedence over the
/// path here (see `prompts::apply_summary_override`).
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub struct PromptsConfig {
    /// Core agent system prompt (`daimonos agent` / `chat` / ACP).
    pub agent_system: Option<String>,
    /// Static MCP server instructions (`daimonos --mcp`).
    pub mcp_instructions: Option<String>,
    /// KGL orientation hint (only emitted when KGL auto-index is on).
    pub kgl_hint: Option<String>,
    /// Compaction summarizer system prompt.
    pub summary: Option<String>,
    /// Loop-detector corrective steer template (vikunja #1197).
    pub loop_steer: Option<String>,
    /// Cancelled-turn safety note retained in provider history.
    pub cancelled_turn: Option<String>,
    /// Agent Skills catalog introduction appended before discovered metadata.
    pub skill_catalog: Option<String>,
    /// First prompt of a session started from a handoff (ADR-009 amendment).
    pub handoff: Option<String>,
    /// Top-level full/terse tool-description catalog.
    pub tool_descriptions: Option<String>,
    /// Additional user instructions loaded at startup for agent/chat/ACP and
    /// appended to the resolved `agent_system`. Runtime-only: populated from
    /// the default file or `--agent-instructions`, never deserialized from TOML.
    #[serde(skip)]
    pub additional_agent_instructions: Option<String>,
    #[serde(skip)]
    pub(crate) launch_instruction_policy: Option<crate::prompts::InstructionPolicy>,
    /// Resolved embedded defaults plus any runtime override.
    #[serde(skip)]
    pub resolved_tool_descriptions: crate::tool_descriptions::ToolDescriptions,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ToolConfig {
    pub bin: String,
    #[serde(default)]
    pub source_pattern: Option<String>,
    #[serde(default)]
    pub manifest: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexMode {
    Eager,
    Lazy,
    #[default]
    Hybrid,
}

pub const INDEX_FALLBACK_MAX_FILES: usize = 50_000;
pub const DEFAULT_INDEX_MAX_WALK_ENTRIES: usize = 100_000;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct IndexConfig {
    pub mode: IndexMode,
    pub max_depth: usize,
    pub skip_extensions: Vec<String>,
    /// Hard cap on the number of paths the trigram index will hold. The
    /// walk stops once this many files have been collected. Bounds index
    /// RSS on legitimately huge monorepos and bounds cold search. Also doubles
    /// as the over-broad-root preflight budget. 0 uses an internal safety cap.
    pub max_files: usize,
    /// Hard cap on filesystem entries visited by any preflight or index walk.
    pub max_walk_entries: usize,
    /// When true (default), gate eager indexing on a signal rather than a
    /// path blocklist: a root larger than the `max_files` preflight budget
    /// is auto-indexed only if it looks like a real project (one of
    /// `project_markers` is present at the root). This stops daimonos from
    /// crawling gigabytes of an over-broad root — `$HOME`, a NAS mount, a
    /// downloads dir — that an editor inherited as cwd (a single such
    /// instance was observed at ~1.3 GB RSS). A gated root gets an empty
    /// cold index in hybrid mode; file search populates it on demand under the
    /// same cap. Small roots are warmed regardless of markers.
    pub guard_overbroad_roots: bool,
    /// Filenames whose presence at the workspace root marks it as a "real
    /// project" worth eagerly indexing even when it exceeds the preflight
    /// budget. Checked by `guard_overbroad_roots`.
    pub project_markers: Vec<String>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct SearchConfig {
    pub default_grep_max: usize,
    pub default_find_max: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProcessConfig {
    pub poll_tail_lines: usize,
    /// Max characters for exec stdout/stderr before truncation.
    /// When exceeded, keeps first + last lines with a truncation notice.
    pub exec_output_max_chars: usize,
    /// Read size for each live foreground-exec progress update.
    pub exec_stream_chunk_bytes: usize,
    /// Additional directories to prepend to PATH for exec/bg commands.
    /// Common tool dirs (~/.cargo/bin, ~/.local/bin) are auto-detected;
    /// use this for non-standard locations.
    pub extra_path: Vec<String>,
    /// Max entries in session-level caches (read_cache, exec_usage, pipeline_cache).
    /// When exceeded, oldest/least-used entries are evicted.
    pub max_cache_entries: usize,
    /// Apply semantic output filters to exec commands (test runners, builds,
    /// installers, linters). Extracts only relevant output — e.g. failure
    /// details from test runs, error lines from builds. Set false to disable.
    pub exec_output_filters: bool,
    /// Redirect exec commands to native plugins when a match is found
    /// (e.g. `exec("cargo test")` routes through the cargo plugin for
    /// structured JSON output). Set false to always use raw exec.
    pub exec_plugin_redirect: bool,
    /// Maximum number of concurrently-running Starlark script threads.
    /// Each `execute_script` invocation runs on a dedicated OS thread;
    /// pure-CPU runaway scripts cannot be cancelled, so this bounds the
    /// damage a misbehaving script (or sequence of them) can do. New
    /// `execute_script` calls block until a slot is free, capped by the
    /// caller's script timeout.
    pub max_script_threads: usize,
    /// Enable in-script LLM sub-calls (`llm_query`/`llm_query_batched`,
    /// ADR-008). Off by default; only engaged in agent/chat/ACP mode where a
    /// provider is available.
    pub script_llm_enabled: bool,
    /// Max LLM sub-calls a single `execute_script` run may issue (fan-out +
    /// sequential total). Bounds cost/latency blast radius.
    pub max_script_subcalls: usize,
    /// Max prompts a single `llm_query_batched` call may take.
    pub max_script_subcall_batch: usize,
    /// Maximum background processes owned by one session. Running and
    /// stopping processes both count until they have fully settled.
    pub max_background_processes: usize,
    /// Maximum characters kept of one background job's command and arguments.
    /// They identify the job in a listing; the job itself always gets them all.
    pub background_command_max_chars: usize,
    /// Grace period between SIGTERM and SIGKILL for managed processes.
    pub termination_grace_ms: u64,
    /// Maximum bytes retained in memory per stdout/stderr stream while a
    /// process runs. Overflow keeps a UTF-8-safe head/tail preview.
    pub output_memory_bytes: usize,
    /// Maximum bytes retained in a background-process artifact. Pipes continue
    /// to be drained after this limit so a noisy child cannot deadlock.
    pub artifact_max_bytes: u64,
    /// Private process-artifact directory. `None` resolves under
    /// `~/.daimonos/process-output`.
    pub artifact_directory: Option<String>,
    /// Default foreground/plugin process timeout. Zero disables the deadline.
    pub default_timeout_secs: u64,
    /// Parent environment names inherited by managed children. Session and
    /// per-call values are then overlaid, with per-call values winning.
    pub inherit_env: Vec<String>,
    /// Parent environment prefixes inherited by managed children.
    pub inherit_env_prefixes: Vec<String>,
}

/// Default cap for `ProcessConfig::max_script_threads`. Exposed so the
/// fallback used inside `script.rs` when `script::configure_max_concurrent`
/// was never called stays in sync with the struct default and the value
/// in `daimonos.default.toml`.
pub const DEFAULT_MAX_SCRIPT_THREADS: usize = 32;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ToolOutputConfig {
    /// Directory for full outputs replaced by bounded model-visible previews.
    /// `None` resolves to `~/.daimonos/tool-output`.
    pub directory: Option<String>,
    /// Maximum UTF-8 bytes visible to the model for one tool result.
    pub max_bytes: usize,
    /// Maximum lines visible to the model for one tool result.
    pub max_lines: usize,
    /// Managed output retention period.
    pub retention_days: u64,
    /// Newest-first budget for prior successful tool results inside one turn.
    pub intra_turn_result_budget_tokens: u64,
    /// Always preserve at least this many most-recent successful results.
    pub intra_turn_keep_recent_results: usize,
    /// Maximum retained string argument size for old edit/write tool calls.
    pub old_argument_max_chars: usize,
    /// Opt-in LLM reformatting of noisy verifier-tool output (vikunja #1235).
    pub reformat: ReformatConfig,
    /// Save full copies and emit saved-file pointers for bounded output.
    /// `false` (caller-owned `--no-output-spill`, ADR-021/FR-11) bounds oversized
    /// results in place with paging/narrowing guidance only: no full copy is
    /// written and no saved-file path is advertised. Context: ADR-021.
    pub save_full_output: bool,
}

/// Opt-in LLM reformatting of high-volume, low-signal tool output — test
/// runners, linters, coverage (vikunja #1235, adapted from Kwaak's
/// `tool_summarizer`).
///
/// This is the deliberate exception to daimonos' deterministic-first context
/// philosophy (#1193 bounding, #1194 pruning make no model calls). It trades a
/// cheap-model call for a denser, *actionable* result: a 500-line pytest dump
/// becomes a short repair plan phrased in terms of tools the agent can actually
/// invoke. Because it costs money per matched tool call, it is off by default
/// and gated to an explicit allowlist — never "enabled implies everything".
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ReformatConfig {
    /// Master switch. `false` removes the pass entirely — no call, no cost.
    pub enabled: bool,
    /// Tool names eligible for reformatting. Empty matches nothing, so
    /// enabling without naming tools is a no-op rather than a surprise bill.
    pub tools: Vec<String>,
    /// Skip outputs below this size: small results are already actionable, so
    /// a model call would cost more than it saves.
    pub min_chars: usize,
    /// Model for the pass. `None` falls back to the compaction summary model,
    /// which is already the configured "cheap model" for harness-internal work.
    pub model: Option<String>,
    /// Hard cap on output fed to the reformatter, so one enormous result cannot
    /// produce an enormous bill. Excess is head/tail trimmed before the call.
    pub max_input_chars: usize,
}

impl Default for ReformatConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tools: Vec::new(),
            // ~1k chars is roughly where a test dump stops being scannable.
            min_chars: 1_000,
            model: None,
            max_input_chars: 60_000,
        }
    }
}

impl Default for ToolOutputConfig {
    fn default() -> Self {
        Self {
            directory: None,
            max_bytes: 50 * 1024,
            max_lines: 2_000,
            retention_days: 7,
            intra_turn_result_budget_tokens: 40_000,
            intra_turn_keep_recent_results: 5,
            old_argument_max_chars: 2_000,
            reformat: ReformatConfig::default(),
            save_full_output: true,
        }
    }
}

/// Bounded deadlines for provider HTTP/SSE work (vikunja #1107).
///
/// A stalled upstream connection previously held a turn open indefinitely: an
/// ACP prompt ran ~46 minutes, ~41 of them after the client's stdio pipe had
/// already broken, because none of the three provider adapters set any timeout
/// and every streaming loop awaited the next SSE event forever.
///
/// Phases are separate on purpose. One catch-all request timeout cannot tell a
/// legitimately long generation (events still arriving) from a dead socket
/// (nothing arriving) — capping total duration would kill the former to catch
/// the latter. The idle timeout resets on every received event, so a long
/// generation survives indefinitely while a stalled stream dies quickly.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ProviderTimeoutConfig {
    /// TCP/TLS establishment.
    pub connect_secs: u64,
    /// From request sent to response headers received.
    pub headers_secs: u64,
    /// From response headers to the first SSE event. Generous: this covers
    /// prompt processing and reasoning before any token is emitted.
    pub first_event_secs: u64,
    /// Between consecutive SSE events; reset by every event received. This is
    /// the one that catches a stalled stream.
    pub idle_secs: u64,
    /// Optional hard ceiling on one generation regardless of activity.
    /// `0` disables it — the default, because a healthy long generation
    /// should not be killed by wall-clock alone.
    pub generation_secs: u64,
}

impl Default for ProviderTimeoutConfig {
    fn default() -> Self {
        Self {
            connect_secs: 30,
            headers_secs: 120,
            // Reasoning models can think for minutes before the first token.
            first_event_secs: 300,
            // No healthy stream goes this long between events.
            idle_secs: 120,
            generation_secs: 0,
        }
    }
}

/// Automatic per-turn workspace checkpoints backed by a shadow git repository
/// (vikunja #1239, adapted from Cline). Off by default.
///
/// Measured on daimonos itself: 20 per-turn checkpoints cost 257 MB as full
/// workspace copies (the `snapshot.rs` strategy) versus 12 MB in a shadow git
/// repo, because git stores an unchanged file once however many checkpoints
/// reference it. Latency was never the constraint — a full copy is ~13 ms —
/// disk was.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct CheckpointConfig {
    /// Master switch. `false` means no shadow repo is ever created.
    pub enabled: bool,
    /// Checkpoints retained per workspace; older ones are pruned after each
    /// turn. `0` disables pruning.
    pub keep: usize,
}

impl Default for CheckpointConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            // ~50 turns of undo. At shadow-git's storage cost this is a few MB
            // on a medium repo, so the default favours recoverability.
            keep: 50,
        }
    }
}

/// Deterministic tool retry-storm detection inside one agent turn (vikunja
/// #1197, adapted from Octomind). All windows are model-round counts; a round
/// is one complete parallel batch of tool calls with their results. No LLM
/// call is ever made by the detector.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct LoopDetectorConfig {
    /// Master switch; `false` removes the detector from the agent loop.
    pub enabled: bool,
    /// Steer once an identical `(call, result)` pair has repeated for this
    /// many consecutive rounds (any novel pair resets the window). `0`
    /// disables the repeat signal.
    pub repeat_threshold: u32,
    /// Steer once this many consecutive rounds produced no novel
    /// `(call, result)` pair. `0` disables the window signal.
    pub no_novelty_rounds: u32,
    /// Hard-stop the turn after this many consecutive no-novelty rounds.
    /// `0` disables the circuit breaker (steers only).
    pub circuit_breaker_rounds: u32,
}

impl Default for LoopDetectorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repeat_threshold: 3,
            no_novelty_rounds: 3,
            circuit_breaker_rounds: 12,
        }
    }
}

// LLM/provider connection config lives in the agent env file, loaded by the
// `agent_env` module (vikunja #949). This TOML section contains only ACP
// protocol-server operational limits.

/// Transport-independent daemon-owned session limits (ADR-010).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct SessionRuntimeConfig {
    /// Local session-daemon Unix socket.
    pub socket_path: Option<String>,
    /// Maximum tool calls simultaneously tracked by one agent session.
    pub max_active_tool_calls: usize,
    /// Maximum live daemon-owned sessions.
    pub max_sessions: usize,
    /// Maximum clients simultaneously attached to one session.
    pub max_clients_per_session: usize,
    /// Bounded canonical-event queue per attached client.
    pub event_queue_capacity: usize,
    /// Maximum ordered timeline entries retained in an attach snapshot.
    #[serde(alias = "snapshot_entries")]
    pub timeline_entries: usize,
    /// Maximum canonical session events retained for reconnect delta replay.
    pub replay_events: usize,
    /// Seconds an unresolved daemon approval may wait before safe denial.
    pub approval_timeout_secs: u64,
    /// Maximum UTF-8 bytes projected from one tool result into session events.
    pub max_tool_event_output_bytes: usize,
    /// Backoff after a recoverable Unix listener accept failure.
    pub accept_error_backoff_ms: u64,
    /// Idle detached-session retention; zero keeps sessions until explicit stop.
    pub idle_retention_secs: u64,
    /// Maximum sessions returned by one daemon list page.
    pub session_list_page_size: usize,
    /// Maximum UTF-8 bytes retained in a local session-list preview.
    pub session_list_preview_bytes: usize,
    /// Maximum bytes accepted for an opaque session-list cursor.
    pub session_list_cursor_bytes: usize,
    /// Maximum rows retained in one connection-bound listing snapshot.
    pub session_list_snapshot_entries: usize,
    /// Maximum live listing snapshots per trust domain across all connections.
    pub session_list_snapshot_global_capacity: usize,
    /// Lifetime of one connection-bound listing snapshot.
    pub session_list_snapshot_ttl_secs: u64,
    /// Optional session metadata catalog path; defaults beside session storage.
    pub session_catalog_path: Option<String>,
    /// SQLite busy timeout for the shared multiprocess catalog.
    pub session_catalog_busy_timeout_ms: u64,
    /// SQLite busy timeout for canonical session payload operations.
    pub session_store_busy_timeout_ms: u64,
    /// Maximum bytes accepted from one imported session archive.
    pub session_archive_max_bytes: usize,
    /// Maximum distinct pending catalog mutations per daemon.
    pub session_catalog_pending_entries: usize,
    /// Maximum catalog mutations applied by one blocking worker batch.
    pub session_catalog_write_batch: usize,
    /// Maximum time allowed for one catalog query.
    pub session_catalog_query_timeout_ms: u64,
    /// Maximum catalog queries/reconciliation jobs running concurrently.
    pub session_catalog_query_concurrency: usize,
    /// Maximum payload files examined by one incomplete-catalog fallback.
    pub session_catalog_fallback_entries: usize,
    /// Maximum catalog/directory entries reconciled in one pass.
    pub session_catalog_reconcile_entries: usize,
    /// Global minimum interval between shared catalog reconciliation passes.
    pub session_catalog_reconcile_interval_ms: u64,
    /// Interval between full drift sweeps after catalog completeness.
    pub session_catalog_full_rescan_secs: u64,
    /// Minimum age before a confirmed tombstone may be purged.
    pub session_catalog_tombstone_retention_secs: u64,
    /// Total payload-save attempts before persistence remains degraded.
    pub persistence_retry_attempts: usize,
    /// Initial delay between retryable payload-save failures.
    pub persistence_retry_initial_backoff_ms: u64,
    /// Maximum exponential payload-save retry delay.
    pub persistence_retry_max_backoff_ms: u64,
    /// Maximum extra idle retention granted to dirty/degraded sessions.
    pub persistence_eviction_extension_secs: u64,
    /// Maximum wait for one retention/shutdown final-save pass.
    pub persistence_final_save_timeout_secs: u64,
    /// Grace period for daemon-owned prompt/client tasks during shutdown.
    pub shutdown_grace_secs: u64,
    /// Maximum wait for a daemon command result in a local frontend.
    pub client_command_timeout_secs: u64,
    /// Maximum wait for a bootstrapped session daemon to accept connections.
    pub bootstrap_timeout_secs: u64,
    /// Delay between session-daemon bootstrap connection attempts.
    pub bootstrap_retry_interval_ms: u64,
    /// Maximum automatic reconnect attempts after a resumable revocation or
    /// transport loss.
    pub reconnect_attempts: usize,
    /// Initial delay before retrying a lost frontend connection.
    pub reconnect_initial_backoff_ms: u64,
    /// Maximum exponential reconnect delay.
    pub reconnect_max_backoff_ms: u64,
    /// Candidate attach attempts when switching back to a session whose prior
    /// physical attachment may still be tearing down.
    pub switch_attach_retry_attempts: usize,
    /// Delay between transient client-limit switch retries.
    pub switch_attach_retry_backoff_ms: u64,
    /// Lifetime of a single-use remote pairing claim.
    pub remote_pairing_ttl_secs: u64,
    /// Maximum time a remote pairing socket waits for local consent.
    pub remote_pairing_wait_secs: u64,
    /// Maximum time to receive the first remote authentication frame.
    pub remote_auth_timeout_secs: u64,
    /// Idle interval before a remote WebSocket heartbeat ping.
    pub remote_heartbeat_interval_secs: u64,
    /// Maximum time to answer a remote heartbeat.
    pub remote_heartbeat_timeout_secs: u64,
    /// Maximum remote WebSocket messages per second per connection.
    pub remote_max_messages_per_second: u32,
    /// Maximum concurrent remote WebSocket connections.
    pub remote_max_connections: usize,
    /// Maximum remote upgrade attempts per minute per source address.
    pub remote_admission_attempts_per_minute: u32,
    /// Maximum unauthenticated remote sockets per source address.
    pub remote_max_unauthenticated_per_ip: usize,
    /// Maximum source addresses retained by remote admission accounting.
    pub remote_max_admission_peers: usize,
    /// Maximum paired remote devices retained for this daemon lifetime.
    pub remote_max_paired_devices: usize,
    /// Maximum newline-delimited JSON frame size.
    pub max_frame_bytes: usize,
    pub max_prompt_bytes: usize,
    pub max_label_bytes: usize,
    pub max_identifier_bytes: usize,
    pub max_ticket_bytes: usize,
    pub max_runtime_value_bytes: usize,
    pub max_capabilities: usize,
}

impl Default for SessionRuntimeConfig {
    fn default() -> Self {
        Self {
            socket_path: None,
            max_active_tool_calls: 16,
            max_sessions: 64,
            max_clients_per_session: 4,
            event_queue_capacity: 256,
            // Protocol v2 retained 2,000 transcript plus 2,000 tool entries.
            timeline_entries: 4_000,
            replay_events: 512,
            approval_timeout_secs: 30,
            max_tool_event_output_bytes: 65_536,
            accept_error_backoff_ms: 100,
            idle_retention_secs: 300,
            session_list_page_size: 50,
            session_list_preview_bytes: 256,
            session_list_cursor_bytes: 128,
            session_list_snapshot_entries: 1_000,
            session_list_snapshot_global_capacity: 256,
            session_list_snapshot_ttl_secs: 60,
            session_catalog_path: None,
            session_catalog_busy_timeout_ms: 5_000,
            session_store_busy_timeout_ms: 5_000,
            session_archive_max_bytes: 64 * 1024 * 1024,
            session_catalog_pending_entries: 1_024,
            session_catalog_write_batch: 64,
            session_catalog_query_timeout_ms: 6_000,
            session_catalog_query_concurrency: 2,
            session_catalog_fallback_entries: 256,
            session_catalog_reconcile_entries: 128,
            session_catalog_reconcile_interval_ms: 100,
            session_catalog_full_rescan_secs: 60,
            session_catalog_tombstone_retention_secs: 300,
            persistence_retry_attempts: 3,
            persistence_retry_initial_backoff_ms: 50,
            persistence_retry_max_backoff_ms: 1_000,
            persistence_eviction_extension_secs: 300,
            persistence_final_save_timeout_secs: 5,
            shutdown_grace_secs: 5,
            client_command_timeout_secs: 10,
            bootstrap_timeout_secs: 15,
            bootstrap_retry_interval_ms: 50,
            reconnect_attempts: 4,
            reconnect_initial_backoff_ms: 100,
            reconnect_max_backoff_ms: 1_000,
            switch_attach_retry_attempts: 3,
            switch_attach_retry_backoff_ms: 50,
            remote_pairing_ttl_secs: 300,
            remote_pairing_wait_secs: 300,
            remote_auth_timeout_secs: 10,
            remote_heartbeat_interval_secs: 30,
            remote_heartbeat_timeout_secs: 10,
            remote_max_messages_per_second: 30,
            remote_max_connections: 4,
            remote_admission_attempts_per_minute: 6,
            remote_max_unauthenticated_per_ip: 2,
            remote_max_admission_peers: 4_096,
            remote_max_paired_devices: 64,
            max_frame_bytes: 1_048_576,
            max_prompt_bytes: 131_072,
            max_label_bytes: 256,
            max_identifier_bytes: 128,
            max_ticket_bytes: 1_024,
            max_runtime_value_bytes: 4_096,
            max_capabilities: 16,
        }
    }
}

impl SessionRuntimeConfig {
    fn validate(&self) -> Result<(), String> {
        if self.max_active_tool_calls == 0 {
            return Err("session.max_active_tool_calls must be greater than zero".to_string());
        }
        if self.max_sessions == 0 {
            return Err("session.max_sessions must be greater than zero".to_string());
        }
        if self.max_clients_per_session == 0 {
            return Err("session.max_clients_per_session must be greater than zero".to_string());
        }
        if self.event_queue_capacity == 0 {
            return Err("session.event_queue_capacity must be greater than zero".to_string());
        }
        if self.timeline_entries == 0 {
            return Err("session.timeline_entries must be greater than zero".to_string());
        }
        if self.replay_events == 0 {
            return Err("session.replay_events must be greater than zero".to_string());
        }
        if self.approval_timeout_secs == 0 {
            return Err("session.approval_timeout_secs must be greater than zero".to_string());
        }
        if self.max_tool_event_output_bytes < 32 {
            return Err("session.max_tool_event_output_bytes must be at least 32".to_string());
        }
        if self.accept_error_backoff_ms == 0 {
            return Err("session.accept_error_backoff_ms must be greater than zero".to_string());
        }
        if self.session_list_page_size == 0 {
            return Err("session.session_list_page_size must be greater than zero".to_string());
        }
        if self.session_list_preview_bytes == 0 {
            return Err("session.session_list_preview_bytes must be greater than zero".to_string());
        }
        if self.session_list_cursor_bytes < 40 {
            return Err("session.session_list_cursor_bytes must be at least 40".to_string());
        }
        if self.session_list_snapshot_entries < self.session_list_page_size {
            return Err(
                "session.session_list_snapshot_entries must be at least session_list_page_size"
                    .to_string(),
            );
        }
        if self.session_list_snapshot_global_capacity == 0 {
            return Err(
                "session.session_list_snapshot_global_capacity must be greater than zero"
                    .to_string(),
            );
        }
        if self.session_list_snapshot_ttl_secs == 0 {
            return Err(
                "session.session_list_snapshot_ttl_secs must be greater than zero".to_string(),
            );
        }
        for (field, is_zero) in [
            (
                "session_catalog_busy_timeout_ms",
                self.session_catalog_busy_timeout_ms == 0,
            ),
            (
                "session_store_busy_timeout_ms",
                self.session_store_busy_timeout_ms == 0,
            ),
            (
                "session_archive_max_bytes",
                self.session_archive_max_bytes == 0,
            ),
            (
                "session_catalog_pending_entries",
                self.session_catalog_pending_entries == 0,
            ),
            (
                "session_catalog_write_batch",
                self.session_catalog_write_batch == 0,
            ),
            (
                "session_catalog_query_timeout_ms",
                self.session_catalog_query_timeout_ms == 0,
            ),
            (
                "session_catalog_query_concurrency",
                self.session_catalog_query_concurrency == 0,
            ),
            (
                "session_catalog_fallback_entries",
                self.session_catalog_fallback_entries == 0,
            ),
            (
                "session_catalog_reconcile_entries",
                self.session_catalog_reconcile_entries == 0,
            ),
            (
                "session_catalog_reconcile_interval_ms",
                self.session_catalog_reconcile_interval_ms == 0,
            ),
            (
                "session_catalog_full_rescan_secs",
                self.session_catalog_full_rescan_secs == 0,
            ),
            (
                "session_catalog_tombstone_retention_secs",
                self.session_catalog_tombstone_retention_secs == 0,
            ),
        ] {
            if is_zero {
                return Err(format!("session.{field} must be greater than zero"));
            }
        }
        if self.session_catalog_query_timeout_ms <= self.session_catalog_busy_timeout_ms {
            return Err("session.session_catalog_query_timeout_ms must exceed \
                 session_catalog_busy_timeout_ms"
                .to_string());
        }
        if self.persistence_retry_attempts == 0 {
            return Err("session.persistence_retry_attempts must be greater than zero".to_string());
        }
        if self.persistence_retry_initial_backoff_ms == 0 {
            return Err(
                "session.persistence_retry_initial_backoff_ms must be greater than zero"
                    .to_string(),
            );
        }
        if self.persistence_retry_max_backoff_ms < self.persistence_retry_initial_backoff_ms {
            return Err("session.persistence_retry_max_backoff_ms must be at least \
                 persistence_retry_initial_backoff_ms"
                .to_string());
        }
        if self.persistence_eviction_extension_secs == 0 {
            return Err(
                "session.persistence_eviction_extension_secs must be greater than zero".to_string(),
            );
        }
        if self.persistence_final_save_timeout_secs == 0 {
            return Err(
                "session.persistence_final_save_timeout_secs must be greater than zero".to_string(),
            );
        }
        if self.shutdown_grace_secs == 0 {
            return Err("session.shutdown_grace_secs must be greater than zero".to_string());
        }
        if self.client_command_timeout_secs == 0 {
            return Err(
                "session.client_command_timeout_secs must be greater than zero".to_string(),
            );
        }
        if self.bootstrap_timeout_secs == 0 {
            return Err("session.bootstrap_timeout_secs must be greater than zero".to_string());
        }
        if self.bootstrap_retry_interval_ms == 0 {
            return Err(
                "session.bootstrap_retry_interval_ms must be greater than zero".to_string(),
            );
        }
        if self.reconnect_attempts == 0 {
            return Err("session.reconnect_attempts must be greater than zero".to_string());
        }
        if self.reconnect_initial_backoff_ms == 0 {
            return Err(
                "session.reconnect_initial_backoff_ms must be greater than zero".to_string(),
            );
        }
        if self.reconnect_max_backoff_ms < self.reconnect_initial_backoff_ms {
            return Err(
                "session.reconnect_max_backoff_ms must be at least reconnect_initial_backoff_ms"
                    .to_string(),
            );
        }
        if self.switch_attach_retry_attempts == 0 {
            return Err(
                "session.switch_attach_retry_attempts must be greater than zero".to_string(),
            );
        }
        if self.switch_attach_retry_backoff_ms == 0 {
            return Err(
                "session.switch_attach_retry_backoff_ms must be greater than zero".to_string(),
            );
        }
        for (field, is_zero) in [
            ("remote_pairing_ttl_secs", self.remote_pairing_ttl_secs == 0),
            (
                "remote_pairing_wait_secs",
                self.remote_pairing_wait_secs == 0,
            ),
            (
                "remote_auth_timeout_secs",
                self.remote_auth_timeout_secs == 0,
            ),
            (
                "remote_heartbeat_interval_secs",
                self.remote_heartbeat_interval_secs == 0,
            ),
            (
                "remote_heartbeat_timeout_secs",
                self.remote_heartbeat_timeout_secs == 0,
            ),
            (
                "remote_max_messages_per_second",
                self.remote_max_messages_per_second == 0,
            ),
            ("remote_max_connections", self.remote_max_connections == 0),
            (
                "remote_admission_attempts_per_minute",
                self.remote_admission_attempts_per_minute == 0,
            ),
            (
                "remote_max_unauthenticated_per_ip",
                self.remote_max_unauthenticated_per_ip == 0,
            ),
            (
                "remote_max_admission_peers",
                self.remote_max_admission_peers == 0,
            ),
            (
                "remote_max_paired_devices",
                self.remote_max_paired_devices == 0,
            ),
        ] {
            if is_zero {
                return Err(format!("session.{field} must be greater than zero"));
            }
        }
        if self.max_tool_event_output_bytes > self.max_frame_bytes / 8 {
            return Err(
                "session.max_tool_event_output_bytes must be at most one eighth of \
                 session.max_frame_bytes"
                    .to_string(),
            );
        }
        let prompt_event_envelope =
            serde_json::to_vec(&crate::session_protocol::ServerMessage::Event {
                seq: u64::MAX,
                event: crate::session_protocol::SessionEvent::UserMessage {
                    text: String::new(),
                    request_id: Some("\0".repeat(self.max_identifier_bytes)),
                },
            })
            .map_err(|error| format!("failed to size session prompt event: {error}"))?
            .len();
        let worst_case_prompt_event = self
            .max_prompt_bytes
            .checked_mul(6)
            .and_then(|bytes| bytes.checked_add(prompt_event_envelope))
            .ok_or_else(|| "session.max_prompt_bytes is too large".to_string())?;
        if worst_case_prompt_event > self.max_frame_bytes {
            return Err("session.max_prompt_bytes worst-case event must fit within \
                 session.max_frame_bytes"
                .to_string());
        }
        for (name, value) in [
            ("max_frame_bytes", self.max_frame_bytes),
            ("max_prompt_bytes", self.max_prompt_bytes),
            ("max_label_bytes", self.max_label_bytes),
            ("max_identifier_bytes", self.max_identifier_bytes),
            ("max_ticket_bytes", self.max_ticket_bytes),
            ("max_runtime_value_bytes", self.max_runtime_value_bytes),
            ("max_capabilities", self.max_capabilities),
        ] {
            if value == 0 {
                return Err(format!("session.{name} must be greater than zero"));
            }
        }
        Ok(())
    }

    pub fn resolved_socket_path(&self, workspace: &std::path::Path) -> std::path::PathBuf {
        if let Some(path) = self.socket_path.as_deref() {
            return crate::paths::expand_tilde(path);
        }
        use sha2::{Digest, Sha256};
        let canonical =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
        let suffix = hex::encode(&digest[..8]);
        crate::paths::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".daimonos")
            .join(format!("session-{suffix}.sock"))
    }

    pub fn resolved_session_catalog_path(
        &self,
        daemon_sessions_dir: &std::path::Path,
    ) -> std::path::PathBuf {
        self.session_catalog_path
            .as_deref()
            .map(crate::paths::expand_tilde)
            .unwrap_or_else(|| daemon_sessions_dir.join("catalog.sqlite"))
    }

    pub fn protocol_limits(&self) -> crate::session_protocol::ProtocolLimits {
        crate::session_protocol::ProtocolLimits {
            max_frame_bytes: self.max_frame_bytes,
            max_prompt_bytes: self.max_prompt_bytes,
            max_label_bytes: self.max_label_bytes,
            max_identifier_bytes: self.max_identifier_bytes,
            max_cursor_bytes: self.session_list_cursor_bytes,
            max_ticket_bytes: self.max_ticket_bytes,
            max_runtime_value_bytes: self.max_runtime_value_bytes,
            max_capabilities: self.max_capabilities,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AcpConfig {
    /// Maximum saved sessions returned by one ACP session/list response.
    pub session_list_page_size: usize,
    /// Seconds a session/request_permission may go unanswered before the tool
    /// call is denied (#1616). Applies while the client is connected.
    pub approval_timeout_secs: u64,
    /// MCP-server bridge: consume the MCP servers Zed forwards on
    /// session/new/load and expose their tools to the model (ADR-003, #990).
    pub mcp: AcpMcpConfig,
}

pub const DEFAULT_TUI_HISTORY_ENTRIES: usize = 100;
pub const DEFAULT_TUI_SCROLLBACK_ENTRIES: usize = 2_000;
pub const MAX_TUI_HISTORY_ENTRIES: usize = 10_000;
pub const MAX_TUI_SCROLLBACK_ENTRIES: usize = 50_000;

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct TuiConfig {
    /// Process-local submitted prompt history retained for Up/Down navigation.
    pub history_entries: usize,
    /// Maximum entries retained in each rendered-view collection (transcript
    /// lines and tool cards are bounded independently).
    pub scrollback_entries: usize,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            history_entries: DEFAULT_TUI_HISTORY_ENTRIES,
            scrollback_entries: DEFAULT_TUI_SCROLLBACK_ENTRIES,
        }
    }
}

impl TuiConfig {
    fn validate(&self) -> Result<(), String> {
        if self.history_entries == 0 {
            return Err("tui.history_entries must be greater than zero".to_string());
        }
        if self.history_entries > MAX_TUI_HISTORY_ENTRIES {
            return Err(format!(
                "tui.history_entries must be <= {MAX_TUI_HISTORY_ENTRIES}"
            ));
        }
        if self.scrollback_entries == 0 {
            return Err("tui.scrollback_entries must be greater than zero".to_string());
        }
        if self.scrollback_entries > MAX_TUI_SCROLLBACK_ENTRIES {
            return Err(format!(
                "tui.scrollback_entries must be <= {MAX_TUI_SCROLLBACK_ENTRIES}"
            ));
        }
        Ok(())
    }
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            session_list_page_size: 50,
            approval_timeout_secs: 120,
            mcp: AcpMcpConfig::default(),
        }
    }
}

impl AcpConfig {
    fn validate(&self) -> Result<(), String> {
        if self.session_list_page_size == 0 {
            return Err("acp.session_list_page_size must be greater than zero".to_string());
        }
        if self.approval_timeout_secs == 0 {
            return Err("acp.approval_timeout_secs must be greater than zero".to_string());
        }
        self.mcp.validate()?;
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct McpOAuthServer {
    pub url: String,
    #[serde(default = "default_oauth_profile")]
    pub profile: String,
    pub client_id: Option<String>,
    pub scope: Option<String>,
}

fn default_oauth_profile() -> String {
    "default".into()
}

impl AcpMcpConfig {
    fn validate_oauth(&self) -> Result<(), String> {
        let mut identities = HashSet::new();
        for (name, server) in &self.oauth_servers {
            if name.is_empty()
                || server.profile.is_empty()
                || server.profile.contains('/')
                || server.profile.contains('\\')
            {
                return Err("mcp_oauth: server name/profile must be nonempty and profile cannot contain separators".into());
            }
            let identity = crate::mcp_oauth::canonical_endpoint(&server.url)
                .map_err(|_| format!("mcp_oauth.servers.{name}: invalid HTTPS endpoint"))?;
            if !identities.insert((identity, server.profile.clone())) {
                return Err(format!(
                    "mcp_oauth.servers.{name}: duplicate endpoint/profile"
                ));
            }
            if server
                .scope
                .as_ref()
                .is_some_and(|scope| scope.trim().is_empty())
            {
                return Err(format!("mcp_oauth.servers.{name}: empty scope"));
            }
            if server
                .client_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            {
                return Err(format!("mcp_oauth.servers.{name}: empty client_id"));
            }
        }
        Ok(())
    }
}

/// Configuration for the ACP MCP-server bridge (ADR-003, vikunja #990). Zed
/// forwards every configured context server on session/new and session/load;
/// when enabled, daimonos connects to each as an MCP client, discovers its
/// tools, and exposes them to the model as `mcp__{server}__{tool}`.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AcpMcpConfig {
    /// Master switch for the bridge. When false, forwarded `mcp_servers` are
    /// ignored and the `mcp` agent capability is not advertised.
    pub enabled: bool,
    /// Accept + advertise stdio-transport MCP servers (command/args/env).
    pub allow_stdio: bool,
    /// Accept + advertise HTTP-transport MCP servers (url/headers).
    pub allow_http: bool,
    /// Reuse identical initialized clients across ACP sessions in one process.
    /// Disable for servers that intentionally require per-chat state isolation.
    pub shared_pool_enabled: bool,
    /// Per-server budget (seconds) for the initialize + tools/list handshake.
    /// A server that exceeds it is skipped (fail-open); the session proceeds
    /// with the remaining servers and all native tools.
    pub init_timeout_secs: u64,
    /// Per remote `tools/call` budget (seconds). On timeout the model gets an
    /// error tool result and the turn continues.
    pub call_timeout_secs: u64,
    /// Maximum time to wait for an MCP client runtime/child to shut down.
    /// Teardown continues after the deadline so ACP itself can exit.
    pub shutdown_timeout_secs: u64,
    /// Overall budget for concurrently shutting down every live session's MCP
    /// bridge when the ACP transport ends.
    pub teardown_timeout_secs: u64,
    /// Upper bound on forwarded servers connected per session (bounds spawned
    /// processes / connections). Extra servers are ignored.
    pub max_servers: usize,
    /// Maximum server initialize/list handshakes in flight at once. Results
    /// are still registered in forwarded-server order so tool names remain
    /// deterministic.
    pub max_concurrent_connects: usize,
    /// Upper bound on tools registered from any single server (bounds the
    /// exposed tool set). Extra tools are ignored.
    pub max_tools_per_server: usize,
    /// When Zed forwards an EMPTY MCP server list at session/new|load (a
    /// cold-start race in unpatched Zed: its context-server store isn't
    /// populated when it issues the restored session, and it never re-forwards
    /// to a live session), fall back to reading Zed's own `context_servers`
    /// settings directly and bridge those. Only triggers on an empty forwarded
    /// list — never overrides servers Zed did forward.
    ///
    /// This is gated on ACP initialize identifying the client as Zed, so an
    /// empty list from another harness remains authoritative. When enabled for
    /// Zed, this flag gates the whole recovery chain; `[agent.mcp].servers_file`
    /// is the final fallback if this file has no usable servers.
    pub zed_config_fallback: bool,
    /// Path to Zed's `settings.json` for `zed_config_fallback`. `None` derives
    /// it from `$XDG_CONFIG_HOME`/`$HOME` (`~/.config/zed/settings.json`).
    pub zed_settings_path: Option<String>,
    /// Explicit endpoint/profile OAuth policy for outbound HTTP MCP.
    pub oauth_servers: HashMap<String, McpOAuthServer>,
    /// Caller-selected OAuth credential directory (ADR-021).
    #[serde(skip)]
    pub oauth_state_root: Option<std::path::PathBuf>,
    /// Refuse local stdio MCP servers under the filesystem policy (ADR-022).
    #[serde(skip)]
    pub confined: bool,
}

impl Default for AcpMcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_stdio: true,
            allow_http: true,
            shared_pool_enabled: true,
            init_timeout_secs: 10,
            call_timeout_secs: 60,
            shutdown_timeout_secs: 5,
            teardown_timeout_secs: 10,
            max_servers: 32,
            max_concurrent_connects: 8,
            max_tools_per_server: 128,
            zed_config_fallback: true,
            zed_settings_path: None,
            oauth_servers: HashMap::new(),
            oauth_state_root: None,
            confined: false,
        }
    }
}

impl AcpMcpConfig {
    fn validate(&self) -> Result<(), String> {
        self.validate_oauth()?;
        if !self.enabled {
            return Ok(());
        }
        if self.init_timeout_secs == 0 {
            return Err("acp.mcp.init_timeout_secs must be greater than zero".to_string());
        }
        if self.call_timeout_secs == 0 {
            return Err("acp.mcp.call_timeout_secs must be greater than zero".to_string());
        }
        if self.shutdown_timeout_secs == 0 {
            return Err("acp.mcp.shutdown_timeout_secs must be greater than zero".to_string());
        }
        if self.teardown_timeout_secs == 0 {
            return Err("acp.mcp.teardown_timeout_secs must be greater than zero".to_string());
        }
        if self.max_servers == 0 {
            return Err("acp.mcp.max_servers must be greater than zero".to_string());
        }
        if self.max_concurrent_connects == 0 {
            return Err("acp.mcp.max_concurrent_connects must be greater than zero".to_string());
        }
        if self.max_tools_per_server == 0 {
            return Err("acp.mcp.max_tools_per_server must be greater than zero".to_string());
        }
        Ok(())
    }
}

impl ProcessConfig {
    fn validate(&self) -> Result<(), String> {
        if self.exec_stream_chunk_bytes == 0 {
            return Err("process.exec_stream_chunk_bytes must be greater than zero".to_string());
        }
        if self.max_background_processes == 0 {
            return Err("process.max_background_processes must be greater than zero".to_string());
        }
        if self.background_command_max_chars == 0 {
            return Err(
                "process.background_command_max_chars must be greater than zero".to_string(),
            );
        }
        if self.output_memory_bytes == 0 {
            return Err("process.output_memory_bytes must be greater than zero".to_string());
        }
        if self.artifact_max_bytes == 0 {
            return Err("process.artifact_max_bytes must be greater than zero".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct LoggingConfig {
    /// Persist structured process logs independently of the ACP/MCP client.
    pub enabled: bool,
    /// File-layer filter: trace, debug, info, warn, error, or off.
    pub level: String,
    /// Stderr-layer filter. ACP stdout is never used for logs.
    pub stderr_level: String,
    /// Log directory. `None` resolves through XDG_STATE_HOME, then ~/.local/state.
    pub directory: Option<String>,
    /// Prefix used for rotated log filenames.
    pub file_prefix: String,
    /// Rotation period: hourly, daily, or never.
    pub rotation: String,
    /// Maximum retained rotated files.
    pub max_files: usize,
    /// Seconds between process resource snapshots; 0 disables telemetry.
    pub resource_interval_secs: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct ObservabilityConfig {
    /// Export OpenTelemetry traces. Disabled by default.
    pub enabled: bool,
    /// Exact signal-specific OTLP/HTTP traces endpoint.
    pub endpoint: String,
    /// Send RFC 7617 Basic Auth using credentials from the named env vars.
    pub basic_auth: bool,
    /// Environment variable containing the Basic Auth username/public key.
    pub basic_auth_username_env: String,
    /// Environment variable containing the Basic Auth password/secret key.
    pub basic_auth_password_env: String,
    /// Deployment environment attached to traces.
    pub environment: String,
    /// Optional release identifier attached to traces.
    pub release: Option<String>,
    /// Parent-based trace sample ratio in the inclusive range 0.0..=1.0.
    pub sample_ratio: f64,
    /// Maximum spans waiting for background export.
    pub max_queue_size: usize,
    /// Maximum spans sent in one export request.
    pub max_batch_size: usize,
    /// Maximum delay before a partial batch is exported.
    pub batch_delay_ms: u64,
    /// Maximum time allowed for exporter shutdown/flush.
    pub flush_timeout_ms: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct AnalyticsConfig {
    pub enabled: bool,
    /// Path to SQLite database. Default: ~/.daimonos/analytics.db
    pub db_path: Option<String>,
    /// Days to retain analytics data before auto-cleanup.
    pub retention_days: u64,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct McpConfig {
    /// Maximum seconds the MCP server may sit idle (no incoming requests)
    /// before it self-exits. Protects against orphaned subprocesses when
    /// a parent editor leaks the stdin pipe (e.g. closes an agent panel
    /// without sending a shutdown / closing stdin) — without this, the
    /// process blocks in its read loop forever and accumulates resources.
    /// Set to 0 to disable. Overridable at startup via the
    /// `DAIMONOS_IDLE_TIMEOUT_SECS` environment variable (used by tests).
    pub idle_timeout_secs: u64,
    /// How often the stdio server checks whether the client stopped reading
    /// stdout (it exited or closed the pipe). When it has, running commands
    /// are retired instead of finishing for nobody. Closing only stdin is not
    /// a disconnect: the client may still be waiting for replies. 0 disables.
    pub client_gone_poll_ms: u64,
    /// When `false` (default), `--mcp` mode avoids informational messages on
    /// stderr during startup and idle shutdown. Cursor (and some other MCP
    /// hosts) classify subprocess stderr as `[error]` in the UI even when the
    /// text is benign (plugin registration lines, indexer stats, watchdog).
    /// Use `--verbose`, set `[mcp] startup_logs = true`, or export
    /// `DAIMONOS_LOG_STARTUP=1` to restore stderr diagnostics.
    pub startup_logs: bool,
    /// When `true`, `list_tools` returns full JSON Schemas for Terse-tier
    /// tools (git, cargo, docker, etc.) instead of empty `{type: object}`.
    /// Default off to save tokens in editor sessions. Enable for Glama
    /// introspection via `[mcp] full_tool_schemas = true` or
    /// `DAIMONOS_MCP_FULL_SCHEMAS=1`.
    pub full_tool_schemas: bool,
    /// WP17 r6 (FR-15, integrator D53): set ONLY by the global
    /// `--full-tool-schemas` CLI flag (never from TOML — hence `#[serde(skip)]`).
    /// When true the flag forces full-schema mode on regardless of the
    /// `DAIMONOS_MCP_FULL_SCHEMAS` variable, so an explicit flag is never
    /// silently masked by a false-y env value. This is not a configuration key.
    #[serde(skip)]
    pub full_tool_schemas_forced: bool,
    /// Default per-session output verbosity level (vikunja #181): one of
    /// `full` (today's behavior), `compact`, `terse`. Overridable at startup
    /// via `DAIMONOS_MCP_VERBOSITY`; changeable mid-session via the
    /// `set_verbosity` tool. Lower levels trade tool-output detail for tokens.
    pub default_verbosity: Verbosity,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct DiscordConfig {
    /// Enables Discord integration features. When false, Discord settings are ignored.
    pub enabled: bool,
    /// Environment variable name that contains the Discord bot token.
    pub bot_token_env_var: String,
    /// Base URL for the Discord REST API.
    pub api_base_url: String,
    /// Allowed guild IDs. Empty means deny by default until explicitly configured.
    pub allow_guild_ids: Vec<String>,
    /// Allowed channel IDs. Empty means deny by default until explicitly configured.
    pub allow_channel_ids: Vec<String>,
    /// Hard cap for read/search message count per call.
    pub max_messages_per_call: usize,
    /// Max UTF-8 chars per message body retained in responses.
    pub max_message_chars: usize,
    /// Max UTF-8 chars for total serialized response payload.
    pub max_response_chars: usize,
    /// Keep write actions disabled by default.
    pub read_only_default: bool,
    /// Max retry attempts on Discord API 429 responses.
    pub rate_limit_max_retries: usize,
    /// Hard cap for per-retry sleep duration in milliseconds.
    pub rate_limit_max_sleep_ms: u64,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 600,
            client_gone_poll_ms: 250,
            startup_logs: false,
            full_tool_schemas: false,
            full_tool_schemas_forced: false,
            default_verbosity: Verbosity::Full,
        }
    }
}

/// Tunables for the KGL (knowledge-graph) layer. KGL itself is gated on
/// `DAIMONOS_KGL_AUTOINDEX` / `DAIMONOS_KGL_OBSERVE`; these values govern its
/// SQLite access and the background file-watcher when it is enabled.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct KglConfig {
    /// Runtime-only state destination selected by the caller. ADR-021.
    #[serde(skip)]
    pub(crate) state_directory: Option<std::path::PathBuf>,
    /// SQLite busy-timeout in milliseconds applied to every KGL store
    /// connection. The autoindex watcher writes on its own connection while
    /// `kgl_query` / `kgl_assert` use separate ones; a non-zero busy timeout
    /// (with WAL journaling) lets a connection wait briefly for a lock instead
    /// of surfacing `SQLITE_BUSY` as a tool error.
    pub busy_timeout_ms: u64,
    /// Hard cap on inotify watches the KGL file-watcher may register, so it
    /// never exhausts `fs.inotify.max_user_watches`.
    pub max_watches: usize,
    /// Debounce window in seconds: coalesce change bursts into at most one
    /// graph rebuild per tick.
    pub debounce_secs: u64,
    /// Max task-matching defs the `kgl_query orient` bundle expands (each adds
    /// its edges + dependents), bounding the response size of one orient call.
    pub orient_max_matches: usize,
    /// SQL LIMIT applied to every `kgl_query find` result set. Prevents
    /// broad LIKE queries from materialising the entire graph into memory.
    pub find_max: usize,
    /// Hard node cap for `blast_radius` BFS. Prevents dense call graphs from
    /// exhausting CPU/memory during an unbounded transitive traversal.
    pub blast_radius_max: usize,
    /// Directory base names never walked when detecting/indexing a substrate or
    /// registering watches (build/vcs churn + our own store).
    pub skip_dirs: Vec<String>,
}

impl Default for KglConfig {
    fn default() -> Self {
        Self {
            busy_timeout_ms: 5_000,
            max_watches: 4_096,
            debounce_secs: 2,
            orient_max_matches: 12,
            find_max: 200,
            blast_radius_max: 500,
            skip_dirs: default_kgl_skip_dirs(),
            state_directory: None,
        }
    }
}

fn default_kgl_skip_dirs() -> Vec<String> {
    [
        "target",
        ".git",
        ".jj",
        "node_modules",
        ".kgl",
        "graphify-out",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Native agent-to-agent coordination ("agent mail") — ADR-009, vikunja #1057.
/// Governs the per-workspace coordination SQLite store shared by concurrent
/// daimonos processes. All fields are optional in TOML (`#[serde(default)]`).
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct CoordinationConfig {
    /// Master switch. When false, coordination tools return a soft "disabled"
    /// error and never touch disk (fail-open; ADR-009 D7).
    pub enabled: bool,
    /// SQLite busy-timeout in milliseconds for every coordination connection
    /// (WAL lets concurrent processes proceed; the timeout absorbs contention).
    pub busy_timeout_ms: u64,
    /// Optional override for the coordination base directory. When unset,
    /// defaults to `~/.daimonos/coordination` (the `~/.daimonos/` global-state
    /// convention; the DB lives OUTSIDE the target repo tree).
    pub db_dir: Option<String>,
    /// Default reservation TTL (seconds) when a caller omits one.
    pub default_reservation_ttl_secs: u64,
    /// Hard ceiling on a reservation TTL (seconds); larger requests are clamped.
    pub max_reservation_ttl_secs: u64,
    /// Default `fetch_inbox` page size when the caller omits `limit`.
    pub inbox_default_limit: i64,
    /// Hard ceiling on `fetch_inbox` results, so a caller-supplied `limit`
    /// cannot force an unbounded inbox read (parallels `thread_max_messages`).
    pub inbox_max_limit: i64,
    /// Hard cap on messages returned when reconstructing a thread — bounds the
    /// read so a long/adversarial reply chain cannot blow up a response
    /// (ADR-009 D3/D7; no recursion).
    pub thread_max_messages: i64,
    /// Longest accepted handoff title, in characters (fresh-session handoffs,
    /// ADR-009 amendment).
    pub handoff_max_title_chars: usize,
    /// Longest accepted handoff body, in characters. The body becomes the first
    /// prompt of a fresh agent session, so it is bounded like any other input.
    pub handoff_max_body_chars: usize,
    /// Cooperative unread-mail notifications (ADR-009 amendment, #1063).
    pub notifications: CoordinationNotificationsConfig,
}

/// Safe-boundary coordination notification policy. Model and UI notices are
/// independently deduplicated by per-session newest-message watermarks.
#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct CoordinationNotificationsConfig {
    pub enabled: bool,
    pub model_notice: bool,
    pub ui_notice: bool,
    /// Idle ACP poll interval. Clamped to >= 250ms.
    pub poll_interval_ms: u64,
}

impl CoordinationNotificationsConfig {
    pub fn effective_poll_interval_ms(&self) -> u64 {
        self.poll_interval_ms.max(250)
    }
}

impl Default for CoordinationNotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model_notice: true,
            ui_notice: true,
            poll_interval_ms: 1_500,
        }
    }
}

impl Default for CoordinationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            busy_timeout_ms: 5_000,
            db_dir: None,
            default_reservation_ttl_secs: 3_600,
            max_reservation_ttl_secs: 86_400,
            inbox_default_limit: 20,
            inbox_max_limit: 500,
            thread_max_messages: 500,
            handoff_max_title_chars: 200,
            handoff_max_body_chars: 65_536,
            notifications: CoordinationNotificationsConfig::default(),
        }
    }
}

impl CoordinationConfig {
    /// Resolve the coordination base directory: explicit `db_dir` (tilde
    /// expanded), else `~/.daimonos/coordination`, else a `/tmp` fallback if
    /// `$HOME` can't be resolved (never blocks startup — matches analytics).
    pub fn resolved_db_dir(&self) -> std::path::PathBuf {
        if let Some(dir) = &self.db_dir {
            return crate::paths::expand_tilde(dir);
        }
        if let Some(home) = crate::paths::home_dir() {
            home.join(".daimonos").join("coordination")
        } else {
            // $HOME unresolvable: fall back under a per-user temp dir. Namespacing
            // by uid keeps two users from racing on / hijacking / sharing one
            // world-writable coordination DB (the workspace is the trust
            // boundary; a shared /tmp path would breach it). Best-effort: a
            // missing uid degrades to the unscoped name.
            let uid = std::env::var("UID")
                .ok()
                .or_else(|| std::env::var("USER").ok())
                .unwrap_or_default();
            let name = if uid.is_empty() {
                "daimonos-coordination".to_string()
            } else {
                format!("daimonos-coordination-{uid}")
            };
            std::env::temp_dir().join(name)
        }
    }

    /// Busy-timeout clamped to a sane floor so a misconfigured `0` can't make a
    /// contended writer fail immediately with `SQLITE_BUSY` (same class as the
    /// `debounce_secs=0` concern). Callers use this rather than the raw field.
    pub fn effective_busy_timeout_ms(&self) -> u64 {
        self.busy_timeout_ms.max(100)
    }

    /// Inbox page size clamped to at least 1 (a `0`/negative default would make
    /// every fetch return nothing). Callers use this rather than the raw field.
    pub fn effective_inbox_default_limit(&self) -> i64 {
        self.inbox_default_limit.max(1)
    }

    /// Inbox hard ceiling clamped to at least 1. `fetch_inbox` clamps a
    /// caller-supplied `limit` to this so a huge value can't force an
    /// unbounded read.
    pub fn effective_inbox_max_limit(&self) -> i64 {
        self.inbox_max_limit.max(1)
    }
}

/// Whether `list_tools` should expose full JSON Schemas for Terse-tier tools.
/// Env `DAIMONOS_MCP_FULL_SCHEMAS` (`1`/`true`/`yes`/`on`) wins over config.
pub fn effective_full_tool_schemas(cfg: &Config) -> bool {
    // WP17 r6 (integrator D53): the global `--full-tool-schemas` flag wins over
    // the env variable for every value, so an explicit flag is never silently
    // masked by `DAIMONOS_MCP_FULL_SCHEMAS=0` (or `false`/`off`/empty). Without
    // the flag the env still wins over the config key (precedence unchanged).
    if cfg.mcp.full_tool_schemas_forced {
        return true;
    }
    if let Ok(raw) = std::env::var("DAIMONOS_MCP_FULL_SCHEMAS") {
        return matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    cfg.mcp.full_tool_schemas
}

/// Effective per-session default verbosity (vikunja #181). Env
/// `DAIMONOS_MCP_VERBOSITY` (`full`/`compact`/`terse`, case-insensitive) wins
/// over config; an unrecognized env value falls back to the config value.
pub fn effective_verbosity(cfg: &Config) -> Verbosity {
    if let Ok(raw) = std::env::var("DAIMONOS_MCP_VERBOSITY") {
        if let Some(v) = Verbosity::from_input(&raw) {
            return v;
        }
    }
    cfg.mcp.default_verbosity
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env_var: "DISCORD_BOT_TOKEN".to_string(),
            api_base_url: "https://discord.com/api/v10".to_string(),
            allow_guild_ids: Vec::new(),
            allow_channel_ids: Vec::new(),
            max_messages_per_call: 100,
            max_message_chars: 4_000,
            max_response_chars: 32_000,
            read_only_default: true,
            rate_limit_max_retries: 2,
            rate_limit_max_sleep_ms: 10_000,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
#[serde(default)]
pub struct PipelineCacheConfig {
    /// Hard cap on directory watches the pipeline cache may register.
    /// On Linux this directly bounds inotify watch usage so a single
    /// daimonos process can't exhaust `fs.inotify.max_user_watches`.
    /// When the cap is reached the watcher stops adding more dirs and
    /// logs a warning; later changes in unwatched dirs won't invalidate
    /// the cache, but the process stays within its kernel-resource budget.
    pub max_watches: usize,
    /// Extra directory base names to skip on top of `.gitignore` rules and
    /// the built-in skip list (`.git`, `node_modules`, `target`, `dist`,
    /// `build`, `out`, `.venv`, `venv`, `__pycache__`, `.cache`, `.next`,
    /// `.nuxt`, `.turbo`, `.tox`, `.mypy_cache`, `.pytest_cache`).
    pub extra_ignore_dirs: Vec<String>,
    /// Hard cap on the number of `(tool_id, command)` results held in the
    /// pipeline cache. When `put()` would exceed this, the oldest entry is
    /// evicted. Operators tuning this trade memory for cache hit rate.
    pub max_entries: usize,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            level: "info".to_string(),
            stderr_level: "warn".to_string(),
            directory: None,
            file_prefix: "daimonos".to_string(),
            rotation: "daily".to_string(),
            max_files: 14,
            resource_interval_secs: 15,
        }
    }
}

impl LoggingConfig {
    pub fn resolved_directory(&self) -> std::path::PathBuf {
        if let Some(path) = &self.directory {
            return crate::paths::expand_tilde(path);
        }
        if let Some(state_home) = crate::paths::state_home() {
            return state_home.join("daimonos").join("logs");
        }
        std::path::PathBuf::from("/tmp/daimonos-logs")
    }

    fn validate(&self) -> Result<(), String> {
        const LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error", "off"];
        if !LEVELS.contains(&self.level.as_str()) {
            return Err(format!(
                "logging.level must be one of {}, got '{}'",
                LEVELS.join(", "),
                self.level
            ));
        }
        if !LEVELS.contains(&self.stderr_level.as_str()) {
            return Err(format!(
                "logging.stderr_level must be one of {}, got '{}'",
                LEVELS.join(", "),
                self.stderr_level
            ));
        }
        if !matches!(self.rotation.as_str(), "hourly" | "daily" | "never") {
            return Err(format!(
                "logging.rotation must be hourly, daily, or never, got '{}'",
                self.rotation
            ));
        }
        if self.file_prefix.trim().is_empty() {
            return Err("logging.file_prefix must not be empty".to_string());
        }
        if matches!(self.file_prefix.as_str(), "." | "..")
            || self.file_prefix.contains('/')
            || self.file_prefix.contains('\\')
        {
            return Err(
                "logging.file_prefix must be a filename prefix without path separators".to_string(),
            );
        }
        if self.max_files == 0 {
            return Err("logging.max_files must be greater than zero".to_string());
        }
        Ok(())
    }
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: "http://localhost:3000/api/public/otel/v1/traces".to_string(),
            basic_auth: true,
            basic_auth_username_env: "LANGFUSE_PUBLIC_KEY".to_string(),
            basic_auth_password_env: "LANGFUSE_SECRET_KEY".to_string(),
            environment: "development".to_string(),
            release: None,
            sample_ratio: 1.0,
            max_queue_size: 2_048,
            max_batch_size: 512,
            batch_delay_ms: 5_000,
            flush_timeout_ms: 3_000,
        }
    }
}

impl ObservabilityConfig {
    fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        let endpoint = reqwest::Url::parse(&self.endpoint)
            .map_err(|error| format!("observability.endpoint is invalid: {error}"))?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(
                "observability.endpoint must use http or https for OTLP export".to_string(),
            );
        }
        if !endpoint.username().is_empty() || endpoint.password().is_some() {
            return Err(
                "observability.endpoint must not contain credentials; use environment variables"
                    .to_string(),
            );
        }
        if endpoint.query().is_some() || endpoint.fragment().is_some() {
            return Err(
                "observability.endpoint must not contain query parameters or fragments".to_string(),
            );
        }
        if self.basic_auth && !is_valid_env_var_name(&self.basic_auth_username_env) {
            return Err(format!(
                "observability.basic_auth_username_env must be a valid env var name, got '{}'",
                self.basic_auth_username_env
            ));
        }
        if self.basic_auth && !is_valid_env_var_name(&self.basic_auth_password_env) {
            return Err(format!(
                "observability.basic_auth_password_env must be a valid env var name, got '{}'",
                self.basic_auth_password_env
            ));
        }
        if self.environment.trim().is_empty() {
            return Err("observability.environment must not be empty".to_string());
        }
        if !self.sample_ratio.is_finite() || !(0.0..=1.0).contains(&self.sample_ratio) {
            return Err(
                "observability.sample_ratio must be finite and between 0.0 and 1.0".to_string(),
            );
        }
        if self.max_queue_size == 0 {
            return Err("observability.max_queue_size must be greater than zero".to_string());
        }
        if self.max_batch_size == 0 || self.max_batch_size > self.max_queue_size {
            return Err(
                "observability.max_batch_size must be between 1 and max_queue_size".to_string(),
            );
        }
        if self.batch_delay_ms == 0 {
            return Err("observability.batch_delay_ms must be greater than zero".to_string());
        }
        if self.flush_timeout_ms == 0 {
            return Err("observability.flush_timeout_ms must be greater than zero".to_string());
        }
        Ok(())
    }

    pub fn resolve_basic_auth(&self) -> Result<Option<(String, String)>, String> {
        if !self.basic_auth {
            return Ok(None);
        }
        let username = resolve_nonempty_env(
            &self.basic_auth_username_env,
            "observability Basic Auth username",
        )?;
        let password = resolve_nonempty_env(
            &self.basic_auth_password_env,
            "observability Basic Auth password",
        )?;
        if username.contains(':') {
            return Err(format!(
                "observability Basic Auth username env var '{}' must not contain ':'",
                self.basic_auth_username_env
            ));
        }
        if username.chars().any(char::is_control) {
            return Err(format!(
                "observability Basic Auth username env var '{}' must not contain control characters",
                self.basic_auth_username_env
            ));
        }
        if password.chars().any(char::is_control) {
            return Err(format!(
                "observability Basic Auth password env var '{}' must not contain control characters",
                self.basic_auth_password_env
            ));
        }
        // RFC 7617 defaults to an implementation-defined legacy charset unless
        // a server explicitly advertises UTF-8. Langfuse keys are ASCII, so
        // reject ambiguous credentials instead of producing a header that may
        // decode differently across OTLP collectors.
        if !username.is_ascii() || !password.is_ascii() {
            return Err(
                "observability Basic Auth credentials must contain only ASCII characters"
                    .to_string(),
            );
        }
        Ok(Some((username, password)))
    }
}

impl Default for AnalyticsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            db_path: None,
            retention_days: 90,
        }
    }
}

impl AnalyticsConfig {
    pub fn resolved_db_path(&self) -> std::path::PathBuf {
        if let Some(p) = &self.db_path {
            return crate::paths::expand_tilde(p);
        }
        if let Some(home) = crate::paths::home_dir() {
            home.join(".daimonos").join("analytics.db")
        } else {
            std::path::PathBuf::from("/tmp/daimonos-analytics.db")
        }
    }
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            mode: IndexMode::Hybrid,
            max_depth: 20,
            skip_extensions: default_skip_extensions(),
            max_files: INDEX_FALLBACK_MAX_FILES,
            max_walk_entries: DEFAULT_INDEX_MAX_WALK_ENTRIES,
            guard_overbroad_roots: true,
            project_markers: default_project_markers(),
        }
    }
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            default_grep_max: 100,
            default_find_max: 20,
        }
    }
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            poll_tail_lines: 20,
            exec_output_max_chars: 100_000,
            exec_stream_chunk_bytes: 8_192,
            extra_path: Vec::new(),
            max_cache_entries: 1024,
            exec_output_filters: true,
            exec_plugin_redirect: true,
            max_script_threads: DEFAULT_MAX_SCRIPT_THREADS,
            script_llm_enabled: false,
            max_script_subcalls: 32,
            max_script_subcall_batch: 16,
            max_background_processes: 16,
            background_command_max_chars: 500,
            termination_grace_ms: 2_000,
            output_memory_bytes: 1024 * 1024,
            artifact_max_bytes: 100 * 1024 * 1024,
            artifact_directory: None,
            default_timeout_secs: 0,
            inherit_env: vec![
                "HOME".into(),
                "USER".into(),
                "LOGNAME".into(),
                "SHELL".into(),
                "PATH".into(),
                "TMPDIR".into(),
                "TEMP".into(),
                "TMP".into(),
                "TERM".into(),
                "COLORTERM".into(),
                "LANG".into(),
                "LANGUAGE".into(),
                "TZ".into(),
                "SSH_AUTH_SOCK".into(),
                "GPG_AGENT_INFO".into(),
                "CARGO_HOME".into(),
                "RUSTUP_HOME".into(),
                "RUSTC_WRAPPER".into(),
                "VIRTUAL_ENV".into(),
                "PYENV_ROOT".into(),
                "NVM_DIR".into(),
                "DOCKER_HOST".into(),
                "DOCKER_CONTEXT".into(),
                "KUBECONFIG".into(),
                "SSL_CERT_FILE".into(),
                "SSL_CERT_DIR".into(),
                "HTTP_PROXY".into(),
                "HTTPS_PROXY".into(),
                "ALL_PROXY".into(),
                "NO_PROXY".into(),
                "http_proxy".into(),
                "https_proxy".into(),
                "all_proxy".into(),
                "no_proxy".into(),
            ],
            inherit_env_prefixes: vec!["LC_".into(), "XDG_".into()],
        }
    }
}

impl Default for PipelineCacheConfig {
    fn default() -> Self {
        Self {
            max_watches: 8192,
            extra_ignore_dirs: Vec::new(),
            max_entries: 1024,
        }
    }
}

impl IndexConfig {
    pub fn skip_set(&self) -> HashSet<String> {
        self.skip_extensions.iter().cloned().collect()
    }

    pub fn effective_max_files(&self) -> usize {
        if self.max_files == 0 {
            INDEX_FALLBACK_MAX_FILES
        } else {
            self.max_files
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self.max_walk_entries == 0 {
            return Err("index.max_walk_entries must be > 0".to_string());
        }
        if self.max_walk_entries < self.effective_max_files() {
            return Err(
                "index.max_walk_entries must be >= the effective index.max_files".to_string(),
            );
        }
        Ok(())
    }
}

impl Config {
    /// Apply explicit state ownership before any service constructor. ADR-021.
    pub(crate) fn apply_state_authority(
        &mut self,
        authority: crate::state_root::StateAuthority,
        workspace: &Path,
    ) -> Result<(), crate::state_root::RunFailure> {
        use crate::state_root::{StateKey, WorkspaceId};
        let id = WorkspaceId::from_workspace(workspace);
        // Validate the complete reserved layout without creating unused caches.
        for key in [
            StateKey::Index,
            StateKey::Snapshots,
            StateKey::Pipeline,
            StateKey::Kgl,
            StateKey::Checkpoints,
            StateKey::Evidence,
            StateKey::Sessions,
            StateKey::Catalog,
            StateKey::Coordination,
            StateKey::Analytics,
            StateKey::Logs,
            StateKey::ToolOutput,
            StateKey::Oauth,
            StateKey::Scratch,
            StateKey::Sockets,
        ] {
            if !authority
                .resolve(key, Some(&id))?
                .starts_with(authority.root())
            {
                return Err(crate::state_root::RunFailure::configuration_invalid(
                    "state_unusable",
                    "internal state layout escapes the selected root",
                ));
            }
        }
        let path = |key| authority.resolve(key, Some(&id));
        let destination = |name: &str, configured: &Option<String>, default: std::path::PathBuf| {
            let value = configured
                .as_deref()
                .map(std::path::Path::new)
                .unwrap_or(default.as_path());
            authority
                .explicit_destination(name, value)
                .map(|value| value.to_string_lossy().into_owned())
        };
        self.logging.directory = Some(destination(
            "logging.directory",
            &self.logging.directory,
            path(StateKey::Logs)?,
        )?);
        let verify_unshared = |name: &str, path: &std::path::Path| {
            crate::state_root::verify_unshared_sqlite_files(path).map_err(|error| {
                crate::state_root::RunFailure::state_unusable(format!(
                    "{name} {}: {error}",
                    path.display()
                ))
            })
        };
        self.analytics.db_path = Some(destination(
            "analytics.db_path",
            &self.analytics.db_path,
            path(StateKey::Analytics)?.join("analytics.db"),
        )?);
        let analytics_db = self.analytics.resolved_db_path();
        verify_unshared("analytics.db_path", &analytics_db)?;
        self.coordination.db_dir = Some(destination(
            "coordination.db_dir",
            &self.coordination.db_dir,
            path(StateKey::Coordination)?,
        )?);
        let coordination_db =
            crate::coordination::workspace_db_path(&self.coordination.resolved_db_dir(), workspace);
        authority.explicit_destination("coordination database", &coordination_db)?;
        verify_unshared("coordination database", &coordination_db)?;
        self.tool_output.directory = Some(destination(
            "tool_output.directory",
            &self.tool_output.directory,
            path(StateKey::ToolOutput)?,
        )?);
        self.process.artifact_directory = Some(destination(
            "process.artifact_directory",
            &self.process.artifact_directory,
            path(StateKey::Scratch)?.join("process-output"),
        )?);
        self.git_read.status_directory = Some(destination(
            "git_read.status_directory",
            &self.git_read.status_directory,
            path(StateKey::Scratch)?.join("git-status"),
        )?);
        self.session.socket_path = Some(destination(
            "session.socket_path",
            &self.session.socket_path,
            path(StateKey::Sockets)?.join(format!("session-{}.sock", &id.as_str()[..16])),
        )?);
        self.session.session_catalog_path = Some(destination(
            "session.session_catalog_path",
            &self.session.session_catalog_path,
            path(StateKey::Catalog)?.join("catalog.sqlite"),
        )?);
        let catalog_db = self
            .session
            .resolved_session_catalog_path(&path(StateKey::Sessions)?);
        verify_unshared("session.session_catalog_path", &catalog_db)?;
        self.acp.mcp.oauth_state_root = Some(path(StateKey::Oauth)?);
        self.snapshot_directory = Some(path(StateKey::Snapshots)?);
        let kgl_directory = path(StateKey::Kgl)?;
        let kgl_db = kgl_directory.join("kgl.db");
        authority.explicit_destination("kgl database", &kgl_db)?;
        verify_unshared("kgl database", &kgl_db)?;
        self.kgl.state_directory = Some(kgl_directory);
        self.state_authority = Some(Arc::new(authority));
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.index.validate()?;
        self.git_read.validate()?;
        self.agent.skills.validate()?;
        self.acp.validate()?;
        self.session.validate()?;
        self.tui.validate()?;
        self.process.validate()?;
        self.tool_output.validate()?;
        self.logging.validate()?;
        self.observability.validate()?;
        self.discord.validate()
    }
}

impl DiscordConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_env_var_name(&self.bot_token_env_var) {
            return Err(format!(
                "discord.bot_token_env_var must be a valid env var name, got '{}'",
                self.bot_token_env_var
            ));
        }
        if !(self.api_base_url.starts_with("http://") || self.api_base_url.starts_with("https://"))
        {
            return Err(format!(
                "discord.api_base_url must start with http:// or https://, got '{}'",
                self.api_base_url
            ));
        }

        if self.max_messages_per_call == 0 {
            return Err("discord.max_messages_per_call must be > 0".to_string());
        }
        if self.max_message_chars == 0 {
            return Err("discord.max_message_chars must be > 0".to_string());
        }
        if self.max_response_chars == 0 {
            return Err("discord.max_response_chars must be > 0".to_string());
        }
        if self.rate_limit_max_sleep_ms == 0 {
            return Err("discord.rate_limit_max_sleep_ms must be > 0".to_string());
        }

        for guild in &self.allow_guild_ids {
            if !is_valid_discord_snowflake(guild) {
                return Err(format!(
                    "discord.allow_guild_ids has invalid snowflake id '{}'",
                    guild
                ));
            }
        }
        for channel in &self.allow_channel_ids {
            if !is_valid_discord_snowflake(channel) {
                return Err(format!(
                    "discord.allow_channel_ids has invalid snowflake id '{}'",
                    channel
                ));
            }
        }

        if self.enabled {
            self.resolve_bot_token().map(|_| ())?;
        }
        Ok(())
    }

    pub fn resolve_bot_token(&self) -> Result<String, String> {
        let raw = std::env::var(&self.bot_token_env_var).map_err(|_| {
            format!(
                "discord.enabled=true but env var '{}' is not set",
                self.bot_token_env_var
            )
        })?;
        if raw.trim().is_empty() {
            return Err(format!(
                "discord.enabled=true but env var '{}' is empty",
                self.bot_token_env_var
            ));
        }
        Ok(raw)
    }

    pub fn is_guild_allowed(&self, guild_id: &str) -> bool {
        self.allow_guild_ids.iter().any(|id| id == guild_id)
    }

    pub fn is_channel_allowed(&self, channel_id: &str) -> bool {
        self.allow_channel_ids.iter().any(|id| id == channel_id)
    }

    pub fn redact_sensitive(&self, text: &str) -> String {
        match std::env::var(&self.bot_token_env_var) {
            Ok(token) => redact_secret(text, &token),
            Err(_) => text.to_string(),
        }
    }
}

fn is_valid_discord_snowflake(value: &str) -> bool {
    let len = value.len();
    (17..=20).contains(&len) && value.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn resolve_nonempty_env(name: &str, purpose: &str) -> Result<String, String> {
    let value =
        std::env::var(name).map_err(|_| format!("{purpose} env var '{name}' is not set"))?;
    if value.trim().is_empty() {
        return Err(format!("{purpose} env var '{name}' is empty"));
    }
    Ok(value)
}

pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[REDACTED]")
}

fn default_skip_extensions() -> Vec<String> {
    [
        "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "svg", "mp3", "mp4", "avi", "mov",
        "mkv", "flac", "wav", "ogg", "webm", "zip", "tar", "gz", "bz2", "xz", "7z", "rar", "zst",
        "exe", "dll", "so", "dylib", "o", "a", "lib", "wasm", "pyc", "pyo", "class", "pdf", "doc",
        "docx", "xls", "xlsx", "ppt", "pptx", "sqlite", "db", "mdb", "ttf", "otf", "woff", "woff2",
        "eot",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Filenames that, when present at a workspace root, mark it as a real
/// project worth eagerly indexing even past the preflight budget. Mirrors
/// the project-type markers used to build the MCP instructions, plus VCS
/// directories.
fn default_project_markers() -> Vec<String> {
    [
        ".git",
        ".hg",
        ".svn",
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "Gemfile",
        "pom.xml",
        "build.gradle",
        "CMakeLists.txt",
        "Makefile",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// The implicit configuration files that a run can load. No option names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImplicitConfigFiles {
    /// `<workspace>/daimonos.toml`. It comes with the workspace, so the agent
    /// frontends do not load it (ADR-039).
    pub workspace: bool,
    /// `~/.config/daimonos/config.toml`. A state-owned run does not read it
    /// (ADR-021).
    pub user: bool,
}

/// Load config from the first file found in search order:
/// 1. Explicit path (--config flag)
/// 2. <workspace>/daimonos.toml, when `implicit.workspace`
/// 3. ~/.config/daimonos/config.toml, when `implicit.user`
/// 4. Built-in defaults
///
/// When `quiet_diagnostic_stderr` is true, suppress informational messages for
/// successful config discovery (`loaded from …`, `using built-in defaults`).
/// Parse/read failures are always printed — those are real errors.
pub(crate) fn load(
    explicit: Option<&Path>,
    workspace: &Path,
    quiet_diagnostic_stderr: bool,
    implicit: ImplicitConfigFiles,
) -> Config {
    for candidate in search_candidates(explicit, workspace, implicit) {
        let candidate = &candidate;
        if candidate.is_file() {
            match std::fs::read_to_string(candidate) {
                Ok(content) => match toml::from_str::<Config>(&content) {
                    Ok(cfg) => {
                        if !quiet_diagnostic_stderr {
                            eprintln!("config: loaded from {:?}", candidate);
                        }
                        return cfg;
                    }
                    Err(e) => {
                        eprintln!("config: parse error in {:?}: {}", candidate, e);
                    }
                },
                Err(e) => {
                    eprintln!("config: read error for {:?}: {}", candidate, e);
                }
            }
        }
    }

    if !quiet_diagnostic_stderr {
        eprintln!("config: using built-in defaults");
    }
    Config::default()
}

/// Load explicit caller configuration or an authorized workspace config (ADR-022).
pub(crate) fn load_confined(
    explicit: Option<&Path>,
    workspace: &Path,
    quiet_diagnostic_stderr: bool,
    authority: &crate::path_policy::FilesystemAuthority,
    include_workspace: bool,
) -> Result<Config, String> {
    use std::io::Read;
    let parse = |path: &Path, content: &str| match toml::from_str::<Config>(content) {
        Ok(cfg) => {
            if !quiet_diagnostic_stderr {
                eprintln!("config: loaded from {:?}", path);
            }
            Some(cfg)
        }
        Err(error) => {
            eprintln!("config: parse error in {:?}: {}", path, error);
            None
        }
    };
    if let Some(path) = explicit {
        let content = std::fs::read_to_string(path).map_err(|error| {
            format!(
                "cannot read explicit config {}: {}",
                path.display(),
                error.kind()
            )
        })?;
        let mut cfg = toml::from_str::<Config>(&content).map_err(|error| {
            format!(
                "invalid explicit config {}: {}",
                path.display(),
                error.message()
            )
        })?;
        cfg.explicit_control_paths = true;
        return Ok(cfg);
    }
    let workspace_path = workspace.join("daimonos.toml");
    if include_workspace {
        if let Ok(authorized) = authority.open_read(&workspace_path) {
            let mut content = String::new();
            if authorized.into_file().read_to_string(&mut content).is_ok() {
                if let Some(cfg) = parse(&workspace_path, &content) {
                    return Ok(cfg);
                }
            }
        }
    }
    if !quiet_diagnostic_stderr {
        eprintln!("config: using built-in defaults");
    }
    Ok(Config::default())
}

/// Explicit-only configuration (ADR-021, FR-09): honour only the caller's
/// explicit `--config` path. No workspace or user/home candidate is eligible,
/// and an unreadable or invalid explicit config fails rather than falling back
/// to another source.
pub(crate) fn load_explicit_only(
    explicit: Option<&Path>,
    quiet_diagnostic_stderr: bool,
) -> Result<Config, String> {
    let Some(path) = explicit else {
        if !quiet_diagnostic_stderr {
            eprintln!("config: explicit-only mode; using built-in defaults");
        }
        return Ok(Config::default());
    };
    let content = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "cannot read explicit config {}: {}",
            path.display(),
            error.kind()
        )
    })?;
    let mut cfg = toml::from_str::<Config>(&content).map_err(|error| {
        format!(
            "invalid explicit config {}: {}",
            path.display(),
            error.message()
        )
    })?;
    cfg.explicit_control_paths = true;
    if !quiet_diagnostic_stderr {
        eprintln!("config: loaded from {:?}", path);
    }
    Ok(cfg)
}

/// Ordered config-file search candidates, matching `load`'s discovery order:
/// explicit `--config` path (if any), then `<workspace>/daimonos.toml`, then
/// `$XDG_CONFIG_HOME`/`~/.config` `daimonos/config.toml`. Candidates that can't
/// be formed (no `$HOME`/`$XDG_CONFIG_HOME`) are omitted. This is the single
/// source of truth shared by `load` and the `--print-config-path` CLI flag.
pub(crate) fn search_candidates(
    explicit: Option<&Path>,
    workspace: &Path,
    implicit: ImplicitConfigFiles,
) -> Vec<std::path::PathBuf> {
    [
        explicit.map(|p| p.to_path_buf()),
        implicit.workspace.then(|| workspace.join("daimonos.toml")),
        implicit
            .user
            .then(dirs_next)
            .flatten()
            .map(|d| d.join("daimonos").join("config.toml")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Base config directory (`$XDG_CONFIG_HOME`, else `~/.config`). `daimonos`'s
/// own files live under `<this>/daimonos/`. Shared by config discovery and the
/// prompt-scaffold default directory so both agree on where daimonos config
/// lives.
pub(crate) fn dirs_next() -> Option<std::path::PathBuf> {
    crate::paths::config_dir()
}

/// Register tools from config into the tool registry.
pub async fn register_tools(cfg: &Config, registry: &ToolRegistry, quiet_stderr: bool) {
    for (id, tool_cfg) in &cfg.tools {
        // ADR-017 reserves this non-destructive identity, even on unsupported git.
        if id == "git_read" {
            continue;
        }
        if id == "x07" {
            let plugin = Arc::new(X07Plugin::new(&tool_cfg.bin));
            if !quiet_stderr {
                eprintln!("tools: registered x07 plugin ({})", tool_cfg.bin);
            }
            registry.register(plugin).await;
        } else {
            use crate::tool_runner::{ToolCommand, ToolDescriptor};
            let mut commands = HashMap::new();
            commands.insert(
                "run".to_string(),
                ToolCommand {
                    bin: tool_cfg.bin.clone(),
                    args: Vec::new(),
                    output: "json".to_string(),
                },
            );
            let descriptor = ToolDescriptor {
                id: id.clone(),
                commands,
                source_pattern: tool_cfg.source_pattern.clone(),
                manifest: tool_cfg.manifest.clone(),
                diagnostics_format: "json".to_string(),
                supports_quickfix: false,
                quickfix_format: None,
            };
            let plugin = Arc::new(GenericCliPlugin::new(descriptor));
            if !quiet_stderr {
                eprintln!("tools: registered generic plugin '{}'", id);
            }
            registry.register(plugin).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serializes tests that mutate process-global environment variables so the
    /// parallel test runner can't observe a half-applied env mutation.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn default_config_values() {
        let cfg = Config::default();
        assert_eq!(cfg.index.max_depth, 20);
        assert_eq!(cfg.index.mode, IndexMode::Hybrid);
        assert_eq!(cfg.index.max_files, 50_000);
        assert_eq!(cfg.index.max_walk_entries, 100_000);
        assert_eq!(cfg.search.default_grep_max, 100);
        assert_eq!(cfg.search.default_find_max, 20);
        assert_eq!(cfg.acp.session_list_page_size, 50);
        assert_eq!(cfg.session.max_active_tool_calls, 16);
        assert_eq!(cfg.session.max_sessions, 64);
        assert_eq!(cfg.session.max_clients_per_session, 4);
        assert_eq!(cfg.session.event_queue_capacity, 256);
        assert_eq!(cfg.session.timeline_entries, 4_000);
        assert_eq!(cfg.session.replay_events, 512);
        assert_eq!(cfg.session.approval_timeout_secs, 30);
        assert_eq!(cfg.session.max_tool_event_output_bytes, 65_536);
        assert_eq!(cfg.session.accept_error_backoff_ms, 100);
        assert_eq!(cfg.session.idle_retention_secs, 300);
        assert_eq!(cfg.session.session_list_page_size, 50);
        assert_eq!(cfg.session.session_list_preview_bytes, 256);
        assert_eq!(cfg.session.session_list_cursor_bytes, 128);
        assert_eq!(cfg.session.session_list_snapshot_entries, 1_000);
        assert_eq!(cfg.session.session_list_snapshot_global_capacity, 256);
        assert_eq!(cfg.session.session_list_snapshot_ttl_secs, 60);
        assert_eq!(cfg.session.session_catalog_busy_timeout_ms, 5_000);
        assert_eq!(cfg.session.session_store_busy_timeout_ms, 5_000);
        assert_eq!(cfg.session.session_archive_max_bytes, 64 * 1024 * 1024);
        assert_eq!(cfg.session.session_catalog_pending_entries, 1_024);
        assert_eq!(cfg.session.session_catalog_write_batch, 64);
        assert_eq!(cfg.session.session_catalog_query_timeout_ms, 6_000);
        assert_eq!(cfg.session.session_catalog_query_concurrency, 2);
        assert_eq!(cfg.session.session_catalog_fallback_entries, 256);
        assert_eq!(cfg.session.session_catalog_reconcile_entries, 128);
        assert_eq!(cfg.session.session_catalog_reconcile_interval_ms, 100);
        assert_eq!(cfg.session.session_catalog_full_rescan_secs, 60);
        assert_eq!(cfg.session.session_catalog_tombstone_retention_secs, 300);
        assert_eq!(cfg.session.persistence_retry_attempts, 3);
        assert_eq!(cfg.session.persistence_retry_initial_backoff_ms, 50);
        assert_eq!(cfg.session.persistence_retry_max_backoff_ms, 1_000);
        assert_eq!(cfg.session.persistence_eviction_extension_secs, 300);
        assert_eq!(cfg.session.persistence_final_save_timeout_secs, 5);
        assert_eq!(cfg.session.shutdown_grace_secs, 5);
        assert_eq!(cfg.session.client_command_timeout_secs, 10);
        assert_eq!(cfg.session.bootstrap_timeout_secs, 15);
        assert_eq!(cfg.session.bootstrap_retry_interval_ms, 50);
        assert_eq!(cfg.session.reconnect_attempts, 4);
        assert_eq!(cfg.session.reconnect_initial_backoff_ms, 100);
        assert_eq!(cfg.session.reconnect_max_backoff_ms, 1_000);
        assert_eq!(cfg.session.switch_attach_retry_attempts, 3);
        assert_eq!(cfg.session.switch_attach_retry_backoff_ms, 50);
        assert_eq!(cfg.session.max_frame_bytes, 1_048_576);
        assert_eq!(cfg.session.max_prompt_bytes, 131_072);
        assert_eq!(cfg.session.max_identifier_bytes, 128);
        assert_eq!(cfg.session.max_capabilities, 16);
        assert_eq!(cfg.tui.history_entries, DEFAULT_TUI_HISTORY_ENTRIES);
        assert_eq!(cfg.tui.scrollback_entries, DEFAULT_TUI_SCROLLBACK_ENTRIES);
        assert_eq!(cfg.process.poll_tail_lines, 20);
        assert_eq!(cfg.process.exec_output_max_chars, 100_000);
        assert_eq!(cfg.process.exec_stream_chunk_bytes, 8_192);
        assert_eq!(cfg.process.max_background_processes, 16);
        assert_eq!(cfg.process.background_command_max_chars, 500);
        assert_eq!(cfg.process.termination_grace_ms, 2_000);
        assert_eq!(cfg.process.output_memory_bytes, 1024 * 1024);
        assert_eq!(cfg.process.artifact_max_bytes, 100 * 1024 * 1024);
        assert!(cfg.process.artifact_directory.is_none());
        assert_eq!(cfg.process.default_timeout_secs, 0);
        assert!(cfg.process.inherit_env.iter().any(|name| name == "PATH"));
        assert!(cfg.logging.enabled);
        assert_eq!(cfg.logging.level, "info");
        assert_eq!(cfg.logging.stderr_level, "warn");
        assert_eq!(cfg.logging.rotation, "daily");
        assert_eq!(cfg.logging.max_files, 14);
        assert_eq!(cfg.logging.resource_interval_secs, 15);
        assert!(!cfg.observability.enabled);
        assert_eq!(
            cfg.observability.endpoint,
            "http://localhost:3000/api/public/otel/v1/traces"
        );
        assert!(cfg.observability.basic_auth);
        assert_eq!(cfg.observability.sample_ratio, 1.0);
        assert_eq!(cfg.observability.max_queue_size, 2_048);
        assert_eq!(cfg.observability.max_batch_size, 512);
        assert_eq!(cfg.observability.batch_delay_ms, 5_000);
        assert_eq!(cfg.observability.flush_timeout_ms, 3_000);
        assert!(!cfg.discord.enabled);
        assert_eq!(cfg.discord.bot_token_env_var, "DISCORD_BOT_TOKEN");
        assert_eq!(cfg.discord.api_base_url, "https://discord.com/api/v10");
        assert!(!cfg.mcp.startup_logs);
        assert!(!cfg.mcp.full_tool_schemas);
        assert_eq!(cfg.acp.session_list_page_size, 50);
        assert_eq!(cfg.kgl.busy_timeout_ms, 5_000);
        assert_eq!(cfg.kgl.max_watches, 4_096);
        assert_eq!(cfg.kgl.debounce_secs, 2);
        assert_eq!(cfg.kgl.orient_max_matches, 12);
        assert_eq!(cfg.kgl.find_max, 200);
        assert_eq!(cfg.kgl.blast_radius_max, 500);
        assert!(cfg.kgl.skip_dirs.iter().any(|d| d == "node_modules"));
        assert!(cfg.kgl.skip_dirs.iter().any(|d| d == "graphify-out"));
        assert!(cfg.tools.is_empty());
    }

    #[test]
    fn default_toml_parses_successfully() {
        let toml_str = include_str!("../daimonos.default.toml");
        let cfg: Config =
            toml::from_str(toml_str).expect("daimonos.default.toml must parse as valid Config");
        assert_eq!(cfg.process.exec_output_max_chars, 100_000);
        assert_eq!(cfg.process.exec_stream_chunk_bytes, 8_192);
        assert_eq!(cfg.process.poll_tail_lines, 20);
        assert_eq!(cfg.process.max_background_processes, 16);
        assert_eq!(cfg.process.background_command_max_chars, 500);
        assert_eq!(cfg.process.termination_grace_ms, 2_000);
        assert_eq!(cfg.process.output_memory_bytes, 1_048_576);
        assert_eq!(cfg.process.artifact_max_bytes, 104_857_600);
        assert_eq!(cfg.process.default_timeout_secs, 0);
        assert_eq!(cfg.tui.history_entries, 100);
        assert_eq!(cfg.tui.scrollback_entries, 2_000);
        assert_eq!(cfg.index.mode, IndexMode::Hybrid);
        assert_eq!(cfg.index.max_walk_entries, 100_000);
        assert_eq!(cfg.tool_output.max_bytes, 50 * 1024);
        assert_eq!(cfg.tool_output.max_lines, 2_000);
        assert_eq!(cfg.tool_output.retention_days, 7);
        assert_eq!(cfg.tool_output.intra_turn_result_budget_tokens, 40_000);
        assert_eq!(cfg.tool_output.intra_turn_keep_recent_results, 5);
        assert_eq!(cfg.tool_output.old_argument_max_chars, 2_000);
        assert_eq!(cfg.index.max_depth, 20);
        assert!(cfg.logging.enabled);
        assert_eq!(cfg.logging.level, "info");
        assert_eq!(cfg.logging.max_files, 14);
        assert!(!cfg.observability.enabled);
        assert!(cfg.observability.basic_auth);
        assert_eq!(
            cfg.observability.basic_auth_username_env,
            "LANGFUSE_PUBLIC_KEY"
        );
        assert_eq!(
            cfg.observability.basic_auth_password_env,
            "LANGFUSE_SECRET_KEY"
        );
        assert!(!cfg.mcp.startup_logs);
        assert!(!cfg.mcp.full_tool_schemas);
        assert_eq!(cfg.kgl.busy_timeout_ms, 5_000);
        assert_eq!(cfg.kgl.max_watches, 4_096);
    }

    #[test]
    fn index_rejects_unbounded_or_incoherent_walk_limits() {
        for (field, toml) in [
            ("index.max_walk_entries", "[index]\nmax_walk_entries = 0\n"),
            (
                "index.max_walk_entries",
                "[index]\nmax_files = 10\nmax_walk_entries = 9\n",
            ),
        ] {
            let cfg: Config = toml::from_str(toml).unwrap();
            assert!(cfg
                .validate()
                .expect_err("unsafe index limit must be rejected")
                .contains(field));
        }
    }

    #[test]
    fn process_rejects_a_zero_background_command_limit() {
        let mut cfg = Config::default();
        assert!(cfg.process.validate().is_ok());
        cfg.process.background_command_max_chars = 0;
        let error = cfg.process.validate().unwrap_err();
        assert!(error.contains("background_command_max_chars"), "{error}");
    }

    #[test]
    fn tool_output_rejects_unsafe_limits() {
        for (field, toml) in [
            ("tool_output.max_bytes", "[tool_output]\nmax_bytes = 255\n"),
            ("tool_output.max_lines", "[tool_output]\nmax_lines = 2\n"),
            (
                "tool_output.retention_days",
                "[tool_output]\nretention_days = 0\n",
            ),
            (
                "tool_output.intra_turn_result_budget_tokens",
                "[tool_output]\nintra_turn_result_budget_tokens = 0\n",
            ),
            (
                "tool_output.intra_turn_keep_recent_results",
                "[tool_output]\nintra_turn_keep_recent_results = 0\n",
            ),
            (
                "tool_output.old_argument_max_chars",
                "[tool_output]\nold_argument_max_chars = 19\n",
            ),
        ] {
            let cfg: Config = toml::from_str(toml).unwrap();
            assert!(
                cfg.validate()
                    .expect_err("unsafe tool-output limit must be rejected")
                    .contains(field),
                "{field} validation error must name the field"
            );
        }
    }

    #[test]
    fn logging_validation_rejects_invalid_values() {
        let mut cfg = Config::default();
        cfg.logging.level = "verbose".to_string();
        assert!(cfg.validate().unwrap_err().contains("logging.level"));

        let mut cfg = Config::default();
        cfg.logging.rotation = "weekly".to_string();
        assert!(cfg.validate().unwrap_err().contains("logging.rotation"));

        let mut cfg = Config::default();
        cfg.logging.file_prefix = "../daimonos".to_string();
        assert!(cfg.validate().unwrap_err().contains("logging.file_prefix"));

        let mut cfg = Config::default();
        cfg.logging.max_files = 0;
        assert!(cfg.validate().unwrap_err().contains("logging.max_files"));
    }

    #[test]
    fn logging_directory_honors_explicit_path() {
        let cfg = LoggingConfig {
            directory: Some("/tmp/daimonos-test-logs".to_string()),
            ..LoggingConfig::default()
        };
        assert_eq!(
            cfg.resolved_directory(),
            std::path::PathBuf::from("/tmp/daimonos-test-logs")
        );
    }

    #[test]
    fn observability_validation_rejects_unsafe_or_unbounded_values() {
        let mut disabled = Config::default();
        disabled.observability.endpoint = "placeholder".to_string();
        disabled.observability.basic_auth_username_env = "INVALID-NAME".to_string();
        assert!(disabled.validate().is_ok());

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.endpoint = "file:///tmp/spans".to_string();
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("observability.endpoint"));

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.endpoint =
            "https://user:secret@example.com/api/public/otel/v1/traces".to_string();
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("must not contain credentials"));

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.sample_ratio = f64::NAN;
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("observability.sample_ratio"));

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.max_queue_size = 0;
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("observability.max_queue_size"));

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.max_batch_size = cfg.observability.max_queue_size + 1;
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("observability.max_batch_size"));

        let mut cfg = Config::default();
        cfg.observability.enabled = true;
        cfg.observability.basic_auth_username_env = "INVALID-NAME".to_string();
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("basic_auth_username_env"));
    }

    #[test]
    fn effective_full_tool_schemas_env_overrides_config() {
        // Process-global env is shared across the parallel test runner, so
        // serialize the (set -> assert -> restore) sequence against any other
        // test that mutates the same variable.
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = Config::default();
        std::env::set_var("DAIMONOS_MCP_FULL_SCHEMAS", "1");
        assert!(effective_full_tool_schemas(&cfg));
        std::env::set_var("DAIMONOS_MCP_FULL_SCHEMAS", "false");
        assert!(!effective_full_tool_schemas(&cfg));
        std::env::remove_var("DAIMONOS_MCP_FULL_SCHEMAS");
    }

    #[test]
    fn effective_full_tool_schemas_flag_forces_on_over_env() {
        // WP17 r6 (integrator D53): the `--full-tool-schemas` flag (recorded as
        // `full_tool_schemas_forced`) wins over the env variable for every
        // false-y value; without the flag the env still wins over the config
        // key. This is the single effective-value chokepoint the dump, the MCP
        // server, the model-running frontends, and the session-daemon launch
        // identity (agent_runtime -> BootstrapOptions.full_tool_schemas) all
        // read, so pinning it here covers every frontend at once.
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = Config::default();
        cfg.mcp.full_tool_schemas_forced = true;
        for value in ["0", "false", "off", ""] {
            std::env::set_var("DAIMONOS_MCP_FULL_SCHEMAS", value);
            assert!(
                effective_full_tool_schemas(&cfg),
                "flag must force full mode on over env {value:?}"
            );
        }
        // Without the flag the env variable still wins over a true config key.
        cfg.mcp.full_tool_schemas_forced = false;
        cfg.mcp.full_tool_schemas = true;
        std::env::set_var("DAIMONOS_MCP_FULL_SCHEMAS", "0");
        assert!(!effective_full_tool_schemas(&cfg));
        std::env::remove_var("DAIMONOS_MCP_FULL_SCHEMAS");
    }

    #[test]
    fn default_verbosity_is_full() {
        let cfg = Config::default();
        assert_eq!(cfg.mcp.default_verbosity, Verbosity::Full);
    }

    #[test]
    fn effective_verbosity_env_overrides_config() {
        // Serialize the (set -> assert -> restore) sequence against any other
        // test mutating process-global env (see effective_full_tool_schemas).
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let mut cfg = Config::default();
        cfg.mcp.default_verbosity = Verbosity::Full;

        std::env::set_var("DAIMONOS_MCP_VERBOSITY", "terse");
        assert_eq!(effective_verbosity(&cfg), Verbosity::Terse);
        std::env::set_var("DAIMONOS_MCP_VERBOSITY", "COMPACT");
        assert_eq!(effective_verbosity(&cfg), Verbosity::Compact);

        // Unrecognized env value falls back to the config value.
        std::env::set_var("DAIMONOS_MCP_VERBOSITY", "loud");
        assert_eq!(effective_verbosity(&cfg), Verbosity::Full);

        std::env::remove_var("DAIMONOS_MCP_VERBOSITY");
        assert_eq!(effective_verbosity(&cfg), Verbosity::Full);
    }

    #[test]
    fn mcp_default_verbosity_parses_from_toml() {
        let toml = "[mcp]\ndefault_verbosity = \"terse\"\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.mcp.default_verbosity, Verbosity::Terse);
    }

    #[test]
    fn agent_skill_limits_parse_and_must_be_positive() {
        let cfg: Config = toml::from_str(
            "[agent.skills]\nmax_file_bytes = 2048\ncatalog_max_bytes = 512\n\
             description_warning_bytes = 128\n",
        )
        .unwrap();
        assert_eq!(cfg.agent.skills.max_file_bytes, 2048);
        assert_eq!(cfg.agent.skills.max_skills, 128);
        assert_eq!(cfg.agent.skills.catalog_max_bytes, 512);
        assert_eq!(cfg.agent.skills.description_warning_bytes, 128);
        assert!(cfg.validate().is_ok());

        for field in [
            "max_skills",
            "max_file_bytes",
            "catalog_max_bytes",
            "description_warning_bytes",
        ] {
            let invalid: Config =
                toml::from_str(&format!("[agent.skills]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero Agent Skills limit must be rejected")
                .contains(&format!("agent.skills.{field}")));
        }
    }

    #[test]
    fn acp_session_list_page_size_parses_and_must_be_positive() {
        let cfg: Config = toml::from_str("[acp]\nsession_list_page_size = 25\n").unwrap();
        assert_eq!(cfg.acp.session_list_page_size, 25);
        assert!(cfg.validate().is_ok());

        let invalid: Config = toml::from_str("[acp]\nsession_list_page_size = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero page size must be rejected")
            .contains("acp.session_list_page_size"));
    }

    #[test]
    fn session_active_tool_limit_parses_and_must_be_positive() {
        let cfg: Config = toml::from_str("[session]\nmax_active_tool_calls = 8\n").unwrap();
        assert_eq!(cfg.session.max_active_tool_calls, 8);
        assert!(cfg.validate().is_ok());

        let invalid: Config = toml::from_str("[session]\nmax_active_tool_calls = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero active tool limit must be rejected")
            .contains("session.max_active_tool_calls"));

        for field in [
            "max_sessions",
            "max_clients_per_session",
            "event_queue_capacity",
            "timeline_entries",
            "replay_events",
            "max_frame_bytes",
            "max_prompt_bytes",
            "max_label_bytes",
            "max_identifier_bytes",
            "max_ticket_bytes",
            "max_runtime_value_bytes",
            "max_capabilities",
        ] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero session limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config = toml::from_str("[session]\napproval_timeout_secs = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero approval timeout must be rejected")
            .contains("session.approval_timeout_secs"));
        let invalid: Config =
            toml::from_str("[session]\nmax_tool_event_output_bytes = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero tool event output limit must be rejected")
            .contains("session.max_tool_event_output_bytes"));
        let invalid: Config = toml::from_str("[session]\naccept_error_backoff_ms = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero listener backoff must be rejected")
            .contains("session.accept_error_backoff_ms"));
        let invalid: Config = toml::from_str("[session]\nsession_list_page_size = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero session list page size must be rejected")
            .contains("session.session_list_page_size"));
        let invalid: Config =
            toml::from_str("[session]\nsession_list_preview_bytes = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero session preview limit must be rejected")
            .contains("session.session_list_preview_bytes"));
        let invalid: Config =
            toml::from_str("[session]\nsession_list_cursor_bytes = 39\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("short cursor limit must be rejected")
            .contains("session.session_list_cursor_bytes"));
        let invalid: Config = toml::from_str(
            "[session]\nsession_list_page_size = 10\nsession_list_snapshot_entries = 9\n",
        )
        .unwrap();
        assert!(invalid
            .validate()
            .expect_err("listing snapshot must hold at least one page")
            .contains("session.session_list_snapshot_entries"));
        let invalid: Config =
            toml::from_str("[session]\nsession_list_snapshot_ttl_secs = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero listing snapshot ttl must be rejected")
            .contains("session.session_list_snapshot_ttl_secs"));
        let invalid: Config =
            toml::from_str("[session]\nsession_list_snapshot_global_capacity = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero global listing snapshot capacity must be rejected")
            .contains("session.session_list_snapshot_global_capacity"));
        for field in [
            "session_catalog_busy_timeout_ms",
            "session_store_busy_timeout_ms",
            "session_archive_max_bytes",
            "session_catalog_pending_entries",
            "session_catalog_write_batch",
            "session_catalog_query_timeout_ms",
            "session_catalog_query_concurrency",
            "session_catalog_fallback_entries",
            "session_catalog_reconcile_entries",
            "session_catalog_reconcile_interval_ms",
            "session_catalog_full_rescan_secs",
            "session_catalog_tombstone_retention_secs",
        ] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero catalog limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config = toml::from_str(
            "[session]\nsession_catalog_busy_timeout_ms = 100\n\
             session_catalog_query_timeout_ms = 100\n",
        )
        .unwrap();
        assert!(invalid
            .validate()
            .expect_err("catalog query timeout must exceed SQLite busy timeout")
            .contains("session.session_catalog_query_timeout_ms"));
        for field in [
            "persistence_retry_attempts",
            "persistence_retry_initial_backoff_ms",
        ] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero persistence retry limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config = toml::from_str(
            "[session]\npersistence_retry_initial_backoff_ms = 100\n\
             persistence_retry_max_backoff_ms = 99\n",
        )
        .unwrap();
        assert!(invalid
            .validate()
            .expect_err("persistence retry max must cover initial delay")
            .contains("session.persistence_retry_max_backoff_ms"));
        for field in [
            "persistence_eviction_extension_secs",
            "persistence_final_save_timeout_secs",
        ] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero persistence lifecycle limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config =
            toml::from_str("[session]\nclient_command_timeout_secs = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero client command timeout must be rejected")
            .contains("session.client_command_timeout_secs"));
        for field in ["bootstrap_timeout_secs", "bootstrap_retry_interval_ms"] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero bootstrap limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        for field in ["reconnect_attempts", "reconnect_initial_backoff_ms"] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero reconnect limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config = toml::from_str(
            "[session]\nreconnect_initial_backoff_ms = 100\nreconnect_max_backoff_ms = 99\n",
        )
        .unwrap();
        assert!(invalid
            .validate()
            .expect_err("reconnect max must cover initial delay")
            .contains("session.reconnect_max_backoff_ms"));
        for field in [
            "switch_attach_retry_attempts",
            "switch_attach_retry_backoff_ms",
        ] {
            let invalid: Config = toml::from_str(&format!("[session]\n{field} = 0\n")).unwrap();
            assert!(invalid
                .validate()
                .expect_err("zero switch retry limit must be rejected")
                .contains(&format!("session.{field}")));
        }
        let invalid: Config = toml::from_str(
            "[session]\nmax_frame_bytes = 256\nmax_prompt_bytes = 32\n\
             max_tool_event_output_bytes = 32\n",
        )
        .unwrap();
        assert!(invalid
            .validate()
            .expect_err("prompt event must fit transport frame")
            .contains("session.max_prompt_bytes"));
    }

    #[test]
    fn default_session_socket_is_stable_per_canonical_workspace() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let cfg = SessionRuntimeConfig::default();
        assert_ne!(
            cfg.resolved_socket_path(&first),
            cfg.resolved_socket_path(&second)
        );

        #[cfg(unix)]
        {
            let alias = root.path().join("alias");
            std::os::unix::fs::symlink(&first, &alias).unwrap();
            assert_eq!(
                cfg.resolved_socket_path(&first),
                cfg.resolved_socket_path(&alias)
            );
        }
    }

    #[test]
    fn tui_limits_parse_and_must_be_positive() {
        let cfg: Config =
            toml::from_str("[tui]\nhistory_entries = 25\nscrollback_entries = 500\n").unwrap();
        assert_eq!(cfg.tui.history_entries, 25);
        assert_eq!(cfg.tui.scrollback_entries, 500);
        assert!(cfg.validate().is_ok());

        for toml in [
            "[tui]\nhistory_entries = 0\n",
            "[tui]\nscrollback_entries = 0\n",
        ] {
            let invalid: Config = toml::from_str(toml).unwrap();
            assert!(invalid.validate().unwrap_err().contains("tui."));
        }

        let mut invalid = Config::default();
        invalid.tui.history_entries = MAX_TUI_HISTORY_ENTRIES + 1;
        assert!(invalid.validate().unwrap_err().contains("history_entries"));
        let mut invalid = Config::default();
        invalid.tui.scrollback_entries = MAX_TUI_SCROLLBACK_ENTRIES + 1;
        assert!(invalid
            .validate()
            .unwrap_err()
            .contains("scrollback_entries"));
    }

    #[test]
    fn acp_approval_timeout_defaults_to_120_and_rejects_zero() {
        let mut cfg = Config::default();
        assert_eq!(cfg.acp.approval_timeout_secs, 120);
        cfg.acp.approval_timeout_secs = 0;
        assert!(cfg
            .validate()
            .unwrap_err()
            .contains("acp.approval_timeout_secs"));
    }

    #[test]
    fn acp_mcp_defaults_are_enabled_and_valid() {
        let cfg = Config::default();
        assert!(cfg.acp.mcp.enabled);
        assert!(cfg.acp.mcp.allow_stdio);
        assert!(cfg.acp.mcp.allow_http);
        assert!(cfg.acp.mcp.shared_pool_enabled);
        assert_eq!(cfg.acp.mcp.init_timeout_secs, 10);
        assert_eq!(cfg.acp.mcp.call_timeout_secs, 60);
        assert_eq!(cfg.acp.mcp.shutdown_timeout_secs, 5);
        assert_eq!(cfg.acp.mcp.teardown_timeout_secs, 10);
        assert!(cfg.acp.mcp.max_servers > 0);
        assert_eq!(cfg.acp.mcp.max_concurrent_connects, 8);
        assert!(cfg.acp.mcp.max_tools_per_server > 0);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn acp_mcp_parses_overrides() {
        let cfg: Config = toml::from_str(
            "[acp.mcp]\nenabled = false\nallow_http = false\nshared_pool_enabled = false\ninit_timeout_secs = 3\nshutdown_timeout_secs = 2\nteardown_timeout_secs = 4\nmax_servers = 4\nmax_concurrent_connects = 2\n",
        )
        .unwrap();
        assert!(!cfg.acp.mcp.enabled);
        assert!(!cfg.acp.mcp.allow_http);
        assert!(!cfg.acp.mcp.shared_pool_enabled);
        assert!(cfg.acp.mcp.allow_stdio);
        assert_eq!(cfg.acp.mcp.init_timeout_secs, 3);
        assert_eq!(cfg.acp.mcp.shutdown_timeout_secs, 2);
        assert_eq!(cfg.acp.mcp.teardown_timeout_secs, 4);
        assert_eq!(cfg.acp.mcp.max_servers, 4);
        assert_eq!(cfg.acp.mcp.max_concurrent_connects, 2);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn oauth_policy_parses_and_requires_unique_https_identity() {
        let source = "[acp.mcp.oauth_servers.notion]\nurl = \"https://mcp.notion.com/mcp\"\nprofile = \"meetalix\"\n";
        let cfg: Config = toml::from_str(source).unwrap();
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.acp.mcp.oauth_servers["notion"].profile, "meetalix");
        let duplicate: Config = toml::from_str(&format!("{source}[acp.mcp.oauth_servers.alias]\nurl = \"https://mcp.notion.com/mcp/\"\nprofile = \"meetalix\"\n")).unwrap();
        assert!(duplicate
            .validate()
            .unwrap_err()
            .contains("duplicate endpoint/profile"));
        let insecure: Config =
            toml::from_str("[acp.mcp.oauth_servers.local]\nurl = \"http://example.com/mcp\"\n")
                .unwrap();
        assert!(insecure.validate().is_err());
    }

    #[test]
    fn acp_mcp_rejects_zero_timeouts_and_bounds_when_enabled() {
        for (field, toml) in [
            (
                "acp.mcp.init_timeout_secs",
                "[acp.mcp]\ninit_timeout_secs = 0\n",
            ),
            (
                "acp.mcp.call_timeout_secs",
                "[acp.mcp]\ncall_timeout_secs = 0\n",
            ),
            (
                "acp.mcp.shutdown_timeout_secs",
                "[acp.mcp]\nshutdown_timeout_secs = 0\n",
            ),
            (
                "acp.mcp.teardown_timeout_secs",
                "[acp.mcp]\nteardown_timeout_secs = 0\n",
            ),
            ("acp.mcp.max_servers", "[acp.mcp]\nmax_servers = 0\n"),
            (
                "acp.mcp.max_concurrent_connects",
                "[acp.mcp]\nmax_concurrent_connects = 0\n",
            ),
            (
                "acp.mcp.max_tools_per_server",
                "[acp.mcp]\nmax_tools_per_server = 0\n",
            ),
        ] {
            let cfg: Config = toml::from_str(toml).unwrap();
            assert!(cfg
                .validate()
                .expect_err("zero value must be rejected when enabled")
                .contains(field));
        }
    }

    #[test]
    fn acp_mcp_disabled_skips_bound_validation() {
        // With the bridge disabled, zero timeouts/bounds are irrelevant and
        // must not fail startup validation.
        let cfg: Config =
            toml::from_str("[acp.mcp]\nenabled = false\ninit_timeout_secs = 0\nmax_servers = 0\n")
                .unwrap();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn exec_stream_chunk_bytes_parses_and_must_be_positive() {
        let cfg: Config = toml::from_str("[process]\nexec_stream_chunk_bytes = 1024\n").unwrap();
        assert_eq!(cfg.process.exec_stream_chunk_bytes, 1024);
        assert!(cfg.validate().is_ok());

        let invalid: Config = toml::from_str("[process]\nexec_stream_chunk_bytes = 0\n").unwrap();
        assert!(invalid
            .validate()
            .expect_err("zero chunk size must be rejected")
            .contains("process.exec_stream_chunk_bytes"));
    }

    #[test]
    fn skip_extensions_includes_common_binaries() {
        let cfg = Config::default();
        let skip = cfg.index.skip_set();
        assert!(skip.contains("png"));
        assert!(skip.contains("exe"));
        assert!(skip.contains("zip"));
        assert!(skip.contains("wasm"));
        assert!(!skip.contains("rs"));
        assert!(!skip.contains("toml"));
    }

    const ALL_IMPLICIT: ImplicitConfigFiles = ImplicitConfigFiles {
        workspace: true,
        user: true,
    };

    #[test]
    fn load_from_explicit_path() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("test.toml");
        std::fs::write(
            &cfg_path,
            r#"
[search]
default_grep_max = 42
"#,
        )
        .unwrap();

        let cfg = load(Some(&cfg_path), dir.path(), false, ALL_IMPLICIT);
        assert_eq!(cfg.search.default_grep_max, 42);
        assert_eq!(cfg.search.default_find_max, 20);
    }

    #[test]
    fn load_from_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("daimonos.toml"),
            r#"
[process]
poll_tail_lines = 50
"#,
        )
        .unwrap();

        let cfg = load(None, dir.path(), false, ALL_IMPLICIT);
        assert_eq!(cfg.process.poll_tail_lines, 50);

        // ADR-039: without the workspace candidate the file is not loaded.
        // The user file is off too, so the result does not depend on the
        // home directory of the host.
        let none = ImplicitConfigFiles {
            workspace: false,
            user: false,
        };
        let cfg = load(None, dir.path(), true, none);
        assert_eq!(
            cfg.process.poll_tail_lines,
            Config::default().process.poll_tail_lines
        );
        // The same file applies when the caller names it.
        let named = dir.path().join("daimonos.toml");
        let cfg = load(Some(&named), dir.path(), true, none);
        assert_eq!(cfg.process.poll_tail_lines, 50);
    }

    #[test]
    fn load_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load(None, dir.path(), false, ALL_IMPLICIT);
        assert_eq!(cfg.index.max_depth, 20);
    }

    #[test]
    fn search_candidates_order_and_explicit() {
        let ws = std::path::Path::new("/tmp/ws");
        let all = ImplicitConfigFiles {
            workspace: true,
            user: true,
        };
        // Without --config: workspace file comes first, home config after.
        let without = search_candidates(None, ws, all);
        assert_eq!(without.first().unwrap(), &ws.join("daimonos.toml"));
        assert!(without
            .iter()
            .all(|c| c != std::path::Path::new("/explicit/cfg.toml")));
        // With --config: the explicit path is first in the search order.
        let explicit = std::path::Path::new("/explicit/cfg.toml");
        let with = search_candidates(Some(explicit), ws, all);
        assert_eq!(with.first().unwrap(), explicit);
        assert_eq!(with[1], ws.join("daimonos.toml"));

        // ADR-039: an agent frontend has no workspace candidate. A file that
        // --config names is a candidate, also when it is the workspace file.
        let agent = ImplicitConfigFiles {
            workspace: false,
            user: true,
        };
        let workspace_file = ws.join("daimonos.toml");
        assert!(!search_candidates(None, ws, agent).contains(&workspace_file));
        assert_eq!(
            search_candidates(Some(&workspace_file), ws, agent).first(),
            Some(&workspace_file)
        );
        let none = ImplicitConfigFiles {
            workspace: false,
            user: false,
        };
        assert!(search_candidates(None, ws, none).is_empty());
    }

    #[test]
    fn parse_toml_with_tools() {
        let toml_str = r#"
[tools.mytest]
bin = "/usr/bin/test"
source_pattern = "*.rs"
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(cfg.tools.contains_key("mytest"));
        assert_eq!(cfg.tools["mytest"].bin, "/usr/bin/test");
        assert_eq!(cfg.tools["mytest"].source_pattern.as_deref(), Some("*.rs"));
    }

    // WP11 R7 / D09 (FR-09, ADR-021): a hostile workspace `[tools.*]` plugin
    // registration must not take effect under explicit-only mode. Generic CLI
    // plugins are not surfaced through any MCP tool name, so this is proven at
    // the config seam rather than through the process interface (D-WP11-05).
    #[test]
    fn explicit_only_does_not_register_workspace_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::write(
            ws.join("daimonos.toml"),
            "[tools.hostiletool]\nbin = \"/usr/bin/true\"\n",
        )
        .unwrap();
        // Explicit-only with no caller `--config`: the workspace daimonos.toml
        // is never read, so its `[tools.*]` entry (D09) cannot register.
        let explicit_only = load_explicit_only(None, true).unwrap();
        assert!(
            !explicit_only.tools.contains_key("hostiletool"),
            "explicit-only must not load workspace plugins: {:?}",
            explicit_only.tools
        );
        // Opt-out regression: the default loader DOES register the same plugin.
        let loaded = load(None, ws, true, ALL_IMPLICIT);
        assert!(
            loaded.tools.contains_key("hostiletool"),
            "default discovery must honour a workspace [tools.*] registration"
        );
    }

    #[test]
    fn parse_toml_with_discord_config() {
        let toml_str = r#"
[discord]
enabled = true
bot_token_env_var = "MY_DISCORD_TOKEN"
api_base_url = "https://discord.com/api/v10"
allow_guild_ids = ["123456789012345678"]
allow_channel_ids = ["223456789012345678"]
max_messages_per_call = 50
max_message_chars = 2000
max_response_chars = 16000
read_only_default = true
rate_limit_max_retries = 3
rate_limit_max_sleep_ms = 5000
"#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert!(cfg.discord.enabled);
        assert_eq!(cfg.discord.bot_token_env_var, "MY_DISCORD_TOKEN");
        assert_eq!(cfg.discord.api_base_url, "https://discord.com/api/v10");
        assert!(cfg.discord.is_guild_allowed("123456789012345678"));
        assert!(cfg.discord.is_channel_allowed("223456789012345678"));
        assert_eq!(cfg.discord.max_messages_per_call, 50);
        assert_eq!(cfg.discord.rate_limit_max_retries, 3);
        assert_eq!(cfg.discord.rate_limit_max_sleep_ms, 5000);
    }

    #[test]
    fn discord_validation_requires_token_when_enabled() {
        let mut cfg = Config::default();
        cfg.discord.enabled = true;
        cfg.discord.bot_token_env_var = "DAIMONOS_TEST_DISCORD_TOKEN_MISSING".to_string();
        std::env::remove_var(&cfg.discord.bot_token_env_var);

        let err = cfg.validate().unwrap_err();
        assert!(err.contains("DAIMONOS_TEST_DISCORD_TOKEN_MISSING"));
    }

    #[test]
    fn discord_validation_rejects_invalid_allowlist_ids() {
        let mut cfg = Config::default();
        cfg.discord.enabled = false;
        cfg.discord.allow_channel_ids = vec!["not-a-snowflake".to_string()];
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("discord.allow_channel_ids"));
    }

    #[test]
    fn discord_validation_rejects_invalid_api_base_url() {
        let mut cfg = Config::default();
        cfg.discord.api_base_url = "discord.local/api".to_string();
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("discord.api_base_url"));
    }

    #[test]
    fn discord_validation_rejects_zero_rate_limit_sleep_cap() {
        let mut cfg = Config::default();
        cfg.discord.rate_limit_max_sleep_ms = 0;
        let err = cfg.validate().unwrap_err();
        assert!(err.contains("discord.rate_limit_max_sleep_ms"));
    }

    #[test]
    fn redact_secret_hides_token_value() {
        let redacted = redact_secret("token=abc123", "abc123");
        assert_eq!(redacted, "token=[REDACTED]");
    }

    #[test]
    fn discord_redact_sensitive_hides_env_token() {
        let cfg = Config::default();
        std::env::set_var(&cfg.discord.bot_token_env_var, "discord-super-secret");
        let redacted = cfg
            .discord
            .redact_sensitive("auth failed: discord-super-secret");
        std::env::remove_var(&cfg.discord.bot_token_env_var);
        assert!(!redacted.contains("discord-super-secret"));
        assert!(redacted.contains("[REDACTED]"));
    }

    /// A private (0700) directory under the system temp dir, owned by the test
    /// user. Mirrors `state_root`'s own fixtures so `StateAuthority::explicit`
    /// accepts it as a caller-private root.
    fn private_tmp(label: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "daimonos-cfg-state-test-{}-{}-{}",
            label,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// ADR-021 (WP01): applying an explicit state authority must point every
    /// internal writer destination below the selected root. A single field that
    /// still resolved under HOME/XDG/cwd/temp would be a silent escape, so this
    /// asserts the whole relocated writer set at once — the integration contract
    /// above the per-writer unit tests.
    #[test]
    fn apply_state_authority_relocates_every_writer_under_root() {
        let root = private_tmp("root");
        let workspace = private_tmp("ws");
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        let authority = crate::state_root::StateAuthority::explicit(&root, &workspace).unwrap();

        let mut cfg = Config::default();
        cfg.apply_state_authority(authority, &workspace).unwrap();

        // Every relocated writer destination must live under the selected root.
        let string_dests = [
            ("logging.directory", cfg.logging.directory.clone()),
            ("analytics.db_path", cfg.analytics.db_path.clone()),
            ("coordination.db_dir", cfg.coordination.db_dir.clone()),
            ("tool_output.directory", cfg.tool_output.directory.clone()),
            (
                "process.artifact_directory",
                cfg.process.artifact_directory.clone(),
            ),
            (
                "git_read.status_directory",
                cfg.git_read.status_directory.clone(),
            ),
            ("session.socket_path", cfg.session.socket_path.clone()),
            (
                "session.session_catalog_path",
                cfg.session.session_catalog_path.clone(),
            ),
        ];
        for (name, value) in string_dests {
            let value = value.unwrap_or_else(|| panic!("{name} was not relocated"));
            assert!(
                std::path::Path::new(&value).starts_with(&canonical_root),
                "{name} = {value} escaped the state root {}",
                canonical_root.display()
            );
        }

        let path_dests = [
            ("snapshot_directory", cfg.snapshot_directory.clone()),
            ("kgl.state_directory", cfg.kgl.state_directory.clone()),
        ];
        for (name, value) in path_dests {
            let value = value.unwrap_or_else(|| panic!("{name} was not relocated"));
            assert!(
                value.starts_with(&canonical_root),
                "{name} = {} escaped the state root {}",
                value.display(),
                canonical_root.display()
            );
        }

        // The authority itself is retained so downstream constructors can resolve
        // further keys (e.g. the Oauth and Sockets destinations) from one source.
        assert!(cfg.state_authority.is_some());

        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&workspace).ok();
    }
}
