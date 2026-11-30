//! Metadata-only context composition measurement for agent generations.

use std::collections::HashSet;

use crate::providers::{ContentBlock, Context, Role};

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct ContextComposition {
    pub messages: usize,
    pub tools_exposed: usize,
    pub stable_prefix_len: usize,
    pub system_bytes: usize,
    pub tool_name_bytes: usize,
    pub tool_description_bytes: usize,
    pub tool_schema_bytes: usize,
    /// Subset of tool bytes, not an additional payload category.
    pub mcp_tool_bytes: usize,
    pub user_text_bytes: usize,
    /// Subset of user text with the existing synthetic compaction marker.
    pub summary_bytes: usize,
    pub assistant_text_bytes: usize,
    pub thinking_bytes: usize,
    pub provider_state_bytes: usize,
    pub tool_call_argument_bytes: usize,
    pub execute_script_calls: usize,
    pub execute_script_argument_bytes: usize,
    pub execute_script_max_argument_bytes: usize,
    pub execute_script_result_errors: usize,
    pub tool_result_ok_bytes: usize,
    pub tool_result_error_bytes: usize,
    /// Base64-encoded payload bytes, matching what the provider request carries.
    pub image_bytes: usize,
    pub image_count: usize,
    /// Sum of neutral content categories only; excludes provider wire framing.
    pub payload_bytes: usize,
    /// Coarse `ceil(payload_bytes / 4)` estimate, not tokenizer occupancy.
    pub payload_tokens_est: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemSections {
    pub instructions: usize,
    pub skills: usize,
}

/// Fixed-size, content-free rows from the actual provider-neutral request (#1568).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextBreakdown {
    pub measured: bool,
    pub raw_bytes: [u64; 13],
    tokens: [u64; 13],
    unattributed: u64,
}

impl ContextBreakdown {
    const LABELS: [&'static str; 13] = [
        "System prompt",
        "Instructions",
        "Skill catalog",
        "Local tools",
        "MCP tools",
        "User messages",
        "Assistant messages",
        "Thinking",
        "Provider state",
        "Tool arguments",
        "Tool results",
        "Images",
        "Compaction summary",
    ];

    /// Category rows, optional unattributed row and up to six budget/header rows.
    pub(crate) const MAX_PANEL_ROWS: u16 = Self::LABELS.len() as u16 + 7;

