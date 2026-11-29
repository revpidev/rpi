//! Port of the shared helpers in `packages/ai/src/api/json-request.ts` @ pi
//! v1.7.0 (`fb0fe823`).
//!
//! `postJsonRequest` itself is not ported as one generic helper: the Rust
//! adapters already carry per-family request plumbing (`classifier_shared` for
//! classifiers, `openrouter_images` for image generation). What they share is
//! the canonical pi `Usage` parser used by the `pi-image` and `pi-decision`
//! backends.

use serde_json::Value;

use crate::types::{ModelCost, Usage, UsageCost};
use crate::utils::cost::calculate_cost_for;

fn finite_non_negative(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn token_count(value: Option<&Value>) -> u64 {
    finite_non_negative(value)
        .map(|value| value as u64)
        .unwrap_or(0)
}

/// Parses a canonical pi `Usage` object returned by `pi-decision` /
/// `pi-image` backends. Trusts a provider-reported `cost.total` when present;
/// otherwise computes cost from the model catalog.
pub fn parse_pi_usage(value: Option<&Value>, cost: &ModelCost) -> Option<Usage> {
    let object = value?.as_object()?;
    let has_tokens = object.get("input").is_some_and(Value::is_number)
        || object.get("output").is_some_and(Value::is_number);
    let raw_cost = object.get("cost").and_then(Value::as_object);
    let has_provider_cost =
        raw_cost.is_some_and(|cost| finite_non_negative(cost.get("total")).is_some());
    if !has_tokens && !has_provider_cost {
        return None;
    }
    let input = token_count(object.get("input"));
    let output = token_count(object.get("output"));
    let cache_read = token_count(object.get("cacheRead"));
    let cache_write = token_count(object.get("cacheWrite"));
    let total_tokens = finite_non_negative(object.get("totalTokens"))
        .map(|value| value as u64)
        .unwrap_or(input + output + cache_read + cache_write);
    let mut usage = Usage {
        input,
        output,
        cache_read,
        cache_write,
        cache_write1h: None,
        // Optional splits stay `None` when the backend does not report them.
        reasoning: finite_non_negative(object.get("reasoning")).map(|value| value as u64),
        image_output: finite_non_negative(object.get("imageOutput")).map(|value| value as u64),
        total_tokens,
        cost: UsageCost::default(),
    };
    if let Some(raw_cost) = raw_cost.filter(|_| has_provider_cost) {
        usage.cost = UsageCost {
            input: finite_non_negative(raw_cost.get("input")).unwrap_or(0.0),
            output: finite_non_negative(raw_cost.get("output")).unwrap_or(0.0),
            cache_read: finite_non_negative(raw_cost.get("cacheRead")).unwrap_or(0.0),
            cache_write: finite_non_negative(raw_cost.get("cacheWrite")).unwrap_or(0.0),
            total: finite_non_negative(raw_cost.get("total")).unwrap_or(0.0),
            total_from_provider: raw_cost.get("totalFromProvider").and_then(Value::as_bool),
        };
    } else {
        calculate_cost_for(cost, &mut usage);
    }
    Some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cost() -> ModelCost {
        serde_json::from_value(json!({
            "input": 1.0, "output": 2.0, "cacheRead": 0.5, "cacheWrite": 1.0
        }))
        .expect("cost")
    }

    #[test]
    fn parses_optional_splits_and_total() {
        let usage = parse_pi_usage(
            Some(&json!({
                "input": 10, "output": 20, "cacheRead": 3, "cacheWrite": 4,
                "reasoning": 5, "imageOutput": 7, "totalTokens": 30
            })),
            &cost(),
        )
        .expect("usage");
        assert_eq!(usage.reasoning, Some(5));
        assert_eq!(usage.image_output, Some(7));
        assert_eq!(usage.total_tokens, 30);
        // No provider cost: priced from the catalog.
        assert_eq!(usage.cost.total_from_provider, Some(false));
        assert!((usage.cost.total - (10.0 + 40.0 + 1.5 + 4.0) / 1_000_000.0).abs() < 1e-12);
    }

    #[test]
    fn trusts_a_provider_reported_cost() {
        let usage = parse_pi_usage(
            Some(&json!({
                "input": 1, "output": 2,
                "cost": {"input": 0.1, "output": 0.2, "cacheRead": 0.0, "cacheWrite": 0.0,
                         "total": 0.3, "totalFromProvider": true}
            })),
            &cost(),
        )
        .expect("usage");
        assert_eq!(usage.cost.total, 0.3);
        assert_eq!(usage.cost.total_from_provider, Some(true));
    }

    #[test]
    fn missing_usage_is_none() {
        assert!(parse_pi_usage(None, &cost()).is_none());
        assert!(parse_pi_usage(Some(&json!({"unrelated": 1})), &cost()).is_none());
    }
}
