//! Port of `packages/ai/src/api/google-shared.ts` @ pi 0.82.1 (2efa728);
//! signed-empty-block retention, Gemini 3 tool call IDs, and the GenAI
//! request retry helper updated to 4181f66 (6138f5a07, cbaca6038, b9d360a2c).
//!
//! Shared utilities for the Google Generative AI (and later Vertex) adapters:
//! thinking-part detection, thought-signature retention/validation, message
//! conversion to Gemini `Content[]` (function-response merging, multimodal
//! function-response routing for Gemini 3+), tool conversion
//! (`parametersJsonSchema` vs legacy OpenAPI `parameters` with meta-key
//! stripping), strict tool sampling / function-calling-mode resolution,
//! finish-reason mapping, and the initial-request retry wrapper.
//!
//! Intentional differences (upstream deviations):
//! - Converted messages are plain [`serde_json::Value`] parts shaped like the
//!   SDK's `Content`/`Part` JSON (the SDK's `partToMldev` mapping passes every
//!   field pi uses through verbatim).
//! - `map_stop_reason` takes the wire string (the SDK's `FinishReason` enum is
//!   string-valued; the unknown-case `never` throw becomes an `Err`).

use serde_json::{Value, json};

use crate::api::constrained_sampling::{
    get_json_schema_tool_parameters, resolve_json_schema_strict_sampling,
};
use crate::types::{
    AssistantContent, InputModality, Message, Model, StopReason, StreamOptions, Tool,
    ToolResultContent, TranscriptContext, UserContent, UserContentBlock,
};
use crate::utils::provider_retry::{
    ProviderErrorInfo, ProviderRetryOptions, RetryError, retry_provider_request,
};
use crate::utils::sanitize_unicode::sanitize_surrogates;
use crate::utils::transform_messages::transform_messages;

/// `GoogleThinkingLevel` — thinking level for Gemini 3 models, mirroring
/// Google's `ThinkingLevel` enum values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleThinkingLevel {
    Unspecified,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

impl GoogleThinkingLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "THINKING_LEVEL_UNSPECIFIED",
            Self::Minimal => "MINIMAL",
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
            Self::Xhigh => "XHIGH",
        }
    }
}

/// `resolveGoogleThinkingLevel` (#9455, 16235fd93): resolve a supported pi
/// level or a model-specific Google mapping to a standard level. A
/// `thinkingLevelMap` string entry wins (lowercased); the result must be
/// one of minimal/low/medium/high — anything else (including `off` or
/// xhigh/max without a mapping) is an error. (`off` no longer resolves to
/// `high`: callers disable thinking or clamp to a supported level before
/// resolving.)
pub fn resolve_google_thinking_level(
    model: &crate::types::Model,
    level: crate::types::ModelThinkingLevel,
) -> Result<crate::types::ThinkingLevel, String> {
    use crate::types::ThinkingLevel;
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(&level));
    let resolved = match mapped {
        Some(Some(mapped)) => mapped.to_lowercase(),
        _ => level.as_str().to_owned(),
    };
    match resolved.as_str() {
        "minimal" => Ok(ThinkingLevel::Minimal),
        "low" => Ok(ThinkingLevel::Low),
        "medium" => Ok(ThinkingLevel::Medium),
        "high" => Ok(ThinkingLevel::High),
        "xhigh" => Ok(ThinkingLevel::Xhigh),
        _ => Err(format!(
            "Unsupported Google thinking level mapping for {}/{}: {} -> {}",
            model.provider,
            model.id,
            level.as_str(),
            match mapped {
                Some(Some(mapped)) => mapped.clone(),
                // Upstream `String(mapped)`: a null entry prints "null", a
                // missing one "undefined".
                Some(None) => "null".to_owned(),
                None => "undefined".to_owned(),
            }
        )),
    }
}

/// `usesGoogleThinkingLevel` (#9455): whether this model uses Gemini's
/// discrete `thinkingLevel` control instead of the token-based
/// `thinkingBudget` control. Supported levels come from the model's
/// `thinkingLevelMap`; this only selects the Google wire format.
pub fn uses_google_thinking_level(model: &crate::types::Model) -> bool {
    let id = model.id.to_lowercase();
    // Unanchored `/gemini-3(?:\.\d+)?-(?:pro|flash)/` plus the -latest
    // flash aliases and both hosted Gemma 4 naming forms (gemma-4-* /
    // gemma4-*). Expressed as an exact string scan (no regex on this path).
    if gemini_3_level_pattern_matches(&id)
        || get_gemini_major_version(&id).is_some_and(|major| major >= 4)
    {
        return true;
    }
    id == "gemini-flash-latest"
        || id == "gemini-flash-lite-latest"
        || id.contains("gemma-4")
        || id.contains("gemma4")
}

