//! Port of `packages/ai/src/api/openrouter-images.ts` @ pi v1.10.0
//! (23b38e60).
//!
//! Image generation over OpenRouter's dedicated `POST <baseUrl>/images`
//! endpoint (`9a8156376`): a JSON request with `model`, `prompt`,
//! `response_format: "b64_json"`, optional `aspect_ratio`/`resolution` and
//! `input_references`; the response carries inline `b64_json` images plus
//! optional `usage` (which may report `cost` directly without `is_byok`).
//!
//! v1.10.0 renamed the previous chat-completions protocol to
//! `openrouter-chat-images` ([`super::openrouter_chat_images`]); this module
//! now owns the `openrouter-images` API id. Image generation is billed per
//! completed image, so retries default to 0.
//!
//! Contract: **never rejects** — every failure is returned as an
//! `AssistantImages` with `stopReason: "error"` (or `"aborted"` when the
//! signal fired) and a formatted `errorMessage`. `openrouter-images.lazy.ts`
//! is a code-splitting shim; Rust links statically, so [`OpenRouterImages`]
//! is always available and no lazy-load error path exists (see D-036).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};

use super::openrouter_images_shared::{
    fail_image_result, images_model_from_v6, parse_data_url, parse_openrouter_error,
    parse_openrouter_image_usage,
};
use crate::images::images_models::{ProviderImages, now_ms};
use crate::types::{
    AssistantImages, ImageContent, ImageModel, ImagesContext, ImagesModel, ImagesOptions,
    ImagesOutputContent, ImagesStopReason, ProviderHeaders, ProviderImageGenerator,
};
use crate::utils::custom_fetch::send_provider_request;
use crate::utils::error_body::{NormalizedProviderError, format_provider_error};
use crate::utils::headers::{headers_to_record, provider_headers_to_header_map};
use crate::utils::provider_retry::{
    ProviderErrorInfo, ProviderRetryOptions, retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;

/// The openrouter-images api implementation (unit struct; stateless).
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouterImages;

impl ProviderImages for OpenRouterImages {
    fn generate_images(
        &self,
        model: &ImagesModel,
        context: &ImagesContext,
        options: Option<&ImagesOptions>,
    ) -> Pin<Box<dyn Future<Output = AssistantImages> + Send + 'static>> {
        let model = model.clone();
        let context = context.clone();
        let options = options.cloned();
        Box::pin(async move { generate_images(&model, &context, options.as_ref()).await })
    }
}

/// `openrouterImagesApi()` (`api/openrouter-images.lazy.ts`): the
/// `ProviderImages` value handed to `createImagesProvider`.
pub fn openrouter_images_api() -> Arc<dyn ProviderImages> {
    Arc::new(OpenRouterImages)
}

/// The schema-v6 unified runtime adapter (V16-07 FR-G): maps the unified
/// `ImageModel` onto the legacy subsystem model, then reuses the same wire
/// implementation. Auth/baseUrl/headers are applied by `Models::generate_images`
/// before the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouterImagesV6;

impl ProviderImageGenerator for OpenRouterImagesV6 {
    fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: Option<&ImagesOptions>,
    ) -> Pin<Box<dyn Future<Output = AssistantImages> + Send + 'static>> {
        let model = images_model_from_v6(model);
        let context = context.clone();
        let options = options.cloned();
        Box::pin(async move { generate_images(&model, &context, options.as_ref()).await })
    }
}

/// `openrouterImagesV6Api()` — the unified-runtime image implementation.
pub fn openrouter_images_v6_api() -> Arc<dyn ProviderImageGenerator> {
    Arc::new(OpenRouterImagesV6)
}

/// `generateImages` (openrouter-images): never rejects.
pub async fn generate_images(
    model: &ImagesModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
) -> AssistantImages {
    let mut output = AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: ImagesStopReason::Stop,
        error_message: None,
        timestamp: now_ms(),
    };
    if let Err(message) = generate_images_inner(model, context, options, &mut output).await {
        let aborted = options
            .and_then(|options| options.signal.as_ref())
            .is_some_and(|signal| signal.is_cancelled());
        output.stop_reason = if aborted {
            ImagesStopReason::Aborted
        } else {
            ImagesStopReason::Error
        };
        output.error_message = Some(message);
    }
    output
}

