//! Port of `packages/ai/src/api/google-interactions-errors.ts` @ pi v1.10.0
//! (23b38e60, #12614).
//!
//! Error responses of the Google AI Ultra plan endpoint
//! (`:createPerUserQuota`), turned into messages for the user. The message is
//! always Google's own text, plus a hint where that text does not say what to
//! do (sign in again, upgrade, switch model). Only 429s need a retry
//! decision: a per-minute limit is retried, while the monthly allowance (one
//! pool shared by all plan models) or a model the plan does not include must
//! fail at once.
//!
//! Bodies come in three shapes: a JSON object, a JSON array of
//! `google.rpc.Status` objects (401 and gateway 403s), and an SSE
//! `event: error` frame (some errors of streaming requests).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// What the user sees, and whether the request fails at once instead of going
/// through the shared retry rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleInteractionsError {
    pub message: String,
    /// `final` upstream: `true` when the request must not be retried.
    pub is_final: bool,
}

const UPGRADE_URL: &str = "https://ai.dev/ultra";
const GUIDE_URL: &str = "https://ai.dev/connect";
const SIGN_IN_AGAIN: &str = "Run /login to sign in again.";
/// Google sends a short default Retry-After (such as 30 s) when it has no
/// reset time; only longer values are a reset.
const MIN_RESET_SECONDS: f64 = 300.0;

#[derive(Debug, Default)]
struct ErrorBody {
    message: String,
    /// `ErrorInfo.reason`, e.g. `ACCESS_TOKEN_SCOPE_INSUFFICIENT`.
    reason: Option<String>,
    /// The `QuotaFailure` violation: the allowance one when present, else the
    /// first.
    quota: Option<Quota>,
}

#[derive(Debug)]
struct Quota {
    allowance: bool,
    limit: Option<f64>,
}

enum RateLimit {
    PerMinute,
    NotOnPlan,
    /// `explained`: Google's own text says the allowance is used up and what
    /// to do.
    Allowance {
        explained: bool,
        reset_seconds: Option<f64>,
    },
}

fn allowance_message_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        // invariant: pinned literal pattern ported from the upstream regex.
        Regex::new(r"(?i)reached (?:your monthly|today's) .*?(?:allowance|limit)")
            .expect("static allowance pattern must compile")
    });
    &PATTERN
}

fn sanitized_rate_limit_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        // invariant: pinned literal pattern ported from the upstream regex.
        Regex::new(
            r"(?i)rate limit exceeded(?: for model \S+)? \((?:limit: (\d+) )?(?:tokens|requests|usage|allowance) per (?:month|day)\)",
        )
        .expect("static sanitized rate-limit pattern must compile")
    });
    &PATTERN
}

fn not_supported_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        // invariant: pinned literal pattern ported from the upstream regex.
        Regex::new(
            r"(?i)not supported for per-user quota|(?:isn't|aren't) supported for this request",
        )
        .expect("static not-supported pattern must compile")
    });
    &PATTERN
}

fn insufficient_scopes_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)insufficient authentication scopes")
            .expect("static insufficient-scopes pattern must compile")
    });
    &PATTERN
}

fn oauth_client_unauthorized_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)oauth client is not authorized")
            .expect("static oauth-client pattern must compile")
    });
    &PATTERN
}

/// Classify a non-2xx response: Google's message plus a hint, and whether a
/// 429 must not be retried.
pub fn classify_google_interactions_error(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    body: &str,
    model_id: &str,
) -> GoogleInteractionsError {
    let error = parse_error_body(body);
    let message = |hint: Option<String>| {
        let mut parts = vec![status.to_string()];
        if !error.message.is_empty() {
            parts.push(error.message.clone());
        }
        if let Some(hint) = hint.filter(|hint| !hint.is_empty()) {
            parts.push(hint);
        }
        parts.join(" ")
    };

    if status == 429 {
        match classify_rate_limit(&error, headers) {
            RateLimit::PerMinute => {
                return GoogleInteractionsError {
                    message: message(None),
                    is_final: false,
                };
            }
            RateLimit::NotOnPlan => {
                return GoogleInteractionsError {
                    message: message(Some(not_on_plan(model_id))),
                    is_final: true,
                };
            }
            RateLimit::Allowance {
                explained,
                reset_seconds,
            } => {
                let resets_in = reset_seconds.map(format_duration);
                let learn_more = format!("Learn more: {GUIDE_URL}");
                // Google's text is kept as the explanation; we add only the
                // reset time and the guide link it lacks. No model switch or
                // upgrade link: all plan models share the allowance (Google's
                // branding rules). Both Google's wording and "Monthly Google AI
                // Ultra allowance reached" mark the message as not retryable
                // for the agent-level retry (utils/retry.ts).
                let hint = if explained {
                    let mut parts = Vec::new();
                    if let Some(resets_in) = &resets_in {
                        parts.push(format!("Resets in {resets_in}."));
                    }
                    parts.push(learn_more);
                    parts.join(" ")
                } else {
                    format!(
                        "Monthly Google AI Ultra allowance reached{}. Use a Gemini API key until then. {learn_more}",
                        resets_in
                            .map(|resets_in| format!(" (resets in {resets_in})"))
                            .unwrap_or_default()
                    )
                };
                return GoogleInteractionsError {
                    message: message(Some(hint)),
                    is_final: true,
                };
            }
        }
    }
    GoogleInteractionsError {
        message: message(hint_for(status, &error, model_id)),
        is_final: false,
    }
}

