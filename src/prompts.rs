//! Model-facing prompts, externalized so they are editable at runtime without
//! recompiling (vikunja #974).
//!
//! Every prompt ships as an embedded default — the versioned file under
//! `prompts/`, pulled in at compile time via `include_str!` — and can be
//! overridden at runtime by pointing the matching `[prompts]` config key at a
//! file (see `config::PromptsConfig` and `daimonos.default.toml`). A
//! configured-but-unreadable override falls back to the embedded default with a
//! stderr warning, mirroring `config::load`'s warn-and-fall-back convention (a
//! bad prompt path should not take the process down).
//!
//! WARNING: these prompts steer agent behavior, tool-use strategy, and (for the
//! MCP `mcp_instructions` terse directive) output token cost. The whole file is
//! sent to the model verbatim — do not add comments inside a prompt file. Keep
//! guidance in `prompts/README.md` or in `daimonos.toml` comments instead.

use crate::compaction::CompactionPolicy;
use crate::config::Config;
use std::io::Write;
use std::path::PathBuf;

/// Embedded default: core agent system prompt (`daimonos agent` / `chat` / ACP).
pub const AGENT_SYSTEM_DEFAULT: &str = include_str!("../prompts/agent_system.md");
/// Embedded default: static MCP server instructions (`daimonos --mcp`). The
/// dynamic workspace context (path, project type, dirs, Starlark signatures) is
/// appended by `mcp::build_instructions`, not stored here.
pub const MCP_INSTRUCTIONS_DEFAULT: &str = include_str!("../prompts/mcp_instructions.md");
/// Embedded default: KGL orientation hint (emitted only when KGL auto-index is on).
pub const KGL_HINT_DEFAULT: &str = include_str!("../prompts/kgl_hint.md");
/// Embedded default: compaction summarizer system prompt.
pub const SUMMARY_DEFAULT: &str = include_str!("../prompts/summary.md");

/// Corrective steer injected by the deterministic loop detector (vikunja
/// #1197). Sections separated by `---` lines are rotated per emission.
pub const LOOP_STEER_DEFAULT: &str = include_str!("../prompts/loop_steer.md");
/// Safety note retained when a turn is cancelled after work may have started.
pub const CANCELLED_TURN_DEFAULT: &str = include_str!("../prompts/cancelled_turn.md");
/// Agent Skills catalog introduction; discovered metadata is appended after it.
pub const SKILL_CATALOG_DEFAULT: &str = include_str!("../prompts/skill_catalog.md");
/// First prompt of a fresh session started from a handoff (ADR-009 amendment).
/// Placeholders: `{id}`, `{sender}`, `{created}`, `{title}`, `{body}`.
pub const HANDOFF_DEFAULT: &str = include_str!("../prompts/handoff.md");

/// Canonical prompt keys, in a stable display order. This is the single list
/// used by `default_by_name`, the `--print-prompt` flag, and the `--dump-prompts`
/// scaffold, so adding a prompt means editing here and `default_by_name` only.
pub const PROMPT_NAMES: [&str; 9] = [
    "agent_system",
    "mcp_instructions",
    "kgl_hint",
    "summary",
    "loop_steer",
    "cancelled_turn",
    "skill_catalog",
    "handoff",
    "tool_descriptions",
];

/// Embedded baseline default for a prompt key, or `None` for an unknown key.
/// Backs `--print-prompt` and `--dump-prompts` so binary-only users can recover
/// the baseline they are overriding against (vikunja #980).
pub fn default_by_name(name: &str) -> Option<&'static str> {
    match name {
        "agent_system" => Some(AGENT_SYSTEM_DEFAULT),
        "mcp_instructions" => Some(MCP_INSTRUCTIONS_DEFAULT),
        "kgl_hint" => Some(KGL_HINT_DEFAULT),
        "summary" => Some(SUMMARY_DEFAULT),
        "loop_steer" => Some(LOOP_STEER_DEFAULT),
        "cancelled_turn" => Some(CANCELLED_TURN_DEFAULT),
        "skill_catalog" => Some(SKILL_CATALOG_DEFAULT),
        "handoff" => Some(HANDOFF_DEFAULT),
        "tool_descriptions" => Some(crate::tool_descriptions::DEFAULT_TEXT),
        _ => None,
    }
}

pub fn prompt_filename(name: &str) -> String {
    let extension = if name == "tool_descriptions" {
        "toml"
    } else {
        "md"
    };
    format!("{name}.{extension}")
}

/// Default scaffold directory for `--dump-prompts`: `<config_home>/daimonos/prompts`,
/// aligned with where `config.toml` is discovered.
pub fn default_prompts_dir() -> Option<PathBuf> {
    crate::config::dirs_next().map(|d| d.join("daimonos").join("prompts"))
}

/// Default optional user-instructions file for the agent runtimes. This follows
/// the same config-home resolution as `config.toml`: `$XDG_CONFIG_HOME` when
/// set, otherwise `~/.config`.
pub fn default_agent_instructions_path() -> Option<PathBuf> {
    crate::config::dirs_next().map(|d| d.join("daimonos").join("agent-instructions.md"))
}

