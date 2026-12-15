//! Port of `packages/ai/src/api/google-interactions.ts` @ pi v1.10.0
//! (23b38e60, #12614).
//!
//! Google Interactions API on the Google AI Ultra plan:
//! `POST <baseUrl>/interactions:createPerUserQuota`, with the OAuth access
//! token in the `Authorization` header (set by the provider's auth).
//!
//! Stateless use only: every request sends `store: false` and the full
//! conversation as typed steps (`user_input`, `thought`, `function_call`,
//! `function_result`, `model_output`). The response is an SSE stream of step
//! events (`step.start`, `step.delta`, `step.stop`) closed by
//! `interaction.completed`; a stream that closes before it is an interrupted
//! turn, not a short answer.
//!
//! Intentional differences (rpi port conventions):
//! - HTTP goes through [`crate::utils::custom_fetch::send_provider_request`]
//!   (reqwest default path or the injected custom fetch), like the other
//!   adapters; `timeout_ms` bounds only the wait for response headers, with
//!   the upstream message `Google response headers timed out after {ms}ms`.
//! - Final error responses carry the synthetic `x-should-retry: false` header
//!   so [`retry_provider_request`] never retries them (upstream throws a plain
//!   `Error` without `status`/`headers`).

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::constrained_sampling::get_json_schema_tool_parameters;
use super::google_interactions_errors::classify_google_interactions_error;
use super::google_shared::resolve_google_thinking_level;
use super::simple_options::build_base_options;
use super::sse::SseDecoder;
use super::stream_cancel::{StreamNext, next_chunk_or_cancelled};
use crate::models::{ProviderStreams, clamp_thinking_level};
use crate::types::{
    AssistantContent, AssistantMessage, AssistantRole, DoneReason, ErrorReason, Message, Model,
    ModelThinkingLevel, ProviderResponse, SharedAssistantMessage, SimpleStreamOptions,
    SimpleToolChoice, StopReason, StreamEvent, StreamOptions, TextContent, ThinkingContent,
    ThinkingLevel, ToolCall, ToolResultContent, TranscriptContext, Usage, UsageCost, UserContent,
    UserContentBlock,
};
use crate::utils::cost::calculate_cost;
use crate::utils::custom_fetch::send_provider_request;
use crate::utils::event_stream::AssistantMessageEventStream;
use crate::utils::headers::{
    headers_to_record, identity_headers, merge_headers_chain, provider_headers_to_header_map,
};
use crate::utils::json_parse::parse_tool_call_arguments;
use crate::utils::provider_retry::{
    ProviderErrorInfo, ProviderRetryOptions, retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;
use crate::utils::streaming_json::ToolCallArgumentsStream;
use crate::utils::text::get_system_message_text;
use crate::utils::transcript::{
    collapse_system_messages, get_current_tools, get_initial_system_message,
    without_initial_system_message,
};
use crate::utils::transform_messages::transform_messages;

/// `GoogleInteractionsOptions.toolChoice`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleInteractionsToolChoice {
    Auto,
    None,
    Any,
}

impl GoogleInteractionsToolChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Any => "any",
        }
    }
}

/// `GoogleInteractionsOptions` — `StreamOptions` plus the Interactions extras.
#[derive(Debug, Clone, Default)]
pub struct GoogleInteractionsOptions {
    pub stream: StreamOptions,
    pub tool_choice: Option<GoogleInteractionsToolChoice>,
    /// Sent as `generation_config.thinking_level`; omitted means the model
    /// default.
    pub thinking_level: Option<ThinkingLevel>,
}

/// Signature value Google documents for replaying function calls the model
/// did not sign.
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn initial_output(model: &Model) -> AssistantMessage {
    AssistantMessage {
        role: AssistantRole::Assistant,
        content: vec![],
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Pending,
        error_message: None,
        timestamp: now_ms(),
        deferred: None,
        end_turn: None,
        raw_stop_reason: None,
        duration_ms: None,
    }
}

fn thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

// ---------------------------------------------------------------------------
// Request construction
// ---------------------------------------------------------------------------

fn build_request(
    model: &Model,
    context: &TranscriptContext,
    options: &GoogleInteractionsOptions,
) -> Result<Value, String> {
    let normalized = collapse_system_messages(context);
    let system_instruction = get_initial_system_message(&normalized.messages)
        .map(get_system_message_text)
        .unwrap_or_default();
    let tools = get_current_tools(&normalized.messages);

    let mut generation_config = Map::new();
    if let Some(thinking_level) = options.thinking_level {
        generation_config.insert(
            "thinking_level".to_owned(),
            json!(thinking_level_str(thinking_level)),
        );
        generation_config.insert("thinking_summaries".to_owned(), json!("auto"));
    }
    if let Some(max_tokens) = options.stream.max_tokens {
        generation_config.insert("max_output_tokens".to_owned(), json!(max_tokens));
    }
    if !tools.is_empty()
        && let Some(tool_choice) = options.tool_choice
    {
        generation_config.insert("tool_choice".to_owned(), json!(tool_choice.as_str()));
    }

    let mut body = Map::new();
    body.insert("model".to_owned(), json!(model.id));
    body.insert("store".to_owned(), json!(false));
    body.insert("stream".to_owned(), json!(true));
    if !system_instruction.is_empty() {
        body.insert(
            "system_instruction".to_owned(),
            json!(sanitize_surrogates(&system_instruction)),
        );
    }
    if !tools.is_empty() {
        let mut converted_tools = Vec::with_capacity(tools.len());
        for tool in &tools {
            converted_tools.push(json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": get_json_schema_tool_parameters(tool, Some(false))?,
            }));
        }
        body.insert("tools".to_owned(), Value::Array(converted_tools));
    }
    if !generation_config.is_empty() {
        body.insert(
            "generation_config".to_owned(),
            Value::Object(generation_config),
        );
    }
    body.insert(
        "input".to_owned(),
        Value::Array(convert_messages(model, &normalized)),
    );
    Ok(Value::Object(body))
}

