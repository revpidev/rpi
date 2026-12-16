use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use jsonschema::Validator;

use rpi_ai::models_json::ModelsJson;
use rpi_ai::types::{ModelThinkingLevel, Transport};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::keybindings::{self, KeyBindingValue};
use crate::core::settings_manager::{
    BranchSummarySettings, CacheWarmingMode, CodemodeSettings, CompactionSettings,
    DefaultProjectTrust, DoubleEscapeAction, FullscreenExitOutput, ImageSettings, MarkdownSettings,
    NoticeSettings, PackageSource, QuietStartupSetting, RetrySettings, SessionShareDestination,
    SkillsSetting, TerminalSettings, ThinkingBudgetsSettings, TimeoutSetting, TreeFilterMode,
    UsageDocument, WarningSettings, WheelScrollLinesSetting,
};
use crate::core::themes::{ALLOWED_COLOR_KEYS, REQUIRED_COLOR_KEYS, ThemeJson};

pub const SCHEMA_COMMENT: &str = "Generated from the rpi typed configuration models by scripts/sync-config-schemas.py. Do not edit it manually; run the script to regenerate.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum QueueModeDocument {
    All,
    OneAtATime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TuiModeDocument {
    Regular,
    Fullscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScrollbarModeDocument {
    Hidden,
    Auto,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StatusLineType {
    Command,
    Items,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StatusLinePlacement {
    Replace,
    Widget,
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StatusLineNumberFormat {
    Compact,
    Exact,
}

/// `statusLine.liveTokens.calculation` (ADR-0049 decision 6 / V19-07): the
/// streaming calculation policy. The host schema is a strict enum: an
/// illegal value is a `statusLine` scope validation error (startup: empty
/// settings plus the error; reload: the previous in-memory settings stay),
/// while the statusline plugin's own raw parser only falls its own policy
/// back to `auto`. The two channels are deliberately not the same guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StatusLineLiveCalculation {
    Auto,
    Estimate,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct StatusLineLiveTokensOptions {
    pub refresh_ms: Option<u64>,
    /// Missing = `auto`; `estimate` shows the lightweight heuristic with `~` while streaming.
    pub calculation: Option<StatusLineLiveCalculation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum StatusLineLiveTokens {
    Enabled(bool),
    Options(StatusLineLiveTokensOptions),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct StatusLineDocument {
    #[serde(rename = "type")]
    pub mode: Option<StatusLineType>,
    pub command: Option<String>,
    pub items: Option<Vec<String>>,
    pub placement: Option<StatusLinePlacement>,
    pub timeout_ms: Option<u64>,
    pub padding: Option<u64>,
    pub refresh_ms: Option<u64>,
    pub live_tokens: Option<StatusLineLiveTokens>,
    pub separator: Option<String>,
    pub refresh_interval: Option<u64>,
    pub use_colors: Option<bool>,
    pub number_format: Option<StatusLineNumberFormat>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
#[schemars(extend("additionalProperties" = true))]
pub struct SettingsDocument {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub last_changelog_version: Option<String>,
    /// Last seen changelog version per extension package.
    pub extension_changelog_versions: Option<BTreeMap<String, String>>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<ModelThinkingLevel>,
    pub model_thinking_levels: Option<BTreeMap<String, ModelThinkingLevel>>,
    pub transport: Option<Transport>,
    /// Destination used by /share. "auto" and "gist" create a GitHub gist; "radius" is recognized but unsupported and fails explicitly.
    pub session_share_destination: Option<SessionShareDestination>,
    pub steering_mode: Option<QueueModeDocument>,
    pub follow_up_mode: Option<QueueModeDocument>,
    pub theme: Option<String>,
    pub compaction: Option<CompactionSettings>,
    pub branch_summary: Option<BranchSummarySettings>,
    pub retry: Option<RetrySettings>,
    pub hide_thinking_block: Option<bool>,
    pub external_editor: Option<String>,
    pub shell_path: Option<String>,
    pub quiet_startup: Option<QuietStartupSetting>,
    pub default_project_trust: Option<DefaultProjectTrust>,
    pub shell_command_prefix: Option<String>,
    pub npm_command: Option<Vec<String>>,
    pub collapse_changelog: Option<bool>,
    pub enable_analytics: Option<bool>,
    pub tracking_id: Option<String>,
    pub packages: Option<Vec<PackageSource>>,
    pub extensions: Option<Vec<String>>,
    pub device_id: Option<String>,
    pub skills: Option<SkillsSetting>,
    pub prompts: Option<Vec<String>>,
    pub themes: Option<Vec<String>>,
    pub enable_skill_commands: Option<bool>,
    pub terminal: Option<TerminalSettings>,
    pub images: Option<ImageSettings>,
    pub enabled_models: Option<Vec<String>>,
    pub default_tools: Option<Vec<String>>,
    pub double_escape_action: Option<DoubleEscapeAction>,
    pub tree_filter_mode: Option<TreeFilterMode>,
    pub thinking_budgets: Option<ThinkingBudgetsSettings>,
    pub editor_padding_x: Option<u64>,
    pub output_pad: Option<u8>,
    pub autocomplete_max_visible: Option<u64>,
    pub show_hardware_cursor: Option<bool>,
    pub markdown: Option<MarkdownSettings>,
    pub warnings: Option<WarningSettings>,
    /// Which transcript notices to show (replaces the legacy `showCacheMissNotices` setting).
    pub notices: Option<NoticeSettings>,
    pub codemode: Option<CodemodeSettings>,
    pub session_dir: Option<String>,
    pub http_proxy: Option<String>,
    pub http_idle_timeout_ms: Option<TimeoutSetting>,
    pub cache_warming: Option<CacheWarmingMode>,
    pub websocket_connect_timeout_ms: Option<TimeoutSetting>,
    pub tui_mode: Option<TuiModeDocument>,
    pub fullscreen_exit_output: Option<FullscreenExitOutput>,
    pub fullscreen_scrollbar: Option<ScrollbarModeDocument>,
    pub fullscreen_copy_on_select: Option<bool>,
    pub fullscreen_wheel_scroll_lines: Option<WheelScrollLinesSetting>,
    pub queue_mode: Option<QueueModeDocument>,
    pub websockets: Option<bool>,
    pub usage: Option<UsageDocument>,
    pub status_line: Option<StatusLineDocument>,
    pub version_check_url: Option<String>,
    pub model_catalog_url: Option<String>,
    pub subagents: Option<Map<String, Value>>,
}

fn normalize_js_number_fields(value: &mut Value) {
    const FLOORED_FIELDS: &[&[&str]] = &[
        &["branchSummary", "reserveTokens"],
        &["retry", "maxRetries"],
        &["retry", "baseDelayMs"],
        &["retry", "maxAgentDelayMs"],
        &["retry", "maxDelayMs"],
        &["retry", "provider", "timeoutMs"],
        &["retry", "provider", "maxRetries"],
        &["retry", "provider", "maxRetryDelayMs"],
        &["terminal", "imageWidthCells"],
        &["codemode", "inlineBudget"],
        &["usage", "timeoutMs"],
        &["fullscreenWheelScrollLines"],
        &["editorPaddingX"],
        &["autocompleteMaxVisible"],
    ];
    for path in FLOORED_FIELDS {
        let Some(field) = path
            .iter()
            .try_fold(&mut *value, |current, segment| current.get_mut(*segment))
        else {
            continue;
        };
        if let Some(number) = field.as_f64()
            && number.is_finite()
        {
            *field = Value::from(number.floor() as u64);
        }
    }
}

pub fn validate_settings_document(value: &Value) -> Result<SettingsDocument, String> {
    static VALIDATOR: OnceLock<Validator> = OnceLock::new();
    VALIDATOR
        .get_or_init(|| Validator::new(&settings_schema()).expect("settings schema validator"))
        .validate(value)
        .map_err(|error| error.to_string())?;
    decode_settings_document(value)
}

pub fn validate_runtime_settings_document(value: &Value) -> Result<SettingsDocument, String> {
    static VALIDATORS: OnceLock<(Validator, Validator)> = OnceLock::new();
    let (usage, status_line) = VALIDATORS.get_or_init(|| {
        let schema = settings_schema();
        let definitions = schema["$defs"].clone();
        let scoped = |name: &str| {
            Validator::new(&serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$defs": definitions.clone(),
                "$ref": format!("#/$defs/{name}"),
            }))
            .expect("scoped settings schema validator")
        };
        (scoped("UsageDocument"), scoped("StatusLineDocument"))
    });
    for (field, validator) in [("usage", usage), ("statusLine", status_line)] {
        if let Some(scoped) = value.get(field) {
            validator
                .validate(scoped)
                .map_err(|error| format!("{field}: {error}"))?;
        }
    }
    decode_settings_document(value)
}

fn decode_settings_document(value: &Value) -> Result<SettingsDocument, String> {
    let mut normalized = value.clone();
    normalize_js_number_fields(&mut normalized);
    let document: SettingsDocument =
        serde_json::from_value(normalized).map_err(|error| error.to_string())?;
    if let Some(usage) = &document.usage {
        for (name, provider) in &usage.providers {
            if name.is_empty() {
                return Err("usage.providers keys must not be empty".to_string());
            }
            let script = match provider {
                crate::core::settings_manager::UsageProviderSetting::Script(script) => script,
                crate::core::settings_manager::UsageProviderSetting::Detailed(config) => {
                    &config.script
                }
            };
            if script.is_empty() {
                return Err(format!("usage.providers.{name}.script must not be empty"));
            }
        }
    }
    Ok(document)
}

pub fn validate_keybindings_document(value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .cloned()
        .ok_or_else(|| "top level is not a JSON object".to_string())?;
    let mut fields = object;
    if let Some(schema) = fields.remove("$schema")
        && !schema.is_string()
    {
        return Err("$schema must be a string".to_string());
    }
    let _: BTreeMap<String, KeyBindingValue> =
        serde_json::from_value(Value::Object(fields)).map_err(|error| error.to_string())?;
    Ok(())
}

fn with_public_metadata(mut schema: Value, name: &str) -> Value {
    schema["$id"] = format!("https://revpi.dev/schemas/{name}").into();
    schema["$comment"] = SCHEMA_COMMENT.into();
    schema
}

fn remove_nullable_options(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(options)) = map.get_mut("anyOf") {
                options.retain(|option| option["type"] != "null");
            }
            if let Some(Value::Array(types)) = map.get_mut("type") {
                types.retain(|kind| kind != "null");
            }
            for child in map.values_mut() {
                remove_nullable_options(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                remove_nullable_options(child);
            }
        }
        _ => {}
    }
}

fn use_js_numbers(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("integer")
                || map
                    .get("type")
                    .and_then(Value::as_array)
                    .is_some_and(|types| types.iter().any(|kind| kind == "integer"))
            {
                map.insert("type".to_string(), "number".into());
            }
            for child in map.values_mut() {
                use_js_numbers(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                use_js_numbers(child);
            }
        }
        _ => {}
    }
}

pub fn settings_schema() -> Value {
    let mut schema = serde_json::to_value(schemars::schema_for!(SettingsDocument))
        .expect("serialize settings schema");
    remove_nullable_options(&mut schema);
    use_js_numbers(&mut schema);
    for definition in ["CompactionSettings", "CompactionModelOverride"] {
        for property in ["reserveTokens", "keepRecentTokens"] {
            let schema = &mut schema["$defs"][definition]["properties"][property];
            if !schema.is_null() {
                schema["type"] = "integer".into();
                schema["maximum"] = serde_json::json!(9_007_199_254_740_991_u64);
            }
        }
    }
    for definition in [
        "StatusLineDocument",
        "StatusLineLiveTokensOptions",
        "ThinkingBudgetsSettings",
    ] {
        if let Some(properties) = schema["$defs"][definition]["properties"].as_object_mut() {
            for property in properties.values_mut() {
                if property["type"] == "number" {
                    property["type"] = "integer".into();
                }
            }
        }
    }
    schema["$defs"]["UsageDocument"]["properties"]["refreshMs"]["type"] = "integer".into();
    let status_line = &mut schema["$defs"]["StatusLineDocument"];
    status_line["required"] = serde_json::json!(["type"]);
    status_line["properties"]["type"] = serde_json::json!({"$ref": "#/$defs/StatusLineType"});
    status_line["properties"]["command"] =
        serde_json::json!({"type": "string", "minLength": 1, "pattern": "\\S"});
    status_line["anyOf"] = serde_json::json!([
        {"properties": {"type": {"const": "command"}}, "required": ["command"]},
        {"properties": {"type": {"const": "items"}}}
    ]);
    schema["$defs"]["UsageDocument"]["properties"]["providers"]["propertyNames"] =
        serde_json::json!({"minLength": 1});
    schema["properties"]["outputPad"] = serde_json::json!({"type": "integer", "enum": [0, 1]});
    with_public_metadata(schema, "settings.schema.json")
}

pub fn models_schema() -> Value {
    with_public_metadata(ModelsJson::schema_document(), "models.schema.json")
}

pub fn keybindings_schema() -> Value {
    let mut properties = Map::new();
    properties.insert(
        "$schema".to_string(),
        serde_json::json!({"type": "string", "description": "JSON Schema reference."}),
    );
    for (id, definition) in keybindings::keybinding_definitions() {
        properties.insert(
            id.clone(),
            serde_json::json!({
                "$ref": "#/$defs/KeybindingValue",
                "description": definition.description,
            }),
        );
    }
    let key_value = serde_json::to_value(schemars::schema_for!(KeyBindingValue))
        .expect("serialize keybinding value");
    with_public_metadata(
        serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": properties,
            "additionalProperties": {"$ref": "#/$defs/KeybindingValue"},
            "$defs": {"KeybindingValue": key_value},
        }),
        "keybindings.schema.json",
    )
}

