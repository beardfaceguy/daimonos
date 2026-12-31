//! Claude's signed thinking and the conversation it belongs to (vikunja #2079).
//!
//! Newer Claude models accept a signed thinking block only after the same system
//! prompt, tools, earlier messages, and earlier thinking that they produced it
//! after. If any of these changed, the request fails with status 400. Daimonos
//! does change them: it shortens old tool calls and results, compacts, and adds
//! notices to the system prompt for one request.
//!
//! An adapter therefore stores a digest of what a request sent with each signed
//! block of the reply, and sends the block again only after the same content.

use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{ContentBlock, Context, Message, Role};

/// The field of a signed block's provider state that holds the digest.
const PREFIX: &str = "prefix";

/// Digest of everything that a request sends before some point.
///
/// Signed thinking is a [`ContentBlock::ProviderState`] of `provider` whose data
/// is an object.
pub(super) struct SentPrefix {
    provider: &'static str,
    digest: Sha256,
}

impl SentPrefix {
    /// The messages to send, without the signed thinking that is no longer
    /// valid, and the digest of the whole request.
    pub(super) fn of_request(provider: &'static str, ctx: &Context) -> (Vec<Message>, Self) {
        let mut prefix = SentPrefix {
            provider,
            digest: Sha256::new(),
        };
        prefix.add(&ctx.system);
        for tool in &ctx.tools {
            prefix.add(&(&tool.name, &tool.description, &tool.input_schema));
        }
        let messages = ctx
            .messages
            .iter()
            .map(|message| {
                prefix.add(&message.role);
                Message {
                    role: message.role.clone(),
                    content: message
                        .content
                        .iter()
                        .filter(|block| prefix.keep(block))
                        .cloned()
                        .collect(),
                }
            })
            .collect();
        (messages, prefix)
    }

    /// Store with each signed block of the reply what it was produced after.
    pub(super) fn bind(mut self, reply: &mut [ContentBlock]) {
        self.add(&Role::Assistant);
        for block in reply {
            match block {
                ContentBlock::ProviderState { provider, data }
                    if provider == self.provider && data.is_object() =>
                {
                    data[PREFIX] = json!(self.current());
                    self.add(data);
                }
                block => {
                    self.keep(block);
                }
            }
        }
    }

    /// Whether to send `block`. Adds it to the digest if so.
    fn keep(&mut self, block: &ContentBlock) -> bool {
        match block {
            ContentBlock::ProviderState { provider, data }
                if provider == self.provider && data.is_object() =>
            {
                let valid = data[PREFIX] == self.current();
                if valid {
                    self.add(data);
                }
                valid
            }
            // Never sent, or not part of what the API compares.
            ContentBlock::Thinking(_) | ContentBlock::ProviderState { .. } => true,
            block => {
                self.add(block);
                true
            }
        }
    }

    fn current(&self) -> String {
        hex::encode(self.digest.clone().finalize())
    }

    fn add(&mut self, part: &impl Serialize) {
        // These types always serialize. A failure would only drop thinking.
        let part = serde_json::to_vec(part).unwrap_or_default();
        self.digest.update((part.len() as u64).to_le_bytes());
        self.digest.update(part);
    }
}

/// The version in a Claude model name: `(5, 6)` for `claude-opus-5-6` and for
/// `anthropic/claude-sonnet-5.6`, `(4, 0)` for `claude-opus-4-20250514`.
pub(super) fn claude_version(model: &str) -> Option<(u32, u32)> {
    let mut parts = model
        .split_once("claude-")?
        .1
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|part| part.parse::<u32>().ok());
    let major = parts.find_map(|part| part)?;
    // A larger number is a release date.
    let minor = parts.next().flatten().filter(|minor| *minor < 100);
    Some((major, minor.unwrap_or(0)))
}

/// Claude 4.7 and later reject each temperature except the default.
pub(super) fn accepts_temperature(model: &str) -> bool {
    match claude_version(model) {
        Some(version) => version < (4, 7),
        None => !model.contains("claude-"),
    }
}