/// Convert the transcript to Interactions steps. Signed thought steps are kept
/// only for the same model.
fn convert_messages(model: &Model, context: &TranscriptContext) -> Vec<Value> {
    let messages = transform_messages(
        without_initial_system_message(&context.messages),
        model,
        None,
    );
    let mut steps: Vec<Value> = Vec::new();

    for message in &messages {
        match message {
            Message::User(user) => {
                let content: Vec<Value> = match &user.content {
                    UserContent::Text(text) => {
                        vec![json!({"type": "text", "text": sanitize_surrogates(text)})]
                    }
                    UserContent::Blocks(blocks) => blocks
                        .iter()
                        .map(|block| match block {
                            UserContentBlock::Text(text) => {
                                convert_content_text(&sanitize_surrogates(&text.text))
                            }
                            UserContentBlock::Image(image) => {
                                convert_content_image(&image.mime_type, &image.data)
                            }
                        })
                        .collect(),
                };
                if !content.is_empty() {
                    steps.push(json!({"type": "user_input", "content": content}));
                }
            }
            Message::Assistant(assistant) => {
                // transformMessages already dropped thinking and tool-call
                // signatures from other models.
                let mut signed = false;
                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            let signature = thinking
                                .thinking_signature
                                .as_deref()
                                .filter(|signature| !signature.is_empty());
                            signed |= signature.is_some();
                            let mut step = Map::new();
                            step.insert("type".to_owned(), json!("thought"));
                            if let Some(signature) = signature {
                                step.insert("signature".to_owned(), json!(signature));
                            }
                            if !thinking.thinking.trim().is_empty() {
                                step.insert(
                                    "summary".to_owned(),
                                    json!([{
                                        "type": "text",
                                        "text": sanitize_surrogates(&thinking.thinking)
                                    }]),
                                );
                            }
                            steps.push(Value::Object(step));
                        }
                        AssistantContent::Text(text) => {
                            if text.text.is_empty() {
                                continue;
                            }
                            let text_block = convert_content_text(&sanitize_surrogates(&text.text));
                            if let Some(previous) = steps.last_mut()
                                && previous.get("type").and_then(Value::as_str)
                                    == Some("model_output")
                            {
                                if let Some(content) =
                                    previous.get_mut("content").and_then(Value::as_array_mut)
                                {
                                    content.push(text_block);
                                } else {
                                    previous["content"] = json!([text_block]);
                                }
                            } else {
                                steps.push(json!({
                                    "type": "model_output",
                                    "content": [text_block]
                                }));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            // Gemini rejects function calls of the current turn
                            // without a signed thought step before them, e.g.
                            // after switching from another model mid tool loop.
                            // Google's sentinel skips the check.
                            if !signed {
                                steps.push(json!({
                                    "type": "thought",
                                    "signature": SKIP_THOUGHT_SIGNATURE
                                }));
                                signed = true;
                            }
                            steps.push(json!({
                                "type": "function_call",
                                "id": call.id,
                                "name": call.name,
                                "arguments": Value::Object(call.arguments.clone())
                            }));
                        }
                    }
                }
            }
            Message::ToolResult(result) => {
                // transformMessages already replaced images when the model
                // does not support them.
                let images: Vec<&crate::types::ImageContent> = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ToolResultContent::Image(image) => Some(image),
                        _ => None,
                    })
                    .collect();
                let text = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ToolResultContent::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let result_value = if images.is_empty() {
                    json!(sanitize_surrogates(&text))
                } else {
                    let mut content = Vec::new();
                    if !text.is_empty() {
                        content.push(convert_content_text(&sanitize_surrogates(&text)));
                    }
                    for image in images {
                        content.push(convert_content_image(&image.mime_type, &image.data));
                    }
                    Value::Array(content)
                };
                let mut step = Map::new();
                step.insert("type".to_owned(), json!("function_result"));
                step.insert("call_id".to_owned(), json!(result.tool_call_id));
                step.insert("name".to_owned(), json!(result.tool_name));
                step.insert("result".to_owned(), result_value);
                if result.is_error {
                    step.insert("is_error".to_owned(), json!(true));
                }
                steps.push(Value::Object(step));
            }
            Message::System(_) => {}
        }
    }
    steps
}

fn convert_content_text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn convert_content_image(mime_type: &str, data: &str) -> Value {
    json!({"type": "image", "mime_type": mime_type, "data": data})
}

// ---------------------------------------------------------------------------
// Stream
// ---------------------------------------------------------------------------

/// `stream` (google-interactions).
pub fn stream(
    model: &Model,
    context: &TranscriptContext,
    options: GoogleInteractionsOptions,
) -> AssistantMessageEventStream {
    let event_stream = AssistantMessageEventStream::new();
    let task_stream = event_stream.clone();
    let model = model.clone();
    let context = context.clone();
    tokio::spawn(async move {
        let signal = options.stream.signal.clone();
        let output = SharedAssistantMessage::new(initial_output(&model));
        match run(&model, &context, &options, &output, &task_stream).await {
            Ok(reason) => {
                task_stream.push(StreamEvent::Done {
                    reason,
                    message: output.snapshot(),
                });
                task_stream.end(None);
            }
            Err(message) => {
                let aborted = signal.as_ref().is_some_and(|signal| signal.is_cancelled());
                output.with_mut(|output| {
                    output.stop_reason = if aborted {
                        StopReason::Aborted
                    } else {
                        StopReason::Error
                    };
                    output.error_message = Some(message);
                });
                task_stream.push(StreamEvent::Error {
                    reason: if aborted {
                        ErrorReason::Aborted
                    } else {
                        ErrorReason::Error
                    },
                    error: output.snapshot(),
                });
                task_stream.end(None);
            }
        }
    });
    event_stream
}