    pub fn from_request(
        c: &ContextComposition,
        prompt_tokens: Option<u64>,
        parts: SystemSections,
    ) -> Self {
        let tools = c.tool_name_bytes + c.tool_description_bytes + c.tool_schema_bytes;
        // If provenance is stale, attribute the whole system string to base text.
        let parts = if parts
            .instructions
            .checked_add(parts.skills)
            .is_some_and(|n| n <= c.system_bytes)
        {
            parts
        } else {
            SystemSections::default()
        };
        let remote = c.mcp_tool_bytes.min(tools);
        let summary = c.summary_bytes.min(c.user_text_bytes);
        let raw_bytes = [
            c.system_bytes - parts.instructions - parts.skills,
            parts.instructions,
            parts.skills,
            tools - remote,
            remote,
            c.user_text_bytes - summary,
            c.assistant_text_bytes,
            c.thinking_bytes,
            c.provider_state_bytes,
            c.tool_call_argument_bytes,
            c.tool_result_ok_bytes + c.tool_result_error_bytes,
            c.image_bytes,
            summary,
        ]
        .map(|n| n as u64);
        let measured = prompt_tokens.is_some();
        let target = prompt_tokens.unwrap_or(c.payload_tokens_est);
        let total_weight = raw_bytes.iter().copied().map(u128::from).sum::<u128>();
        let mut tokens = [0; 13];
        let mut cumulative = 0u128;
        let mut previous = 0;
        for (slot, weight) in tokens.iter_mut().zip(raw_bytes) {
            cumulative += u128::from(weight);
            // Round cumulative boundaries, not individual rows: no lost remainder.
            let boundary = (cumulative * u128::from(target))
                .checked_div(total_weight)
                .unwrap_or(0) as u64;
            *slot = boundary - previous;
            previous = boundary;
        }
        Self {
            measured,
            tokens,
            raw_bytes,
            unattributed: target - previous,
        }
    }
    pub fn total(&self) -> u64 {
        self.tokens
            .iter()
            .copied()
            .fold(self.unattributed, u64::saturating_add)
    }
    pub fn rows(&self) -> impl Iterator<Item = (&'static str, u64)> + '_ {
        Self::LABELS
            .into_iter()
            .zip(self.tokens)
            .chain((self.unattributed != 0).then_some(("Unattributed", self.unattributed)))
    }
}

impl ContextComposition {
    fn finish(mut self) -> Self {
        self.payload_bytes = [
            self.system_bytes,
            self.tool_name_bytes,
            self.tool_description_bytes,
            self.tool_schema_bytes,
            self.user_text_bytes,
            self.assistant_text_bytes,
            self.thinking_bytes,
            self.provider_state_bytes,
            self.tool_call_argument_bytes,
            self.tool_result_ok_bytes,
            self.tool_result_error_bytes,
            self.image_bytes,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add);
        self.payload_tokens_est = crate::analytics::estimate_tokens(self.payload_bytes);
        self
    }
}

pub fn measure_context(context: &Context) -> ContextComposition {
    measure_parts(
        context.system.as_deref(),
        &context.messages,
        &context.tools,
        context.stable_prefix_len,
    )
}

pub(crate) fn measure_parts(
    system: Option<&str>,
    messages: &[crate::providers::Message],
    tools: &[crate::providers::ToolSchema],
    stable_prefix_len: usize,
) -> ContextComposition {
    let mut composition = ContextComposition {
        messages: messages.len(),
        tools_exposed: tools.len(),
        stable_prefix_len,
        system_bytes: system.map_or(0, str::len),
        ..Default::default()
    };
    let mut execute_script_ids = HashSet::new();

    for tool in tools {
        let schema_bytes = serde_json::to_vec(&tool.input_schema).map_or(0, |v| v.len());
        if tool.name.starts_with(crate::mcp_bridge::REMOTE_TOOL_PREFIX) {
            composition.mcp_tool_bytes += tool.name.len() + tool.description.len() + schema_bytes;
        }
        composition.tool_name_bytes = composition.tool_name_bytes.saturating_add(tool.name.len());
        composition.tool_description_bytes = composition
            .tool_description_bytes
            .saturating_add(tool.description.len());
        composition.tool_schema_bytes = composition.tool_schema_bytes.saturating_add(schema_bytes);
    }

    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::Text(text) => match message.role {
                    Role::User => {
                        if crate::compaction::is_summary_text(text) {
                            composition.summary_bytes += text.len();
                        }
                        composition.user_text_bytes =
                            composition.user_text_bytes.saturating_add(text.len());
                    }
                    Role::Assistant => {
                        composition.assistant_text_bytes =
                            composition.assistant_text_bytes.saturating_add(text.len());
                    }
                },
                ContentBlock::Image { data, .. } => {
                    composition.image_bytes = composition.image_bytes.saturating_add(data.len());
                    composition.image_count = composition.image_count.saturating_add(1);
                }
                ContentBlock::Thinking(text) => {
                    composition.thinking_bytes =
                        composition.thinking_bytes.saturating_add(text.len());
                }
                ContentBlock::ProviderState { data, .. } => {
                    composition.provider_state_bytes =
                        composition.provider_state_bytes.saturating_add(
                            serde_json::to_vec(data)
                                .map(|serialized| serialized.len())
                                .unwrap_or(0),
                        );
                }
                ContentBlock::ToolCall { id, name, input } => {
                    let argument_bytes = serde_json::to_vec(input)
                        .map(|serialized| serialized.len())
                        .unwrap_or(0);
                    composition.tool_call_argument_bytes = composition
                        .tool_call_argument_bytes
                        .saturating_add(argument_bytes);
                    if name == "execute_script" {
                        execute_script_ids.insert(id.as_str());
                        composition.execute_script_calls =
                            composition.execute_script_calls.saturating_add(1);
                        composition.execute_script_argument_bytes = composition
                            .execute_script_argument_bytes
                            .saturating_add(argument_bytes);
                        composition.execute_script_max_argument_bytes = composition
                            .execute_script_max_argument_bytes
                            .max(argument_bytes);
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let target = if *is_error {
                        &mut composition.tool_result_error_bytes
                    } else {
                        &mut composition.tool_result_ok_bytes
                    };
                    *target = target.saturating_add(content.len());
                    if *is_error && execute_script_ids.contains(tool_use_id.as_str()) {
                        composition.execute_script_result_errors =
                            composition.execute_script_result_errors.saturating_add(1);
                    }
                }
            }
        }
    }

    composition.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{ContentBlock, Context, Message, Role, ToolSchema};
    use serde_json::json;

    #[test]
    fn breakdown_separates_sections_offered_remote_tools_and_summary_bytes() {
        let summary = crate::compaction::summary_message("older turns");
        let c = measure_parts(
            Some("base\n\nrules\n\nskills"),
            &[summary],
            &[ToolSchema {
                name: "mcp__x__y".into(),
                description: String::new(),
                input_schema: json!({}),
            }],
            0,
        );
        let b = ContextBreakdown::from_request(
            &c,
            Some(97),
            SystemSections {
                instructions: 7,
                skills: 8,
            },
        );
        let stale = SystemSections {
            instructions: usize::MAX,
            skills: usize::MAX,
        };
        let exact_zero = ContextBreakdown::from_request(&c, Some(0), stale);
        assert!(exact_zero.measured);
        assert_eq!(exact_zero.total(), 0);
        assert_eq!(exact_zero.raw_bytes[..3], [c.system_bytes as u64, 0, 0]);
        assert_eq!(b.raw_bytes[..6], [4, 7, 8, 0, 11, 0]);
        assert_eq!(
            b.raw_bytes[12],
            "[Summary of earlier conversation: older turns]".len() as u64
        );
        assert_eq!(b.rows().map(|(_, n)| n).sum::<u64>(), 97);
        let empty = ContextBreakdown::from_request(
            &ContextComposition::default(),
            Some(5),
            Default::default(),
        );
        assert!(empty.rows().any(|row| row == ("Unattributed", 5)));
    }

    #[test]
    fn composition_counts_each_neutral_context_category_without_content() {
        let context = Context {
            system: Some("SYSTEM_SECRET".into()),
            tools: vec![ToolSchema {
                name: "TOOL_NAME_SECRET".into(),
                description: "TOOL_DESCRIPTION_SECRET".into(),
                input_schema: json!({"type":"object"}),
            }],
            stable_prefix_len: 1,
            messages: vec![
                Message::user("USER_SECRET"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::Text("ASSISTANT_SECRET".into()),
                        ContentBlock::Thinking("THINKING_SECRET".into()),
                        ContentBlock::ProviderState {
                            provider: "provider".into(),
                            data: json!({"opaque":"PROVIDER_SECRET"}),
                        },
                        ContentBlock::ToolCall {
                            id: "call".into(),
                            name: "read_file".into(),
                            input: json!({"path":"ARG_SECRET"}),
                        },
                    ],
                },
                Message {
                    role: Role::User,
                    content: vec![
                        ContentBlock::ToolResult {
                            tool_use_id: "call".into(),
                            content: "RESULT_OK_SECRET".into(),
                            is_error: false,
                        },
                        ContentBlock::ToolResult {
                            tool_use_id: "failed".into(),
                            content: "RESULT_ERROR_SECRET".into(),
                            is_error: true,
                        },
                        ContentBlock::Image {
                            data: "IMAGE_SECRET".into(),
                            media_type: "image/png".into(),
                            uri: Some("file:///PATH_SECRET".into()),
                        },
                    ],
                },
            ],
        };

        let composition = measure_context(&context);

        assert_eq!(composition.messages, 3);
        assert_eq!(composition.tools_exposed, 1);
        assert_eq!(composition.stable_prefix_len, 1);
        assert_eq!(composition.system_bytes, "SYSTEM_SECRET".len());
        assert_eq!(composition.tool_name_bytes, "TOOL_NAME_SECRET".len());
        assert_eq!(
            composition.tool_description_bytes,
            "TOOL_DESCRIPTION_SECRET".len()
        );
        assert_eq!(composition.tool_schema_bytes, 17);
        assert_eq!(composition.user_text_bytes, "USER_SECRET".len());
        assert_eq!(composition.assistant_text_bytes, "ASSISTANT_SECRET".len());
        assert_eq!(composition.thinking_bytes, "THINKING_SECRET".len());
        assert_eq!(composition.provider_state_bytes, 28);
        assert_eq!(composition.tool_call_argument_bytes, 21);
        assert_eq!(composition.tool_result_ok_bytes, "RESULT_OK_SECRET".len());
        assert_eq!(
            composition.tool_result_error_bytes,
            "RESULT_ERROR_SECRET".len()
        );
        assert_eq!(composition.image_bytes, "IMAGE_SECRET".len());
        assert_eq!(composition.image_count, 1);

        let rendered = serde_json::to_string(&composition).unwrap();
        for secret in [
            "SYSTEM_SECRET",
            "TOOL_NAME_SECRET",
            "TOOL_DESCRIPTION_SECRET",
            "USER_SECRET",
            "ASSISTANT_SECRET",
            "THINKING_SECRET",
            "PROVIDER_SECRET",
            "ARG_SECRET",
            "RESULT_OK_SECRET",
            "RESULT_ERROR_SECRET",
            "IMAGE_SECRET",
            "file:///PATH_SECRET",
        ] {
            assert!(!rendered.contains(secret));
        }
    }

    #[test]
    fn composition_reports_execute_script_adoption_without_script_content() {
        let input = json!({"script":"SCRIPT_SECRET"});
        let argument_bytes = serde_json::to_vec(&input).unwrap().len();
        let context = Context {
            messages: vec![
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolCall {
                        id: "script-call".into(),
                        name: "execute_script".into(),
                        input,
                    }],
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "script-call".into(),
                        content: "failed".into(),
                        is_error: true,
                    }],
                },
            ],
            system: None,
            tools: Vec::new(),
            stable_prefix_len: 0,
        };

        let composition = measure_context(&context);

        assert_eq!(composition.execute_script_calls, 1);
        assert_eq!(composition.execute_script_argument_bytes, argument_bytes);
        assert_eq!(
            composition.execute_script_max_argument_bytes,
            argument_bytes
        );
        assert_eq!(composition.execute_script_result_errors, 1);
        assert!(!serde_json::to_string(&composition)
            .unwrap()
            .contains("SCRIPT_SECRET"));
    }
}