/// Substring scan for `gemini-3` + optional `.digits` + `-pro`/`-flash`
/// (the `gemini-3(?:\.\d+)?-(?:pro|flash)` pattern is unanchored upstream).
fn gemini_3_level_pattern_matches(id: &str) -> bool {
    const PREFIX: &str = "gemini-3";
    let mut from = 0;
    while let Some(offset) = id[from..].find(PREFIX) {
        let mut rest = &id[from + offset + PREFIX.len()..];
        if let Some(after_dot) = rest.strip_prefix('.') {
            let digits = after_dot.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                rest = &after_dot[digits..];
            }
        }
        if rest.starts_with("-pro") || rest.starts_with("-flash") {
            return true;
        }
        from += offset + 1;
    }
    false
}

/// `toGoogleThinkingLevel` (#9455): 1:1 enum map (the per-family collapse
/// tables — gemini-3-pro LOW/HIGH etc. — are gone; family capability comes
/// from the map metadata now).
pub fn to_google_thinking_level(level: crate::types::ThinkingLevel) -> GoogleThinkingLevel {
    use crate::types::ThinkingLevel;
    match level {
        ThinkingLevel::Minimal => GoogleThinkingLevel::Minimal,
        ThinkingLevel::Low => GoogleThinkingLevel::Low,
        ThinkingLevel::Medium => GoogleThinkingLevel::Medium,
        ThinkingLevel::Xhigh => GoogleThinkingLevel::Xhigh,
        ThinkingLevel::High | ThinkingLevel::Max => GoogleThinkingLevel::High,
    }
}

/// `getGoogleBudget`: token budget for Gemini models that use `thinkingBudget`.
/// Custom budgets win per level, then the per-model-family defaults; `-1`
/// means dynamic. Budgets stop at high, so `xhigh` uses the high budget
/// (v1.6.1: both Google APIs share one table, including 2.5 Flash-Lite).
pub fn get_google_budget(
    model: &crate::types::Model,
    resolved_level: crate::types::ThinkingLevel,
    custom_budgets: Option<&crate::types::ThinkingBudgets>,
) -> i64 {
    use crate::types::ThinkingLevel;
    let level = match resolved_level {
        ThinkingLevel::Xhigh => ThinkingLevel::High,
        other => other,
    };
    if let Some(budgets) = custom_budgets {
        let custom = match level {
            ThinkingLevel::Minimal => budgets.minimal,
            ThinkingLevel::Low => budgets.low,
            ThinkingLevel::Medium => budgets.medium,
            ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
        };
        if let Some(custom) = custom {
            return i64::from(custom);
        }
    }

    let (minimal, low, medium, high) = if model.id.contains("2.5-pro") {
        (128, 2048, 8192, 32768)
    } else if model.id.contains("2.5-flash-lite") {
        (512, 2048, 8192, 24576)
    } else if model.id.contains("2.5-flash") {
        (128, 2048, 8192, 24576)
    } else {
        return -1;
    };
    match level {
        ThinkingLevel::Minimal => minimal,
        ThinkingLevel::Low => low,
        ThinkingLevel::Medium => medium,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => high,
    }
}

