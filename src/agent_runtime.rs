use async_trait::async_trait;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cli::{AcpArgs, AgentArgs, ChatArgs, SessionDaemonArgs};
use crate::{
    acp_cmd, agent, agent_cmd, agent_env, analytics, chat_cmd, config, paths, prompts, providers,
    safety, session_daemon, session_factory, session_store, tui,
};

fn try_build_provider(
    provider: &str,
    api_key: &str,
    base_url: &str,
    prompt_cache: bool,
    // #1107: bounded HTTP/SSE deadlines. Passed in rather than defaulted inside
    // each adapter so `[provider_timeouts]` in config.toml actually applies —
    // config that silently does nothing is worse than no config.
    timeouts: providers::ProviderTimeouts,
) -> Result<Box<dyn providers::LlmProvider>, String> {
    match provider {
        "openrouter" => providers::openrouter::OpenRouterProvider::new(
            api_key.to_string(),
            // Secondary providers may omit the base URL (multi-provider
            // support); unlike the other adapters OpenRouter's constructor
            // does not self-default.
            if base_url.trim().is_empty() {
                "https://openrouter.ai/api/v1".to_string()
            } else {
                base_url.to_string()
            },
        )
        .map(|p| {
            Box::new(p.with_prompt_cache(prompt_cache).with_timeouts(timeouts))
                as Box<dyn providers::LlmProvider>
        }),
        "anthropic" => {
            let mut p = providers::anthropic::AnthropicProvider::new(api_key.to_string())
                .with_prompt_cache(prompt_cache)
                .with_timeouts(timeouts);
            // Empty = keep the adapter's own default endpoint.
            if !base_url.trim().is_empty() {
                p = p.with_base_url(base_url.to_string());
            }
            Ok(Box::new(p))
        }
        "openai" => {
            providers::openai::OpenAiProvider::new(api_key.to_string(), base_url.to_string())
                .map(|p| Box::new(p.with_timeouts(timeouts)) as Box<dyn providers::LlmProvider>)
        }
        other => Err(format!(
            "unsupported provider: {other} (valid: openrouter, anthropic, openai)"
        )),
    }
}

/// Startup model discovery (operator request 2026-08-17): ask the configured
/// provider for its live model catalog instead of trusting a static snapshot.
/// Precedence: live catalog > configured `DAIMONOS_AGENT_MODELS` (the
/// fallback when the fetch fails, times out, or is disabled via
/// `DAIMONOS_AGENT_MODELS_DISCOVER=off`). The active model is always present
/// (prepended if missing) because the #1240 failover chain anchors on it.
/// Bounded at 5s so a slow provider can never stall startup.
async fn discover_models(
    llm: Option<&dyn providers::LlmProvider>,
    configured: &[String],
    effective_model: &str,
    discover_live: bool,
) -> Vec<String> {
    let mut models = match llm {
        Some(llm) if discover_live => {
            match tokio::time::timeout(std::time::Duration::from_secs(5), llm.list_models()).await {
                Ok(Some(live)) => {
                    tracing::info!(
                        target: "daimonos::agent_runtime",
                        event = "models_discovered",
                        count = live.len(),
                        "populated model list from the provider's live catalog"
                    );
                    live
                }
                _ => {
                    tracing::warn!(
                        target: "daimonos::agent_runtime",
                        event = "models_discovery_unavailable",
                        "provider model catalog unavailable; using configured DAIMONOS_AGENT_MODELS"
                    );
                    configured.to_vec()
                }
            }
        }
        _ => configured.to_vec(),
    };
    if !models.iter().any(|model| model == effective_model) {
        models.insert(0, effective_model.to_string());
    }
    models
}

/// `DAIMONOS_AGENT_MODELS_DISCOVER=off|false|no|0` skips the startup catalog
/// fetch (air-gapped setups, deterministic tests).
fn models_discovery_disabled() -> bool {
    std::env::var("DAIMONOS_AGENT_MODELS_DISCOVER")
        .map(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no")
                || v == "0"
        })
        .unwrap_or(false)
}

/// Build the session's provider handle: the primary adapter alone, or a
/// [`providers::router::MultiProvider`] when `agent.env` configures
/// secondary providers (`DAIMONOS_AGENT_<NAME>_API_KEY`). The router
/// dispatches per call by model, so every downstream consumer keeps seeing
/// one `dyn LlmProvider`.
fn try_build_session_provider(
    effective_provider: &str,
    api_key: &str,
    base_url: &str,
    prompt_cache: bool,
    secondaries: &[agent_env::SecondaryProvider],
    timeouts: providers::ProviderTimeouts,
) -> Result<Box<dyn providers::LlmProvider>, String> {
    let primary = try_build_provider(
        effective_provider,
        api_key,
        base_url,
        prompt_cache,
        timeouts,
    )?;
    // A secondary matching the (possibly --provider-overridden) primary is
    // redundant: the primary's credentials already serve those models.
    let secondaries: Vec<&agent_env::SecondaryProvider> = secondaries
        .iter()
        .filter(|s| s.name != effective_provider)
        .collect();
    if secondaries.is_empty() {
        return Ok(primary);
    }
    let mut adapters = vec![(effective_provider.to_string(), primary)];
    for s in secondaries {
        let adapter = try_build_provider(&s.name, &s.api_key, &s.base_url, prompt_cache, timeouts)
            .map_err(|e| format!("secondary provider {}: {e}", s.name))?;
        adapters.push((s.name.clone(), adapter));
    }
    tracing::info!(
        target: "daimonos::agent_runtime",
        event = "multi_provider",
        adapters = adapters.len(),
        "routing across multiple providers"
    );
    Ok(Box::new(providers::router::MultiProvider::new(adapters)))
}

fn build_provider(
    effective_provider: &str,
    agent: &agent_env::AgentEnv,
    timeouts: providers::ProviderTimeouts,
) -> anyhow::Result<Box<dyn providers::LlmProvider>> {
    try_build_session_provider(
        effective_provider,
        &agent.api_key,
        &agent.base_url,
        agent.prompt_cache,
        &agent.secondary_providers,
        timeouts,
    )
    .map_err(anyhow::Error::msg)
}

/// WP07 (FR-04, ADR-025): read and validate the controlled model profile from a
/// caller-owned JSON file. Returns a validated [`providers::ControlledProfile`]
/// or an error naming the option, the path, and the problem (e.g. the missing
/// required value). Reads configuration only — no credential or network.
fn load_controlled_profile(path: &Path) -> anyhow::Result<providers::ControlledProfile> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("--model-profile {}: {e}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("--model-profile {}: invalid JSON: {e}", path.display()))?;
    providers::ControlledProfile::from_json(&value)
        .map_err(|e| anyhow::anyhow!("--model-profile {}: {e}", path.display()))
}

fn resolve_thought_log_path(
    enabled: bool,
    override_path: Option<PathBuf>,
    home: Option<PathBuf>,
) -> anyhow::Result<Option<PathBuf>> {
    if !enabled {
        return Ok(None);
    }
    Ok(Some(match override_path {
        Some(path) => path,
        None => home
            .ok_or_else(|| anyhow::anyhow!("cannot resolve home directory for thought log"))?
            .join(".config")
            .join("daimonos")
            .join("thought-debug.log"),
    }))
}

#[allow(clippy::too_many_arguments)]
fn spawn_tui_controller(
    transport: crate::client_transport::UnixFrontendTransport,
    client_label: String,
    scrollback_entries: usize,
    event_queue_capacity: usize,
    reconnect_socket: PathBuf,
    max_frame_bytes: usize,
    reconnect_policy: crate::session_controller::ReconnectPolicy,
) -> crate::session_controller::SessionControllerHandle {
    let reconnect_factory: crate::session_controller::ReconnectFactory<
        crate::client_transport::UnixFrontendTransport,
    > = Arc::new(move || {
        let socket_path = reconnect_socket.clone();
        Box::pin(async move {
            let stream = tokio::net::UnixStream::connect(&socket_path)
                .await
                .map_err(crate::client_transport::TransportError::Io)?;
            crate::client_transport::UnixFrontendTransport::new(
                stream,
                format!("session daemon {}", socket_path.display()),
                max_frame_bytes,
            )
            .map_err(crate::session_client::SessionClientError::from)
        })
    });
    crate::session_controller::SessionControllerHandle::spawn_with_reconnect(
        transport,
        crate::session_protocol::ClientInfo {
            id: "tui".to_string(),
            kind: crate::session_protocol::ClientKind::Terminal,
            label: client_label,
        },
        vec![
            crate::session_protocol::ClientCapability::Observe,
            crate::session_protocol::ClientCapability::Prompt,
            crate::session_protocol::ClientCapability::Configure,
            crate::session_protocol::ClientCapability::Interrupt,
            crate::session_protocol::ClientCapability::Stop,
            crate::session_protocol::ClientCapability::ApproveOnce,
            crate::session_protocol::ClientCapability::ApproveAlways,
        ],
        scrollback_entries,
        event_queue_capacity,
        event_queue_capacity,
        reconnect_policy,
        reconnect_factory,
    )
}

/// WP17 (FR-15): enforce the self-contained full-schema contract before any
/// model request on a model-running frontend (ADR-030). When the opt-in
/// full-schema mode is on, validate the model-facing tool catalog offline; an
/// unusable schema (external reference, recursion, invalid 2020-12, or a
/// cross-tool definition-name collision) refuses the run with reason
/// `schema_unusable` (exit 2) *before* the first request, so no frontend
/// silently ignores the option. Default off makes this a no-op, leaving the
/// terse/lazy frontends unchanged. Context:
/// docs/adr/030-self-contained-full-schemas.md.
fn enforce_full_schema_contract(cfg: &config::Config, workspace: &Path) {
    if !config::effective_full_tool_schemas(cfg) {
        return;
    }
    let confined = cfg.filesystem_authority.is_some();
    // Merge of WP06 and WP17 (#1575): `active_schemas_for_policy` takes the tool
    // allowlist policy since WP06. This check validates the catalog that the
    // frontend offers the model, so it builds the policy the same way as the
    // frontends do (`ToolPolicy::from_config`). A tool that the allowlist
    // removes is not offered, and it is not validated here.
    let policy = crate::run_policy::ToolPolicy::from_config(cfg.tool_allowlist.as_ref());
    let schemas = crate::tool_facade::active_schemas_for_policy(
        workspace,
        &cfg.prompts.resolved_tool_descriptions,
        confined,
        &policy,
    );
    // Native tools are OWNED definitions (S3 / D39): they participate in the
    // cross-tool collision namespace.
    let entries: Vec<crate::schema_contract::CatalogSchema> = schemas
        .iter()
        .map(|schema| crate::schema_contract::CatalogSchema {
            tool: schema.name.as_str(),
            schema: &schema.input_schema,
            owned: true,
        })
        .collect();
    if let Err(error) = crate::schema_contract::ValidatedToolSchema::validate_catalog(&entries) {
        eprintln!(
            "{}",
            serde_json::json!({"error": {
                "code": "run_configuration_invalid",
                "reason": error.reason(),
                "message": error.to_string()
            }})
        );
        std::process::exit(2);
    }
}

