//! Shared helpers for the two OpenRouter image-generation APIs
//! (`api/openrouter-chat-images.ts` and `api/openrouter-images.ts` @ pi
//! v1.10.0, 23b38e60).
//!
//! Both adapters never reject: protocol failures are turned into an
//! [`AssistantImages`] with `stop_reason: error` (or `aborted` when the
//! signal fired) and a formatted `error_message`.

use serde_json::Value;

use crate::types::{AssistantImages, ImagesModel, ImagesStopReason, ModelCost, Usage, UsageCost};
use crate::utils::cost::calculate_cost_for;
use crate::utils::openrouter_cost::apply_openrouter_reported_cost;

/// `failImageResult`: marks the result as an error with `message`.
pub(crate) fn fail_image_result(output: &mut AssistantImages, message: impl Into<String>) {
    output.stop_reason = ImagesStopReason::Error;
    output.error_message = Some(message.into());
}

/// `finiteNonNegative`: a finite number `>= 0`, else 0.
fn finite_non_negative(value: Option<&Value>) -> u64 {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64)
        .unwrap_or(0)
}

/// `finiteNonNegative` for an optional numeric split: `None` when absent,
/// non-numeric, non-finite or negative.
fn finite_non_negative_opt(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value as u64)
}

/// `parseOpenRouterError`: the provider's trimmed `message`, else a
/// `Provider error (<code>)` for a non-empty string/number code.
pub(crate) fn parse_openrouter_error(value: Option<&Value>) -> Option<String> {
    let object = value?.as_object()?;
    if let Some(message) = object
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        return Some(message.to_owned());
    }
    let code = match object.get("code")? {
        Value::String(code) => code.trim().to_owned(),
        Value::Number(code) => code.to_string(),
        _ => return None,
    };
    (!code.is_empty()).then(|| format!("Provider error ({code})"))
}

/// `parseDataUrl`: `^data:([^;]+);base64,(.+)$` (both groups non-empty).
pub(crate) fn parse_data_url(value: &str) -> Option<(String, String)> {
    let rest = value.strip_prefix("data:")?;
    let (mime_type, tail) = rest.split_once(';')?;
    let data = tail.strip_prefix("base64,")?;
    if mime_type.is_empty() || data.is_empty() {
        return None;
    }
    Some((mime_type.to_owned(), data.to_owned()))
}

/// `parseOpenRouterImageUsage`: OpenRouter's cache/token/cost accounting for
/// image responses. `allow_direct_cost_without_byok` accepts a direct
/// `usage.cost` when `is_byok` is absent (the `POST /images` endpoint).
pub(crate) fn parse_openrouter_image_usage(
    value: &Value,
    cost: &ModelCost,
    allow_direct_cost_without_byok: bool,
) -> Option<Usage> {
    let object = value.as_object()?;
    let prompt_tokens = finite_non_negative(object.get("prompt_tokens"));
    let prompt_details = object
        .get("prompt_tokens_details")
        .and_then(Value::as_object);
    let reported_cached_tokens =
        finite_non_negative(prompt_details.and_then(|details| details.get("cached_tokens")));
    let cache_write_tokens =
        finite_non_negative(prompt_details.and_then(|details| details.get("cache_write_tokens")));
    let cache_read_tokens = if cache_write_tokens > 0 {
        reported_cached_tokens.saturating_sub(cache_write_tokens)
    } else {
        reported_cached_tokens
    };
    let input = prompt_tokens.saturating_sub(cache_read_tokens + cache_write_tokens);
    let output = finite_non_negative(object.get("completion_tokens"));
    let completion_details = object
        .get("completion_tokens_details")
        .and_then(Value::as_object);
    let image_output =
        finite_non_negative_opt(completion_details.and_then(|details| details.get("image_tokens")));
    let reasoning =
        finite_non_negative(completion_details.and_then(|details| details.get("reasoning_tokens")));
    let total_tokens = (input + output + cache_read_tokens + cache_write_tokens)
        .max(finite_non_negative(object.get("total_tokens")));
    let mut usage = Usage {
        input,
        output,
        cache_read: cache_read_tokens,
        cache_write: cache_write_tokens,
        cache_write1h: None,
        // completion_tokens already includes reasoning_tokens; upstream
        // defaults the reported count to 0 when the split is absent.
        reasoning: Some(reasoning),
        // Undefined, not 0, when OpenRouter omits the split: 0 would claim no
        // image tokens.
        image_output,
        total_tokens,
        cost: UsageCost::default(),
    };
    calculate_cost_for(cost, &mut usage);
    if object.get("is_byok").is_some_and(Value::is_boolean) {
        apply_openrouter_reported_cost(&mut usage, value);
    } else if allow_direct_cost_without_byok
        && let Some(direct_cost) = object
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|cost| cost.is_finite() && *cost >= 0.0)
    {
        // POST /api/v1/images may report `usage.cost` directly without `is_byok`.
        usage.cost.total = direct_cost;
        usage.cost.total_from_provider = Some(true);
    }
    Some(usage)
}