/// `formatGooglePromptBlockError`: format prompt-block metadata returned
/// instead of response candidates (v1.6.1, #12330).
pub fn format_google_prompt_block_error(
    provider_name: &str,
    feedback: &serde_json::Value,
) -> String {
    let block_reason = feedback
        .get("blockReason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown reason");
    let mut details = vec![format!("{provider_name} prompt blocked: {block_reason}")];
    if let Some(message) = feedback
        .get("blockReasonMessage")
        .and_then(serde_json::Value::as_str)
        && !message.is_empty()
    {
        details.push(message.to_owned());
    }
    let ratings: Vec<String> = feedback
        .get("safetyRatings")
        .and_then(serde_json::Value::as_array)
        .map(|ratings| {
            ratings
                .iter()
                .filter_map(|rating| {
                    let category = rating.get("category").and_then(serde_json::Value::as_str)?;
                    Some(
                        match rating
                            .get("probability")
                            .and_then(serde_json::Value::as_str)
                        {
                            Some(probability) if !probability.is_empty() => {
                                format!("{category} ({probability})")
                            }
                            _ => category.to_owned(),
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    if !ratings.is_empty() {
        let label = if ratings.len() == 1 {
            "Safety rating"
        } else {
            "Safety ratings"
        };
        details.push(format!("{label}: {}", ratings.join(", ")));
    }
    details.join(". ")
}

/// `getDisabledGoogleThinkingConfig` (#9455): disabling thinking uses the
/// model's own supported levels — a model that cannot fully turn thinking
/// off falls back to its lowest supported discrete level (without
/// `includeThoughts`, so hidden thinking stays invisible); everything else
/// disables via `thinkingBudget: 0`.
pub fn get_disabled_google_thinking_config(model: &crate::types::Model) -> serde_json::Value {
    use crate::types::ModelThinkingLevel;
    if !uses_google_thinking_level(model) {
        return serde_json::json!({"thinkingBudget": 0});
    }
    let fallback = crate::models::clamp_thinking_level(model, ModelThinkingLevel::Off);
    if fallback == ModelThinkingLevel::Off {
        return serde_json::json!({"thinkingBudget": 0});
    }
    match resolve_google_thinking_level(model, fallback) {
        Ok(resolved) => {
            serde_json::json!({"thinkingLevel": to_google_thinking_level(resolved).as_str()})
        }
        // Upstream would throw out of getDisabledThinkingConfig; the rpi
        // adapters return `Err` from param building, so a broken map surfaces
        // there. A disabled config with an unresolvable fallback keeps the
        // budget-based disable (safe for Gemini 2.x shape models).
        Err(_) => serde_json::json!({"thinkingBudget": 0}),
    }
}

/// `isThinkingPart`: only `thought === true` marks thinking content.
///
/// Protocol note (Gemini / Vertex AI thought signatures): `thoughtSignature`
/// is an encrypted representation of the model's internal thought process for
/// context replay; it can appear on ANY part type and does NOT indicate
/// thinking content. See https://ai.google.dev/gemini-api/docs/thought-signatures
pub fn is_thinking_part(thought: Option<bool>) -> bool {
    thought == Some(true)
}

/// `retainThoughtSignature`: preserves the last non-empty signature within a
/// streamed block (some backends only send it on the first delta). Does NOT
/// merge or move signatures across distinct response parts.
pub fn retain_thought_signature(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    if let Some(incoming) = incoming
        && !incoming.is_empty()
    {
        return Some(incoming.to_owned());
    }
    existing.map(str::to_owned)
}

/// Thought signatures must be base64 for Google APIs (TYPE_BYTES). The proto3
/// JSON mapping accepts both standard and URL-safe base64, and some
/// Gemini-compatible hosts return URL-safe signatures (#12637).
fn is_valid_thought_signature(signature: &str) -> bool {
    if signature.is_empty() || !signature.len().is_multiple_of(4) {
        return false;
    }
    let bytes = signature.as_bytes();
    let padding = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    padding <= 2
        && bytes[..bytes.len() - padding]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'/' | b'-' | b'_'))
}

/// `resolveThoughtSignature`: only keep signatures from the same
/// provider/model and with valid base64.
fn resolve_thought_signature(
    is_same_provider_and_model: bool,
    signature: Option<&str>,
) -> Option<String> {
    match signature {
        Some(signature) if is_same_provider_and_model && is_valid_thought_signature(signature) => {
            Some(signature.to_owned())
        }
        _ => None,
    }
}

/// `requiresToolCallId`: models via Google APIs that require explicit tool
/// call IDs in function calls/responses. Extended to Gemini 3.x+ by
/// cbaca6038 (#7494): Gemini 3 echoes tool call IDs and rejects histories
/// that drop them.
pub fn requires_tool_call_id(model_id: &str) -> bool {
    let gemini_major_version = get_gemini_major_version(model_id);
    model_id.starts_with("claude-")
        || model_id.starts_with("gpt-oss-")
        || gemini_major_version.is_some_and(|major| major >= 3)
}

/// `getGeminiMajorVersion` (`/gemini(?:-live)?-(\d+)/` on the lowercase id).
/// Unanchored like `usesGoogleThinkingLevel`: some hosts prefix the ID, e.g.
/// `randomprefix-gemini-4-argon` (v1.6.1, #12321).
fn get_gemini_major_version(model_id: &str) -> Option<u32> {
    let id = model_id.to_lowercase();
    let mut from = 0;
    while let Some(offset) = id[from..].find("gemini-") {
        let start = from + offset + "gemini-".len();
        let rest = if let Some(live) = id[start..].strip_prefix("live-") {
            live
        } else {
            &id[start..]
        };
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
        from = start;
    }
    None
}

/// `supportsMultimodalFunctionResponse`: Gemini 3+ (and any non-Gemini model)
/// accepts images nested inside `functionResponse.parts`.
fn supports_multimodal_function_response(model_id: &str) -> bool {
    match get_gemini_major_version(model_id) {
        Some(major) => major >= 3,
        None => true,
    }
}

/// `convertMessages`: internal messages to Gemini `Content[]` format.
/// Gemini has no mid-conversation system messages; the leading prompt is
/// sent as `systemInstruction` (#9548, google-shared.ts:191-193).
pub fn convert_messages(model: &Model, context: &TranscriptContext) -> Vec<Value> {
    let collapsed = crate::utils::transcript::collapse_system_messages(context);
    let conversation: Vec<Message> =
        crate::utils::transcript::without_initial_system_message(&collapsed.messages).to_vec();
    let mut contents: Vec<Value> = Vec::new();
    let requires_id = requires_tool_call_id(&model.id);
    let mut normalize_tool_call_id =
        move |id: &str, _model: &Model, _msg: &crate::types::AssistantMessage| {
            if !requires_id {
                return id.to_owned();
            }
            // The allowed set is ASCII, so `chars().take(64)` matches JS
            // `slice(0, 64)`.
            id.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .take(64)
                .collect()
        };
    let transformed_messages =
        transform_messages(&conversation, model, Some(&mut normalize_tool_call_id));

    for msg in &transformed_messages {
        match msg {
            // Unreachable post-collapse (the leading system message was
            // removed and later ones folded into it); skip defensively.
            Message::System(_) => {}
            Message::User(user) => match &user.content {
                UserContent::Text(text) => {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{"text": sanitize_surrogates(text)}],
                    }));
                }
                UserContent::Blocks(blocks) => {
                    let parts: Vec<Value> = blocks
                        .iter()
                        .map(|item| match item {
                            UserContentBlock::Text(text) => {
                                json!({"text": sanitize_surrogates(&text.text)})
                            }
                            UserContentBlock::Image(image) => json!({
                                "inlineData": {
                                    "mimeType": image.mime_type,
                                    "data": image.data,
                                },
                            }),
                        })
                        .collect();
                    if parts.is_empty() {
                        continue;
                    }
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            },
            Message::Assistant(assistant) => {
                let mut parts: Vec<Value> = Vec::new();
                // Only keep thinking blocks / signatures when the message is
                // from the same provider and model.
                let is_same_provider_and_model =
                    assistant.provider == model.provider && assistant.model == model.id;

                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            // 6138f5a07 (#7362): skip empty text blocks —
                            // unless they carry a thought signature. Gemini can
                            // attach the signature to a part whose visible text
                            // is empty and requires it echoed back; dropping it
                            // breaks the reasoning chain and the model
                            // intermittently ends mid-task turns with a
                            // thought-only STOP (empty completion, no tool
                            // call).
                            let thought_signature = resolve_thought_signature(
                                is_same_provider_and_model,
                                text.text_signature.as_deref(),
                            );
                            if text.text.trim().is_empty() && thought_signature.is_none() {
                                continue;
                            }
                            let mut part = json!({"text": sanitize_surrogates(&text.text)});
                            if let Some(signature) = thought_signature {
                                part["thoughtSignature"] = json!(signature);
                            }
                            parts.push(part);
                        }
                        AssistantContent::Thinking(thinking) => {
                            // Same provider AND same model: keep as a thought
                            // part; otherwise convert to plain text (no tags to
                            // avoid the model mimicking them).
                            if is_same_provider_and_model {
                                let thought_signature = resolve_thought_signature(
                                    is_same_provider_and_model,
                                    thinking.thinking_signature.as_deref(),
                                );
                                // Same rule as text blocks (6138f5a07): an
                                // empty thinking block is dropped only when it
                                // carries no signature (mirrors the anthropic
                                // converter's handling).
                                if thinking.thinking.trim().is_empty()
                                    && thought_signature.is_none()
                                {
                                    continue;
                                }
                                let mut part = json!({
                                    "thought": true,
                                    "text": sanitize_surrogates(&thinking.thinking),
                                });
                                if let Some(signature) = thought_signature {
                                    part["thoughtSignature"] = json!(signature);
                                }
                                parts.push(part);
                            } else {
                                // Cross-provider/model: the signature is
                                // unusable, empty blocks stay dropped.
                                if thinking.thinking.trim().is_empty() {
                                    continue;
                                }
                                parts
                                    .push(json!({"text": sanitize_surrogates(&thinking.thinking)}));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            let mut function_call = json!({
                                "name": call.name,
                                "args": call.arguments,
                            });
                            if requires_id {
                                function_call["id"] = json!(call.id);
                            }
                            let mut part = json!({"functionCall": function_call});
                            if let Some(signature) = resolve_thought_signature(
                                is_same_provider_and_model,
                                call.thought_signature.as_deref(),
                            ) {
                                part["thoughtSignature"] = json!(signature);
                            }
                            parts.push(part);
                        }
                    }
                }

                if parts.is_empty() {
                    continue;
                }
                contents.push(json!({"role": "model", "parts": parts}));
            }
            Message::ToolResult(result) => {
                // Extract text and image content.
                let text_result = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ToolResultContent::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let image_content: Vec<&crate::types::ImageContent> =
                    if model.input.contains(&InputModality::Image) {
                        result
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ToolResultContent::Image(image) => Some(image),
                                _ => None,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };

                let has_text = !text_result.trim().is_empty();
                let has_images = !image_content.is_empty();

                // Gemini 3+ models support multimodal function responses with
                // images nested inside functionResponse.parts. Claude and other
                // non-Gemini models behind Cloud Code Assist / Gemini < 3 still
                // need a separate user image turn.
                let model_supports_multimodal = supports_multimodal_function_response(&model.id);

                // "output" key for success, "error" key for errors (SDK docs).
                let response_value = if has_text {
                    sanitize_surrogates(&text_result).to_owned()
                } else if has_images {
                    "(see attached image)".to_owned()
                } else {
                    String::new()
                };

                let image_parts: Vec<Value> = image_content
                    .iter()
                    .map(|image| {
                        json!({
                            "inlineData": {
                                "mimeType": image.mime_type,
                                "data": image.data,
                            },
                        })
                    })
                    .collect();

                let mut function_response = json!({
                    "name": result.tool_name,
                    "response": if result.is_error {
                        json!({"error": response_value})
                    } else {
                        json!({"output": response_value})
                    },
                });
                if has_images && model_supports_multimodal {
                    function_response["parts"] = Value::Array(image_parts.clone());
                }
                if requires_id {
                    function_response["id"] = json!(result.tool_call_id);
                }
                let function_response_part = json!({"functionResponse": function_response});

                // Cloud Code Assist API requires all function responses in a
                // single user turn; merge into a trailing user turn that
                // already carries function responses.
                let merge_into_last = contents.last().is_some_and(|last| {
                    last.get("role").and_then(Value::as_str) == Some("user")
                        && last
                            .get("parts")
                            .and_then(Value::as_array)
                            .is_some_and(|parts| {
                                parts
                                    .iter()
                                    .any(|part| part.get("functionResponse").is_some())
                            })
                });
                if merge_into_last {
                    // invariant: merge_into_last implies last has a parts array
                    if let Some(parts) = contents
                        .last_mut()
                        .and_then(|last| last.get_mut("parts"))
                        .and_then(Value::as_array_mut)
                    {
                        parts.push(function_response_part);
                    }
                } else {
                    contents.push(json!({
                        "role": "user",
                        "parts": [function_response_part],
                    }));
                }

                // For Gemini < 3, add images in a separate user message.
                if has_images && !model_supports_multimodal {
                    let mut parts = vec![json!({"text": "Tool result image:"})];
                    parts.extend(image_parts);
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
        }
    }

    contents
}

/// JSON Schema meta-declarations stripped by `sanitizeForOpenApi`.
const JSON_SCHEMA_META_DECLARATIONS: [&str; 8] = [
    "$schema",
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "$vocabulary",
    "$comment",
    "$defs",
    // pre-draft-2019-09 equivalent of $defs
    "definitions",
];

/// `sanitizeForOpenApi`: strips meta-declarations from a schema object.
/// Arrays pass through untouched (upstream does not recurse into them).
fn sanitize_for_open_api(schema: &Value) -> Value {
    let Value::Object(object) = schema else {
        return schema.clone();
    };
    object
        .iter()
        .filter(|(key, _)| !JSON_SCHEMA_META_DECLARATIONS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), sanitize_for_open_api(value)))
        .collect::<serde_json::Map<String, Value>>()
        .into()
}

