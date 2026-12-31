#![allow(dead_code)]

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::signed_thinking::{accepts_temperature, always_thinks, claude_version, SentPrefix};
use super::{
    resolve_max_output, CompleteOpts, ContentBlock, Context, LlmProvider, LlmResponse, Message,
    Role, StopReason, StreamEvent, ThinkingLevel, Usage,
};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const PROVIDER_STATE: &str = "anthropic";
const THINKING_SIGNATURE_STATE: &str = "thinking_signature";
const REDACTED_THINKING_STATE: &str = "redacted_thinking";

// --- Anthropic wire types (request) ---

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    stream: bool,
}

#[derive(Serialize)]
struct AnthropicOutputConfig {
    effort: &'static str,
}

#[derive(Serialize)]
struct AnthropicThinking {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct AnthropicMessage {
    role: String,
    content: Vec<AnthropicBlock>,
}

#[derive(Serialize)]
struct AnthropicImageSource {
    #[serde(rename = "type")]
    kind: String,
    media_type: String,
    data: String,
}

#[derive(Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: String,
}

impl CacheControl {
    fn ephemeral() -> Self {
        CacheControl {
            kind: "ephemeral".to_string(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: AnthropicImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

// --- Anthropic wire types (response) ---

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicResponseBlock>,
    stop_reason: Option<String>,
    #[serde(default)]
    usage: AnthropicUsage,
}

/// Flat struct for response blocks — avoids serde tag+other limitations.
#[derive(Deserialize)]
struct AnthropicResponseBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    input: Option<Value>,
}

impl AnthropicResponseBlock {
    fn into_contents(self) -> Vec<ContentBlock> {
        match self.kind.as_str() {
            "text" => self.text.map(ContentBlock::Text).into_iter().collect(),
            "thinking" => {
                let Some(thinking) = self.thinking else {
                    return Vec::new();
                };
                let mut content = vec![ContentBlock::Thinking(thinking)];
                if let Some(signature) = self.signature.filter(|value| !value.is_empty()) {
                    content.push(signature_state(signature));
                }
                content
            }
            "redacted_thinking" => self.data.map(redacted_state).into_iter().collect(),
            "tool_use" => {
                if let (Some(id), Some(name), Some(input)) = (self.id, self.name, self.input) {
                    vec![ContentBlock::ToolCall { id, name, input }]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }
}

#[derive(Deserialize, Default)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    /// The cache writes by lifetime.
    #[serde(default)]
    cache_creation: Value,
    #[serde(default)]
    output_tokens_details: Value,
}

impl AnthropicUsage {
    /// Some gateways send only the parts when nothing was written, so parts
    /// that are all 0 are a reported 0 (vikunja #2078).
    fn cache_write(&self) -> Option<u64> {
        self.cache_creation_input_tokens.or_else(|| {
            let parts = self.cache_creation.as_object().filter(|p| !p.is_empty())?;
            parts.values().map(Value::as_u64).sum()
        })
    }

    /// Take over the counts that a later event of the same stream reports.
    ///
    /// A prompt is never empty. Prompt counts that are all 0 are therefore a
    /// placeholder, which some gateways send in `message_start`. They are not
    /// counts, and they do not replace any (vikunja #2078).
    fn update(&mut self, later: AnthropicUsage) {
        let cache_write = later.cache_write();
        let prompt = [
            later.input_tokens,
            later.cache_read_input_tokens,
            cache_write,
        ];
        if prompt.into_iter().flatten().any(|count| count > 0) {
            self.input_tokens = later.input_tokens.or(self.input_tokens);
            self.cache_read_input_tokens = later
                .cache_read_input_tokens
                .or(self.cache_read_input_tokens);
            self.cache_creation_input_tokens = cache_write.or(self.cache_creation_input_tokens);
        }
        self.output_tokens = later.output_tokens.or(self.output_tokens);
        if !later.output_tokens_details.is_null() {
            self.output_tokens_details = later.output_tokens_details;
        }
    }
}

// --- Pure conversion helpers ---

fn signature_state(signature: String) -> ContentBlock {
    ContentBlock::ProviderState {
        provider: PROVIDER_STATE.to_string(),
        data: json!({"type": THINKING_SIGNATURE_STATE, "signature": signature}),
    }
}

fn redacted_state(data: String) -> ContentBlock {
    ContentBlock::ProviderState {
        provider: PROVIDER_STATE.to_string(),
        data: json!({"type": REDACTED_THINKING_STATE, "data": data}),
    }
}

fn map_usage(raw: AnthropicUsage) -> Usage {
    let cache_write = raw.cache_write();
    // CheaperInference leaves the read count out of a reply that only wrote the
    // cache; its request history shows 0 for it. With no write reported either,
    // the count stays unknown (vikunja #2079).
    let cache_read = raw
        .cache_read_input_tokens
        .or_else(|| cache_write.filter(|written| *written > 0).map(|_| 0));
    Usage {
        expected: true,
        prompt_reported: raw.input_tokens.is_some(),
        input: raw.input_tokens.unwrap_or_default(),
        output_reported: raw.output_tokens.is_some(),
        output: raw.output_tokens.unwrap_or_default(),
        reasoning_output: raw.output_tokens_details["thinking_tokens"].as_u64(),
        thinking_bytes: 0,
        cache_read_reported: cache_read.is_some(),
        cache_read: cache_read.unwrap_or_default(),
        cache_write_reported: cache_write.is_some(),
        cache_write: cache_write.unwrap_or_default(),
    }
}

pub(crate) fn map_stop_reason(s: Option<&str>) -> StopReason {
    match s {
        Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("refusal") => StopReason::Refusal,
        _ => StopReason::Error,
    }
}

/// Give a reply that ended with an error its message (vikunja #1875). A reply
/// without a stop reason broke off, so the same request may succeed.
fn explain_error(response: LlmResponse, stop_reason: Option<&str>) -> LlmResponse {
    if response.stop_reason != StopReason::Error {
        return response;
    }
    match stop_reason {
        None => response.into_incomplete("anthropic reply ended without a stop reason", true),
        Some(unknown) => response.into_incomplete(
            format!("anthropic reply ended with an unknown stop reason: {unknown:?}"),
            false,
        ),
    }
}

/// Classify an Anthropic error body/message as a context-window overflow
/// (ADR-002 reactive compaction). Provider-local knowledge, per ADR-001.
/// Anthropic's two phrasings: "prompt is too long: N tokens > M maximum"
/// and "input length and `max_tokens` exceed context limit".
pub(crate) fn is_context_overflow_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("prompt is too long") || m.contains("exceed context limit")
}

/// Extract the context window from an Anthropic `GET /v1/models/{id}` body
/// (vikunja #965). Anthropic's Models API exposes it as `max_input_tokens`.
/// `None` when the field is absent or zero.
pub(crate) fn max_input_tokens_from_model(body: &Value) -> Option<u64> {
    body["max_input_tokens"].as_u64().filter(|&n| n > 0)
}

/// The largest context window Anthropic actually serves this adapter.
///
/// The models endpoint's `max_input_tokens` reports the absolute API input
/// ceiling — the 1M long-context beta — which is only reachable when a
/// request carries the `context-1m` beta header. This adapter never sends
/// that header, so requests are rejected at the standard ~200k window
/// regardless of what the endpoint advertises. Treating the 1M ceiling as
/// the window made every downstream consumer compute against ~5x reality:
/// ADR-002 compaction thresholds landed near 744k tokens and never fired
/// while sessions exhausted the real window, and context-usage projections
/// showed mostly-free context on nearly-full sessions (vikunja #1228).
///
/// An explicit `DAIMONOS_AGENT_CONTEXT_WINDOW` in the agent env still
/// overrides provider resolution entirely for users who do have 1M access;
/// revisit this cap if the adapter ever sends the `context-1m` beta header.
const SERVING_WINDOW_CAP: u64 = 200_000;

/// Clamp a models-endpoint `max_input_tokens` to the window this adapter's
/// requests can actually use.
pub(crate) fn effective_context_window(reported: u64) -> u64 {
    reported.min(SERVING_WINDOW_CAP)
}

fn supports_adaptive_thinking(model: &str) -> bool {
    model.starts_with("claude-opus-4")
        || model.starts_with("claude-opus-5")
        || model.starts_with("claude-sonnet-4-6")
        || model.starts_with("claude-sonnet-5")
        || model.starts_with("claude-haiku-5")
        || model.starts_with("claude-fable")
        || model.starts_with("claude-mythos")
}

/// The `output_config.effort` for `level` (vikunja #2187), or `None` for a model
/// that rejects the field. A level that the model does not have becomes the next
/// lower one that it has.
/// Source: <https://platform.claude.com/docs/en/build-with-claude/effort>.
fn effort(model: &str, level: &ThinkingLevel) -> Option<&'static str> {
    // The preview has no version number. It accepts what Claude 4.6 accepts.
    let version = if model.contains("claude-mythos-preview") {
        (4, 6)
    } else {
        claude_version(model)?
    };
    let first_version = if model.contains("opus") {
        (4, 5)
    } else if model.contains("haiku") {
        (5, 5)
    } else {
        (4, 6)
    };
    if version < first_version {
        return None;
    }
    Some(match level {
        ThinkingLevel::Off | ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::XHigh if version >= (4, 7) => "xhigh",
        ThinkingLevel::Max if version >= (4, 6) => "max",
        ThinkingLevel::High | ThinkingLevel::XHigh | ThinkingLevel::Max => "high",
    })
}

/// Output-token budget for an adaptive-thinking Claude model when the caller
/// leaves `max_tokens` at the [`DEFAULT_MAX_TOKENS`](super::DEFAULT_MAX_TOKENS)
/// sentinel. 8192 is too small once reasoning draws from the same budget and
/// truncates a fresh turn (`stop_reason: max_tokens`, surfaced as "Output Limit
/// Reached").
///
/// We deliberately use one conservative floor rather than per-family guesses:
/// [`ADAPTIVE_MAX_OUTPUT`] is the documented Opus-family standard max output,
/// the smallest ceiling among adaptive Claude 4+ models, so every such model
/// accepts at least this much. That removes any risk of a hard
/// `max_tokens > model max` rejection (which is NOT a context-overflow error
/// and would not self-heal via reactive compaction) while still giving ~4x the
/// old headroom — ample for reasoning plus answer on a fresh turn. Operators who
/// want more can set `DAIMONOS_AGENT_MAX_TOKENS`. Models without default
/// reasoning (e.g. haiku) return `None` and keep the 8192 default.
///
/// Note: Anthropic counts `input + max_tokens` against the serving window, so
/// this applies cleanly on fresh/short sessions; long sessions rely on ADR-002
/// compaction keeping input below `window - output_reservation` (which itself
/// defaults to 8192 — see the PR's `output_reservation` follow-up).
const ADAPTIVE_MAX_OUTPUT: u32 = 32_000;

fn default_max_output(model: &str) -> Option<u32> {
    supports_adaptive_thinking(model).then_some(ADAPTIVE_MAX_OUTPUT)
}

fn content_block_to_anthropic(
    block: &ContentBlock,
    next_block: Option<&ContentBlock>,
    cache: Option<CacheControl>,
) -> Option<AnthropicBlock> {
    Some(match block {
        ContentBlock::Text(t) => AnthropicBlock::Text {
            text: t.clone(),
            cache_control: cache,
        },
        ContentBlock::Image {
            data, media_type, ..
        } => AnthropicBlock::Image {
            source: AnthropicImageSource {
                kind: "base64".to_string(),
                media_type: media_type.clone(),
                data: data.clone(),
            },
            cache_control: cache,
        },
        ContentBlock::Thinking(t) => AnthropicBlock::Thinking {
            thinking: t.clone(),
            // The API rejects thinking without a signature. It has none when
            // another provider wrote it, or when the signature is not valid
            // here any more (vikunja #2079).
            signature: thinking_signature(next_block)?.to_owned(),
        },
        ContentBlock::ToolCall { id, name, input } => AnthropicBlock::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
            cache_control: cache,
        },
        ContentBlock::ProviderState { provider, data } => {
            if provider != PROVIDER_STATE || data["type"] != REDACTED_THINKING_STATE {
                return None;
            }
            AnthropicBlock::RedactedThinking {
                data: data["data"].as_str()?.to_owned(),
            }
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => AnthropicBlock::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: content.clone(),
            is_error: if *is_error { Some(true) } else { None },
            cache_control: cache,
        },
    })
}

fn thinking_signature(block: Option<&ContentBlock>) -> Option<&str> {
    let ContentBlock::ProviderState { provider, data } = block? else {
        return None;
    };
    if provider != PROVIDER_STATE || data["type"].as_str() != Some(THINKING_SIGNATURE_STATE) {
        return None;
    }
    data["signature"]
        .as_str()
        .filter(|signature| !signature.is_empty())
}

/// The API rejects a cache marker on thinking.
fn takes_cache_control(block: &ContentBlock) -> bool {
    !matches!(
        block,
        ContentBlock::Thinking(_) | ContentBlock::ProviderState { .. }
    )
}

fn message_to_anthropic(msg: &Message, is_prefix_boundary: bool) -> Option<AnthropicMessage> {
    let last = msg.content.iter().rposition(takes_cache_control);
    let blocks: Vec<AnthropicBlock> = msg
        .content
        .iter()
        .enumerate()
        .filter_map(|(i, block)| {
            let cache = if is_prefix_boundary && Some(i) == last {
                Some(CacheControl::ephemeral())
            } else {
                None
            };
            content_block_to_anthropic(block, msg.content.get(i + 1), cache)
        })
        .collect();
    (!blocks.is_empty()).then(|| AnthropicMessage {
        role: match msg.role {
            Role::User => "user".to_string(),
            Role::Assistant => "assistant".to_string(),
        },
        content: blocks,
    })
}

fn build_request_with_cache(
    ctx: &Context,
    opts: &CompleteOpts,
    prompt_cache: bool,
) -> (AnthropicRequest, SentPrefix) {
    let last_tool = ctx.tools.len().checked_sub(1);
    let tools = ctx
        .tools
        .iter()
        .enumerate()
        .map(|(index, t)| AnthropicTool {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
            cache_control: (prompt_cache && Some(index) == last_tool).then(CacheControl::ephemeral),
        })
        .collect();

    let stable_end = ctx.stable_prefix_len.min(ctx.messages.len());
    let boundary_index = ctx.messages[..stable_end]
        .iter()
        .rposition(|message| message.content.iter().any(takes_cache_control));
    let (messages, sent) = SentPrefix::of_request(PROVIDER_STATE, ctx);
    let messages = messages
        .iter()
        .enumerate()
        .filter_map(|(i, msg)| message_to_anthropic(msg, boundary_index == Some(i)))
        .collect();

    let thinking_off = opts.thinking == ThinkingLevel::Off;
    let thinking_kind = if thinking_off {
        // Claude 5 enables adaptive thinking when the field is omitted, so an
        // explicit disabled value is required to honor the caller's intent.
        // Most later models reject that value and always think.
        (claude_version(&opts.model) >= Some((5, 0)) && !always_thinks(&opts.model))
            .then_some("disabled")
    } else {
        supports_adaptive_thinking(&opts.model).then_some("adaptive")
    };
    // With thinking off, the model keeps its own effort. A model that cannot
    // turn it off gets the lowest effort instead.
    let output_config = (!thinking_off || always_thinks(&opts.model))
        .then(|| effort(&opts.model, &opts.thinking))
        .flatten()
        .map(|effort| AnthropicOutputConfig { effort });
    let thinking = thinking_kind.map(|kind| AnthropicThinking {
        kind: kind.to_string(),
    });

    // Anthropic rejects a custom temperature when thinking is enabled —
    // drop it in that combination (core expresses intent, the provider
    // translates; ADR-001). The only setter today is the compaction
    // summarizer, which runs with thinking Off.
    let temperature = opts
        .temperature
        .filter(|_| thinking.is_none() && accepts_temperature(&opts.model));

    let request = AnthropicRequest {
        model: opts.model.clone(),
        max_tokens: resolve_max_output(opts.max_tokens, default_max_output(&opts.model), None),
        system: ctx.system.clone(),
        tools,
        messages,
        thinking,
        output_config,
        temperature,
        stream: false,
    };
    (request, sent)
}

#[cfg(test)]
fn build_request(ctx: &Context, opts: &CompleteOpts) -> AnthropicRequest {
    build_request_with_cache(ctx, opts, false).0
}

// --- WP07 controlled Messages wire (ADR-025, FR-04 requirements 1-13) ---
//
// Context: ADR-025. This is the Messages wire's provider-local serialization
// for the controlled transport. It is deliberately separate from
// `build_request_with_cache`: it emits ONLY the fixed body/header sets, sends
// automatic tool choice explicitly, never a forced choice, never a sampling or
// cache or thinking field, and uses the stable `/v1/messages` path only.

/// Build the fixed controlled Messages request (body + exact header set + URL).
/// The caller resolves `credential` from the profile's named variable; it is
/// injected into the `x-api-key` header and never logged.
pub(crate) fn controlled_request(
    spec: &super::ControlledModelSpec,
    req: &super::ControlledRequest,
    credential: &str,
    ctx: &Context,
) -> Result<super::ControlledHttp, String> {
    // Messages, with no cache_control (is_prefix_boundary = false everywhere).
    let messages: Vec<AnthropicMessage> = ctx
        .messages
        .iter()
        .filter_map(|msg| message_to_anthropic(msg, false))
        .collect();
    // Tool definitions carry no cache_control and no provider "strict" flag.
    let tools: Vec<Value> = ctx
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect();

    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), json!(spec.model));
    // max_tokens is caller-owned (FR-04 req 6, 11); the Messages wire requires
    // it, enforced at startup in `ControlledProfile::from_json`. Emit the
    // caller value; never inject a built-in default on the request path.
    if let Some(max_tokens) = req.max_tokens {
        body.insert("max_tokens".to_string(), json!(max_tokens));
    }
    if let Some(system) = &ctx.system {
        body.insert("system".to_string(), json!(system));
    }
    body.insert(
        "messages".to_string(),
        serde_json::to_value(&messages)
            .map_err(|e| format!("controlled messages serialize failed: {e}"))?,
    );
    body.insert("tools".to_string(), json!(tools));
    // Explicit automatic tool choice whenever tools are offered; never forced,
    // never `any`/`required` (FR-04 req 5).
    if !tools.is_empty() {
        body.insert("tool_choice".to_string(), json!({ "type": "auto" }));
    }
    super::apply_extra_body_fields(&mut body, &req.extra_body_fields)?;

    // Stable path only; never a beta path or beta query string (FR-04 req 7).
    let url = format!("{}/v1/messages", spec.base_url.trim_end_matches('/'));
    let headers = vec![
        ("x-api-key".to_string(), credential.to_string()),
        (
            "anthropic-version".to_string(),
            ANTHROPIC_VERSION.to_string(),
        ),
        ("content-type".to_string(), "application/json".to_string()),
    ];
    Ok(super::ControlledHttp {
        url,
        headers,
        body: Value::Object(body),
    })
}