fn classify_rate_limit(error: &ErrorBody, headers: &reqwest::header::HeaderMap) -> RateLimit {
    let retry_after = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0);
    let wait = retry_after;
    let allowance_message = allowance_message_pattern().is_match(&error.message);
    let sanitized = sanitized_rate_limit_pattern().captures(&error.message);
    // A tier-upgrade text with no retry time is Google's zero-limit answer
    // for a model or feature outside the plan.
    let upgrade_only = error.message.contains("Please upgrade your tier")
        && !error.message.contains("Please retry in")
        && wait.is_none();
    let zero_sanitized = sanitized
        .as_ref()
        .and_then(|captures| captures.get(1))
        .is_some_and(|limit| limit.as_str() == "0");
    let zero_quota = error
        .quota
        .as_ref()
        .and_then(|quota| quota.limit)
        .is_some_and(|limit| limit == 0.0);
    if zero_sanitized || (!allowance_message && (zero_quota || upgrade_only)) {
        return RateLimit::NotOnPlan;
    }
    let quota_allowance = error.quota.as_ref().is_some_and(|quota| quota.allowance);
    let long_wait = wait.filter(|wait| *wait >= MIN_RESET_SECONDS);
    if allowance_message || sanitized.is_some() || quota_allowance || long_wait.is_some() {
        return RateLimit::Allowance {
            explained: allowance_message,
            reset_seconds: long_wait,
        };
    }
    RateLimit::PerMinute
}

fn hint_for(status: u16, error: &ErrorBody, model_id: &str) -> Option<String> {
    if status == 400 && not_supported_pattern().is_match(&error.message) {
        return Some(not_on_plan(model_id));
    }
    if status == 401 {
        return Some(SIGN_IN_AGAIN.to_owned());
    }
    // Flat error bodies carry no `ErrorInfo`, so Google's classifier also
    // matches the message.
    if status == 403
        && (error.reason.as_deref() == Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || insufficient_scopes_pattern().is_match(&error.message))
    {
        return Some(SIGN_IN_AGAIN.to_owned());
    }
    // Our project's API is disabled or the client is blocked (the kill
    // switch); the user cannot fix that.
    if status == 403
        && (error.reason.as_deref() == Some("SERVICE_DISABLED")
            || oauth_client_unauthorized_pattern().is_match(&error.message))
    {
        return Some("The Google AI Ultra plan is currently unavailable in Pi.".to_owned());
    }
    if status == 402 || status == 403 {
        return Some(format!(
            "Your Google account does not have an eligible Google AI Ultra plan. Upgrade at {UPGRADE_URL}, or use a Gemini API key."
        ));
    }
    None
}

/// "is not available on the Google AI Ultra plan" marks the message as not
/// retryable for the agent-level retry.
fn not_on_plan(model_id: &str) -> String {
    format!("{model_id} is not available on the Google AI Ultra plan. Choose another model.")
}