const JSON_SCHEMA_NAME_MAPS: [&str; 6] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];
const JSON_SCHEMA_SUBSCHEMAS: [&str; 16] = [
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
    "contentSchema",
];

fn rewrite_const_as_enum(schema: &Value, is_name_map: bool) -> Value {
    match schema {
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| rewrite_const_as_enum(value, false))
                .collect(),
        ),
        Value::Object(object) => {
            let mut result = object
                .iter()
                .map(|(key, value)| {
                    let value = if is_name_map || JSON_SCHEMA_SUBSCHEMAS.contains(&key.as_str()) {
                        rewrite_const_as_enum(value, false)
                    } else if JSON_SCHEMA_NAME_MAPS.contains(&key.as_str()) {
                        rewrite_const_as_enum(value, true)
                    } else {
                        value.clone()
                    };
                    (key.clone(), value)
                })
                .collect::<serde_json::Map<String, Value>>();
            if !is_name_map
                && !result.contains_key("enum")
                && let Some(literal @ (Value::String(_) | Value::Number(_))) =
                    result.get("const").cloned()
            {
                result.remove("const");
                result.insert("enum".to_owned(), json!([literal]));
            }
            result.into()
        }
        _ => schema.clone(),
    }
}

/// `convertTools`: tools to Gemini function-declaration format. By default
/// uses `parametersJsonSchema`, rewriting string and number `const` keywords
/// to single-value `enum`s; `use_parameters` selects
/// the legacy OpenAPI 3.03 `parameters` field with meta keys stripped (Cloud
/// Code Assist with Claude models). `None` for an empty tool list.
pub fn convert_tools(
    tools: &[Tool],
    use_parameters: bool,
    supports_strict_mode: bool,
) -> Result<Option<Value>, String> {
    if tools.is_empty() {
        return Ok(None);
    }
    let declarations: Vec<Value> = tools
        .iter()
        .map(|tool| {
            // google-shared.ts:327-338 (7915cdac6): strict tools send the
            // converted subset into both wire fields.
            let strict = resolve_json_schema_strict_sampling(tool, supports_strict_mode)?;
            let parameters = get_json_schema_tool_parameters(tool, strict)?;
            let declaration = if use_parameters {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": sanitize_for_open_api(&parameters),
                })
            } else {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parametersJsonSchema": rewrite_const_as_enum(&parameters, false),
                })
            };
            Ok(declaration)
        })
        .collect::<Result<_, String>>()?;
    Ok(Some(json!([{ "functionDeclarations": declarations }])))
}