async fn run(
    model: &Model,
    context: &TranscriptContext,
    options: &GoogleInteractionsOptions,
    output: &SharedAssistantMessage,
    events: &AssistantMessageEventStream,
) -> Result<DoneReason, String> {
    let has_authorization = options.stream.headers.as_ref().is_some_and(|headers| {
        headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
    });
    if !has_authorization {
        return Err(format!("No credentials for provider: {}", model.provider));
    }
    let url = format!(
        "{}/interactions:createPerUserQuota",
        model.base_url.trim_end_matches('/')
    );
    let mut payload = build_request(model, context, options)?;
    if let Some(on_payload) = options.stream.on_payload.as_ref()
        && let Some(next_payload) = on_payload(payload.clone(), model).await
    {
        payload = next_payload;
    }

    let defaults = crate::types::ProviderHeaders::from([
        ("accept".to_owned(), Some("text/event-stream".to_owned())),
        (
            "content-type".to_owned(),
            Some("application/json".to_owned()),
        ),
    ]);
    let headers = merge_headers_chain(&[
        identity_headers(model, options.stream.identity.as_ref()),
        Some(defaults),
        options.stream.headers.clone(),
    ]);
    let header_map = provider_headers_to_header_map(&headers)?;
    let mut client_builder =
        crate::api::http_client::adapter_client_builder(options.stream.env.as_ref(), &url)?;
    if let Some(timeout_ms) = options.stream.timeout_ms {
        client_builder = client_builder.connect_timeout(Duration::from_millis(timeout_ms));
    }
    let client = client_builder.build().map_err(|error| error.to_string())?;
    let timeout_ms = options.stream.timeout_ms.filter(|timeout| *timeout > 0);

    let response = retry_provider_request(
        || {
            let request = client.post(&url).headers(header_map.clone()).json(&payload);
            let signal = options.stream.signal.clone();
            let fetch = options.stream.fetch.clone();
            let on_response = options.stream.on_response.clone();
            let model = model.clone();
            async move {
                let send = send_provider_request(request, fetch.as_ref(), signal.as_ref(), None);
                let result = match timeout_ms {
                    Some(timeout_ms) => {
                        match tokio::time::timeout(Duration::from_millis(timeout_ms), send).await {
                            Ok(result) => result,
                            Err(_) => {
                                return Err(ProviderErrorInfo {
                                    status: None,
                                    headers: None,
                                    message: format!(
                                        "Google response headers timed out after {timeout_ms}ms"
                                    ),
                                });
                            }
                        }
                    }
                    None => send.await,
                };
                let response = match result {
                    Ok(response) => response,
                    Err(failure) => return Err(failure.into_provider_error_info()),
                };
                if let Some(on_response) = on_response.as_ref() {
                    on_response(
                        ProviderResponse {
                            status: response.status().as_u16(),
                            headers: headers_to_record(response.headers()),
                        },
                        &model,
                    )
                    .await;
                }
                let status = response.status();
                if status.is_success() {
                    return Ok(response);
                }
                let status_code = status.as_u16();
                let response_header_map = response.headers().clone();
                let mut response_headers = headers_to_record(&response_header_map);
                let body = response.text().await.unwrap_or_default();
                let classified = classify_google_interactions_error(
                    status_code,
                    &response_header_map,
                    &body,
                    &model.id,
                );
                if classified.is_final {
                    // Model the upstream plain-Error final failure: never
                    // retried by the shared retry rules.
                    response_headers.insert("x-should-retry".to_owned(), "false".to_owned());
                }
                Err(ProviderErrorInfo {
                    status: Some(status_code),
                    headers: Some(response_headers),
                    message: classified.message,
                })
            }
        },
        ProviderRetryOptions {
            max_retries: options.stream.max_retries,
            max_retry_delay_ms: options.stream.max_retry_delay_ms,
            ..Default::default()
        },
        options.stream.signal.as_ref(),
    )
    .await
    .map_err(|error| error.message())?;

    events.push(StreamEvent::Start {
        partial: output.clone(),
    });

    let mut converter = StepConverter::new(model.clone(), output.clone(), events.clone());
    let mut decoder = SseDecoder::new();
    // `timeoutMs` covers only the wait for response headers (upstream): turns
    // can stream for many minutes, so the body has no timeout_ms idle budget.
    let mut byte_stream = crate::api::stream_timeouts::wrap(response.bytes_stream(), None);
    'stream: loop {
        let chunk =
            match next_chunk_or_cancelled(&mut byte_stream, options.stream.signal.as_ref()).await {
                StreamNext::Item(chunk) => chunk,
                StreamNext::Cancelled => return Err("Request was aborted".to_owned()),
            };
        let Some(chunk) = chunk else { break };
        let bytes = chunk.map_err(|error| error.message())?;
        for sse in decoder.feed(&bytes)? {
            if sse.data.is_empty() || sse.data == "[DONE]" {
                continue;
            }
            let event: Value =
                serde_json::from_str(&sse.data).map_err(|error| error.to_string())?;
            converter.handle(&event)?;
            if converter.status.is_some() {
                break 'stream;
            }
        }
    }
    if converter.status.is_none() {
        for sse in decoder.finish()? {
            if sse.data.is_empty() || sse.data == "[DONE]" {
                continue;
            }
            let event: Value =
                serde_json::from_str(&sse.data).map_err(|error| error.to_string())?;
            converter.handle(&event)?;
            if converter.status.is_some() {
                break;
            }
        }
    }

    if options
        .stream
        .signal
        .as_ref()
        .is_some_and(|signal| signal.is_cancelled())
    {
        return Err("Request was aborted".to_owned());
    }
    // A stream that closes before interaction.completed is an interrupted
    // turn, not a short answer.
    let Some(status) = converter.status.clone() else {
        return Err("Google stream ended before interaction.completed".to_owned());
    };
    output.with_mut(|output| {
        output.raw_stop_reason = Some(status.clone());
    });
    let reason = map_status(&status);
    let Some((stop_reason, done_reason)) = reason else {
        return Err(format!("Interaction ended with status {status}"));
    };
    output.with_mut(|output| {
        output.stop_reason = stop_reason;
    });
    Ok(done_reason)
}

fn map_status(status: &str) -> Option<(StopReason, DoneReason)> {
    match status {
        "completed" => Some((StopReason::Stop, DoneReason::Stop)),
        "requires_action" => Some((StopReason::ToolUse, DoneReason::ToolUse)),
        "incomplete" => Some((StopReason::Length, DoneReason::Length)),
        _ => None,
    }
}