pub async fn run_agent(
    args: AgentArgs,
    workspace: &Path,
    cfg: Arc<config::Config>,
    token_log: Option<PathBuf>,
    explicit_config_path: Option<PathBuf>,
    explicit_agent_instructions: Option<PathBuf>,
    analytics_off: bool,
) -> anyhow::Result<()> {
    enforce_full_schema_contract(&cfg, workspace);
    let AgentArgs {
        task,
        interactive,
        no_color,
        print,
        model,
        provider,
        dry_run,
        agent_env,
        debug_thoughts,
        debug_thoughts_path,
        model_profile,
        final_output,
        capability_probe_payload,
        worker_config,
        output,
        oneshot_session_id,
        resume,
        handoff,
    } = args;
    // WP09 (FR-04 reqs 14-17, ADR-027): the capability probe requires FR-01
    // structured final output AND a complete controlled model profile (PM
    // answer A-to-Q-FR-04-2 / reviewer-runtime INTERFACES.md). Refuse at
    // startup, naming the offending option, before any model request — on
    // every agent mode that accepts the flag (print, dry-run, the interactive
    // fallback). Chat/ACP/session-daemon never carry this agent-only flag, so
    // clap already rejects it there as an unexpected argument.
    if capability_probe_payload.is_some() {
        if final_output.is_none() {
            emit_run_configuration_invalid(
                "capability_probe_requires_final_output",
                "--capability-probe-payload requires --final-output (FR-01 structured final output)",
            );
        }
        if model_profile.is_none() {
            emit_run_configuration_invalid(
                "capability_probe_requires_model_profile",
                "--capability-probe-payload requires --model-profile (controlled model transport)",
            );
        }
    }
    // WP07 (FR-04): validate the controlled model profile before any work, in
    // every mode. A partial profile fails here naming the missing value(s);
    // this validates configuration only and reads no credential or network.
    let controlled_profile = match &model_profile {
        Some(path) => Some(load_controlled_profile(path)?),
        None => None,
    };
    let session_request = oneshot_session_id
        .map(crate::oneshot_session::SessionRequest::Start)
        .or(resume.map(crate::oneshot_session::SessionRequest::Resume));
    // One-shot sessions exist only in the print path below. They are not sent
    // to the session daemon and are not a part of its launch identity
    // (`session_bootstrap`): the options conflict with `--interactive`.
    if let Some(request) = &session_request {
        // ADR-036: a bad id is refused before any store or provider access.
        crate::oneshot_session::validate_id(request.id())?;
    }
    let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    // Pre-resolution intent capture: the operator asked for interactive but
    // no TTY is attached. Only the Print fallback's require_agent_task error
    // text consumes this, to explain why a task argument became mandatory.
    let interactive_fell_back = interactive && !print && !dry_run && !tty;
    let mode = tui::resolve_agent_mode(interactive, print, dry_run, tty);
    // Fresh-session handoffs (ADR-009 amendment): the handoff body becomes the
    // task, so print, dry-run, and the interactive TUI all start from it.
    // Dry-run previews it without claiming.
    let task = match handoff {
        Some(raw) => Some(
            crate::handoff_start::resolve_task(
                &cfg,
                workspace,
                &raw,
                mode == tui::AgentMode::DryRun,
            )
            .await?,
        ),
        None => task,
    };
    let thought_log = if let Some(authority) = &cfg.state_authority {
        if debug_thoughts {
            let path = debug_thoughts_path
                .unwrap_or_else(|| cfg.logging.resolved_directory().join("thought-debug.log"));
            Some(authority.explicit_destination("--debug-thoughts-path", &path)?)
        } else {
            None
        }
    } else {
        resolve_thought_log_path(
            debug_thoughts,
            debug_thoughts_path,
            crate::paths::home_dir(),
        )?
    };

    struct DryRunProvider;
    #[async_trait]
    impl providers::LlmProvider for DryRunProvider {
        async fn complete(
            &self,
            _: &providers::Context,
            _: &providers::CompleteOpts,
        ) -> providers::LlmResponse {
            unreachable!("complete() called in dry-run mode")
        }
    }

    if mode == tui::AgentMode::DryRun {
        let task = require_agent_task(task, mode, false)?;
        let args = agent_cmd::AgentCmdArgs {
            task,
            model,
            dry_run: true,
            safety: None,
            analytics: None,
            token_log,
            thought_log: None,
            // Dry-run never calls the provider and does not load the agent env,
            // so effort is immaterial here; use the default.
            thinking: providers::ThinkingLevel::default(),
            audit: None,
            // WP05: dry-run never runs the loop, so final-output is inert here.
            final_output: None,
            final_output_sink: None,
            // WP09: dry-run never contacts a provider, so no probe is sent.
            capability_probe: None,
            capability_probe_sink: None,
            // WP10: dry-run never runs the loop; worker-only is inert here and
            // the flag is refused in dry-run at parse anyway (clap conflict).
            worker_config: None,
        };
        let result = agent_cmd::run_agent(
            &DryRunProvider,
            workspace,
            cfg,
            args,
            &mut std::io::stdout(),
        )
        .await?;
        check_agent_result(&result)?;
        return Ok(());
    }

    if mode == tui::AgentMode::Interactive {
        let bootstrap_agent_env = if cfg.filesystem_authority.is_some() {
            Some(agent_env.as_deref().or(cfg.caller_agent_env.as_deref()).ok_or_else(|| {
                anyhow::anyhow!("agent config: set --agent-env or DAIMONOS_AGENT_ENV with --confine-paths")
            })?)
        } else {
            agent_env.as_deref()
        };
        let socket_path = cfg.session.resolved_socket_path(workspace);
        let confine_reference = cfg
            .filesystem_authority
            .as_ref()
            .map(|authority| authority.bootstrap_reference());
        let confine_identity = cfg
            .filesystem_authority
            .as_ref()
            .map(|authority| authority.bootstrap_identity())
            .transpose()
            .map_err(|error| anyhow::anyhow!("{}: {}", error.code, error.message))?;
        let bootstrap = crate::session_bootstrap::connect_or_spawn(
            &crate::session_bootstrap::BootstrapOptions {
                // FR-19 (WP18, ADR-031): carry the caller's budget into the
                // daemon launch identity so an interactive session enforces it
                // and an attach cannot silently downgrade it.
                tool_budget: cfg.tool_budget,
                workspace,
                config_path: explicit_config_path.as_deref(),
                state_dir: cfg
                    .state_authority
                    .as_ref()
                    .map(|authority| authority.root()),
                agent_instructions: explicit_agent_instructions.as_deref(),
                confine_reference: confine_reference.as_deref(),
                confine_identity: confine_identity.as_deref(),
                ignore_config_files: cfg.discovery_policy.is_explicit_only(),
                analytics_off,
                // WP14: carry the independent no-follow option to the daemon.
                no_follow: cfg
                    .filesystem_authority
                    .as_ref()
                    .is_some_and(|authority| authority.no_follow()),
                debug_tokens: token_log.is_some(),
                // FR-07 (R4): read-only is part of the daemon identity so a
                // read-only client spawns a read-only daemon and refuses to
                // attach to one started without it.
                workspace_read_only: cfg.workspace_read_only,
                // FR-02 (WP06): the allowlist is part of the daemon identity so
                // an allowlisted client spawns an allowlisted daemon and refuses
                // to attach to one started without the same selection.
                tool_allowlist: cfg.tool_allowlist_path.as_deref(),
                socket_path: &socket_path,
                provider: provider.as_deref(),
                model: model.as_deref(),
                agent_env: bootstrap_agent_env,
                max_frame_bytes: cfg.session.max_frame_bytes,
                timeout: std::time::Duration::from_secs(cfg.session.bootstrap_timeout_secs),
                retry_interval: std::time::Duration::from_millis(
                    cfg.session.bootstrap_retry_interval_ms,
                ),
                // WP17 (FR-15): carry the full-schema mode into the daemon launch
                // identity so an attach cannot silently downgrade it.
                full_tool_schemas: crate::config::effective_full_tool_schemas(&cfg),
                read_sha256: cfg.read_sha256,
            },
        )
        .await?;
        match bootstrap.launch_identity {
            crate::session_bootstrap::LaunchIdentity::NotRequested
            | crate::session_bootstrap::LaunchIdentity::Matched => {}
            crate::session_bootstrap::LaunchIdentity::Mismatched => {
                anyhow::bail!(
                    "explicit config/provider/agent-env/state/confinement selection differs from the running \
                     session daemon; restart the daemon with the requested selection"
                );
            }
            crate::session_bootstrap::LaunchIdentity::Unavailable => {
                anyhow::bail!(
                    "the running session daemon does not publish a comparable launch identity; \
                     restart it with this daimonos version before applying explicit \
                     config/provider/agent-env/state/confinement selection"
                );
            }
        }
        let reconnect_policy = crate::session_controller::ReconnectPolicy {
            attempts: cfg.session.reconnect_attempts,
            initial_backoff: std::time::Duration::from_millis(
                cfg.session.reconnect_initial_backoff_ms,
            ),
            max_backoff: std::time::Duration::from_millis(cfg.session.reconnect_max_backoff_ms),
        };
        let client_label = format!("terminal {}", workspace.display());
        let controller = spawn_tui_controller(
            bootstrap.transport,
            client_label.clone(),
            cfg.tui.scrollback_entries,
            cfg.session.event_queue_capacity,
            socket_path.clone(),
            cfg.session.max_frame_bytes,
            reconnect_policy,
        );
        let switch_socket = socket_path.clone();
        let switch_scrollback = cfg.tui.scrollback_entries;
        let switch_event_capacity = cfg.session.event_queue_capacity;
        let switch_max_frame = cfg.session.max_frame_bytes;
        let switch_label = client_label;
        let controller_factory: crate::tui::ControllerFactory = Arc::new(move || {
            let socket_path = switch_socket.clone();
            let client_label = switch_label.clone();
            Box::pin(async move {
                let stream = tokio::net::UnixStream::connect(&socket_path).await?;
                let transport = crate::client_transport::UnixFrontendTransport::new(
                    stream,
                    format!("session daemon {}", socket_path.display()),
                    switch_max_frame,
                )?;
                Ok(spawn_tui_controller(
                    transport,
                    client_label,
                    switch_scrollback,
                    switch_event_capacity,
                    socket_path,
                    switch_max_frame,
                    reconnect_policy,
                ))
            })
        });
        return tui::run_tui(
            controller,
            tui::TuiOptions {
                initial_prompt: task,
                no_color,
                model_override: model,
                history_entries: cfg.tui.history_entries,
                command_timeout: std::time::Duration::from_secs(
                    cfg.session.client_command_timeout_secs,
                ),
                controller_factory: Some(controller_factory),
                switch_policy: crate::tui::SwitchPolicy {
                    retry_attempts: cfg.session.switch_attach_retry_attempts,
                    retry_backoff: std::time::Duration::from_millis(
                        cfg.session.switch_attach_retry_backoff_ms,
                    ),
                },
            },
        )
        .await;
    }

    let task = if mode == tui::AgentMode::Print {
        Some(require_agent_task(task, mode, interactive_fell_back)?)
    } else {
        task
    };
    // WP05 (ADR-024) CI-1: resolve and validate the explicit final-output
    // control file BEFORE the agent env file is read. INTERFACES.md startup
    // order resolves explicit control files (step 3) ahead of environment
    // mutation / implicit reads, so a config error exits 2, an unusable or
    // external-reference schema exits 20 with the final-output error shape, and
    // a final-tool name that collides with a registered tool exits 2
    // (tool_name_collision) — all fail-closed before a single model request and
    // regardless of whether an agent env file exists on the host.
    let final_output_runtime = match &final_output {
        Some(path) => {
            let spec = match crate::structured_output::load_control(
                path,
                config::effective_full_tool_schemas(&cfg),
            ) {
                Ok(spec) => spec,
                Err(startup) => emit_final_output_startup_error(startup),
            };
            let collides = crate::tool_facade::active_schemas_for_policy(
                workspace,
                &cfg.prompts.resolved_tool_descriptions,
                cfg.filesystem_authority.is_some(),
                // Final-output name-collision check needs the FULL native
                // catalog, independent of any --tool-allowlist.
                &crate::run_policy::ToolPolicy::unrestricted(),
            )
            .iter()
            .any(|schema| schema.name.as_str() == spec.tool_name());
            if collides {
                emit_final_output_startup_error(
                    crate::structured_output::FinalOutputStartupError {
                        exit_code: 2,
                        message: Some(format!(
                            "final-output control file: tool_name '{}' collides with a registered tool (tool_name_collision)",
                            spec.tool_name()
                        )),
                        json: None,
                    },
                );
            }
            let sink = std::sync::Arc::new(std::sync::Mutex::new(None));
            Some((std::sync::Arc::new(spec), sink))
        }
        None => None,
    };
    // WP09 (ADR-027): load and LOCALLY validate the caller's minimal probe
    // payload before any model request. The earlier refusal guarantees the
    // probe is reachable only with --final-output present, so a final spec
    // exists here. An unreadable, non-JSON, or schema-invalid payload is a
    // caller configuration error (exit 2), not a model failure.
    let capability_probe_payload_value = match (&capability_probe_payload, &final_output_runtime) {
        (Some(path), Some((spec, _))) => match crate::capability_probe::load_payload(path, spec) {
            Ok(value) => Some(value),
            Err(message) => {
                emit_run_configuration_invalid("capability_probe_payload_invalid", &message)
            }
        },
        _ => None,
    };
    // WP09 (ADR-027): assemble the probe materials from the run's controlled
    // profile while it is still in scope. `request_retries` is forced to 0 so
    // the probe is exactly one attempt regardless of the run's retry setting.
    // The credential comes from the profile's named variable (the same single
    // source as the run provider); when it is unset or empty the probe is not
    // built and the provider construction below produces the canonical error.
    let (capability_probe, capability_probe_sink) =
        match (&capability_probe_payload_value, &controlled_profile) {
            (Some(payload), Some(profile)) => match std::env::var(&profile.spec.credential_env) {
                Ok(credential) if !credential.trim().is_empty() => {
                    let mut request = profile.request.clone();
                    request.request_retries = 0;
                    let probe = crate::capability_probe::ProbeSpec {
                        spec: profile.spec.clone(),
                        request,
                        credential,
                        payload: payload.clone(),
                    };
                    let sink = std::sync::Arc::new(std::sync::Mutex::new(None));
                    (Some(probe), Some(sink))
                }
                _ => (None, None),
            },
            _ => (None, None),
        };
    // WP10 (FR-05, ADR-028) startup ordering: resolve and validate the explicit
    // worker control file BEFORE the agent env file is read (INTERFACES.md
    // step 3: explicit control files precede environment mutation / implicit
    // reads). A malformed or empty document fails the run at startup
    // (run_configuration_invalid) — fail-closed, before any model request or
    // worker launch. Worker discovery itself happens in the loop builder, once,
    // before the catalog freeze.
    // A malformed/unreadable/empty worker control file is a configuration
    // fault: emit the reviewed `run_configuration_invalid` JSON and exit 2
    // (INTERFACES.md exit table), never generic anyhow exit 1.
    let worker_config_runtime = match &worker_config {
        Some(path) => {
            let invalid = |reason: &str, detail: String| -> ! {
                eprintln!(
                    "{}",
                    serde_json::json!({"error": {
                        "code": "run_configuration_invalid",
                        "reason": reason,
                        "message": format!("--worker-config {}: {detail}", path.display()),
                    }})
                );
                std::process::exit(2);
            };
            let content = match std::fs::read_to_string(path) {
                Ok(content) => content,
                Err(error) => invalid("worker_config_unreadable", error.to_string()),
            };
            match crate::worker_runtime::WorkerConfig::parse(&content) {
                Ok(config) => Some(std::sync::Arc::new(config)),
                Err(error) => invalid("worker_config_invalid", error),
            }
        }
        None => None,
    };
    // FR-19 (WP18, ADR-031): a cooperative tool budget is installed at THIS
    // process's dispatch seams, but worker-routed tool calls execute inside a
    // separate worker process the parent budget never observes — the deadline
    // cannot stop that owned work and its input cannot be accounted. Rather
    // than silently ignore a budget option in worker mode (the frontend rule
    // forbids a silent drop), refuse the budgeted worker route at startup, the
    // same fail-closed class as `reject_credential_disclosure`
    // (ADR-031 "refuse enabled-but-unenforceable"; the INTERFACES worker rule).
    // A default-off budget leaves worker mode exactly unchanged.
    if worker_config_runtime.is_some() && cfg.tool_budget.any_enabled() {
        emit_run_configuration_invalid(
            "tool_budget_worker_unenforceable",
            "a tool budget (--tool-timeout-ms/--tool-input-bytes/--tool-max-entries) \
             cannot be enforced across the worker boundary: worker-routed tool calls \
             run in a separate process, so the deadline cannot stop that work and the \
             input cannot be accounted. Remove the budget option or --worker-config.",
        );
    }
    let agent = load_agent_env(agent_env, &cfg)?;
    let cfg = with_skill_dir(cfg, &agent)?;
    let effective_provider = provider.unwrap_or_else(|| agent.provider.clone());
    // An explicit --model. The model of the agent env file is a default, not
    // a request, so a resume does not compare it with the saved model.
    let explicit_model = model.clone();
    // ADR-036 with WP07: under a controlled profile, the JSON result document
    // names the provider label of the profile, not the agent env provider.
    let report_provider = controlled_profile
        .as_ref()
        .map(|profile| profile.spec.provider_label.clone())
        .unwrap_or_else(|| effective_provider.clone());
    // WP10 (R1, ADR-028): capture the resolved model credential BEFORE the
    // provider consumes it, so a worker whose explicit env value or argv entry
    // discloses it can be refused before any worker launches. Default provider:
    // the agent env `DAIMONOS_AGENT_API_KEY`. Controlled profile (WP07): the
    // value of its named credential variable.
    let model_credential: Option<String> = match &controlled_profile {
        Some(profile) => std::env::var(&profile.spec.credential_env).ok(),
        None => Some(agent.api_key.clone()),
    };
    // WP07 (FR-04): when a controlled profile is set it is the SOLE source of
    // the provider/model/credential; every completion routes through the opt-in
    // controlled transport. Otherwise legacy provider construction is unchanged.
    let (effective_model, llm): (String, Box<dyn providers::LlmProvider>) =
        if let Some(profile) = controlled_profile {
            let controlled_model = profile.spec.model.clone();
            let provider = providers::router::ControlledProvider::from_profile(profile)
                .map_err(anyhow::Error::msg)?;
            (controlled_model, Box::new(provider))
        } else {
            (
                model.unwrap_or_else(|| agent.model.clone()),
                build_provider(
                    &effective_provider,
                    &agent,
                    providers::ProviderTimeouts::from_config(&cfg.provider_timeouts),
                )?,
            )
        };
    let analytics_store = if cfg.analytics.enabled {
        let db_path = cfg.analytics.resolved_db_path();
        match analytics::AnalyticsStore::open_async(&db_path, cfg.analytics.retention_days).await {
            Ok(store) => Some(Arc::new(store)),
            Err(error) if cfg.state_authority.is_some() => {
                return Err(anyhow::anyhow!(
                    "selected state analytics is unusable: {error}"
                ));
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let task = require_agent_task(task, mode, false)?;
    let approve_fn = if agent.approval_mode == "auto" {
        None
    } else {
        Some(safety::SafetyPolicy::stdin_approve_fn())
    };
    let safety = safety_policy(&agent, &cfg, approve_fn)?;
    // WP10 (R1, ADR-028 Decision; D33/K2): refuse a worker whose explicit `env`
    // value or `args` entry discloses the resolved model credential. This is a
    // pure configuration refusal that needs NO runtime state, so it runs BEFORE
    // the audit opens — like every other exit-2 configuration refusal it then
    // leaves no audit file (never a lone `run_start`). Fail-closed before any
    // worker launches (discovery happens inside run_agent): exit 2 with a named
    // reason whose text never contains the credential value.
    if let (Some(config), Some(credential)) = (&worker_config_runtime, &model_credential) {
        if let Err(reason) = config.reject_credential_disclosure(std::slice::from_ref(credential)) {
            eprintln!(
                "{}",
                serde_json::json!({"error": {
                    "code": "run_configuration_invalid",
                    "reason": "worker_credential_disclosure",
                    "message": reason,
                }})
            );
            std::process::exit(2);
        }
    }
    // WP08 (ADR-026): open the caller-requested audit sink immediately before
    // the first model request. A failure to open (or to write the `run_start`
    // event) is a required-audit failure that aborts the run with exit 23,
    // before any provider call — distinct from OTLP's fail-open policy.
    let audit = open_run_audit(
        &cfg,
        &effective_provider,
        &effective_model,
        &agent,
        workspace,
    );
    let args = agent_cmd::AgentCmdArgs {
        task,
        model: Some(effective_model),
        dry_run: false,
        safety: Some(safety),
        analytics: analytics_store,
        token_log,
        thought_log,
        thinking: agent.thinking.clone(),
        audit: audit.clone(),
        final_output: final_output_runtime
            .as_ref()
            .map(|(spec, _)| std::sync::Arc::clone(spec)),
        final_output_sink: final_output_runtime
            .as_ref()
            .map(|(_, sink)| std::sync::Arc::clone(sink)),
        capability_probe,
        capability_probe_sink: capability_probe_sink.clone(),
        worker_config: worker_config_runtime.clone(),
    };
    // The endpoints that `build_provider` uses: the primary base URL and each
    // secondary provider that is not the selected provider.
    let endpoint = crate::oneshot_session::endpoint_digest(
        &agent.base_url,
        agent
            .secondary_providers
            .iter()
            .filter(|secondary| secondary.name != effective_provider)
            .map(|secondary| (secondary.name.as_str(), secondary.base_url.as_str())),
    );
    let session = match session_request {
        Some(request) => {
            let session = open_oneshot_session(&cfg, request)?;
            session.check_overrides(explicit_model.as_deref(), &effective_provider, &endpoint)?;
            Some(session)
        }
        None => None,
    };
    let options = agent_cmd::RunOptions {
        provider: report_provider,
        output,
        session,
        prompt_cache: agent.prompt_cache,
        endpoint,
    };
    // WP08 (R2, ADR-026): the terminal `run_end` audit event must be written —
    // and any required-audit write failure surfaced as exit 23 — BEFORE the
    // run's assistant output reaches stdout, so a finish-time audit failure can
    // never leave a published "success" that the record does not cover. When
    // audit is enabled the output is buffered and flushed only after
    // `finalize_run_audit` succeeds; with audit off the path is byte-identical
    // to before (direct stdout).
    let result = if let Some(audit) = &audit {
        use std::io::Write as _;
        let mut buffer: Vec<u8> = Vec::new();
        let result =
            agent_cmd::run_agent_with(llm.as_ref(), workspace, cfg, args, options, &mut buffer)
                .await;
        // WP09 (G1): peek (not take) the probe verdict so the terminal audit
        // record agrees with the process exit that `emit_probe_outcome` will
        // produce below; `emit_probe_outcome` still consumes the sink after.
        let probe_verdict = capability_probe_sink
            .as_ref()
            .and_then(|s| s.lock().unwrap_or_else(|e| e.into_inner()).clone());
        // WP09 (G2): peek (not take) the final-output verdict for the same
        // single-source reconciliation; `emit_final_output_outcome` takes it
        // after the buffer flush below.
        let final_verdict = final_output_runtime
            .as_ref()
            .and_then(|(_, sink)| sink.lock().unwrap_or_else(|e| e.into_inner()).clone());
        finalize_run_audit(
            audit,
            &result,
            probe_verdict.as_ref(),
            final_verdict.as_ref(),
        );
        let mut stdout = std::io::stdout();
        stdout.write_all(&buffer)?;
        stdout.flush()?;
        result
    } else {
        agent_cmd::run_agent_with(
            llm.as_ref(),
            workspace,
            cfg,
            args,
            options,
            &mut std::io::stdout(),
        )
        .await
    };
    // WP10 (FR-05, ADR-028): a required worker failure (initialization, call,
    // liveness, or teardown) ends the run with the reviewed `worker_unavailable`
    // exit 22 (INTERFACES.md exit table) — never generic anyhow exit 1, and
    // never a local fallback. This also covers the model-side final-output
    // contract: a lost worker takes precedence over the final-output mapping.
    if worker_config_runtime.is_some() {
        exit_on_config_invalid(&result);
        exit_on_worker_failure(&result);
    }
    let result = result?;
    // WP09 (FR-04, ADR-027): a failed capability probe is terminal and precedes
    // any final-output decision (the agent loop never ran after a failed
    // probe). Emit the distinct `model_unsupported` exit (21) here, before the
    // final-output outcome is considered.
    if let Some(sink) = &capability_probe_sink {
        emit_probe_outcome(sink);
    }
    // WP05 (ADR-024): map the terminal final-output decision to the reviewed
    // stdout/stderr + exit-code contract. Diverges (process::exit) when active.
    if let Some((_, sink)) = &final_output_runtime {
        emit_final_output_outcome(sink);
    }
    check_agent_result(&result)
}

/// Build the `run_start` metadata from the default-provider agent configuration
/// and open the audit sink. Returns `None` when `--audit-path` is absent.
/// Unavailable metadata (e.g. `wire`, which WP07 controlled transport supplies)
/// is explicit, never invented (ADR-026).
fn open_run_audit(
    cfg: &config::Config,
    effective_provider: &str,
    effective_model: &str,
    agent: &agent_env::AgentEnv,
    workspace: &Path,
) -> Option<Arc<crate::run_audit::RunAudit>> {
    let path = cfg.audit_path.as_ref()?;
    let meta = crate::run_audit::RunAuditMeta {
        provider_label: Some(effective_provider.to_string()),
        requested_model: Some(effective_model.to_string()),
        base_url_host: crate::run_audit::base_url_host(&agent.base_url),
        // `wire` is a WP07 controlled-transport concept; the default provider
        // does not expose it. Recorded as explicit-unavailable (pending hook).
        wire: None,
        // The NAME of the credential variable, never its value.
        credential_env: Some("DAIMONOS_AGENT_API_KEY".to_string()),
        effective_allowlist: (!agent.allowed_commands.is_empty())
            .then(|| agent.allowed_commands.clone()),
        effective_root: Some(workspace.display().to_string()),
        workspace_read_only: cfg.workspace_read_only,
    };
    let limits = crate::run_audit::AuditLimits {
        max_event_bytes: cfg.reviewer.audit.max_event_bytes,
        max_events: cfg.reviewer.audit.max_events,
    };
    let run_id = analytics::read_agent_session_id_env().unwrap_or_else(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("run-{}-{}", std::process::id(), nanos)
    });
    match crate::run_audit::RunAudit::open(path, run_id, limits, &meta) {
        Ok(audit) => Some(Arc::new(audit)),
        Err(failure) => {
            eprintln!("{}", failure.diagnostic_json());
            std::process::exit(failure.exit_code());
        }
    }
}

/// Write the terminal `run_end` event before the frontend reports success, and
/// convert a mid-run or terminal audit-write failure into exit 23 (fail-closed,
/// ADR-026). The original run failure code is preserved as secondary metadata.
/// Map one agent result to the terminal `(status, exit_code)` recorded in
/// `run_end`. This is the SINGLE source for both the audit's terminal record
/// and the process exit (R7): `check_agent_result` fails the process only when
/// the run stopped with `StopReason::Error` (exit 1) and otherwise exits 0, so
/// the recorded `exit_code` and the process return code always agree, while the
/// `status` string still reflects a non-`EndTurn` ending (e.g. a turn/token
/// limit) instead of a bare "ok".
fn run_terminal_status(
    result: &anyhow::Result<agent::AgentResult>,
    probe: Option<&crate::capability_probe::ProbeOutcome>,
    final_output: Option<&crate::structured_output::FinalOutputOutcome>,
) -> (&'static str, i32) {
    // D33/K1: a typed post-discovery configuration refusal records the reviewed
    // `run_configuration_invalid` exit 2 (the process exits 2 via
    // `exit_on_config_invalid`). This precedes every other verdict below, as the
    // process-exit order in `run_agent_print` does (config, worker, probe,
    // final-output), so the `run_end` record and the process code always agree.
    if matches!(result, Ok(r) if r.config_invalid.is_some()) {
        return ("run_configuration_invalid", 2);
    }
    // WP10 (FR-05, R7, D33/K3): a required-worker failure — the in-run TYPED
    // `worker_lost` flag OR an initialization `Err` that run_agent returns with
    // our own `worker_unavailable` prefix — records the reviewed
    // `worker_unavailable` exit 22, from the SAME classifier (`worker_failure`)
    // the process exit uses, so the record and the exit always agree (never a
    // recorded `error`/1 while the process exits 22).
    if worker_failure(result).is_some() {
        return (crate::worker_runtime::WORKER_UNAVAILABLE, 22);
    }
    // WP09 (G1, FR-04/ADR-027): a failed capability probe is terminal and the
    // process exits 21 (`model_unsupported`) via `emit_probe_outcome`. The
    // terminal `run_end` record must agree, so the probe verdict is consulted
    // here — the single source for both the audit record and the process exit
    // — before the stop-reason mapping below. (Precedes final-output: the loop
    // never ran after a failed probe; matches the process-exit order.)
    if let Some(crate::capability_probe::ProbeOutcome::ModelUnsupported { .. }) = probe {
        return ("model_unsupported", 21);
    }
    // WP09 (G2, ADR-024/026): when final-output mode carries a terminal verdict,
    // the process diverges via `emit_final_output_outcome` (exit 20/24/0). The
    // run_end record must carry the same exit code, so the final-output verdict
    // is the single source here too, ahead of the stop-reason mapping.
    if let Some(outcome) = final_output {
        use crate::structured_output::FinalOutputOutcome;
        return match outcome {
            FinalOutputOutcome::Success(_) => ("ok", 0),
            FinalOutputOutcome::Failure(_) => ("structured_output_failed", 20),
            FinalOutputOutcome::RequestLimit(_) => ("model_request_limit", 24),
        };
    }
    match result {
        Ok(r) => match r.stop_reason {
            providers::StopReason::EndTurn | providers::StopReason::ToolUse => ("ok", 0),
            providers::StopReason::MaxTokens => ("max_tokens", 0),
            providers::StopReason::Refusal => ("refusal", 0),
            providers::StopReason::Aborted => ("aborted", 0),
            providers::StopReason::Error => ("error", 1),
        },
        Err(_) => ("error", 1),
    }
}

/// WP10 (R7, D33/K3): classify a terminal result as a required-worker failure,
/// returning the operator-facing message when it is. TWO shapes map here: the
/// in-run TYPED `worker_lost` flag (never a substring of `error_message`, which
/// can carry tool/model content), and an initialization `Err` that `run_agent`
/// returns as the TYPED `worker_runtime::WorkerInitError` (R1) — DOWNCAST here,
/// never matched by a substring of the anyhow message, so an unrelated error
/// whose text merely contains the token is NOT a worker verdict. This is the
/// SINGLE classifier shared by
/// `run_terminal_status` (the audit `run_end`) and `exit_on_worker_failure`
/// (the process exit), so the recorded exit_code and the process code always
/// agree on the reviewed `worker_unavailable` exit 22.
fn worker_failure(result: &anyhow::Result<agent::AgentResult>) -> Option<String> {
    match result {
        Err(error) => error
            .downcast_ref::<crate::worker_runtime::WorkerInitError>()
            .map(|typed| typed.to_string()),
        Ok(run) if run.worker_lost => Some(
            run.error_message
                .clone()
                .unwrap_or_else(|| crate::worker_runtime::WORKER_UNAVAILABLE.to_string()),
        ),
        Ok(_) => None,
    }
}

/// WP10 (FR-05, ADR-028): if the terminal run outcome is a required-worker
/// failure (see `worker_failure`), emit the reviewed `worker_unavailable` JSON
/// and exit 22 (INTERFACES.md exit table). Otherwise return so normal handling
/// (final-output/exit) proceeds. Diverges on a worker failure.
fn exit_on_worker_failure(result: &anyhow::Result<agent::AgentResult>) {
    if let Some(message) = worker_failure(result) {
        eprintln!(
            "{}",
            serde_json::json!({"error": {
                "code": crate::worker_runtime::WORKER_UNAVAILABLE,
                "message": message,
            }})
        );
        std::process::exit(22);
    }
}

/// WP10 (D33/K1, ADR-026): if the terminal run outcome carries a typed
/// post-discovery configuration refusal (e.g. an allowlist entry served by no
/// worker), emit the reviewed `run_configuration_invalid` JSON and exit 2. The
/// matching `run_end` was already written by the single terminal source
/// (`finalize_run_audit`/`run_terminal_status`); this only prints and exits, so
/// the audit is never a lone `run_start`. Diverges on a config refusal.
fn exit_on_config_invalid(result: &anyhow::Result<agent::AgentResult>) {
    if let Ok(run) = result {
        if let Some(verdict) = &run.config_invalid {
            eprintln!(
                "{}",
                serde_json::json!({"error": {
                    "code": "run_configuration_invalid",
                    "reason": verdict.reason,
                    "message": verdict.message,
                }})
            );
            std::process::exit(2);
        }
    }
}

fn finalize_run_audit(
    audit: &Arc<crate::run_audit::RunAudit>,
    result: &anyhow::Result<agent::AgentResult>,
    probe: Option<&crate::capability_probe::ProbeOutcome>,
    final_output: Option<&crate::structured_output::FinalOutputOutcome>,
) {
    // A mid-run write failure already poisoned the sink; surface it first.
    if let Some(failure) = audit.take_failure() {
        eprintln!("{}", failure.diagnostic_json());
        std::process::exit(failure.exit_code());
    }
    let (status, exit_code) = run_terminal_status(result, probe, final_output);
    let secondary = matches!(result, Ok(r) if r.stop_reason == providers::StopReason::Error)
        .then_some("provider_error");
    if let Err(mut failure) = audit.finish(status, exit_code, None) {
        if let Some(code) = secondary {
            failure = failure.with_secondary(code);
        }
        eprintln!("{}", failure.diagnostic_json());
        std::process::exit(failure.exit_code());
    }
}

/// Claim a named one-shot session in its own store (ADR-036 Decision 2):
/// `sessions/oneshot` under a selected state root, else
/// `~/.daimonos/oneshot-sessions`.
fn open_oneshot_session(
    cfg: &config::Config,
    request: crate::oneshot_session::SessionRequest,
) -> Result<crate::oneshot_session::OpenSession, crate::oneshot_session::Refusal> {
    use crate::oneshot_session::Refusal;
    let directory = match &cfg.state_authority {
        Some(authority) => {
            authority.verify_session_store(crate::state_root::SessionStoreKind::OneShot)?
        }
        None => paths::oneshot_sessions_dir().ok_or_else(|| {
            Refusal::state_unusable("no home directory for the one-shot session store")
        })?,
    };
    let store = crate::session_store::SessionStore::new(directory)
        .with_private_state(cfg.state_authority.is_some())
        .with_busy_timeout(std::time::Duration::from_millis(
            cfg.session.session_store_busy_timeout_ms,
        ));
    crate::oneshot_session::open(store, request)
}

pub async fn run_chat(
    args: ChatArgs,
    workspace: &Path,
    cfg: Arc<config::Config>,
    token_log: Option<PathBuf>,
) -> anyhow::Result<()> {
    enforce_full_schema_contract(&cfg, workspace);
    let ChatArgs {
        model,
        provider,
        agent_env,
        resume,
        list,
    } = args;
    let sessions_dir = if let Some(authority) = &cfg.state_authority {
        Some(authority.verify_session_store(crate::state_root::SessionStoreKind::Chat)?)
    } else {
        paths::home_dir().map(|home| home.join(".daimonos").join("chat-sessions"))
    };
    if list {
        let busy_timeout =
            std::time::Duration::from_millis(cfg.session.session_store_busy_timeout_ms);
        let sessions = sessions_dir
            .map(|directory| {
                session_store::SessionStore::new(directory)
                    .with_private_state(cfg.state_authority.is_some())
                    .with_busy_timeout(busy_timeout)
                    .list()
            })
            .unwrap_or_default();
        println!("{}", chat_cmd::format_session_list(&sessions));
        return Ok(());
    }

    let agent = load_agent_env(agent_env, &cfg)?;
    let cfg = with_skill_dir(cfg, &agent)?;
    let effective_provider = provider.unwrap_or_else(|| agent.provider.clone());
    let model_explicit = model.is_some();
    let effective_model = model.unwrap_or_else(|| agent.model.clone());
    let llm = build_provider(
        &effective_provider,
        &agent,
        providers::ProviderTimeouts::from_config(&cfg.provider_timeouts),
    )?;
    let compaction = agent
        .resolve_compaction(llm.as_ref(), &effective_model)
        .await
        .map_err(|error| anyhow::anyhow!("agent config: {error}"))?;
    let compaction = prompts::apply_summary_override(compaction, &cfg).await;
    let approve_fn = if agent.approval_mode == "auto" {
        None
    } else {
        Some(safety::SafetyPolicy::stdin_approve_fn())
    };
    let safety = safety_policy(&agent, &cfg, approve_fn)?;
    chat_cmd::run_chat(
        llm,
        workspace,
        cfg,
        effective_model,
        model_explicit,
        Some(safety),
        token_log,
        sessions_dir,
        resume,
        compaction,
    )
    .await
}

pub async fn run_acp(
    args: AcpArgs,
    workspace: &Path,
    cfg: Arc<config::Config>,
    token_log: Option<PathBuf>,
) -> anyhow::Result<()> {
    // Install the handlers before the startup work that waits for the
    // provider. A signal during startup then ends the process with code 0.
    // No session and no tool process exists at that time, so no teardown is
    // necessary (vikunja #1623).
    //
    // Residual window: `main` loads the configuration and starts logging
    // before it calls this function. A signal in that time uses the default
    // action. That work makes no network request.
    //
    // A signal drops `prepare_acp` at an await point. Its steps are file reads,
    // provider requests, and at the end the open of the analytics store. That
    // open runs as a blocking task, which runs to its end when the future is
    // dropped. SQLite keeps the database consistent in each case.
    let mut signals = acp_cmd::TerminationSignals::install()?;
    // FR-15 (WP17): refuse an unusable full-schema catalog before the first
    // request. The check is synchronous and makes no network request.
    enforce_full_schema_contract(&cfg, workspace);
    let startup = tokio::select! {
        startup = prepare_acp(args, cfg) => startup?,
        signal = signals.recv() => {
            tracing::info!(
                target: "daimonos::acp",
                event = "acp_stopped_during_startup",
                signal,
            );
            return Ok(());
        }
    };
    acp_cmd::run_acp(
        startup.make_provider,
        workspace,
        startup.cfg,
        startup.model,
        startup.models,
        startup.safety,
        token_log,
        startup.sessions_dir,
        startup.compaction,
        startup.analytics,
        startup.timestamp_turns,
        startup.thinking,
        signals,
    )
    .await
}

/// What `acp` prepares before it serves its client.
struct AcpStartup {
    make_provider: acp_cmd::ProviderFactory,
    cfg: Arc<config::Config>,
    model: String,
    models: Vec<String>,
    safety: safety::SafetyPolicy,
    sessions_dir: Option<PathBuf>,
    compaction: crate::session_core::SessionCompaction,
    analytics: Option<Arc<analytics::AnalyticsStore>>,
    timestamp_turns: bool,
    thinking: providers::ThinkingLevel,
}

/// The startup work of `acp`. It waits for the provider: the context window
/// and the model catalog.
async fn prepare_acp(args: AcpArgs, cfg: Arc<config::Config>) -> anyhow::Result<AcpStartup> {
    let AcpArgs {
        model,
        provider,
        agent_env,
    } = args;
    let agent = load_agent_env(agent_env, &cfg)?;
    let cfg = with_skill_dir(cfg, &agent)?;
    let effective_provider = provider.unwrap_or_else(|| agent.provider.clone());
    let effective_model = model.unwrap_or_else(|| agent.model.clone());
    let make_provider: acp_cmd::ProviderFactory = {
        let provider = effective_provider.clone();
        let api_key = agent.api_key.clone();
        let base_url = agent.base_url.clone();
        let prompt_cache = agent.prompt_cache;
        let secondaries = agent.secondary_providers.clone();
        let timeouts = providers::ProviderTimeouts::from_config(&cfg.provider_timeouts);
        Arc::new(move || {
            try_build_session_provider(
                &provider,
                &api_key,
                &base_url,
                prompt_cache,
                &secondaries,
                timeouts,
            )
        })
    };
    let compaction_follows_model = matches!(
        &agent.compaction,
        agent_env::CompactionConfig::NeedsWindow(_)
    );
    let probe = make_provider().map_err(|error| anyhow::anyhow!("agent config: {error}"))?;
    let compaction = agent
        .resolve_compaction(probe.as_ref(), &effective_model)
        .await
        .map_err(|error| anyhow::anyhow!("agent config: {error}"))?;
    let compaction = prompts::apply_summary_override(compaction, &cfg).await;
    // The probe instance already exists for compaction resolution; reuse it
    // for live model discovery.
    let models = discover_models(
        Some(probe.as_ref()),
        &agent.models,
        &effective_model,
        !models_discovery_disabled(),
    )
    .await;
    let safety = safety_policy(&agent, &cfg, None)?;
    let sessions_dir = if let Some(authority) = &cfg.state_authority {
        Some(authority.verify_session_store(crate::state_root::SessionStoreKind::Acp)?)
    } else {
        paths::agent_sessions_dir()
    };
    let analytics_store = if cfg.analytics.enabled {
        let db_path = cfg.analytics.resolved_db_path();
        match analytics::AnalyticsStore::open_async(&db_path, cfg.analytics.retention_days).await {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                if cfg.state_authority.is_some() {
                    return Err(anyhow::anyhow!(
                        "selected state analytics is unusable: {error}"
                    ));
                }
                eprintln!("analytics: disabled (init failed: {error})");
                None
            }
        }
    } else {
        None
    };
    Ok(AcpStartup {
        make_provider,
        cfg,
        model: effective_model,
        models,
        safety,
        sessions_dir,
        compaction: crate::session_core::SessionCompaction::new(
            compaction,
            compaction_follows_model,
        ),
        analytics: analytics_store,
        timestamp_turns: agent.timestamp_turns,
        thinking: agent.thinking.clone(),
    })
}

pub async fn run_session_daemon(
    args: SessionDaemonArgs,
    workspace: &Path,
    cfg: Arc<config::Config>,
    token_log: Option<PathBuf>,
    analytics_off: bool,
) -> anyhow::Result<()> {
    enforce_full_schema_contract(&cfg, workspace);
    let SessionDaemonArgs {
        socket,
        model,
        provider,
        agent_env,
        remote_listen,
        remote_origins,
        remote_allow_always,
        remote_trust_proxy_headers,
    } = args;
    let agent = load_agent_env(agent_env, &cfg)?;
    let cfg = with_skill_dir(cfg, &agent)?;
    let effective_provider = provider.unwrap_or_else(|| agent.provider.clone());
    let effective_model = model.unwrap_or_else(|| agent.model.clone());
    let make_provider: session_factory::ProviderFactory = {
        let provider = effective_provider.clone();
        let api_key = agent.api_key.clone();
        let base_url = agent.base_url.clone();
        let prompt_cache = agent.prompt_cache;
        let secondaries = agent.secondary_providers.clone();
        let timeouts = providers::ProviderTimeouts::from_config(&cfg.provider_timeouts);
        Arc::new(move || {
            try_build_session_provider(
                &provider,
                &api_key,
                &base_url,
                prompt_cache,
                &secondaries,
                timeouts,
            )
        })
    };
    let compaction_follows_model = matches!(
        &agent.compaction,
        agent_env::CompactionConfig::NeedsWindow(_)
    );
    let probe = make_provider().map_err(|error| anyhow::anyhow!("agent config: {error}"))?;
    let compaction = agent
        .resolve_compaction(probe.as_ref(), &effective_model)
        .await
        .map_err(|error| anyhow::anyhow!("agent config: {error}"))?;
    let compaction = prompts::apply_summary_override(compaction, &cfg).await;
    let analytics_store = if cfg.analytics.enabled {
        match analytics::AnalyticsStore::open_async(
            &cfg.analytics.resolved_db_path(),
            cfg.analytics.retention_days,
        )
        .await
        {
            Ok(store) => Some(Arc::new(store)),
            Err(error) => {
                if cfg.state_authority.is_some() {
                    return Err(anyhow::anyhow!(
                        "selected state analytics is unusable: {error}"
                    ));
                }
                tracing::warn!(
                    target: "daimonos::analytics",
                    event = "session_daemon_analytics_init_failed",
                    error,
                );
                None
            }
        }
    } else {
        None
    };
    let sessions_dir = if let Some(authority) = &cfg.state_authority {
        authority.verify_session_store(crate::state_root::SessionStoreKind::Daemon)?
    } else {
        paths::daemon_sessions_dir().ok_or_else(|| {
            anyhow::anyhow!("cannot resolve home directory for session persistence")
        })?
    };
    let session_store = session_store::SessionStore::new(sessions_dir.clone())
        .with_private_state(cfg.state_authority.is_some())
        .with_busy_timeout(std::time::Duration::from_millis(
            cfg.session.session_store_busy_timeout_ms,
        ));
    let workspace_identity =
        session_factory::canonical_session_workspace(workspace, cfg.session.max_label_bytes);
    let catalog = match crate::session_catalog::SessionCatalog::open(
        cfg.session.resolved_session_catalog_path(&sessions_dir),
        std::time::Duration::from_millis(cfg.session.session_catalog_busy_timeout_ms),
    ) {
        Ok(crate::session_catalog::CatalogOpen::Ready(catalog)) => Some(catalog),
        Ok(crate::session_catalog::CatalogOpen::NewerSchema { found }) => {
            if cfg.state_authority.is_some() {
                return Err(anyhow::anyhow!(
                    "selected state session catalog has unsupported schema {found}"
                ));
            }
            tracing::warn!(
                target: "daimonos::session_catalog",
                event = "newer_catalog_schema",
                found,
                "leaving newer session catalog untouched; using fallback discovery"
            );
            None
        }
        Err(error) => {
            if cfg.state_authority.is_some() {
                return Err(anyhow::anyhow!(
                    "selected state session catalog is unusable: {error}"
                ));
            }
            tracing::warn!(
                target: "daimonos::session_catalog",
                event = "catalog_open_failed",
                error = %error,
                "using fallback session discovery"
            );
            None
        }
    };
    let catalog_writer = catalog.clone().map(|catalog| {
        let _ = catalog.mark_incomplete(&workspace_identity.id);
        crate::session_catalog::SessionCatalogWriter::start(
            catalog,
            workspace_identity.id.clone(),
            cfg.session.session_catalog_pending_entries,
            cfg.session.session_catalog_write_batch,
            cfg.session.session_list_preview_bytes,
        )
    });
    let services = Arc::new(
        crate::provisioning::build_tool_services(
            workspace,
            &cfg,
            true,
            true,
            analytics_store.clone(),
        )
        .await,
    );
    let models = discover_models(
        Some(probe.as_ref()),
        &agent.models,
        &effective_model,
        !models_discovery_disabled(),
    )
    .await;
    let factory = session_factory::AgentSessionFactory::new(
        make_provider,
        workspace.to_path_buf(),
        Arc::clone(&cfg),
        effective_model,
        models,
        agent.thinking.clone(),
        safety_policy(&agent, &cfg, None)?,
        token_log,
        session_store,
        crate::session_core::SessionCompaction::new(compaction, compaction_follows_model),
        analytics_store.clone(),
        services,
    );
    let factory = Arc::new(match catalog_writer.as_ref() {
        Some(writer) => factory.with_catalog_writer(Arc::clone(writer)),
        None => factory,
    });
    let daemon = session_daemon::SessionDaemon::with_factory(
        cfg.session.max_sessions,
        cfg.session.max_clients_per_session,
        cfg.session.event_queue_capacity,
        cfg.session.timeline_entries,
        (cfg.session.idle_retention_secs > 0)
            .then(|| std::time::Duration::from_secs(cfg.session.idle_retention_secs)),
        cfg.session.session_list_page_size,
        std::time::Duration::from_secs(cfg.session.shutdown_grace_secs),
        factory,
    )
    .with_persistence_lifecycle(
        std::time::Duration::from_secs(cfg.session.persistence_eviction_extension_secs),
        std::time::Duration::from_secs(cfg.session.persistence_final_save_timeout_secs),
    )
    .with_listing_limits(
        cfg.session.session_list_preview_bytes,
        cfg.session.session_list_snapshot_entries,
        std::time::Duration::from_secs(cfg.session.session_list_snapshot_ttl_secs),
    )
    .with_global_listing_snapshot_capacity(cfg.session.session_list_snapshot_global_capacity)
    .with_discovery_fallback_limits(
        std::time::Duration::from_millis(cfg.session.session_catalog_query_timeout_ms),
        cfg.session.session_catalog_fallback_entries,
        cfg.session.session_catalog_query_concurrency,
    );
    let daemon = match (catalog, catalog_writer) {
        (Some(catalog), Some(writer)) => daemon.with_catalog_discovery(
            catalog,
            writer,
            workspace_identity.id,
            cfg.session.session_catalog_reconcile_entries,
            std::time::Duration::from_millis(cfg.session.session_catalog_reconcile_interval_ms),
            std::time::Duration::from_secs(cfg.session.session_catalog_full_rescan_secs),
            std::time::Duration::from_secs(cfg.session.session_catalog_tombstone_retention_secs),
        ),
        _ => daemon,
    };
    let daemon = Arc::new(daemon);
    let socket_path = socket.unwrap_or_else(|| cfg.session.resolved_socket_path(workspace));
    eprintln!(
        "daimonos session daemon listening on {}",
        socket_path.display()
    );
    let serve = Arc::clone(&daemon).serve_unix(
        socket_path,
        cfg.read_sha256 || analytics_off,
        cfg.session.max_frame_bytes,
        cfg.session.protocol_limits(),
        std::time::Duration::from_millis(cfg.session.accept_error_backoff_ms),
    );
    tokio::pin!(serve);
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let result = if let Some(remote_listen) = remote_listen {
        if !remote_listen.ip().is_loopback() {
            anyhow::bail!(
                "--remote-listen must use a loopback address; publish it through a TLS reverse proxy"
            );
        }
        let listener = tokio::net::TcpListener::bind(remote_listen).await?;
        let authenticator = Arc::new(crate::remote_auth::PairingAuthority::new(
            std::time::Duration::from_secs(cfg.session.remote_pairing_ttl_secs),
            cfg.session.remote_max_paired_devices,
        ));
        let claim = authenticator.create_claim();
        eprintln!(
            "daimonos remote gateway listening on loopback {remote_listen}, WebSocket path /v2/ws"
        );
        print_remote_pairing_claim(&claim);
        let consent_task = tokio::spawn(remote_pairing_consent_loop(
            Arc::clone(&authenticator),
            remote_allow_always,
            std::time::Duration::from_secs(cfg.session.remote_pairing_ttl_secs),
        ));
        let gateway = crate::remote_gateway::RemoteGateway::new(
            Arc::clone(&daemon),
            authenticator,
            cfg.session.protocol_limits(),
            crate::remote_gateway::RemoteGatewayConfig {
                allowed_origins: remote_origins.into_iter().collect(),
                max_frame_bytes: cfg.session.max_frame_bytes,
                pairing_wait: std::time::Duration::from_secs(cfg.session.remote_pairing_wait_secs),
                auth_timeout: std::time::Duration::from_secs(cfg.session.remote_auth_timeout_secs),
                heartbeat_interval: std::time::Duration::from_secs(
                    cfg.session.remote_heartbeat_interval_secs,
                ),
                heartbeat_timeout: std::time::Duration::from_secs(
                    cfg.session.remote_heartbeat_timeout_secs,
                ),
                max_messages_per_second: cfg.session.remote_max_messages_per_second,
                max_connections: cfg.session.remote_max_connections,
                admission_attempts_per_minute: cfg.session.remote_admission_attempts_per_minute,
                max_unauthenticated_per_ip: cfg.session.remote_max_unauthenticated_per_ip,
                trust_proxy_headers: remote_trust_proxy_headers,
                max_admission_peers: cfg.session.remote_max_admission_peers,
            },
        );
        let gateway_serve = gateway.serve(listener);
        tokio::pin!(gateway_serve);
        let result = tokio::select! {
            result = &mut serve => result.map_err(anyhow::Error::from),
            result = &mut gateway_serve => result.map_err(anyhow::Error::from),
            signal = tokio::signal::ctrl_c() => {
                signal?;
                Ok(())
            }
            _ = terminate.recv() => Ok(()),
        };
        consent_task.abort();
        result
    } else {
        tokio::select! {
            result = &mut serve => result.map_err(anyhow::Error::from),
            signal = tokio::signal::ctrl_c() => {
                signal?;
                Ok(())
            }
            _ = terminate.recv() => Ok(()),
        }
    };
    daemon.shutdown().await;
    if let Some(analytics) = analytics_store {
        let drained = analytics
            .wait_until_quiet(std::time::Duration::from_secs(
                cfg.session.shutdown_grace_secs,
            ))
            .await;
        if !drained {
            tracing::warn!(
                target: "daimonos::analytics",
                event = "session_daemon_analytics_drain_timeout",
                pending_writes = analytics.pending_writes(),
            );
        }
    }
    result
}

async fn remote_pairing_consent_loop(
    authenticator: Arc<crate::remote_auth::PairingAuthority>,
    allow_always: bool,
    claim_ttl: std::time::Duration,
) {
    use tokio::io::AsyncBufReadExt;

    let mut announced = std::collections::HashSet::new();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
    let renewal_interval = claim_ttl
        .checked_div(2)
        .unwrap_or(std::time::Duration::from_secs(1))
        .max(std::time::Duration::from_secs(1));
    let mut next_claim_at = tokio::time::Instant::now() + renewal_interval;
    loop {
        tokio::select! {
            _ = interval.tick() => {
                let mut submitted = false;
                let pending_pairings = authenticator.pending_pairings();
                let pending_ids: std::collections::HashSet<_> = pending_pairings
                    .iter()
                    .map(|pending| pending.id.clone())
                    .collect();
                announced.retain(|pairing_id| pending_ids.contains(pairing_id));
                for pending in pending_pairings {
                    if announced.insert(pending.id.clone()) {
                        submitted = true;
                        let capability_names = pending
                            .requested_capabilities
                            .iter()
                            .map(remote_capability_name)
                            .collect::<Vec<_>>()
                            .join(" ");
                        eprintln!(
                            "remote pairing request\n  id: {}\n  label: {}\n  fingerprint: {}\n  capabilities: {:?}\n\
                             Type `approve {} {}` with the subset to grant, or `deny {}`.",
                            pending.id,
                            pending.label,
                            pending.fingerprint,
                            pending.requested_capabilities,
                            pending.id,
                            capability_names,
                            pending.id,
                        );
                    }
                }
                if submitted || tokio::time::Instant::now() >= next_claim_at {
                    print_remote_pairing_claim(&authenticator.create_claim());
                    next_claim_at = tokio::time::Instant::now() + renewal_interval;
                }
            }
            line = lines.next_line() => {
                let Ok(Some(line)) = line else {
                    return;
                };
                let words: Vec<_> = line.split_whitespace().collect();
                match words.as_slice() {
                    ["approve", pairing_id, capability_names @ ..]
                        if !capability_names.is_empty() =>
                    {
                        let pending = authenticator
                            .pending_pairings()
                            .into_iter()
                            .find(|pending| pending.id == *pairing_id);
                        let Some(pending) = pending else {
                            eprintln!("remote pairing not found: {pairing_id}");
                            continue;
                        };
                        let capabilities: Result<Vec<_>, _> = capability_names
                            .iter()
                            .map(|name| parse_remote_capability(name))
                            .collect();
                        let Ok(capabilities) = capabilities else {
                            eprintln!("remote approval contains an unknown capability");
                            continue;
                        };
                        if !allow_always
                            && capabilities.contains(
                                &crate::session_protocol::ClientCapability::ApproveAlways,
                            )
                        {
                            eprintln!("remote approve_always is disabled by host policy");
                            continue;
                        }
                        match authenticator.approve(pairing_id, capabilities) {
                            Ok(_) => eprintln!("remote device approved: {}", pending.fingerprint),
                            Err(error) => eprintln!("remote approval failed: {error:?}"),
                        }
                    }
                    ["deny", pairing_id] => {
                        match authenticator.deny(pairing_id) {
                            Ok(()) => eprintln!("remote pairing denied: {pairing_id}"),
                            Err(error) => eprintln!("remote denial failed: {error:?}"),
                        }
                    }
                    ["revoke", device_id] => {
                        if authenticator.revoke_device(device_id) {
                            eprintln!("remote device revoked: {device_id}");
                        } else {
                            eprintln!("remote device not found: {device_id}");
                        }
                    }
                    _ => eprintln!(
                        "remote command must be `approve <pairing-id> <capability>...`, \
                         `deny <pairing-id>`, or `revoke <device-id>`"
                    ),
                }
            }
        }
    }
}

fn print_remote_pairing_claim(claim: &crate::remote_auth::PairingClaim) {
    eprintln!(
        "pairing claim (single-use, {}s): {}",
        claim.expires_in_secs, claim.secret
    );
}

fn parse_remote_capability(name: &str) -> Result<crate::session_protocol::ClientCapability, ()> {
    use crate::session_protocol::ClientCapability;

    match name {
        "observe" => Ok(ClientCapability::Observe),
        "prompt" => Ok(ClientCapability::Prompt),
        "configure" => Ok(ClientCapability::Configure),
        "interrupt" => Ok(ClientCapability::Interrupt),
        "stop" => Ok(ClientCapability::Stop),
        "approve_once" => Ok(ClientCapability::ApproveOnce),
        "approve_always" => Ok(ClientCapability::ApproveAlways),
        _ => Err(()),
    }
}

fn remote_capability_name(capability: &crate::session_protocol::ClientCapability) -> &'static str {
    use crate::session_protocol::ClientCapability;

    match capability {
        ClientCapability::Observe => "observe",
        ClientCapability::Prompt => "prompt",
        ClientCapability::Configure => "configure",
        ClientCapability::Interrupt => "interrupt",
        ClientCapability::Stop => "stop",
        ClientCapability::ApproveOnce => "approve_once",
        ClientCapability::ApproveAlways => "approve_always",
    }
}

