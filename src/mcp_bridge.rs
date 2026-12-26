//! ACP MCP-server bridge (ADR-003, vikunja #990).
//!
//! Zed forwards every configured context server to the ACP agent on
//! `session/new` and `session/load` as `acp::McpServer` entries. This module
//! makes daimonos act as an MCP *client* to each forwarded server: it connects,
//! runs the `initialize` + `tools/list` handshake, exposes each remote tool to
//! the model under a collision-safe `mcp__{server}__{tool}` name, dispatches
//! `tools/call` on demand, and records usage in analytics.
//!
//! The bridge is per-session and owned by the ACP frontend (`acp_cmd.rs`); the
//! core `crate::session::Session` and the opcode tool facade stay MCP-free. See
//! `docs/adr/003-acp-mcp-server-bridge.md`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{future, stream, StreamExt};
use serde_json::Value;

use rust_mcp_sdk::mcp_client::ClientRuntime;
use rust_mcp_sdk::mcp_client::{client_runtime, ClientHandler, McpClientOptions};
use rust_mcp_sdk::schema::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ContentBlock, Implementation,
    InitializeRequestParams, Tool, LATEST_PROTOCOL_VERSION,
};
use rust_mcp_sdk::{
    McpClient, RequestOptions, StdioTransport, StreamableTransportOptions, ToMcpClientHandler,
    TransportOptions,
};

use tracing::Instrument;

use crate::analytics::{self, AnalyticsStore, ToolCallRecord};
use crate::config::AcpMcpConfig;
use crate::mcp::{DAIMONOS_MCP_META_KEY, DAIMONOS_MCP_META_VALUE};
use crate::providers::ToolSchema;

pub const REMOTE_TOOL_PREFIX: &str = "mcp__";

/// Whether a bridge, when forwarding MCP servers, is allowed to attach to a
/// server that is itself a daimonos instance (by executable path or by the
/// `_daimonos` identity marker in its `serverInfo`). Every bridge built inside
/// a running daimonos — ACP agent or `mcp` server — selects `Reject`: a
/// daimonos must never become a client of another daimonos, which would nest
/// the tool surface and let the model reach its own control plane. `Allow`
/// exists only for tests that need the un-guarded path.
///
/// This is a typed policy rather than a bare `bool` so a new call site cannot
/// silently omit the guard (the dead-parameter failure mode this repo has been
/// bitten by): every builder takes a `SelfConnectPolicy` by value and must
/// name its choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfConnectPolicy {
    /// Refuse and loudly record any self / nested-daimonos server.
    Reject,
    /// Permit self-connection. Only the test-only `build()` entry point selects
    /// this; every production builder uses `Reject`.
    #[allow(dead_code)]
    Allow,
}

impl SelfConnectPolicy {
    /// True when this policy rejects self / nested-daimonos servers.
    fn rejects(self) -> bool {
        matches!(self, SelfConnectPolicy::Reject)
    }
}

/// Canonical transport identity for pooling. Display names are deliberately
/// excluded: two sessions may alias the same server differently while sharing
/// one transport/client. Map fields are sorted so insertion order cannot
/// change identity.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ServerKey {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
    OAuth {
        url: String,
        profile: String,
    },
}

impl From<&ServerSpec> for ServerKey {
    fn from(spec: &ServerSpec) -> Self {
        match spec {
            ServerSpec::Stdio {
                command, args, env, ..
            } => Self::Stdio {
                command: command.clone(),
                args: args.clone(),
                env: sorted_pairs(env),
            },
            ServerSpec::Http { url, headers, .. } => Self::Http {
                url: url.clone(),
                headers: sorted_pairs(headers),
            },
        }
    }
}

fn sorted_pairs(values: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut pairs: Vec<_> = values
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    pairs.sort_unstable();
    pairs
}

struct PoolLease {
    slot: Arc<PoolSlot>,
    client: Arc<ClientRuntime>,
    tools: Arc<Vec<Tool>>,
    shutdown_timeout: Duration,
    _oauth_proxy: Option<Arc<crate::mcp_oauth::OAuthProxy>>,
}

enum ConnectOutcome {
    Ready(
        Arc<ClientRuntime>,
        Vec<Tool>,
        Option<Arc<crate::mcp_oauth::OAuthProxy>>,
    ),
    RejectedSelf(Arc<ClientRuntime>),
}

#[derive(Default)]
struct PoolSlot {
    state: tokio::sync::Mutex<PoolSlotState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
enum PoolSlotState {
    #[default]
    Empty,
    ShuttingDown,
    Ready {
        client: Arc<ClientRuntime>,
        tools: Arc<Vec<Tool>>,
        leases: usize,
        oauth_proxy: Option<Arc<crate::mcp_oauth::OAuthProxy>>,
    },
}

#[derive(Default)]
struct PoolInner {
    slots: tokio::sync::Mutex<HashMap<ServerKey, std::sync::Weak<PoolSlot>>>,
}

/// Process-wide cache of initialized MCP clients. Clones share the same pool;
/// `McpBridge` instances retain explicit leases and release them asynchronously
/// on session deletion/process teardown.
#[derive(Clone, Default)]
pub struct McpClientPool {
    inner: Arc<PoolInner>,
}

impl McpClientPool {
    pub fn new() -> Self {
        Self::default()
    }

    async fn acquire(
        &self,
        spec: &ServerSpec,
        cfg: &AcpMcpConfig,
        init_timeout: Duration,
        reject_daimonos: bool,
    ) -> Result<Option<PoolLease>, String> {
        // Reject conflicted credentials before pooling, and never key pooled
        // clients by a bearer token. OAuth profiles are nonsecret identities.
        if let ServerSpec::Http { url, headers, .. } = spec {
            if let Some((name, _policy)) = crate::mcp_oauth::policy_for(&cfg.oauth_servers, url) {
                if !headers.is_empty() {
                    return Err(format!(
                        "MCP OAuth server '{name}': remove forwarded headers before enabling OAuth"
                    ));
                }
            }
        }
        let key = match spec {
            ServerSpec::Http { url, .. } => {
                if let Some((_, policy)) = crate::mcp_oauth::policy_for(&cfg.oauth_servers, url) {
                    ServerKey::OAuth {
                        url: crate::mcp_oauth::canonical_endpoint(url)?,
                        profile: policy.profile.clone(),
                    }
                } else {
                    ServerKey::from(spec)
                }
            }
            _ => ServerKey::from(spec),
        };
        let slot = {
            let mut slots = self.inner.slots.lock().await;
            // A Weak whose strong count reached zero cannot be resurrected, so
            // pruning under this map lock is race-free.
            slots.retain(|_, slot| slot.strong_count() > 0);
            match slots.get(&key).and_then(std::sync::Weak::upgrade) {
                Some(slot) => slot,
                None => {
                    let slot = Arc::new(PoolSlot::default());
                    slots.insert(key, Arc::downgrade(&slot));
                    slot
                }
            }
        };
        let mut state = loop {
            let mut state = slot.state.lock().await;
            if let PoolSlotState::Ready {
                client,
                tools,
                leases,
                oauth_proxy,
            } = &mut *state
            {
                *leases += 1;
                return Ok(Some(PoolLease {
                    slot: Arc::clone(&slot),
                    client: Arc::clone(client),
                    tools: Arc::clone(tools),
                    shutdown_timeout: Duration::from_secs(cfg.shutdown_timeout_secs),
                    _oauth_proxy: oauth_proxy.clone(),
                }));
            }
            if matches!(*state, PoolSlotState::ShuttingDown) {
                // Register before unlocking so completion cannot race between
                // observing ShuttingDown and beginning the wait.
                let changed = slot.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                drop(state);
                changed.await;
                continue;
            }
            break state;
        };

        let (client, tools, oauth_proxy) =
            match connect(spec, cfg, init_timeout, reject_daimonos).await? {
                ConnectOutcome::Ready(client, tools, proxy) => (client, tools, proxy),
                ConnectOutcome::RejectedSelf(client) => {
                    *state = PoolSlotState::ShuttingDown;
                    drop(state);
                    shutdown_slot_client(
                        Arc::clone(&slot),
                        client,
                        Duration::from_secs(cfg.shutdown_timeout_secs),
                    )
                    .await;
                    return Ok(None);
                }
            };
        let tools = Arc::new(tools);
        *state = PoolSlotState::Ready {
            client: Arc::clone(&client),
            tools: Arc::clone(&tools),
            leases: 1,
            oauth_proxy: oauth_proxy.clone(),
        };
        Ok(Some(PoolLease {
            slot: Arc::clone(&slot),
            client,
            tools,
            shutdown_timeout: Duration::from_secs(cfg.shutdown_timeout_secs),
            _oauth_proxy: oauth_proxy,
        }))
    }

    async fn release(&self, lease: PoolLease) {
        let shutdown_timeout = lease.shutdown_timeout;
        let mut state = lease.slot.state.lock().await;
        let shutdown = match &mut *state {
            PoolSlotState::Ready { leases, .. } if *leases > 1 => {
                *leases -= 1;
                None
            }
            PoolSlotState::Ready { client, .. } => {
                let client = Arc::clone(client);
                *state = PoolSlotState::ShuttingDown;
                Some(client)
            }
            PoolSlotState::Empty | PoolSlotState::ShuttingDown => None,
        };
        if let Some(client) = shutdown {
            drop(state);
            shutdown_slot_client(Arc::clone(&lease.slot), client, shutdown_timeout).await;
        }
    }

    #[cfg(test)]
    async fn entry_count(&self) -> usize {
        let slots: Vec<_> = self
            .inner
            .slots
            .lock()
            .await
            .values()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        let mut count = 0;
        for slot in slots {
            if matches!(*slot.state.lock().await, PoolSlotState::Ready { .. }) {
                count += 1;
            }
        }
        count
    }

    #[cfg(test)]
    async fn lease_count(&self) -> usize {
        let slots: Vec<_> = self
            .inner
            .slots
            .lock()
            .await
            .values()
            .filter_map(std::sync::Weak::upgrade)
            .collect();
        let mut count = 0;
        for slot in slots {
            if let PoolSlotState::Ready { leases, .. } = *slot.state.lock().await {
                count += leases;
            }
        }
        count
    }

    #[cfg(test)]
    async fn slot_count(&self) -> usize {
        self.inner.slots.lock().await.len()
    }
}

async fn shutdown_slot_client(
    slot: Arc<PoolSlot>,
    client: Arc<ClientRuntime>,
    shutdown_timeout: Duration,
) {
    let mut shutdown_task = tokio::spawn(async move {
        let _ = client.shut_down().await;
        let mut state = slot.state.lock().await;
        if matches!(*state, PoolSlotState::ShuttingDown) {
            *state = PoolSlotState::Empty;
        }
        slot.changed.notify_waiters();
    });
    // Dropping a timed-out JoinHandle detaches rather than cancels its task.
    // The slot stays strongly held and ShuttingDown until the original
    // runtime exits, preventing overlapping clients.
    if tokio::time::timeout(shutdown_timeout, &mut shutdown_task)
        .await
        .is_err()
    {
        eprintln!(
            "acp mcp bridge: client shutdown timed out after {}s",
            shutdown_timeout.as_secs()
        );
    }
}

/// Transport-neutral description of one forwarded MCP server. Decoupled from
/// the `agent_client_protocol` types so this module (and its tests) don't
/// depend on ACP; `acp_cmd.rs` converts `acp::McpServer` into this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerSpec {
    Stdio {
        name: String,
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        headers: HashMap<String, String>,
    },
}

impl ServerSpec {
    fn name(&self) -> &str {
        match self {
            ServerSpec::Stdio { name, .. } | ServerSpec::Http { name, .. } => name,
        }
    }

    async fn points_to_current_executable(
        &self,
        current_executable: &std::path::Path,
        search_path: Option<&std::ffi::OsStr>,
    ) -> bool {
        let ServerSpec::Stdio { command, .. } = self else {
            return false;
        };
        canonicalize_command(command, search_path)
            .await
            .is_some_and(|command| current_executable == command)
    }
}