/// Decode a successful controlled Messages response body.
pub(crate) fn controlled_decode(body: &str, _model: &str) -> LlmResponse {
    let raw: AnthropicResponse = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(e) => return LlmResponse::error(format!("controlled parse error: {e}")),
    };
    let content = raw
        .content
        .into_iter()
        .flat_map(AnthropicResponseBlock::into_contents)
        .collect();
    let response = LlmResponse {
        retryable: false,
        content,
        stop_reason: map_stop_reason(raw.stop_reason.as_deref()),
        error_message: None,
        context_overflow: false,
        usage: map_usage(raw.usage),
    };
    explain_error(response, raw.stop_reason.as_deref())
}

// --- Streaming (vikunja #957) ---

/// One in-progress content block, tracked by SSE `index` from
/// `content_block_start` through `content_block_delta`/`_stop`.
enum PartialBlock {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    RedactedThinking(String),
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
    },
}

/// Accumulates Anthropic's `message_start`/`content_block_*`/`message_delta`
/// SSE event stream into the same `LlmResponse` shape `complete` builds from
/// one JSON body, while surfacing text/thinking deltas live via `on_data`.
#[derive(Default)]
struct StreamState {
    blocks: Vec<PartialBlock>,
    stop_reason: Option<String>,
    usage: AnthropicUsage,
}

impl Default for PartialBlock {
    fn default() -> Self {
        PartialBlock::Text(String::new())
    }
}