fn load_agent_env(
    path: Option<PathBuf>,
    cfg: &config::Config,
) -> anyhow::Result<agent_env::AgentEnv> {
    let loaded = if cfg.filesystem_authority.is_some() {
        let selected = path
            .or_else(|| cfg.caller_agent_env.clone())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "agent config: set --agent-env or DAIMONOS_AGENT_ENV with --confine-paths"
                )
            })?;
        agent_env::AgentEnv::load(Some(selected))
    } else if cfg.state_authority.is_some() {
        agent_env::AgentEnv::load_explicit(path)
    } else if cfg.discovery_policy.is_explicit_only() {
        // D03 (ADR-021, FR-09): explicit-only discovery reads no implicit
        // `~/.config/daimonos/agent.env`. The caller must name the file with
        // `--agent-env` (resolved here) or `DAIMONOS_AGENT_ENV` (captured as
        // `caller_agent_env`). A missing explicit input fails rather than
        // falling back to the home file.
        match path.or_else(|| cfg.caller_agent_env.clone()) {
            Some(selected) => agent_env::AgentEnv::load(Some(selected)),
            None => Err(
                "explicit-only mode (--ignore-config-files): set --agent-env \
                 or DAIMONOS_AGENT_ENV; no implicit ~/.config/daimonos/agent.env is read"
                    .to_string(),
            ),
        }
    } else {
        agent_env::AgentEnv::load(path)
    };
    loaded.map_err(|error| anyhow::anyhow!("agent config: {error}"))
}