async fn canonicalize_command(
    command: &str,
    search_path: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    let command_path = std::path::Path::new(command);
    if command_path.is_absolute() || command_path.components().count() > 1 {
        return canonicalize_executable(command_path).await;
    }
    for directory in search_path.into_iter().flat_map(std::env::split_paths) {
        if let Some(path) = canonicalize_executable(&directory.join(command_path)).await {
            return Some(path);
        }
    }
    None
}

async fn canonicalize_executable(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    if !metadata.is_file() || !metadata_is_executable(&metadata) {
        return None;
    }
    tokio::fs::canonicalize(path).await.ok()
}

#[cfg(unix)]
fn metadata_is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn metadata_is_executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// Result of dispatching a remote tool call, in the shape the agent loop needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteToolOutcome {
    pub content: String,
    pub is_error: bool,
    /// Only explicit local timeout is classified; opaque SDK/server errors stay unknown.
    pub transient: bool,
}

/// Maps an exposed (namespaced) tool name to the client that serves it and the
/// original (un-namespaced) tool name to call on that server.
struct Route {
    lease: usize,
    original: String,
}

#[derive(Default)]
struct BridgeRuntime {
    leases: Vec<PoolLease>,
    routes: HashMap<String, Route>,
}

/// A per-session set of MCP client leases plus the tools they expose. Built
/// once per `session/new` (and per `session/load` rebuild); `shutdown` releases
/// every lease on `session/delete` / process exit. The pool tears the runtime
/// down when its final cross-session lease is released.
pub struct McpBridge {
    pool: McpClientPool,
    runtime: tokio::sync::RwLock<BridgeRuntime>,
    tools: Vec<ToolSchema>,
    diagnostics: Vec<String>,
    had_connection_failures: bool,
    /// Number of forwarded specs refused for being self / nested daimonos.
    refused_self_connections: usize,
    /// Namespace prefixes (`mcp__<server>__`) of servers refused as self /
    /// nested daimonos. A dispatch under one of these is a prohibited
    /// self-dispatch even though the server contributed no routes.
    refused_self_prefixes: Vec<String>,
    analytics: Option<Arc<AnalyticsStore>>,
    external_session_id: Option<String>,
    call_timeout: Duration,
    /// Exposed tool name → `server/tool` for permission lists (#1616).
    permission_keys: HashMap<String, String>,
}

impl McpBridge {
    /// An empty bridge (bridge disabled, or no servers forwarded). Exposes no
    /// tools and never claims a tool name.
    #[cfg(test)]
    pub fn empty() -> Self {
        let pool = McpClientPool::new();
        Self {
            pool,
            runtime: tokio::sync::RwLock::new(BridgeRuntime::default()),
            tools: Vec::new(),
            diagnostics: Vec::new(),
            had_connection_failures: false,
            refused_self_connections: 0,
            refused_self_prefixes: Vec::new(),
            analytics: None,
            external_session_id: None,
            call_timeout: Duration::from_secs(0),
            permission_keys: HashMap::new(),
        }
    }

    /// Stable permission-list identity (`server/tool`) of an exposed remote
    /// tool name, fixed when the bridge is built (#1616, ADR-034).
    pub fn permission_key(&self, exposed: &str) -> Option<&str> {
        self.permission_keys.get(exposed).map(String::as_str)
    }

    /// Connect to forwarded servers with bounded concurrency (fail-open: a
    /// server that can't be started, initialized, or listed is logged and
    /// skipped). Results are registered in forwarded order so network timing
    /// cannot change collision suffixes. `native_tool_names` are the daimonos
    /// tool names that must always win a name collision.
    #[cfg(test)]
    pub async fn build(
        specs: Vec<ServerSpec>,
        cfg: &AcpMcpConfig,
        native_tool_names: &HashSet<String>,
        analytics: Option<Arc<AnalyticsStore>>,
        external_session_id: Option<String>,
    ) -> Self {
        Self::build_with_pool_policy(
            specs,
            cfg,
            native_tool_names,
            analytics,
            external_session_id,
            McpClientPool::new(),
            SelfConnectPolicy::Allow,
        )
        .await
    }

    /// Build using a process-shared client pool. When pooling is disabled in
    /// config, a private pool preserves the original per-session isolation.
    /// Production entry point: always refuses self / nested-daimonos servers.
    pub async fn build_with_pool(
        specs: Vec<ServerSpec>,
        cfg: &AcpMcpConfig,
        native_tool_names: &HashSet<String>,
        analytics: Option<Arc<AnalyticsStore>>,
        external_session_id: Option<String>,
        shared_pool: McpClientPool,
    ) -> Self {
        Self::build_with_pool_policy(
            specs,
            cfg,
            native_tool_names,
            analytics,
            external_session_id,
            shared_pool,
            SelfConnectPolicy::Reject,
        )
        .await
    }

    async fn build_with_pool_policy(
        specs: Vec<ServerSpec>,
        cfg: &AcpMcpConfig,
        native_tool_names: &HashSet<String>,
        analytics: Option<Arc<AnalyticsStore>>,
        external_session_id: Option<String>,
        shared_pool: McpClientPool,
        self_connect: SelfConnectPolicy,
    ) -> Self {
        let requested_servers = specs.len();
        let build_started = Instant::now();
        tracing::info!(
            target: "daimonos::mcp_bridge",
            event = "bridge_build_started",
            requested_servers,
            enabled = cfg.enabled,
            shared_pool = cfg.shared_pool_enabled,
            max_concurrent_connects = cfg.max_concurrent_connects,
        );
        let pool = if cfg.shared_pool_enabled {
            shared_pool
        } else {
            McpClientPool::new()
        };
        let mut bridge = Self {
            pool: pool.clone(),
            runtime: tokio::sync::RwLock::new(BridgeRuntime::default()),
            tools: Vec::new(),
            diagnostics: Vec::new(),
            had_connection_failures: false,
            refused_self_connections: 0,
            refused_self_prefixes: Vec::new(),
            analytics,
            external_session_id,
            call_timeout: Duration::from_secs(cfg.call_timeout_secs),
            permission_keys: HashMap::new(),
        };
        if !cfg.enabled {
            return bridge;
        }
        let specs = if cfg.confined {
            specs
                .into_iter()
                .filter_map(|spec| match spec {
                    ServerSpec::Stdio { name, .. } => {
                        bridge.had_connection_failures = true;
                        bridge
                            .diagnostics
                            .push(format!("local MCP server {name} refused by confinement"));
                        None
                    }
                    remote => Some(remote),
                })
                .collect()
        } else {
            specs
        };

        let concurrency = cfg.max_concurrent_connects.min(cfg.max_servers).max(1);
        let current_executable = if self_connect.rejects() {
            match std::env::current_exe() {
                Ok(path) => tokio::fs::canonicalize(path).await.ok(),
                Err(_) => None,
            }
        } else {
            None
        };
        let search_path = std::env::var_os("PATH");
        let checked_specs = stream::iter(specs.into_iter().map(|spec| {
            let current_executable = current_executable.clone();
            let search_path = search_path.clone();
            async move {
                let points_to_current = match current_executable {
                    Some(current) => {
                        spec.points_to_current_executable(&current, search_path.as_deref())
                            .await
                    }
                    None => false,
                };
                (spec, points_to_current)
            }
        }))
        .buffered(concurrency)
        .collect::<Vec<_>>()
        .await;
        let mut connect_specs = Vec::with_capacity(checked_specs.len());
        for (spec, points_to_current) in checked_specs {
            if points_to_current {
                record_self_skip(&mut bridge, spec.name(), "matching daimonos executable");
            } else {
                connect_specs.push(spec);
            }
        }

        // Names already taken: native tools win, then earlier remote tools.
        let mut used: HashSet<String> = native_tool_names.clone();
        let init_timeout = Duration::from_secs(cfg.init_timeout_secs);
        if connect_specs.len() > cfg.max_servers {
            bridge.diagnostics.push(format!(
                "{} forwarded MCP server(s) were skipped by max_servers={}",
                connect_specs.len() - cfg.max_servers,
                cfg.max_servers
            ));
        }
        let connect_futures = connect_specs
            .into_iter()
            .take(cfg.max_servers)
            .enumerate()
            .map(|(index, spec)| {
                let pool = pool.clone();
                async move {
                    let server_name = spec.name().to_string();
                    let outcome = pool
                        .acquire(&spec, cfg, init_timeout, self_connect.rejects())
                        .await;
                    (index, server_name, outcome)
                }
            });
        let mut outcomes = stream::iter(connect_futures)
            .buffer_unordered(concurrency)
            .collect::<Vec<_>>()
            .await;
        outcomes.sort_unstable_by_key(|(index, _, _)| *index);

        for (_, server_name, outcome) in outcomes {
            match outcome {
                Ok(Some(lease)) => {
                    tracing::info!(
                        target: "daimonos::mcp_bridge",
                        event = "server_connected",
                        server = %server_name,
                        discovered_tools = lease.tools.len(),
                    );
                    let lease_idx = bridge.runtime.get_mut().leases.len();
                    let mut registered_any = false;
                    if lease.tools.len() > cfg.max_tools_per_server {
                        bridge.diagnostics.push(format!(
                            "MCP server '{server_name}': {} tool(s) were skipped by max_tools_per_server={}",
                            lease.tools.len() - cfg.max_tools_per_server,
                            cfg.max_tools_per_server
                        ));
                    }
                    for tool in lease.tools.iter().take(cfg.max_tools_per_server) {
                        let Some(exposed) =
                            resolve_name(&server_name, &tool.name, native_tool_names, &mut used)
                        else {
                            let message = format!(
                                "MCP server '{server_name}': tool '{}' was skipped because its name collides and cannot be de-duplicated",
                                tool.name
                            );
                            eprintln!("acp mcp bridge: {message}");
                            bridge.diagnostics.push(message);
                            continue;
                        };
                        let input_schema = serde_json::to_value(&tool.input_schema)
                            .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
                        let description = tool
                            .description
                            .clone()
                            .unwrap_or_else(|| format!("Remote MCP tool from {server_name}"));
                        bridge.tools.push(ToolSchema {
                            name: exposed.clone(),
                            description,
                            input_schema,
                        });
                        bridge
                            .permission_keys
                            .insert(exposed.clone(), format!("{server_name}/{}", tool.name));
                        bridge.runtime.get_mut().routes.insert(
                            exposed,
                            Route {
                                lease: lease_idx,
                                original: tool.name.clone(),
                            },
                        );
                        registered_any = true;
                    }
                    if registered_any {
                        bridge.runtime.get_mut().leases.push(lease);
                    } else {
                        // Contributed no tools — don't keep an idle client.
                        bridge.pool.release(lease).await;
                    }
                }
                Ok(None) => {
                    record_self_skip(&mut bridge, &server_name, "daimonos MCP identity marker");
                }
                Err(e) => {
                    tracing::warn!(
                        target: "daimonos::mcp_bridge",
                        event = "server_connection_failed",
                        server = %server_name,
                        error = %e,
                    );
                    let message = format!("MCP server '{server_name}' failed to connect: {e}");
                    eprintln!("acp mcp bridge: {message}");
                    bridge.diagnostics.push(message);
                    bridge.had_connection_failures = true;
                }
            }
        }
        let refused_self_connections = bridge.refused_self_connections();
        tracing::info!(
            target: "daimonos::mcp_bridge",
            event = "bridge_build_completed",
            requested_servers,
            connected_servers = bridge.runtime.get_mut().leases.len(),
            exposed_tools = bridge.tools.len(),
            diagnostics = bridge.diagnostics.len(),
            refused_self_connections,
        );
        // Session-lifecycle span (ADR-006 D4): built outside any prompt, so it
        // roots its own trace. Counts and duration only — no URIs/headers (D6).
        crate::observability::record_bridge_lifecycle(
            "build",
            bridge.runtime.get_mut().leases.len() as u64,
            build_started.elapsed().as_millis() as u64,
            bridge
                .had_connection_failures
                .then_some("connection_failed"),
        );
        bridge
    }