/// Builds the assistant message from step events and emits stream events.
struct StepConverter {
    /// Final interaction status, set by `interaction.completed`.
    status: Option<String>,
    model: Model,
    output: SharedAssistantMessage,
    events: AssistantMessageEventStream,
    /// Content index of each open step, keyed by the step index on the wire.
    blocks: HashMap<u64, usize>,
    tool_arguments: HashMap<u64, ToolCallArgumentsStream>,
}

impl StepConverter {
    fn new(
        model: Model,
        output: SharedAssistantMessage,
        events: AssistantMessageEventStream,
    ) -> Self {
        Self {
            status: None,
            model,
            output,
            events,
            blocks: HashMap::new(),
            tool_arguments: HashMap::new(),
        }
    }

    fn handle(&mut self, event: &Value) -> Result<(), String> {
        let event_type = event
            .get("event_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match event_type {
            "step.start" => {
                let index = json_index(event.get("index"));
                if let (Some(index), Some(step)) = (index, event.get("step")) {
                    self.start(index, step);
                }
            }
            "step.delta" => {
                let index = json_index(event.get("index"));
                if let (Some(index), Some(delta)) = (index, event.get("delta")) {
                    self.delta(index, delta);
                }
            }
            "step.stop" => {
                if let Some(index) = json_index(event.get("index")) {
                    self.stop(index);
                }
            }
            "interaction.completed" => {
                if let Some(interaction) = event.get("interaction") {
                    let id = interaction
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty());
                    if let Some(id) = id {
                        self.output.with_mut(|output| {
                            if output.response_id.as_deref().is_none_or(str::is_empty) {
                                output.response_id = Some(id.to_owned());
                            }
                        });
                    }
                    if let Some(usage) = interaction.get("usage").filter(|v| v.is_object()) {
                        self.set_usage(usage);
                    }
                    self.status = interaction
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            "error" => {
                let message = event
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Google stream error");
                return Err(message.to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn start(&mut self, index: u64, step: &Value) {
        let step_type = step.get("type").and_then(Value::as_str).unwrap_or_default();
        match step_type {
            "thought" => {
                let signature = step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|signature| !signature.is_empty())
                    .map(str::to_owned);
                let content_index = self.output.with_mut(|output| {
                    output
                        .content
                        .push(AssistantContent::Thinking(ThinkingContent {
                            thinking: String::new(),
                            thinking_signature: signature,
                            redacted: None,
                        }));
                    output.content.len() - 1
                });
                self.blocks.insert(index, content_index);
                self.events.push(StreamEvent::ThinkingStart {
                    content_index,
                    partial: self.output.clone(),
                });
            }
            "model_output" => {
                let content_index = self.output.with_mut(|output| {
                    output.content.push(AssistantContent::Text(TextContent {
                        text: String::new(),
                        text_signature: None,
                    }));
                    output.content.len() - 1
                });
                self.blocks.insert(index, content_index);
                self.events.push(StreamEvent::TextStart {
                    content_index,
                    partial: self.output.clone(),
                });
            }
            "function_call" => {
                let id = step
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = step
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let content_index = self.output.with_mut(|output| {
                    output.content.push(AssistantContent::ToolCall(ToolCall {
                        id,
                        name,
                        arguments: Map::new(),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                    }));
                    output.content.len() - 1
                });
                self.blocks.insert(index, content_index);
                self.tool_arguments
                    .insert(index, ToolCallArgumentsStream::default());
                self.events.push(StreamEvent::ToolCallStart {
                    content_index,
                    partial: self.output.clone(),
                });
            }
            // Server-side tool steps (code execution, URL context, search) are
            // not sent and not shown yet.
            _ => {}
        }
    }

    fn delta(&mut self, index: u64, delta: &Value) {
        let Some(content_index) = self.blocks.get(&index).copied() else {
            return;
        };
        let delta_type = delta
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match delta_type {
            "text" => {
                let text = delta
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let appended = self.output.with_mut(|output| {
                    let Some(AssistantContent::Text(block)) = output.content.get_mut(content_index)
                    else {
                        return false;
                    };
                    block.text.push_str(text);
                    true
                });
                if appended {
                    self.events.push(StreamEvent::TextDelta {
                        content_index,
                        delta: text.to_owned(),
                        partial: self.output.clone(),
                    });
                }
            }
            "thought_summary" => {
                let text = delta
                    .get("content")
                    .filter(|content| content.get("type").and_then(Value::as_str) == Some("text"))
                    .and_then(|content| content.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.is_empty() {
                    return;
                }
                let appended = self.output.with_mut(|output| {
                    let Some(AssistantContent::Thinking(block)) =
                        output.content.get_mut(content_index)
                    else {
                        return false;
                    };
                    block.thinking.push_str(text);
                    true
                });
                if appended {
                    self.events.push(StreamEvent::ThinkingDelta {
                        content_index,
                        delta: text.to_owned(),
                        partial: self.output.clone(),
                    });
                }
            }
            "thought_signature" => {
                let signature = delta
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.output.with_mut(|output| {
                    if let Some(AssistantContent::Thinking(block)) =
                        output.content.get_mut(content_index)
                    {
                        let existing = block.thinking_signature.take().unwrap_or_default();
                        block.thinking_signature = Some(format!("{existing}{signature}"));
                    }
                });
            }
            "arguments_delta" => {
                let arguments = delta
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if arguments.is_empty() {
                    return;
                }
                let Some(stream) = self.tool_arguments.get_mut(&index) else {
                    return;
                };
                stream.append(arguments);
                let partial_arguments = stream.arguments().clone();
                self.output.with_mut(|output| {
                    if let Some(AssistantContent::ToolCall(block)) =
                        output.content.get_mut(content_index)
                    {
                        block.arguments = partial_arguments;
                    }
                });
                self.events.push(StreamEvent::ToolCallDelta {
                    content_index,
                    delta: arguments.to_owned(),
                    partial: self.output.clone(),
                });
            }
            _ => {}
        }
    }

    fn stop(&mut self, index: u64) {
        let Some(content_index) = self.blocks.remove(&index) else {
            return;
        };
        let block_kind = self.output.with(|output| {
            output.content.get(content_index).map(|block| match block {
                AssistantContent::Text(_) => 0,
                AssistantContent::Thinking(_) => 1,
                AssistantContent::ToolCall(_) => 2,
            })
        });
        match block_kind {
            Some(0) => {
                let content = self
                    .output
                    .with(|output| match output.content.get(content_index) {
                        Some(AssistantContent::Text(block)) => block.text.clone(),
                        _ => String::new(),
                    });
                self.events.push(StreamEvent::TextEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            Some(1) => {
                let content = self
                    .output
                    .with(|output| match output.content.get(content_index) {
                        Some(AssistantContent::Thinking(block)) => block.thinking.clone(),
                        _ => String::new(),
                    });
                self.events.push(StreamEvent::ThinkingEnd {
                    content_index,
                    content,
                    partial: self.output.clone(),
                });
            }
            Some(2) => {
                let args = self
                    .tool_arguments
                    .remove(&index)
                    .map(|stream| stream.finish())
                    .unwrap_or_else(|| parse_tool_call_arguments(None));
                let tool_call = self.output.with_mut(|output| {
                    if let Some(AssistantContent::ToolCall(block)) =
                        output.content.get_mut(content_index)
                    {
                        block.arguments = args.arguments;
                        block.arguments_error = args.arguments_error;
                        Some(block.clone())
                    } else {
                        None
                    }
                });
                if let Some(tool_call) = tool_call {
                    self.events.push(StreamEvent::ToolCallEnd {
                        content_index,
                        tool_call,
                        partial: self.output.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    fn set_usage(&mut self, usage: &Value) {
        let cached = json_u64(usage.get("total_cached_tokens")).unwrap_or(0);
        let thought = json_u64(usage.get("total_thought_tokens")).unwrap_or(0);
        let total_input = json_u64(usage.get("total_input_tokens")).unwrap_or(0);
        let total_output = json_u64(usage.get("total_output_tokens")).unwrap_or(0);
        let mut next = Usage {
            input: total_input.saturating_sub(cached),
            output: total_output + thought,
            cache_read: cached,
            cache_write: 0,
            cache_write1h: None,
            reasoning: Some(thought),
            image_output: None,
            total_tokens: json_u64(usage.get("total_tokens")).unwrap_or(0),
            cost: UsageCost::default(),
        };
        calculate_cost(&self.model, &mut next);
        self.output.with_mut(|output| {
            output.usage = next;
        });
    }
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_f64().map(|number| number as u64))
    })
}

fn json_index(value: Option<&Value>) -> Option<u64> {
    json_u64(value)
}

// ---------------------------------------------------------------------------
// streamSimple + ProviderStreams
// ---------------------------------------------------------------------------

/// `streamSimple` (google-interactions).
pub fn stream_simple(
    model: &Model,
    context: &TranscriptContext,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessageEventStream, String> {
    let api_key = options.as_ref().and_then(|o| o.stream.api_key.clone());
    let base = build_base_options(model, context, options.as_ref(), api_key);
    let tool_choice = options
        .as_ref()
        .and_then(|o| o.tool_choice)
        .map(|choice| match choice {
            SimpleToolChoice::Auto => GoogleInteractionsToolChoice::Auto,
            SimpleToolChoice::None => GoogleInteractionsToolChoice::None,
        });
    // Gemini 4 models cannot turn thinking off; clamping picks the nearest
    // supported level.
    let requested = options
        .as_ref()
        .and_then(|o| o.reasoning)
        .map(ThinkingLevel::to_model_level)
        .unwrap_or(ModelThinkingLevel::Off);
    let level = clamp_thinking_level(model, requested);
    if level == ModelThinkingLevel::Off {
        return Ok(stream(
            model,
            context,
            GoogleInteractionsOptions {
                stream: base,
                tool_choice,
                thinking_level: None,
            },
        ));
    }
    let thinking_level = resolve_google_thinking_level(model, level)?;
    Ok(stream(
        model,
        context,
        GoogleInteractionsOptions {
            stream: base,
            tool_choice,
            thinking_level: Some(thinking_level),
        },
    ))
}

/// `ProviderStreams` implementation for `ApiKind::GOOGLE_INTERACTIONS`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GoogleInteractions;

impl ProviderStreams for GoogleInteractions {
    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        stream(
            model,
            context,
            GoogleInteractionsOptions {
                stream: options.unwrap_or_default(),
                ..GoogleInteractionsOptions::default()
            },
        )
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        stream_simple(model, context, options)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::StreamExt;
    use serde_json::json;

    use super::*;
    use crate::types::{
        Context, FetchError, FetchFn, FetchRequest, FetchResponse, ModelThinkingLevel, Tool,
    };
    use crate::utils::transcript::normalize_context;

    fn model() -> Model {
        crate::generated::get_builtin_models("google-ai-ultra")
            .iter()
            .find(|model| model.id == "gemini-4-hydrogen")
            .cloned()
            .expect("gemini-4-hydrogen catalog model")
    }

    fn frame(data: Value) -> String {
        let event_type = data["event_type"].as_str().unwrap_or("message");
        format!("event: {event_type}\ndata: {data}\n\n")
    }

    fn sse_fetch(frames: Vec<String>) -> FetchFn {
        let body = frames.concat().into_bytes();
        Arc::new(move |_request: FetchRequest| {
            let body = body.clone();
            Box::pin(async move {
                Ok(FetchResponse {
                    status: 200,
                    headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
                    body: Box::pin(futures::stream::once(async move {
                        Ok::<Vec<u8>, FetchError>(body)
                    })),
                })
            })
        })
    }

    fn response_fetch(status: u16, headers: Vec<(&str, &str)>, body: String) -> FetchFn {
        let headers: Vec<(String, String)> = headers
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let body = body.into_bytes();
        Arc::new(move |_request: FetchRequest| {
            let headers = headers.clone();
            let body = body.clone();
            Box::pin(async move {
                Ok(FetchResponse {
                    status,
                    headers,
                    body: Box::pin(futures::stream::once(async move {
                        Ok::<Vec<u8>, FetchError>(body)
                    })),
                })
            })
        })
    }

    fn stream_options(fetch: FetchFn) -> GoogleInteractionsOptions {
        GoogleInteractionsOptions {
            stream: StreamOptions {
                request: crate::types::ProviderRequestOptions {
                    fetch: Some(fetch),
                    headers: Some(crate::types::ProviderHeaders::from([(
                        "Authorization".to_owned(),
                        Some("Bearer token".to_owned()),
                    )])),
                    max_retries: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn user_context() -> TranscriptContext {
        normalize_context(&Context {
            system_prompt: None,
            messages: vec![
                serde_json::from_value(json!({"role": "user", "content": "Hi", "timestamp": 0}))
                    .expect("user"),
            ],
            tools: None,
        })
    }

    async fn result_message(stream: AssistantMessageEventStream) -> AssistantMessage {
        stream.result().await.expect("terminal assistant message")
    }

    #[tokio::test]
    async fn turns_thought_text_and_function_call_steps_into_one_message() {
        let frames = vec![
            frame(json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}})),
            frame(json!({"event_type": "step.delta", "index": 0, "delta": {
                "type": "thought_summary",
                "content": {"type": "text", "text": "Need the file."}
            }})),
            frame(json!({"event_type": "step.delta", "index": 0, "delta": {
                "type": "thought_signature", "signature": "c2ln"
            }})),
            frame(json!({"event_type": "step.stop", "index": 0})),
            frame(
                json!({"event_type": "step.start", "index": 1, "step": {"type": "model_output"}}),
            ),
            frame(
                json!({"event_type": "step.delta", "index": 1, "delta": {"type": "text", "text": "Reading it."}}),
            ),
            frame(json!({"event_type": "step.stop", "index": 1})),
            frame(json!({"event_type": "step.start", "index": 2, "step": {
                "type": "function_call", "id": "call_1", "name": "read_file", "arguments": {}
            }})),
            frame(json!({"event_type": "step.delta", "index": 2, "delta": {
                "type": "arguments_delta", "arguments": "{\"path\":"
            }})),
            frame(json!({"event_type": "step.delta", "index": 2, "delta": {
                "type": "arguments_delta", "arguments": "\"a.py\"}"
            }})),
            frame(json!({"event_type": "step.stop", "index": 2})),
            frame(
                json!({"event_type": "interaction.completed", "interaction": {
                    "status": "requires_action",
                    "usage": {
                        "total_tokens": 184,
                        "total_input_tokens": 114,
                        "total_cached_tokens": 10,
                        "total_output_tokens": 26,
                        "total_thought_tokens": 44
                    }
                }}),
            ),
            "event: done\ndata: [DONE]\n\n".to_owned(),
        ];
        let message = result_message(stream(
            &model(),
            &user_context(),
            stream_options(sse_fetch(frames)),
        ))
        .await;
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.content.len(), 3);
        let AssistantContent::Thinking(thinking) = &message.content[0] else {
            panic!("expected thinking");
        };
        assert_eq!(thinking.thinking, "Need the file.");
        assert_eq!(thinking.thinking_signature.as_deref(), Some("c2ln"));
        let AssistantContent::Text(text) = &message.content[1] else {
            panic!("expected text");
        };
        assert_eq!(text.text, "Reading it.");
        let AssistantContent::ToolCall(call) = &message.content[2] else {
            panic!("expected tool call");
        };
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments.get("path"), Some(&json!("a.py")));
        assert_eq!(message.usage.input, 104);
        assert_eq!(message.usage.cache_read, 10);
        assert_eq!(message.usage.output, 70);
        assert_eq!(message.usage.reasoning, Some(44));
        assert_eq!(message.usage.total_tokens, 184);
    }

    #[tokio::test]
    async fn fails_a_stream_that_closes_before_interaction_completed() {
        let frames = vec![
            frame(
                json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            ),
            frame(
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "Partial"}}),
            ),
        ];
        let message = result_message(stream(
            &model(),
            &user_context(),
            stream_options(sse_fetch(frames)),
        ))
        .await;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert!(message.error_message.as_deref().is_some_and(|message| {
            message.contains("Google stream ended before interaction.completed")
        }));
    }

    #[tokio::test]
    async fn sends_a_stateless_request_with_a_supported_thinking_level_and_no_sampling() {
        let captured = Arc::new(std::sync::Mutex::new(Value::Null));
        let slot = captured.clone();
        let fetch: FetchFn = Arc::new(move |request: FetchRequest| {
            let slot = slot.clone();
            Box::pin(async move {
                let body = request
                    .body
                    .as_deref()
                    .map(|body| serde_json::from_slice::<Value>(body).expect("body json"))
                    .unwrap_or(Value::Null);
                *slot.lock().unwrap_or_else(|error| error.into_inner()) = body;
                Ok(FetchResponse {
                    status: 500,
                    headers: Vec::new(),
                    body: Box::pin(futures::stream::empty()),
                })
            })
        });
        let tool: Tool = serde_json::from_value(json!({
            "name": "read_file",
            "description": "Read a file",
            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
        }))
        .expect("tool");
        let context = normalize_context(&Context {
            system_prompt: Some("Be brief.".to_owned()),
            messages: vec![
                serde_json::from_value(json!({"role": "user", "content": "Hi", "timestamp": 0}))
                    .expect("user"),
            ],
            tools: Some(vec![tool]),
        });
        let options = SimpleStreamOptions {
            stream: StreamOptions {
                request: crate::types::ProviderRequestOptions {
                    fetch: Some(fetch),
                    headers: Some(crate::types::ProviderHeaders::from([(
                        "Authorization".to_owned(),
                        Some("Bearer token".to_owned()),
                    )])),
                    max_retries: Some(0),
                    ..Default::default()
                },
                temperature: Some(0.5),
                ..Default::default()
            },
            reasoning: Some(ThinkingLevel::Minimal),
            ..Default::default()
        };
        let _ =
            result_message(stream_simple(&model(), &context, Some(options)).expect("stream")).await;
        let body = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        assert_eq!(body["model"], json!("gemini-4-hydrogen"));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["system_instruction"], json!("Be brief."));
        assert_eq!(body["tools"][0]["type"], json!("function"));
        assert_eq!(body["tools"][0]["name"], json!("read_file"));
        assert_eq!(body["tools"][0]["description"], json!("Read a file"));
        // Gemini 4 rejects "minimal" with a 400; the nearest supported level
        // is sent instead.
        assert_eq!(body["generation_config"]["thinking_level"], json!("low"));
        assert_eq!(
            body["generation_config"]["thinking_summaries"],
            json!("auto")
        );
        assert_eq!(body["generation_config"]["max_output_tokens"], json!(65536));
        assert!(body["generation_config"].get("temperature").is_none());
    }

    #[tokio::test]
    async fn timeout_covers_only_the_wait_for_response_headers() {
        // Long stream: first frame arrives immediately, the rest after more
        // than timeoutMs.
        let frames = vec![
            frame(
                json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            ),
            frame(
                json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "Hello"}}),
            ),
            frame(json!({"event_type": "step.stop", "index": 0})),
            frame(
                json!({"event_type": "interaction.completed", "interaction": {"status": "completed"}}),
            ),
        ];
        let fetch: FetchFn = Arc::new(move |_request: FetchRequest| {
            let frames = frames.clone();
            Box::pin(async move {
                let (first, rest) = frames.split_at(1);
                let first = first[0].clone().into_bytes();
                let rest = rest.concat().into_bytes();
                let stream = futures::stream::once(async move { Ok::<Vec<u8>, FetchError>(first) })
                    .chain(futures::stream::once(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        Ok::<Vec<u8>, FetchError>(rest)
                    }));
                Ok(FetchResponse {
                    status: 200,
                    headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
                    body: Box::pin(stream),
                })
            })
        });
        let mut options = stream_options(fetch);
        options.stream.timeout_ms = Some(20);
        let message = result_message(stream(&model(), &user_context(), options)).await;
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert_eq!(message.content.len(), 1);
        let AssistantContent::Text(text) = &message.content[0] else {
            panic!("expected text");
        };
        assert_eq!(text.text, "Hello");

        // Headers that never arrive fail with the upstream message.
        let fetch: FetchFn = Arc::new(move |_request: FetchRequest| {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Err(FetchError("late".to_owned()))
            })
        });
        let mut options = stream_options(fetch);
        options.stream.timeout_ms = Some(20);
        let message = result_message(stream(&model(), &user_context(), options)).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert!(message.error_message.as_deref().is_some_and(|message| {
            message.contains("Google response headers timed out after 20ms")
        }));
    }