/// Path to the optional project-local rule-set: `<workspace>/agent-instructions.md`.
pub fn workspace_agent_instructions_path(workspace: &std::path::Path) -> PathBuf {
    workspace.join("agent-instructions.md")
}

/// Preserve which instruction sources the caller authorized at process launch.
#[derive(Clone, Debug)]
pub(crate) struct InstructionPolicy {
    pub path: Option<PathBuf>,
    pub explicit_only: bool,
}
impl InstructionPolicy {
    pub async fn load(
        &self,
        cfg: &Config,
        workspace: &std::path::Path,
    ) -> std::io::Result<Option<String>> {
        let path = self.path.as_deref();
        if self.explicit_only {
            load_agent_instructions_explicit_only(path, workspace).await
        } else if let Some(authority) = &cfg.filesystem_authority {
            load_agent_instructions_confined(path, workspace, authority).await
        } else if cfg.state_authority.is_some() {
            load_agent_instructions_with_user_config(path, workspace, false).await
        } else {
            load_agent_instructions(path, workspace).await
        }
    }
}

/// Load additional instructions for `agent`, `chat`, and ACP.
///
/// An explicit `--agent-instructions` path is a precise single-file override: it
/// must be readable and no layering is applied. With no CLI override, the global
/// rule-set (`~/.config/daimonos/agent-instructions.md`) and an optional
/// project-local `<workspace>/agent-instructions.md` are layered — mirroring
/// `agent.env`, the workspace file extends (and, appended last, can countermand)
/// the global one. Both are missing-ok; any other read error is surfaced so an
/// existing rules file is never silently ignored.
pub async fn load_agent_instructions(
    cli_path: Option<&std::path::Path>,
    workspace: &std::path::Path,
) -> std::io::Result<Option<String>> {
    load_agent_instructions_with_user_config(cli_path, workspace, true).await
}

/// Load workspace and explicitly selected instructions without implicit HOME (ADR-021).
pub async fn load_agent_instructions_with_user_config(
    cli_path: Option<&std::path::Path>,
    workspace: &std::path::Path,
    allow_user_config: bool,
) -> std::io::Result<Option<String>> {
    if let Some(path) = cli_path {
        return read_agent_instructions(path, false).await;
    }
    let global = allow_user_config
        .then(default_agent_instructions_path)
        .flatten();
    let workspace_file = workspace_agent_instructions_path(workspace);
    load_layered_instructions(global.as_deref(), &workspace_file).await
}

/// Load implicit workspace instructions through the fixed root (ADR-022).
pub async fn load_agent_instructions_confined(
    cli_path: Option<&std::path::Path>,
    workspace: &std::path::Path,
    authority: &crate::path_policy::FilesystemAuthority,
) -> std::io::Result<Option<String>> {
    if let Some(path) = cli_path {
        return read_agent_instructions(path, false).await;
    }
    let path = workspace_agent_instructions_path(workspace);
    let Ok(authorized) = authority.open_read(&path) else {
        return Ok(None);
    };
    let content = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut content = String::new();
        authorized
            .into_file()
            .read_to_string(&mut content)
            .map(|_| content)
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok((!content.trim().is_empty()).then_some(content))
}

/// Explicit-only instructions (ADR-021, FR-09): honour only the caller's
/// `--agent-instructions` path. No workspace or global rule-set is layered; an
/// explicit path must be readable (no fallback). `_workspace` is accepted for a
/// uniform call shape with the implicit loaders but is never read.
pub async fn load_agent_instructions_explicit_only(
    cli_path: Option<&std::path::Path>,
    _workspace: &std::path::Path,
) -> std::io::Result<Option<String>> {
    match cli_path {
        Some(path) => read_agent_instructions(path, false).await,
        None => Ok(None),
    }
}

/// Layer an optional global rule-set with an optional project-local one. Present,
/// non-blank sections are concatenated global-first (workspace last so it can
/// countermand). Both are missing-ok. Factored out with explicit paths so the
/// layering is testable without depending on the caller's real config dir.
async fn load_layered_instructions(
    global: Option<&std::path::Path>,
    workspace_file: &std::path::Path,
) -> std::io::Result<Option<String>> {
    let mut sections: Vec<String> = Vec::new();
    if let Some(global) = global {
        if let Some(text) = read_agent_instructions(global, true).await? {
            if !text.trim().is_empty() {
                sections.push(text);
            }
        }
    }
    if let Some(text) = read_agent_instructions(workspace_file, true).await? {
        if !text.trim().is_empty() {
            sections.push(text);
        }
    }
    Ok(if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    })
}

async fn read_agent_instructions(
    path: &std::path::Path,
    missing_is_ok: bool,
) -> std::io::Result<Option<String>> {
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => Ok(Some(content)),
        Err(error) if missing_is_ok && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(std::io::Error::new(
            error.kind(),
            format!("cannot read {}: {error}", path.display()),
        )),
    }
}