    /// The tool schemas to append to the model's tool list.
    pub fn tools(&self) -> &[ToolSchema] {
        &self.tools
    }

    /// Connection/tool-registration problems to surface through ACP instead
    /// of leaving them only on the child process's stderr pipe.
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Whether at least one server failed before tool discovery completed.
    /// Unlike limit/collision diagnostics, these failures are worth retrying
    /// when Zed reloads a live session.
    pub fn had_connection_failures(&self) -> bool {
        self.had_connection_failures
    }

    /// How many forwarded specs were refused for being a self / nested
    /// daimonos server. A queryable signal so the refusal is not merely a log
    /// line: callers surface it to the model (task #1116).
    pub fn refused_self_connections(&self) -> usize {
        self.refused_self_connections
    }

    /// If `name` is a tool under a refused self / nested-daimonos server's
    /// namespace, returns a prohibition reason; otherwise `None`. This keys on
    /// PROVENANCE, not on the bare tool name — a native daimonos tool served
    /// by a legitimate leaf `mcp` server is never refused here. The dispatch
    /// path calls this before falling through to "not available" so a
    /// self-server tool that leaks into a call (stale catalog, replayed
    /// history, hand-built request) fails with an explicit error rather than a
    /// generic miss.
    ///
    /// A refused self-server contributes NO routes, so a name that IS a live
    /// route is always a legitimately-served tool and is never refused. This
    /// check comes first so a legitimate forwarded server whose sanitized
    /// namespace prefix happens to collide with a refused self-server's prefix
    /// (sanitization is many-to-one, e.g. `self.srv` and `self_srv` both map to
    /// `mcp__self_srv__`) keeps working: the guard only fires for a name that
    /// matches a refused prefix AND is not actually served here.
    pub async fn self_dispatch_refused(&self, name: &str) -> Option<String> {
        if self.refused_self_prefixes.is_empty() {
            return None;
        }
        // A live route is a legitimately-served tool: never refuse it, even if
        // its sanitized prefix collides with a refused self-server's.
        if self.runtime.read().await.routes.contains_key(name) {
            return None;
        }
        self.refused_self_prefixes
            .iter()
            .any(|prefix| name.starts_with(prefix.as_str()))
            .then(|| {
                format!(
                    "tool '{name}' is refused: it belongs to a daimonos MCP server, and a \
                     daimonos agent must not connect to or dispatch tools from its own \
                     tool server"
                )
            })
    }

    /// Number of connected servers (clients that contributed ≥1 tool).
    #[cfg(test)]
    pub fn server_count(&self) -> usize {
        self.runtime
            .try_read()
            .expect("test must not inspect bridge during a call/shutdown")
            .leases
            .len()
    }

    /// Whether `name` is a remote tool this bridge serves.
    #[cfg(test)]
    pub fn handles(&self, name: &str) -> bool {
        self.runtime
            .try_read()
            .expect("test must not inspect bridge during a call/shutdown")
            .routes
            .contains_key(name)
    }

    /// Dispatch a remote tool call. Returns `None` if `name` is not a remote
    /// tool (so the caller falls through to native handling); `Some` with an
    /// error outcome when the call itself fails or times out.
    pub async fn call(&self, name: &str, input: &Value) -> Option<RemoteToolOutcome> {
        // Hold a read lease through the request. Shutdown takes the write lock,
        // so it waits for in-flight calls, clears routes, then releases clients.
        let runtime = self.runtime.read().await;
        let route = runtime.routes.get(name)?;
        let client = &runtime.leases.get(route.lease)?.client;
        let params = CallToolRequestParams {
            name: route.original.clone(),
            arguments: input.as_object().cloned(),
            meta: None,
            task: None,
        };
        let request_chars = input.to_string().len();
        // `mcp.remote_tool` span (ADR-006 D4): nests under the active prompt
        // root because `call` is awaited inside the agent loop's dispatch. The
        // server alias is bounded by config and carries no headers/URIs (D6).
        let server = crate::observability::remote_server_alias(name).unwrap_or("unknown");
        let span = crate::observability::RemoteToolSpan::new(name, server);
        let started = Instant::now();
        // INFO (#1616): pairs with remote_tool_completed so a stalled call is
        // visible at the default log level.
        tracing::info!(
            target: "daimonos::mcp_bridge",
            event = "remote_tool_started",
            tool = %name,
        );
        let (outcome, status) =
            match tokio::time::timeout(self.call_timeout, client.request_tool_call(params))
                .instrument(span.span().clone())
                .await
            {
                Ok(Ok(result)) => {
                    let outcome = result_to_outcome(result);
                    let status = if outcome.is_error {
                        crate::observability::ToolStatus::Error
                    } else {
                        crate::observability::ToolStatus::Success
                    };
                    (outcome, status)
                }
                Ok(Err(e)) => (
                    RemoteToolOutcome {
                        content: format!("remote MCP tool '{name}' failed: {e}"),
                        is_error: true,
                        transient: false,
                    },
                    crate::observability::ToolStatus::Error,
                ),
                Err(_) => (
                    RemoteToolOutcome {
                        content: format!(
                            "remote MCP tool '{name}' timed out after {}s",
                            self.call_timeout.as_secs()
                        ),
                        is_error: true,
                        transient: true,
                    },
                    crate::observability::ToolStatus::Timeout,
                ),
            };
        let elapsed = started.elapsed();
        self.record(name, request_chars, outcome.content.len(), elapsed);
        span.finish(
            status,
            analytics::estimate_tokens(request_chars),
            analytics::estimate_tokens(outcome.content.len()),
        );
        tracing::info!(
            target: "daimonos::mcp_bridge",
            event = "remote_tool_completed",
            tool = %name,
            is_error = outcome.is_error,
            duration_ms = elapsed.as_millis() as u64,
        );
        Some(outcome)
    }

    /// Release every pooled-client lease. The last release shuts down the MCP
    /// runtime and (for stdio) reaps the child process. Idempotent.
    pub async fn shutdown(&self) {
        let started = Instant::now();
        let leases = {
            let mut runtime = self.runtime.write().await;
            runtime.routes.clear();
            std::mem::take(&mut runtime.leases)
        };
        let lease_count = leases.len();
        future::join_all(leases.into_iter().map(|lease| self.pool.release(lease))).await;
        let duration_ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            target: "daimonos::mcp_bridge",
            event = "bridge_shutdown_completed",
            leases = lease_count,
            duration_ms,
        );
        crate::observability::record_bridge_lifecycle(
            "shutdown",
            lease_count as u64,
            duration_ms,
            None,
        );
    }

    fn record(&self, name: &str, request_chars: usize, response_chars: usize, elapsed: Duration) {
        let Some(analytics) = &self.analytics else {
            return;
        };
        let record = ToolCallRecord {
            tool_name: name.to_string(),
            command: None,
            request_tokens: analytics::estimate_tokens(request_chars),
            response_tokens: analytics::estimate_tokens(response_chars),
            saved_tokens: 0,
            savings_pct: 0.0,
            exec_time_ms: elapsed.as_millis() as u64,
            was_redirect: false,
            was_filtered: false,
            read_dedup: false,
            batch_size: 1,
            external_session_id: self.external_session_id.clone(),
        };
        analytics.record_async(record);
    }
}

fn record_self_skip(bridge: &mut McpBridge, server_name: &str, detected_by: &str) {
    tracing::warn!(
        target: "daimonos::mcp_bridge",
        event = "self_server_refused",
        server = %server_name,
        detected_by,
    );
    bridge.refused_self_connections += 1;
    // Record the namespace prefix its tools *would* have used so a later
    // dispatch of one is recognized as a prohibited self-dispatch even though
    // the server contributed no routes. Kept consistent with `namespaced_name`
    // (which sanitizes the whole `mcp__server__tool`): sanitize the prefix the
    // same way and strip any trailing partial-tool truncation is irrelevant
    // because we match by `starts_with`.
    bridge
        .refused_self_prefixes
        .push(self_namespace_prefix(server_name));
    bridge.diagnostics.push(format!(
        "MCP server '{server_name}' was refused ({detected_by}): it is a daimonos MCP \
         server, and a daimonos agent must not connect to its own tool server"
    ));
}