fn with_skill_dir(
    mut cfg: Arc<config::Config>,
    agent: &agent_env::AgentEnv,
) -> anyhow::Result<Arc<config::Config>> {
    let directory = if let Some(directory) = &agent.skill_dir {
        if let Some(authority) = &cfg.filesystem_authority {
            let requested = if directory.is_absolute() {
                directory.clone()
            } else {
                std::env::current_dir()?.join(directory)
            };
            let entry = authority.open_read(&requested).map_err(|error| {
                anyhow::anyhow!("{}: DAIMONOS_SKILL_DIR: {}", error.code, error.message)
            })?;
            if !entry.metadata()?.is_dir() {
                anyhow::bail!("DAIMONOS_SKILL_DIR is not a directory");
            }
        }
        Some(directory.clone())
    } else if let Some(authority) = &cfg.state_authority {
        let sessions = authority.resolve(crate::state_root::StateKey::Sessions, None)?;
        Some(authority.explicit_destination("default skills", &sessions.join("skills"))?)
    } else {
        None
    };
    Arc::make_mut(&mut cfg).agent.skills.global_dir = directory;
    Ok(cfg)
}

fn safety_policy(
    agent: &agent_env::AgentEnv,
    cfg: &config::Config,
    approve_fn: Option<safety::ApproveFn>,
) -> anyhow::Result<safety::SafetyPolicy> {
    Ok(if let Some(authority) = &cfg.state_authority {
        agent.to_safety_policy_with_approvals(approve_fn, Some(authority.verify_approvals()?))
    } else {
        agent.to_safety_policy(approve_fn)
    })
}

