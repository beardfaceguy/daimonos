use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

use crate::protocol::{self, Op, Request};

/// Maps MCP args JSON to a protocol Request. Factored out of `ToolDef` so the
/// field type stays readable (clippy::type_complexity).
pub type ToRequestFn = fn(&Value) -> Result<Request, String>;

// --- Argument extraction helpers (used by to_request fns and mcp.rs) ---

pub fn get_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)?.as_str().map(String::from)
}

pub fn get_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key)?.as_i64()
}

pub fn get_str_array(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key)?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(String::from))
        .collect()
}

pub fn get_str_map(args: &Value, key: &str) -> Option<std::collections::HashMap<String, String>> {
    let obj = args.get(key)?.as_object()?;
    let mut map = std::collections::HashMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            map.insert(k.clone(), s.to_string());
        }
    }
    Some(map)
}

/// Build a `COORD` opcode request for an agent-coordination tool: inject the
/// `verb` into the caller's args object and carry the whole JSON body in the
/// op's `s` field (ADR-009 D5). Non-object args are rejected as a bad request.
fn coord_request(verb: &str, args: &Value) -> Result<Request, String> {
    let mut body = match args {
        Value::Object(map) => map.clone(),
        Value::Null => serde_json::Map::new(),
        _ => return Err("coordination tool args must be an object".to_string()),
    };
    body.insert("verb".to_string(), Value::String(verb.to_string()));
    let s = Value::Object(body).to_string();
    Ok(Request::Single(Op {
        c: protocol::op::COORD,
        s: Some(s),
        ..Default::default()
    }))
}

// --- Tool tier ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTier {
    /// Always present with full JSON Schema in list_tools.
    Full,
    /// Name + description only in list_tools; full schema via get_tool_schema.
    Terse,
    /// Hidden until activated via list_all_tools.
    OnDemand,
    /// Available to the built-in agent/chat/ACP loop, but not exposed when
    /// daimonos itself is serving tools over MCP.
    AgentOnly,
    /// The mirror of `AgentOnly`: exposed over MCP but withheld from the
    /// agent/chat/ACP loop, so the catalog the model sees stays truthful about
    /// what it can actually call (vikunja 1112).
    McpOnly,
}

/// Tier policy (vikunja #1113).
///
/// Every exposure decision lives here as an exhaustive `match`, so **adding a
/// variant is a compile error at each decision point** rather than a silent
/// default. Before this, the same decisions were hand-enumerated `matches!` and
/// `!=` predicates spread across `tools.rs` and `tool_facade.rs` — three
/// allowlists and two denylists that disagreed by default. Adding `McpOnly`
/// (#1112) silently dropped `batch` out of MCP exposure and broke the handshake;
/// the tier's invisibility to the agent catalog later cost real benchmark runs
/// in #1129.
///
/// **Do not add a `_ =>` arm to any of these.** A catch-all reintroduces exactly
/// the silent default this exists to remove — the compile error *is* the feature.
/// `tier_exposure_policy_matrix` pins the current table as a runtime guard.
impl ToolTier {
    /// Present in the MCP tool catalog at all (`tools/list` definitions and
    /// name lookups), whether or not it is exposed initially.
    pub fn defined_for_mcp(self) -> bool {
        match self {
            Self::Full | Self::Terse | Self::OnDemand | Self::McpOnly => true,
            Self::AgentOnly => false,
        }
    }

    /// In the *initial* `list_tools` exposure set. Distinct from
    /// [`Self::defined_for_mcp`]: `OnDemand` is defined so it can be activated,
    /// but withheld until `list_all_tools` or first use.
    pub fn exposed_initially_over_mcp(self) -> bool {
        match self {
            Self::Full | Self::Terse | Self::McpOnly => true,
            Self::OnDemand | Self::AgentOnly => false,
        }
    }

    /// In the catalog handed to the built-in agent/chat/ACP loop.
    ///
    /// `OnDemand` is excluded, and unlike the MCP path there is no activation
    /// mechanism on the agent side — `AgentConfig::tools` is fixed for the run.
    /// An `OnDemand` tool is therefore unreachable from the agent loop, not
    /// merely deferred.
    ///
    /// **Settled (#1284, 2026-08-11): this is intentional, not a gap.** Two
    /// alternatives were considered and rejected:
    ///
    /// - *Grow `AgentConfig::tools` mid-run to mirror MCP activation.* The tool
    ///   list is part of the cached prompt prefix, so growing it invalidates the
    ///   cache and costs tokens on every subsequent call. `execute_script`
    ///   already supersedes `tool_pipeline` and `lint_repair` for the agent, the
    ///   same way it supersedes `batch`, so the capability gained is close to
    ///   nil. `diff_files` is the only real gap, and `exec` covers it.
    /// - *Re-tier `list_tool_signatures` so the agent can call it.* Its
    ///   signatures are already inlined into `execute_script`'s description by
    ///   `tool_facade::active_schemas`, which is strictly better: inline content
    ///   is free, a tool call costs a round-trip. #1230 measured that directly —
    ///   exposing it as a callable tool regressed task 03 to 10 calls.
    ///
    /// The invariant to preserve is that the agent's catalog and its callable
    /// set are the same, which `agent::append_remote_tools_to_catalog` enforces.
    /// Give the agent capability through *description content*, not through
    /// mid-run tool activation.
    pub fn exposed_to_agent(self) -> bool {
        match self {
            Self::Full | Self::Terse | Self::AgentOnly => true,
            Self::OnDemand | Self::McpOnly => false,
        }
    }

    /// Carries a full `inputSchema` in `list_tools` under normal verbosity.
    pub fn full_schema_by_default(self) -> bool {
        match self {
            Self::Full => true,
            Self::Terse | Self::OnDemand | Self::AgentOnly | Self::McpOnly => false,
        }
    }

    /// Carries a full `inputSchema` when `full_tool_schemas` is set (needed by
    /// introspecting directories such as Glama). `McpOnly` is Terse-equivalent
    /// for MCP schema exposure.
    pub fn full_schema_when_forced(self) -> bool {
        match self {
            Self::Full | Self::Terse | Self::McpOnly => true,
            Self::OnDemand | Self::AgentOnly => false,
        }
    }

