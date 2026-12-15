//! Port of `packages/ai/src/api/openrouter-chat-images.ts` @ pi v1.10.0
//! (23b38e60).
//!
//! OpenRouter image generation over the chat-completions endpoint
//! (`POST {baseUrl}/chat/completions`, **non-streaming**, `modalities:
//! ["image"] | ["image", "text"]`). Images come back as `data:` URLs in the
//! message's `images` array; the text part is the message content.
//!
//! v1.10.0 (#12407 / `9a8156376`): the chat-completions protocol was renamed
//! from `openrouter-images` to `openrouter-chat-images`; `openrouter-images`
//! now names the dedicated `POST /images` endpoint in
//! [`super::openrouter_images`]. Image generation is billed per completed
//! image, so retries default to 0.
//!
//! Contract: **never rejects** — every failure (missing api key, transport
//! error, HTTP error, malformed response) is returned as an `AssistantImages`
//! with `stopReason: "error"` (or `"aborted"` when the signal fired) and a
//! formatted `errorMessage`. `openrouter-chat-images.lazy.ts` is a
//! code-splitting shim; Rust links statically, so [`OpenRouterChatImages`] is
//! always available and no lazy-load error path exists (see D-036).
//!
//! Intentional differences (deviation D-036):
//! - reqwest direct instead of the `openai` SDK: no SDK user-agent /
//!   stainless telemetry headers, no SDK-level retries (the shared
//!   `retry_provider_request` helper drives retries), timeout via a reqwest
//!   client timeout, cancellation via `CancellationToken` raced against the
//!   request send.
//! - Error text follows the crate's openai-completions convention (D-005):
//!   `"Request failed with status {status}: {body}"` composed via
//!   [`NormalizedProviderError`], instead of the SDK's parsed
//!   `error.message`.
//! - The `modalities`/`messages` request body is built as wire JSON
//!   (`serde_json::Value`), so `on_payload` sees exactly the wire shape.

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
    ImagesOutputContent, ImagesOutputModality, ImagesStopReason, ProviderHeaders,
    ProviderImageGenerator, TextContent,
};
use crate::utils::custom_fetch::send_provider_request;
use crate::utils::error_body::{NormalizedProviderError, format_provider_error};
use crate::utils::headers::{headers_to_record, provider_headers_to_header_map};
use crate::utils::provider_retry::{
    ProviderErrorInfo, ProviderRetryOptions, retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;

/// The openrouter-chat-images api implementation (unit struct; stateless).
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouterChatImages;

impl ProviderImages for OpenRouterChatImages {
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

/// `openrouterChatImagesApi()` (`api/openrouter-chat-images.lazy.ts`): the
/// `ProviderImages` value handed to `createImagesProvider`.
pub fn openrouter_chat_images_api() -> Arc<dyn ProviderImages> {
    Arc::new(OpenRouterChatImages)
}

/// The schema-v6 unified runtime adapter (V16-07 FR-G): maps the unified
/// `ImageModel` onto the legacy subsystem model, then reuses the same wire
/// implementation. Auth/baseUrl/headers are applied by `Models::generate_images`
/// before the call.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouterChatImagesV6;

impl ProviderImageGenerator for OpenRouterChatImagesV6 {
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

/// `openrouterChatImagesV6Api()` — the unified-runtime image implementation.
pub fn openrouter_chat_images_v6_api() -> Arc<dyn ProviderImageGenerator> {
    Arc::new(OpenRouterChatImagesV6)
}

/// `generateImages` (openrouter-chat-images): never rejects.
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

    let mut params = build_params(model, context, options);
    if let Some(on_payload) = options.and_then(|options| options.on_payload.as_ref())
        && let Some(next_params) = on_payload(params.clone(), model).await
    {
        params = next_params;
    }

    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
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
                // 027a58479 (R2.7.4): per-request custom fetch channel; `None`
                // keeps the reqwest default path unchanged. Image generation
                // is a non-streaming one-shot POST, so the total client
                // timeout set above stays the right semantics; no extra
                // headers budget is needed.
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
            // v1.6.1 (#12376): failed attempts reach `onResponse` too.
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

    // Race the body read against the abort signal — upstream hands the
    // signal to fetch, so cancellation interrupts the in-flight body read; a
    // bare `.text().await` would otherwise stall until the optional total
    // timeout (unbounded when unset).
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

    let Some(parsed_object) = parsed.as_object() else {
        fail_image_result(output, "Provider returned an unexpected response");
        return Ok(());
    };

    if let Some(response_id) = parsed_object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        output.response_id = Some(response_id.to_owned());
    }
    if let Some(raw_usage) = parsed_object.get("usage")
        && let Some(usage) = parse_openrouter_image_usage(raw_usage, &model.cost, false)
    {
        output.usage = Some(usage);
    }

    let choice = parsed_object
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(Value::as_object);
    let Some(choice) = choice else {
        fail_image_result(
            output,
            parse_openrouter_error(parsed_object.get("error"))
                .unwrap_or_else(|| "Provider returned no choices".to_owned()),
        );
        return Ok(());
    };

    if let Some(error) = parse_openrouter_error(choice.get("error"))
        .or_else(|| parse_openrouter_error(parsed_object.get("error")))
    {
        fail_image_result(output, error);
        return Ok(());
    }

    if let Some(finish_reason) = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|reason| *reason != "stop" && *reason != "end")
    {
        let native_reason = choice
            .get("native_finish_reason")
            .and_then(Value::as_str)
            .filter(|native| !native.is_empty());
        fail_image_result(
            output,
            match native_reason {
                Some(native) if native != finish_reason => {
                    format!(
                        "Provider finish_reason: {finish_reason} (native_finish_reason: {native})"
                    )
                }
                _ => format!("Provider finish_reason: {finish_reason}"),
            },
        );
        return Ok(());
    }

    let message = choice.get("message").and_then(Value::as_object);
    if let Some(content) = message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())
    {
        output.output.push(ImagesOutputContent::Text(TextContent {
            text: content.to_owned(),
            text_signature: None,
        }));
    }

    if let Some(images) = message
        .and_then(|message| message.get("images"))
        .and_then(Value::as_array)
    {
        for image in images {
            let Some(image) = image.as_object() else {
                continue;
            };
            let image_url = match image.get("image_url") {
                Some(Value::String(url)) => Some(url.as_str()),
                Some(Value::Object(object)) => object.get("url").and_then(Value::as_str),
                _ => None,
            };
            let Some(image_url) = image_url else {
                continue;
            };
            if let Some((mime_type, data)) = parse_data_url(image_url) {
                output
                    .output
                    .push(ImagesOutputContent::Image(ImageContent { mime_type, data }));
            }
        }
    }

    Ok(())
}