/// `supportsGoogleStrictToolSampling`: Gemini 3+ enforces required function
/// parameters in validated tool-calling modes. `compat.supportsStrictMode`
/// overrides the model-ID detection, e.g. for Gemini models served under IDs
/// without the version (v1.6.1, #12321).
pub fn supports_google_strict_tool_sampling(model: &crate::types::Model) -> bool {
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.supports_strict_mode)
        .unwrap_or_else(|| get_gemini_major_version(&model.id).is_some_and(|major| major >= 3))
}

/// `mapToolChoice`: tool choice string to Gemini `FunctionCallingConfigMode`.
/// Unknown values fall back to AUTO (upstream `default` arm).
pub fn map_tool_choice(choice: &str) -> &'static str {
    match choice {
        "none" => "NONE",
        "any" => "ANY",
        _ => "AUTO",
    }
}

/// `resolveGoogleFunctionCallingMode`. The strict-mode probe runs first and
/// can fail (strict `require` tool on an unsupported model), matching
/// upstream's throw-before-toolChoice order.
pub fn resolve_google_function_calling_mode(
    tools: &[Tool],
    tool_choice: Option<&str>,
    supports_strict_mode: bool,
) -> Result<Option<&'static str>, String> {
    let mut use_strict_mode = false;
    for tool in tools {
        if resolve_json_schema_strict_sampling(tool, supports_strict_mode)? == Some(true) {
            use_strict_mode = true;
            break;
        }
    }
    if tool_choice == Some("none") || tool_choice == Some("any") {
        // invariant: tool_choice is one of these two values here
        return Ok(Some(map_tool_choice(tool_choice.unwrap_or("auto"))));
    }
    if use_strict_mode {
        return Ok(Some("VALIDATED"));
    }
    Ok(tool_choice.map(map_tool_choice))
}