fn require_agent_task(
    task: Option<String>,
    mode: tui::AgentMode,
    interactive_fell_back: bool,
) -> anyhow::Result<String> {
    task.filter(|task| !task.trim().is_empty()).ok_or_else(|| {
        let hint = if interactive_fell_back {
            "--interactive was disabled because stdin or stdout is not a TTY"
        } else if mode == tui::AgentMode::Print {
            "pass a task or launch a TTY with --interactive"
        } else {
            "pass a task"
        };
        anyhow::anyhow!("agent task is required in {} mode; {hint}", mode.as_str())
    })
}

/// WP09 (FR-04, ADR-027): emit a machine-readable `run_configuration_invalid`
/// refusal naming the offending option and exit 2 (reviewer-runtime
/// INTERFACES.md exit-code table). Diverges (process::exit).
fn emit_run_configuration_invalid(reason: &str, message: &str) -> ! {
    eprintln!(
        "{}",
        serde_json::json!({
            "error": {
                "code": "run_configuration_invalid",
                "reason": reason,
                "message": message,
            }
        })
    );
    std::process::exit(2);
}

/// WP09 (FR-04 reqs 14-17, ADR-027): map the capability-probe verdict to the
/// reviewed contract. A pass returns (the run continues to its final-output
/// decision); `model_unsupported` writes a machine-readable line to stderr and
/// exits 21 (reviewer-runtime INTERFACES.md). No evidence tool ran.
fn emit_probe_outcome(sink: &std::sync::Mutex<Option<crate::capability_probe::ProbeOutcome>>) {
    use crate::capability_probe::ProbeOutcome;
    let outcome = sink.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(ProbeOutcome::ModelUnsupported { reason }) = outcome {
        eprintln!(
            "{}",
            serde_json::json!({
                "error": { "code": "model_unsupported", "reason": reason }
            })
        );
        std::process::exit(21);
    }
}