/// The sanitized namespace prefix (`mcp__<server>__`) that a server's tools
/// would carry, computed the same way as [`namespaced_name`] so a refused
/// server's tools can be recognized by provenance at dispatch time.
fn self_namespace_prefix(server: &str) -> String {
    let raw = format!("{REMOTE_TOOL_PREFIX}{server}__");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn has_daimonos_identity(client: &ClientRuntime) -> bool {
    let info = client.server_info();
    metadata_has_daimonos_identity(info.as_ref().and_then(|info| info.meta.as_ref()))
}

fn metadata_has_daimonos_identity(meta: Option<&serde_json::Map<String, Value>>) -> bool {
    meta.and_then(|meta| meta.get(DAIMONOS_MCP_META_KEY))
        .and_then(Value::as_str)
        == Some(DAIMONOS_MCP_META_VALUE)
}

/// Connect to one server and list its tools. `init_timeout` is a single
/// handshake deadline covering `start()` (initialize) *and* `tools/list`, so N
/// slow/non-responsive servers cannot add up to `N * 2 * init_timeout` and
/// wedge `session/new` (ADR-003 D3 fail-open). On any failure *after* the
/// client is created, the client is shut down before returning so a spawned
/// stdio child and its runtime tasks cannot leak.
async fn connect(
    spec: &ServerSpec,
    cfg: &AcpMcpConfig,
    init_timeout: Duration,
    reject_daimonos: bool,
) -> Result<ConnectOutcome, String> {
    let deadline = tokio::time::Instant::now() + init_timeout;
    let proxy = match spec {
        ServerSpec::Http { url, .. }
            if crate::mcp_oauth::policy_for(&cfg.oauth_servers, url).is_some() =>
        {
            let (_, policy) =
                crate::mcp_oauth::policy_for(&cfg.oauth_servers, url).expect("matched policy");
            Some(Arc::new(
                tokio::time::timeout_at(
                    deadline,
                    crate::mcp_oauth::start_proxy(
                        url,
                        &policy.profile,
                        cfg.oauth_state_root.as_deref(),
                    ),
                )
                .await
                .map_err(|_| "OAuth proxy startup timed out")??,
            ))
        }
        _ => None,
    };
    let client = create_client_with_proxy(spec, cfg, proxy.as_deref())?;
    match handshake(&client, deadline, reject_daimonos).await {
        Ok(Some(tools)) => Ok(ConnectOutcome::Ready(client, tools, proxy)),
        Ok(None) => Ok(ConnectOutcome::RejectedSelf(client)),
        Err(e) => {
            shutdown_rejected_client(client, cfg).await;
            Err(e)
        }
    }
}

async fn shutdown_rejected_client(client: Arc<ClientRuntime>, cfg: &AcpMcpConfig) {
    let shutdown_timeout = Duration::from_secs(cfg.shutdown_timeout_secs);
    let mut shutdown_task = tokio::spawn(async move {
        let _ = client.shut_down().await;
    });
    // Timeout bounds the caller, not cleanup: dropping JoinHandle detaches the
    // task so it continues reaping a slow stdio child.
    let _ = tokio::time::timeout(shutdown_timeout, &mut shutdown_task).await;
}

/// Initialize then list tools against an already-created client, both bounded
/// by a single shared `deadline`.
async fn handshake(
    client: &Arc<ClientRuntime>,
    deadline: tokio::time::Instant,
    reject_daimonos: bool,
) -> Result<Option<Vec<rust_mcp_sdk::schema::Tool>>, String> {
    tokio::time::timeout_at(deadline, client.clone().start())
        .await
        .map_err(|_| "initialize timed out".to_string())?
        .map_err(|e| format!("initialize failed: {e}"))?;
    if reject_daimonos && has_daimonos_identity(client) {
        return Ok(None);
    }
    let result = tokio::time::timeout_at(deadline, client.request_tool_list(None))
        .await
        .map_err(|_| "tools/list timed out".to_string())?
        .map_err(|e| format!("tools/list failed: {e}"))?;
    Ok(Some(result.tools))
}

fn client_details() -> InitializeRequestParams {
    InitializeRequestParams {
        capabilities: ClientCapabilities::default(),
        client_info: Implementation {
            name: "daimonos".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            title: None,
            description: None,
            icons: vec![],
            website_url: None,
        },
        protocol_version: LATEST_PROTOCOL_VERSION.into(),
        meta: None,
    }
}

// --- WP10 (FR-05, ADR-028): credential-free worker execution ---------------
//
// Context: docs/adr/028-worker-only-execution.md, docs/contexts/reviewer-runtime.
// A worker is a caller-supplied MCP-stdio tool server (e.g. daimonos run as a
// read-only tool server inside dbunk's container, or dbunk's `compute` server).
// It reuses the SAME ClientRuntime / StdioTransport / handshake the forwarded
// ACP bridge uses, so this is NOT a second worker protocol (ADR-028). The one
// difference is launch isolation: the rust_mcp_sdk StdioTransport spawns its
// child with `Command::envs(..)` and NEVER clears the environment, so the model
// process's credential and provider configuration would otherwise be inherited.
// `connect_worker` launches through `env -i` so the exec'd worker starts from a
// CLEARED environment plus only the caller's explicit map — the same env-clear
// discipline as managed_process::apply_environment, applied to the SDK child
// (W25). The self-connection guard is deliberately NOT applied: dbunk's tool
// side is itself a daimonos instance, which is the intended Route-1 topology.

/// One connected, owned credential-free worker client.
pub struct WorkerClient {
    name: String,
    client: Arc<ClientRuntime>,
    /// PIDs of the worker's launched child process(es), captured at connect so
    /// a stalled teardown can still reap them (R6). Empty on non-Linux, where
    /// PID discovery via `/proc` is unavailable (teardown then relies on the
    /// SDK's `kill_on_drop` alone; see docs/configuration.md).
    child_pids: Vec<u32>,
}

/// A worker's discovered tool, before namespacing into the exported catalog.
pub struct WorkerToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Outcome of a single worker tool call. `Down` is a terminal loss of the
/// worker route (transport/protocol error or a stall): ADR-028 requires the run
/// to abort with a distinct failure and NO local fallback, so it is kept
/// separate from a served result whose `is_error` is an ordinary tool error.
pub enum WorkerCallResult {
    Served { content: String, is_error: bool },
    Down(String),
}

impl WorkerClient {
    /// Dispatch one tool call to this worker over the MCP channel. A transport
    /// or protocol error (the worker exited, closed stdio, or never answered)
    /// is reported as `Down`; a normal MCP result — including a tool-reported
    /// `isError` — is `Served`. Bounded by `timeout`.
    pub async fn call(
        &self,
        original_tool: &str,
        input: &Value,
        timeout: Duration,
    ) -> WorkerCallResult {
        let params = CallToolRequestParams {
            name: original_tool.to_string(),
            arguments: input.as_object().cloned(),
            meta: None,
            task: None,
        };
        match tokio::time::timeout(timeout, self.client.request_tool_call(params)).await {
            Ok(Ok(result)) => {
                let outcome = result_to_outcome(result);
                WorkerCallResult::Served {
                    content: outcome.content,
                    is_error: outcome.is_error,
                }
            }
            Ok(Err(e)) => WorkerCallResult::Down(format!(
                "worker '{}' tool '{original_tool}' failed: {e}",
                self.name
            )),
            Err(_) => WorkerCallResult::Down(format!(
                "worker '{}' tool '{original_tool}' timed out after {}s",
                self.name,
                timeout.as_secs()
            )),
        }
    }

    /// Bounded teardown (R6, ADR-028). First ask the SDK to shut down (it
    /// cancels the transport, closing the worker's stdin so a well-behaved
    /// worker exits on EOF). The SDK keeps the child handle in an internal
    /// `wait` task and `shut_down` only closes stdio, so a worker that ignores
    /// stdin closure would survive; after a bounded grace we force-kill the
    /// worker's process group (the SDK spawns each child with `process_group(0)`,
    /// so `pgid == pid`), which also reaps any descendant such as an `unshare`
    /// wrapper.
    ///
    /// On LINUX this GUARANTEES no owned worker child outlives the run: the
    /// child PIDs are discovered via `/proc` and the process group is reaped.
    /// On other platforms `child_pids` is empty (no `/proc` PID scan), so
    /// teardown falls back to the SDK's `kill_on_drop`, which reaps only the
    /// direct child — a descendant such as an `unshare` wrapper may survive
    /// (the same platform caveat `docs/configuration.md` records).
    pub async fn shutdown(&self, timeout: Duration) {
        let client = Arc::clone(&self.client);
        let mut task = tokio::spawn(async move {
            let _ = client.shut_down().await;
        });
        let _ = tokio::time::timeout(timeout, &mut task).await;
        #[cfg(unix)]
        reap_worker_children(&self.child_pids, timeout).await;
    }
}

/// Launch and connect one credential-free MCP-stdio worker. The child is
/// started from a cleared environment (`env -i`) plus only `env`, so no
/// inherited parent variable (model credential, provider config, ambient
/// state) reaches it (ADR-028, AC-05.1). Executable lookup is resolved from the
/// caller-controlled settings only: pass an absolute `command`, or include
/// `PATH` in `env`. Discovery (initialize + tools/list) is bounded by
/// `init_timeout`.
/// The direct child process ids of the current process, read from `/proc`
/// (Linux). Used to identify a worker's launched child (the SDK does not expose
/// the `Child`) so a stalled teardown can still reap it through the OS.
#[cfg(target_os = "linux")]
fn direct_child_pids() -> HashSet<u32> {
    let me = std::process::id();
    let mut children = HashSet::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return children;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let parent = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .and_then(|rest| rest.trim().parse::<u32>().ok());
        if parent == Some(me) {
            children.insert(pid);
        }
    }
    children
}

#[cfg(all(unix, not(target_os = "linux")))]
fn direct_child_pids() -> HashSet<u32> {
    // No portable /proc PPid scan; teardown relies on the SDK's kill_on_drop.
    HashSet::new()
}

#[cfg(not(unix))]
fn direct_child_pids() -> HashSet<u32> {
    HashSet::new()
}

/// Reap each owned worker child through the managed-process lifecycle: the SDK
/// `shut_down` only cancels the reader (it does NOT close the child's stdin
/// while the client Arc is still held), so a graceful stdin-EOF exit is not
/// guaranteed. Signal the worker's process group `SIGTERM`, wait a bounded
/// `grace` for it to exit, then `SIGKILL` the group (and the pid as a fallback)
/// if it stalls. Targeting the group (the SDK sets `process_group(0)`, so
/// `pgid == pid`) also reaps any descendant such as an `unshare` wrapper. This
/// is the same SIGTERM→grace→SIGKILL discipline as `managed_process::terminate`
/// and GUARANTEES no owned worker child outlives the run. `kill(pid, 0)` probes
/// liveness without delivering a signal.
#[cfg(unix)]
async fn reap_worker_children(pids: &[u32], grace: Duration) {
    for &pid in pids {
        let Ok(signed) = i32::try_from(pid) else {
            continue;
        };
        if unsafe { libc::kill(signed, 0) } != 0 {
            continue; // already gone
        }
        unsafe { libc::kill(-signed, libc::SIGTERM) };
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if unsafe { libc::kill(signed, 0) } != 0 {
                break; // exited on SIGTERM
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if unsafe { libc::kill(signed, 0) } == 0 {
            unsafe {
                libc::kill(-signed, libc::SIGKILL);
                libc::kill(signed, libc::SIGKILL);
            }
        }
    }
}

/// Resolve the `env` launcher by ABSOLUTE path (R8): the worker launcher is
/// never found through an inherited `PATH`. Returns the first of the standard
/// POSIX locations that exists. On a platform that ships `env` elsewhere (or
/// not at all), worker-only execution is unavailable and the launch fails as
/// `worker_unavailable` with this reason (documented in docs/configuration.md).
fn env_launcher() -> Result<&'static str, String> {
    for path in ["/usr/bin/env", "/bin/env"] {
        if std::path::Path::new(path).exists() {
            return Ok(path);
        }
    }
    Err(
        "no `env` launcher found at /usr/bin/env or /bin/env; credential-free \
         worker execution requires a POSIX `env` supporting `-i`"
            .to_string(),
    )
}

pub async fn connect_worker(
    name: &str,
    command: &str,
    args: &[String],
    env: &HashMap<String, String>,
    init_timeout: Duration,
) -> Result<(WorkerClient, Vec<WorkerToolDef>), String> {
    // `env -i <ASSIGN...> -- <command> <args...>` clears the environment for the
    // exec'd worker and sets ONLY the explicit assignments. The SDK still spawns
    // `env` itself with the inherited parent environment (to locate `env` on
    // PATH), but `-i` discards all of it before the worker image is exec'd, so
    // the worker's own environment is exactly `env`.
    let mut wrapped: Vec<String> = Vec::with_capacity(args.len() + env.len() + 3);
    wrapped.push("-i".to_string());
    let mut assignments: Vec<(&String, &String)> = env.iter().collect();
    assignments.sort_by(|a, b| a.0.cmp(b.0));
    for (key, value) in assignments {
        wrapped.push(format!("{key}={value}"));
    }
    // No `--` separator: GNU `env` treats the first argument without `=` as the
    // command, and would try to exec a literal `--`. Worker commands are
    // absolute paths (no `=`), so the first non-assignment arg is the command.
    wrapped.push(command.to_string());
    wrapped.extend(args.iter().cloned());
    let launcher = env_launcher().map_err(|reason| format!("worker '{name}': {reason}"))?;
    let transport = StdioTransport::create_with_server_launch(
        launcher.to_string(),
        wrapped,
        None,
        TransportOptions::default(),
    )
    .map_err(|e| format!("worker '{name}' stdio transport: {e}"))?;
    let client = client_runtime::create_client(McpClientOptions {
        client_details: client_details(),
        transport,
        handler: BridgeClientHandler.to_mcp_client_handler(),
        task_store: None,
        server_task_store: None,
        message_observer: None,
    });
    let deadline = tokio::time::Instant::now() + init_timeout;
    // Snapshot direct children before the handshake spawns the worker child
    // (inside `client.start()`); the post-handshake difference is this worker's
    // launched pid(s). connect_worker is called sequentially per worker, so the
    // difference is unambiguous. Used only for guaranteed reaping (R6).
    let before_children = direct_child_pids();
    // reject_daimonos = false: the worker IS allowed to be a daimonos instance
    // (Route 1). The handshake only initializes and lists tools.
    let tools = match handshake(&client, deadline, false).await {
        Ok(Some(tools)) => tools,
        Ok(None) => unreachable!("reject_daimonos is false"),
        Err(e) => {
            shutdown_rejected_client(client, &AcpMcpConfig::default()).await;
            return Err(format!("worker '{name}': {e}"));
        }
    };
    let defs = tools
        .into_iter()
        .map(|tool| WorkerToolDef {
            name: tool.name,
            description: tool.description.unwrap_or_default(),
            input_schema: serde_json::to_value(&tool.input_schema).unwrap_or(Value::Null),
        })
        .collect();
    let child_pids: Vec<u32> = direct_child_pids()
        .difference(&before_children)
        .copied()
        .collect();
    Ok((
        WorkerClient {
            name: name.to_string(),
            client,
            child_pids,
        },
        defs,
    ))
}