impl StreamState {
    /// Feed one decoded SSE `data:` JSON payload. Returns text/thinking
    /// deltas to forward live; tool-call inputs accumulate silently and only
    /// appear in the final `finish()` response.
    fn on_data(&mut self, data: &Value) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        match data["type"].as_str() {
            Some("message_start") => {
                if let Ok(usage) = serde_json::from_value(data["message"]["usage"].clone()) {
                    self.usage.update(AnthropicUsage {
                        // A placeholder here. `message_delta` has the real count,
                        // and a stream that ends before it reported none (#1870).
                        output_tokens: None,
                        output_tokens_details: Value::Null,
                        ..usage
                    });
                }
            }
            Some("content_block_start") => {
                let idx = data["index"].as_u64().unwrap_or(0) as usize;
                let cb = &data["content_block"];
                let block = match cb["type"].as_str() {
                    Some("thinking") => PartialBlock::Thinking {
                        text: String::new(),
                        signature: String::new(),
                    },
                    // It arrives whole, without deltas.
                    Some("redacted_thinking") => PartialBlock::RedactedThinking(
                        cb["data"].as_str().unwrap_or_default().to_string(),
                    ),
                    Some("tool_use") => PartialBlock::ToolUse {
                        id: cb["id"].as_str().unwrap_or_default().to_string(),
                        name: cb["name"].as_str().unwrap_or_default().to_string(),
                        partial_json: String::new(),
                    },
                    _ => PartialBlock::Text(String::new()),
                };
                while self.blocks.len() <= idx {
                    self.blocks.push(PartialBlock::default());
                }
                self.blocks[idx] = block;
            }
            Some("content_block_delta") => {
                let idx = data["index"].as_u64().unwrap_or(0) as usize;
                let delta = &data["delta"];
                if let Some(block) = self.blocks.get_mut(idx) {
                    match (block, delta["type"].as_str()) {
                        (PartialBlock::Text(t), Some("text_delta")) => {
                            let piece = delta["text"].as_str().unwrap_or_default();
                            t.push_str(piece);
                            events.push(StreamEvent::TextDelta(piece.to_string()));
                        }
                        (PartialBlock::Thinking { text, .. }, Some("thinking_delta")) => {
                            let piece = delta["thinking"].as_str().unwrap_or_default();
                            text.push_str(piece);
                            events.push(StreamEvent::ThinkingDelta(piece.to_string()));
                        }
                        (PartialBlock::Thinking { signature, .. }, Some("signature_delta")) => {
                            signature.push_str(delta["signature"].as_str().unwrap_or_default());
                        }
                        (PartialBlock::ToolUse { partial_json, .. }, Some("input_json_delta")) => {
                            partial_json
                                .push_str(delta["partial_json"].as_str().unwrap_or_default());
                        }
                        _ => {}
                    }
                }
            }
            Some("message_delta") => {
                if let Some(sr) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(sr.to_string());
                }
                if let Ok(usage) = serde_json::from_value(data["usage"].clone()) {
                    self.usage.update(usage);
                }
            }
            _ => {}
        }
        events
    }

    fn finish(self) -> LlmResponse {
        let mut content = Vec::new();
        for block in self.blocks {
            match block {
                PartialBlock::Text(t) if t.is_empty() => {}
                PartialBlock::Text(t) => content.push(ContentBlock::Text(t)),
                PartialBlock::Thinking { text, signature } => {
                    content.push(ContentBlock::Thinking(text));
                    if !signature.is_empty() {
                        content.push(signature_state(signature));
                    }
                }
                PartialBlock::RedactedThinking(data) => content.push(redacted_state(data)),
                PartialBlock::ToolUse {
                    id,
                    name,
                    partial_json,
                } => {
                    let input: Value = serde_json::from_str(&partial_json)
                        .unwrap_or_else(|_| Value::Object(Default::default()));
                    content.push(ContentBlock::ToolCall { id, name, input });
                }
            }
        }
        let stop_reason = map_stop_reason(self.stop_reason.as_deref());
        let usage = map_usage(self.usage);
        let response = LlmResponse {
            retryable: false,
            content,
            stop_reason,
            error_message: None,
            context_overflow: false,
            usage,
        };
        explain_error(response, self.stop_reason.as_deref())
    }
}

/// Explain a reply with an error status.
async fn error_response(resp: reqwest::Response) -> LlmResponse {
    let status = resp.status();
    // Anthropic support asks for this id. The body usually has it too, but a
    // gateway can leave it out there (vikunja #2082).
    let request_id = resp
        .headers()
        .get("request-id")
        .and_then(|id| id.to_str().ok())
        .map(str::to_owned);
    let body = resp.text().await.unwrap_or_default();
    let mut full = format!("API {status}: {body}");
    if let Some(id) = request_id.filter(|id| !body.contains(id)) {
        full.push_str(&format!(" (request-id: {id})"));
    }
    let response = if is_context_overflow_error(&body) {
        LlmResponse::context_overflow_error(full)
    } else if super::is_retryable_status(status.as_u16()) {
        // #1240: classify transient upstream failures here so core can
        // retry without inspecting provider phrasing (ADR-001).
        LlmResponse::retryable_error(full)
    } else {
        LlmResponse::error(full)
    };
    response.with_http_status(status.as_u16())
}

// --- Rejected thinking (vikunja #2082) ---

/// The message and block in an error like ``messages.11.content.0: Invalid
/// `signature` in `thinking` block``. A longer form of the same error says that
/// the block is bound to a different conversation.
fn rejected_thinking_position(error: &str) -> Option<(usize, usize)> {
    let before = error
        .split_once(": Invalid `signature` in `thinking` block")?
        .0;
    let position = &before[before.rfind("messages.")?..];
    let mut parts = position.split('.').skip(1);
    let message = parts.next()?.parse().ok()?;
    let block = parts.nth(1)?.parse().ok()?;
    Some((message, block))
}

/// The signed block of `ctx` that a request sent as block `block` of message
/// `message`, as positions in `ctx`.
fn sent_thinking(ctx: &Context, message: usize, block: usize) -> Option<(usize, usize)> {
    let (messages, _) = SentPrefix::of_request(PROVIDER_STATE, ctx);
    let sent: Vec<_> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| message_to_anthropic(m, false).is_some())
        .collect();
    // The API counts two messages of one role in a row as one, so then its
    // position can mean another block.
    if sent.windows(2).any(|pair| pair[0].1.role == pair[1].1.role) {
        return None;
    }
    let (index, message) = *sent.get(message)?;
    let content = &message.content;
    let (at, _) = content
        .iter()
        .enumerate()
        .filter(|(i, b)| content_block_to_anthropic(b, content.get(i + 1), None).is_some())
        .nth(block)?;
    let signature = thinking_signature(content.get(at + 1))?;
    let original = ctx.messages[index]
        .content
        .iter()
        .position(|b| thinking_signature(Some(b)) == Some(signature))?;
    Some((index, original))
}

/// The messages of `ctx` without the thinking that `error` names. Thinking that
/// was produced after it is then no longer valid, so `SentPrefix` leaves it out.
///
/// Without a clear position, all signed thinking goes, as Anthropic documents.
/// The text of the thinking stays in the history; without a signature it is
/// never sent.
fn without_rejected_thinking(ctx: &Context, error: &str) -> Option<Vec<Message>> {
    let (message, block) = rejected_thinking_position(error)?;
    let mut messages = ctx.messages.clone();
    if let Some((message, block)) = sent_thinking(ctx, message, block) {
        messages[message].content.remove(block);
        return Some(messages);
    }
    let mut removed = false;
    for message in &mut messages {
        message.content.retain(|block| {
            let signed = matches!(block, ContentBlock::ProviderState { provider, .. }
                if provider == PROVIDER_STATE);
            removed |= signed;
            !signed
        });
    }
    removed.then_some(messages)
}

// --- Provider ---

