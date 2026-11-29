//! Port of `packages/ai/src/api/pi-image.ts` @ pi v1.7.0 (`fb0fe823`).
//!
//! The `pi-image` API: pi's own image-generation protocol sent directly to a
//! backend. The request is a single POST of `{ model, context, options }` to
//! `<baseUrl>/image`, and a `200 OK` response is a completed
//! `{ output, usage?, responseId? }` JSON object. Errors use non-2xx HTTP
//! statuses with the `{ error: { message, code?, details? } }` envelope,
//! matching `pi-messages` and `pi-decision`. Used by the Radius gateway
//! provider.
//!
//! Contract: **never rejects** — every failure is returned as an
//! `AssistantImages` with `stopReason: "error"` (or `"aborted"` when the
//! signal fired) and a formatted `errorMessage`.
//!
//! Intentional differences: `pi-image.lazy.ts` is a code-splitting shim; Rust
//! links statically, so [`PiImage`] is always available.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Map, Value, json};
use url::Url;

use crate::images::images_models::{ProviderImages, now_ms};
use crate::types::{
    AssistantImages, ImageContent, ImageModel, ImagesApiKind, ImagesContext, ImagesInputContent,
    ImagesModel, ImagesOptions, ImagesOutputContent, ImagesStopReason, ProviderHeaders,
    ProviderImageGenerator, TextContent,
};
use crate::utils::custom_fetch::send_provider_request;
use crate::utils::error_body::{NormalizedProviderError, format_provider_error};
use crate::utils::headers::{
    headers_to_record, merge_headers_chain, provider_headers_to_header_map,
};
use crate::utils::identity::get_identity_headers;
use crate::utils::provider_retry::{
    ProviderErrorInfo, ProviderRetryOptions, retry_provider_request,
};

const LABEL: &str = "Pi Image";

/// `PiImageOptions extends ImagesOptions`: the optional session id is carried
/// on [`ImagesOptions::session_id`].
pub type PiImageOptions = ImagesOptions;

/// The pi-image api implementation (unit struct; stateless).
#[derive(Debug, Clone, Copy, Default)]
pub struct PiImage;