#[cfg(test)]
fn create_client(spec: &ServerSpec, cfg: &AcpMcpConfig) -> Result<Arc<ClientRuntime>, String> {
    create_client_with_proxy(spec, cfg, None)
}

fn create_client_with_proxy(
    spec: &ServerSpec,
    cfg: &AcpMcpConfig,
    proxy: Option<&crate::mcp_oauth::OAuthProxy>,
) -> Result<Arc<ClientRuntime>, String> {
    match spec {
        ServerSpec::Stdio {
            command, args, env, ..
        } => {
            if !cfg.allow_stdio {
                return Err("stdio transport disabled by config".to_string());
            }
            let env = if env.is_empty() {
                None
            } else {
                Some(env.clone())
            };
            let transport = StdioTransport::create_with_server_launch(
                command.clone(),
                args.clone(),
                env,
                TransportOptions::default(),
            )
            .map_err(|e| format!("stdio transport: {e}"))?;
            Ok(client_runtime::create_client(McpClientOptions {
                client_details: client_details(),
                transport,
                handler: BridgeClientHandler.to_mcp_client_handler(),
                task_store: None,
                server_task_store: None,
                message_observer: None,
            }))
        }
        ServerSpec::Http { url, headers, .. } => {
            if !cfg.allow_http {
                return Err("http transport disabled by config".to_string());
            }
            let mut headers = headers.clone();
            let mut effective_url = url.clone();
            if let Some((name, _)) = crate::mcp_oauth::policy_for(&cfg.oauth_servers, url) {
                if !headers.is_empty() {
                    return Err(format!(
                        "MCP OAuth server '{name}': remove forwarded headers"
                    ));
                }
                let proxy = proxy.ok_or_else(|| {
                    format!("auth_required: MCP server '{name}' requires a Daimonos OAuth grant")
                })?;
                effective_url = proxy.url.clone();
                headers.insert("x-daimonos-proxy-key".into(), proxy.capability.clone());
            }
            let options = StreamableTransportOptions {
                mcp_url: effective_url,
                request_options: RequestOptions {
                    custom_headers: if headers.is_empty() {
                        None
                    } else {
                        Some(headers)
                    },
                    ..RequestOptions::default()
                },
            };
            Ok(client_runtime::with_transport_options(
                client_details(),
                options,
                BridgeClientHandler,
                None,
                None,
                None,
            ))
        }
    }
}

/// Build the exposed, collision-safe tool name for a remote tool, or `None` if
/// it cannot be placed (collides with a native tool, or exhausts de-dup
/// suffixes against other remote tools). Mutates `used` to reserve the name.
fn resolve_name(
    server: &str,
    tool: &str,
    native: &HashSet<String>,
    used: &mut HashSet<String>,
) -> Option<String> {
    let base = namespaced_name(server, tool);
    // Native tools always win: never rename around them, drop the remote tool.
    if native.contains(&base) {
        return None;
    }
    if !used.contains(&base) {
        used.insert(base.clone());
        return Some(base);
    }
    // Remote-vs-remote collision: append a deterministic numeric suffix.
    for n in 2..=99u32 {
        let suffix = format!("__{n}");
        let mut candidate = base.clone();
        if candidate.len() + suffix.len() > MAX_TOOL_NAME_LEN {
            candidate.truncate(MAX_TOOL_NAME_LEN - suffix.len());
        }
        candidate.push_str(&suffix);
        if !native.contains(&candidate) && !used.contains(&candidate) {
            used.insert(candidate.clone());
            return Some(candidate);
        }
    }
    None
}

const MAX_TOOL_NAME_LEN: usize = 64;

/// `mcp__{server}__{tool}`, sanitized to the provider tool-name constraint
/// (`^[a-zA-Z0-9_-]{1,64}$`) and truncated to 64 bytes. Non-conforming chars
/// become `_`.
pub(crate) fn namespaced_name(server: &str, tool: &str) -> String {
    let raw = format!("{REMOTE_TOOL_PREFIX}{server}__{tool}");
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.len() > MAX_TOOL_NAME_LEN {
        s.truncate(MAX_TOOL_NAME_LEN);
    }
    s
}