    /// Withheld from initial MCP exposure until `list_all_tools` activates it.
    ///
    /// Lazy exposure is an **MCP-side mechanism only**; it has no agent-side
    /// meaning (#1284). See [`Self::exposed_to_agent`].
    pub fn activated_on_demand(self) -> bool {
        match self {
            Self::OnDemand => true,
            Self::Full | Self::Terse | Self::AgentOnly | Self::McpOnly => false,
        }
    }
}

pub const LIST_ALL_TOOLS_TOOL: &str = "list_all_tools";

// --- Tool definition ---

pub struct ToolDef {
    pub name: &'static str,
    pub tier: ToolTier,
    pub schema: Value,
    /// Maps MCP args JSON to a protocol Request. None for special tools
    /// that need session access or custom handling (git, set_cwd, etc.).
    pub to_request: Option<ToRequestFn>,
    /// If set, tool is omitted from list_tools when the check returns false.
    pub context_check: Option<fn(&Path) -> bool>,
}

// --- Registry ---

pub fn all_tools() -> Vec<ToolDef> {
    vec![
        // ===================== Tier 0: Full schema =====================
        ToolDef {
            name: "read_file",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "offset": {"type": "integer"},
                    "limit": {"type": "integer"}
                },
                "required": ["path"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::READ,
                    p: get_str(args, "path"),
                    n: get_i64(args, "offset"),
                    n2: get_i64(args, "limit"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "write_file",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::WRITE,
                    p: get_str(args, "path"),
                    s: get_str(args, "content"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "append_file",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::APPEND,
                    p: get_str(args, "path"),
                    s: get_str(args, "content"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "edit_file",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "edits": {
                        "type": "array",
                        "items": {"type": "string"},
                    }
                },
                "required": ["path", "edits"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::PATCH,
                    p: get_str(args, "path"),
                    a: get_str_array(args, "edits"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "search",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "mode": {"type": "string", "enum": ["content", "files"]},
                    "path": {"type": "string"},
                    "glob": {"type": "string"},
                    "max_results": {"type": "integer"}
                },
                "required": ["pattern"]
            }),
            to_request: Some(|args| {
                let mode = get_str(args, "mode").unwrap_or_else(|| "content".into());
                if mode == "files" {
                    Ok(Request::Single(Op {
                        c: protocol::op::FIND,
                        p: get_str(args, "pattern"),
                        q: get_str(args, "path"),
                        g: get_str(args, "glob"),
                        n: get_i64(args, "max_results"),
                        ..Default::default()
                    }))
                } else {
                    Ok(Request::Single(Op {
                        c: protocol::op::GREP,
                        p: get_str(args, "pattern"),
                        q: get_str(args, "path"),
                        g: get_str(args, "glob"),
                        n: get_i64(args, "max_results"),
                        ..Default::default()
                    }))
                }
            }),
            context_check: None,
        },
        ToolDef {
            name: "workspace_info",
            tier: ToolTier::Terse,
            schema: json!({"type": "object", "properties": {}}),
            to_request: None, // needs session.index access
            context_check: None,
        },
        ToolDef {
            name: "exec",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"},
                    "env": {"type": "object", "additionalProperties": {"type": "string"}}
                },
                "required": ["command"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::EXEC,
                    s: get_str(args, "command"),
                    a: get_str_array(args, "args"),
                    q: get_str(args, "cwd"),
                    kv: get_str_map(args, "env"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        // MCP-only: `batch` is implemented in the MCP request handler, and the
        // agent loop has `execute_script`, which is strictly more capable and is
        // what prompts/mcp_instructions.md already tells the model to prefer for
        // multi-op work. Advertising `batch` to the agent as well meant offering a
        // redundant tool that then failed on every call (vikunja 1112).
        ToolDef {
            name: "batch",
            tier: ToolTier::McpOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "tool": {"type": "string"},
                                "arguments": {"type": "object"}
                            },
                            "required": ["tool"]
                        }
                    }
                },
                "required": ["ops"]
            }),
            to_request: None, // meta-tool handled in mcp.rs
            context_check: None,
        },
        ToolDef {
            name: "get_tool_schema",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "tools": {
                        "type": "array",
                        "items": {"type": "string"},
                    }
                },
                "required": ["tools"]
            }),
            to_request: None, // schema lookup handled in mcp.rs
            context_check: None,
        },
        ToolDef {
            name: "execute_script",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string"},
                    "timeout": {"type": "integer"}
                },
                "required": ["code"]
            }),
            to_request: None, // Starlark runtime handled in mcp.rs
            context_check: None,
        },
        ToolDef {
            name: "skill",
            tier: ToolTier::AgentOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            to_request: None,
            context_check: None,
        },
        ToolDef {
            name: crate::agent::UPDATE_PLAN_TOOL,
            tier: ToolTier::AgentOnly,
            schema: json!({
                "type": "object",
                "properties": {
                    "entries": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string"},
                                "priority": {"type": "string", "enum": crate::agent::PlanPriority::VALUES},
                                "status": {"type": "string", "enum": crate::agent::PlanStatus::VALUES}
                            },
                            "required": ["content", "priority", "status"]
                        }
                    }
                },
                "required": ["entries"]
            }),
            to_request: None,
            context_check: None,
        },
        ToolDef {
            name: "kgl_query",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "enum": ["index", "orient", "node", "neighbors", "find", "writers_of", "blast_radius", "open_questions", "check"]
                    },
                    "args": {
                        "type": "object",
                    }
                },
                "required": ["query"]
            }),
            to_request: None, // KGL store access handled in mcp.rs
            // #936 prefix diet: heaviest tool in the prefix and niche — only
            // list it where a KGL store exists. Still callable while hidden
            // (dispatch auto-activates), so `kgl_query index` bootstraps fine.
            context_check: Some(|ws| ws.join(".kgl").exists()),
        },
        ToolDef {
            name: "kgl_assert",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["intent", "provenance", "declare_edge"]},
                    "args": {
                        "type": "object",
                    }
                },
                "required": ["action"]
            }),
            to_request: None, // KGL store access handled in mcp.rs
            context_check: Some(|ws| ws.join(".kgl").exists()),
        },
        ToolDef {
            name: "list_tool_signatures",
            tier: ToolTier::OnDemand,
            schema: json!({"type": "object", "properties": {}}),
            to_request: None, // returns static string
            context_check: None,
        },
        // ============ Agent coordination ("agent mail", ADR-009) ============
        // Opcode-backed (COORD) so they reach BOTH the internal agent loop (via
        // tool_facade::invoke) AND the MCP server, with no special-casing — the
        // reachability requirement from ADR-009 D5 / #1050. Each tool serializes
        // its args into the COORD op's JSON body with the `verb` injected.
        ToolDef {
            name: "register_agent",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 64, "pattern": "^[A-Za-z0-9]+$"},
                    "program": {"type": "string"},
                    "model": {"type": "string"},
                    "task": {"type": "string"},
                    "session_id": {"type": "string"}
                }
            }),
            to_request: Some(|args| coord_request("register_agent", args)),
            context_check: None,
        },
        ToolDef {
            name: "list_agents",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer"}
                }
            }),
            to_request: Some(|args| coord_request("list_agents", args)),
            context_check: None,
        },
        ToolDef {
            name: "send_message",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "sender": {"type": "string"},
                    "to": {"type": "array", "items": {"type": "string"}},
                    "cc": {"type": "array", "items": {"type": "string"}},
                    "subject": {"type": "string"},
                    "body": {"type": "string"},
                    "importance": {"type": "string", "enum": crate::coordination::Importance::schema_values()},
                    "ack_required": {"type": "boolean"}
                },
                "required": ["sender", "subject"]
            }),
            to_request: Some(|args| coord_request("send_message", args)),
            context_check: None,
        },
        ToolDef {
            name: "reply_message",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "sender": {"type": "string"},
                    "reply_to": {"type": "integer"},
                    "to": {"type": "array", "items": {"type": "string"}},
                    "cc": {"type": "array", "items": {"type": "string"}},
                    "subject": {"type": "string"},
                    "body": {"type": "string"},
                    "importance": {"type": "string", "enum": ["low", "normal", "high", "urgent"]},
                    "ack_required": {"type": "boolean"}
                },
                "required": ["sender", "reply_to"]
            }),
            to_request: Some(|args| coord_request("reply_message", args)),
            context_check: None,
        },
        ToolDef {
            name: "fetch_inbox",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "unread_only": {"type": "boolean"},
                    "min_importance": {"type": "string", "enum": ["low", "normal", "high", "urgent"]},
                    "since": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["agent"]
            }),
            to_request: Some(|args| coord_request("fetch_inbox", args)),
            context_check: None,
        },
        ToolDef {
            name: "mark_read",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "message_id": {"type": "integer"}
                },
                "required": ["agent", "message_id"]
            }),
            to_request: Some(|args| coord_request("mark_read", args)),
            context_check: None,
        },
        ToolDef {
            name: "acknowledge",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "message_id": {"type": "integer"}
                },
                "required": ["agent", "message_id"]
            }),
            to_request: Some(|args| coord_request("acknowledge", args)),
            context_check: None,
        },
        ToolDef {
            name: "fetch_thread",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "thread_id": {"type": "integer"}
                },
                "required": ["thread_id"]
            }),
            to_request: Some(|args| coord_request("fetch_thread", args)),
            context_check: None,
        },
        ToolDef {
            name: "reserve_paths",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "exclusive": {"type": "boolean"},
                    "reason": {"type": "string"},
                    "ttl_secs": {"type": "integer", "minimum": 60}
                },
                "required": ["agent", "paths"]
            }),
            to_request: Some(|args| coord_request("reserve_paths", args)),
            context_check: None,
        },
        ToolDef {
            name: "renew_reservations",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "ttl_secs": {"type": "integer", "minimum": 60}
                },
                "required": ["agent"]
            }),
            to_request: Some(|args| coord_request("renew_reservations", args)),
            context_check: None,
        },
        ToolDef {
            name: "release_reservations",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["agent"]
            }),
            to_request: Some(|args| coord_request("release_reservations", args)),
            context_check: None,
        },
        ToolDef {
            name: "check_conflicts",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "paths": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["agent", "paths"]
            }),
            to_request: Some(|args| coord_request("check_conflicts", args)),
            context_check: None,
        },
        ToolDef {
            name: "list_reservations",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "agent": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["agent"]
            }),
            to_request: Some(|args| coord_request("list_reservations", args)),
            context_check: None,
        },
        // Fresh-session handoffs (ADR-009 amendment): a note one agent leaves
        // that becomes the first prompt of a new session. One consolidated tool
        // with an `action` enum keeps the schema overhead to a single entry.
        ToolDef {
            name: "handoff",
            tier: ToolTier::Full,
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "list", "claim"]},
                    "sender": {"type": "string"},
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                    "id": {"type": "integer"},
                    "latest": {"type": "boolean"},
                    "claimant": {"type": "string"},
                    "pending_only": {"type": "boolean"},
                    "limit": {"type": "integer"}
                },
                "required": ["action"]
            }),
            to_request: Some(|args| coord_request("handoff", args)),
            context_check: None,
        },
        // ===================== Tier 1: Terse schema =====================
        ToolDef {
            name: "git_read",
            tier: ToolTier::Terse,
            schema: crate::plugins::git_read::schema(),
            to_request: None,
            context_check: None,
        },
        ToolDef {
            name: "git",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["status", "log", "diff", "branch", "add", "commit", "push", "pull", "checkout", "raw"]},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "message": {"type": "string"},
                    "all": {"type": "boolean"},
                    "limit": {"type": "integer"},
                    "oneline": {"type": "boolean"},
                    "path": {"type": "string"},
                    "mode": {"type": "string", "enum": ["unstaged", "staged"]},
                    "paths": {"type": "array", "items": {"type": "string"}},
                    "branch": {"type": "string"},
                    "create": {"type": "boolean"},
                    "files": {"type": "array", "items": {"type": "string"}},
                    "remote": {"type": "string"},
                    "set_upstream": {"type": "boolean"},
                    "rebase": {"type": "boolean"}
                },
                "required": ["command"]
            }),
            to_request: None, // uses ToolRegistry plugin
            context_check: Some(|ws| ws.join(".git").exists()),
        },
        ToolDef {
            name: "cargo",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["test", "build", "check", "clippy", "fmt", "add"]},
                    "package": {"type": "string"},
                    "filter": {"type": "string"},
                    "lib": {"type": "boolean"},
                    "release": {"type": "boolean"},
                    "dev": {"type": "boolean"}
                },
                "required": ["command"]
            }),
            to_request: None, // uses ToolRegistry plugin
            context_check: Some(|ws| ws.join("Cargo.toml").exists()),
        },
        ToolDef {
            name: "pytest",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["run", "collect"]},
                    "path": {"type": "string"},
                    "filter": {"type": "string"},
                    "markers": {"type": "string"},
                    "verbose": {"type": "boolean"},
                    "failfast": {"type": "boolean"}
                },
                "required": ["command"]
            }),
            to_request: None, // uses ToolRegistry plugin
            context_check: Some(|ws| {
                ws.join("pytest.ini").exists()
                    || ws.join("pyproject.toml").exists()
                    || ws.join("setup.py").exists()
                    || ws.join("setup.cfg").exists()
                    || ws.join("tox.ini").exists()
                    || ws.join("conftest.py").exists()
                    || ws.join("tests").is_dir()
            }),
        },
        ToolDef {
            name: "gh",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["pr_view", "pr_list", "pr_create", "pr_diff", "pr_checks", "pr_merge", "pr_checkout", "run_list", "run_view", "issue_list", "issue_view", "issue_create", "issue_comment", "api", "raw"]},
                    "number": {"type": "integer"},
                    "state": {"type": "string", "enum": ["open", "closed", "merged", "all"]},
                    "limit": {"type": "integer"},
                    "author": {"type": "string"},
                    "title": {"type": "string"},
                    "body": {"type": "string"},
                    "base": {"type": "string"},
                    "draft": {"type": "boolean"},
                    "merge_method": {"type": "string", "enum": ["merge", "squash", "rebase"]},
                    "delete_branch": {"type": "boolean"},
                    "subject": {"type": "string"},
                    "branch": {"type": "string"},
                    "workflow": {"type": "string"},
                    "status": {"type": "string"},
                    "run_id": {"type": "integer"},
                    "label": {"type": "string"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "endpoint": {"type": "string"},
                    "method": {"type": "string"}
                },
                "required": ["command"]
            }),
            to_request: None,
            context_check: Some(|ws| ws.join(".git").exists()),
        },
        ToolDef {
            name: "docker",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["ps", "logs", "exec", "images", "inspect", "stop", "compose_up", "compose_down", "compose_ps"]},
                    "container": {"type": "string"},
                    "tail": {"type": "integer"},
                    "file": {"type": "string"},
                    "detach": {"type": "boolean"}
                },
                "required": ["command"]
            }),
            to_request: None,
            context_check: Some(|ws| {
                ws.join("Dockerfile").exists()
                    || ws.join("docker-compose.yml").exists()
                    || ws.join("docker-compose.yaml").exists()
            }),
        },
        ToolDef {
            name: "curl",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "method": {"type": "string", "enum": ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"]},
                    "headers": {"type": "object"},
                    "body": {"type": "string"},
                    "timeout": {"type": "integer"}
                },
                "required": ["url"]
            }),
            to_request: None, // uses CurlPlugin via ToolRegistry
            context_check: None,
        },
        ToolDef {
            name: "shellcheck",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string"},
                    "files": {"type": "array", "items": {"type": "string"}},
                    "shell": {"type": "string", "enum": ["bash", "sh", "dash", "ksh"]}
                }
            }),
            to_request: None, // uses ShellcheckPlugin via ToolRegistry
            context_check: None,
        },
        ToolDef {
            name: "npm",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["install", "run", "test", "build", "audit"]},
                    "script": {"type": "string"}
                },
                "required": ["command"]
            }),
            to_request: None, // uses NpmPlugin via ToolRegistry
            context_check: None,
        },
        ToolDef {
            name: "discord",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "enum": ["list_guilds", "list_channels", "read_messages", "search_messages"]},
                    "guild_id": {"type": "string"},
                    "channel_id": {"type": "string"},
                    "query": {"type": "string"},
                    "limit": {"type": "integer"},
                    "analytics_tag": {"type": "string"}
                },
                "required": ["command"]
            }),
            to_request: None,
            context_check: None,
        },
        // #1612: opcodes 9/10/11 have always implemented background jobs, but
        // were never exported, so MCP and agent clients had no way to run one.
        // Consolidated into a single action tool per the repository convention,
        // to keep the prefix cost of three tools off every request.
        ToolDef {
            name: "background",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["start", "poll", "kill", "list"]},
                    "command": {"type": "string"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"},
                    "pid": {"type": "integer"}
                },
                "required": ["action"]
            }),
            to_request: Some(|args| {
                let action = get_str(args, "action")
                    .ok_or_else(|| "background requires 'action'".to_string())?;
                match action.as_str() {
                    "start" => {
                        let command = get_str(args, "command")
                            .ok_or_else(|| "background start requires 'command'".to_string())?;
                        Ok(Request::Single(Op {
                            c: protocol::op::BG,
                            s: Some(command),
                            a: get_str_array(args, "args"),
                            q: get_str(args, "cwd"),
                            ..Default::default()
                        }))
                    }
                    // No pid: this is how a caller that lost one gets it back.
                    "list" => Ok(Request::Single(Op {
                        c: protocol::op::BG_LIST,
                        ..Default::default()
                    })),
                    // A pid is not optional for these: defaulting it would act on
                    // a job the caller never named.
                    "poll" | "kill" => {
                        let pid = args
                            .get("pid")
                            .and_then(|v| v.as_i64())
                            .ok_or_else(|| format!("background {action} requires 'pid'"))?;
                        let opcode = if action == "poll" {
                            protocol::op::POLL
                        } else {
                            protocol::op::KILL
                        };
                        Ok(Request::Single(Op {
                            c: opcode,
                            n: Some(pid),
                            ..Default::default()
                        }))
                    }
                    _ => Err(format!("unknown background action: {action}")),
                }
            }),
            context_check: None,
        },
        ToolDef {
            name: "snapshot",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["create", "restore", "list", "delete"]},
                    "id": {"type": "string"},
                    "tag": {"type": "string"}
                },
                "required": ["action"]
            }),
            to_request: Some(|args| {
                let action = get_str(args, "action")
                    .ok_or_else(|| "snapshot requires 'action'".to_string())?;
                let opcode = match action.as_str() {
                    "create" => protocol::op::SNAP,
                    "restore" => protocol::op::RESTORE,
                    "list" => protocol::op::SNAP_LIST,
                    "delete" => protocol::op::SNAP_DELETE,
                    _ => return Err(format!("unknown snapshot action: {action}")),
                };
                let p = match action.as_str() {
                    "create" => get_str(args, "tag"),
                    "restore" | "delete" => get_str(args, "id"),
                    _ => None,
                };
                Ok(Request::Single(Op {
                    c: opcode,
                    p,
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "set_cwd",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"}
                },
                "required": ["path"]
            }),
            to_request: None, // mutates session directly
            context_check: None,
        },
        ToolDef {
            name: "ls",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "depth": {"type": "integer"},
                    "glob": {"type": "string"},
                    "type": {"type": "string", "enum": ["f", "d"]},
                    "all": {"type": "boolean"},
                    "stat": {"type": "boolean"}
                }
            }),
            to_request: Some(|args| {
                let flag = if args.get("stat").and_then(|v| v.as_bool()).unwrap_or(false) {
                    Some("stat".into())
                } else if args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
                    Some("all".into())
                } else {
                    None
                };
                let type_filter = match args.get("type").and_then(|v| v.as_str()) {
                    Some("f") => Some(1),
                    Some("d") => Some(2),
                    _ => None,
                };
                Ok(Request::Single(Op {
                    c: protocol::op::LS,
                    p: get_str(args, "path"),
                    n: get_i64(args, "depth"),
                    q: get_str(args, "glob"),
                    n2: type_filter,
                    g: flag,
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "session_stats",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["session", "history", "daily"]},
                    "days": {"type": "integer"},
                    "external_session_id": {"type": "string"}
                }
            }),
            to_request: None, // needs session.analytics access
            context_check: None,
        },
        ToolDef {
            name: "set_external_session_id",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"}
                },
                "required": ["id"]
            }),
            to_request: None, // mutates session directly
            context_check: None,
        },
        ToolDef {
            name: "set_verbosity",
            tier: ToolTier::Terse,
            schema: json!({
                "type": "object",
                "properties": {
                    "level": {"type": "string", "enum": ["full", "compact", "terse"]}
                },
                "required": ["level"]
            }),
            to_request: None, // mutates session directly
            context_check: None,
        },
        ToolDef {
            name: LIST_ALL_TOOLS_TOOL,
            tier: ToolTier::Terse,
            schema: json!({"type": "object", "properties": {}}),
            to_request: None, // activates on-demand tools in session
            context_check: None,
        },
        // ===================== Tier 2: On-demand =====================
        ToolDef {
            name: "diff_files",
            tier: ToolTier::OnDemand,
            schema: json!({
                "type": "object",
                "properties": {
                    "path_a": {"type": "string"},
                    "path_b": {"type": "string"},
                    "content_b": {"type": "string"}
                },
                "required": ["path_a"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::DIFF,
                    p: get_str(args, "path_a"),
                    q: get_str(args, "path_b"),
                    s: get_str(args, "content_b"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "tool_pipeline",
            tier: ToolTier::OnDemand,
            schema: json!({
                "type": "object",
                "properties": {
                    "tool_id": {"type": "string"},
                    "stages": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"}
                },
                "required": ["tool_id", "stages"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::TOOL_PIPELINE,
                    p: get_str(args, "tool_id"),
                    a: get_str_array(args, "stages"),
                    q: get_str(args, "cwd"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
        ToolDef {
            name: "lint_repair",
            tier: ToolTier::OnDemand,
            schema: json!({
                "type": "object",
                "properties": {
                    "tool_id": {"type": "string"},
                    "max_iterations": {"type": "integer"},
                    "cwd": {"type": "string"}
                },
                "required": ["tool_id"]
            }),
            to_request: Some(|args| {
                Ok(Request::Single(Op {
                    c: protocol::op::LINT_REPAIR,
                    p: get_str(args, "tool_id"),
                    n: get_i64(args, "max_iterations"),
                    q: get_str(args, "cwd"),
                    ..Default::default()
                }))
            }),
            context_check: None,
        },
    ]
}

// --- Derived queries ---

/// Build the initial set of exposed tool names (Tier 0 + Tier 1).
///
/// `McpOnly` belongs here too: it is withheld from the *agent* catalog, not from
/// MCP, so for MCP exposure it behaves exactly like `Terse`.
pub fn initial_exposed_tools() -> HashSet<String> {
    all_tools()
        .iter()
        .filter(|t| t.tier.exposed_initially_over_mcp())
        .map(|t| t.name.to_string())
        .collect()
}

/// Names of on-demand tools (activated by list_all_tools).
pub fn on_demand_names() -> Vec<&'static str> {
    all_tools()
        .iter()
        .filter(|t| t.tier.activated_on_demand())
        .map(|t| t.name)
        .collect()
}

/// Returns true if this tool carries a full schema in `list_tools` by default.
pub fn has_full_schema(name: &str) -> bool {
    all_tools()
        .iter()
        .any(|t| t.name == name && t.tier.full_schema_by_default())
}

/// Whether `list_tools` should include the full inputSchema for this tool.
pub fn expose_full_schema_in_list(name: &str, full_tool_schemas: bool, already_used: bool) -> bool {
    if full_tool_schemas {
        return all_tools()
            .iter()
            .any(|t| t.name == name && t.tier.full_schema_when_forced());
    }
    has_full_schema(name) && !already_used
}

/// Render one tool definition for a list_tools response under the session's
/// verbosity + schema policy: swap in a terse description below `Full`, then
/// strip the inputSchema unless this tool should advertise it.
pub fn render_list_tool(
    mut t: rust_mcp_sdk::schema::Tool,
    descriptions: &crate::tool_descriptions::ToolDescriptions,
    verbosity: crate::verbosity::Verbosity,
    full_tool_schemas: bool,
    already_used: bool,
) -> rust_mcp_sdk::schema::Tool {
    if verbosity != crate::verbosity::Verbosity::Full {
        if let Some(d) = descriptions.terse(&t.name) {
            t.description = Some(d.to_string());
        }
    }
    if expose_full_schema_in_list(&t.name, full_tool_schemas, already_used) {
        t
    } else {
        rust_mcp_sdk::schema::Tool {
            input_schema: serde_json::from_value(json!({"type": "object"}))
                .unwrap_or(t.input_schema),
            ..t
        }
    }
}

/// Returns false if the tool has a context check that fails for this workspace.
pub fn passes_context_check(name: &str, workspace: &Path) -> bool {
    all_tools()
        .iter()
        .find(|t| t.name == name)
        .and_then(|t| t.context_check.map(|f| f(workspace)))
        .unwrap_or(true)
}

/// Try to build a protocol Request from MCP tool args.
/// Returns None if the tool is unknown or has no opcode mapping (special tool).
/// Returns Some(Err) if args are invalid.
pub fn build_request(name: &str, args: &Value) -> Option<Result<Request, String>> {
    let tools = all_tools();
    let tool = tools.iter().find(|t| t.name == name)?;
    let to_request = tool.to_request?;
    Some(to_request(args))
}

/// Whether `name` is defined in this registry at all, as opposed to a remote MCP
/// bridge tool or a misspelling. Callers use this to decide whether a name is
/// theirs to dispatch *before* doing anything with side effects.
pub fn is_registry_tool(name: &str) -> bool {
    all_tools().iter().any(|tool| tool.name == name)
}

/// Whether `name` maps to an opcode `Request` served by `tool_facade`/`ops`
/// (as opposed to a plugin/meta tool handled in `mcp.rs` or a remote MCP tool).
/// Name-only so callers can classify a tool before dispatching it.
pub fn has_opcode_mapping(name: &str) -> bool {
    all_tools()
        .iter()
        .any(|tool| tool.name == name && tool.to_request.is_some())
}

/// Build MCP Tool objects from the registry for list_tools responses.
pub fn tool_definitions(
    descriptions: &crate::tool_descriptions::ToolDescriptions,
) -> Vec<rust_mcp_sdk::schema::Tool> {
    all_tools()
        .into_iter()
        .filter(|tool| tool.tier.defined_for_mcp())
        .map(|td| {
            let mut input_schema = descriptions.schema_with_parameters(td.name, &td.schema);
            // WP16 (FR-14): mark owned filesystem path/glob/walk arguments so the
            // dump and `tools/list` carry identical `x-daimonos-path` marks.
            crate::path_annotations::annotate(td.name, &mut input_schema);
            serde_json::from_value(json!({
                "name": td.name,
                "description": descriptions.full_or_name(td.name),
                "inputSchema": input_schema,
            }))
            .expect("valid tool definition")
        })
        .collect()
}

/// Tool names valid in MCP-server mode (excludes built-in-agent-only tools).
pub fn mcp_tool_names() -> Vec<&'static str> {
    all_tools()
        .iter()
        .filter(|tool| tool.tier.defined_for_mcp())
        .map(|tool| tool.name)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptions() -> crate::tool_descriptions::ToolDescriptions {
        crate::tool_descriptions::ToolDescriptions::default()
    }

    #[test]
    fn all_tools_has_entries() {
        let tools = all_tools();
        assert!(!tools.is_empty());
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"write_file"));
        assert!(names.contains(&"edit_file"));
        assert!(names.contains(&"exec"));
        assert!(names.contains(&"search"));
        assert!(names.contains(&"batch"));
        assert!(names.contains(&"get_tool_schema"));
        assert!(names.contains(&"execute_script"));
        assert!(names.contains(&crate::agent::UPDATE_PLAN_TOOL));
        assert!(names.contains(&"git"));
        assert!(names.contains(&"discord"));
        assert!(names.contains(&"snapshot"));
    }

    #[test]
    fn all_tools_no_duplicates() {
        let tools = all_tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        let unique: HashSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "duplicate tool names");
    }

    #[test]
    fn all_tools_have_descriptions() {
        let descriptions = descriptions();
        for tool in all_tools() {
            assert!(
                descriptions
                    .full(tool.name)
                    .is_some_and(|description| !description.is_empty()),
                "tool '{}' has no description",
                tool.name
            );
        }
    }

    #[test]
    fn parameter_descriptions_live_only_in_runtime_catalog() {
        let raw_count: usize = all_tools()
            .iter()
            .filter_map(|tool| tool.schema.get("properties")?.as_object())
            .map(|properties| {
                properties
                    .values()
                    .filter(|property| property.get("description").is_some())
                    .count()
            })
            .sum();
        assert_eq!(
            raw_count, 0,
            "raw structural schemas must contain no model text"
        );

        let rendered_count: usize = tool_definitions(&descriptions())
            .into_iter()
            .filter_map(|tool| serde_json::to_value(tool.input_schema).ok())
            .filter_map(|schema| schema.get("properties").cloned())
            .filter_map(|properties| properties.as_object().cloned())
            .map(|properties| {
                properties
                    .values()
                    .filter(|property| property.get("description").is_some())
                    .count()
            })
            .sum();
        assert_eq!(
            rendered_count,
            crate::tool_descriptions::MCP_PARAMETER_DESCRIPTION_COUNT,
            "MCP schemas must restore every non-agent-only description"
        );
    }

    /// vikunja #1113: the whole exposure policy, one row per tier.
    ///
    /// Every tier decision is a method with an exhaustive `match`, so adding a
    /// variant is a compile error at each decision point rather than a silent
    /// default. This table is the paired runtime guard: it pins what each tier
    /// currently means, so a refactor cannot quietly change one.
    ///
    /// Columns are deliberately independent even where two agree today —
    /// `exposed_initially_over_mcp` and `full_schema_when_forced` share a body
    /// but answer different questions and may diverge.
    #[test]
    fn tier_exposure_policy_matrix() {
        //                     tier,        mcp,   init,  agent, dflt,  forced, ondemand
        let expected = [
            (ToolTier::Full, true, true, true, true, true, false),
            (ToolTier::Terse, true, true, true, false, true, false),
            (ToolTier::OnDemand, true, false, false, false, false, true),
            (ToolTier::AgentOnly, false, false, true, false, false, false),
            (ToolTier::McpOnly, true, true, false, false, true, false),
        ];

        for (tier, mcp, init, agent, dflt, forced, ondemand) in expected {
            assert_eq!(tier.defined_for_mcp(), mcp, "defined_for_mcp {tier:?}");
            assert_eq!(
                tier.exposed_initially_over_mcp(),
                init,
                "exposed_initially_over_mcp {tier:?}"
            );
            assert_eq!(tier.exposed_to_agent(), agent, "exposed_to_agent {tier:?}");
            assert_eq!(
                tier.full_schema_by_default(),
                dflt,
                "full_schema_by_default {tier:?}"
            );
            assert_eq!(
                tier.full_schema_when_forced(),
                forced,
                "full_schema_when_forced {tier:?}"
            );
            assert_eq!(
                tier.activated_on_demand(),
                ondemand,
                "activated_on_demand {tier:?}"
            );
        }
    }

    /// A tier that reaches neither catalog is almost certainly a mistake: the
    /// tool would be defined and dispatchable but advertised nowhere.
    #[test]
    fn every_tier_reaches_at_least_one_catalog() {
        for tier in [
            ToolTier::Full,
            ToolTier::Terse,
            ToolTier::OnDemand,
            ToolTier::AgentOnly,
            ToolTier::McpOnly,
        ] {
            assert!(
                tier.defined_for_mcp() || tier.exposed_to_agent(),
                "{tier:?} is invisible to both MCP and the agent loop"
            );
        }
    }

    #[test]
    fn tier_classification() {
        let tools = all_tools();
        let full: Vec<&str> = tools
            .iter()
            .filter(|t| t.tier == ToolTier::Full)
            .map(|t| t.name)
            .collect();
        let terse: Vec<&str> = tools
            .iter()
            .filter(|t| t.tier == ToolTier::Terse)
            .map(|t| t.name)
            .collect();
        let on_demand: Vec<&str> = tools
            .iter()
            .filter(|t| t.tier == ToolTier::OnDemand)
            .map(|t| t.name)
            .collect();
        let agent_only: Vec<&str> = tools
            .iter()
            .filter(|t| t.tier == ToolTier::AgentOnly)
            .map(|t| t.name)
            .collect();

        assert!(full.contains(&"read_file"));
        assert!(full.contains(&"exec"));
        assert!(full.contains(&"execute_script"));
        assert!(terse.contains(&"git"));
        assert!(terse.contains(&"snapshot"));
        assert!(on_demand.contains(&"diff_files"));
        assert!(on_demand.contains(&"tool_pipeline"));
        assert_eq!(agent_only, vec!["skill", crate::agent::UPDATE_PLAN_TOOL]);
        assert!(!tool_definitions(&descriptions())
            .iter()
            .any(|tool| tool.name == crate::agent::UPDATE_PLAN_TOOL));
    }

    #[test]
    fn update_plan_schema_uses_core_wire_values() {
        let tool = all_tools()
            .into_iter()
            .find(|tool| tool.name == crate::agent::UPDATE_PLAN_TOOL)
            .unwrap();
        assert_eq!(
            tool.schema
                .pointer("/properties/entries/items/properties/priority/enum")
                .cloned(),
            Some(json!(crate::agent::PlanPriority::VALUES))
        );
        assert_eq!(
            tool.schema
                .pointer("/properties/entries/items/properties/status/enum")
                .cloned(),
            Some(json!(crate::agent::PlanStatus::VALUES))
        );
    }

    #[test]
    fn initial_exposed_excludes_on_demand() {
        let exposed = initial_exposed_tools();
        assert!(exposed.contains("read_file"));
        assert!(exposed.contains("git"));
        assert!(!exposed.contains("diff_files"));
        assert!(!exposed.contains("tool_pipeline"));
    }

    #[test]
    fn has_full_schema_correct() {
        assert!(has_full_schema("read_file"));
        assert!(has_full_schema("exec"));
        assert!(has_full_schema("get_tool_schema"));
        assert!(!has_full_schema("git"));
        assert!(!has_full_schema("snapshot"));
        assert!(!has_full_schema("ls"));
    }

    #[test]
    fn expose_full_schema_in_list_respects_mode() {
        assert!(expose_full_schema_in_list("read_file", false, false));
        assert!(!expose_full_schema_in_list("read_file", false, true));
        assert!(!expose_full_schema_in_list("git", false, false));
        assert!(expose_full_schema_in_list("git", true, false));
        assert!(expose_full_schema_in_list("git", true, true));
        assert!(!expose_full_schema_in_list("diff_files", true, false));
    }

    #[test]
    fn build_request_for_opcode_tools() {
        let args = json!({"path": "foo.txt"});
        let req = build_request("read_file", &args);
        assert!(req.is_some());
        assert!(req.unwrap().is_ok());
    }

    #[test]
    fn build_request_none_for_special_tools() {
        let args = json!({});
        assert!(build_request("git", &args).is_none());
        assert!(build_request("docker", &args).is_none());
        assert!(build_request("set_cwd", &args).is_none());
        assert!(build_request("batch", &args).is_none());
    }

    #[test]
    fn build_request_none_for_unknown() {
        assert!(build_request("nonexistent", &json!({})).is_none());
    }

    #[test]
    fn snapshot_request_validates_action() {
        let ok = build_request("snapshot", &json!({"action": "create"}));
        assert!(ok.unwrap().is_ok());

        let bad = build_request("snapshot", &json!({"action": "nope"}));
        assert!(bad.unwrap().is_err());

        let missing = build_request("snapshot", &json!({}));
        assert!(missing.unwrap().is_err());
    }

    #[test]
    fn context_check_git() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!passes_context_check("git", dir.path()));
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(passes_context_check("git", dir.path()));
    }

    #[test]
    fn context_check_no_check_always_passes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(passes_context_check("read_file", dir.path()));
        assert!(passes_context_check("nonexistent_tool", dir.path()));
    }

    #[test]
    fn context_check_kgl_gated_on_store_dir() {
        // #936 prefix diet: the kgl pair is the heaviest prefix content
        // (1.6k chars) and niche — only list it where a store exists.
        let dir = tempfile::tempdir().unwrap();
        assert!(!passes_context_check("kgl_query", dir.path()));
        assert!(!passes_context_check("kgl_assert", dir.path()));
        std::fs::create_dir(dir.path().join(".kgl")).unwrap();
        assert!(passes_context_check("kgl_query", dir.path()));
        assert!(passes_context_check("kgl_assert", dir.path()));
    }

    /// #1612: the background job lifecycle existed as opcodes 9/10/11 but was
    /// never exported, so no MCP or agent client could reach it. `exec` kills
    /// its child's process group at settlement, which left those clients with no
    /// supported way to run a long job at all -- and the unsupported way
    /// (`nohup ... &`) reported success while the work was destroyed.
    #[test]
    fn background_tool_maps_each_action_to_its_opcode() {
        let start = build_request(
            "background",
            &json!({"action": "start", "command": "sleep", "args": ["30"]}),
        )
        .expect("background must be a registry tool")
        .expect("start args are valid");
        match start {
            Request::Single(op) => {
                assert_eq!(op.c, protocol::op::BG);
                assert_eq!(op.s.as_deref(), Some("sleep"));
                assert_eq!(op.a.as_deref(), Some(&["30".to_string()][..]));
            }
            _ => panic!("expected a single op"),
        }

        for (action, opcode) in [("poll", protocol::op::POLL), ("kill", protocol::op::KILL)] {
            let req = build_request("background", &json!({"action": action, "pid": 7}))
                .expect("registry tool")
                .expect("valid args");
            match req {
                Request::Single(op) => {
                    assert_eq!(op.c, opcode, "{action}");
                    assert_eq!(op.n, Some(7), "{action} must carry the pid in n");
                }
                _ => panic!("expected a single op"),
            }
        }
    }

    /// `list` exists for a caller that lost its pid, so it must not need one.
    #[test]
    fn background_list_needs_no_pid() {
        let request = build_request("background", &json!({"action": "list"}))
            .expect("registry tool")
            .expect("list takes no other argument");
        let Request::Single(op) = request else {
            panic!("expected a single op");
        };
        assert_eq!(op.c, protocol::op::BG_LIST);
        assert_eq!((op.n, op.s), (None, None));
    }

    /// A missing or unknown action must be refused, not silently dispatched as
    /// some default: starting a process is a side effect, and guessing which one
    /// the caller meant is worse than an error.
    #[test]
    fn background_tool_refuses_a_missing_or_unknown_action() {
        assert!(build_request("background", &json!({}))
            .expect("registry tool")
            .is_err());
        assert!(build_request("background", &json!({"action": "launch"}))
            .expect("registry tool")
            .is_err());
        assert!(
            build_request("background", &json!({"action": "poll"}))
                .expect("registry tool")
                .is_err(),
            "poll without a pid has nothing to poll"
        );
    }

    #[test]
    fn tool_definitions_roundtrip() {
        let defs = tool_definitions(&descriptions());
        assert!(!defs.is_empty());
        for tool in &defs {
            assert!(!tool.name.is_empty());
            assert!(tool.description.is_some());
        }
    }

    // --- verbosity-parameterized descriptions (#936 lever 3) ---

    #[test]
    fn terse_descriptions_are_shorter_and_curated_only() {
        let descriptions = descriptions();
        for t in all_tools() {
            if let Some(terse) = descriptions.terse(t.name) {
                let full = descriptions.full(t.name).unwrap();
                assert!(
                    terse.len() < full.len(),
                    "terse desc for {} not shorter ({} >= {})",
                    t.name,
                    terse.len(),
                    full.len()
                );
            }
        }
        assert!(descriptions.terse("does_not_exist").is_none());
        // Already-short descriptions need no terse variant.
        assert!(descriptions.terse("write_file").is_none());
    }

    #[test]
    fn terse_multiplexer_descriptions_keep_subcommands() {
        let descriptions = descriptions();
        // Dropping command names at low verbosity would force extra
        // get_tool_schema round-trips; guard against over-trimming.
        assert!(descriptions.terse("git").unwrap().contains("commit"));
        assert!(descriptions.terse("git").unwrap().contains("push"));
        assert!(descriptions.terse("cargo").unwrap().contains("clippy"));
        assert!(descriptions.terse("docker").unwrap().contains("compose"));
        let gh = descriptions.terse("gh").unwrap();
        assert!(gh.contains("merge") && gh.contains("raw"));
    }

    #[test]
    fn render_list_tool_swaps_description_below_full() {
        use crate::verbosity::Verbosity;
        let descriptions = descriptions();
        let git = || {
            tool_definitions(&descriptions)
                .into_iter()
                .find(|t| t.name == "git")
                .unwrap()
        };

        let orig = git().description.clone();
        let full = render_list_tool(git(), &descriptions, Verbosity::Full, false, false);
        assert_eq!(
            full.description, orig,
            "Full verbosity must keep the full description"
        );

        let terse = render_list_tool(git(), &descriptions, Verbosity::Terse, false, false);
        assert_eq!(terse.description.as_deref(), descriptions.terse("git"));
        assert!(terse.description.unwrap().len() < full.description.unwrap().len());

        // A tool without a terse variant is unchanged even below Full.
        let wf = || {
            tool_definitions(&descriptions)
                .into_iter()
                .find(|t| t.name == "write_file")
                .unwrap()
        };
        let wf_full = render_list_tool(wf(), &descriptions, Verbosity::Full, false, false);
        let wf_terse = render_list_tool(wf(), &descriptions, Verbosity::Terse, false, false);
        assert_eq!(wf_full.description, wf_terse.description);
    }

    #[test]
    fn description_block_shrinks_meaningfully_at_terse() {
        let descriptions = descriptions();
        let full_bytes: usize = tool_definitions(&descriptions)
            .iter()
            .map(|t| t.description.as_deref().unwrap_or("").len())
            .sum();
        let terse_bytes: usize = tool_definitions(&descriptions)
            .iter()
            .map(|t| {
                descriptions
                    .terse(&t.name)
                    .map(|s| s.len())
                    .unwrap_or_else(|| t.description.as_deref().unwrap_or("").len())
            })
            .sum();
        let reduction = 100.0 * (1.0 - terse_bytes as f64 / full_bytes as f64);
        eprintln!(
            "description block: full {full_bytes} B, terse {terse_bytes} B ({reduction:.1}% smaller)"
        );
        assert!(
            reduction > 15.0,
            "terse description block should be >15% smaller, got {reduction:.1}%"
        );
    }
}