/// Emit a final-output startup refusal and exit with its reviewed code (ADR-024
/// / reviewer-runtime INTERFACES.md): a JSON line for the final-output error
/// shape (exit 20, schema_unusable), else plain stderr text (exit 2). Diverges.
fn emit_final_output_startup_error(error: crate::structured_output::FinalOutputStartupError) -> ! {
    if let Some(json) = &error.json {
        eprintln!("{}", serde_json::to_string(json).unwrap_or_default());
    } else if let Some(message) = &error.message {
        eprintln!("{message}");
    }
    std::process::exit(error.exit_code);
}

/// Emit the terminal final-output decision and exit per the reviewed contract
/// (ADR-024 / INTERFACES.md): success writes only the validated argument JSON
/// (plus one newline, already embedded) to stdout and exits 0; a typed failure
/// writes the bounded error JSON to stderr and exits 20; the inclusive
/// model-request ceiling writes the `turn_limit` JSON to stderr and exits 24.
/// A run that reached no terminal decision is reported as `no_final_call`
/// (exit 20). Diverges (process::exit).
fn emit_final_output_outcome(
    sink: &std::sync::Mutex<Option<crate::structured_output::FinalOutputOutcome>>,
) -> ! {
    use crate::structured_output::FinalOutputOutcome;
    use std::io::Write as _;
    let outcome = sink.lock().unwrap_or_else(|e| e.into_inner()).take();
    match outcome {
        Some(FinalOutputOutcome::Success(stdout)) => {
            print!("{stdout}");
            let _ = std::io::stdout().flush();
            std::process::exit(0);
        }
        Some(FinalOutputOutcome::Failure(json)) => {
            eprintln!("{}", serde_json::to_string(&json).unwrap_or_default());
            std::process::exit(20);
        }
        Some(FinalOutputOutcome::RequestLimit(json)) => {
            eprintln!("{}", serde_json::to_string(&json).unwrap_or_default());
            std::process::exit(24);
        }
        None => {
            eprintln!(
                "{}",
                serde_json::json!({
                    "reason": "no_final_call",
                    "validation_errors": [],
                    "attempts": 0,
                    "model_requests": 0,
                })
            );
            std::process::exit(20);
        }
    }
}