/// "12d 4h", "5h 18m" or "7m" for a number of seconds, rounded up to whole
/// minutes.
fn format_duration(seconds: f64) -> String {
    let total_minutes = (seconds / 60.0).ceil() as u64;
    let days = total_minutes / 1440;
    let hours = (total_minutes % 1440) / 60;
    let minutes = total_minutes % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

/// Read message, `ErrorInfo.reason` and the quota violation from any of the
/// three body shapes; falls back to the raw text.
fn parse_error_body(body: &str) -> ErrorBody {
    let trimmed = body.trim();
    let json = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        Some(trimmed.to_owned())
    } else {
        trimmed
            .lines()
            .find(|line| line.starts_with("data:"))
            .map(|line| line[5..].trim().to_owned())
    };
    let Some(json) = json else {
        return ErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&json) else {
        return ErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let first = match &parsed {
        Value::Array(items) => items.first().cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let error = first.get("error");
    let Some(message) = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    else {
        return ErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let details = error
        .and_then(|error| error.get("details"))
        .and_then(Value::as_array);
    let mut reason = None;
    let mut violations: Option<&Vec<Value>> = None;
    if let Some(details) = details {
        for detail in details {
            let Some(kind) = detail.get("@type").and_then(Value::as_str) else {
                continue;
            };
            if kind.ends_with("google.rpc.ErrorInfo") && reason.is_none() {
                reason = detail
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if kind.ends_with("google.rpc.QuotaFailure") && violations.is_none() {
                violations = detail.get("violations").and_then(Value::as_array);
            }
        }
    }
    let is_allowance = |violation: &Value| {
        violation
            .get("quotaId")
            .and_then(Value::as_str)
            .is_some_and(|quota_id| {
                ["Month", "Per30Days", "Week", "PerDay"]
                    .iter()
                    .any(|needle| quota_id.contains(needle))
            })
    };
    let violation = violations.and_then(|list| {
        list.iter()
            .find(|violation| is_allowance(violation))
            .or_else(|| list.first())
    });
    // `quotaValue` is an int64, which JSON carries as a string.
    let limit = violation
        .and_then(|violation| violation.get("quotaValue"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) if !text.trim().is_empty() => text.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|limit| limit.is_finite());
    let quota = violation.map(|violation| Quota {
        allowance: is_allowance(violation),
        limit,
    });
    ErrorBody {
        message: message.to_owned(),
        reason,
        quota,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWANCE_MESSAGE: &str = "You've reached your monthly Google AI Ultra allowance in third-party apps. Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset.";
    const LEARN_MORE: &str = "Learn more: https://ai.dev/connect";
    const ALLOWANCE_HINT: &str =
        "Use a Gemini API key until then. Learn more: https://ai.dev/connect";

    fn headers(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                reqwest::header::HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }

    fn classify(status: u16, body: &str, header_pairs: &[(&str, &str)]) -> GoogleInteractionsError {
        classify_google_interactions_error(
            status,
            &headers(header_pairs),
            body,
            "gemini-4-hydrogen",
        )
    }

    fn allowance_body() -> String {
        serde_json::json!({"error": {"code": "too_many_requests", "message": ALLOWANCE_MESSAGE}})
            .to_string()
    }

    fn quota_body(quota_id: &str, quota_value: &str) -> String {
        serde_json::json!({
            "error": {
                "message": "Resource exhausted.",
                "details": [{
                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{"quotaId": quota_id, "quotaValue": quota_value}]
                }]
            }
        })
        .to_string()
    }

    #[test]
    fn keeps_allowance_text_and_adds_reset_and_guide() {
        assert_eq!(
            classify(429, &allowance_body(), &[("retry-after", "1050000")]),
            GoogleInteractionsError {
                message: format!("429 {ALLOWANCE_MESSAGE} Resets in 12d 3h. {LEARN_MORE}"),
                is_final: true,
            }
        );
        assert_eq!(
            classify(429, &allowance_body(), &[("retry-after", "30")]),
            GoogleInteractionsError {
                message: format!("429 {ALLOWANCE_MESSAGE} {LEARN_MORE}"),
                is_final: true,
            }
        );
    }

    #[test]
    fn explains_the_allowance_from_quota_sanitized_text_or_long_retry_after() {
        let reached = "Monthly Google AI Ultra allowance reached";
        let result = classify(
            429,
            &quota_body("GenerateTokensPer30DaysPerUser", "1000000"),
            &[],
        );
        assert_eq!(
            result.message,
            format!("429 Resource exhausted. {reached}. {ALLOWANCE_HINT}")
        );
        assert!(result.is_final);
        let sanitized =
            serde_json::json!({"error": {"message": "Rate limit exceeded (usage per month)"}})
                .to_string();
        assert!(classify(429, &sanitized, &[]).message.contains(reached));
        let plain = serde_json::json!({"error": {"message": "Too many requests."}}).to_string();
        assert_eq!(
            classify(429, &plain, &[("retry-after", "19104")]),
            GoogleInteractionsError {
                message: format!(
                    "429 Too many requests. {reached} (resets in 5h 19m). {ALLOWANCE_HINT}"
                ),
                is_final: true,
            }
        );
    }

    #[test]
    fn reports_zero_limit_as_not_on_plan() {
        let hint =
            "gemini-4-hydrogen is not available on the Google AI Ultra plan. Choose another model.";
        assert_eq!(
            classify(
                429,
                &quota_body("GenerateRequestsPerMinutePerUserPerModel", "0"),
                &[]
            ),
            GoogleInteractionsError {
                message: format!("429 Resource exhausted. {hint}"),
                is_final: true,
            }
        );
        let zero_limit = serde_json::json!({
            "error": {"message": "Rate limit exceeded for model gemini-4-argon (limit: 0 tokens per day)"}
        })
        .to_string();
        assert_eq!(
            classify(429, &zero_limit, &[]),
            GoogleInteractionsError {
                message: format!(
                    "429 Rate limit exceeded for model gemini-4-argon (limit: 0 tokens per day) {hint}"
                ),
                is_final: true,
            }
        );
        let upgrade = serde_json::json!({
            "error": {"message": "Quota exceeded. Please upgrade your tier."}
        })
        .to_string();
        assert_eq!(
            classify(429, &upgrade, &[]),
            GoogleInteractionsError {
                message: format!("429 Quota exceeded. Please upgrade your tier. {hint}"),
                is_final: true,
            }
        );
    }

    #[test]
    fn leaves_a_per_minute_429_to_shared_retry_rules() {
        let body = serde_json::json!({"error": {"message": "Too many requests."}}).to_string();
        assert_eq!(
            classify(429, &body, &[]),
            GoogleInteractionsError {
                message: "429 Too many requests.".to_owned(),
                is_final: false,
            }
        );
        assert!(!classify(429, &body, &[("retry-after", "30")]).is_final);
    }

    #[test]
    fn reports_models_outside_the_plan() {
        let classify400 = |message: &str| {
            classify_google_interactions_error(
                400,
                &headers(&[]),
                &serde_json::json!({"error": {"message": message, "code": "invalid_request"}})
                    .to_string(),
                "gemini-4-argon",
            )
            .message
        };
        let hint =
            "gemini-4-argon is not available on the Google AI Ultra plan. Choose another model.";
        assert_eq!(
            classify400("Model gemini-4-argon is not supported for per-user quota requests."),
            format!(
                "400 Model gemini-4-argon is not supported for per-user quota requests. {hint}"
            )
        );
        assert_eq!(
            classify400("Model gemini-4-argon isn't supported for this request."),
            format!("400 Model gemini-4-argon isn't supported for this request. {hint}")
        );
    }

    #[test]
    fn asks_to_sign_in_again_on_401_bodies_sent_as_json_arrays() {
        let body = serde_json::json!([{
            "error": {
                "code": 401,
                "message": "Request had invalid authentication credentials.",
                "status": "UNAUTHENTICATED"
            }
        }])
        .to_string();
        assert_eq!(
            classify(401, &body, &[]).message,
            "401 Request had invalid authentication credentials. Run /login to sign in again."
        );
    }

    #[test]
    fn tells_scope_disabled_service_and_plan_errors_apart() {
        let error_info = |reason: &str| {
            serde_json::json!([{
                "error": {
                    "code": 403,
                    "message": "Permission denied.",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": reason
                    }]
                }
            }])
            .to_string()
        };
        assert_eq!(
            classify(403, &error_info("ACCESS_TOKEN_SCOPE_INSUFFICIENT"), &[]).message,
            "403 Permission denied. Run /login to sign in again."
        );
        assert_eq!(
            classify(
                403,
                &serde_json::json!({"error": {"message": "Request had insufficient authentication scopes."}})
                    .to_string(),
                &[]
            )
            .message,
            "403 Request had insufficient authentication scopes. Run /login to sign in again."
        );
        assert_eq!(
            classify(403, &error_info("SERVICE_DISABLED"), &[]).message,
            "403 Permission denied. The Google AI Ultra plan is currently unavailable in Pi."
        );
        assert_eq!(
            classify(
                403,
                &serde_json::json!({"error": {"message": "Permission denied."}}).to_string(),
                &[]
            )
            .message,
            "403 Permission denied. Your Google account does not have an eligible Google AI Ultra plan. Upgrade at https://ai.dev/ultra, or use a Gemini API key."
        );
    }

    #[test]
    fn reads_the_message_from_an_sse_error_frame() {
        let body = "event: error\ndata: {\"error\":{\"message\":\"Function call is missing a thought_signature.\",\"code\":\"invalid_request\"},\"event_type\":\"error\"}\n\n";
        assert_eq!(
            classify(400, body, &[]),
            GoogleInteractionsError {
                message: "400 Function call is missing a thought_signature.".to_owned(),
                is_final: false,
            }
        );
    }
}