pub fn theme_schema() -> Value {
    let mut schema = with_public_metadata(
        serde_json::to_value(schemars::schema_for!(ThemeJson)).expect("serialize theme schema"),
        "theme.schema.json",
    );
    schema["title"] = "Rpi Coding Agent Theme".into();
    schema["description"] = "Theme schema for the rpi coding agent".into();
    schema["additionalProperties"] = false.into();
    schema["required"] = serde_json::json!(["name", "colors"]);
    let mut color_properties = Map::new();
    for key in ALLOWED_COLOR_KEYS {
        color_properties.insert(
            (*key).to_string(),
            serde_json::json!({"$ref": "#/$defs/ColorValue"}),
        );
    }
    schema["properties"]["colors"]["properties"] = Value::Object(color_properties);
    schema["properties"]["colors"]["required"] =
        serde_json::to_value(REQUIRED_COLOR_KEYS).expect("required color keys");
    schema["properties"]["colors"]["additionalProperties"] = false.into();
    schema["$defs"]["ThemeExport"]["additionalProperties"] = false.into();
    schema
}

/// `mcp.schema.json` (R2-M04): the published `mcp.json` JSON Schema. Built
/// from the same fields the MCP config loader validates (upstream
/// `packages/coding-agent/schemas/mcp.schema.json` @ 23b38e60), branded to
/// revpi.dev and closed with `additionalProperties: false`.
pub fn mcp_schema() -> Value {
    let protocol = serde_json::json!({
        "anyOf": [
            {
                "const": "auto",
                "description": "initialize, and the stateless revision only for servers that reject it (default)."
            },
            {
                "const": "2026-07-28",
                "description": "Only the stateless revision, also for servers that speak both."
            }
        ],
        "description": "MCP protocol revision to use.",
        "default": "auto"
    });
    let exposure = serde_json::json!({
        "$ref": "#/$defs/McpExposure",
        "description": "How the server's tools reach the model.",
        "default": "codemode"
    });
    let tool_exposure = serde_json::json!({
        "type": "object",
        "additionalProperties": {
            "$ref": "#/$defs/McpExposure",
            "description": "How tools reach the model."
        },
        "description": "Exposure of single tools, overriding `exposure`. Keys are tool names as the server offers them, or patterns where `*` matches any characters. An exact name wins over patterns; among patterns, the first match wins. hidden removes tools, so \"exposure\": \"hidden\" with overrides for a few tools exposes only those."
    });
    let direct_tools = serde_json::json!({
        "anyOf": [
            {"type": "boolean"},
            {"const": "search"},
            {"type": "array", "items": {"type": "string"}}
        ],
        "deprecated": true,
        "description": "Deprecated rpi compatibility alias for exposure/toolExposure: true is direct, \"search\" is deferred, and an array marks those tools direct."
    });
    let shared = |extra: Map<String, Value>| {
        let mut properties = Map::new();
        properties.insert("description".to_owned(), serde_json::json!({
            "type": "string",
            "description": "What the server offers, in a sentence. Lists the server in the system prompt, ranks its tools in tool search, and is returned by codemode's describeNamespace()."
        }));
        properties.insert(
            "enabled".to_owned(),
            serde_json::json!({
                "type": "boolean",
                "description": "Set to false to keep the entry without connecting.",
                "default": true
            }),
        );
        properties.insert("timeout".to_owned(), serde_json::json!({
            "type": "number",
            "exclusiveMinimum": 0,
            "description": "Per-request timeout in seconds. Progress notifications from the server reset it.",
            "default": 60
        }));
        properties.insert("protocol".to_owned(), protocol.clone());
        properties.insert("exposure".to_owned(), exposure.clone());
        properties.insert("toolExposure".to_owned(), tool_exposure.clone());
        properties.insert("directTools".to_owned(), direct_tools.clone());
        for (key, value) in extra {
            properties.insert(key, value);
        }
        properties
    };
    let stdio_properties = shared(Map::from_iter([
        ("type".to_owned(), serde_json::json!({"const": "stdio"})),
        (
            "command".to_owned(),
            serde_json::json!({
                "type": "string",
                "description": "One executable, not a shell command string; its arguments go in args. A leading ~/ names the home directory."
            }),
        ),
        (
            "args".to_owned(),
            serde_json::json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "Arguments passed to command."
            }),
        ),
        (
            "env".to_owned(),
            serde_json::json!({
                "type": "object",
                "additionalProperties": {"type": "string"},
                "description": "Added to the server's environment. Values may reference environment variables (${NAME}) or run a command (!cmd)."
            }),
        ),
        (
            "cwd".to_owned(),
            serde_json::json!({
                "type": "string",
                "description": "Relative paths resolve against the session working directory."
            }),
        ),
    ]));
    let http_properties = shared(Map::from_iter([
        (
            "type".to_owned(),
            serde_json::json!({
                "anyOf": [{"const": "http"}, {"const": "streamable-http"}]
            }),
        ),
        (
            "url".to_owned(),
            serde_json::json!({
                "type": "string",
                "pattern": "^https?://\\S",
                "description": "Streamable HTTP endpoint. The legacy SSE transport is not supported."
            }),
        ),
        (
            "headers".to_owned(),
            serde_json::json!({
                "type": "object",
                "additionalProperties": {"type": "string"},
                "description": "Sent with every request. Values may reference environment variables (${NAME}) or run a command (!cmd)."
            }),
        ),
        (
            "oauth".to_owned(),
            serde_json::json!({
                "$ref": "#/$defs/McpOAuth",
                "description": "OAuth client settings for servers that do not support dynamic client registration."
            }),
        ),
        (
            "auth".to_owned(),
            serde_json::json!({
                "type": "object",
                "properties": {
                    "provider": {
                        "type": "string",
                        "minLength": 1,
                        "description": "A provider name, as used with /login."
                    }
                },
                "required": ["provider"],
                "additionalProperties": false,
                "description": "Send the credential of an rpi provider instead of using OAuth. Allowed only in the user-level mcp.json, and requires an https url except on loopback hosts, since the credential is sent to url."
            }),
        ),
    ]));
    let override_properties = serde_json::json!({
        "enabled": {
            "type": "boolean",
            "description": "Overrides the user-level server's enabled state."
        },
        "exposure": {
            "$ref": "#/$defs/McpExposure",
            "description": "Overrides the user-level server's exposure."
        },
        "toolExposure": {
            "type": "object",
            "additionalProperties": {
                "$ref": "#/$defs/McpExposure",
                "description": "How tools reach the model."
            },
            "description": "Exposure of single tools, overriding `exposure`. Keys are tool names as the server offers them, or patterns where `*` matches any characters. An exact name wins over patterns; among patterns, the first match wins. hidden removes tools, so \"exposure\": \"hidden\" with overrides for a few tools exposes only those."
        }
    });
    let mcp_exposure = serde_json::json!({
        "anyOf": [
            {"const": "codemode", "description": "Callable from codemode scripts, but not declared to the model (default)."},
            {"const": "deferred", "description": "Not declared to the model until tool_search loads it; then called directly."},
            {"const": "direct", "description": "Declared to the model like a built-in tool."},
            {"const": "hidden", "description": "Registered but unreachable."},
            {"const": "codemode-deferred", "deprecated": true, "description": "Alias for \"codemode\"."}
        ]
    });
    let loopback = "(localhost|127\\.0\\.0\\.1|\\[::1\\])";
    let mcp_oauth = serde_json::json!({
        "type": "object",
        "properties": {
            "clientId": {
                "type": "string",
                "description": "Pre-registered client id. Without it, the application registers a client with the authorization server."
            },
            "clientSecret": {
                "type": "string",
                "description": "May reference environment variables (${NAME}) or run a command (!cmd)."
            },
            "callbackPort": {
                "type": "integer",
                "minimum": 1,
                "maximum": 65535,
                "description": "Port of the loopback callback server, for clients registered with a fixed redirect URI. Without callbackUrl, the redirect URI is http://127.0.0.1:<port>/callback."
            },
            "callbackUrl": {
                "type": "string",
                "pattern": format!("^http://{loopback}(:[0-9]+)?(/[^?#]*)?$"),
                "description": "Redirect URI registered for clientId: an http URI on localhost, 127.0.0.1, or [::1] without query or fragment. Without a port, the callback server listens on callbackPort or a free port, which is added to the URI; when both name a port, they must match."
            },
            "scope": {
                "type": "string",
                "description": "Scopes to request, separated by spaces. Default: the scopes the server advertises."
            },
            "clientName": {
                "type": "string",
                "pattern": "\\S",
                "description": "client_name sent with dynamic client registration, for servers that only accept known clients. Default: rpi."
            },
            "clientRegistration": {
                "anyOf": [
                    {
                        "const": "auto",
                        "description": "The application's Client ID Metadata Document when the authorization server supports them for public clients, otherwise dynamic client registration (default)."
                    },
                    {"const": "dcr", "description": "Always dynamic client registration."},
                    {
                        "const": "cimd",
                        "description": "Always the Client ID Metadata Document; sign-in fails without support. Cannot be combined with clientId or clientName."
                    }
                ],
                "description": "How rpi identifies itself without clientId. auto (default): rpi's Client ID Metadata Document on revpi.dev when the authorization server supports it, otherwise dynamic client registration; with clientName or a callbackUrl other than /callback on localhost or 127.0.0.1, always dynamic client registration. dcr: always dynamic client registration. cimd: always the document; cannot be combined with clientId or clientName, and callbackUrl must be /callback on localhost or 127.0.0.1."
            },
            "authServerMetadataUrl": {
                "type": "string",
                "pattern": format!("^(https://\\S|http://{loopback}([:/]|$))"),
                "description": "Authorization server metadata document (RFC 8414 or OpenID Connect discovery) to use instead of discovery through the server, for servers that advertise a wrong authorization server or none. The document is trusted as configured. Must use https, except on loopback hosts."
            }
        },
        "additionalProperties": false
    });
    let schema = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "$schema": {"type": "string"},
            "mcpServers": {
                "type": "object",
                "patternProperties": {
                    "^[A-Za-z0-9_-]+$": {
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": Value::Object(stdio_properties),
                                "required": ["command"],
                                "additionalProperties": false,
                                "description": "A server started as a local program that speaks MCP over stdin and stdout."
                            },
                            {
                                "type": "object",
                                "properties": Value::Object(http_properties),
                                "required": ["url"],
                                "additionalProperties": false,
                                "description": "A server reached over streamable HTTP."
                            },
                            {
                                "type": "object",
                                "properties": override_properties,
                                "additionalProperties": false,
                                "description": "A project entry without command, url, or type: overrides only enabled, exposure, and toolExposure of the user-level server with the same name and keeps the rest. Only valid in a project mcp.json."
                            }
                        ]
                    }
                },
                "additionalProperties": false,
                "description": "Servers by name. Names may contain only letters, digits, _, and -; names that differ only in - and _ count as the same server."
            },
            "autoEnableCodemode": {
                "type": "boolean",
                "default": true,
                "description": "Activate the codemode tool when a server with codemode exposure connects. A project value overrides the user-level one."
            }
        },
        "additionalProperties": false,
        "title": "Rpi MCP Servers",
        "description": "MCP server configuration for the rpi coding agent (mcp.json).",
        "$defs": {
            "McpExposure": mcp_exposure,
            "McpOAuth": mcp_oauth
        }
    });
    with_public_metadata(schema, "mcp.schema.json")
}