impl ProviderImages for PiImage {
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

/// `piImageApi()` (`api/pi-image.lazy.ts`): the `ProviderImages` value handed
/// to the provider.
pub fn pi_image_api() -> Arc<dyn ProviderImages> {
    Arc::new(PiImage)
}

/// The schema-v6 unified runtime adapter: maps the unified `ImageModel` onto
/// the legacy subsystem model, then reuses the same wire implementation.
#[derive(Debug, Clone, Copy, Default)]
pub struct PiImageV6;

impl ProviderImageGenerator for PiImageV6 {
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

/// `piImageV6Api()` — the unified-runtime image implementation.
pub fn pi_image_v6_api() -> Arc<dyn ProviderImageGenerator> {
    Arc::new(PiImageV6)
}

fn images_model_from_v6(model: &ImageModel) -> ImagesModel {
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

fn parse_output(value: Option<&Value>) -> Result<Vec<ImagesOutputContent>, String> {
    let blocks = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{LABEL} returned an unexpected response"))?;
    let mut output = Vec::with_capacity(blocks.len());
    for (index, block) in blocks.iter().enumerate() {
        let Some(object) = block.as_object() else {
            return Err(format!(
                "{LABEL} returned an invalid output block at index {index}"
            ));
        };
        match object.get("type").and_then(Value::as_str) {
            Some("text") => {
                let Some(text) = object.get("text").and_then(Value::as_str) else {
                    return Err(format!(
                        "{LABEL} returned an invalid text block at index {index}"
                    ));
                };
                output.push(ImagesOutputContent::Text(TextContent {
                    text: text.to_owned(),
                    text_signature: None,
                }));
            }
            Some("image") => {
                let data = object.get("data").and_then(Value::as_str).unwrap_or("");
                let mime_type = object.get("mimeType").and_then(Value::as_str).unwrap_or("");
                if data.is_empty() || mime_type.is_empty() {
                    return Err(format!(
                        "{LABEL} returned an invalid image block at index {index}"
                    ));
                }
                output.push(ImagesOutputContent::Image(ImageContent {
                    data: data.to_owned(),
                    mime_type: mime_type.to_owned(),
                }));
            }
            _ => {
                return Err(format!(
                    "{LABEL} returned an unknown output block type at index {index}"
                ));
            }
        }
    }
    Ok(output)
}

/// Image generation through pi's canonical `POST <baseUrl>/image` protocol.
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
        output.output.clear();
        output.stop_reason = if aborted {
            ImagesStopReason::Aborted
        } else {
            ImagesStopReason::Error
        };
        output.error_message = Some(message);
    }
    output
}

fn request_headers(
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
    let merged = merge_headers_chain(&[
        Some(get_identity_headers(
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
    for (name, value) in provider_headers_to_header_map(&merged)?.iter() {
        map.insert(name, value.clone());
    }
    Ok(map)
}

async fn generate_images_inner(
    model: &ImagesModel,
    context: &ImagesContext,
    options: Option<&ImagesOptions>,
    output: &mut AssistantImages,
) -> Result<(), String> {
    if model.api.as_str() != ImagesApiKind::PI_IMAGE {
        return Err(format!("Unsupported image API: {}", model.api));
    }
    let Some(api_key) = options.and_then(|options| options.api_key.clone()) else {
        return Err(format!("No API key for provider: {}", model.provider));
    };
    let has_input_images = context
        .input
        .iter()
        .any(|item| matches!(item, ImagesInputContent::Image(_)));
    if has_input_images && !model.input.contains(&crate::types::InputModality::Image) {
        return Err(format!(
            "{LABEL} model {} does not support image input",
            model.id
        ));
    }

    let mut wire_options = Map::new();
    if let Some(aspect_ratio) = options.and_then(|options| options.aspect_ratio.clone()) {
        wire_options.insert("aspectRatio".to_owned(), json!(aspect_ratio));
    }
    if let Some(size) = options.and_then(|options| options.size.clone()) {
        wire_options.insert("size".to_owned(), json!(size));
    }
    if let Some(session_id) = options.and_then(|options| options.session_id.clone()) {
        wire_options.insert("sessionId".to_owned(), json!(session_id));
    }
    if let Some(metadata) = options.and_then(|options| options.metadata.clone()) {
        wire_options.insert("metadata".to_owned(), Value::Object(metadata));
    }
    let mut body = Map::new();
    body.insert("model".to_owned(), json!(model.id));
    body.insert(
        "context".to_owned(),
        json!({"input": serde_json::to_value(&context.input).unwrap_or(Value::Null)}),
    );
    if !wire_options.is_empty() {
        body.insert("options".to_owned(), Value::Object(wire_options));
    }
    let mut body = Value::Object(body);
    if let Some(on_payload) = options.and_then(|options| options.on_payload.as_ref())
        && let Some(next) = on_payload(body.clone(), model).await
    {
        body = next;
    }

    let url = Url::parse(&format!("{}/image", model.base_url.trim_end_matches('/')))
        .map_err(|error| format!("{LABEL} returned an unexpected response: {error}"))?;
    let headers = request_headers(model, &api_key, options)?;
    let mut client_builder = crate::api::http_client::adapter_client_builder(
        options.and_then(|options| options.env.as_ref()),
        url.as_str(),
    )?;
    if let Some(timeout_ms) = options.and_then(|options| options.timeout_ms) {
        client_builder = client_builder.timeout(std::time::Duration::from_millis(timeout_ms));
    }
    let client = client_builder.build().map_err(|error| error.to_string())?;

    let response = retry_provider_request(
        || {
            let request = client
                .post(url.clone())
                .headers(headers.clone())
                .json(&body);
            let signal = options.and_then(|options| options.signal.clone());
            let fetch = options.and_then(|options| options.fetch.clone());
            async move {
                let result =
                    send_provider_request(request, fetch.as_ref(), signal.as_ref(), None).await;
                match result {
                    Ok(response) => {
                        let status = response.status();
                        let response_meta = crate::types::ProviderResponse {
                            status: status.as_u16(),
                            headers: headers_to_record(response.headers()),
                        };
                        // v1.6.1 (#12376): report every response, including
                        // error responses and each retried attempt, before the
                        // body is read.
                        if let Some(on_response) = options.and_then(|o| o.on_response.as_ref()) {
                            on_response(response_meta, model).await;
                        }
                        if status.is_success() {
                            Ok(response)
                        } else {
                            let status = status.as_u16();
                            let response_headers = headers_to_record(response.headers());
                            let body = response.text().await.unwrap_or_default();
                            let normalized = NormalizedProviderError::new(
                                Some(status),
                                Some(body),
                                format!("{LABEL} returned {status}"),
                            );
                            Err(ProviderErrorInfo {
                                status: Some(status),
                                headers: Some(response_headers),
                                message: format_provider_error(
                                    &normalized,
                                    Some(&format!("{LABEL} error")),
                                ),
                            })
                        }
                    }
                    Err(error) => Err(error.into_provider_error_info()),
                }
            }
        },
        ProviderRetryOptions {
            max_retries: options.and_then(|options| options.max_retries).or(Some(2)),
            max_retry_delay_ms: options.and_then(|options| options.max_retry_delay_ms),
            ..Default::default()
        },
        options.and_then(|options| options.signal.as_ref()),
    )
    .await
    .map_err(|error| error.message())?;

    let body_fut = response.text();
    let body = match options.and_then(|options| options.signal.as_ref()) {
        Some(signal) => {
            tokio::select! {
                body = body_fut => body,
                () = signal.cancelled() => return Err("Request was aborted".to_owned()),
            }
        }
        None => body_fut.await,
    }
    .map_err(|error| crate::utils::transport_error::format_reqwest_error(&error))?;
    let parsed: Value = serde_json::from_str(&body)
        .map_err(|error| format!("{LABEL} returned an unexpected response: {error}"))?;
    if !parsed.is_object() {
        return Err(format!("{LABEL} returned an unexpected response"));
    }
    if let Some(response_id) = parsed
        .get("responseId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        output.response_id = Some(response_id.to_owned());
    }
    output.usage = crate::api::json_request::parse_pi_usage(parsed.get("usage"), &model.cost);
    output.output = parse_output(parsed.get("output"))?;
    Ok(())
}