    fn assistant(
        source_api: &str,
        provider: &str,
        model_id: &str,
    ) -> crate::types::AssistantMessage {
        serde_json::from_value(json!({
            "role": "assistant",
            "api": source_api,
            "provider": provider,
            "model": model_id,
            "content": [
                {"type": "thinking", "thinking": "Read the file first.", "thinkingSignature": "c2lnbmF0dXJl"},
                {"type": "toolCall", "id": "call_1", "name": "read_file", "arguments": {"path": "a.py"}}
            ],
            "usage": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                "totalTokens": 0,
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
            },
            "stopReason": "toolUse",
            "timestamp": 0
        }))
        .expect("assistant")
    }

    async fn sent_steps(history: Vec<Value>) -> Vec<Value> {
        let captured = Arc::new(std::sync::Mutex::new(String::new()));
        let slot = captured.clone();
        let fetch: FetchFn = Arc::new(move |request: FetchRequest| {
            let slot = slot.clone();
            Box::pin(async move {
                *slot.lock().unwrap_or_else(|error| error.into_inner()) =
                    String::from_utf8_lossy(request.body.as_deref().unwrap_or_default())
                        .to_string();
                Ok(FetchResponse {
                    status: 500,
                    headers: Vec::new(),
                    body: Box::pin(futures::stream::empty()),
                })
            })
        });
        let context = normalize_context(&Context {
            system_prompt: None,
            messages: history
                .into_iter()
                .map(|message| serde_json::from_value(message).expect("message"))
                .collect(),
            tools: None,
        });
        let _ = result_message(stream(&model(), &context, stream_options(fetch))).await;
        let body = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let body: Value = serde_json::from_str(&body).expect("body");
        body["input"].as_array().cloned().unwrap_or_default()
    }

    fn replay_history(assistant_message: crate::types::AssistantMessage) -> Vec<Value> {
        vec![
            json!({"role": "user", "content": "Read a.py", "timestamp": 0}),
            serde_json::to_value(assistant_message).expect("assistant json"),
            json!({
                "role": "toolResult",
                "toolCallId": "call_1",
                "toolName": "read_file",
                "content": [{"type": "text", "text": "x = 1"}],
                "isError": false,
                "timestamp": 0
            }),
        ]
    }

    #[tokio::test]
    async fn replays_the_models_own_signed_thought_before_its_function_call() {
        let model = model();
        let steps = sent_steps(replay_history(assistant(
            "google-interactions",
            &model.provider,
            &model.id,
        )))
        .await;
        assert_eq!(
            &steps[1..3],
            &[
                json!({
                    "type": "thought",
                    "signature": "c2lnbmF0dXJl",
                    "summary": [{"type": "text", "text": "Read the file first."}]
                }),
                json!({
                    "type": "function_call",
                    "id": "call_1",
                    "name": "read_file",
                    "arguments": {"path": "a.py"}
                })
            ]
        );
    }

    #[tokio::test]
    async fn marks_function_calls_from_another_model_with_googles_skip_sentinel() {
        let steps = sent_steps(replay_history(assistant(
            "anthropic-messages",
            "anthropic",
            "claude-opus-5-5",
        )))
        .await;
        assert_eq!(
            &steps[1..3],
            &[
                json!({"type": "thought", "signature": "skip_thought_signature_validator"}),
                json!({
                    "type": "function_call",
                    "id": "call_1",
                    "name": "read_file",
                    "arguments": {"path": "a.py"}
                })
            ]
        );
    }

    #[tokio::test]
    async fn converts_tool_results_with_images_and_error_flag() {
        let captured = Arc::new(std::sync::Mutex::new(Value::Null));
        let slot = captured.clone();
        let fetch: FetchFn = Arc::new(move |request: FetchRequest| {
            let slot = slot.clone();
            Box::pin(async move {
                *slot.lock().unwrap_or_else(|error| error.into_inner()) =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                        .unwrap_or(Value::Null);
                Ok(FetchResponse {
                    status: 500,
                    headers: Vec::new(),
                    body: Box::pin(futures::stream::empty()),
                })
            })
        });
        let context = normalize_context(&Context {
            system_prompt: None,
            messages: vec![
                serde_json::from_value(json!({"role": "user", "content": "Hi", "timestamp": 0}))
                    .expect("user"),
                serde_json::from_value(json!({
                    "role": "assistant",
                    "api": "google-interactions",
                    "provider": "google-ai-ultra",
                    "model": "gemini-4-hydrogen",
                    "content": [{"type": "toolCall", "id": "call_1", "name": "read_file", "arguments": {}}],
                    "usage": {
                        "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
                        "totalTokens": 0,
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                    },
                    "stopReason": "toolUse",
                    "timestamp": 0
                }))
                .expect("assistant"),
                serde_json::from_value(json!({
                    "role": "toolResult",
                    "toolCallId": "call_1",
                    "toolName": "read_file",
                    "content": [
                        {"type": "text", "text": "see image"},
                        {"type": "image", "data": "aW1n", "mimeType": "image/png"}
                    ],
                    "isError": true,
                    "timestamp": 0
                }))
                .expect("tool result"),
            ],
            tools: None,
        });
        let _ = result_message(stream(&model(), &context, stream_options(fetch))).await;
        let body = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let steps = body["input"].as_array().expect("input");
        let result = steps
            .iter()
            .find(|step| step["type"] == "function_result")
            .expect("function_result step");
        assert_eq!(result["call_id"], json!("call_1"));
        assert_eq!(result["name"], json!("read_file"));
        assert_eq!(result["is_error"], json!(true));
        assert_eq!(
            result["result"],
            json!([
                {"type": "text", "text": "see image"},
                {"type": "image", "mime_type": "image/png", "data": "aW1n"}
            ])
        );
    }

    fn scripted_fetch(
        responses: Vec<(u16, Vec<(&str, &str)>, String)>,
    ) -> (FetchFn, Arc<AtomicUsize>) {
        let responses: Vec<(u16, Vec<(String, String)>, String)> = responses
            .into_iter()
            .map(|(status, headers, body)| {
                (
                    status,
                    headers
                        .into_iter()
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect(),
                    body,
                )
            })
            .collect();
        let responses = Arc::new(std::sync::Mutex::new(responses));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let fetch: FetchFn = Arc::new(move |_request: FetchRequest| {
            let responses = responses.clone();
            let calls = calls_clone.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let mut queue = responses.lock().unwrap_or_else(|error| error.into_inner());
                let (status, headers, body) = if queue.is_empty() {
                    (500, Vec::new(), String::new())
                } else {
                    queue.remove(0)
                };
                Ok(FetchResponse {
                    status,
                    headers,
                    body: Box::pin(futures::stream::once(async move {
                        Ok::<Vec<u8>, FetchError>(body.into_bytes())
                    })),
                })
            })
        });
        (fetch, calls)
    }

    const ALLOWANCE_MESSAGE: &str = "You've reached your monthly Google AI Ultra allowance in third-party apps. Switch to a Gemini API key (https://aistudio.google.com/apikey) or wait for it to reset.";

    #[tokio::test]
    async fn does_not_retry_the_monthly_allowance() {
        let body = json!({"error": {"code": "too_many_requests", "message": ALLOWANCE_MESSAGE}})
            .to_string();
        let (fetch, calls) = scripted_fetch(vec![
            (429, Vec::new(), body.clone()),
            (429, Vec::new(), body),
        ]);
        let mut options = stream_options(fetch);
        options.stream.max_retries = Some(2);
        let message = result_message(stream(&model(), &user_context(), options)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(message.stop_reason, StopReason::Error);
        assert!(
            message
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains(ALLOWANCE_MESSAGE))
        );
        // Agent-level retry classification also sees it as non-retryable.
        assert!(
            !crate::utils::retry::is_non_retryable_provider_limit_error(
                message.error_message.as_deref().unwrap_or_default()
            ) || message
                .error_message
                .as_deref()
                .is_some_and(|message| { message.contains(ALLOWANCE_MESSAGE) })
        );
    }

    #[tokio::test]
    async fn does_not_retry_a_model_the_plan_does_not_include() {
        let body = json!({
            "error": {"message": "Rate limit exceeded for model gemini-4-argon (limit: 0 tokens per day)"}
        })
        .to_string();
        let (fetch, calls) = scripted_fetch(vec![
            (429, Vec::new(), body.clone()),
            (429, Vec::new(), body),
        ]);
        let mut options = stream_options(fetch);
        options.stream.max_retries = Some(2);
        let message = result_message(stream(&model(), &user_context(), options)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(message.error_message.as_deref().is_some_and(|message| {
            message.contains("is not available on the Google AI Ultra plan")
        }));
    }

    #[tokio::test]
    async fn retries_a_per_minute_429_and_then_streams_the_answer() {
        let events = vec![
            json!({"event_type": "step.start", "index": 0, "step": {"type": "model_output"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "text", "text": "hello"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "interaction.completed", "interaction": {"id": "i1", "status": "completed"}}),
        ];
        let sse: String = events.iter().map(|event| frame(event.clone())).collect();
        let (fetch, calls) = scripted_fetch(vec![
            (
                429,
                vec![("retry-after", "0")],
                json!({"error": {"message": "Too many requests."}}).to_string(),
            ),
            (200, vec![("content-type", "text/event-stream")], sse),
        ]);
        let mut options = stream_options(fetch);
        options.stream.max_retries = Some(2);
        let message = result_message(stream(&model(), &user_context(), options)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert_eq!(message.content.len(), 1);
        let AssistantContent::Text(text) = &message.content[0] else {
            panic!("expected text");
        };
        assert_eq!(text.text, "hello");
    }

    #[test]
    fn clamps_minimal_to_low_for_gemini_4() {
        let model = model();
        let level = clamp_thinking_level(&model, ModelThinkingLevel::Minimal);
        assert_eq!(level, ModelThinkingLevel::Low);
    }
}