async fn generate_images_inner(
    model: &ImagesModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    output: &mut AssistantImages,
) -> Result<(), String> {
    let api_key = options.and_then(|options| options.api_key.clone());
    let Some(api_key) = api_key else {
        return Err(format!("No API key for provider: {}", model.provider));
    };

    let mut params = build_params(model, context, options)?;
    if let Some(on_payload) = options.and_then(|options| options.on_payload.as_ref())
        && let Some(next_params) = on_payload(params.clone(), model).await
    {
        params = next_params;
    }

    let url = format!("{}/images", model.base_url.trim_end_matches('/'));
    let header_map = build_client_headers(model, &api_key, options)?;
    let mut client_builder = crate::api::http_client::adapter_client_builder(
        options.and_then(|options| options.env.as_ref()),
        &url,
    )?;
    if let Some(timeout_ms) = options.and_then(|options| options.timeout_ms) {
        client_builder = client_builder.timeout(std::time::Duration::from_millis(timeout_ms));
    }
    let client = client_builder.build().map_err(|error| error.to_string())?;

    let response = retry_provider_request(
        || {
            let request = client.post(&url).headers(header_map.clone()).json(&params);
            let signal = options.and_then(|options| options.signal.clone());
            let fetch = options.and_then(|options| options.fetch.clone());
            async move {
                let result =
                    send_provider_request(request, fetch.as_ref(), signal.as_ref(), None).await;
                match result {
                    Ok(response) => {
                        let status = response.status();
                        if status.is_success() {
                            Ok(response)
                        } else {
                            let status = status.as_u16();
                            let response_headers = headers_to_record(response.headers());
                            let body = response.text().await.unwrap_or_default();
                            let normalized = NormalizedProviderError::new(
                                Some(status),
                                Some(body),
                                format!("Request failed with status {status}"),
                            );
                            Err(ProviderErrorInfo {
                                status: Some(status),
                                headers: Some(response_headers),
                                message: format_provider_error(&normalized, None),
                            })
                        }
                    }
                    Err(error) => Err(error.into_provider_error_info()),
                }
            }
        },
        ProviderRetryOptions {
            // Image generation is billed per completed image, so default to
            // no automatic retries.
            max_retries: Some(options.and_then(|options| options.max_retries).unwrap_or(0)),
            max_retry_delay_ms: options.and_then(|options| options.max_retry_delay_ms),
            on_error_response: crate::utils::on_error_response::images_error_callback(
                options.and_then(|options| options.on_response.as_ref()),
                model,
            ),
            ..Default::default()
        },
        options.and_then(|options| options.signal.as_ref()),
    )
    .await
    .map_err(|error| error.message())?;

    if let Some(on_response) = options.and_then(|options| options.on_response.as_ref()) {
        on_response(
            crate::types::ProviderResponse {
                status: response.status().as_u16(),
                headers: headers_to_record(response.headers()),
            },
            model,
        )
        .await;
    }

    let body_fut = response.text();
    let body = match options.and_then(|options| options.signal.as_ref()) {
        Some(signal) => {
            tokio::select! {
                body = body_fut => body,
                () = signal.cancelled() => {
                    return Err("Request was aborted".to_owned());
                }
            }
        }
        None => body_fut.await,
    }
    .map_err(|error| crate::utils::transport_error::format_reqwest_error(&error))?;
    let parsed: Value = serde_json::from_str(&body).map_err(|error| error.to_string())?;
    parse_response(&parsed, model, output);
    Ok(())
}

/// `buildParams`: `{model, prompt, response_format: "b64_json",
/// aspect_ratio?, resolution?, input_references?}`. Multiple text parts join
/// with `\n\n` and trim; an empty prompt is an error.
fn build_params(
    model: &ImagesModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
) -> Result<Value, String> {
    let mut prompt_parts = Vec::new();
    let mut input_references = Vec::new();
    for item in &context.input {
        match item {
            crate::types::ImagesInputContent::Text(text) => {
                prompt_parts.push(sanitize_surrogates(&text.text));
            }
            crate::types::ImagesInputContent::Image(image) => {
                input_references.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image.mime_type, image.data)
                    }
                }));
            }
        }
    }
    let prompt = prompt_parts.join("\n\n").trim().to_owned();
    if prompt.is_empty() {
        return Err("Image generation request requires a text prompt".to_owned());
    }
    let mut body = json!({
        "model": model.id,
        "prompt": prompt,
        "response_format": "b64_json",
    });
    if let Some(aspect_ratio) = options.and_then(|options| options.aspect_ratio.clone()) {
        body["aspect_ratio"] = json!(aspect_ratio);
    }
    if let Some(size) = options.and_then(|options| options.size.clone()) {
        body["resolution"] = json!(size);
    }
    if !input_references.is_empty() {
        body["input_references"] = Value::Array(input_references);
    }
    Ok(body)
}