/// Outcome of scaffolding the baseline prompts to disk.
pub struct DumpReport {
    pub dir: PathBuf,
    pub written: Vec<String>,
    pub skipped: Vec<String>,
}

/// Write every baseline prompt to `<dir>/<name>.md`. An empty/`None` `dir`
/// resolves to `default_prompts_dir()`. Existing files are left untouched unless
/// `force` is set (reported in `skipped`), so a re-run never clobbers a user's
/// edited copy by accident.
pub fn dump_defaults(dir: Option<&str>, force: bool) -> std::io::Result<DumpReport> {
    let dir = match dir {
        Some(d) if !d.trim().is_empty() => crate::paths::expand_tilde(d),
        _ => default_prompts_dir().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "cannot resolve default prompts dir ($HOME/$XDG_CONFIG_HOME unset); pass a directory",
            )
        })?,
    };
    std::fs::create_dir_all(&dir)?;
    let mut written = Vec::new();
    let mut skipped = Vec::new();
    for name in PROMPT_NAMES {
        let path = dir.join(prompt_filename(name));
        let content = default_by_name(name)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("no embedded default registered for prompt '{name}'"),
                )
            })?
            .as_bytes();
        if force {
            std::fs::write(&path, content)?;
        } else {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => file.write_all(content)?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    skipped.push(name.to_string());
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        written.push(name.to_string());
    }
    Ok(DumpReport {
        dir,
        written,
        skipped,
    })
}

/// A ready-to-paste `[prompts]` TOML block pointing every key at `<dir>/<name>.md`,
/// for `--dump-prompts` to print after scaffolding.
pub fn prompts_toml_block(dir: &std::path::Path) -> String {
    let width = PROMPT_NAMES.iter().map(|n| n.len()).max().unwrap_or(0);
    let mut out = String::from("[prompts]\n");
    for name in PROMPT_NAMES {
        let path = dir.join(prompt_filename(name));
        out.push_str(&format!(
            "{name:<width$} = {:?}\n",
            path.to_string_lossy(),
            width = width
        ));
    }
    out
}

/// Expand a leading `~/` to `$HOME`. Mirrors the tilde handling in
/// `AnalyticsConfig::resolved_db_path`; kept local so this module has no
/// dependency beyond `std`.
/// Resolve one prompt: read the override file when the key is set and non-empty,
/// otherwise use the embedded default. A set-but-unreadable path warns and falls
/// back so a typo never silently swaps in the wrong prompt without a trace.
async fn read_prompt_override(cfg: &Config, path: &str) -> std::io::Result<String> {
    let path = crate::paths::expand_tilde(path);
    if let Some(authority) = &cfg.filesystem_authority {
        if !cfg.explicit_control_paths {
            let requested = if path.is_absolute() {
                path
            } else {
                std::env::current_dir()?.join(path)
            };
            let authorized = authority.open_read(&requested).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, error.code)
            })?;
            return tokio::task::spawn_blocking(move || {
                use std::io::Read;
                let mut content = String::new();
                authorized
                    .into_file()
                    .read_to_string(&mut content)
                    .map(|_| content)
            })
            .await
            .map_err(std::io::Error::other)?;
        }
    }
    tokio::fs::read_to_string(path).await
}

async fn resolve(name: &str, override_path: Option<&str>, embedded: &str, cfg: &Config) -> String {
    match override_path {
        Some(p) if !p.trim().is_empty() => match read_prompt_override(cfg, p).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "daimonos: prompt override '{name}' ({p}) unreadable: {e}; using embedded default"
                );
                embedded.to_string()
            }
        },
        _ => embedded.to_string(),
    }
}

/// Core agent system prompt for the `agent`/`chat`/ACP runtimes, followed by
/// optional user instructions loaded during startup. The additional file is
/// appended verbatim with only a blank-line separator — no hidden instruction
/// text is injected around it.
#[allow(dead_code)]
pub async fn agent_system(cfg: &Config) -> String {
    agent_system_for_workspace(cfg, None).await
}

/// Build the agent system prompt with a compact metadata-only Agent Skills
/// catalog for `workspace`. Skill bodies remain on disk until the `skill` tool
/// is invoked.
pub async fn agent_system_for_workspace(
    cfg: &Config,
    workspace: Option<&std::path::Path>,
) -> String {
    assembled_agent_prompt(cfg, workspace).await.0
}