/// `createClient` default headers: the model's static headers overlaid by the
/// request headers (`{ ...model.headers, ...options.headers }`, `None`
/// suppresses), plus `Authorization`/`Content-Type` defaults the SDK would
/// send. Request headers win over the defaults (can override them).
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

/// `buildChatParams`: `OpenRouterImagesCreateParams` as wire JSON — a single
/// `user` message whose content maps text → `{type:"text"}` and image →
/// `{type:"image_url", image_url:{url: "data:<mime>;base64,<data>"}}`,
/// `stream: false`, and `modalities: ["image"]` plus `"text"` when the model
/// supports text output.
fn build_params(
    model: &ImagesModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
) -> Value {
    let content: Vec<Value> = context
        .input
        .iter()
        .map(|item| match item {
            crate::types::ImagesInputContent::Text(text) => {
                json!({ "type": "text", "text": sanitize_surrogates(&text.text) })
            }
            crate::types::ImagesInputContent::Image(image) => json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", image.mime_type, image.data) }
            }),
        })
        .collect();
    let modalities = if model.output.contains(&ImagesOutputModality::Text) {
        vec!["image", "text"]
    } else {
        vec!["image"]
    };
    // v1.7.0: ImagesOptions.aspectRatio/size forward to `image_config`.
    let mut image_config = serde_json::Map::new();
    if let Some(aspect_ratio) = options.and_then(|options| options.aspect_ratio.clone()) {
        image_config.insert("aspect_ratio".to_owned(), json!(aspect_ratio));
    }
    if let Some(size) = options.and_then(|options| options.size.clone()) {
        image_config.insert("image_size".to_owned(), json!(size));
    }
    let mut body = json!({
        "model": model.id,
        "messages": [ { "role": "user", "content": content } ],
        "stream": false,
        "modalities": modalities,
    });
    if !image_config.is_empty() {
        body["image_config"] = Value::Object(image_config);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ImagesApiKind, ImagesInputContent, InputModality, ModelCost, ModelCostRates,
    };

    fn model(output: Vec<ImagesOutputModality>) -> ImagesModel {
        ImagesModel {
            id: "google/gemini-3.1-flash-image-preview".to_owned(),
            name: "Gemini 3.1 Flash Image Preview".to_owned(),
            api: ImagesApiKind::from(ImagesApiKind::OPENROUTER_CHAT_IMAGES),
            provider: "openrouter".to_owned(),
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            input: vec![InputModality::Text, InputModality::Image],
            output,
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.5,
                    output: 3.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: None,
                image_output: None,
            },
            headers: None,
        }
    }

    #[test]
    fn build_params_text_only_input() {
        let model = model(vec![
            ImagesOutputModality::Image,
            ImagesOutputModality::Text,
        ]);
        let context = ImagesContext {
            input: vec![ImagesInputContent::Text(TextContent {
                text: "Generate a dog".to_owned(),
                text_signature: None,
            })],
        };
        let params = build_params(&model, &context, None);
        assert_eq!(params["stream"], json!(false));
        assert_eq!(
            params["model"],
            json!("google/gemini-3.1-flash-image-preview")
        );
        assert_eq!(params["modalities"], json!(["image", "text"]));
        assert_eq!(params["messages"][0]["role"], json!("user"));
        assert_eq!(
            params["messages"][0]["content"][0],
            json!({ "type": "text", "text": "Generate a dog" })
        );
    }

    #[test]
    fn build_params_image_input_and_image_only_output() {
        let model = model(vec![ImagesOutputModality::Image]);
        let context = ImagesContext {
            input: vec![ImagesInputContent::Image(ImageContent {
                data: "ZmFrZS1wbmc=".to_owned(),
                mime_type: "image/png".to_owned(),
            })],
        };
        let params = build_params(&model, &context, None);
        assert_eq!(params["modalities"], json!(["image"]));
        assert_eq!(
            params["messages"][0]["content"][0],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,ZmFrZS1wbmc=" }
            })
        );
    }

    #[test]
    fn build_params_forwards_aspect_ratio_and_size() {
        let model = model(vec![ImagesOutputModality::Image]);
        let context = ImagesContext {
            input: vec![ImagesInputContent::Text(TextContent {
                text: "a fox".to_owned(),
                text_signature: None,
            })],
        };
        let options = ImagesOptions {
            aspect_ratio: Some("16:9".to_owned()),
            size: Some("2K".to_owned()),
            ..Default::default()
        };
        let params = build_params(&model, &context, Some(&options));
        assert_eq!(
            params["image_config"],
            json!({"aspect_ratio": "16:9", "image_size": "2K"})
        );
        let params = build_params(&model, &context, None);
        assert!(params.get("image_config").is_none());
    }

    #[test]
    fn api_kind_is_chat_images() {
        assert_eq!(
            ImagesApiKind::OPENROUTER_CHAT_IMAGES,
            "openrouter-chat-images"
        );
        assert_eq!(
            model(vec![ImagesOutputModality::Image]).api.as_str(),
            "openrouter-chat-images"
        );
    }
}
