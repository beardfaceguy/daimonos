# Agent Review Log
**Protocol:** review-protocol.md v1.3
<!-- review thread_id="1809-openrouter-length" -->

<!-- event id="request" artifact path="1809-1809-openrouter-length/artifacts/round-1-review-request.diff" sha256="48df8045798697d87ae6625e59cd0c5374dae65eddebcfa819f67b6f6dfaf85b" -->
## Review Request — Round 1
**Task:** 1809 — openrouter dialect: finish_reason "length" is MaxTokens, not Error
**Protocol:** review-protocol.md v1.3 — respond using the Review Response format.

### Proposed Solution
Chat completions marks a reply cut off at the output token limit with finish_reason "length". map_finish_reason in src/providers/openrouter.rs recognised only "max_tokens", so the reply fell through to StopReason::Error: the one-shot JSON document said stop_reason "error" with error_message null, stderr said "unknown error", the process exited 1, and DAIMONOS_AGENT_AUTO_CONTINUE never applied. The fix maps "length" as well and keeps "max_tokens" for gateways that send it. The agent loop already handles MaxTokens: with auto-continue off it is terminal, and an incomplete tool call is closed and never executed. Tests: the mapping, a streamed reply, and the end-to-end one-shot test in both output modes; the two Rust tests were seen failing before the fix. The end-to-end test had missed this because its fake server sent "max_tokens". cargo test 2394 passed, pytest 1058 passed and 18 skipped, clippy and fmt clean.

### Relevant Code / Diff
diff --git a/CHANGELOG.md b/CHANGELOG.md
index 7074a50..684c919 100644
--- a/CHANGELOG.md
+++ b/CHANGELOG.md
@@ -7,6 +7,14 @@ and this project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.ht
 
 ## [Unreleased]
 
+### Fixed
+
+- With the `openrouter` provider, a reply cut off at the output token limit is
+  reported as `max_tokens` instead of `error` with "unknown error". Chat
+  completions marks such a reply with `finish_reason: "length"`, which was not
+  recognised, so `DAIMONOS_AGENT_AUTO_CONTINUE` never applied to it either
+  (vikunja #1809).
+
 ## [0.2.1] - 2026-12-15
 
 <!-- Corrected 2026-12-16: the two vikunja #1612 entries were originally
diff --git a/src/providers/openrouter.rs b/src/providers/openrouter.rs
index 3ef7fc8..6c60e99 100644
--- a/src/providers/openrouter.rs
+++ b/src/providers/openrouter.rs
@@ -803,7 +803,8 @@ pub(crate) fn map_finish_reason(reason: Option<&str>) -> StopReason {
     match reason {
         Some("stop") | Some("end_turn") => StopReason::EndTurn,
         Some("tool_calls") => StopReason::ToolUse,
-        Some("max_tokens") => StopReason::MaxTokens,
+        // `length` is the chat completions value; some gateways send `max_tokens`.
+        Some("length") | Some("max_tokens") => StopReason::MaxTokens,
         Some("content_filter") | Some("refusal") => StopReason::Refusal,
         _ => StopReason::Error,
     }
@@ -1877,6 +1878,7 @@ mod tests {
         assert_eq!(map_finish_reason(Some("stop")), StopReason::EndTurn);
         assert_eq!(map_finish_reason(Some("end_turn")), StopReason::EndTurn);
         assert_eq!(map_finish_reason(Some("tool_calls")), StopReason::ToolUse);
+        assert_eq!(map_finish_reason(Some("length")), StopReason::MaxTokens);
         assert_eq!(map_finish_reason(Some("max_tokens")), StopReason::MaxTokens);
         assert_eq!(
             map_finish_reason(Some("content_filter")),
@@ -1888,6 +1890,18 @@ mod tests {
 
     // --- StreamState (vikunja #957) ---
 
+    #[test]
+    fn stream_cut_off_at_the_token_limit_is_max_tokens() {
+        // Chat completions marks a cut-off reply with `length` (vikunja #1809).
+        let mut state = StreamState::default();
+        state
+            .on_chunk(&json!({"choices": [{"delta": {"content": "Half"}, "finish_reason": null}]}));
+        state.on_chunk(&json!({"choices": [{"delta": {}, "finish_reason": "length"}]}));
+        let response = state.finish();
+        assert_eq!(response.stop_reason, StopReason::MaxTokens);
+        assert_eq!(response.error_message, None);
+    }
+
     #[test]
     fn stream_text_deltas_accumulate_and_emit() {
         let mut state = StreamState::default();
diff --git a/tests/test_agent_oneshot_sessions.py b/tests/test_agent_oneshot_sessions.py
index e769077..295c22f 100644
--- a/tests/test_agent_oneshot_sessions.py
+++ b/tests/test_agent_oneshot_sessions.py
@@ -526,6 +526,7 @@ def finish(reason):
 def test_only_an_error_stop_reason_exits_non_zero(daimonos_binary, tmp_path, fake_provider):
     cases = [
         (finish("stop"), "end_turn", 0),
+        (finish("length"), "max_tokens", 0),
         (finish("max_tokens"), "max_tokens", 0),
         (finish("content_filter"), "refusal", 0),
         (http_error(400, "bad request from the fake provider"), "error", 1),


### Known Concerns
1. A one-shot run cut off at the limit now exits 0 instead of 1, which is what the existing test already specifies for max_tokens.

### Specific Questions for Reviewer
1. Is any other standard chat completions finish_reason still mapped to Error by mistake?

<!-- event id="response-1" reviewer.model="claude-opus-4.6" reviewer.provider="anthropic" reviewer.validation_attempts="1" -->
## Review Response — Round 1
**Position:** AGREE

### Blocking Concerns
None.

### Non-Blocking Suggestions
S1. The question asks whether any other standard chat-completions finish_reason values fall through to Error. The OpenAI spec also defines `"function_call"` (deprecated but still emitted by older model snapshots). It currently falls through to `StopReason::Error`. Consider mapping it to `StopReason::ToolUse` for robustness, though this is non-blocking since `function_call` is deprecated and unlikely to appear via OpenRouter today.

**Verdict:** APPROVE