/// `parseResponse`: usage (direct `cost` accepted without `is_byok`), then
/// `body.error`, then `data[]` `b64_json` entries (data URLs or base64 with a
/// required non-empty `media_type`).
fn parse_response(parsed: &Value, model: &ImagesModel, output: &mut AssistantImages) {
    let Some(body) = parsed.as_object() else {
        fail_image_result(output, "Provider returned an unexpected response");
        return;
    };
    if let Some(raw_usage) = body.get("usage")
        && let Some(usage) = parse_openrouter_image_usage(raw_usage, &model.cost, true)
    {
        output.usage = Some(usage);
    }
    if let Some(error) = parse_openrouter_error(body.get("error")) {
        fail_image_result(output, error);
        return;
    }
    let Some(data) = body.get("data").and_then(Value::as_array) else {
        fail_image_result(output, "Provider returned no images");
        return;
    };
    if data.is_empty() {
        fail_image_result(output, "Provider returned no images");
        return;
    }
    let mut images = Vec::new();
    for item in data {
        let Some(item) = item.as_object() else {
            continue;
        };
        let Some(b64_json) = item
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty())
        else {
            continue;
        };
        if let Some((mime_type, data)) = parse_data_url(b64_json) {
            images.push(ImagesOutputContent::Image(ImageContent { mime_type, data }));
            continue;
        }
        // OpenRouter omits `media_type` when it cannot determine the format;
        // guessing one would mislabel the image.
        let mime_type = item
            .get("media_type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if mime_type.is_empty() {
            fail_image_result(output, "Provider returned an image without a media type");
            return;
        }
        images.push(ImagesOutputContent::Image(ImageContent {
            mime_type: mime_type.to_owned(),
            data: b64_json.to_owned(),
        }));
    }
    if images.is_empty() {
        fail_image_result(output, "Provider returned no inline image data");
        return;
    }
    output.output = images;
}