fn result_to_outcome(result: CallToolResult) -> RemoteToolOutcome {
    let is_error = result.is_error.unwrap_or(false);
    let texts: Vec<String> = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::TextContent(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    let content = if !texts.is_empty() {
        texts.join("\n")
    } else if let Some(structured) = &result.structured_content {
        serde_json::to_string(structured).unwrap_or_default()
    } else {
        serde_json::to_string(&result.content).unwrap_or_default()
    };
    RemoteToolOutcome {
        content,
        is_error,
        transient: false,
    }
}

/// No-op client handler: daimonos is a pure tool consumer, so it declines
/// server-initiated requests (sampling, elicitation, roots) via the trait
/// defaults and ignores server notifications.
struct BridgeClientHandler;
impl ClientHandler for BridgeClientHandler {}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn server_key_ignores_name_and_map_insertion_order() {
        let first = ServerSpec::Stdio {
            name: "linear-primary".to_string(),
            command: "server".to_string(),
            args: vec!["--stdio".to_string()],
            env: HashMap::from([
                ("TOKEN".to_string(), "secret".to_string()),
                ("MODE".to_string(), "prod".to_string()),
            ]),
        };
        let second = ServerSpec::Stdio {
            name: "linear-alias".to_string(),
            command: "server".to_string(),
            args: vec!["--stdio".to_string()],
            env: HashMap::from([
                ("MODE".to_string(), "prod".to_string()),
                ("TOKEN".to_string(), "secret".to_string()),
            ]),
        };
        assert!(ServerKey::from(&first) == ServerKey::from(&second));

        let different_credentials = ServerSpec::Stdio {
            name: "linear-primary".to_string(),
            command: "server".to_string(),
            args: vec!["--stdio".to_string()],
            env: HashMap::from([
                ("TOKEN".to_string(), "different".to_string()),
                ("MODE".to_string(), "prod".to_string()),
            ]),
        };
        assert!(ServerKey::from(&first) != ServerKey::from(&different_credentials));
    }

    #[test]
    fn oauth_pool_identity_separates_profiles_without_tokens() {
        let url = "https://example.com/mcp".to_string();
        let first = ServerKey::OAuth {
            url: url.clone(),
            profile: "personal".into(),
        };
        let second = ServerKey::OAuth {
            url,
            profile: "work".into(),
        };
        assert!(first != second);
    }

    #[test]
    fn oauth_policy_fails_closed_without_forwarding_credentials() {
        let spec = ServerSpec::Http {
            name: "notion".into(),
            url: "https://mcp.notion.com/mcp".into(),
            headers: HashMap::new(),
        };
        let mut cfg = AcpMcpConfig::default();
        cfg.oauth_servers.insert(
            "notion".into(),
            crate::config::McpOAuthServer {
                url: "https://mcp.notion.com/mcp".into(),
                profile: "default".into(),
                client_id: None,
                scope: None,
            },
        );
        let message = match create_client(&spec, &cfg) {
            Err(message) => message,
            Ok(_) => panic!("OAuth transport must fail closed until supported"),
        };
        assert!(message.contains("auth_required"));
        assert!(!message.contains("Bearer"));
        let with_auth = ServerSpec::Http {
            name: "notion".into(),
            url: "https://mcp.notion.com/mcp".into(),
            headers: HashMap::from([("authorization".into(), "secret".into())]),
        };
        let message = match create_client(&with_auth, &cfg) {
            Err(message) => message,
            Ok(_) => panic!("static authorization cannot mix with OAuth"),
        };
        assert!(message.contains("remove forwarded headers"));
        assert!(!message.contains("secret"));
    }

    #[tokio::test]
    async fn current_executable_detection_is_path_based() {
        let current = std::env::current_exe().unwrap().canonicalize().unwrap();
        let current_spec = ServerSpec::Stdio {
            name: "any-alias".to_string(),
            command: current.to_string_lossy().into_owned(),
            args: vec!["--mcp".to_string()],
            env: HashMap::new(),
        };
        let other_spec = ServerSpec::Stdio {
            name: "daimonos".to_string(),
            command: current
                .with_extension("other")
                .to_string_lossy()
                .into_owned(),
            args: vec!["--mcp".to_string()],
            env: HashMap::new(),
        };

        assert!(
            current_spec
                .points_to_current_executable(&current, None)
                .await
        );
        assert!(
            !other_spec
                .points_to_current_executable(&current, None)
                .await
        );
    }

    #[tokio::test]
    async fn bare_command_resolution_uses_path() {
        let directory = tempfile::tempdir().unwrap();
        let command = directory.path().join("daimonos-path-test");
        std::fs::write(&command, "test").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let expected = command.canonicalize().unwrap();
        let search_path = std::env::join_paths([directory.path()]).unwrap();

        assert_eq!(
            canonicalize_command("daimonos-path-test", Some(&search_path)).await,
            Some(expected)
        );
    }

    #[tokio::test]
    async fn bare_command_resolution_rejects_non_executables() {
        let directory = tempfile::tempdir().unwrap();
        let search_path = std::env::join_paths([directory.path()]).unwrap();
        std::fs::create_dir(directory.path().join("directory")).unwrap();

        assert_eq!(
            canonicalize_command("directory", Some(&search_path)).await,
            None
        );

        #[cfg(unix)]
        {
            let file = directory.path().join("plain-file");
            std::fs::write(&file, "test").unwrap();
            assert_eq!(
                canonicalize_command("plain-file", Some(&search_path)).await,
                None
            );
        }
    }

    #[test]
    fn identity_detection_requires_exact_namespaced_marker() {
        let matching = serde_json::Map::from_iter([(
            DAIMONOS_MCP_META_KEY.to_string(),
            Value::String(DAIMONOS_MCP_META_VALUE.to_string()),
        )]);
        let wrong_value = serde_json::Map::from_iter([(
            DAIMONOS_MCP_META_KEY.to_string(),
            Value::String("acp".to_string()),
        )]);
        let name_only = serde_json::Map::from_iter([(
            "name".to_string(),
            Value::String("daimonos".to_string()),
        )]);

        assert!(metadata_has_daimonos_identity(Some(&matching)));
        assert!(!metadata_has_daimonos_identity(Some(&wrong_value)));
        assert!(!metadata_has_daimonos_identity(Some(&name_only)));
        assert!(!metadata_has_daimonos_identity(None));
    }

    // --- namespaced_name ---

    #[test]
    fn namespaced_name_basic() {
        assert_eq!(
            namespaced_name("linear", "create_issue"),
            "mcp__linear__create_issue"
        );
    }

    #[test]
    fn namespaced_name_sanitizes_disallowed_chars() {
        let n = namespaced_name("my server.io", "do/it");
        assert_eq!(n, "mcp__my_server_io__do_it");
        assert!(n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    #[test]
    fn namespaced_name_truncates_to_64() {
        let long_tool = "t".repeat(200);
        let n = namespaced_name("srv", &long_tool);
        assert_eq!(n.len(), 64);
    }

    // --- resolve_name / collisions ---

    #[test]
    fn resolve_name_registers_unique() {
        let native = native_set(&["read_file"]);
        let mut used = native.clone();
        let name = resolve_name("linear", "create_issue", &native, &mut used).unwrap();
        assert_eq!(name, "mcp__linear__create_issue");
        assert!(used.contains("mcp__linear__create_issue"));
    }

    #[test]
    fn resolve_name_native_wins_collision_drops_remote() {
        // A remote tool that namespaces onto a native name is dropped.
        let native = native_set(&["mcp__x__read_file"]);
        let mut used = native.clone();
        assert!(resolve_name("x", "read_file", &native, &mut used).is_none());
    }

    #[test]
    fn resolve_name_remote_vs_remote_suffixes() {
        let native = native_set(&["read_file"]);
        let mut used = native.clone();
        let first = resolve_name("srv", "tool", &native, &mut used).unwrap();
        let second = resolve_name("srv", "tool", &native, &mut used).unwrap();
        assert_eq!(first, "mcp__srv__tool");
        assert_eq!(second, "mcp__srv__tool__2");
        assert_ne!(first, second);
    }

    #[test]
    fn discovered_schema_preserves_optional_filters_on_provider_wire() {
        let upstream = serde_json::json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "customView": {"type": "string", "minLength": 1},
                "filters": {"type": "object", "additionalProperties": false,
                    "properties": {"cursor": {"anyOf": [{"type":"string"}, {"type":"null"}]}}}
            }
        });
        let parsed: rust_mcp_sdk::schema::ToolInputSchema =
            serde_json::from_value(upstream.clone()).unwrap();
        let schema = crate::providers::ToolSchema {
            name: "mcp__mock__list_initiatives".into(),
            description: "mock schema fidelity".into(),
            input_schema: serde_json::to_value(parsed).unwrap(),
        };
        let wire = crate::providers::openai::tools_to_wire(&[schema]);
        let parameters = &wire[0]["parameters"];
        assert!(parameters.get("required").is_none());
        assert_eq!(parameters["properties"], upstream["properties"]);
        assert_eq!(wire[0]["strict"], false);

        // The incident's configured provider is OpenRouter, not native OpenAI.
        // Confirm that adapter also leaves optional fields optional.
        let router = crate::providers::openrouter::tools_to_wire(&[crate::providers::ToolSchema {
            name: "mcp__mock__list_initiatives".into(),
            description: "mock schema fidelity".into(),
            input_schema: serde_json::to_value(
                serde_json::from_value::<rust_mcp_sdk::schema::ToolInputSchema>(upstream.clone())
                    .unwrap(),
            )
            .unwrap(),
        }]);
        let parameters = &router[0]["function"]["parameters"];
        assert!(parameters.get("required").is_none());
        assert_eq!(parameters["properties"], upstream["properties"]);
        assert_eq!(router[0]["function"]["strict"], false);
    }

    /// Exercise discovery, provider HTTP declarations and remote dispatch, not
    /// just ToolInputSchema serialization. The mock server enforces the source
    /// fixture's required/minLength rules without filling absent arguments.
    #[tokio::test]
    async fn optional_filters_round_trip_through_discovery_provider_and_dispatch() {
        use crate::providers::{CompleteOpts, Context, LlmProvider};
        use axum::{extract::State, routing::post, Json, Router};
        use serde_json::json;

        let upstream = json!({
            "type": "object",
            "properties": {
                "project": {"type": "string"},
                "customView": {"type": "string", "minLength": 1},
                "includeArchived": {"type": "boolean", "default": false},
                "limit": {"type": "number", "default": 50},
                "fields": {"type": "array", "items": {"type": "string"}},
                "assignee": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                "filters": {"type": "object", "additionalProperties": false,
                    "properties": {"cursor": {"type": ["string", "null"]}}}
            }
        });
        let mut required = upstream.clone();
        required["required"] = json!(["project"]);
        let mut empty_required = upstream.clone();
        empty_required["required"] = json!([]);
        let schemas = json!({
            "list_issues": upstream,
            "required_project": required,
            "empty_required": empty_required,
            "save_comment": {
                "type": "object", "required": ["body"],
                "properties": {
                    "body": {"type": "string"},
                    "issueId": {"type": "string"},
                    "parentId": {"type": "string"},
                    "statusUpdateId": {"type": "string"},
                    "statusUpdateType": {"type": "string", "enum": ["project", "initiative"]}
                }
            }
        });
        let received = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        async fn mcp(
            State((schemas, received)): State<(Value, Arc<std::sync::Mutex<Vec<Value>>>)>,
            Json(request): Json<Value>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            let Some(id) = request.get("id") else {
                return axum::http::StatusCode::ACCEPTED.into_response();
            };
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({
                    "protocolVersion": LATEST_PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "schema-fixture", "version": "1"}
                }),
                "tools/list" => json!({"tools": schemas.as_object().unwrap().iter()
                    .map(|(name, schema)| json!({"name": name, "inputSchema": schema}))
                    .collect::<Vec<_>>()}),
                "tools/call" => {
                    let params = &request["params"];
                    let args = &params["arguments"];
                    let schema = &schemas[params["name"].as_str().unwrap()];
                    received.lock().unwrap().push(params.clone());
                    let missing_required = schema
                        .get("required")
                        .and_then(Value::as_array)
                        .is_some_and(|keys| {
                            keys.iter()
                                .any(|key| args.get(key.as_str().unwrap()).is_none())
                        });
                    let too_short = args.get("customView").is_some_and(|value| {
                        value.as_str().is_none_or(|text| {
                            text.chars().count()
                                < schema["properties"]["customView"]["minLength"]
                                    .as_u64()
                                    .unwrap() as usize
                        })
                    });
                    json!({"content": [{"type": "text", "text": "fixture result"}],
                        "isError": missing_required || too_short ||
                            (params["name"] == "save_comment" && args.get("statusUpdateType").is_some()
                                && args.get("statusUpdateId").and_then(Value::as_str).is_none_or(str::is_empty))})
                }
                method => panic!("unexpected fixture method: {method}"),
            };
            Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/mcp", post(mcp))
            .with_state((schemas.clone(), received.clone()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let bridge = McpBridge::build_with_pool(
            vec![ServerSpec::Http {
                name: "fixture".into(),
                url,
                headers: HashMap::new(),
            }],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
            McpClientPool::new(),
        )
        .await;
        assert_eq!(bridge.tools().len(), 4, "{:?}", bridge.diagnostics());
        for tool in bridge.tools() {
            let original = tool.name.strip_prefix("mcp__fixture__").unwrap();
            assert_eq!(
                tool.input_schema["properties"],
                schemas[original]["properties"]
            );
            if original == "required_project" {
                assert_eq!(tool.input_schema["required"], json!(["project"]));
            } else if original == "save_comment" {
                assert_eq!(tool.input_schema["required"], json!(["body"]));
            } else {
                assert!(tool.input_schema.get("required").is_none());
            }
        }
        let intended = json!({"project": "P-INFRA-247", "includeArchived": true,
            "limit": 250, "fields": ["id", "title", "project", "url"]});
        let response = json!({"choices": [{"message": {"role": "assistant",
            "tool_calls": [{"id": "call_fixture", "type": "function", "function": {
                "name": "mcp__fixture__list_issues", "arguments": intended.to_string()
            }}]}, "finish_reason": "tool_calls"}]});
        let (base_url, captured) = crate::providers::test_support::mock_http_server(
            "200 OK",
            "application/json",
            response.to_string(),
        )
        .await;
        let provider =
            crate::providers::openrouter::OpenRouterProvider::new("fixture-key".into(), base_url)
                .unwrap();
        let response = provider
            .complete(
                &Context {
                    tools: bridge.tools().to_vec(),
                    messages: vec![],
                    system: None,
                    stable_prefix_len: 0,
                },
                &CompleteOpts {
                    model: "fixture/model".into(),
                    ..CompleteOpts::default()
                },
            )
            .await;
        let request = captured.await.unwrap();
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        for declaration in body["tools"].as_array().unwrap() {
            let function = &declaration["function"];
            let tool = bridge
                .tools()
                .iter()
                .find(|tool| tool.name == function["name"])
                .unwrap();
            assert_eq!(function["parameters"], tool.input_schema);
            assert_eq!(function["strict"], false);
        }
        let crate::providers::ContentBlock::ToolCall { name, input, .. } = &response.content[0]
        else {
            panic!("expected structured provider tool call");
        };
        assert_eq!(input, &intended);
        assert!(!bridge.call(name, input).await.unwrap().is_error);
        for (tool, args, is_error) in [
            ("list_issues", json!({"project": "P-INFRA-247"}), false),
            (
                "list_issues",
                json!({"project": "P-INFRA-247", "assignee": null}),
                false,
            ),
            ("list_issues", json!({"customView": ""}), true),
            ("required_project", json!({}), true),
            ("required_project", json!({"project": "P-INFRA-251"}), false),
            ("empty_required", json!({}), false),
            (
                "save_comment",
                json!({"issueId": "SAUL-623", "body": "Test comment"}),
                false,
            ),
            (
                "save_comment",
                json!({"parentId": "fixture-thread", "body": "Test reply"}),
                false,
            ),
            (
                "save_comment",
                json!({"statusUpdateId": "fixture-update", "statusUpdateType": "project", "body": "Test update comment"}),
                false,
            ),
            (
                "save_comment",
                json!({"issueId": "SAUL-623", "body": "Test comment", "statusUpdateId": "", "statusUpdateType": "project"}),
                true,
            ),
            (
                "save_comment",
                json!({"issueId": "SAUL-623", "body": "Test comment", "statusUpdateId": null, "statusUpdateType": "project"}),
                true,
            ),
        ] {
            assert_eq!(
                bridge
                    .call(&format!("mcp__fixture__{tool}"), &args)
                    .await
                    .unwrap()
                    .is_error,
                is_error
            );
            assert_eq!(received.lock().unwrap().last().unwrap()["arguments"], args);
        }
        assert_eq!(received.lock().unwrap()[0]["arguments"], intended);
        bridge.shutdown().await;
        server.abort();
    }

    // --- result_to_outcome ---

    #[test]
    fn result_to_outcome_joins_text_blocks() {
        use rust_mcp_sdk::schema::TextContent;
        let result = CallToolResult {
            content: vec![
                ContentBlock::TextContent(TextContent::new("line1".to_string(), None, None)),
                ContentBlock::TextContent(TextContent::new("line2".to_string(), None, None)),
            ],
            is_error: None,
            meta: None,
            structured_content: None,
        };
        let outcome = result_to_outcome(result);
        assert_eq!(outcome.content, "line1\nline2");
        assert!(!outcome.is_error);
    }

    #[test]
    fn result_to_outcome_marks_error() {
        let result = CallToolResult {
            content: vec![],
            is_error: Some(true),
            meta: None,
            structured_content: None,
        };
        let outcome = result_to_outcome(result);
        assert!(outcome.is_error);
        assert!(
            !outcome.transient,
            "opaque server errors are not transport timeouts"
        );
    }

    #[test]
    fn opaque_timeout_text_is_not_transient() {
        use rust_mcp_sdk::schema::TextContent;
        let result = CallToolResult {
            content: vec![ContentBlock::TextContent(TextContent::new(
                "connection timed out".into(),
                None,
                None,
            ))],
            is_error: Some(true),
            meta: None,
            structured_content: None,
        };
        assert!(!result_to_outcome(result).transient);
    }

    // --- build: fail-open + disabled ---

    #[tokio::test]
    async fn build_disabled_returns_empty() {
        let cfg = AcpMcpConfig {
            enabled: false,
            ..AcpMcpConfig::default()
        };
        let spec = ServerSpec::Stdio {
            name: "x".to_string(),
            command: "true".to_string(),
            args: vec![],
            env: HashMap::new(),
        };
        let bridge = McpBridge::build(vec![spec], &cfg, &native_set(&[]), None, None).await;
        assert!(bridge.tools().is_empty());
        assert_eq!(bridge.server_count(), 0);
    }

    #[tokio::test]
    async fn build_fail_open_skips_bad_server() {
        // A command that doesn't exist / isn't an MCP server must be skipped
        // without failing the whole bridge.
        let cfg = AcpMcpConfig {
            init_timeout_secs: 2,
            ..AcpMcpConfig::default()
        };
        let spec = ServerSpec::Stdio {
            name: "broken".to_string(),
            command: "daimonos-nonexistent-binary-xyz".to_string(),
            args: vec![],
            env: HashMap::new(),
        };
        let bridge = McpBridge::build(vec![spec], &cfg, &native_set(&[]), None, None).await;
        assert!(bridge.tools().is_empty());
        assert_eq!(bridge.server_count(), 0);
        assert!(bridge.had_connection_failures());
        assert!(
            bridge
                .diagnostics()
                .iter()
                .any(|message| message.contains("broken") && message.contains("failed")),
            "failed server must remain visible to the ACP frontend"
        );
    }

    #[tokio::test]
    async fn limit_diagnostic_is_not_a_retryable_connection_failure() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let cfg = AcpMcpConfig {
            max_servers: 1,
            ..AcpMcpConfig::default()
        };
        let spec = |name: &str| ServerSpec::Stdio {
            name: name.to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: HashMap::from([("SERVER_NAME".to_string(), name.to_string())])
                .into_iter()
                .chain(crate::test_support::home_env())
                .collect(),
        };
        let bridge = McpBridge::build(
            vec![spec("connected"), spec("skipped")],
            &cfg,
            &native_set(&[]),
            None,
            None,
        )
        .await;
        assert!(!bridge.diagnostics().is_empty());
        assert!(!bridge.had_connection_failures());
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn build_times_out_on_unresponsive_server_within_single_deadline() {
        // A process that launches but never speaks MCP (sleep) must time out on
        // the initialize handshake, be cleaned up, and be skipped — without the
        // whole build taking multiple init_timeouts (#990 review: single
        // handshake deadline covering initialize + tools/list).
        if which_sleep().is_none() {
            eprintln!("skipping: no `sleep` binary");
            return;
        }
        let cfg = AcpMcpConfig {
            init_timeout_secs: 1,
            ..AcpMcpConfig::default()
        };
        let spec = ServerSpec::Stdio {
            name: "asleep".to_string(),
            command: "sleep".to_string(),
            args: vec!["30".to_string()],
            env: HashMap::new(),
        };
        let start = std::time::Instant::now();
        let bridge = McpBridge::build(vec![spec], &cfg, &native_set(&[]), None, None).await;
        let elapsed = start.elapsed();
        assert!(bridge.tools().is_empty());
        assert_eq!(bridge.server_count(), 0);
        // One server, single ~1s deadline: comfortably under 5s. A regression
        // to per-call timeouts (initialize + list) would still pass here, but a
        // regression that hangs on the child (no cleanup) would blow this.
        assert!(
            elapsed < Duration::from_secs(5),
            "build should be bounded by the handshake deadline, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn build_connects_unresponsive_servers_with_bounded_concurrency() {
        if which_sleep().is_none() {
            eprintln!("skipping: no `sleep` binary");
            return;
        }
        let cfg = AcpMcpConfig {
            init_timeout_secs: 2,
            max_concurrent_connects: 3,
            ..AcpMcpConfig::default()
        };
        let specs = (0..3)
            .map(|index| ServerSpec::Stdio {
                name: format!("asleep-{index}"),
                command: "sleep".to_string(),
                args: vec!["30".to_string()],
                // Distinct inert env values make these distinct transport
                // configs. Identical configs are intentionally serialized and
                // deduplicated by the shared pool (#1008).
                env: HashMap::from([("TEST_SERVER_INDEX".to_string(), index.to_string())]),
            })
            .collect();

        let start = std::time::Instant::now();
        let bridge = McpBridge::build(specs, &cfg, &native_set(&[]), None, None).await;
        let elapsed = start.elapsed();

        assert!(bridge.tools().is_empty());
        assert_eq!(bridge.server_count(), 0);
        // Three sequential two-second handshakes take at least six seconds.
        // With fan-out three they share one timeout window. A five-second bound
        // leaves roughly three seconds of CI scheduling headroom over the
        // expected concurrent runtime while still rejecting the old behavior.
        assert!(
            elapsed < Duration::from_secs(5),
            "three handshakes should run concurrently, took {elapsed:?}"
        );
    }

    fn which_sleep() -> Option<()> {
        std::process::Command::new("sleep")
            .arg("0")
            .status()
            .ok()
            .filter(|s| s.success())
            .map(|_| ())
    }

    #[tokio::test]
    async fn build_respects_http_disabled() {
        let cfg = AcpMcpConfig {
            allow_http: false,
            init_timeout_secs: 2,
            ..AcpMcpConfig::default()
        };
        let spec = ServerSpec::Http {
            name: "remote".to_string(),
            url: "http://127.0.0.1:1/mcp".to_string(),
            headers: HashMap::new(),
        };
        let bridge = McpBridge::build(vec![spec], &cfg, &native_set(&[]), None, None).await;
        assert!(bridge.tools().is_empty());
    }

    #[tokio::test]
    async fn call_unknown_tool_returns_none() {
        let bridge = McpBridge::empty();
        assert!(bridge
            .call("mcp__x__y", &serde_json::json!({}))
            .await
            .is_none());
        assert!(!bridge.handles("mcp__x__y"));
    }

    // --- live round-trip against a real MCP server (daimonos --mcp) ---

    /// Locate the built `daimonos` binary next to the test executable. Returns
    /// `None` when it can't be found, so the live test skips instead of failing
    /// in environments where only the test harness was built.
    fn daimonos_binary() -> Option<std::path::PathBuf> {
        let test_exe = std::env::current_exe().ok()?;
        // target/debug/deps/daimonos-<hash> → target/debug/daimonos
        let deps_dir = test_exe.parent()?;
        let target_dir = deps_dir.parent()?;
        let candidate = target_dir.join(if cfg!(windows) {
            "daimonos.exe"
        } else {
            "daimonos"
        });
        candidate.exists().then_some(candidate)
    }

    #[cfg(target_os = "linux")]
    fn thread_cpu_ticks(name: &str) -> Option<u64> {
        for task in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
            let path = task.path();
            let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
                continue;
            };
            if comm.trim() != name {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
                continue;
            };
            let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
            let user = fields.get(11)?.parse::<u64>().ok()?;
            let system = fields.get(12)?.parse::<u64>().ok()?;
            return Some(user.saturating_add(system));
        }
        None
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn idle_stdio_bridge_does_not_spin_runtime_worker() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("mcp-idle-test")
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            tokio::spawn(async {}).await.unwrap();
            let baseline_before =
                thread_cpu_ticks("mcp-idle-test").expect("runtime worker must exist");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let baseline_after =
                thread_cpu_ticks("mcp-idle-test").expect("runtime worker must exist");
            let baseline = baseline_after.saturating_sub(baseline_before);

            let spec = ServerSpec::Stdio {
                name: "idle".to_string(),
                command: bin.to_string_lossy().into_owned(),
                args: vec![
                    "--mcp".to_string(),
                    "-w".to_string(),
                    workspace.path().to_string_lossy().into_owned(),
                ],
                env: crate::test_support::home_env(),
            };
            let bridge = McpBridge::build(
                vec![spec],
                &AcpMcpConfig::default(),
                &native_set(&[]),
                None,
                None,
            )
            .await;
            assert_eq!(bridge.server_count(), 1);

            let before = thread_cpu_ticks("mcp-idle-test").expect("runtime worker must exist");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let after = thread_cpu_ticks("mcp-idle-test").expect("runtime worker must exist");
            let consumed = after.saturating_sub(before);
            let allowed = baseline.saturating_add(10);

            bridge.shutdown().await;
            assert!(
                consumed <= allowed,
                "idle MCP stderr monitor consumed {consumed} CPU ticks in 500ms \
                 (baseline {baseline}, allowed {allowed})"
            );
        });
    }

    #[tokio::test]
    async fn live_round_trip_against_daimonos_mcp() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("hello.txt"), "hi there").unwrap();

        let spec = ServerSpec::Stdio {
            name: "self".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let cfg = AcpMcpConfig {
            init_timeout_secs: 30,
            call_timeout_secs: 30,
            ..AcpMcpConfig::default()
        };
        let native = native_set(&["read_file", "write_file"]);
        let bridge = McpBridge::build(vec![spec], &cfg, &native, None, None).await;

        assert_eq!(
            bridge.server_count(),
            1,
            "expected the self MCP server to connect"
        );
        // Every remote tool is namespaced, so the remote read_file is exposed as
        // mcp__self__read_file and does NOT collide with the native read_file —
        // that's the point of namespacing (native-wins only fires on an exact
        // namespaced-name clash, covered by resolve_name_native_wins_*).
        assert!(
            bridge
                .tools()
                .iter()
                .all(|t| t.name.starts_with("mcp__self__")),
            "all remote tools must be namespaced"
        );
        assert!(
            bridge.handles("mcp__self__read_file"),
            "remote read_file should be exposed under its namespaced name"
        );

        // Call a remote tool that exists on daimonos --mcp: ls the workspace.
        let ls_name = bridge
            .tools()
            .iter()
            .map(|t| t.name.clone())
            .find(|n| n == "mcp__self__ls")
            .expect("daimonos --mcp should expose an ls tool");
        let outcome = bridge
            .call(&ls_name, &serde_json::json!({}))
            .await
            .expect("ls should dispatch");
        assert!(!outcome.is_error, "ls call errored: {}", outcome.content);
        assert!(
            outcome.content.contains("hello.txt"),
            "ls output should list the workspace file, got: {}",
            outcome.content
        );

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn production_bridge_rejects_daimonos_mcp_identity() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let spec = ServerSpec::Stdio {
            name: "renamed-global-server".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let pool = McpClientPool::new();
        let bridge = McpBridge::build_with_pool(
            vec![spec],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
            pool.clone(),
        )
        .await;

        assert_eq!(bridge.server_count(), 0);
        assert!(bridge.tools().is_empty());
        assert!(!bridge.had_connection_failures());
        assert!(bridge
            .diagnostics()
            .iter()
            .any(|message| message.contains("renamed-global-server")
                && message.to_lowercase().contains("refused")
                && message.to_lowercase().contains("daimonos mcp")));
        assert_eq!(pool.entry_count().await, 0);
    }

    #[tokio::test]
    async fn production_bridge_skips_current_executable_before_launch() {
        let current = std::env::current_exe().unwrap();
        let spec = ServerSpec::Stdio {
            name: "local-daimonos".to_string(),
            command: current.to_string_lossy().into_owned(),
            args: vec!["this-would-run-the-test-harness".to_string()],
            env: HashMap::new(),
        };
        let pool = McpClientPool::new();
        let bridge = McpBridge::build_with_pool(
            vec![spec],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
            pool.clone(),
        )
        .await;

        assert_eq!(bridge.server_count(), 0);
        assert!(!bridge.had_connection_failures());
        assert!(bridge
            .diagnostics()
            .iter()
            .any(|message| message.contains("local-daimonos")));
        assert_eq!(pool.slot_count().await, 0);
    }

    #[tokio::test]
    async fn refused_self_connection_is_counted_and_surfaced_as_a_prohibition() {
        // A forwarded spec that resolves to the daimonos binary itself must be
        // refused *loudly*: a queryable count plus a diagnostic that names the
        // prohibition, not a silent absence. (task #1116, scope item 1.)
        let current = std::env::current_exe().unwrap();
        let spec = ServerSpec::Stdio {
            name: "sneaky-self".to_string(),
            command: current.to_string_lossy().into_owned(),
            args: vec!["would-run-the-harness".to_string()],
            env: HashMap::new(),
        };
        let pool = McpClientPool::new();
        let bridge = McpBridge::build_with_pool(
            vec![spec],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
            pool.clone(),
        )
        .await;

        assert_eq!(bridge.server_count(), 0);
        assert!(bridge.tools().is_empty());
        assert!(!bridge.had_connection_failures());
        // Queryable, not just a log line.
        assert_eq!(bridge.refused_self_connections(), 1);
        assert!(
            bridge
                .diagnostics()
                .iter()
                .any(|m| m.contains("sneaky-self")
                    && m.to_lowercase().contains("refused")
                    && m.to_lowercase().contains("self")),
            "refusal must be surfaced as an explicit prohibition, got: {:?}",
            bridge.diagnostics()
        );
    }

    #[tokio::test]
    async fn self_dispatch_is_refused_by_provenance_not_by_name() {
        // The dispatch guard keys on PROVENANCE (a tool name under a rejected
        // self-server's namespace prefix), never on a bare native tool name —
        // so a leaf `mcp` server dispatching its own native tools is untouched.
        // (task #1116, scope item 2.)
        let current = std::env::current_exe().unwrap();
        let spec = ServerSpec::Stdio {
            name: "selfsrv".to_string(),
            command: current.to_string_lossy().into_owned(),
            args: vec!["would-run-the-harness".to_string()],
            env: HashMap::new(),
        };
        let bridge = McpBridge::build_with_pool(
            vec![spec],
            &AcpMcpConfig::default(),
            &native_set(&["exec"]),
            None,
            None,
            McpClientPool::new(),
        )
        .await;

        // A name under the rejected self-server's namespace is a prohibited
        // self-dispatch.
        let namespaced = namespaced_name("selfsrv", "exec");
        let refusal = bridge.self_dispatch_refused(&namespaced).await;
        assert!(
            refusal
                .as_deref()
                .is_some_and(|r| r.to_lowercase().contains("self")),
            "expected a prohibition reason for {namespaced}, got {refusal:?}"
        );
        // A native tool name is NOT refused by provenance (leaf mcp server must
        // keep dispatching its own tools).
        assert_eq!(bridge.self_dispatch_refused("exec").await, None);
        // An unrelated unknown name is not this bridge's concern.
        assert_eq!(bridge.self_dispatch_refused("totally_unknown").await, None);
    }

    #[tokio::test]
    async fn self_dispatch_refusal_does_not_false_positive_on_a_live_route() {
        // Regression (codeJung PR #113): namespace-prefix sanitization is
        // many-to-one, so a legitimate forwarded server can share a refused
        // self-server's prefix. A name that IS a live route must never be
        // refused — a refused self-server contributes no routes, so a live
        // route is always legitimately served. (task #1116.)
        let mut bridge = McpBridge::empty();
        // Simulate a refused self-server whose sanitized prefix is `mcp__s_v__`.
        bridge
            .refused_self_prefixes
            .push(self_namespace_prefix("s.v"));
        let colliding = namespaced_name("s.v", "do_it"); // sanitizes into the same prefix
                                                         // With no live route, a name under the refused prefix is refused.
        assert!(
            bridge.self_dispatch_refused(&colliding).await.is_some(),
            "a non-route name under a refused prefix should be refused"
        );
        // Register that exact name as a live route (a legitimate colliding
        // server): it must now be allowed through.
        bridge.runtime.get_mut().routes.insert(
            colliding.clone(),
            Route {
                lease: 0,
                original: "do_it".to_string(),
            },
        );
        assert_eq!(
            bridge.self_dispatch_refused(&colliding).await,
            None,
            "a live route must never be refused, even under a colliding prefix"
        );
    }

    #[tokio::test]
    async fn self_connect_policy_reject_is_the_production_default() {
        // Every production bridge builder derives `SelfConnectPolicy::Reject`,
        // so the guard cannot be silently dropped by a new caller and `mcp`
        // mode is covered the instant it ever forwards. (task #1116, items 3/4.)
        let current = std::env::current_exe().unwrap();
        let spec = ServerSpec::Stdio {
            name: "nested-daimonos".to_string(),
            command: current.to_string_lossy().into_owned(),
            args: vec!["would-run-the-harness".to_string()],
            env: HashMap::new(),
        };
        // `build_with_pool_policy` with the production policy must reject.
        let bridge = McpBridge::build_with_pool_policy(
            vec![spec],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
            McpClientPool::new(),
            SelfConnectPolicy::Reject,
        )
        .await;
        assert_eq!(bridge.server_count(), 0);
        assert_eq!(bridge.refused_self_connections(), 1);
    }

    #[tokio::test]
    async fn partial_connection_failure_keeps_healthy_server_and_diagnostic() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let broken = ServerSpec::Stdio {
            name: "broken".to_string(),
            command: "daimonos-nonexistent-binary-xyz".to_string(),
            args: vec![],
            env: HashMap::new(),
        };
        let healthy = ServerSpec::Stdio {
            name: "healthy".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };

        let bridge = McpBridge::build(
            vec![broken, healthy],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
        )
        .await;

        assert!(bridge.handles("mcp__healthy__read_file"));
        assert!(bridge
            .diagnostics()
            .iter()
            .any(|message| message.contains("broken")));
        bridge.shutdown().await;
    }

    /// #1616: permission lists name remote tools as `server/tool` (the
    /// forwarded server name plus the server's own tool name), never by the
    /// sanitized, de-duplicated exposed name.
    #[tokio::test]
    async fn permission_key_maps_exposed_name_to_server_slash_tool() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let server = ServerSpec::Stdio {
            name: "notion".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };

        let bridge = McpBridge::build(
            vec![server],
            &AcpMcpConfig::default(),
            &native_set(&[]),
            None,
            None,
        )
        .await;

        assert_eq!(
            bridge.permission_key("mcp__notion__read_file"),
            Some("notion/read_file")
        );
        assert_eq!(bridge.permission_key("read_file"), None);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn shared_pool_deduplicates_concurrent_bridges_and_releases_last_lease() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("pooled-marker.txt"), "shared").unwrap();
        let spec = |name: &str| ServerSpec::Stdio {
            name: name.to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let cfg = AcpMcpConfig {
            init_timeout_secs: 30,
            call_timeout_secs: 30,
            shared_pool_enabled: true,
            ..AcpMcpConfig::default()
        };
        let pool = McpClientPool::new();
        let native = native_set(&[]);

        let (first, second) = tokio::join!(
            McpBridge::build_with_pool_policy(
                vec![spec("first")],
                &cfg,
                &native,
                None,
                Some("session-first".to_string()),
                pool.clone(),
                SelfConnectPolicy::Allow,
            ),
            McpBridge::build_with_pool_policy(
                vec![spec("second")],
                &cfg,
                &native,
                None,
                Some("session-second".to_string()),
                pool.clone(),
                SelfConnectPolicy::Allow,
            )
        );

        assert_eq!(pool.entry_count().await, 1);
        assert_eq!(pool.lease_count().await, 2);
        assert_eq!(first.server_count(), 1);
        assert_eq!(second.server_count(), 1);
        assert!(first.handles("mcp__first__ls"));
        assert!(second.handles("mcp__second__ls"));

        first.shutdown().await;
        assert_eq!(pool.entry_count().await, 1);
        assert_eq!(pool.lease_count().await, 1);
        let outcome = second
            .call("mcp__second__ls", &serde_json::json!({}))
            .await
            .expect("second bridge should still route");
        assert!(
            !outcome.is_error && outcome.content.contains("pooled-marker.txt"),
            "remaining lease should keep shared client alive: {}",
            outcome.content
        );

        second.shutdown().await;
        assert_eq!(pool.entry_count().await, 0);
        assert_eq!(pool.lease_count().await, 0);
        assert!(second
            .call("mcp__second__ls", &serde_json::json!({}))
            .await
            .is_none());
        // Idempotent repeated teardown must not underflow lease counts.
        second.shutdown().await;
        assert_eq!(pool.entry_count().await, 0);
    }

    #[tokio::test]
    async fn shared_pool_does_not_cache_failed_connections() {
        let cfg = AcpMcpConfig {
            init_timeout_secs: 1,
            shared_pool_enabled: true,
            ..AcpMcpConfig::default()
        };
        let pool = McpClientPool::new();
        let bad = ServerSpec::Stdio {
            name: "broken".to_string(),
            command: "daimonos-nonexistent-binary-xyz".to_string(),
            args: vec![],
            env: HashMap::new(),
        };

        let bridge =
            McpBridge::build_with_pool(vec![bad], &cfg, &native_set(&[]), None, None, pool.clone())
                .await;

        assert_eq!(bridge.server_count(), 0);
        assert_eq!(pool.entry_count().await, 0);
        assert_eq!(pool.lease_count().await, 0);

        // A later acquisition prunes stale Weak slots before inserting its
        // own, so repeated failures across distinct configs remain bounded.
        let other_bad = ServerSpec::Stdio {
            name: "also-broken".to_string(),
            command: "another-nonexistent-binary-xyz".to_string(),
            args: vec![],
            env: HashMap::new(),
        };
        let other_bridge = McpBridge::build_with_pool(
            vec![other_bad],
            &cfg,
            &native_set(&[]),
            None,
            None,
            pool.clone(),
        )
        .await;
        assert_eq!(other_bridge.server_count(), 0);
        assert!(pool.slot_count().await <= 1);
    }

    #[tokio::test]
    async fn shared_pool_config_opt_out_uses_private_pool() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        let workspace = tempfile::tempdir().unwrap();
        let spec = ServerSpec::Stdio {
            name: "isolated".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let cfg = AcpMcpConfig {
            init_timeout_secs: 30,
            shared_pool_enabled: false,
            ..AcpMcpConfig::default()
        };
        let process_pool = McpClientPool::new();

        let bridge = McpBridge::build_with_pool_policy(
            vec![spec],
            &cfg,
            &native_set(&[]),
            None,
            None,
            process_pool.clone(),
            SelfConnectPolicy::Allow,
        )
        .await;

        assert_eq!(bridge.server_count(), 1);
        assert_eq!(process_pool.entry_count().await, 0);
        assert_eq!(bridge.pool.entry_count().await, 1);
        bridge.shutdown().await;
        assert_eq!(bridge.pool.entry_count().await, 0);
    }

    #[tokio::test]
    async fn concurrent_build_registers_tools_in_forwarded_order() {
        let Some(bin) = daimonos_binary() else {
            eprintln!("skipping: daimonos binary not found next to test exe");
            return;
        };
        if std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .status()
            .map_or(true, |status| !status.success())
        {
            eprintln!("skipping: no `sh` binary");
            return;
        }
        let first_workspace = tempfile::tempdir().unwrap();
        let second_workspace = tempfile::tempdir().unwrap();
        std::fs::write(first_workspace.path().join("marker.txt"), "first").unwrap();
        std::fs::write(second_workspace.path().join("marker.txt"), "second").unwrap();

        // Delay the first forwarded server so the second finishes connecting
        // first. Registration must still follow vector order.
        let first = ServerSpec::Stdio {
            name: "duplicate".to_string(),
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "sleep 1; exec \"$1\" --mcp -w \"$2\"".to_string(),
                "sh".to_string(),
                bin.to_string_lossy().into_owned(),
                first_workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let second = ServerSpec::Stdio {
            name: "duplicate".to_string(),
            command: bin.to_string_lossy().into_owned(),
            args: vec![
                "--mcp".to_string(),
                "-w".to_string(),
                second_workspace.path().to_string_lossy().into_owned(),
            ],
            env: crate::test_support::home_env(),
        };
        let cfg = AcpMcpConfig {
            init_timeout_secs: 30,
            call_timeout_secs: 30,
            max_concurrent_connects: 2,
            ..AcpMcpConfig::default()
        };
        let bridge =
            McpBridge::build(vec![first, second], &cfg, &native_set(&[]), None, None).await;

        assert_eq!(bridge.server_count(), 2);
        let first_outcome = bridge
            .call(
                "mcp__duplicate__read_file",
                &serde_json::json!({"path": "marker.txt"}),
            )
            .await
            .expect("base route should exist");
        let second_outcome = bridge
            .call(
                "mcp__duplicate__read_file__2",
                &serde_json::json!({"path": "marker.txt"}),
            )
            .await
            .expect("suffixed route should exist");
        assert!(
            first_outcome.content.contains("first"),
            "base route must remain assigned to first forwarded server: {}",
            first_outcome.content
        );
        assert!(
            second_outcome.content.contains("second"),
            "suffix route must remain assigned to second forwarded server: {}",
            second_outcome.content
        );

        bridge.shutdown().await;
    }
}