/// These Claude models reject a request that turns thinking off.
pub(super) fn always_thinks(model: &str) -> bool {
    model.contains("claude-fable")
        || model.contains("claude-mythos")
        || (claude_version(model) >= Some((5, 5)) && !model.contains("haiku"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_of_a_claude_model() {
        for (model, version) in [
            ("claude-opus-5-6", Some((5, 6))),
            ("anthropic/claude-sonnet-5.6", Some((5, 6))),
            ("claude-opus-5", Some((5, 0))),
            ("claude-opus-4-20250514", Some((4, 0))),
            ("claude-haiku-4-5-20251001", Some((4, 5))),
            ("claude-3-5-sonnet-20241022", Some((3, 5))),
            ("claude-mythos-preview", None),
            ("openai/gpt-5.6", None),
        ] {
            assert_eq!(claude_version(model), version, "{model}");
        }
    }

    #[test]
    fn knows_which_models_reject_the_summary_settings() {
        for (model, temperature, thinks) in [
            ("claude-opus-4-6", true, false),
            ("claude-sonnet-4.5", true, false),
            ("claude-opus-4-8", false, false),
            ("claude-opus-5", false, false),
            ("claude-haiku-5-5", false, false),
            ("claude-opus-5-5", false, true),
            ("anthropic/claude-sonnet-5.6", false, true),
            ("claude-fable-5", false, true),
            ("claude-mythos-preview", false, true),
            ("openai/gpt-5.6", true, false),
            ("test/model", true, false),
        ] {
            assert_eq!(accepts_temperature(model), temperature, "{model}");
            assert_eq!(always_thinks(model), thinks, "{model}");
        }
    }

    fn signed(name: &str) -> ContentBlock {
        ContentBlock::ProviderState {
            provider: "p".into(),
            data: json!({"signature": name}),
        }
    }

    fn names(messages: &[Message]) -> Vec<String> {
        let blocks = messages.iter().flat_map(|message| &message.content);
        blocks
            .filter_map(|block| match block {
                ContentBlock::ProviderState { data, .. } => data["signature"].as_str(),
                _ => None,
            })
            .map(str::to_owned)
            .collect()
    }

    /// Send the conversation, add a reply with one signed block, and return the
    /// signed blocks that were sent.
    fn exchange(ctx: &mut Context, name: &str) -> Vec<String> {
        let (sent, prefix) = SentPrefix::of_request("p", ctx);
        let mut content = vec![signed(name), ContentBlock::Text(format!("reply {name}"))];
        prefix.bind(&mut content);
        // A saved session goes through JSON.
        let reply = serde_json::to_string(&Message {
            role: Role::Assistant,
            content,
        });
        ctx.messages
            .push(serde_json::from_str(&reply.unwrap()).unwrap());
        ctx.messages.push(Message::user(format!("after {name}")));
        names(&sent)
    }

    fn conversation() -> Context {
        Context {
            messages: vec![Message::user("start")],
            system: Some("system".into()),
            tools: vec![],
            stable_prefix_len: 0,
        }
    }

    #[test]
    fn a_changed_message_drops_only_the_thinking_after_it() {
        let mut ctx = conversation();
        for name in ["a", "b", "c"] {
            exchange(&mut ctx, name);
        }
        assert_eq!(names(&SentPrefix::of_request("p", &ctx).0), ["a", "b", "c"]);

        ctx.messages[2] = Message::user("shortened");
        assert_eq!(exchange(&mut ctx, "d"), ["a"]);
        assert_eq!(exchange(&mut ctx, "e"), ["a", "d"]);
    }

    #[test]
    fn compaction_drops_the_thinking_of_the_kept_turns() {
        let mut ctx = conversation();
        for name in ["a", "b", "c"] {
            exchange(&mut ctx, name);
        }
        ctx.messages.splice(..4, [Message::user("summary")]);
        assert!(exchange(&mut ctx, "d").is_empty());
        assert_eq!(exchange(&mut ctx, "e"), ["d"]);
    }

    #[test]
    fn a_notice_in_the_system_prompt_costs_only_its_own_thinking() {
        let mut ctx = conversation();
        exchange(&mut ctx, "a");
        ctx.system = Some("system\n\nnotice".into());
        assert!(exchange(&mut ctx, "b").is_empty());
        ctx.system = Some("system".into());
        assert_eq!(exchange(&mut ctx, "c"), ["a"]);
        assert_eq!(exchange(&mut ctx, "d"), ["a", "c"]);
    }

    #[test]
    fn a_changed_tool_drops_all_earlier_thinking() {
        let mut ctx = conversation();
        exchange(&mut ctx, "a");
        ctx.tools.push(crate::providers::ToolSchema {
            name: "new".into(),
            description: String::new(),
            input_schema: json!({}),
        });
        assert!(exchange(&mut ctx, "b").is_empty());
        assert_eq!(exchange(&mut ctx, "c"), ["b"]);
    }
}