/// `createClient` default headers: the model's static headers overlaid by the
/// request headers (`{ ...model.headers, ...options.headers }`, `None`
/// suppresses), plus `Authorization`/`Content-Type` defaults.
fn build_client_headers(
    model: &ImagesModel,
    api_key: &str,
    options: Option<&ImagesOptions>,
) -> Result<reqwest::header::HeaderMap, String> {
    let model_headers: Option<ProviderHeaders> = model.headers.as_ref().map(|headers| {
        headers
            .iter()
            .map(|(key, value)| (key.clone(), Some(value.clone())))
            .collect()
    });
    let merged = crate::utils::headers::merge_headers_chain(&[
        Some(crate::utils::identity::get_identity_headers(
            model.into(),
            options.and_then(|options| options.identity.as_ref()),
        )),
        model_headers,
        options.and_then(|options| options.headers.clone()),
    ]);
    let mut map = reqwest::header::HeaderMap::new();
    map.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|error| format!("Invalid api key header: {error}"))?,
    );
    map.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    let request_headers = provider_headers_to_header_map(&merged)?;
    for (name, value) in &request_headers {
        map.insert(name, value.clone());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ImagesApiKind, ImagesInputContent, ImagesOutputModality, InputModality, ModelCost,
        ModelCostRates, TextContent,
    };

    fn model() -> ImagesModel {
        ImagesModel {
            id: "black-forest-labs/flux-3-image".to_owned(),
            name: "FLUX 3 Image".to_owned(),
            api: ImagesApiKind::from(ImagesApiKind::OPENROUTER_IMAGES),
            provider: "openrouter".to_owned(),
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            input: vec![InputModality::Text, InputModality::Image],
            output: vec![ImagesOutputModality::Image],
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: None,
                image_output: None,
            },
            headers: None,
        }
    }

    fn sample_output() -> AssistantImages {
        AssistantImages {
            api: ImagesApiKind::from(ImagesApiKind::OPENROUTER_IMAGES),
            provider: "openrouter".to_owned(),
            model: "m".to_owned(),
            output: Vec::new(),
            response_id: None,
            usage: None,
            stop_reason: ImagesStopReason::Stop,
            error_message: None,
            timestamp: 0,
        }
    }

    #[test]
    fn build_params_joins_prompts_and_input_references() {
        let model = model();
        let context = ImagesContext {
            input: vec![
                ImagesInputContent::Text(TextContent {
                    text: "Generate a dog".to_owned(),
                    text_signature: None,
                }),
                ImagesInputContent::Image(ImageContent {
                    mime_type: "image/jpeg".to_owned(),
                    data: "/9j/4AAQ".to_owned(),
                }),
            ],
        };
        let options = ImagesOptions {
            aspect_ratio: Some("16:9".to_owned()),
            size: Some("2K".to_owned()),
            ..Default::default()
        };
        let params = build_params(&model, &context, Some(&options)).expect("params");
        assert_eq!(params["model"], json!("black-forest-labs/flux-3-image"));
        assert_eq!(params["prompt"], json!("Generate a dog"));
        assert_eq!(params["response_format"], json!("b64_json"));
        assert_eq!(params["aspect_ratio"], json!("16:9"));
        assert_eq!(params["resolution"], json!("2K"));
        assert_eq!(
            params["input_references"],
            json!([{
                "type": "image_url",
                "image_url": {"url": "data:image/jpeg;base64,/9j/4AAQ"}
            }])
        );
    }

    #[test]
    fn build_params_requires_a_text_prompt() {
        let model = model();
        let context = ImagesContext {
            input: vec![ImagesInputContent::Text(TextContent {
                text: "   ".to_owned(),
                text_signature: None,
            })],
        };
        let error = build_params(&model, &context, None).expect_err("empty prompt");
        assert_eq!(error, "Image generation request requires a text prompt");
    }

    #[test]
    fn parse_response_reads_inline_images_and_direct_cost() {
        let model = model();
        let mut output = sample_output();
        parse_response(
            &json!({
                "created": 1790885807,
                "data": [{"b64_json": "ZmFrZS1wbmc=", "media_type": "image/png"}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 4175, "total_tokens": 4187, "cost": 0.041}
            }),
            &model,
            &mut output,
        );
        assert_eq!(output.stop_reason, ImagesStopReason::Stop);
        assert_eq!(
            output.output,
            vec![ImagesOutputContent::Image(ImageContent {
                mime_type: "image/png".to_owned(),
                data: "ZmFrZS1wbmc=".to_owned(),
            })]
        );
        let usage = output.usage.expect("usage");
        assert_eq!(usage.input, 12);
        assert_eq!(usage.output, 4175);
        assert_eq!(usage.total_tokens, 4187);
        assert_eq!(usage.cost.total, 0.041);
        assert_eq!(usage.cost.total_from_provider, Some(true));
        assert_eq!(usage.image_output, None);
    }

    #[test]
    fn parse_response_rejects_missing_media_type() {
        let model = model();
        let mut output = sample_output();
        parse_response(
            &json!({
                "created": 1,
                "data": [
                    {"b64_json": "ZmFrZS1wbmc=", "media_type": "image/png"},
                    {"b64_json": "ZmFrZS1wbmc="}
                ]
            }),
            &model,
            &mut output,
        );
        assert_eq!(output.stop_reason, ImagesStopReason::Error);
        assert_eq!(
            output.error_message.as_deref(),
            Some("Provider returned an image without a media type")
        );
        assert!(output.output.is_empty());
    }

    #[test]
    fn parse_response_handles_empty_data_and_error() {
        let model = model();
        let mut output = sample_output();
        parse_response(&json!({"data": []}), &model, &mut output);
        assert_eq!(
            output.error_message.as_deref(),
            Some("Provider returned no images")
        );

        let mut output = sample_output();
        parse_response(
            &json!({"error": {"message": "Resolution not supported"}, "data": []}),
            &model,
            &mut output,
        );
        assert_eq!(
            output.error_message.as_deref(),
            Some("Resolution not supported")
        );
    }

    #[test]
    fn parse_response_accepts_data_url_items() {
        let model = model();
        let mut output = sample_output();
        parse_response(
            &json!({"data": [{"b64_json": "data:image/webp;base64,UklGRg=="}]}),
            &model,
            &mut output,
        );
        assert_eq!(
            output.output,
            vec![ImagesOutputContent::Image(ImageContent {
                mime_type: "image/webp".to_owned(),
                data: "UklGRg==".to_owned(),
            })]
        );
    }
}