/// Measure appended sections at assembly, including their separators. Do not infer
/// section boundaries from prompt contents or repeat workspace discovery for /context.
pub async fn assembled_agent_prompt(
    cfg: &Config,
    workspace: Option<&std::path::Path>,
) -> (String, crate::context_metrics::SystemSections) {
    let mut prompt = resolve(
        "agent_system",
        cfg.prompts.agent_system.as_deref(),
        AGENT_SYSTEM_DEFAULT,
        cfg,
    )
    .await;
    let base = prompt.len();
    if let Some(additional) = cfg.prompts.additional_agent_instructions.as_deref() {
        append_prompt_section(&mut prompt, additional);
    }
    let after_instructions = prompt.len();
    if let Some(workspace) = workspace {
        let workspace = workspace.to_path_buf();
        let skills = cfg.agent.skills.clone();
        let introduction = skill_catalog(cfg).await;
        match tokio::task::spawn_blocking(move || {
            let discovery = crate::skills::discover(&workspace, &skills);
            let has_model_skills = discovery
                .skills
                .iter()
                .any(|skill| !skill.metadata.disable_model_invocation);
            let catalog = crate::skills::catalog(&discovery, &skills, &introduction);
            (discovery.warnings, has_model_skills, catalog)
        })
        .await
        {
            Ok((warnings, has_model_skills, catalog)) => {
                for warning in warnings {
                    eprintln!("daimonos: agent skill warning: {warning}");
                }
                if let Some(catalog) = catalog {
                    append_prompt_section(&mut prompt, &catalog);
                } else if has_model_skills {
                    eprintln!(
                        "daimonos: Agent Skills catalog omitted because agent.skills.catalog_max_bytes is too small"
                    );
                }
            }
            Err(error) => eprintln!("daimonos: Agent Skills discovery failed: {error}"),
        }
    }
    let sizes = crate::context_metrics::SystemSections {
        instructions: after_instructions - base,
        skills: prompt.len() - after_instructions,
    };
    (prompt, sizes)
}

pub(crate) fn append_prompt_section(prompt: &mut String, section: &str) {
    if section.is_empty() {
        return;
    }
    if !prompt.ends_with('\n') {
        prompt.push('\n');
    }
    if !prompt.ends_with("\n\n") {
        prompt.push('\n');
    }
    prompt.push_str(section);
}

/// Static MCP server instructions (before dynamic workspace context is appended).
pub async fn mcp_instructions(cfg: &Config) -> String {
    resolve(
        "mcp_instructions",
        cfg.prompts.mcp_instructions.as_deref(),
        MCP_INSTRUCTIONS_DEFAULT,
        cfg,
    )
    .await
}

/// Loop-detector corrective steer template (vikunja #1197).
pub async fn loop_steer(cfg: &Config) -> String {
    resolve(
        "loop_steer",
        cfg.prompts.loop_steer.as_deref(),
        LOOP_STEER_DEFAULT,
        cfg,
    )
    .await
}

/// Note retained in provider history when a cancellable turn is interrupted.
pub async fn cancelled_turn(cfg: &Config) -> String {
    resolve(
        "cancelled_turn",
        cfg.prompts.cancelled_turn.as_deref(),
        CANCELLED_TURN_DEFAULT,
        cfg,
    )
    .await
}

/// Introduction prepended to the bounded metadata-only Agent Skills catalog.
pub async fn skill_catalog(cfg: &Config) -> String {
    resolve(
        "skill_catalog",
        cfg.prompts.skill_catalog.as_deref(),
        SKILL_CATALOG_DEFAULT,
        cfg,
    )
    .await
}

/// Template for the first prompt of a session started from a handoff.
pub async fn handoff(cfg: &Config) -> String {
    resolve(
        "handoff",
        cfg.prompts.handoff.as_deref(),
        HANDOFF_DEFAULT,
        cfg,
    )
    .await
}