fn check_agent_result(result: &agent::AgentResult) -> anyhow::Result<()> {
    match result.evidence.status() {
        crate::evidence::EvidenceStatus::Unverified => eprintln!(
            "warning: the workspace changed after the last successful verifier; completion is unverified"
        ),
        crate::evidence::EvidenceStatus::Unknown => eprintln!(
            "warning: workspace changes could not be observed; completion evidence is unknown"
        ),
        crate::evidence::EvidenceStatus::NoMutations
        | crate::evidence::EvidenceStatus::Verified => {}
    }
    if result.stop_reason == providers::StopReason::Error {
        let message = result.error_message.as_deref().unwrap_or("unknown error");
        anyhow::bail!("agent error: {message}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // WP11 (FR-09, ADR-021): explicit-only discovery refuses the implicit
    // `~/.config/daimonos/agent.env` fallback; the caller must name the file
    // with `--agent-env` (or `DAIMONOS_AGENT_ENV`). D03 in reviewer-runtime
    // INVENTORIES.md.
    #[test]
    fn explicit_only_agent_env_requires_an_explicit_path() {
        let cfg = config::Config {
            discovery_policy: crate::discovery_policy::DiscoveryPolicy::ExplicitOnly,
            ..Default::default()
        };
        let error = load_agent_env(None, &cfg)
            .expect_err("explicit-only must refuse the implicit home agent.env");
        assert!(error.to_string().contains("explicit-only mode"), "{error}");
    }

    async fn mock_openrouter() -> (String, tokio::sync::oneshot::Receiver<String>) {
        let body = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "done"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 2}
        })
        .to_string();
        providers::test_support::mock_http_server("200 OK", "application/json", body).await
    }

    #[tokio::test]
    async fn runtime_openrouter_prompt_cache_flag_reaches_request() {
        let (base_url, captured) = mock_openrouter().await;
        let provider = try_build_provider(
            "openrouter",
            "key",
            &base_url,
            true,
            providers::ProviderTimeouts::default(),
        )
        .unwrap();
        let context = providers::Context {
            messages: vec![providers::Message::user("inspect")],
            system: Some("system".into()),
            tools: vec![],
            stable_prefix_len: 0,
        };

        let options = providers::CompleteOpts {
            model: "anthropic/claude-opus-4.8".into(),
            ..providers::CompleteOpts::default()
        };
        let response = provider.complete(&context, &options).await;

        assert_eq!(response.stop_reason, providers::StopReason::EndTurn);
        let request = captured.await.unwrap();
        assert_eq!(request.matches("\"cache_control\"").count(), 1);
    }

    #[tokio::test]
    async fn runtime_openrouter_prompt_cache_remains_opt_in() {
        let (base_url, captured) = mock_openrouter().await;
        let provider = try_build_provider(
            "openrouter",
            "key",
            &base_url,
            false,
            providers::ProviderTimeouts::default(),
        )
        .unwrap();
        let context = providers::Context {
            messages: vec![providers::Message::user("inspect")],
            system: Some("system".into()),
            tools: vec![],
            stable_prefix_len: 0,
        };

        let response = provider
            .complete(&context, &providers::CompleteOpts::default())
            .await;

        assert_eq!(response.stop_reason, providers::StopReason::EndTurn);
        let request = captured.await.unwrap();
        assert!(!request.contains("\"cache_control\""));
    }

    /// Stub provider whose `list_models` answer is scripted.
    struct CatalogStub(Option<Vec<String>>);

    #[async_trait::async_trait]
    impl providers::LlmProvider for CatalogStub {
        async fn complete(
            &self,
            _ctx: &providers::Context,
            _opts: &providers::CompleteOpts,
        ) -> providers::LlmResponse {
            providers::LlmResponse::error("unused")
        }

        async fn list_models(&self) -> Option<Vec<String>> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn discovery_prefers_the_live_catalog_and_anchors_the_active_model() {
        let stub = CatalogStub(Some(vec!["new-model".into(), "old-model".into()]));
        let configured = vec!["stale-a".into(), "stale-b".into()];
        let models = discover_models(Some(&stub), &configured, "active-model", true).await;
        // Live catalog replaces the static snapshot; the active model is
        // prepended because the failover chain anchors on it.
        assert_eq!(models, vec!["active-model", "new-model", "old-model"]);
    }

    #[tokio::test]
    async fn discovery_falls_back_to_configured_models_when_catalog_unavailable() {
        let stub = CatalogStub(None);
        let configured = vec!["cfg-a".into(), "cfg-b".into()];
        let models = discover_models(Some(&stub), &configured, "cfg-a", true).await;
        assert_eq!(models, vec!["cfg-a", "cfg-b"]);
        // No provider at all (factory failed): same fallback.
        let models = discover_models(None, &configured, "other", true).await;
        assert_eq!(models, vec!["other", "cfg-a", "cfg-b"]);
    }

    #[tokio::test]
    async fn discovery_policy_can_disable_the_live_catalog() {
        let stub = CatalogStub(Some(vec!["live-model".into()]));
        let configured = vec!["configured-model".into()];
        let models = discover_models(Some(&stub), &configured, "active-model", false).await;
        assert_eq!(models, vec!["active-model", "configured-model"]);
    }

    #[test]
    fn session_provider_wraps_in_a_router_only_when_secondaries_exist() {
        let timeouts = providers::ProviderTimeouts::default();
        // No secondaries: plain single-adapter handle, pre-existing behaviour.
        let single = try_build_session_provider("anthropic", "k", "", false, &[], timeouts);
        assert!(single.is_ok());
        // Secondaries: builds every adapter (empty base_url = adapter default,
        // including OpenRouter which does not self-default).
        let secondaries = vec![
            crate::agent_env::SecondaryProvider {
                name: "openai".into(),
                api_key: "k2".into(),
                base_url: String::new(),
            },
            crate::agent_env::SecondaryProvider {
                name: "openrouter".into(),
                api_key: "k3".into(),
                base_url: String::new(),
            },
        ];
        let multi = try_build_session_provider("anthropic", "k", "", false, &secondaries, timeouts);
        assert!(multi.is_ok(), "{:?}", multi.as_ref().err());
        // A secondary duplicating the primary is filtered, not doubled.
        let dup = vec![crate::agent_env::SecondaryProvider {
            name: "anthropic".into(),
            api_key: "other".into(),
            base_url: String::new(),
        }];
        assert!(try_build_session_provider("anthropic", "k", "", false, &dup, timeouts).is_ok());
    }

    #[tokio::test]
    async fn native_openai_provider_builds_and_reports_known_window() {
        let provider = try_build_provider(
            "openai",
            "key",
            "https://api.openai.com/v1",
            false,
            providers::ProviderTimeouts::default(),
        )
        .expect("native OpenAI provider");
        assert_eq!(
            provider.context_window("gpt-5.6-sol").await,
            Some(1_050_000)
        );
        assert!(!provider.supports_images());
    }

    #[test]
    fn unsupported_provider_names_openai_in_valid_set() {
        let error = try_build_provider(
            "ollama",
            "key",
            "http://localhost",
            false,
            providers::ProviderTimeouts::default(),
        )
        .err()
        .expect("unsupported provider error");
        assert!(error.contains("openai"));
    }

    #[test]
    fn thought_log_path_uses_private_default_or_exact_override() {
        let home = PathBuf::from("/home/tester");
        assert_eq!(
            resolve_thought_log_path(true, None, Some(home.clone())).unwrap(),
            Some(home.join(".config/daimonos/thought-debug.log"))
        );
        assert_eq!(
            resolve_thought_log_path(true, Some(PathBuf::from("/tmp/custom-thoughts")), None)
                .unwrap(),
            Some(PathBuf::from("/tmp/custom-thoughts"))
        );
        assert_eq!(resolve_thought_log_path(false, None, None).unwrap(), None);
        assert!(resolve_thought_log_path(true, None, None).is_err());
    }

    #[test]
    fn agent_provider_error_returns_to_caller_for_ordered_shutdown() {
        let result = agent::AgentResult {
            messages: Vec::new(),
            usage: Default::default(),
            stop_reason: providers::StopReason::Error,
            error_message: Some("provider unavailable".to_string()),
            last_request: None,
            last_call_usage: Default::default(),
            context_overflow: false,
            evidence: Default::default(),
            worker_lost: false,
            config_invalid: None,
        };

        let error = check_agent_result(&result).unwrap_err();

        assert!(error.to_string().contains("provider unavailable"));
    }

    #[test]
    fn run_terminal_status_uses_typed_worker_lost_not_substring() {
        // WP10 (R7): the worker-loss exit mapping is decided by the TYPED
        // `worker_lost` flag, never by a substring of `error_message`. A
        // generic provider error whose message merely CONTAINS the token must
        // map to the generic error exit (1), not the worker exit (22).
        let mk = |worker_lost: bool, msg: &str| agent::AgentResult {
            messages: Vec::new(),
            usage: Default::default(),
            stop_reason: providers::StopReason::Error,
            error_message: Some(msg.to_string()),
            last_request: None,
            last_call_usage: Default::default(),
            context_overflow: false,
            evidence: Default::default(),
            worker_lost,
            config_invalid: None,
        };
        assert_eq!(
            run_terminal_status(
                &Ok(mk(false, "tool RESULT text mentions worker_unavailable")),
                None,
                None
            ),
            ("error", 1)
        );
        assert_eq!(
            run_terminal_status(
                &Ok(mk(true, "worker_unavailable: toolside read_note failed")),
                None,
                None
            ),
            (crate::worker_runtime::WORKER_UNAVAILABLE, 22)
        );
    }

    #[test]
    fn worker_init_failure_is_typed_not_message_substring() {
        // WP10 (R1): a worker INITIALIZATION failure is carried as a TYPED
        // error (`WorkerInitError`) that the terminal classifier downcasts; it
        // is never matched by a substring of an arbitrary anyhow message. A
        // generic `Err` whose text merely CONTAINS the token must map to the
        // generic error exit (1), never the worker exit (22).
        let untyped: anyhow::Result<agent::AgentResult> = Err(anyhow::anyhow!(
            "provider said worker_unavailable mid-stream"
        ));
        assert!(worker_failure(&untyped).is_none());
        assert_eq!(run_terminal_status(&untyped, None, None), ("error", 1));

        // The TYPED init error IS a worker verdict (exit 22), keeping the
        // reviewed `worker_unavailable: <detail>` operator message.
        let typed: anyhow::Result<agent::AgentResult> =
            Err(anyhow::Error::new(crate::worker_runtime::WorkerInitError {
                message: "toolside discovery failed".to_string(),
            }));
        assert_eq!(
            worker_failure(&typed).as_deref(),
            Some("worker_unavailable: toolside discovery failed")
        );
        assert_eq!(
            run_terminal_status(&typed, None, None),
            (crate::worker_runtime::WORKER_UNAVAILABLE, 22)
        );
    }
}