pub fn config_schemas() -> HashMap<&'static str, Value> {
    HashMap::from([
        ("settings.schema.json", settings_schema()),
        ("models.schema.json", models_schema()),
        ("keybindings.schema.json", keybindings_schema()),
        ("theme.schema.json", theme_schema()),
        ("mcp.schema.json", mcp_schema()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_covers_the_published_config_fields() {
        let schema = mcp_schema();
        assert_eq!(schema["$id"], "https://revpi.dev/schemas/mcp.schema.json");
        assert_eq!(schema["additionalProperties"], false);
        let entries =
            &schema["properties"]["mcpServers"]["patternProperties"]["^[A-Za-z0-9_-]+$"]["anyOf"];
        assert_eq!(entries.as_array().map(Vec::len), Some(3));
        assert_eq!(entries[0]["properties"]["protocol"]["default"], "auto");
        assert_eq!(
            entries[1]["properties"]["type"]["anyOf"][1]["const"],
            "streamable-http"
        );
        assert_eq!(
            entries[1]["properties"]["exposure"]["$ref"],
            "#/$defs/McpExposure"
        );
        assert!(entries[0]["properties"]["toolExposure"].is_object());
        assert_eq!(schema["$defs"]["McpOAuth"]["additionalProperties"], false);
        assert!(
            schema["$defs"]["McpExposure"]["anyOf"]
                .as_array()
                .is_some_and(|variants| variants
                    .iter()
                    .any(|variant| variant["const"] == "codemode-deferred"))
        );
        let validator = Validator::new(&schema).expect("mcp schema validator");
        assert!(
            validator
                .validate(&serde_json::json!({
                    "mcpServers": {
                        "docs": {
                            "type": "streamable-http",
                            "url": "https://example.com/mcp",
                            "protocol": "2026-07-28",
                            "exposure": "direct",
                            "toolExposure": {"search": "codemode"}
                        }
                    },
                    "autoEnableCodemode": false
                }))
                .is_ok()
        );
        assert!(
            validator
                .validate(&serde_json::json!({
                    "mcpServers": {"docs": {"command": "server", "unknown": true}}
                }))
                .is_err()
        );
    }

    /// V111-04 R2-B18: the legacy `radiusIntroShown` key (from the upstream
    /// 3D intro that v1.10.0 disabled) is tolerated as an unknown top-level
    /// settings key rather than rejected.
    #[test]
    fn settings_schema_tolerates_legacy_radius_intro_shown() {
        let document = serde_json::json!({"radiusIntroShown": true});
        validate_settings_document(&document).expect("unknown legacy key accepted");
    }

    #[test]
    fn settings_schema_contains_rpi_own_typed_keys() {
        let schema = settings_schema();
        assert!(schema["properties"]["usage"].is_object());
        assert!(schema["properties"]["statusLine"].is_object());
        assert!(schema["properties"]["versionCheckUrl"].is_object());
    }

    /// V19-07 FR-A R2: the host typed schema is a strict `auto|estimate`
    /// enum. A missing `calculation` (and the legacy bool / `refreshMs`-only
    /// object) stays valid; an illegal value fails the `statusLine` scope.
    #[test]
    fn live_tokens_calculation_is_a_strict_enum() {
        let schema = settings_schema();
        assert_eq!(
            schema["$defs"]["StatusLineLiveCalculation"]["enum"],
            serde_json::json!(["auto", "estimate"])
        );
        assert_eq!(
            schema["$defs"]["StatusLineLiveTokensOptions"]["properties"]["calculation"]["anyOf"][0]
                ["$ref"],
            "#/$defs/StatusLineLiveCalculation"
        );
        for valid in [
            serde_json::json!({"type": "items"}),
            serde_json::json!({"type": "items", "liveTokens": true}),
            serde_json::json!({"type": "items", "liveTokens": {"refreshMs": 500}}),
            serde_json::json!({"type": "items", "liveTokens": {"calculation": "auto"}}),
            serde_json::json!({"type": "items", "liveTokens": {"refreshMs": 300, "calculation": "estimate"}}),
            serde_json::json!({"type": "command", "command": "echo x", "liveTokens": {"calculation": "estimate"}}),
        ] {
            let document =
                validate_runtime_settings_document(&serde_json::json!({"statusLine": valid}))
                    .unwrap_or_else(|error| panic!("{valid}: {error}"));
            let live = document
                .status_line
                .expect("statusLine")
                .live_tokens
                .unwrap_or(StatusLineLiveTokens::Enabled(false));
            match (&valid["liveTokens"], live) {
                (serde_json::Value::Object(object), StatusLineLiveTokens::Options(options)) => {
                    let expected = object
                        .get("calculation")
                        .and_then(|value| value.as_str())
                        .map(|value| match value {
                            "estimate" => StatusLineLiveCalculation::Estimate,
                            _ => StatusLineLiveCalculation::Auto,
                        });
                    assert_eq!(options.calculation, expected, "{valid}");
                }
                (serde_json::Value::Bool(_), StatusLineLiveTokens::Enabled(_)) => {}
                (serde_json::Value::Null, StatusLineLiveTokens::Enabled(false)) => {}
                (value, parsed) => panic!("{value} parsed as {parsed:?}"),
            }
        }
        for invalid in [
            serde_json::json!({"type": "items", "liveTokens": {"calculation": "fast"}}),
            serde_json::json!({"type": "items", "liveTokens": {"calculation": "AUTO"}}),
            serde_json::json!({"type": "items", "liveTokens": {"calculation": true}}),
            serde_json::json!({"type": "items", "liveTokens": {"calculation": null, "refreshMs": 400}}),
        ] {
            let error =
                validate_runtime_settings_document(&serde_json::json!({"statusLine": invalid}))
                    .expect_err("illegal calculation must fail the scope");
            assert!(error.starts_with("statusLine:"), "{invalid}: {error}");
        }
    }

    #[test]
    fn invalid_usage_provider_shapes_are_rejected() {
        let error = validate_settings_document(&serde_json::json!({
            "usage": {"providers": {"deepseek": {"script": 42}}}
        }))
        .expect_err("script must be a string");
        assert!(!error.is_empty(), "{error}");
    }

    #[test]
    fn keybindings_schema_uses_the_loader_registry() {
        let schema = keybindings_schema();
        let properties = schema["properties"].as_object().expect("properties");
        assert_eq!(
            properties.len(),
            keybindings::keybinding_definitions().len() + 1
        );
        assert!(properties.contains_key("tui.editor.cursorUp"));
    }
}