/// Fill the handoff template in ONE pass, so text inside a placeholder value
/// (a title or body that itself contains `{sender}`, say) is never expanded.
/// An unknown `{word}` is left as written.
pub fn render_handoff(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let replaced = after.find('}').and_then(|close| {
            let key = &after[..close];
            values
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (close, *value))
        });
        match replaced {
            Some((close, value)) => {
                out.push_str(value);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// KGL orientation hint text.
pub async fn kgl_hint(cfg: &Config) -> String {
    resolve(
        "kgl_hint",
        cfg.prompts.kgl_hint.as_deref(),
        KGL_HINT_DEFAULT,
        cfg,
    )
    .await
}

/// Apply the `[prompts].summary` override to an already-resolved compaction
/// policy. This is the one prompt whose runtime override does not flow through
/// the TOML `Config` at its use site (compaction runs deep in `AgentSession`,
/// which has no `Config`), so it is injected here where `Config` is in scope.
///
/// Precedence (highest first): the agent-env `DAIMONOS_AGENT_SUMMARY_PROMPT`
/// (already parsed into `policy.summary_prompt`) > `[prompts].summary` >
/// embedded `summary.md` (the fallback in `compaction::default_summary_prompt`).
/// So this only fills in a policy that did not already get an env override.
pub async fn apply_summary_override(
    compaction: Option<CompactionPolicy>,
    cfg: &Config,
) -> Option<CompactionPolicy> {
    let path = match cfg.prompts.summary.as_deref() {
        Some(p) if !p.trim().is_empty() => p,
        _ => return compaction,
    };
    let mut policy = compaction?;
    if policy.summary_prompt.is_none() {
        match read_prompt_override(cfg, path).await {
            Ok(s) => policy.summary_prompt = Some(s),
            Err(e) => eprintln!(
                "daimonos: prompt override 'summary' ({path}) unreadable: {e}; using default"
            ),
        }
    }
    Some(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    // WP11 (FR-09, ADR-021): explicit-only instructions honour only the caller path.
    #[tokio::test]
    async fn explicit_only_instructions_honor_only_cli_path() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::write(ws.join("agent-instructions.md"), "WORKSPACE RULES").unwrap();
        assert_eq!(
            load_agent_instructions_explicit_only(None, ws)
                .await
                .unwrap(),
            None,
            "workspace instructions must be ignored without an explicit path"
        );
        let explicit = dir.path().join("explicit.md");
        std::fs::write(&explicit, "EXPLICIT RULES").unwrap();
        assert_eq!(
            load_agent_instructions_explicit_only(Some(&explicit), ws)
                .await
                .unwrap()
                .as_deref(),
            Some("EXPLICIT RULES")
        );
    }

    fn policy() -> CompactionPolicy {
        CompactionPolicy {
            high_water: 0.75,
            low_water: 0.5,
            context_window: 100_000,
            output_reservation: 4_000,
            summary_model: None,
            summary_prompt: None,
        }
    }

    // --- embedded defaults ---

    /// The agent/chat/ACP prompt must never advertise a tool the agent cannot
    /// call. `ToolTier::McpOnly` tools are exposed over MCP but deliberately
    /// withheld from the agent loop (vikunja 1112), so naming one here tells
    /// the model to call something absent from its own catalog.
    #[test]
    fn agent_system_prompt_never_names_mcp_only_tools() {
        let mcp_only: Vec<&str> = crate::tools::all_tools()
            .iter()
            .filter(|t| t.tier == crate::tools::ToolTier::McpOnly)
            .map(|t| t.name)
            .collect();
        assert!(
            !mcp_only.is_empty(),
            "expected at least one McpOnly tool for this guard to be meaningful"
        );
        // Whole-word scan rather than a backtick-only match: a bare prose
        // mention is just as misleading to the model. Splitting on non-word
        // characters means "`batch`" and "use batch for..." both trip, while
        // longer words that merely contain the name (e.g. "batching") do not.
        let words: std::collections::HashSet<&str> = AGENT_SYSTEM_DEFAULT
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .collect();
        for name in mcp_only {
            assert!(
                !words.contains(name),
                "prompts/agent_system.md references `{name}`, which is \
                 ToolTier::McpOnly and therefore NOT callable from the \
                 agent/chat/ACP loop"
            );
        }
    }

    #[test]
    fn agent_system_default_prefers_execute_script() {
        let p = AGENT_SYSTEM_DEFAULT;
        assert!(p.contains("execute_script"), "must mention execute_script");
        assert!(
            p.contains("round-trip") || p.contains("sequential"),
            "must explain the round-trip rationale"
        );
    }

    #[test]
    fn batching_prompts_exclude_remote_mcp_tools() {
        for prompt in [AGENT_SYSTEM_DEFAULT, MCP_INSTRUCTIONS_DEFAULT] {
            assert!(prompt.contains("native/local"));
            assert!(prompt.contains("remote MCP"));
            assert!(prompt.contains("direct"));
        }
    }

    #[test]
    fn agent_system_skips_routine_plans_and_coordination_overhead() {
        let prompt = AGENT_SYSTEM_DEFAULT.to_lowercase();
        assert!(prompt.contains("routine single-file edits"));
        assert!(prompt.contains("one inspect/edit/validate loop"));
        assert!(prompt.contains("explicitly asks for multi-agent coordination"));
    }

    #[test]
    fn mcp_instructions_default_has_terse_directive() {
        assert!(MCP_INSTRUCTIONS_DEFAULT.contains("Terse output"));
        assert!(MCP_INSTRUCTIONS_DEFAULT.contains("execute_script"));
        assert!(MCP_INSTRUCTIONS_DEFAULT.contains("Use daimonos tools"));
    }

    #[test]
    fn mcp_instructions_explain_starlark_top_level_loop_restriction() {
        let instructions = MCP_INSTRUCTIONS_DEFAULT.to_lowercase();
        assert!(
            instructions.contains("top-level") && instructions.contains("for"),
            "must explain that Starlark rejects top-level for loops"
        );
        assert!(
            instructions.contains("wrap loops") && instructions.contains("result = main()"),
            "must show the function-wrapper pattern for loops"
        );
    }

    #[test]
    fn prompts_guide_context_offload_into_execute_script() {
        // vikunja #1047 (RLM LID): keep large outputs in-sandbox and return a
        // compact `result` rather than flooding the root context.
        let agent = AGENT_SYSTEM_DEFAULT.to_lowercase();
        assert!(
            agent.contains("offload"),
            "agent system prompt must guide offloading large data"
        );
        assert!(
            agent.contains("compact"),
            "agent system prompt must ask for a compact result"
        );
        assert!(
            MCP_INSTRUCTIONS_DEFAULT
                .to_lowercase()
                .contains("large outputs"),
            "MCP instructions must guide large-output offloading"
        );
    }

    #[test]
    fn kgl_hint_default_mentions_kgl_query() {
        assert!(KGL_HINT_DEFAULT.contains("kgl_query"));
    }

    #[test]
    fn summary_default_is_a_summarizer_prompt() {
        assert!(SUMMARY_DEFAULT.to_lowercase().contains("summar"));
    }

    /// vikunja #1236: the summary prompt's *wording* is load-bearing, and it is
    /// a plain text file with nothing else guarding it.
    ///
    /// Measured on real summarization calls (see the `#[ignore]`d harnesses in
    /// `compaction.rs`): the previous wording — "be dense and factual", with no
    /// completeness obligation — retained **0 of 8** concrete facts on
    /// realistic material and 2 of 40 on synthetic, producing ~330-char
    /// summaries of ~90 evicted messages. Stating the completeness requirement
    /// and asking for a list instead of prose took both to 100%.
    ///
    /// These asserts pin the two levers that produced that change, so an edit
    /// that reads better but summarizes worse fails here rather than silently
    /// losing user knowledge in production.
    #[test]
    fn summary_default_demands_completeness_and_a_list() {
        let p = SUMMARY_DEFAULT.to_lowercase();
        assert!(
            p.contains("completeness"),
            "the completeness obligation is what makes facts survive"
        );
        assert!(
            p.contains("losing one is a failure") || p.contains("never drop a fact"),
            "the prompt must say that dropping a fact is a failure, not a trade-off"
        );
        assert!(
            p.contains("scale your length") || p.contains("scale its length"),
            "output length must be tied to how much there is to keep"
        );
        assert!(
            p.contains("list") && p.contains("prose"),
            "list-not-prose is the second measured lever"
        );
    }

    #[test]
    fn defaults_are_non_empty() {
        for s in [
            AGENT_SYSTEM_DEFAULT,
            MCP_INSTRUCTIONS_DEFAULT,
            KGL_HINT_DEFAULT,
            SUMMARY_DEFAULT,
            LOOP_STEER_DEFAULT,
            CANCELLED_TURN_DEFAULT,
            SKILL_CATALOG_DEFAULT,
            HANDOFF_DEFAULT,
        ] {
            assert!(!s.trim().is_empty());
        }
    }

    #[test]
    fn handoff_default_uses_every_placeholder() {
        for key in ["{id}", "{sender}", "{created}", "{title}", "{body}"] {
            assert!(HANDOFF_DEFAULT.contains(key), "handoff.md is missing {key}");
        }
        let p = HANDOFF_DEFAULT.to_lowercase();
        assert!(
            p.contains("send_message"),
            "must say how to reach the author"
        );
        assert!(
            p.contains("current state"),
            "must ask to re-check the workspace"
        );
    }

    #[test]
    fn render_handoff_is_single_pass() {
        let out = render_handoff(
            "#{id} from {sender}: {title}\n{body} {unknown} {",
            &[
                ("id", "7"),
                ("sender", "BlueLake"),
                ("title", "fix {body}"),
                ("body", "see {sender}"),
            ],
        );
        assert_eq!(
            out,
            "#7 from BlueLake: fix {body}\nsee {sender} {unknown} {"
        );
    }

    #[tokio::test]
    async fn handoff_override_file_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("handoff.md");
        std::fs::write(&path, "CUSTOM {title}").unwrap();
        let mut cfg = Config::default();
        assert_eq!(handoff(&cfg).await, HANDOFF_DEFAULT);
        cfg.prompts.handoff = Some(path.to_string_lossy().to_string());
        assert_eq!(handoff(&cfg).await, "CUSTOM {title}");
    }

    // --- override resolution ---

    #[tokio::test]
    async fn unset_key_uses_embedded_default() {
        let cfg = Config::default();
        assert_eq!(agent_system(&cfg).await, AGENT_SYSTEM_DEFAULT);
        assert_eq!(mcp_instructions(&cfg).await, MCP_INSTRUCTIONS_DEFAULT);
        assert_eq!(kgl_hint(&cfg).await, KGL_HINT_DEFAULT);
        assert_eq!(cancelled_turn(&cfg).await, CANCELLED_TURN_DEFAULT);
        assert_eq!(skill_catalog(&cfg).await, SKILL_CATALOG_DEFAULT);
    }

    #[tokio::test]
    async fn empty_override_path_uses_default() {
        let mut cfg = Config::default();
        cfg.prompts.agent_system = Some("   ".to_string());
        assert_eq!(agent_system(&cfg).await, AGENT_SYSTEM_DEFAULT);
    }

    #[tokio::test]
    async fn override_file_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.md");
        std::fs::write(&path, "CUSTOM AGENT PROMPT").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.agent_system = Some(path.to_string_lossy().to_string());
        assert_eq!(agent_system(&cfg).await, "CUSTOM AGENT PROMPT");
    }

    #[tokio::test]
    async fn cancelled_turn_override_file_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancelled.md");
        std::fs::write(&path, "CUSTOM CANCELLATION NOTE").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.cancelled_turn = Some(path.to_string_lossy().to_string());
        assert_eq!(cancelled_turn(&cfg).await, "CUSTOM CANCELLATION NOTE");
    }

    #[tokio::test]
    async fn skill_catalog_override_file_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("skill-catalog.md");
        std::fs::write(&path, "CUSTOM SKILL CATALOG").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.skill_catalog = Some(path.to_string_lossy().to_string());
        assert_eq!(skill_catalog(&cfg).await, "CUSTOM SKILL CATALOG");
    }

    #[tokio::test]
    async fn workspace_skill_catalog_uses_override_without_loading_body() {
        let workspace = tempfile::tempdir().unwrap();
        let skill_dir = workspace.path().join(".agents/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review safely\n---\nPRIVATE SKILL BODY\n",
        )
        .unwrap();
        let override_path = workspace.path().join("skill-catalog.md");
        std::fs::write(&override_path, "CUSTOM SKILL INTRO").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.skill_catalog = Some(override_path.to_string_lossy().to_string());

        cfg.prompts.additional_agent_instructions = Some("MY RULES".into());
        let (prompt, sections) = assembled_agent_prompt(&cfg, Some(workspace.path())).await;
        let appended = prompt.strip_prefix(AGENT_SYSTEM_DEFAULT).unwrap();
        let (through_rules, _) = appended.split_once("MY RULES").unwrap();
        assert_eq!(
            sections.instructions,
            through_rules.len() + "MY RULES".len()
        );
        assert_eq!(
            sections.skills,
            prompt.len() - AGENT_SYSTEM_DEFAULT.len() - sections.instructions
        );
        assert!(sections.skills > 0);
        assert!(prompt.contains("CUSTOM SKILL INTRO"));
        assert!(prompt.contains("`review`: Review safely"));
        assert!(!prompt.contains("PRIVATE SKILL BODY"));
    }

    #[tokio::test]
    async fn additional_agent_instructions_append_to_resolved_system_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.md");
        std::fs::write(&path, "CUSTOM AGENT PROMPT").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.agent_system = Some(path.to_string_lossy().to_string());
        cfg.prompts.additional_agent_instructions = Some("USER RULES\nverbatim\n".to_string());

        assert_eq!(
            agent_system(&cfg).await,
            "CUSTOM AGENT PROMPT\n\nUSER RULES\nverbatim\n"
        );
    }

    #[tokio::test]
    async fn empty_additional_agent_instructions_do_not_change_prompt() {
        let mut cfg = Config::default();
        cfg.prompts.additional_agent_instructions = Some(String::new());
        assert_eq!(agent_system(&cfg).await, AGENT_SYSTEM_DEFAULT);
    }

    #[tokio::test]
    async fn explicit_agent_instructions_file_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules.md");
        std::fs::write(&path, "MY RULES").unwrap();

        assert_eq!(
            load_agent_instructions(Some(&path), dir.path())
                .await
                .unwrap()
                .as_deref(),
            Some("MY RULES")
        );
    }

    #[tokio::test]
    async fn missing_explicit_agent_instructions_file_errors() {
        let path = std::path::Path::new("/definitely/not/agent-instructions.md");
        let err = load_agent_instructions(Some(path), std::path::Path::new("/tmp"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(err.to_string().contains(path.to_string_lossy().as_ref()));
    }

    #[tokio::test]
    async fn missing_default_agent_instructions_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-default.md");
        assert_eq!(read_agent_instructions(&path, true).await.unwrap(), None);
    }

    #[tokio::test]
    async fn workspace_instructions_extend_global() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global.md");
        let workspace = dir.path().join("agent-instructions.md");
        std::fs::write(&global, "GLOBAL RULES").unwrap();
        std::fs::write(&workspace, "PROJECT RULES").unwrap();
        assert_eq!(
            load_layered_instructions(Some(&global), &workspace)
                .await
                .unwrap()
                .as_deref(),
            Some("GLOBAL RULES\n\nPROJECT RULES")
        );
    }

    #[tokio::test]
    async fn layering_uses_whichever_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.md");
        let present = dir.path().join("agent-instructions.md");
        std::fs::write(&present, "ONLY ME").unwrap();
        // workspace-only (no global)
        assert_eq!(
            load_layered_instructions(None, &present)
                .await
                .unwrap()
                .as_deref(),
            Some("ONLY ME")
        );
        // global-only (workspace missing)
        assert_eq!(
            load_layered_instructions(Some(&present), &missing)
                .await
                .unwrap()
                .as_deref(),
            Some("ONLY ME")
        );
    }

    #[tokio::test]
    async fn layering_both_missing_is_none_and_blank_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.md");
        let workspace = dir.path().join("agent-instructions.md");
        assert_eq!(
            load_layered_instructions(Some(&missing), &missing)
                .await
                .unwrap(),
            None
        );
        // A blank workspace file contributes nothing (no stray separators).
        std::fs::write(&workspace, "   \n").unwrap();
        assert_eq!(
            load_layered_instructions(Some(&missing), &workspace)
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn default_agent_instructions_path_uses_daimonos_config_dir() {
        if let Some(path) = default_agent_instructions_path() {
            assert!(path.ends_with("daimonos/agent-instructions.md"));
        }
    }

    #[tokio::test]
    async fn unreadable_override_falls_back_to_default() {
        let mut cfg = Config::default();
        cfg.prompts.mcp_instructions = Some("/definitely/not/a/real/prompt.md".to_string());
        assert_eq!(mcp_instructions(&cfg).await, MCP_INSTRUCTIONS_DEFAULT);
    }

    // --- summary override injection ---

    #[tokio::test]
    async fn summary_override_unset_leaves_policy_untouched() {
        let cfg = Config::default();
        let out = apply_summary_override(Some(policy()), &cfg).await.unwrap();
        assert_eq!(out.summary_prompt, None);
    }

    #[tokio::test]
    async fn summary_override_fills_empty_policy_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sum.md");
        std::fs::write(&path, "CUSTOM SUMMARY").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.summary = Some(path.to_string_lossy().to_string());
        let out = apply_summary_override(Some(policy()), &cfg).await.unwrap();
        assert_eq!(out.summary_prompt.as_deref(), Some("CUSTOM SUMMARY"));
    }

    #[tokio::test]
    async fn summary_override_does_not_clobber_env_value() {
        // An agent-env DAIMONOS_AGENT_SUMMARY_PROMPT has already populated
        // policy.summary_prompt; the config path must not override it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sum.md");
        std::fs::write(&path, "CONFIG SUMMARY").unwrap();
        let mut cfg = Config::default();
        cfg.prompts.summary = Some(path.to_string_lossy().to_string());
        let mut p = policy();
        p.summary_prompt = Some("ENV SUMMARY".to_string());
        let out = apply_summary_override(Some(p), &cfg).await.unwrap();
        assert_eq!(out.summary_prompt.as_deref(), Some("ENV SUMMARY"));
    }

    #[tokio::test]
    async fn summary_override_on_disabled_compaction_is_none() {
        let mut cfg = Config::default();
        cfg.prompts.summary = Some("/whatever.md".to_string());
        assert!(apply_summary_override(None, &cfg).await.is_none());
    }

    // --- baseline dump / scaffold (vikunja #980) ---

    #[test]
    fn default_by_name_covers_every_prompt_name() {
        for name in PROMPT_NAMES {
            assert!(
                default_by_name(name).is_some(),
                "missing default for {name}"
            );
        }
        assert!(default_by_name("nope").is_none());
    }

    #[test]
    fn dump_defaults_writes_all_prompts_with_matching_content() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("prompts");
        let report = dump_defaults(Some(&target.to_string_lossy()), false).unwrap();
        assert_eq!(report.written.len(), PROMPT_NAMES.len());
        assert!(report.skipped.is_empty());
        for name in PROMPT_NAMES {
            let content = std::fs::read_to_string(target.join(prompt_filename(name))).unwrap();
            assert_eq!(content, default_by_name(name).unwrap());
        }
    }

    #[test]
    fn dump_defaults_skips_existing_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("prompts");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("summary.md"), "USER EDITED").unwrap();

        let report = dump_defaults(Some(&target.to_string_lossy()), false).unwrap();
        assert!(report.skipped.contains(&"summary".to_string()));
        assert_eq!(report.written.len(), PROMPT_NAMES.len() - 1);
        // The user's edited file is untouched.
        assert_eq!(
            std::fs::read_to_string(target.join("summary.md")).unwrap(),
            "USER EDITED"
        );
    }

    #[test]
    fn dump_defaults_force_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("prompts");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("summary.md"), "USER EDITED").unwrap();

        let report = dump_defaults(Some(&target.to_string_lossy()), true).unwrap();
        assert!(report.skipped.is_empty());
        assert_eq!(
            std::fs::read_to_string(target.join("summary.md")).unwrap(),
            SUMMARY_DEFAULT
        );
    }

    #[test]
    fn prompts_toml_block_lists_all_keys_under_dir() {
        let block = prompts_toml_block(std::path::Path::new("/tmp/p"));
        assert!(block.starts_with("[prompts]\n"));
        for name in PROMPT_NAMES {
            assert!(block.contains(&format!("{name} =")) || block.contains(&format!("{name}  ")));
            assert!(block.contains(&format!("/tmp/p/{}", prompt_filename(name))));
        }
    }
}