/// Maps a schema-v6 `ImageModel` onto the legacy subsystem's `ImagesModel`
/// (the legacy wire implementations only read these fields).
pub(crate) fn images_model_from_v6(model: &crate::types::ImageModel) -> ImagesModel {
    ImagesModel {
        id: model.id.clone(),
        name: model.name.clone(),
        api: model.api.as_str().into(),
        provider: model.provider.clone(),
        base_url: model.base_url.clone(),
        input: model.input.clone(),
        output: model
            .output
            .iter()
            .map(|modality| match modality {
                crate::types::InputModality::Text => crate::types::ImagesOutputModality::Text,
                crate::types::InputModality::Image => crate::types::ImagesOutputModality::Image,
            })
            .collect(),
        cost: model.cost.clone(),
        headers: model.headers.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::{ImagesOutputModality, InputModality, ModelCostRates};

    fn model_cost() -> ModelCost {
        ModelCost {
            rates: ModelCostRates {
                input: 0.5,
                output: 3.0,
                cache_read: 0.0,
                cache_write: 0.0,
            },
            tiers: None,
            image_output: None,
        }
    }

    #[test]
    fn parse_error_uses_trimmed_message_then_code() {
        assert_eq!(
            parse_openrouter_error(Some(&json!({"message": "  boom  ", "code": 500}))),
            Some("boom".to_owned())
        );
        assert_eq!(
            parse_openrouter_error(Some(&json!({"message": "   ", "code": 503}))),
            Some("Provider error (503)".to_owned())
        );
        assert_eq!(
            parse_openrouter_error(Some(&json!({"message": null, "code": "bad" }))),
            Some("Provider error (bad)".to_owned())
        );
        assert_eq!(parse_openrouter_error(Some(&json!({}))), None);
        assert_eq!(parse_openrouter_error(None), None);
    }

    #[test]
    fn parse_data_url_cases() {
        assert_eq!(
            parse_data_url("data:image/png;base64,ZmFrZS1wbmc="),
            Some(("image/png".to_owned(), "ZmFrZS1wbmc=".to_owned()))
        );
        assert_eq!(parse_data_url("https://example.com/x.png"), None);
        assert_eq!(parse_data_url("data:;base64,abc"), None);
        assert_eq!(parse_data_url("data:image/png;base64,"), None);
        assert_eq!(parse_data_url("data:image/png;other,abc"), None);
    }

    #[test]
    fn usage_takes_max_total_and_reports_optional_splits() {
        let usage = parse_openrouter_image_usage(
            &json!({
                "prompt_tokens": 12,
                "completion_tokens": 4175,
                "total_tokens": 4187,
                "cost": 0.041,
            }),
            &model_cost(),
            true,
        )
        .expect("usage");
        assert_eq!(usage.input, 12);
        assert_eq!(usage.output, 4175);
        assert_eq!(usage.total_tokens, 4187);
        assert_eq!(usage.cost.total, 0.041);
        assert_eq!(usage.cost.total_from_provider, Some(true));
        assert_eq!(usage.image_output, None);

        // total_tokens below the computed sum keeps the computed sum.
        let usage = parse_openrouter_image_usage(
            &json!({
                "prompt_tokens": 12,
                "completion_tokens": 34,
                "total_tokens": 1,
                "is_byok": false,
                "cost": 0.25,
            }),
            &model_cost(),
            false,
        )
        .expect("usage");
        assert_eq!(usage.total_tokens, 46);
        assert_eq!(usage.cost.total, 0.25);
        assert_eq!(usage.cost.total_from_provider, Some(true));

        // Direct cost is ignored unless the /images flag is on.
        let usage = parse_openrouter_image_usage(
            &json!({
                "prompt_tokens": 1,
                "completion_tokens": 1,
                "cost": 9.0,
            }),
            &model_cost(),
            false,
        )
        .expect("usage");
        assert_ne!(usage.cost.total, 9.0);
        assert_eq!(usage.cost.total_from_provider, Some(false));
    }

    #[test]
    fn usage_reports_reasoning_and_image_tokens() {
        let usage = parse_openrouter_image_usage(
            &json!({
                "prompt_tokens": 10,
                "completion_tokens": 40,
                "completion_tokens_details": {
                    "reasoning_tokens": 5,
                    "image_tokens": 30
                }
            }),
            &model_cost(),
            false,
        )
        .expect("usage");
        assert_eq!(usage.reasoning, Some(5));
        assert_eq!(usage.image_output, Some(30));
        assert_eq!(usage.total_tokens, 50);
    }

    #[test]
    fn usage_cache_split_matches_upstream() {
        let usage = parse_openrouter_image_usage(
            &json!({
                "prompt_tokens": 1200,
                "completion_tokens": 50,
                "prompt_tokens_details": {"cached_tokens": 1000, "cache_write_tokens": 300}
            }),
            &model_cost(),
            false,
        )
        .expect("usage");
        assert_eq!(usage.input, 200);
        assert_eq!(usage.cache_read, 700);
        assert_eq!(usage.cache_write, 300);
        assert_eq!(usage.total_tokens, 1250);
    }

    #[test]
    fn images_model_from_v6_maps_output_modalities() {
        let model = crate::types::ImageModel {
            model_type: crate::types::ModelType::Image,
            id: "id".to_owned(),
            name: "Name".to_owned(),
            api: crate::types::ApiKind::from("openrouter-images"),
            provider: "openrouter".to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            input: vec![InputModality::Text],
            input_limits: None,
            cost: model_cost(),
            output: vec![InputModality::Image, InputModality::Text],
            headers: None,
            rank: None,
            label: None,
        };
        let legacy = images_model_from_v6(&model);
        assert_eq!(legacy.id, "id");
        assert_eq!(legacy.api.as_str(), "openrouter-images");
        assert_eq!(
            legacy.output,
            vec![ImagesOutputModality::Image, ImagesOutputModality::Text]
        );
    }
}
