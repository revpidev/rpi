//! Port of `packages/ai/src/utils/openrouter-finish-reason.ts` @ pi v1.10.0
//! (`23b38e60`; first ported @ v1.7.0 `fb0fe823`, narrowed by #12407).
//!
//! OpenRouter's `native_finish_reason`: the upstream provider's own finish
//! reason, which OpenRouter sends next to the OpenAI-style `finish_reason` it
//! normalizes it into. Recorded for diagnostics, and used to catch upstream
//! failures that OpenRouter reports as an empty `stop` (v1.6.1, #11931 and
//! #12407).

use serde_json::Value;

use crate::types::{AssistantContent, AssistantMessage, StopReason};

/// Returns OpenRouter's `native_finish_reason` from a streamed chat
/// completion choice, when present.
pub fn read_open_router_native_finish_reason(choice: &Value) -> Option<String> {
    choice
        .get("native_finish_reason")
        .and_then(Value::as_str)
        .filter(|native| !native.is_empty())
        .map(str::to_owned)
}

/// Records a native finish reason that differs from `finish_reason` on a
/// message whose stop reason was already mapped from `finish_reason`:
/// `rawStopReason` becomes e.g. `stop.MALFORMED_RESPONSE` (the format of
/// openai-responses' `incomplete.max_output_tokens`), and an error message
/// gets the native reason appended. The stop reason itself is unchanged.
pub fn apply_open_router_native_finish_reason(
    message: &mut AssistantMessage,
    finish_reason: &str,
    native_reason: &str,
) {
    if native_reason == finish_reason {
        return;
    }
    message.raw_stop_reason = Some(format!("{finish_reason}.{native_reason}"));
    if message.stop_reason == StopReason::Error
        && let Some(error_message) = message.error_message.as_mut()
    {
        // Appended, not replaced: retry matching relies on the
        // finish_reason message prefix.
        error_message.push_str(&format!(" (native_finish_reason: {native_reason})"));
    }
}

/// Turns an OpenRouter `stop` with `native_finish_reason: "MALFORMED_RESPONSE"`
/// and no visible output into a retryable error (#12407).
///
/// OpenRouter reports Gemini's transient `MALFORMED_RESPONSE` as
/// `finish_reason: "stop"` when reasoning has already streamed, which would
/// otherwise end the turn silently with only a thinking block. Matching
/// `malformed_response` directly avoids maintaining OpenRouter's unpublished
/// clean-stop mapping; other empty stops keep `stop` with `rawStopReason`
/// recorded for diagnostics. The message matches the retry pattern for
/// OpenRouter's own "Provider returned an empty response".
pub fn flag_open_router_empty_stop(message: &mut AssistantMessage, native_reason: &str) {
    if message.stop_reason != StopReason::Stop
        || !native_reason.eq_ignore_ascii_case("malformed_response")
    {
        return;
    }
    let has_visible_output = message.content.iter().any(|block| match block {
        AssistantContent::ToolCall(_) => true,
        AssistantContent::Text(text) => !text.text.trim().is_empty(),
        _ => false,
    });
    if has_visible_output {
        return;
    }
    message.stop_reason = StopReason::Error;
    message.error_message = Some(format!(
        "OpenRouter returned an empty response (native_finish_reason: {native_reason})"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AssistantContent, AssistantRole, TextContent};
    use serde_json::json;

    fn message(stop_reason: StopReason, content: Vec<AssistantContent>) -> AssistantMessage {
        let mut value = json!({
            "role": "assistant",
            "content": [],
            "api": "openai-completions",
            "provider": "openrouter",
            "model": "m",
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 0,
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}
            },
            "stopReason": "stop",
            "timestamp": 0,
        });
        value["content"] = serde_json::to_value(&content).expect("content");
        let mut message: AssistantMessage = serde_json::from_value(value).expect("message");
        message.stop_reason = stop_reason;
        message.role = AssistantRole::Assistant;
        message
    }

    #[test]
    fn native_finish_reason_is_recorded_next_to_the_normalized_one() {
        let mut message = message(StopReason::Stop, vec![]);
        apply_open_router_native_finish_reason(&mut message, "stop", "MALFORMED_RESPONSE");
        assert_eq!(
            message.raw_stop_reason.as_deref(),
            Some("stop.MALFORMED_RESPONSE")
        );
    }

    #[test]
    fn native_finish_reason_is_appended_to_error_messages() {
        let mut message = message(StopReason::Error, vec![]);
        message.error_message = Some("Provider finish_reason: error".to_owned());
        apply_open_router_native_finish_reason(&mut message, "error", "MALFORMED_FUNCTION_CALL");
        assert_eq!(
            message.error_message.as_deref(),
            Some("Provider finish_reason: error (native_finish_reason: MALFORMED_FUNCTION_CALL)")
        );
    }

    #[test]
    fn empty_stop_with_a_failure_native_reason_becomes_an_error() {
        let mut message = message(StopReason::Stop, vec![]);
        flag_open_router_empty_stop(&mut message, "MALFORMED_RESPONSE");
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(
            message.error_message.as_deref(),
            Some(
                "OpenRouter returned an empty response (native_finish_reason: MALFORMED_RESPONSE)"
            )
        );
    }

    #[test]
    fn empty_stop_with_a_clean_native_reason_stays_a_stop() {
        let mut message = message(StopReason::Stop, vec![]);
        flag_open_router_empty_stop(&mut message, "end_turn");
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert!(message.error_message.is_none());
    }

    /// R2-A06 (#12407): only `malformed_response` (case-insensitive) flags an
    /// empty stop; other failure-looking native reasons stay a quiet stop.
    #[test]
    fn empty_stop_with_a_non_malformed_failure_native_reason_stays_a_stop() {
        for native in [
            "SAFETY",
            "OTHER",
            "insufficient_system_resource",
            "end_turn",
        ] {
            let mut message = message(StopReason::Stop, vec![]);
            flag_open_router_empty_stop(&mut message, native);
            assert_eq!(message.stop_reason, StopReason::Stop, "{native}");
            assert!(message.error_message.is_none(), "{native}");
        }
        let mut message = message(StopReason::Stop, vec![]);
        flag_open_router_empty_stop(&mut message, "Malformed_Response");
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(
            message.error_message.as_deref(),
            Some(
                "OpenRouter returned an empty response (native_finish_reason: Malformed_Response)"
            )
        );
    }

    #[test]
    fn visible_output_keeps_a_stop() {
        let mut message = message(
            StopReason::Stop,
            vec![AssistantContent::Text(TextContent {
                text: "answer".to_owned(),
                ..Default::default()
            })],
        );
        flag_open_router_empty_stop(&mut message, "MALFORMED_RESPONSE");
        assert_eq!(message.stop_reason, StopReason::Stop);
    }
}