/// `mapStopReason`: Gemini `FinishReason` (wire string) to our `StopReason`;
/// unknown reasons are an error (the API may add new values — upstream's
/// `never` check throws).
pub fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" => Ok(StopReason::Length),
        // Per-request token limit reached before generation completed; pi
        // does not resume with the continuation token (v1.6.0, #12103).
        "CONTINUATION" => Ok(StopReason::Length),
        "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "SAFETY"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION"
        | "IMAGE_OTHER"
        | "RECITATION"
        | "FINISH_REASON_UNSPECIFIED"
        | "OTHER"
        | "LANGUAGE"
        | "MALFORMED_FUNCTION_CALL"
        | "UNEXPECTED_TOOL_CALL"
        | "NO_IMAGE"
        | "MISSING_THOUGHT_SIGNATURE"
        | "MALFORMED_RESPONSE"
        | "ESCALATION"
        | "PUP_LIMITED_DISABLED"
        | "MODEL_ARMOR" => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

/// `retryGoogleRequest` (b9d360a2c, #7471): run the initial Google GenAI
/// request under the shared provider retry policy (408/409/429/5xx with
/// backoff, honoring retry-after), mirroring how the Anthropic and OpenAI
/// adapters wrap their initial request in `retryProviderRequest`.
///
/// Upstream additionally normalizes the `@google/genai` SDK's `ApiError`
/// (which has `status` but no `headers` property) so `retryProviderRequest`'s
/// provider-error guard recognizes it; rpi adapters construct
/// [`ProviderErrorInfo`] from the raw reqwest response, which always carries
/// both fields, so no normalization is needed here. Opt-in via
/// `StreamOptions::max_retries`; the default (unset) performs no retries.
pub async fn retry_google_request<T, F, Fut>(
    request: F,
    model: &crate::types::Model,
    options: &StreamOptions,
) -> Result<T, RetryError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ProviderErrorInfo>>,
{
    retry_provider_request(
        request,
        ProviderRetryOptions {
            max_retries: options.max_retries,
            max_retry_delay_ms: options.max_retry_delay_ms,
            // v1.6.1 (#12376): failed attempts reach `onResponse` with their
            // status and no headers.
            on_error_response: crate::utils::on_error_response::stream_error_callback(
                options.on_response.as_ref(),
                model,
            ),
            ..Default::default()
        },
        options.signal.as_ref(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R2-A08 (#12637): URL-safe base64 characters `-` and `_` are accepted
    /// by thought-signature validation and survive replay.
    #[test]
    fn thought_signature_accepts_url_safe_base64() {
        assert!(is_valid_thought_signature("AY89a18tFAnVDb0ig_7rIyoV"));
        assert!(is_valid_thought_signature("abc-def_ghi="));
        assert_eq!(
            resolve_thought_signature(true, Some("AY89a18tFAnVDb0ig_7rIyoV")),
            Some("AY89a18tFAnVDb0ig_7rIyoV".to_owned())
        );
        assert_eq!(
            resolve_thought_signature(false, Some("AY89a18tFAnVDb0ig_7rIyoV")),
            None
        );
        // Length % 4 and invalid characters still reject.
        assert!(!is_valid_thought_signature("abc"));
        assert!(!is_valid_thought_signature("abc$def_"));
    }

    fn map_model(map: serde_json::Value) -> crate::types::Model {
        let mut value = serde_json::json!({
            "id": "gemini-3-pro", "name": "Gemini 3 Pro",
            "api": "google-generative-ai", "provider": "google",
            "baseUrl": "https://generativelanguage.googleapis.com",
            "reasoning": true, "input": ["text"],
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
            "contextWindow": 1000000, "maxTokens": 60000
        });
        value
            .as_object_mut()
            .expect("object")
            .extend(map.as_object().cloned().unwrap_or_default());
        serde_json::from_value(value).expect("model")
    }

    /// `resolveGoogleThinkingLevel` (#9455, 16235fd93): direct levels pass
    /// through; `thinkingLevelMap` string entries win (lowercased); results
    /// must be one of minimal/low/medium/high — anything else is an error
    /// with the `provider/model: level -> mapped` shape. (`off` no longer
    /// resolves to `high` — callers disable or clamp before resolving;
    /// G2: old expectation `Ok(High)`.)
    #[test]
    fn resolve_google_thinking_level_off_map_and_errors() {
        use crate::types::{ModelThinkingLevel as M, ThinkingLevel as T};

        let plain = map_model(serde_json::json!({}));
        // #9455: off without a mapping is an error (callers never pass it
        // after the stream_simple early return / disabled-config clamp).
        assert_eq!(
            resolve_google_thinking_level(&plain, M::Off),
            Err("Unsupported Google thinking level mapping for google/gemini-3-pro: off -> undefined".to_owned())
        );
        // A mapped off entry still resolves through the map.
        let mapped_off = map_model(serde_json::json!({
            "thinkingLevelMap": {"off": "low"}
        }));
        assert_eq!(
            resolve_google_thinking_level(&mapped_off, M::Off),
            Ok(T::Low)
        );
        // Direct levels pass through.
        assert_eq!(
            resolve_google_thinking_level(&plain, M::Medium),
            Ok(T::Medium)
        );
        // v1.6.1 (#12184): xhigh resolves to XHIGH; max stays an error
        // (was: both were latent clamps).
        assert_eq!(
            resolve_google_thinking_level(&plain, M::Xhigh),
            Ok(T::Xhigh)
        );
        assert_eq!(
            resolve_google_thinking_level(&plain, M::Max),
            Err("Unsupported Google thinking level mapping for google/gemini-3-pro: max -> undefined".to_owned())
        );

        // Mapped entries win and are lowercased.
        let mapped = map_model(serde_json::json!({
            "thinkingLevelMap": {"high": "HIGH", "low": "Minimal", "xhigh": "high"}
        }));
        assert_eq!(resolve_google_thinking_level(&mapped, M::High), Ok(T::High));
        assert_eq!(
            resolve_google_thinking_level(&mapped, M::Low),
            Ok(T::Minimal)
        );
        assert_eq!(
            resolve_google_thinking_level(&mapped, M::Xhigh),
            Ok(T::High)
        );

        // An invalid mapping string is an error naming the mapping.
        let invalid = map_model(serde_json::json!({
            "thinkingLevelMap": {"medium": "ultra"}
        }));
        assert_eq!(
            resolve_google_thinking_level(&invalid, M::Medium),
            Err("Unsupported Google thinking level mapping for google/gemini-3-pro: medium -> ultra".to_owned())
        );
    }

    /// `gemini-live-*` must parse as Gemini versions: the `gemini-live-`
    /// prefix is tried before `gemini-` (upstream
    /// `/^gemini(?:-live)?-(\d+)/` on google-shared.ts:81).
    #[test]
    fn get_gemini_major_version_live_prefix() {
        assert_eq!(get_gemini_major_version("gemini-live-3-001"), Some(3));
        assert_eq!(get_gemini_major_version("gemini-live-2-001"), Some(2));
    }

    /// Fractional versions parse as their leading major digits
    /// (`gemini-2.5-pro` → 2), anchoring the existing behavior.
    #[test]
    fn get_gemini_major_version_plain_prefix() {
        assert_eq!(get_gemini_major_version("gemini-2.5-pro"), Some(2));
        assert_eq!(get_gemini_major_version("gemini-3-pro"), Some(3));
    }

    #[test]
    fn get_gemini_major_version_non_gemini() {
        assert_eq!(get_gemini_major_version("claude-sonnet"), None);
        assert_eq!(get_gemini_major_version("gemini-"), None);
        assert_eq!(get_gemini_major_version("gemini-live-"), None);
    }

    /// `requires_tool_call_id`: gemini-live-3+ requires tool call IDs
    /// (bug: wrong prefix order made this return false).
    #[test]
    fn requires_tool_call_id_live_gemini3() {
        assert!(requires_tool_call_id("gemini-live-3-001"));
        assert!(!requires_tool_call_id("gemini-live-2-001"));
        assert!(!requires_tool_call_id("gemini-2.5-pro"));
    }

    /// #9455 (16235fd93): `usesGoogleThinkingLevel` — discrete
    /// `thinkingLevel` control for Gemini 3 Pro/Flash (with or without minor
    /// versions), the -latest flash aliases, and hosted Gemma 4.
    #[test]
    fn uses_google_thinking_level_matches_discrete_level_families() {
        let model_with_id = |id: &str| {
            let mut model = map_model(serde_json::json!({}));
            model.id = id.to_owned();
            model
        };
        for id in [
            "gemini-3-pro",
            "gemini-3-pro-preview",
            "gemini-3.1-pro-preview",
            "gemini-3-flash-preview",
            "gemini-3.8-flash",
            "gemini-4-argon",
            "gemini-10-future",
            "gemini-flash-latest",
            "gemini-flash-lite-latest",
            "gemma-4-27b",
            "gemma4-31b",
            "prefix-gemini-3.1-pro-preview",
            "gemini-30-pro-x",
        ] {
            assert!(uses_google_thinking_level(&model_with_id(id)), "{id}");
        }
        for id in [
            "gemini-2.5-flash",
            "gemini-2.5-pro",
            "gemini-3-tts", // not pro/flash
            "gemma-3-12b",
            "claude-sonnet-4.6",
        ] {
            assert!(!uses_google_thinking_level(&model_with_id(id)), "{id}");
        }
    }

    /// #9455: `getDisabledGoogleThinkingConfig` — disabling uses each model's
    /// own supported levels (lowest supported discrete level for
    /// level-controlled models that cannot turn thinking off; budget 0
    /// otherwise), never a family-hardcoded MINIMAL/LOW.
    #[test]
    fn disabled_google_thinking_config_uses_supported_levels() {
        // Level-controlled model without off: lowest supported level wins
        // (upstream "uses the lowest supported level when reasoning is
        // omitted" — gemini-3.8-flash with low/medium/high).
        let model = map_model(serde_json::json!({
            "id": "gemini-3.8-flash",
            "thinkingLevelMap": {"off": null, "minimal": null, "low": "low", "medium": "medium", "high": "high", "xhigh": null, "max": null}
        }));
        assert_eq!(
            get_disabled_google_thinking_config(&model),
            serde_json::json!({"thinkingLevel": "LOW"})
        );

        // Level-controlled model with off support: full disable via budget.
        let model = map_model(serde_json::json!({
            "id": "gemini-3.8-flash",
            "thinkingLevelMap": {"off": "none", "low": "low", "high": "high"}
        }));
        assert_eq!(
            get_disabled_google_thinking_config(&model),
            serde_json::json!({"thinkingBudget": 0})
        );

        // Gemini 2.x: budget-based disable.
        let model = map_model(serde_json::json!({"id": "gemini-2.5-flash"}));
        assert_eq!(
            get_disabled_google_thinking_config(&model),
            serde_json::json!({"thinkingBudget": 0})
        );
    }

    #[test]
    fn gemini_const_rewrite_preserves_literal_data_and_proto_names() {
        let parameters = json!({
            "type": "object",
            "properties": {
                "origin": {"type": "string", "const": "zq-src-7"},
                "level": {"const": 1},
                "flag": {"type": "boolean", "const": true},
                "__proto__": {"const": "property-schema"},
                "literal": {
                    "default": {"const": "default-data"},
                    "example": {"const": "example-data"},
                    "examples": [{"const": "examples-data"}],
                    "enum": [{"const": "enum-data"}]
                }
            },
            "$defs": {"__proto__": {"const": "definition-schema"}},
            "__proto__": {"const": "literal-root-data"},
            "additionalProperties": {"const": "additional"}
        });
        let original = parameters.clone();
        let tools: Vec<Tool> = serde_json::from_value(json!([{
            "name": "t", "description": "d", "parameters": parameters
        }]))
        .expect("tool");
        let converted = convert_tools(&tools, false, false)
            .expect("convert tools")
            .expect("declarations");
        let schema = &converted[0]["functionDeclarations"][0]["parametersJsonSchema"];
        assert_eq!(schema["properties"]["origin"]["enum"], json!(["zq-src-7"]));
        assert!(schema["properties"]["origin"].get("const").is_none());
        assert_eq!(schema["properties"]["level"]["enum"], json!([1]));
        assert_eq!(schema["properties"]["flag"]["const"], json!(true));
        assert_eq!(
            schema["properties"]["__proto__"]["enum"],
            json!(["property-schema"])
        );
        assert_eq!(
            schema["$defs"]["__proto__"]["enum"],
            json!(["definition-schema"])
        );
        assert_eq!(
            schema["properties"]["literal"],
            original["properties"]["literal"]
        );
        assert_eq!(schema["__proto__"], original["__proto__"]);
        assert_eq!(
            schema["additionalProperties"]["enum"],
            json!(["additional"])
        );
    }

    /// #9455: `toGoogleThinkingLevel` — 1:1 map (no per-family collapse).
    #[test]
    fn to_google_thinking_level_is_one_to_one() {
        use crate::types::ThinkingLevel as T;
        assert_eq!(
            to_google_thinking_level(T::Minimal),
            GoogleThinkingLevel::Minimal
        );
        assert_eq!(to_google_thinking_level(T::Low), GoogleThinkingLevel::Low);
        assert_eq!(
            to_google_thinking_level(T::Medium),
            GoogleThinkingLevel::Medium
        );
        assert_eq!(to_google_thinking_level(T::High), GoogleThinkingLevel::High);
        // v1.6.1 (#12184): xhigh maps to XHIGH; max is not a resolved level
        // and falls back to high.
        assert_eq!(
            to_google_thinking_level(T::Xhigh),
            GoogleThinkingLevel::Xhigh
        );
        assert_eq!(to_google_thinking_level(T::Max), GoogleThinkingLevel::High);
    }
}