pub struct AnthropicProvider {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
    prompt_cache: bool,
    /// Bounded HTTP/SSE deadlines (#1107).
    timeouts: super::ProviderTimeouts,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

impl AnthropicProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        let timeouts = super::ProviderTimeouts::default();
        AnthropicProvider {
            // Built through `ProviderTimeouts` so a client can never be
            // constructed without a connect deadline (#1107).
            client: timeouts.client(),
            api_key: api_key.into(),
            base_url: DEFAULT_BASE_URL.to_string(),
            prompt_cache: false,
            timeouts,
        }
    }

    pub fn with_timeouts(mut self, timeouts: super::ProviderTimeouts) -> Self {
        self.client = timeouts.client();
        self.timeouts = timeouts;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.prompt_cache = enabled;
        self
    }

    pub fn from_env() -> Result<Self, String> {
        let key = std::env::var("ANTHROPIC_API_KEY")
            .map_err(|_| "ANTHROPIC_API_KEY not set".to_string())?;
        Ok(AnthropicProvider::new(key))
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn supports_images(&self) -> bool {
        true
    }

    async fn without_rejected_thinking(
        &self,
        ctx: &Context,
        _model: &str,
        error: &str,
    ) -> Option<Vec<Message>> {
        without_rejected_thinking(ctx, error)
    }

    async fn complete(&self, ctx: &Context, opts: &CompleteOpts) -> LlmResponse {
        let (request, prefix) = build_request_with_cache(ctx, opts, self.prompt_cache);

        let result = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&request)
            .send();
        // #1107: bound the wait for response headers. Without this a server
        // that accepts the connection and never answers holds the turn open
        // indefinitely.
        let result =
            match super::with_deadline("response headers", self.timeouts.headers, result).await {
                Ok(r) => r,
                Err(timeout) => return timeout,
            };

        let resp = match result {
            Err(e) => return LlmResponse::send_error("network error", &e),
            Ok(r) => r,
        };

        if !resp.status().is_success() {
            return error_response(resp).await;
        }

        let raw: AnthropicResponse = match resp.json().await {
            Err(e) => return LlmResponse::error(format!("parse error: {e}")),
            Ok(r) => r,
        };

        let mut content: Vec<_> = raw
            .content
            .into_iter()
            .flat_map(AnthropicResponseBlock::into_contents)
            .collect();
        prefix.bind(&mut content);
        let stop_reason = map_stop_reason(raw.stop_reason.as_deref());
        let usage = map_usage(raw.usage);

        let response = LlmResponse {
            retryable: false,
            content,
            stop_reason,
            error_message: None,
            context_overflow: false,
            usage,
        };
        explain_error(response, raw.stop_reason.as_deref())
    }

    async fn stream(
        &self,
        ctx: &Context,
        opts: &CompleteOpts,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> LlmResponse {
        use eventsource_stream::Eventsource;
        use futures_util::StreamExt;

        let (mut request, prefix) = build_request_with_cache(ctx, opts, self.prompt_cache);
        request.stream = true;

        let result = self
            .client
            .post(format!("{}/v1/messages", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&request)
            .send();
        // #1107: bound the wait for response headers. Without this a server
        // that accepts the connection and never answers holds the turn open
        // indefinitely.
        let result =
            match super::with_deadline("response headers", self.timeouts.headers, result).await {
                Ok(r) => r,
                Err(timeout) => return timeout,
            };

        let resp = match result {
            Err(e) => return LlmResponse::send_error("network error", &e),
            Ok(r) => r,
        };

        if !resp.status().is_success() {
            return error_response(resp).await;
        }

        let mut events = resp.bytes_stream().eventsource();
        let mut state = StreamState::default();

        // #1107: the first event may be preceded by minutes of reasoning, so it
        // gets its own generous allowance; every event after resets a much
        // shorter idle deadline. That distinction is the whole point — a
        // single total-duration cap cannot tell a slow-but-alive generation
        // from a dead socket.
        let mut first = true;
        loop {
            let limit = if first {
                self.timeouts.first_event
            } else {
                self.timeouts.idle
            };
            let phase = if first {
                "first stream event"
            } else {
                "stream idle"
            };
            let next = match super::with_deadline(phase, limit, events.next()).await {
                Ok(next) => next,
                Err(timeout) => return timeout,
            };
            first = false;
            let Some(event) = next else { break };
            let event = match event {
                Ok(e) => e,
                // #1418: a mid-stream socket break is transport, not phrasing —
                // classify it retryable so core resumes the turn (ADR-001).
                Err(e) => return super::stream_error_response("stream error", e),
            };
            if event.event == "ping" {
                continue;
            }
            let data: Value = match serde_json::from_str(&event.data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if data["type"] == "error" {
                let msg = data["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown stream error");
                let full = format!("API error: {msg}");
                if is_context_overflow_error(msg) {
                    return LlmResponse::context_overflow_error(full);
                }
                return LlmResponse::error(full);
            }
            for ev in state.on_data(&data) {
                on_event(ev);
            }
        }

        let mut response = state.finish();
        prefix.bind(&mut response.content);
        response
    }

    async fn context_window(&self, model: &str) -> Option<u64> {
        let resp = self
            .client
            .get(format!("{}/v1/models/{model}", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        max_input_tokens_from_model(&body).map(effective_context_window)
    }

    async fn list_models(&self) -> Option<Vec<String>> {
        // The API returns newest-first, which is exactly the order the
        // failover chain wants (walk forward = degrade to older siblings).
        let resp = self
            .client
            .get(format!("{}/v1/models?limit=1000", self.base_url))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        let ids: Vec<String> = body["data"]
            .as_array()?
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect();
        (!ids.is_empty()).then_some(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ToolSchema;
    use serde_json::json;

    /// vikunja #1418: the Anthropic adapter's mid-stream read-error path must
    /// classify a broken transport (the reported HTTP/2 CANCEL) retryable so the
    /// turn resumes rather than dead-stopping.
    #[test]
    fn anthropic_mid_stream_transport_break_is_retryable() {
        let broken = eventsource_stream::EventStreamError::<String>::Transport(
            "http/2 stream closed with error code CANCEL (0x8)".to_string(),
        );
        let resp = crate::providers::stream_error_response("stream error", broken);
        assert!(resp.retryable);
        assert!(resp
            .error_message
            .as_deref()
            .is_some_and(|m| m.contains("stream error") && m.contains("CANCEL")));
    }

    /// vikunja #1875: an error always has a message, and a reply that broke
    /// off is transient.
    #[test]
    fn a_reply_without_a_known_stop_reason_has_an_error_message() {
        let text = json!({"type": "content_block_delta", "index": 0,
                          "delta": {"type": "text_delta", "text": "Half"}});
        let start = json!({"type": "content_block_start", "index": 0,
                           "content_block": {"type": "text", "text": ""}});
        let mut cut = StreamState::default();
        cut.on_data(&start);
        cut.on_data(&text);
        let cut = cut.finish();
        assert_eq!(cut.stop_reason, StopReason::Error);
        assert!(cut.retryable);
        let message = cut.error_message.expect("a message");
        assert!(message.contains("without a stop reason"), "{message}");
        assert!(cut.content.is_empty(), "the request is sent again");

        let mut unknown = StreamState::default();
        unknown.on_data(&json!({"type": "message_delta", "delta": {"stop_reason": "new_reason"}}));
        let body = r#"{"content": [], "stop_reason": "new_reason",
                       "usage": {"input_tokens": 1, "output_tokens": 1}}"#;
        for response in [unknown.finish(), controlled_decode(body, "m")] {
            assert_eq!(response.stop_reason, StopReason::Error);
            assert!(!response.retryable);
            let message = response.error_message.expect("a message");
            assert!(message.contains("new_reason"), "{message}");
        }
    }

    // --- map_stop_reason ---

    #[test]
    fn stop_reason_end_turn() {
        assert_eq!(map_stop_reason(Some("end_turn")), StopReason::EndTurn);
    }

    #[test]
    fn stop_reason_stop_sequence_maps_to_end_turn() {
        assert_eq!(map_stop_reason(Some("stop_sequence")), StopReason::EndTurn);
    }

    #[test]
    fn stop_reason_tool_use() {
        assert_eq!(map_stop_reason(Some("tool_use")), StopReason::ToolUse);
    }

    #[test]
    fn stop_reason_max_tokens() {
        assert_eq!(map_stop_reason(Some("max_tokens")), StopReason::MaxTokens);
    }

    #[test]
    fn stop_reason_refusal() {
        assert_eq!(map_stop_reason(Some("refusal")), StopReason::Refusal);
    }

    #[test]
    fn stop_reason_unknown_maps_to_error() {
        assert_eq!(map_stop_reason(Some("unknown_future")), StopReason::Error);
        assert_eq!(map_stop_reason(None), StopReason::Error);
    }

    // --- map_usage ---

    #[test]
    fn map_usage_tokens_pass_through() {
        let raw = AnthropicUsage {
            input_tokens: Some(1_000),
            output_tokens: Some(500),
            cache_read_input_tokens: Some(2_000),
            cache_creation_input_tokens: Some(100),
            ..AnthropicUsage::default()
        };
        let u = map_usage(raw);
        assert_eq!(u.input, 1_000);
        assert_eq!(u.output, 500);
        assert_eq!(u.reasoning_output, None);
        assert_eq!(u.thinking_bytes, 0);
        assert_eq!(u.cache_read, 2_000);
        assert_eq!(u.cache_write, 100);
    }

    #[test]
    fn map_usage_matches_canonical_semantics() {
        // Anthropic's input_tokens already EXCLUDES the cached portions, so
        // a plain pass-through satisfies the canonical Usage semantics
        // (ADR-002): prompt_tokens() = input + cache_read + cache_write =
        // the full window occupancy.
        let raw = AnthropicUsage {
            input_tokens: Some(1_000),
            output_tokens: Some(500),
            cache_read_input_tokens: Some(2_000),
            cache_creation_input_tokens: Some(100),
            ..AnthropicUsage::default()
        };
        let u = map_usage(raw);
        assert_eq!(u.prompt_tokens(), 3_100);
    }

    // --- context-overflow classification (ADR-002, vikunja #964) ---

    #[test]
    fn overflow_classifier_matches_anthropic_phrasings() {
        for msg in [
            "prompt is too long: 213462 tokens > 200000 maximum",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Prompt is too long"}}"#,
            "input length and `max_tokens` exceed context limit: 199000 + 8192 > 200000",
        ] {
            assert!(
                is_context_overflow_error(msg),
                "should classify as overflow: {msg}"
            );
        }
    }

    #[test]
    fn overflow_classifier_rejects_other_anthropic_errors() {
        for msg in [
            "rate limit exceeded",
            "invalid x-api-key",
            "overloaded_error: Overloaded",
            "max_tokens: must be greater than 0",
        ] {
            assert!(
                !is_context_overflow_error(msg),
                "must not classify as overflow: {msg}"
            );
        }
    }

    // --- context window (vikunja #965) ---

    #[test]
    fn max_input_tokens_parsed_from_model_body() {
        let body = json!({"id": "claude-opus-4-8", "max_input_tokens": 200000});
        assert_eq!(max_input_tokens_from_model(&body), Some(200_000));
    }

    #[test]
    fn max_input_tokens_absent_is_none() {
        let body = json!({"id": "claude-opus-4-8"});
        assert_eq!(max_input_tokens_from_model(&body), None);
    }

    #[test]
    fn max_input_tokens_zero_is_none() {
        let body = json!({"id": "claude-opus-4-8", "max_input_tokens": 0});
        assert_eq!(max_input_tokens_from_model(&body), None);
    }

    // --- effective_context_window (vikunja #1228) ---

    #[test]
    fn beta_ceiling_is_clamped_to_serving_window() {
        // The models endpoint advertises the 1M long-context beta ceiling;
        // without the `context-1m` beta header our requests cap at 200k.
        assert_eq!(effective_context_window(1_000_000), 200_000);
    }

    #[test]
    fn windows_at_or_below_the_cap_pass_through() {
        assert_eq!(effective_context_window(200_000), 200_000);
        assert_eq!(effective_context_window(150_000), 150_000);
    }

    #[tokio::test]
    async fn list_models_returns_slugs_in_api_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let mut head = Vec::new();
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = r#"{"data":[{"id":"claude-opus-5","created_at":"2026-07-24T00:00:00Z"},{"id":"claude-opus-4-8","created_at":"2026-05-28T00:00:00Z"}],"has_more":false}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.ok();
            }
        });
        let provider =
            AnthropicProvider::new("k").with_base_url(format!("http://127.0.0.1:{port}"));
        assert_eq!(
            provider.list_models().await,
            Some(vec![
                "claude-opus-5".to_string(),
                "claude-opus-4-8".to_string()
            ]),
            "newest-first API order must be preserved"
        );
    }

    #[tokio::test]
    async fn list_models_returns_none_on_http_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp =
                    "HTTP/1.1 401 Unauthorized\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
                stream.write_all(resp.as_bytes()).await.ok();
            }
        });
        let provider =
            AnthropicProvider::new("bad").with_base_url(format!("http://127.0.0.1:{port}"));
        assert_eq!(
            provider.list_models().await,
            None,
            "a failed fetch must fall back, never yield a partial catalog"
        );
    }

    #[tokio::test]
    async fn context_window_clamps_models_api_beta_ceiling() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                // Drain the request head before responding so the client never
                // sees the connection close with unread request bytes in
                // flight (a connection-reset flake on some platforms).
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 1024];
                let mut head = Vec::new();
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    head.extend_from_slice(&buf[..n]);
                    if head.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let body = r#"{"id":"claude-opus-5","max_input_tokens":1000000}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.ok();
            }
        });
        let provider =
            AnthropicProvider::new("k").with_base_url(format!("http://127.0.0.1:{port}"));
        // Regression for vikunja #1228: 1M-advertised models must resolve to
        // the real serving window or ADR-002 compaction never triggers.
        assert_eq!(
            provider.context_window("claude-opus-5").await,
            Some(200_000)
        );
    }

    /// The acceptance criterion that keeps the fix honest: a slow but *active*
    /// generation must survive many idle windows. If this ever fails, the idle
    /// deadline has stopped resetting and #1107's fix has become a regression
    /// that kills long reasoning turns.
    #[tokio::test]
    async fn a_slow_but_active_stream_survives_many_idle_windows() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                stream.write_all(head.as_bytes()).await.ok();
                // A text block must be opened before deltas for it parse.
                let start = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n";
                stream.write_all(start.as_bytes()).await.ok();
                stream.flush().await.ok();
                // 10 events, each arriving at ~60% of the idle deadline: total
                // elapsed far exceeds one window, but no single gap does.
                for i in 0..10 {
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    let ev = format!(
                        "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"{i}\"}}}}\n\n"
                    );
                    if stream.write_all(ev.as_bytes()).await.is_err() {
                        return;
                    }
                    stream.flush().await.ok();
                }
                let stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                stream.write_all(stop.as_bytes()).await.ok();
                stream.flush().await.ok();
                stream.shutdown().await.ok();
            }
        });

        let provider = AnthropicProvider::new("k")
            .with_base_url(format!("http://127.0.0.1:{port}"))
            .with_timeouts(crate::providers::ProviderTimeouts {
                first_event: std::time::Duration::from_millis(500),
                idle: std::time::Duration::from_millis(100),
                ..crate::providers::ProviderTimeouts::default()
            });
        let ctx = Context {
            messages: vec![Message::user("hi")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };

        let mut deltas = 0usize;
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.stream(&ctx, &CompleteOpts::default(), &mut |_| deltas += 1),
        )
        .await
        .expect("must not hang");

        // Assert on the deadline specifically, not on stop_reason: this
        // synthetic stream does not emit a `message_delta` carrying a real
        // stop_reason, so `StopReason::Error` here would be a fixture artifact
        // rather than the behaviour under test.
        let msg = resp.error_message.clone().unwrap_or_default();
        assert!(
            !msg.contains("timed out"),
            "an active stream must not hit any deadline, got: {msg}"
        );
        assert!(
            deltas >= 5,
            "deltas kept arriving across many idle windows, got {deltas}"
        );
    }

    /// The stall a header deadline cannot catch: headers arrive, one event
    /// arrives, then the stream goes silent forever. Only a per-event idle
    /// deadline that resets on activity distinguishes this from a healthy slow
    /// generation.
    #[tokio::test]
    async fn a_stream_that_stalls_mid_generation_hits_the_idle_deadline() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _held = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                stream.write_all(head.as_bytes()).await.ok();
                // One well-formed event, then silence — connection stays open.
                let ev = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
                stream.write_all(ev.as_bytes()).await.ok();
                stream.flush().await.ok();
                std::future::pending::<()>().await;
            }
        });

        let provider = AnthropicProvider::new("k")
            .with_base_url(format!("http://127.0.0.1:{port}"))
            .with_timeouts(crate::providers::ProviderTimeouts {
                first_event: std::time::Duration::from_millis(500),
                idle: std::time::Duration::from_millis(150),
                ..crate::providers::ProviderTimeouts::default()
            });
        let ctx = Context {
            messages: vec![Message::user("hi")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.stream(&ctx, &CompleteOpts::default(), &mut |_| {}),
        )
        .await
        .expect("must not hang");

        assert_eq!(resp.stop_reason, StopReason::Error);
        assert!(resp.retryable);
        let msg = resp.error_message.unwrap_or_default();
        assert!(
            msg.contains("stream idle"),
            "must be attributed to the idle deadline, not the first-event one: {msg}"
        );
    }

    /// vikunja #1107: the actual incident. A server that accepts the connection
    /// and then never responds previously held the turn open forever — the
    /// reported prompt ran ~46 minutes, ~41 of them after the client's pipe had
    /// already broken.
    ///
    /// The outer `tokio::time::timeout` is a test guard, not the thing under
    /// test: without the fix this call never returns, and a hanging test is
    /// worse than a failing one.
    #[tokio::test]
    async fn a_server_that_never_responds_is_bounded_not_infinite() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Hold the accepted connection open and never write a byte.
        let _held = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                std::future::pending::<()>().await;
                drop(stream);
            }
        });

        let provider = AnthropicProvider::new("k")
            .with_base_url(format!("http://127.0.0.1:{port}"))
            .with_timeouts(crate::providers::ProviderTimeouts {
                headers: std::time::Duration::from_millis(150),
                ..crate::providers::ProviderTimeouts::default()
            });
        let ctx = Context {
            messages: vec![Message::user("hi")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };

        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            provider.complete(&ctx, &CompleteOpts::default()),
        )
        .await
        .expect("must not hang — this is the #1107 defect");

        assert_eq!(resp.stop_reason, StopReason::Error);
        assert!(resp.retryable, "a stalled connection is transient");
        assert!(resp.error_message.unwrap_or_default().contains("timed out"));
    }

    /// vikunja #1240: transient upstream failures must be classified at the
    /// provider boundary so core can retry without reading provider phrasing.
    #[tokio::test]
    async fn complete_classifies_transient_and_fatal_http_failures() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn respond_with(status_line: &'static str) -> LlmResponse {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let mut head = Vec::new();
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        head.extend_from_slice(&buf[..n]);
                        if head.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let body = r#"{"error":{"message":"upstream"}}"#;
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(resp.as_bytes()).await.ok();
                }
            });
            let provider =
                AnthropicProvider::new("k").with_base_url(format!("http://127.0.0.1:{port}"));
            let ctx = Context {
                messages: vec![Message::user("hi")],
                system: None,
                tools: vec![],
                stable_prefix_len: 0,
            };
            provider.complete(&ctx, &CompleteOpts::default()).await
        }

        let overloaded = respond_with("529 Overloaded").await;
        assert_eq!(overloaded.stop_reason, StopReason::Error);
        assert!(overloaded.retryable, "5xx overload is transient");

        let rate_limited = respond_with("429 Too Many Requests").await;
        assert!(rate_limited.retryable, "429 is transient");

        // A bad key is fatal: retrying — or failing over to another model with
        // the same credentials — would only hide the misconfiguration.
        let unauthorized = respond_with("401 Unauthorized").await;
        assert!(!unauthorized.retryable, "401 must not be retryable");

        let bad_request = respond_with("400 Bad Request").await;
        assert!(!bad_request.retryable, "400 must not be retryable");
    }

    /// vikunja #2082: a gateway can leave the request id out of the body.
    #[tokio::test]
    async fn an_error_names_the_request_id_once() {
        async fn error_with_body(body: &'static str) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    assert_ne!(stream.read_buf(&mut head).await.unwrap(), 0);
                }
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nrequest-id: req_7\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            });
            let provider = AnthropicProvider::new("k").with_base_url(url);
            let ctx = conversation_with_thinking(&[]);
            let response = provider.complete(&ctx, &CompleteOpts::default()).await;
            response.error_message.unwrap()
        }

        assert_eq!(
            error_with_body("no").await,
            "API 400 Bad Request: no (request-id: req_7)"
        );
        let named = error_with_body(r#"{"request_id":"req_7"}"#).await;
        assert_eq!(named.matches("req_7").count(), 1, "{named}");
    }

    fn context_of(messages: Vec<Message>) -> Context {
        Context {
            messages,
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        }
    }

    /// A question, then one signed reply and one more question for each name.
    fn conversation_with_thinking(names: &[&str]) -> Context {
        let mut ctx = context_of(vec![Message::user("start")]);
        for name in names {
            let (_, prefix) = SentPrefix::of_request(PROVIDER_STATE, &ctx);
            let mut content = vec![
                ContentBlock::Thinking(format!("thought {name}")),
                ContentBlock::ProviderState {
                    provider: PROVIDER_STATE.into(),
                    data: json!({"type": THINKING_SIGNATURE_STATE, "signature": name}),
                },
                ContentBlock::Text("reply".into()),
            ];
            prefix.bind(&mut content);
            ctx.messages.push(Message {
                role: Role::Assistant,
                content,
            });
            ctx.messages.push(Message::user("next"));
        }
        ctx
    }

    fn sent_signatures(ctx: &Context) -> Vec<String> {
        let request = serde_json::to_value(build_request(ctx, &CompleteOpts::default())).unwrap();
        let messages = request["messages"].as_array().unwrap();
        let blocks = messages
            .iter()
            .flat_map(|m| m["content"].as_array().unwrap());
        blocks
            .filter_map(|block| block["signature"].as_str().map(str::to_owned))
            .collect()
    }

    fn rejection(position: &str) -> String {
        format!(
            "API 400 Bad Request: {{\"message\":\"{position}: Invalid `signature` in `thinking` block\"}}"
        )
    }

    fn after_rejection(ctx: &Context, error: &str) -> Option<Vec<String>> {
        let messages = without_rejected_thinking(ctx, error)?;
        Some(sent_signatures(&context_of(messages)))
    }

    #[test]
    fn rejected_thinking_goes_with_all_thinking_after_it() {
        let ctx = conversation_with_thinking(&["a", "b", "c"]);
        assert_eq!(sent_signatures(&ctx), ["a", "b", "c"]);
        let after = |position| after_rejection(&ctx, &rejection(position)).unwrap();
        assert_eq!(after("messages.5.content.0"), ["a", "b"]);
        assert_eq!(after("messages.3.content.0"), ["a"]);
        assert!(after("messages.1.content.0").is_empty());

        let bound = "messages.3.content.0: Invalid `signature` in `thinking` block. \
                     The block is bound to a different conversation.";
        assert_eq!(after_rejection(&ctx, bound).unwrap(), ["a"]);
    }

    /// The history can hold a message that is not sent, so positions differ.
    #[test]
    fn a_rejected_position_counts_sent_messages_only() {
        let mut ctx = conversation_with_thinking(&["a", "b", "c"]);
        let unsent = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking("unsigned".into())],
        };
        // Bind the replies again, now after the added message.
        ctx.messages.insert(0, unsent);
        for i in [2, 4, 6] {
            let before = context_of(ctx.messages[..i].to_vec());
            let (_, prefix) = SentPrefix::of_request(PROVIDER_STATE, &before);
            prefix.bind(&mut ctx.messages[i].content);
        }
        assert_eq!(sent_signatures(&ctx), ["a", "b", "c"]);
        let after = after_rejection(&ctx, &rejection("messages.3.content.0"));
        assert_eq!(after.unwrap(), ["a"]);
    }

    #[test]
    fn an_unclear_position_drops_all_thinking() {
        let ctx = conversation_with_thinking(&["a", "b"]);
        // The text of the reply, and a message that does not exist.
        for position in ["messages.1.content.1", "messages.9.content.0"] {
            assert!(after_rejection(&ctx, &rejection(position))
                .unwrap()
                .is_empty());
        }
        // The API counts two user messages in a row as one.
        let mut ctx = conversation_with_thinking(&["a", "b"]);
        ctx.messages.push(Message::user("one more"));
        let after = after_rejection(&ctx, &rejection("messages.3.content.0"));
        assert!(after.unwrap().is_empty());
    }

    #[test]
    fn other_errors_keep_the_thinking() {
        let ctx = conversation_with_thinking(&["a"]);
        for error in [
            "API 400 Bad Request: messages.1.content.0: `thinking` blocks cannot be modified",
            "API 400 Bad Request: messages.1.content.1.text: Field required",
            ": Invalid `signature` in `thinking` block",
            "",
        ] {
            assert!(after_rejection(&ctx, error).is_none(), "{error}");
        }
        // Nothing to leave out, so the same request would fail again.
        let ctx = conversation_with_thinking(&[]);
        assert!(after_rejection(&ctx, &rejection("messages.1.content.0")).is_none());
    }

    #[tokio::test]
    async fn context_window_returns_none_on_http_error() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let resp =
                    b"HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
                stream.write_all(resp).await.ok();
            }
        });
        let provider =
            AnthropicProvider::new("k").with_base_url(format!("http://127.0.0.1:{port}"));
        assert_eq!(provider.context_window("claude-opus-4-8").await, None);
    }

    /// ADR-041: no cost is derived, but the token mapping must stay exact.
    #[test]
    fn map_usage_maps_every_token_field() {
        let raw = AnthropicUsage {
            input_tokens: Some(11),
            output_tokens: Some(22),
            cache_read_input_tokens: Some(33),
            cache_creation_input_tokens: Some(44),
            ..AnthropicUsage::default()
        };
        let u = map_usage(raw);
        assert_eq!(
            (u.input, u.output, u.cache_read, u.cache_write),
            (11, 22, 33, 44)
        );
        assert!(u.prompt_reported);
        assert_eq!(u.reasoning_output, None);
    }

    /// vikunja #2078: the same details in a reply that is not streamed.
    #[test]
    fn map_usage_reads_the_cache_and_output_details() {
        let write =
            |usage: Value| map_usage(serde_json::from_value(usage).unwrap()).reported_cache_write();
        let parts = json!({"ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 4});
        assert_eq!(write(json!({"cache_creation": parts})), Some(7));
        assert_eq!(
            write(json!({"cache_creation": parts, "cache_creation_input_tokens": 9})),
            Some(9),
            "the total wins over its parts"
        );
        for absent in [
            json!({}),
            json!({"cache_creation": null}),
            json!({"cache_creation": {}}),
        ] {
            assert_eq!(write(absent.clone()), None, "{absent}");
        }
        let read =
            |usage: Value| map_usage(serde_json::from_value(usage).unwrap()).reported_cache_read();
        assert_eq!(read(json!({"cache_creation": parts})), Some(0));
        for unknown in [json!({}), json!({"cache_creation_input_tokens": 0})] {
            assert_eq!(read(unknown.clone()), None, "{unknown}");
        }
        let detail = json!({"output_tokens": 9, "output_tokens_details": {"thinking_tokens": 5}});
        let usage = map_usage(serde_json::from_value(detail).unwrap());
        assert_eq!((usage.output, usage.reasoning_output), (9, Some(5)));
    }

    #[test]
    fn map_usage_zero_tokens() {
        let u = map_usage(AnthropicUsage::default());
        assert_eq!(u.input, 0);
        assert!(
            !u.prompt_reported,
            "an absent input_tokens is not a reported zero"
        );
    }

    // --- build_request ---

    #[test]
    fn build_request_no_sampling_params() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        assert!(
            json.get("temperature").is_none(),
            "temperature must not appear"
        );
        assert!(json.get("top_p").is_none(), "top_p must not appear");
        assert!(json.get("top_k").is_none(), "top_k must not appear");
        assert!(
            json.get("budget_tokens").is_none(),
            "budget_tokens must not appear"
        );
    }

    #[test]
    fn build_request_serializes_base64_image_block() {
        let ctx = Context {
            messages: vec![Message {
                role: Role::User,
                content: vec![
                    ContentBlock::Text("describe this".into()),
                    ContentBlock::Image {
                        data: "aW1hZ2U=".into(),
                        media_type: "image/png".into(),
                        uri: Some("file:///tmp/image.png".into()),
                    },
                ],
            }],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        assert_eq!(
            json["messages"][0]["content"][1],
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "aW1hZ2U="
                }
            })
        );
    }

    #[test]
    fn cancelled_multi_call_history_preserves_signature_and_pairs_every_call() {
        let mut reply = vec![
            ContentBlock::Thinking("reasoning".into()),
            ContentBlock::ProviderState {
                provider: PROVIDER_STATE.into(),
                data: json!({
                    "type": THINKING_SIGNATURE_STATE,
                    "signature": "signed"
                }),
            },
            ContentBlock::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                input: json!({"path":"a"}),
            },
            ContentBlock::ToolCall {
                id: "c2".into(),
                name: "exec".into(),
                input: json!({"command":"work"}),
            },
        ];
        let mut ctx = Context {
            messages: vec![Message::user("run both")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        build_request_with_cache(&ctx, &CompleteOpts::default(), false)
            .1
            .bind(&mut reply);
        ctx.messages = crate::agent::materialize_cancelled_suffix(
            vec![
                Message::user("run both"),
                Message {
                    role: Role::Assistant,
                    content: reply,
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "c1".into(),
                        content: "ok".into(),
                        is_error: false,
                    }],
                },
            ],
            "cancelled; side effects uncertain",
        );
        let wire = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        let blocks = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().unwrap())
            .collect::<Vec<_>>();
        assert!(blocks
            .iter()
            .any(|block| block["type"] == "thinking" && block["signature"] == "signed"));
        for id in ["c1", "c2"] {
            assert_eq!(
                blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_use" && block["id"] == id)
                    .count(),
                1
            );
            assert_eq!(
                blocks
                    .iter()
                    .filter(|block| {
                        block["type"] == "tool_result" && block["tool_use_id"] == id
                    })
                    .count(),
                1
            );
        }
        assert!(blocks.iter().any(|block| {
            block["type"] == "tool_result"
                && block["tool_use_id"] == "c2"
                && block["is_error"] == true
        }));
    }

    #[test]
    fn provider_advertises_image_support() {
        assert!(AnthropicProvider::new("key").supports_images());
    }

    #[test]
    fn build_request_explicit_temperature_is_sent_when_thinking_off() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-6".to_string(),
            thinking: ThinkingLevel::Off,
            temperature: Some(0.0),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["temperature"], 0.0);
    }

    #[test]
    fn build_request_drops_temperature_when_thinking_enabled() {
        // Anthropic rejects a custom temperature alongside thinking; the
        // provider must drop it rather than send an invalid request.
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-8".to_string(), // supports adaptive thinking
            temperature: Some(0.0),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["thinking"]["type"], "adaptive");
        assert!(
            json.get("temperature").is_none(),
            "temperature must be dropped with thinking on"
        );
    }

    #[test]
    fn build_request_includes_adaptive_thinking_for_opus() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-8".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["thinking"]["type"], "adaptive");
    }

    #[test]
    fn build_request_includes_adaptive_thinking_for_opus_5() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-5".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["thinking"]["type"], "adaptive");
    }

    #[test]
    fn build_request_raises_sentinel_max_tokens_for_opus_4() {
        // Fresh session leaves max_tokens at 8192; opus-4 gets its real 32k max
        // output instead of truncating mid-reasoning ("Output Limit Reached").
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-8".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["max_tokens"], 32_000);
    }

    #[test]
    fn build_request_raises_sentinel_max_tokens_for_opus_5() {
        // opus-5 is adaptive too, so it gets the same safe floor as opus-4.
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-5".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["max_tokens"], 32_000);
    }

    /// vikunja #2078: gateways write the version with a dot.
    #[test]
    fn build_request_treats_sonnet_5_as_a_thinking_model() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        for model in ["claude-sonnet-5", "claude-sonnet-5-6", "claude-sonnet-5.6"] {
            let opts = CompleteOpts {
                model: model.to_string(),
                ..CompleteOpts::default()
            };
            let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
            assert_eq!(json["thinking"]["type"], "adaptive", "{model}");
            assert_eq!(json["max_tokens"], 32_000, "{model}");
        }
    }

    #[test]
    fn build_request_honors_explicit_max_tokens() {
        // A deliberate, non-sentinel budget is passed through untouched.
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-8".to_string(),
            max_tokens: 2_000,
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["max_tokens"], 2_000);
    }

    #[test]
    fn build_request_leaves_sentinel_for_unknown_model() {
        // Models without a known ceiling (e.g. haiku, no adaptive thinking) keep
        // the 8192 default.
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-haiku-4-5".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["max_tokens"], 8192);
    }

    #[test]
    fn build_request_disables_default_thinking_for_opus_5() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-5".to_string(),
            thinking: ThinkingLevel::Off,
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert_eq!(json["thinking"]["type"], "disabled");
    }

    /// These models reject both fields, which the summary request of compaction
    /// asks for (vikunja #2079).
    #[test]
    fn build_request_leaves_out_settings_that_the_model_rejects() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        for model in ["claude-opus-5-6", "claude-opus-5.5", "claude-sonnet-5-6"] {
            let opts = CompleteOpts {
                model: model.to_string(),
                thinking: ThinkingLevel::Off,
                temperature: Some(0.0),
                ..CompleteOpts::default()
            };
            let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
            assert!(json.get("thinking").is_none(), "{model}");
            assert!(json.get("temperature").is_none(), "{model}");
        }
    }

    fn thinking_fields(model: &str, thinking: ThinkingLevel) -> (Value, Value) {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: model.to_string(),
            thinking,
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        (
            json["thinking"]["type"].clone(),
            json["output_config"]["effort"].clone(),
        )
    }

    /// vikunja #2187: every level sent the same request.
    #[test]
    fn build_request_sends_the_thinking_level_as_effort() {
        use ThinkingLevel::*;
        let all = [
            (Minimal, "low"),
            (Low, "low"),
            (Medium, "medium"),
            (High, "high"),
            (XHigh, "xhigh"),
            (Max, "max"),
        ];
        for model in [
            "claude-sonnet-5-6",
            "claude-sonnet-5.6",
            "claude-opus-5-6",
            "claude-opus-5",
            "claude-opus-4-7",
            "claude-haiku-5-5",
            "claude-fable-5",
        ] {
            for (level, effort) in &all {
                assert_eq!(
                    thinking_fields(model, level.clone()),
                    (json!("adaptive"), json!(effort)),
                    "{model} {level:?}"
                );
            }
        }
    }

    /// A level that the model rejects becomes the next lower one it accepts.
    #[test]
    fn build_request_sends_only_effort_that_the_model_accepts() {
        use ThinkingLevel::*;
        for (model, level, effort) in [
            ("claude-opus-4-6", XHigh, json!("high")),
            ("claude-opus-4-6", Max, json!("max")),
            ("claude-sonnet-4-6", XHigh, json!("high")),
            ("claude-sonnet-4-6", Max, json!("max")),
            ("claude-mythos-preview", XHigh, json!("high")),
            ("claude-mythos-preview", Max, json!("max")),
            ("claude-opus-4-5-20251101", Medium, json!("medium")),
            ("claude-opus-4-5-20251101", Max, json!("high")),
            ("claude-opus-4-1", High, Value::Null),
            ("claude-sonnet-4-5", High, Value::Null),
            ("claude-haiku-4-5", High, Value::Null),
            ("some-other-model", High, Value::Null),
        ] {
            assert_eq!(
                thinking_fields(model, level.clone()).1,
                effort,
                "{model} {level:?}"
            );
        }
    }

    /// "off" turns thinking off where the model allows it. The others think as
    /// little as they can.
    #[test]
    fn build_request_turns_thinking_off_or_down() {
        for (model, thinking, effort) in [
            ("claude-sonnet-5-6", Value::Null, json!("low")),
            ("claude-opus-5.5", Value::Null, json!("low")),
            ("claude-fable-5", Value::Null, json!("low")),
            ("claude-opus-5", json!("disabled"), Value::Null),
            ("claude-sonnet-5", json!("disabled"), Value::Null),
            ("claude-haiku-5-5", json!("disabled"), Value::Null),
            ("claude-opus-4-8", Value::Null, Value::Null),
            ("claude-haiku-4-5", Value::Null, Value::Null),
        ] {
            assert_eq!(
                thinking_fields(model, ThinkingLevel::Off),
                (thinking, effort),
                "{model}"
            );
        }
    }

    #[test]
    fn build_request_no_thinking_for_haiku() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-haiku-4-5".to_string(),
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert!(json.get("thinking").is_none() || json["thinking"].is_null());
    }

    #[test]
    fn build_request_thinking_off_suppresses_thinking() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts {
            model: "claude-opus-4-8".to_string(),
            thinking: ThinkingLevel::Off,
            ..CompleteOpts::default()
        };
        let json = serde_json::to_value(build_request(&ctx, &opts)).unwrap();
        assert!(json.get("thinking").is_none() || json["thinking"].is_null());
    }

    #[test]
    fn build_request_cache_control_on_prefix_boundary() {
        let ctx = Context {
            messages: vec![Message::user("system context"), Message::user("user task")],
            system: None,
            tools: vec![],
            stable_prefix_len: 1, // first message is stable
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        let first_block = &json["messages"][0]["content"][0];
        assert_eq!(first_block["cache_control"]["type"], "ephemeral");
        // Second message (volatile) must not have cache_control
        let second_block = &json["messages"][1]["content"][0];
        assert!(
            second_block.get("cache_control").is_none() || second_block["cache_control"].is_null()
        );
    }

    #[test]
    fn provider_state_only_message_is_dropped() {
        let ctx = Context {
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ProviderState {
                    provider: "openai".into(),
                    data: json!({"type":"reasoning","encrypted_content":"opaque"}),
                }],
            }],
            system: None,
            tools: vec![],
            stable_prefix_len: 1,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        assert!(json["messages"].as_array().unwrap().is_empty());
    }

    #[test]
    fn skipped_provider_state_does_not_steal_cache_boundary() {
        let ctx = Context {
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text("visible".into()),
                    ContentBlock::ProviderState {
                        provider: "openai".into(),
                        data: json!({"type":"reasoning","encrypted_content":"opaque"}),
                    },
                ],
            }],
            system: None,
            tools: vec![],
            stable_prefix_len: 1,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        let content = json["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["cache_control"]["type"], "ephemeral");
    }

    /// ADR-036 Decision 7: a one-shot session run sends the whole message list
    /// as the stable prefix, so the breakpoint is on the last message.
    #[test]
    fn build_request_marks_the_last_message_when_the_whole_list_is_stable() {
        let ctx = Context {
            messages: vec![
                Message::user("first task"),
                Message::assistant("first answer"),
                Message::user("the tests failed"),
            ],
            system: Some("stable system".into()),
            tools: vec![ToolSchema {
                name: "read_file".into(),
                description: "Read".into(),
                input_schema: json!({"type":"object"}),
            }],
            stable_prefix_len: 3,
        };
        let json =
            serde_json::to_value(&build_request_with_cache(&ctx, &CompleteOpts::default(), true).0)
                .unwrap();

        let marked: Vec<bool> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|block| block["cache_control"]["type"] == "ephemeral")
            })
            .collect();
        assert_eq!(marked, vec![false, false, true]);
        // With the tool breakpoint, the request uses 2 of the 4 breakpoints
        // that the provider allows.
        assert_eq!(json["tools"][0]["cache_control"]["type"], "ephemeral");
    }

    /// ADR-036: a resume after a failed first call sends two user messages in
    /// sequence. The Messages API combines consecutive turns of one role into
    /// a single turn, so the adapter sends both, in order, and drops nothing.
    #[test]
    fn build_request_keeps_two_user_messages_in_sequence() {
        let ctx = Context {
            messages: vec![Message::user("first task"), Message::user("try again")],
            system: Some("system".into()),
            tools: vec![],
            stable_prefix_len: 2,
        };
        let json =
            serde_json::to_value(&build_request_with_cache(&ctx, &CompleteOpts::default(), true).0)
                .unwrap();

        let messages = json["messages"].as_array().unwrap();
        let seen: Vec<(&str, &str)> = messages
            .iter()
            .map(|message| {
                (
                    message["role"].as_str().unwrap(),
                    message["content"][0]["text"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(seen, vec![("user", "first task"), ("user", "try again")]);
        // The breakpoint is on the last message only.
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        assert_eq!(
            messages[1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    /// A saved history never ends with an assistant message that has no
    /// content for the provider. This shows why: the adapter drops such a
    /// message, which would silently change the saved prefix.
    #[test]
    fn build_request_drops_an_assistant_message_with_only_provider_state() {
        let ctx = Context {
            messages: vec![
                Message::user("first task"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ProviderState {
                        provider: "other".into(),
                        data: json!({"k": "v"}),
                    }],
                },
                Message::user("try again"),
            ],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        let roles: Vec<&str> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["user", "user"]);
    }

    #[test]
    fn build_request_no_cache_control_when_stable_prefix_len_zero() {
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        let block = &json["messages"][0]["content"][0];
        assert!(block.get("cache_control").is_none() || block["cache_control"].is_null());
    }

    #[test]
    fn build_request_tools_serialized() {
        let ctx = Context {
            messages: vec![Message::user("go")],
            system: None,
            tools: vec![ToolSchema {
                name: "read_file".to_string(),
                description: "Read a file".to_string(),
                input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            stable_prefix_len: 0,
        };
        let json = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        assert_eq!(json["tools"][0]["name"], "read_file");
        assert_eq!(json["tools"][0]["description"], "Read a file");
    }

    #[test]
    fn build_request_caches_the_stable_tool_definition_prefix() {
        let ctx = Context {
            messages: vec![Message::user("go")],
            system: Some("stable system".into()),
            tools: vec![
                ToolSchema {
                    name: "read_file".into(),
                    description: "Read".into(),
                    input_schema: json!({"type":"object"}),
                },
                ToolSchema {
                    name: "write_file".into(),
                    description: "Write".into(),
                    input_schema: json!({"type":"object"}),
                },
            ],
            stable_prefix_len: 0,
        };

        let default_json =
            serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();
        assert!(default_json["tools"][0].get("cache_control").is_none());
        assert!(default_json["tools"][1].get("cache_control").is_none());

        let cached_json =
            serde_json::to_value(&build_request_with_cache(&ctx, &CompleteOpts::default(), true).0)
                .unwrap();
        assert!(cached_json["tools"][0].get("cache_control").is_none());
        assert_eq!(
            cached_json["tools"][1]["cache_control"]["type"],
            "ephemeral"
        );
    }

    // --- from_env ---

    #[test]
    fn from_env_errors_when_key_not_set() {
        // Unset the env var in a temp scope — use a unique name to avoid test interference
        std::env::remove_var("ANTHROPIC_API_KEY");
        let result = AnthropicProvider::from_env();
        // Only assert error if key is genuinely absent (CI may have it set)
        if std::env::var("ANTHROPIC_API_KEY").is_err() {
            assert!(result.is_err());
            assert!(result.unwrap_err().contains("ANTHROPIC_API_KEY"));
        }
    }

    // --- complete() error paths ---

    #[tokio::test]
    async fn complete_returns_error_on_api_401() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        // Start a local server that returns 401 then close
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let resp = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 27\r\nconnection: close\r\n\r\n{\"error\":{\"type\":\"auth_error\"}}";
                stream.write_all(resp).await.ok();
            }
        });

        let provider =
            AnthropicProvider::new("bad-key").with_base_url(format!("http://127.0.0.1:{port}"));
        let ctx = Context {
            messages: vec![Message::user("hello")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let resp = provider.complete(&ctx, &CompleteOpts::default()).await;
        assert_eq!(resp.stop_reason, StopReason::Error);
        assert!(resp.error_message.is_some());
        assert!(resp.content.is_empty());
    }

    // --- response block parsing ---

    #[test]
    fn response_block_text_parses() {
        let block: AnthropicResponseBlock = serde_json::from_value(json!({
            "type": "text",
            "text": "hello world"
        }))
        .unwrap();
        assert!(
            matches!(&block.into_contents()[..], [ContentBlock::Text(t)] if t == "hello world")
        );
    }

    #[test]
    fn response_thinking_is_sent_back_until_the_conversation_changes() {
        let blocks: Vec<AnthropicResponseBlock> = serde_json::from_value(json!([
            {"type": "thinking", "thinking": "reasoning...", "signature": "signed-thinking"},
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "text", "text": "answer"},
        ]))
        .unwrap();
        let mut content: Vec<_> = blocks
            .into_iter()
            .flat_map(AnthropicResponseBlock::into_contents)
            .collect();
        let mut ctx = Context {
            messages: vec![Message::user("question")],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let opts = CompleteOpts::default();
        build_request_with_cache(&ctx, &opts, false)
            .1
            .bind(&mut content);
        ctx.messages.push(Message {
            role: Role::Assistant,
            content,
        });
        let sent = |ctx: &Context| {
            serde_json::to_value(build_request(ctx, &opts)).unwrap()["messages"][1].clone()
        };
        assert_eq!(
            sent(&ctx)["content"],
            json!([
                {"type": "thinking", "thinking": "reasoning...", "signature": "signed-thinking"},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "text": "answer"},
            ])
        );
        ctx.messages[0] = Message::user("shorter");
        assert_eq!(
            sent(&ctx)["content"],
            json!([{"type": "text", "text": "answer"}])
        );
    }

    #[test]
    fn response_block_tool_use_parses() {
        let block: AnthropicResponseBlock = serde_json::from_value(json!({
            "type": "tool_use",
            "id": "toolu_01",
            "name": "read_file",
            "input": {"path": "foo.txt"}
        }))
        .unwrap();
        assert!(
            matches!(&block.into_contents()[..], [ContentBlock::ToolCall { name, .. }] if name == "read_file")
        );
    }

    #[test]
    fn response_block_unknown_type_returns_none() {
        let block: AnthropicResponseBlock = serde_json::from_value(json!({
            "type": "future_block",
            "data": "opaque"
        }))
        .unwrap();
        assert!(block.into_contents().is_empty());
    }

    // --- StreamState (vikunja #957) ---

    #[test]
    fn stream_text_deltas_accumulate_and_emit() {
        let mut state = StreamState::default();
        state
            .on_data(&json!({"type": "message_start", "message": {"usage": {"input_tokens": 10}}}));
        state.on_data(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
        let e1 = state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hel"}}));
        let e2 = state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "lo"}}));
        assert_eq!(e1, vec![StreamEvent::TextDelta("hel".to_string())]);
        assert_eq!(e2, vec![StreamEvent::TextDelta("lo".to_string())]);
        state.on_data(&json!({"type": "content_block_stop", "index": 0}));
        state.on_data(&json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}));
        let resp = state.finish();
        assert!(matches!(&resp.content[0], ContentBlock::Text(t) if t == "hello"));
        assert_eq!(resp.stop_reason, StopReason::EndTurn);
        assert_eq!(resp.usage.input, 10);
        assert_eq!(resp.usage.output, 5);
    }

    /// vikunja #1870: `message_start` carries a placeholder output count. A
    /// stream that ends before `message_delta` never reported the real one.
    #[test]
    fn a_stream_that_ends_early_has_no_output_count() {
        let start = json!({"type": "message_start", "message": {"usage": {
            "input_tokens": 10, "output_tokens": 1,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}}});
        let mut cut = StreamState::default();
        cut.on_data(&start);
        let usage = cut.finish().usage;
        assert_eq!(usage.reported_output_tokens(), None);
        assert_eq!(usage.reported_input_tokens(), Some(10));

        let mut whole = StreamState::default();
        whole.on_data(&start);
        whole.on_data(&json!({"type": "message_delta",
            "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 42}}));
        assert_eq!(whole.finish().usage.reported_output_tokens(), Some(42));
    }

    /// The usage of a stream with these two usage objects. `None` leaves out
    /// `message_delta`, as in a stream that broke off.
    fn streamed_usage(start: Value, delta: Option<Value>) -> Usage {
        let mut state = StreamState::default();
        state.on_data(&json!({"type": "message_start", "message": {"usage": start}}));
        if let Some(delta) = delta {
            state.on_data(&json!({"type": "message_delta",
                "delta": {"stop_reason": "end_turn"}, "usage": delta}));
        }
        state.finish().usage
    }

    /// Input, cache reads, cache writes, output, and reasoning, as reported.
    fn reported(usage: &Usage) -> [Option<u64>; 5] {
        [
            usage.reported_input_tokens(),
            usage.reported_cache_read(),
            usage.reported_cache_write(),
            usage.reported_output_tokens(),
            usage.reasoning_output,
        ]
    }

    /// vikunja #2078: CheaperInference sends zeros first and the real counts
    /// at the end. Both replies were recorded from its API.
    #[test]
    fn stream_counts_come_from_message_delta() {
        let start = json!({"input_tokens": 0, "output_tokens": 0});
        let write = json!({"input_tokens": 26, "output_tokens": 3,
            "cache_creation_input_tokens": 7152,
            "cache_creation": {"ephemeral_5m_input_tokens": 7152, "ephemeral_1h_input_tokens": 0},
            "output_tokens_details": {"thinking_tokens": 0}, "speed": "standard"});
        assert_eq!(
            reported(&streamed_usage(start.clone(), Some(write))),
            [Some(26), Some(0), Some(7152), Some(3), Some(0)],
            "a reply that wrote the cache and lists no read had none"
        );
        let read = json!({"input_tokens": 26, "output_tokens": 19,
            "cache_read_input_tokens": 7152,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0},
            "output_tokens_details": {"thinking_tokens": 16}, "speed": "standard"});
        assert_eq!(
            reported(&streamed_usage(start, Some(read))),
            [Some(26), Some(7152), Some(0), Some(19), Some(16)],
            "both cache_creation parts are 0, so nothing was written"
        );
    }

    /// vikunja #2078: a prompt is never empty, so a prompt of 0 tokens is a
    /// placeholder. It is not a count, and it does not replace one.
    #[test]
    fn a_placeholder_is_not_a_prompt_count() {
        let zeros = json!({"input_tokens": 0, "output_tokens": 0,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0});
        assert_eq!(reported(&streamed_usage(zeros.clone(), None)), [None; 5]);
        assert_eq!(
            reported(&streamed_usage(
                zeros.clone(),
                Some(json!({"output_tokens": 5}))
            )),
            [None, None, None, Some(5), None]
        );
        let real = json!({"input_tokens": 0, "output_tokens": 1,
            "cache_read_input_tokens": 900, "cache_creation_input_tokens": 0});
        for delta in [json!({"output_tokens": 0}), zeros] {
            assert_eq!(
                reported(&streamed_usage(real.clone(), Some(delta))),
                [Some(0), Some(900), Some(0), Some(0), None],
                "an input count of 0 is real when the cache held the prompt"
            );
        }
    }

    /// vikunja #2078: a count in `message_delta` replaces the earlier one, and
    /// a count that it leaves out keeps it.
    #[test]
    fn message_delta_replaces_only_the_counts_it_has() {
        let start = json!({"input_tokens": 10, "output_tokens": 1,
            "cache_read_input_tokens": 20, "cache_creation_input_tokens": 30});
        let delta =
            json!({"input_tokens": 11, "cache_read_input_tokens": null, "output_tokens": 5});
        assert_eq!(
            reported(&streamed_usage(start, Some(delta))),
            [Some(11), Some(20), Some(30), Some(5), None]
        );
    }

    #[test]
    fn stream_thinking_deltas_emit_and_accumulate() {
        let mut state = StreamState::default();
        state.on_data(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}));
        let ev = state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "reasoning..."}}));
        assert_eq!(
            ev,
            vec![StreamEvent::ThinkingDelta("reasoning...".to_string())]
        );
        state.on_data(
            &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {}}),
        );
        let resp = state.finish();
        assert!(matches!(&resp.content[0], ContentBlock::Thinking(t) if t == "reasoning..."));
    }

    #[test]
    fn stream_preserves_thinking_signature_for_tool_loop_replay() {
        let mut state = StreamState::default();
        state.on_data(&json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "thinking", "thinking": ""}
        }));
        state.on_data(&json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "reasoning..."}
        }));
        state.on_data(&json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "signature_delta", "signature": "signed-thinking"}
        }));
        state.on_data(&json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}
        }));
        state.on_data(&json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": "{}"}
        }));
        state.on_data(
            &json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {}}),
        );

        let mut response = state.finish();
        let first = Context {
            messages: vec![],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        build_request_with_cache(&first, &CompleteOpts::default(), false)
            .1
            .bind(&mut response.content);
        let ctx = Context {
            messages: vec![
                Message {
                    role: Role::Assistant,
                    content: response.content,
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "toolu_1".into(),
                        content: "{}".into(),
                        is_error: false,
                    }],
                },
            ],
            system: None,
            tools: vec![],
            stable_prefix_len: 0,
        };
        let request = serde_json::to_value(build_request(&ctx, &CompleteOpts::default())).unwrap();

        assert_eq!(
            request["messages"][0]["content"][0]["signature"],
            "signed-thinking"
        );
    }

    #[test]
    fn stream_tool_use_input_json_accumulates_silently() {
        let mut state = StreamState::default();
        state.on_data(&json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}
        }));
        let ev1 = state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}));
        let ev2 = state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "\"a.txt\"}"}}));
        assert!(
            ev1.is_empty(),
            "tool input deltas must not be emitted as stream events"
        );
        assert!(ev2.is_empty());
        state.on_data(
            &json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {}}),
        );
        let resp = state.finish();
        assert!(matches!(
            &resp.content[0],
            ContentBlock::ToolCall { id, name, input } if id == "toolu_1" && name == "read_file" && input["path"] == "a.txt"
        ));
        assert_eq!(resp.stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn stream_multiple_blocks_by_index() {
        let mut state = StreamState::default();
        state.on_data(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
        state.on_data(&json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "checking"}}));
        state.on_data(&json!({"type": "content_block_stop", "index": 0}));
        state.on_data(&json!({
            "type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": "t1", "name": "exec", "input": {}}
        }));
        state.on_data(&json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{}"}}));
        state.on_data(
            &json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {}}),
        );
        let resp = state.finish();
        assert_eq!(resp.content.len(), 2);
        assert!(matches!(&resp.content[0], ContentBlock::Text(t) if t == "checking"));
        assert!(matches!(&resp.content[1], ContentBlock::ToolCall { name, .. } if name == "exec"));
    }

    #[test]
    fn stream_empty_text_block_omitted_from_content() {
        let mut state = StreamState::default();
        state.on_data(&json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
        state.on_data(
            &json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {}}),
        );
        let resp = state.finish();
        assert!(
            resp.content.is_empty(),
            "an empty text block should not appear in content"
        );
    }
}
