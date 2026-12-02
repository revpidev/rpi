//! Port of `packages/coding-agent/src/core/settings-manager.ts` (and the
//! `parseHttpIdleTimeoutMs` subset of `core/http-dispatcher.ts`)
//! @ pi 0.82.1 (2efa728).
//!
//! Settings are stored as an insertion-ordered JSON object
//! ([`serde_json::Map`] with `preserve_order`), the counterpart of the JS
//! object upstream casts to `Settings`: unknown keys round-trip verbatim and
//! `JSON.stringify(obj, null, 2)` key order is preserved. Typed getters apply
//! the upstream per-getter defaults; nothing is defaulted on disk.
//!
//! Intentional differences:
//! - Synchronous API: upstream serializes writes through a `Promise` write
//!   queue (`enqueueWrite`); here every setter persists inline and
//!   [`SettingsManager::flush`] is a no-op kept for API parity. Sync
//!   `std::fs` I/O mirrors the upstream `*Sync` calls — async callers must
//!   wrap calls in `tokio::task::spawn_blocking` (session_manager.rs
//!   precedent).
//! - Cross-process locking uses `fs2` flock on the settings file itself
//!   (coding-standards §9.2 pins fs2) instead of proper-lockfile's
//!   `<file>.lock` sidecar. The acquisition shape is preserved: lock only
//!   when the file exists or a write is about to happen, retry 10× with a
//!   20ms delay, contention-only retry (`ELOCKED` ↔ `WouldBlock`). When the
//!   file does not exist yet, the lock open creates it empty right before
//!   the write (proper-lockfile needs no target file); the content written
//!   immediately after is identical.
//! - Errors surface as `Result<_, RpiError>` instead of thrown exceptions;
//!   per-scope error collection (`drainErrors`) is preserved.
//! - `randomUUID()` for the analytics `trackingId` reads `/dev/urandom`
//!   (unix) with a time/pid/counter-mix fallback — no `rand`/`uuid` crate in
//!   the dependency baseline (appendix A). The fallback is not
//!   cryptographically secure; collision resistance is what matters here.
//! - Startup and reload validate the rpi-owned `usage` and `statusLine`
//!   scopes with their shared typed definitions before migration; other values
//!   retain upstream's raw null/deep-merge behavior. A scoped validation error
//!   leaves that scope empty, and unknown keys still round-trip verbatim.
//! - `parseHttpIdleTimeoutMs` number parsing uses Rust `f64` parsing; JS
//!   `Number()` exotica (`"0x10"`, `"Infinity"`) parse differently. All
//!   realistic values (decimal integers, `"disabled"`, `""`) match.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rpi_agent::types::{QueueMode, ThinkingLevel};
use rpi_ai::types::Transport;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::environment;
use crate::core::tool_names::is_tool_modifier_value;
use crate::error::RpiError;
use crate::tools::path_utils::{normalize_path, resolve_path};

// Re-exported from rpi-tui to match upstream settings-manager re-exporting
// TuiMode and ScrollViewScrollbar (settings-manager.ts:36, :138).
pub use rpi_tui::components::scroll_view::ScrollbarMode;
pub use rpi_tui::terminal_image::{ImageProtocol, TerminalCapabilityOverrides};
pub use rpi_tui::tui::TuiMode;
pub use rpi_tui::wheel_scroll::WheelScrollLines;

/// rpi#54 (D-103): unlike upstream `DEFAULT_HTTP_IDLE_TIMEOUT_MS`
/// (http-dispatcher.ts:4, 5 min via undici `headersTimeout`/`bodyTimeout`),
/// rpi defaults to **disabled** (`0` = unlimited; `sdk.rs` maps 0 to the
/// TS-SDK "max int32" convention) — reasoning-model silences longer than
/// 5 min must not be client-killed by default. Set `httpIdleTimeoutMs` to
/// re-enable a finite idle budget.
pub const DEFAULT_HTTP_IDLE_TIMEOUT_MS: u64 = 0;

// ===========================================================================
// Settings value model (settings-manager.ts:11-129)
// ===========================================================================

/// `CompactionModelOverride` (settings-manager.ts:13-16 @ 46bde88a1) —
/// file shape; per-model token budgets keyed by exact `"provider/modelId"`
/// strings under `compaction.modelOverrides` (#8133).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionModelOverride {
    /// default: falls through to the ordinary `compaction.reserveTokens`
    pub reserve_tokens: Option<u64>,
    /// default: falls through to the ordinary `compaction.keepRecentTokens`
    pub keep_recent_tokens: Option<u64>,
}

/// `CompactionSettings` (settings-manager.ts:18-21 @ 46bde88a1) — file
/// shape; all fields optional, defaults live in the getters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionSettings {
    /// default: true
    pub enabled: Option<bool>,
    /// default: 16384
    pub reserve_tokens: Option<u64>,
    /// default: 20000
    pub keep_recent_tokens: Option<u64>,
    /// `modelOverrides` (46bde88a1): exact `"provider/modelId"` keys —
    /// the same per-model key convention as the models.json `modelOverrides`
    /// face (V15-01 FR-E seam).
    pub model_overrides: Option<HashMap<String, CompactionModelOverride>>,
}

/// `BranchSummarySettings` (settings-manager.ts:17-20) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct BranchSummarySettings {
    /// default: 16384 (tokens reserved for prompt + LLM response)
    pub reserve_tokens: Option<u64>,
    /// default: false — when true, skips "Summarize branch?" prompt and
    /// defaults to no summary
    pub skip_prompt: Option<bool>,
}

/// `ProviderRetrySettings` (settings-manager.ts:22-26) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderRetrySettings {
    /// SDK/provider request timeout in milliseconds
    pub timeout_ms: Option<u64>,
    /// SDK/provider retry attempts
    pub max_retries: Option<u64>,
    /// default: 60000 (max server-requested delay before failing)
    pub max_retry_delay_ms: Option<u64>,
}

/// `RetrySettings` (settings-manager.ts:28-33) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct RetrySettings {
    /// default: true
    pub enabled: Option<bool>,
    /// default: 3
    pub max_retries: Option<u64>,
    /// default: 2000 (exponential backoff: 2s, 4s, 8s)
    pub base_delay_ms: Option<u64>,
    pub max_agent_delay_ms: Option<u64>,
    pub max_delay_ms: Option<u64>,
    pub provider: Option<ProviderRetrySettings>,
}

/// `TerminalSettings` (settings-manager.ts:35-40) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct TerminalSettings {
    /// default: true (only relevant if terminal supports images)
    pub show_images: Option<bool>,
    /// default: 60 (preferred inline image width in terminal cells)
    pub image_width_cells: Option<u64>,
    /// default: false (clear empty rows when content shrinks)
    pub clear_on_shrink: Option<bool>,
    /// default: false (OSC 9;4 terminal progress indicators)
    pub show_terminal_progress: Option<bool>,
    pub hyperlinks: Option<BoolOrAutoSetting>,
    pub images: Option<TerminalImagesSetting>,
    pub true_color: Option<BoolOrAutoSetting>,
}

/// `ImageSettings` (settings-manager.ts:42-45) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ImageSettings {
    /// default: true (resize images to 2000x2000 max for better model
    /// compatibility)
    pub auto_resize: Option<bool>,
    /// default: false — when true, prevents all images from being sent to
    /// LLM providers
    pub block_images: Option<bool>,
}

/// `ThinkingBudgetsSettings` (settings-manager.ts:47-52) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct ThinkingBudgetsSettings {
    pub minimal: Option<u64>,
    pub low: Option<u64>,
    pub medium: Option<u64>,
    pub high: Option<u64>,
}

/// Monotonic generation of the `markdown.mermaid` setting (V19-04 FR-E).
/// Markdown `cache_revision()` reads it cheaply instead of re-reading the
/// settings document per component per frame.
static MERMAID_MODE_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Current `markdown.mermaid` generation.
pub fn mermaid_mode_generation() -> u64 {
    MERMAID_MODE_GENERATION.load(Ordering::Relaxed)
}

fn bump_mermaid_mode_generation() {
    MERMAID_MODE_GENERATION.fetch_add(1, Ordering::Relaxed);
    // Markdown components fold the generation into their revision lazily
    // (V110-07): tell every transcript index to re-verify its registered
    // children.
    rpi_tui::tui::mark_all_dirty();
}

/// `MarkdownSettings` (settings-manager.ts:54-56) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct MarkdownSettings {
    /// default: "  "
    pub code_block_indent: Option<String>,
    /// default: "streaming"
    pub mermaid: Option<MermaidRenderingMode>,
}

/// `MermaidRenderingMode = "off" | "final" | "streaming"`
/// (settings-manager.ts:56) — default `"streaming"`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum MermaidRenderingMode {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "final")]
    Final,
    #[default]
    #[serde(rename = "streaming")]
    Streaming,
}

impl MermaidRenderingMode {
    /// The on-disk string form (settings-manager.ts:56).
    pub fn as_str(self) -> &'static str {
        match self {
            MermaidRenderingMode::Off => "off",
            MermaidRenderingMode::Final => "final",
            MermaidRenderingMode::Streaming => "streaming",
        }
    }
}

/// `CacheWarmingMode = "off" | "streaming" | "idle"` (#9668,
/// c596d09d9; settings-manager.ts:77-78) — default `"idle"` (v1.5.2). Global
/// setting only because each refresh costs money (settings-manager.ts:955).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum CacheWarmingMode {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "streaming")]
    Streaming,
    #[default]
    #[serde(rename = "idle")]
    Idle,
}

impl CacheWarmingMode {
    /// The on-disk string form (settings-manager.ts:77-78).
    pub fn as_str(self) -> &'static str {
        match self {
            CacheWarmingMode::Off => "off",
            CacheWarmingMode::Streaming => "streaming",
            CacheWarmingMode::Idle => "idle",
        }
    }

    /// `CACHE_WARMING_MODES.includes(mode)` — invalid stored values fall
    /// back to the default (settings-manager.test.ts:406-408).
    fn from_setting(value: Option<&Value>) -> Self {
        value
            .and_then(Value::as_str)
            .and_then(|mode| match mode {
                "off" => Some(CacheWarmingMode::Off),
                "streaming" => Some(CacheWarmingMode::Streaming),
                "idle" => Some(CacheWarmingMode::Idle),
                _ => None,
            })
            .unwrap_or_default()
    }
}

/// `WarningSettings` (settings-manager.ts:58-60) — file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct WarningSettings {
    /// default: true
    pub anthropic_extra_usage: Option<bool>,
}

/// `NoticeSettings` (settings-schema.ts:148-174 @ fb0fe823): one boolean per
/// transcript notice kind — file shape. `None` means "follow the default"
/// (all four default to `false`, settings-defaults.ts:55-60).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct NoticeSettings {
    /// Show a notice when a response re-bills a significant part of the prompt cache.
    pub cache_misses: Option<bool>,
    /// Show the cost of cache warming requests.
    pub cache_warming: Option<bool>,
    /// Show the cost of compactions and branch summaries.
    pub compaction_costs: Option<bool>,
    /// Show a notice when a provider drops reasoning items from a request.
    pub reasoning_drops: Option<bool>,
}

/// The notice kinds of [`NoticeSettings`] (upstream `keyof NoticeSettings`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeKey {
    CacheMisses,
    CacheWarming,
    CompactionCosts,
    ReasoningDrops,
}

impl NoticeKey {
    /// The settings key as stored under `notices` (`cacheMisses` etc.).
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeKey::CacheMisses => "cacheMisses",
            NoticeKey::CacheWarming => "cacheWarming",
            NoticeKey::CompactionCosts => "compactionCosts",
            NoticeKey::ReasoningDrops => "reasoningDrops",
        }
    }
}

/// `NoticeSettings` with the defaults filled in (upstream
/// `Required<NoticeSettings>`, the result of `getNotices()`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Notices {
    pub cache_misses: bool,
    pub cache_warming: bool,
    pub compaction_costs: bool,
    pub reasoning_drops: bool,
}

impl NoticeSettings {
    /// `{ ...SETTINGS_DEFAULTS.notices, ...settings.notices }`: the stored
    /// keys override the all-`false` defaults.
    pub fn resolve(&self) -> Notices {
        Notices {
            cache_misses: self.cache_misses.unwrap_or(false),
            cache_warming: self.cache_warming.unwrap_or(false),
            compaction_costs: self.compaction_costs.unwrap_or(false),
            reasoning_drops: self.reasoning_drops.unwrap_or(false),
        }
    }

    /// The stored value of one key; `None` when it follows the default.
    pub(crate) fn get(&self, key: NoticeKey) -> Option<bool> {
        match key {
            NoticeKey::CacheMisses => self.cache_misses,
            NoticeKey::CacheWarming => self.cache_warming,
            NoticeKey::CompactionCosts => self.compaction_costs,
            NoticeKey::ReasoningDrops => self.reasoning_drops,
        }
    }

    /// Store one key, leaving the others as they are.
    pub(crate) fn set(&mut self, key: NoticeKey, shown: bool) {
        match key {
            NoticeKey::CacheMisses => self.cache_misses = Some(shown),
            NoticeKey::CacheWarming => self.cache_warming = Some(shown),
            NoticeKey::CompactionCosts => self.compaction_costs = Some(shown),
            NoticeKey::ReasoningDrops => self.reasoning_drops = Some(shown),
        }
    }
}

/// `CodemodeMode = "on" | "only"` (settings-manager.ts:95-103 @ 8562bcf66):
/// how the codemode tool presents tools while it is active. The key
/// registers here (V16-13 FR-D R1); its presentation behavior is consumed
/// by the codemode tool (V16-07).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum CodemodeMode {
    #[default]
    On,
    Only,
}

/// `CodemodeSettings` (settings-manager.ts:105-108).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct CodemodeSettings {
    pub mode: CodemodeMode,
    /// Estimated tokens (characters / 4) the codemode description may spend
    /// on tool declarations; `None` = unset (the consumer applies the 3000
    /// default).
    #[serde(deserialize_with = "deserialize_u64_option")]
    pub inline_budget: Option<u64>,
}

/// `UsageProviderConfig` (V16-05 FR-A; rpi-own): one explicit
/// `usage.providers` entry. The string form is the script path shorthand;
/// the object form additionally declares the context fields the host
/// forwards to the script (`baseUrl` / `apiKeyEnv` / `model`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageProviderConfig {
    #[schemars(length(min = 1))]
    pub script: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub model: Option<String>,
}

/// `usage` settings consumed by the host framework (V16-05 FR-A; rpi-own).
/// Only the two keys the framework itself needs are typed here (explicit
/// provider overrides and the execution timeout); the rpi-usage plugin
/// reads its own `usage.enabled` / `usage.footer` / `usage.refreshMs` keys
/// directly from settings.json (statusline precedent).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageSettings {
    /// Explicit provider → script overrides (highest resolution priority).
    pub providers: BTreeMap<String, UsageProviderConfig>,
    /// Script execution timeout in milliseconds; clamped to
    /// `[500, 60000]` by the consumer, `None` = unset (3000 default).
    pub timeout_ms: Option<u64>,
}

macro_rules! impl_json_schema_for {
    ($type:ty, $name:literal, $schema:tt) => {
        impl schemars::JsonSchema for $type {
            fn schema_name() -> std::borrow::Cow<'static, str> {
                $name.into()
            }

            fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
                serde_json::from_value(serde_json::json!($schema))
                    .expect(concat!($name, " JSON schema"))
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolOrAutoSetting {
    Bool(bool),
    Auto,
}

impl Serialize for BoolOrAutoSetting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Auto => serializer.serialize_str("auto"),
        }
    }
}

impl<'de> Deserialize<'de> for BoolOrAutoSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Bool(value) => Ok(Self::Bool(value)),
            Value::String(value) if value == "auto" => Ok(Self::Auto),
            _ => Err(serde::de::Error::custom("expected a boolean or \"auto\"")),
        }
    }
}

impl_json_schema_for!(BoolOrAutoSetting, "BoolOrAutoSetting", {
    "anyOf": [{"type": "boolean"}, {"type": "string", "const": "auto"}]
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalImagesSetting {
    Kitty,
    Iterm2,
    Auto,
    Disabled(bool),
}

impl Serialize for TerminalImagesSetting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Kitty => serializer.serialize_str("kitty"),
            Self::Iterm2 => serializer.serialize_str("iterm2"),
            Self::Auto => serializer.serialize_str("auto"),
            Self::Disabled(value) => serializer.serialize_bool(*value),
        }
    }
}

impl<'de> Deserialize<'de> for TerminalImagesSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(value) if value == "kitty" => Ok(Self::Kitty),
            Value::String(value) if value == "iterm2" => Ok(Self::Iterm2),
            Value::String(value) if value == "auto" => Ok(Self::Auto),
            Value::Bool(value) => Ok(Self::Disabled(value)),
            _ => Err(serde::de::Error::custom(
                "expected \"kitty\", \"iterm2\", \"auto\", or a boolean",
            )),
        }
    }
}

impl_json_schema_for!(TerminalImagesSetting, "TerminalImagesSetting", {
    "anyOf": [
        {"type": "string", "const": "kitty"},
        {"type": "string", "const": "iterm2"},
        {"type": "string", "const": "auto"},
        {"type": "boolean", "const": false}
    ]
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietStartupSetting {
    Bool(bool),
    Header,
}

impl Serialize for QuietStartupSetting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Header => serializer.serialize_str("header"),
        }
    }
}

impl<'de> Deserialize<'de> for QuietStartupSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Bool(value) => Ok(Self::Bool(value)),
            Value::String(value) if value == "header" => Ok(Self::Header),
            _ => Err(serde::de::Error::custom("expected a boolean or \"header\"")),
        }
    }
}

impl_json_schema_for!(QuietStartupSetting, "QuietStartupSetting", {
    "anyOf": [{"type": "boolean"}, {"type": "string", "const": "header"}]
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutSetting {
    Milliseconds(u64),
    Disabled,
}

impl Serialize for TimeoutSetting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Milliseconds(value) => serializer.serialize_u64(*value),
            Self::Disabled => serializer.serialize_str("disabled"),
        }
    }
}

impl<'de> Deserialize<'de> for TimeoutSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Number(value) => {
                let value = value.as_f64().unwrap_or(f64::NAN);
                if value.is_finite() && value >= 0.0 {
                    Ok(Self::Milliseconds(value.floor() as u64))
                } else {
                    Err(serde::de::Error::custom(
                        "expected a non-negative finite number",
                    ))
                }
            }
            Value::String(value) if value == "disabled" => Ok(Self::Disabled),
            _ => Err(serde::de::Error::custom(
                "expected a non-negative finite number or \"disabled\"",
            )),
        }
    }
}

impl_json_schema_for!(TimeoutSetting, "TimeoutSetting", {
    "anyOf": [
        {"type": "number", "minimum": 0},
        {"type": "string", "const": "disabled"}
    ]
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelScrollLinesSetting {
    Lines(u64),
    Auto,
}

impl Serialize for WheelScrollLinesSetting {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Lines(value) => serializer.serialize_u64(*value),
            Self::Auto => serializer.serialize_str("auto"),
        }
    }
}

impl<'de> Deserialize<'de> for WheelScrollLinesSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Number(value) => {
                let value = value.as_f64().unwrap_or(f64::NAN);
                if value.is_finite() {
                    Ok(Self::Lines(value.floor() as u64))
                } else {
                    Err(serde::de::Error::custom("expected a finite number"))
                }
            }
            Value::String(value) if value == "auto" => Ok(Self::Auto),
            _ => Err(serde::de::Error::custom(
                "expected a finite number or \"auto\"",
            )),
        }
    }
}

impl_json_schema_for!(WheelScrollLinesSetting, "WheelScrollLinesSetting", {
    "anyOf": [{"type": "number"}, {"type": "string", "const": "auto"}]
});

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct SkillsLegacySettings {
    pub enable_skill_commands: Option<bool>,
    pub custom_directories: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged, rename_all = "lowercase")]
pub enum SkillsSetting {
    Paths(Vec<String>),
    Legacy(SkillsLegacySettings),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged, rename_all = "lowercase")]
pub enum UsageProviderSetting {
    Script(#[schemars(length(min = 1))] String),
    Detailed(UsageProviderConfig),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct UsageDocument {
    pub providers: BTreeMap<String, UsageProviderSetting>,
    #[serde(deserialize_with = "deserialize_u64_option")]
    pub timeout_ms: Option<u64>,
    pub enabled: Option<bool>,
    pub footer: Option<bool>,
    #[serde(deserialize_with = "deserialize_u64_option")]
    pub refresh_ms: Option<u64>,
    pub percentage: Option<UsagePercentage>,
    pub reset_countdown: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum UsagePercentage {
    Used,
    Remaining,
}

/// `DefaultProjectTrust = "ask" | "always" | "never"` (settings-manager.ts:62).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum DefaultProjectTrust {
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "always")]
    Always,
    #[serde(rename = "never")]
    Never,
}

/// `TransportSetting = Transport` (settings-manager.ts:64).
pub type TransportSetting = Transport;

/// `QuietStartup` (settings-manager.ts:111 @ f29ea3deb): `true` hides all
/// startup output, `"header"` keeps only the startup header; anything else
/// is `false`. The tri-state is consumed by the startup header/details
/// split (V16-10 FR-F); the setting key registers with V16-13.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuietStartup {
    True,
    Header,
    #[default]
    False,
}

impl QuietStartup {
    /// Whether the startup header itself is hidden (`quietStartup: true`).
    pub fn hides_header(self) -> bool {
        matches!(self, QuietStartup::True)
    }

    /// Whether the startup details (model scope line, loaded-resource
    /// listing) are shown (`quietStartup: false`).
    pub fn shows_details(self) -> bool {
        matches!(self, QuietStartup::False)
    }
}

/// `settings.doubleEscapeAction`: `"fork" | "tree" | "none"`
/// (settings-manager.ts:116).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum DoubleEscapeAction {
    #[serde(rename = "fork")]
    Fork,
    #[serde(rename = "tree")]
    Tree,
    #[serde(rename = "none")]
    None,
}

/// `FullscreenExitOutput = "transcript" | "resume-hint"`
/// (settings-manager.ts:37, :137, :1140-1148 @ 5446cd754 @ 4181f66).
/// Default `"transcript"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum FullscreenExitOutput {
    #[serde(rename = "transcript")]
    Transcript,
    #[serde(rename = "resume-hint")]
    ResumeHint,
}

/// `SessionShareDestination = "auto" | "gist" | "radius"`
/// (settings-manager.ts:804-817 @ cea257439). rpi supports the gist backend;
/// `radius` is recognized but explicitly unsupported at the command entry.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub enum SessionShareDestination {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "gist")]
    Gist,
    #[serde(rename = "radius")]
    Radius,
}

/// `settings.treeFilterMode`: `"default" | "no-tools" | "user-only" |
/// "labeled-only" | "all"` (settings-manager.ts:117).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum TreeFilterMode {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "no-tools")]
    NoTools,
    #[serde(rename = "user-only")]
    UserOnly,
    #[serde(rename = "labeled-only")]
    LabeledOnly,
    #[serde(rename = "all")]
    All,
}

/// `PackageSource` (settings-manager.ts:72-81): string form loads all
/// resources from the package; object form filters which resources to load.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged, rename_all = "lowercase")]
pub enum PackageSource {
    /// Load all resources from the package.
    Source(String),
    /// Filter which resources to load.
    Filtered(PackageSourceFilter),
}

/// Object form of [`PackageSource`] (settings-manager.ts:74-80).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct PackageSourceFilter {
    pub source: String,
    /// autoload=false: start empty and only apply explicit resource patterns
    #[serde(skip_serializing_if = "Option::is_none")]
    pub autoload: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub themes: Option<Vec<String>>,
}

/// `Settings` (settings-manager.ts:83-129).
///
/// Stored as the raw JSON object (insertion-ordered) rather than a typed
/// struct: upstream casts parsed JSON to `Settings`, so unknown keys survive
/// loads, merges, and writes. Typed access goes through the
/// [`SettingsManager`] getters, which apply the upstream defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Settings {
    fields: Map<String, Value>,
}

impl Settings {
    /// Empty settings (`{}`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Wrap a raw JSON object.
    pub fn from_map(fields: Map<String, Value>) -> Self {
        Settings { fields }
    }

    /// The raw JSON object (insertion-ordered).
    pub fn as_map(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Consume into the raw JSON object.
    pub fn into_map(self) -> Map<String, Value> {
        self.fields
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    fn set(&mut self, key: &str, value: Value) {
        self.fields.insert(key.to_string(), value);
    }

    fn remove(&mut self, key: &str) {
        self.fields.shift_remove(key);
    }

    /// `settings[key]?.[sub]` — only when `settings[key]` is an object.
    fn nested(&self, key: &str, sub: &str) -> Option<&Value> {
        self.fields.get(key)?.as_object()?.get(sub)
    }

    /// `if (!settings[key]) settings[key] = {}; settings[key][sub] = value`
    /// (e.g. settings-manager.ts:765-768). A non-object `settings[key]` is
    /// replaced by `{}` (upstream would throw a TypeError on such malformed
    /// data; replacing is the closest recoverable behavior).
    fn set_nested(&mut self, key: &str, sub: &str, value: Value) {
        let entry = self
            .fields
            .entry(key.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        if let Value::Object(map) = entry {
            map.insert(sub.to_string(), value);
        }
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }

    fn nested_bool(&self, key: &str, sub: &str) -> Option<bool> {
        self.nested(key, sub)?.as_bool()
    }
}

fn deserialize_u64_option<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<f64>::deserialize(deserializer)?;
    match value {
        Some(value) if value.is_finite() && value >= 0.0 => Ok(Some(value.floor() as u64)),
        Some(_) => Err(serde::de::Error::custom(
            "expected a non-negative finite number or null",
        )),
        None => Ok(None),
    }
}

/// JS number → non-negative integer (`Math.floor` semantics, `as u64`
/// saturates negatives to 0 — see the module-level wrong-type deviation).
fn value_u64(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n.floor() as u64)
}

/// Serialize an infallibly-serializable value (local enums, `PackageSource`).
fn json_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// deepMergeObjects / deepMergeSettings
// (settings-manager.ts:141-167, recursive since commit 97f0ccdd9 / pi 4181f66)
// ---------------------------------------------------------------------------

/// `isMergeableObject` + `deepMergeObjects` (settings-manager.ts:141-162):
/// recursively merge two JSON objects. When both `base[key]` and
/// `overrides[key]` are plain objects (non-null, non-array — the
/// [`Value::Object`] arm) the values merge recursively at every depth;
/// primitives, arrays, and `null` replace wholesale (requirements §7.7).
///
/// `undefined` override values are skipped upstream; JSON has no `undefined`,
/// so absent keys simply never appear in `overrides`.
///
/// Key order matches JS spread semantics: overridden keys keep their base
/// position, new keys append (indexmap insertion semantics).
fn deep_merge_objects(
    base: &Map<String, Value>,
    overrides: &Map<String, Value>,
) -> Map<String, Value> {
    let mut result = base.clone();
    for (key, override_value) in overrides {
        let merged_value = match (base.get(key), override_value) {
            (Some(Value::Object(base_obj)), Value::Object(override_obj)) => {
                Value::Object(deep_merge_objects(base_obj, override_obj))
            }
            _ => override_value.clone(),
        };
        result.insert(key.clone(), merged_value);
    }
    result
}

/// `DEFAULT_TOOL_NAMES` (settings-manager.ts:215): tools enabled at startup
/// when `defaultTools` does not change them.
pub const DEFAULT_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

/// `isToolModifier` (settings-manager.ts:217-219): a `+name`/`-name` entry
/// that modifies the inherited selection instead of replacing it.
fn is_tool_modifier(entry: &Value) -> bool {
    is_tool_modifier_value(entry)
}

/// `mergeDefaultTools` (settings-manager.ts:225-231): a list of only
/// `+name`/`-name` entries appends to the inherited list; any plain name
/// (or a malformed value) replaces it.
fn merge_default_tools(base: &Settings, overrides: &Settings) -> Option<Value> {
    let override_value = overrides.get("defaultTools")?;
    let (Some(base_array), Some(override_array)) = (
        base.get("defaultTools").and_then(Value::as_array),
        override_value.as_array(),
    ) else {
        // Settings files are not validated; a malformed value replaces
        // instead of throwing (settings-manager.ts:227-228).
        return Some(override_value.clone());
    };
    if !override_array.iter().all(is_tool_modifier) {
        return Some(override_value.clone());
    }
    let mut merged = base_array.clone();
    merged.extend(override_array.iter().cloned());
    Some(Value::Array(merged))
}

/// `resolveDefaultTools` (settings-manager.ts:233-247): plain names replace
/// `DEFAULT_TOOL_NAMES`; `+name` adds and `-name` removes a tool in list
/// order. An explicitly empty list stays empty.
fn resolve_default_tools(entries: &[String]) -> Vec<String> {
    let plain: Vec<String> = entries
        .iter()
        .filter(|entry| !entry.starts_with('+') && !entry.starts_with('-'))
        .cloned()
        .collect();
    let mut tools: Vec<String> = if !plain.is_empty() || entries.is_empty() {
        plain
    } else {
        DEFAULT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    };
    for entry in entries {
        let (sign, name) = entry.split_at(1);
        if name.is_empty() {
            continue;
        }
        match sign {
            "+" => {
                if !tools.iter().any(|tool| tool == name) {
                    tools.push(name.to_owned());
                }
            }
            "-" => {
                if let Some(index) = tools.iter().position(|tool| tool == name) {
                    tools.remove(index);
                }
            }
            _ => {}
        }
    }
    tools
}

/// `deepMergeSettings(base, overrides)` (settings-manager.ts:164-167,
/// commit 97f0ccdd9): project/overrides take precedence, nested objects
/// merge recursively. `defaultTools` is special-cased by
/// `mergeDefaultTools` (settings-manager.ts:250-254).
fn deep_merge_settings(base: &Settings, overrides: &Settings) -> Settings {
    let mut merged = Settings {
        fields: deep_merge_objects(&base.fields, &overrides.fields),
    };
    if let Some(default_tools) = merge_default_tools(base, overrides) {
        merged.set("defaultTools", default_tools);
    }
    merged
}

// ---------------------------------------------------------------------------
// Timeout setting parsing (settings-manager.ts:162-171, http-dispatcher.ts:17-33)
// ---------------------------------------------------------------------------

/// `parseHttpIdleTimeoutMs` (http-dispatcher.ts:17-33): `"disabled"` → 0,
/// empty/blank string → `None`, numeric string → parsed number; non-finite
/// or negative → `None`; result is `Math.floor`ed.
fn parse_http_idle_timeout_ms(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("disabled") {
                return Some(0);
            }
            if trimmed.is_empty() {
                return None;
            }
            // JS `Number(trimmed)` — Rust f64 parsing for the decimal subset.
            match trimmed.parse::<f64>() {
                Ok(n) => number_to_timeout(n),
                Err(_) => None,
            }
        }
        Value::Number(n) => number_to_timeout(n.as_f64()?),
        _ => None,
    }
}

fn number_to_timeout(n: f64) -> Option<u64> {
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    Some(n.floor() as u64)
}

/// `String(value)` for the "Invalid … setting: {value}" error message:
/// strings unquoted, everything else in JSON form.
fn js_display(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `parseTimeoutSetting` (settings-manager.ts:162-171): a present but
/// unparsable value throws `Invalid {setting_name} setting: {value}`.
fn parse_timeout_setting(
    value: Option<&Value>,
    setting_name: &str,
) -> Result<Option<u64>, RpiError> {
    match value {
        None => Ok(None),
        Some(v) => match parse_http_idle_timeout_ms(v) {
            Some(timeout) => Ok(Some(timeout)),
            None => Err(RpiError::Settings(format!(
                "Invalid {setting_name} setting: {}",
                js_display(v)
            ))),
        },
    }
}

// ---------------------------------------------------------------------------
// Storage backends (settings-manager.ts:173-272)
// ---------------------------------------------------------------------------

/// `SettingsScope = "global" | "project"` (settings-manager.ts:173).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
pub enum SettingsScope {
    #[serde(rename = "global")]
    Global,
    #[serde(rename = "project")]
    Project,
}

impl SettingsScope {
    /// `"global" | "project"`.
    pub fn as_str(&self) -> &'static str {
        match self {
            SettingsScope::Global => "global",
            SettingsScope::Project => "project",
        }
    }
}

/// `SettingsManagerCreateOptions` (settings-manager.ts:175-177).
#[derive(Debug, Clone, Copy)]
pub struct SettingsManagerCreateOptions {
    /// default: true
    pub project_trusted: bool,
}

impl Default for SettingsManagerCreateOptions {
    fn default() -> Self {
        SettingsManagerCreateOptions {
            project_trusted: true,
        }
    }
}

/// `SettingsError` (settings-manager.ts:193-198 @ 1e1a6e27b): carries the
/// source file path when known so diagnostics can name the file.
#[derive(Debug)]
pub struct SettingsError {
    pub scope: SettingsScope,
    pub path: Option<String>,
    pub error: RpiError,
}

/// `toSettingsError` (settings-manager.ts:200-207).
fn to_settings_error(scope: SettingsScope, error: RpiError, path: Option<String>) -> SettingsError {
    SettingsError { scope, path, error }
}

/// Callback signature for [`SettingsStorage::with_lock`]: receives the
/// current file content (`None` when the file does not exist) and returns
/// the content to write, `Ok(None)` for a pure read, or an error to abort
/// without writing.
pub type WithLockCallback<'a> = dyn FnMut(Option<&str>) -> Result<Option<String>, RpiError> + 'a;

/// `SettingsStorage` (settings-manager.ts:179-181).
///
/// `Send + Sync`: the T10 runtime shares the owning `DefaultResourceLoader`
/// across tasks (`Arc<Mutex<_>>`); both shipped backends are plain data.
pub trait SettingsStorage: Send + Sync {
    fn with_lock(
        &mut self,
        scope: SettingsScope,
        f: &mut WithLockCallback<'_>,
    ) -> Result<(), RpiError>;

    /// Pure read. The file backend takes only the legacy host lock (A) so a
    /// stale write lease (B) cannot make settings unreadable; in-memory and
    /// test backends simply reuse their read-modify-write hook.
    fn with_read_lock(
        &mut self,
        scope: SettingsScope,
        f: &mut WithLockCallback<'_>,
    ) -> Result<(), RpiError> {
        self.with_lock(scope, f)
    }
}

/// `FileSettingsStorage` (settings-manager.ts:188-255).
pub struct FileSettingsStorage {
    global_settings_path: PathBuf,
    project_settings_path: PathBuf,
}

impl FileSettingsStorage {
    /// `new FileSettingsStorage(cwd, agentDir)` (settings-manager.ts:192-197):
    /// both paths are normalized and resolved against the process cwd when
    /// relative.
    pub fn new(cwd: &Path, agent_dir: &Path) -> Self {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let resolved_cwd = resolve_path(&cwd.to_string_lossy(), &base);
        let resolved_agent_dir = resolve_path(&agent_dir.to_string_lossy(), &base);
        FileSettingsStorage {
            global_settings_path: resolved_agent_dir.join("settings.json"),
            project_settings_path: crate::config::get_project_settings_path(&resolved_cwd),
        }
    }

    /// `{agentDir}/settings.json` (settings-manager.ts:195).
    pub fn global_settings_path(&self) -> &Path {
        &self.global_settings_path
    }

    /// `{cwd}/.rpi/settings.json` (settings-manager.ts:196).
    pub fn project_settings_path(&self) -> &Path {
        &self.project_settings_path
    }
}

impl SettingsStorage for FileSettingsStorage {
    /// `withLock` (settings-manager.ts:226-254) over the shared A(host fs2) →
    /// B(`<target>.write-lock`) coordinator (ADR-0040 / V18-02): the whole
    /// read-modify-write re-reads under both locks, preserves every
    /// top-level key the caller does not touch, and replaces the file
    /// atomically while keeping the trailing-newline state and Unix mode.
    fn with_lock(
        &mut self,
        scope: SettingsScope,
        f: &mut WithLockCallback<'_>,
    ) -> Result<(), RpiError> {
        let path = match scope {
            SettingsScope::Global => &self.global_settings_path,
            SettingsScope::Project => &self.project_settings_path,
        };
        crate::core::settings_write::with_settings_write_lock(path, |current| {
            let next = f(current)?;
            Ok((next, ()))
        })
    }

    fn with_read_lock(
        &mut self,
        scope: SettingsScope,
        f: &mut WithLockCallback<'_>,
    ) -> Result<(), RpiError> {
        let path = match scope {
            SettingsScope::Global => &self.global_settings_path,
            SettingsScope::Project => &self.project_settings_path,
        };
        crate::core::settings_write::with_settings_read_lock(path, |current| {
            let next = f(current)?;
            // A read callback must not write; ignore a returned document
            // (load_from_storage always returns None).
            let _ = next;
            Ok(())
        })
    }
}

/// `InMemorySettingsStorage` (settings-manager.ts:257-272) — test backend.
#[derive(Debug, Default)]
pub struct InMemorySettingsStorage {
    global: Option<String>,
    project: Option<String>,
}

impl InMemorySettingsStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current global content, if any.
    pub fn global_content(&self) -> Option<&str> {
        self.global.as_deref()
    }

    /// Current project content, if any.
    pub fn project_content(&self) -> Option<&str> {
        self.project.as_deref()
    }
}

impl SettingsStorage for InMemorySettingsStorage {
    fn with_lock(
        &mut self,
        scope: SettingsScope,
        f: &mut WithLockCallback<'_>,
    ) -> Result<(), RpiError> {
        let current = match scope {
            SettingsScope::Global => self.global.as_deref(),
            SettingsScope::Project => self.project.as_deref(),
        };
        let next = f(current)?;
        if let Some(next) = next {
            match scope {
                SettingsScope::Global => self.global = Some(next),
                SettingsScope::Project => self.project = Some(next),
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Legacy-format migrations (settings-manager.ts:381-440)
// ---------------------------------------------------------------------------

/// `migrateSettings` (settings-manager.ts:381-440): migrates old settings
/// formats in place. Idempotent — re-runs on every load and on the disk
/// content read back during writes (settings-manager.ts:365,586).
fn migrate_settings(fields: &mut Map<String, Value>) {
    // Migrate queueMode -> steeringMode (settings-manager.ts:382-386).
    if fields.contains_key("queueMode")
        && !fields.contains_key("steeringMode")
        && let Some(value) = fields.shift_remove("queueMode")
    {
        fields.insert("steeringMode".to_string(), value);
    }

    // Migrate legacy websockets boolean -> transport enum
    // (settings-manager.ts:388-392).
    if !fields.contains_key("transport")
        && let Some(Value::Bool(websockets)) = fields.get("websockets")
    {
        let websockets = *websockets;
        fields.shift_remove("websockets");
        fields.insert(
            "transport".to_string(),
            Value::String(if websockets { "websocket" } else { "sse" }.to_string()),
        );
    }

    // Migrate showCacheMissNotices -> notices.* (settings-manager.ts:412-424
    // @ fb0fe823): a boolean legacy value seeds all four notice keys; keys
    // already set under `notices` win. The legacy key is always removed.
    if let Some(Value::Bool(shown)) = fields.get("showCacheMissNotices").cloned() {
        let notices = fields
            .get("notices")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut migrated = Map::new();
        for key in [
            "cacheMisses",
            "cacheWarming",
            "compactionCosts",
            "reasoningDrops",
        ] {
            migrated.insert(key.to_string(), Value::Bool(shown));
        }
        for (key, value) in notices {
            migrated.insert(key, value);
        }
        fields.insert("notices".to_string(), Value::Object(migrated));
    }
    fields.shift_remove("showCacheMissNotices");

    // Migrate old skills object format to new array format
    // (settings-manager.ts:394-413).
    if let Some(Value::Object(skills_settings)) = fields.get("skills") {
        let skills_settings = skills_settings.clone();
        if let Some(enable_skill_commands) = skills_settings.get("enableSkillCommands")
            && !fields.contains_key("enableSkillCommands")
        {
            fields.insert(
                "enableSkillCommands".to_string(),
                enable_skill_commands.clone(),
            );
        }
        match skills_settings.get("customDirectories") {
            Some(Value::Array(directories)) if !directories.is_empty() => {
                fields.insert("skills".to_string(), Value::Array(directories.clone()));
            }
            _ => {
                fields.shift_remove("skills");
            }
        }
    }

    // Migrate retry.maxDelayMs -> retry.provider.maxRetryDelayMs
    // (settings-manager.ts:415-437).
    if let Some(Value::Object(retry_settings)) = fields.get("retry") {
        let mut retry_settings = retry_settings.clone();
        let provider_settings = retry_settings
            .get("provider")
            .and_then(Value::as_object)
            .cloned();
        if let Some(max_delay_ms @ Value::Number(_)) = retry_settings.get("maxDelayMs") {
            let existing = provider_settings
                .as_ref()
                .and_then(|p| p.get("maxRetryDelayMs"));
            if existing.is_none() || matches!(existing, Some(Value::Null)) {
                let mut provider = provider_settings.unwrap_or_default();
                provider.insert("maxRetryDelayMs".to_string(), max_delay_ms.clone());
                retry_settings.insert("provider".to_string(), Value::Object(provider));
            }
        }
        // Unconditional delete (settings-manager.ts:436).
        retry_settings.shift_remove("maxDelayMs");
        fields.insert("retry".to_string(), Value::Object(retry_settings));
    }
}

// ---------------------------------------------------------------------------
// SettingsManager (settings-manager.ts:274-1234)
// ---------------------------------------------------------------------------

/// `SettingsManager` (settings-manager.ts:274).
pub struct SettingsManager {
    storage: Box<dyn SettingsStorage>,
    global_settings: Settings,
    project_settings: Settings,
    settings: Settings,
    project_trusted: bool,
    /// Track global fields modified during session (settings-manager.ts:280).
    modified_fields: HashSet<String>,
    /// Track global nested field modifications (settings-manager.ts:281).
    modified_nested_fields: HashMap<String, HashSet<String>>,
    /// Track project fields modified during session (settings-manager.ts:282).
    modified_project_fields: HashSet<String>,
    /// Track project nested field modifications (settings-manager.ts:283).
    modified_project_nested_fields: HashMap<String, HashSet<String>>,
    /// Set when the global settings file had parse errors — blocks writes.
    global_settings_load_error: Option<RpiError>,
    /// Set when the project settings file had parse errors — blocks writes.
    project_settings_load_error: Option<RpiError>,
    errors: Vec<SettingsError>,
    /// `settingsPaths` (settings-manager.ts:194, 1e1a6e27b): source file
    /// path per scope for error reporting.
    settings_paths: std::collections::BTreeMap<SettingsScope, String>,
}

impl SettingsManager {
    #[allow(clippy::too_many_arguments)] // mirrors upstream constructor (settings-manager.ts:296-312)
    fn new(
        storage: Box<dyn SettingsStorage>,
        initial_global: Settings,
        initial_project: Settings,
        global_load_error: Option<RpiError>,
        project_load_error: Option<RpiError>,
        initial_errors: Vec<SettingsError>,
        project_trusted: bool,
        settings_paths: std::collections::BTreeMap<SettingsScope, String>,
    ) -> Self {
        let settings = deep_merge_settings(&initial_global, &initial_project);
        SettingsManager {
            storage,
            global_settings: initial_global,
            project_settings: initial_project,
            settings,
            project_trusted,
            modified_fields: HashSet::new(),
            modified_nested_fields: HashMap::new(),
            modified_project_fields: HashSet::new(),
            modified_project_nested_fields: HashMap::new(),
            global_settings_load_error: global_load_error,
            project_settings_load_error: project_load_error,
            errors: initial_errors,
            settings_paths,
        }
    }

    /// `SettingsManager.create(cwd, agentDir?, options?)`
    /// (settings-manager.ts:309-316): file-backed manager; `agent_dir`
    /// defaults to [`crate::config::get_agent_dir`].
    pub fn create(
        cwd: &Path,
        agent_dir: Option<&Path>,
        options: SettingsManagerCreateOptions,
    ) -> Self {
        let agent_dir = agent_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(crate::config::get_agent_dir);
        let storage = FileSettingsStorage::new(cwd, &agent_dir);
        Self::from_storage_with_paths(
            storage,
            options,
            [
                (
                    SettingsScope::Global,
                    agent_dir.join("settings.json").display().to_string(),
                ),
                (
                    SettingsScope::Project,
                    crate::config::get_project_settings_path(cwd)
                        .display()
                        .to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        )
    }

    /// `SettingsManager.fromStorage(storage, options?)`
    /// (settings-manager.ts:319-340).
    pub fn from_storage<S: SettingsStorage + 'static>(
        storage: S,
        options: SettingsManagerCreateOptions,
    ) -> Self {
        Self::from_storage_with_paths(storage, options, Default::default())
    }

    /// `fromStorageWithPaths` (settings-manager.ts:356-365 @ 1e1a6e27b):
    /// errors carry the per-scope source path.
    pub fn from_storage_with_paths<S: SettingsStorage + 'static>(
        mut storage: S,
        options: SettingsManagerCreateOptions,
        settings_paths: std::collections::BTreeMap<SettingsScope, String>,
    ) -> Self {
        let project_trusted = options.project_trusted;
        let (global_settings, global_error) =
            Self::try_load_from_storage(&mut storage, SettingsScope::Global, true);
        let (project_settings, project_error) =
            Self::try_load_from_storage(&mut storage, SettingsScope::Project, project_trusted);
        let mut initial_errors = Vec::new();
        if let Some(error) = &global_error {
            initial_errors.push(to_settings_error(
                SettingsScope::Global,
                RpiError::Settings(error.to_string()),
                settings_paths.get(&SettingsScope::Global).cloned(),
            ));
        }
        if let Some(error) = &project_error {
            initial_errors.push(to_settings_error(
                SettingsScope::Project,
                RpiError::Settings(error.to_string()),
                settings_paths.get(&SettingsScope::Project).cloned(),
            ));
        }
        // R2.2.2 (V17-01, rpi-own [VARIANT]): legacy Azure provider keys are
        // reported per scope with file and key position; the settings still
        // load (no rewrite, no alias) and the diagnostic rides the existing
        // startup diagnostics channel.
        for (scope, settings) in [
            (SettingsScope::Global, &global_settings),
            (SettingsScope::Project, &project_settings),
        ] {
            let path = settings_paths.get(&scope).cloned();
            let file = path.clone().unwrap_or_else(|| scope.as_str().to_owned());
            for diagnostic in
                rpi_ai::azure_provider_rename::settings_json_diagnostics(&file, settings.as_map())
            {
                initial_errors.push(to_settings_error(
                    scope,
                    RpiError::Settings(diagnostic),
                    path.clone(),
                ));
            }
        }
        SettingsManager::new(
            Box::new(storage),
            global_settings,
            project_settings,
            global_error,
            project_error,
            initial_errors,
            project_trusted,
            settings_paths,
        )
    }

    /// `SettingsManager.inMemory(settings?, options?)`
    /// (settings-manager.ts:343-348): no file I/O. The input is migrated and
    /// stored as the global scope.
    pub fn in_memory(settings: Settings, options: SettingsManagerCreateOptions) -> Self {
        let mut storage = InMemorySettingsStorage::new();
        let mut fields = settings.into_map();
        migrate_settings(&mut fields);
        // Serializing a plain JSON map cannot fail; fall back to "{}" rather
        // than panic if it ever does.
        let json = serde_json::to_string_pretty(&Value::Object(fields))
            .unwrap_or_else(|_| "{}".to_string());
        let _ = storage.with_lock(SettingsScope::Global, &mut |_| Ok(Some(json.clone())));
        Self::from_storage(storage, options)
    }

    /// `loadFromStorage` (settings-manager.ts:350-366): untrusted projects
    /// read as `{}`; parse errors propagate to the caller.
    fn load_from_storage(
        storage: &mut dyn SettingsStorage,
        scope: SettingsScope,
        project_trusted: bool,
    ) -> Result<Settings, RpiError> {
        if scope == SettingsScope::Project && !project_trusted {
            return Ok(Settings::new());
        }

        let mut content: Option<String> = None;
        storage.with_read_lock(scope, &mut |current| {
            content = current.map(str::to_owned);
            Ok(None)
        })?;

        // `if (!content) return {}` — missing file and empty string both.
        let content = match content {
            Some(content) if !content.is_empty() => content,
            _ => return Ok(Settings::new()),
        };
        let value: Value = serde_json::from_str(&content)?;
        crate::core::config_schemas::validate_runtime_settings_document(&value)
            .map_err(RpiError::Settings)?;
        let mut fields = match value {
            Value::Object(map) => map,
            // Upstream throws a TypeError from `migrateSettings` on
            // non-object documents — same "parse error" path.
            _ => {
                return Err(RpiError::Settings(
                    "Failed to parse settings: top level is not a JSON object".to_string(),
                ));
            }
        };
        migrate_settings(&mut fields);
        Ok(Settings::from_map(fields))
    }

    /// `tryLoadFromStorage` (settings-manager.ts:368-378): parse failures
    /// yield empty settings plus the error — never partial data.
    fn try_load_from_storage(
        storage: &mut dyn SettingsStorage,
        scope: SettingsScope,
        project_trusted: bool,
    ) -> (Settings, Option<RpiError>) {
        match Self::load_from_storage(storage, scope, project_trusted) {
            Ok(settings) => (settings, None),
            Err(error) => (Settings::new(), Some(error)),
        }
    }

    /// `getGlobalSettings` (settings-manager.ts:442-444).
    pub fn get_global_settings(&self) -> Settings {
        self.global_settings.clone()
    }

    /// `getProjectSettings` (settings-manager.ts:446-448).
    pub fn get_project_settings(&self) -> Settings {
        self.project_settings.clone()
    }

    /// `isProjectTrusted` (settings-manager.ts:450-452).
    pub fn is_project_trusted(&self) -> bool {
        self.project_trusted
    }

    /// `setProjectTrusted` (settings-manager.ts:454-477).
    pub fn set_project_trusted(&mut self, trusted: bool) {
        if self.project_trusted == trusted {
            return;
        }

        self.project_trusted = trusted;
        self.modified_project_fields.clear();
        self.modified_project_nested_fields.clear();

        if !trusted {
            self.project_settings = Settings::new();
            self.project_settings_load_error = None;
            self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
            return;
        }

        let (settings, error) =
            Self::try_load_from_storage(&mut *self.storage, SettingsScope::Project, trusted);
        self.project_settings = settings;
        self.project_settings_load_error = error;
        if let Some(error) = &self.project_settings_load_error {
            self.errors.push(to_settings_error(
                SettingsScope::Project,
                RpiError::Settings(error.to_string()),
                self.settings_paths.get(&SettingsScope::Project).cloned(),
            ));
        }
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
    }

    /// `reload` (settings-manager.ts:479-505). On load errors the previous
    /// in-memory settings are kept and the error is recorded; modified-field
    /// tracking is cleared either way.
    ///
    /// Synchronous — the upstream `await this.writeQueue` is unnecessary
    /// because this port writes inline (see module header).
    pub fn reload(&mut self) {
        // A reload can change `markdown.mermaid` from outside the setter;
        // bump the generation so layout revisions observe it (V19-04 FR-E).
        bump_mermaid_mode_generation();
        let (global_settings, global_error) =
            Self::try_load_from_storage(&mut *self.storage, SettingsScope::Global, true);
        match global_error {
            None => {
                self.global_settings = global_settings;
                self.global_settings_load_error = None;
            }
            Some(error) => {
                self.errors.push(to_settings_error(
                    SettingsScope::Global,
                    RpiError::Settings(error.to_string()),
                    self.settings_paths.get(&SettingsScope::Global).cloned(),
                ));
                self.global_settings_load_error = Some(error);
            }
        }

        self.modified_fields.clear();
        self.modified_nested_fields.clear();
        self.modified_project_fields.clear();
        self.modified_project_nested_fields.clear();

        let (project_settings, project_error) = Self::try_load_from_storage(
            &mut *self.storage,
            SettingsScope::Project,
            self.project_trusted,
        );
        match project_error {
            None => {
                self.project_settings = project_settings;
                self.project_settings_load_error = None;
            }
            Some(error) => {
                self.errors.push(to_settings_error(
                    SettingsScope::Project,
                    RpiError::Settings(error.to_string()),
                    self.settings_paths.get(&SettingsScope::Project).cloned(),
                ));
                self.project_settings_load_error = Some(error);
            }
        }

        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);
    }

    /// `applyOverrides` (settings-manager.ts:507-510): apply additional
    /// overrides on top of current settings (in-memory only).
    pub fn apply_overrides(&mut self, overrides: &Settings) {
        self.settings = deep_merge_settings(&self.settings, overrides);
    }

    /// `markModified` (settings-manager.ts:513-521).
    fn mark_modified(&mut self, field: &str, nested_key: Option<&str>) {
        self.modified_fields.insert(field.to_string());
        if let Some(nested_key) = nested_key {
            self.modified_nested_fields
                .entry(field.to_string())
                .or_default()
                .insert(nested_key.to_string());
        }
    }

    /// `markProjectModified` (settings-manager.ts:523-532).
    fn mark_project_modified(&mut self, field: &str, nested_key: Option<&str>) {
        self.modified_project_fields.insert(field.to_string());
        if let Some(nested_key) = nested_key {
            self.modified_project_nested_fields
                .entry(field.to_string())
                .or_default()
                .insert(nested_key.to_string());
        }
    }

    /// `assertProjectTrustedForWrite` (settings-manager.ts:534-538).
    fn assert_project_trusted_for_write(&self) -> Result<(), RpiError> {
        if !self.project_trusted {
            return Err(RpiError::Settings(
                "Project is not trusted; refusing to write project settings".to_string(),
            ));
        }
        Ok(())
    }

    /// `clearModifiedScope` (settings-manager.ts:545-554).
    fn clear_modified_scope(&mut self, scope: SettingsScope) {
        match scope {
            SettingsScope::Global => {
                self.modified_fields.clear();
                self.modified_nested_fields.clear();
            }
            SettingsScope::Project => {
                self.modified_project_fields.clear();
                self.modified_project_nested_fields.clear();
            }
        }
    }

    /// `enqueueWrite` (settings-manager.ts:556-568) — synchronous port:
    /// the task runs inline; the trust check happens at execution time
    /// (matching upstream's queue-time re-check); modified tracking clears
    /// only on success; failures are recorded per scope.
    fn enqueue_write(
        &mut self,
        scope: SettingsScope,
        snapshot_settings: Settings,
        modified_fields: HashSet<String>,
        modified_nested_fields: HashMap<String, HashSet<String>>,
    ) {
        if scope == SettingsScope::Project
            && let Err(error) = self.assert_project_trusted_for_write()
        {
            self.errors.push(to_settings_error(
                scope,
                error,
                self.settings_paths.get(&scope).cloned(),
            ));
            return;
        }
        match self.persist_scoped_settings(
            scope,
            &snapshot_settings,
            &modified_fields,
            &modified_nested_fields,
        ) {
            Ok(()) => self.clear_modified_scope(scope),
            Err(error) => self.errors.push(to_settings_error(
                scope,
                error,
                self.settings_paths.get(&scope).cloned(),
            )),
        }
    }

    /// `persistScopedSettings` (settings-manager.ts:578-607): starts from
    /// the current disk content (re-migrated), overwrites only the fields
    /// modified this session — nested objects per modified sub-key — and
    /// serializes with `JSON.stringify(obj, null, 2)` (2-space indent, no
    /// trailing newline, insertion key order).
    fn persist_scoped_settings(
        &mut self,
        scope: SettingsScope,
        snapshot_settings: &Settings,
        modified_fields: &HashSet<String>,
        modified_nested_fields: &HashMap<String, HashSet<String>>,
    ) -> Result<(), RpiError> {
        self.storage.with_lock(scope, &mut |current| {
            let mut merged_settings = match current {
                Some(content) if !content.is_empty() => {
                    let value: Value = serde_json::from_str(content)?;
                    let mut map = match value {
                        Value::Object(map) => map,
                        _ => {
                            return Err(RpiError::Settings(
                                "Failed to parse settings: top level is not a JSON object"
                                    .to_string(),
                            ));
                        }
                    };
                    migrate_settings(&mut map);
                    map
                }
                _ => Map::new(),
            };

            // Deterministic key order for newly inserted top-level fields:
            // `modified_fields` is a HashSet and serde_json preserves
            // insertion order, so an unsorted walk would make the same
            // write produce different bytes between runs.
            let mut fields: Vec<&String> = modified_fields.iter().collect();
            fields.sort();
            for field in fields {
                let value = snapshot_settings.get(field);
                match value {
                    // `mergedSettings[field] = undefined` upstream — the key
                    // is dropped from the JSON output (e.g. setShellPath(undefined)).
                    None => {
                        merged_settings.shift_remove(field);
                    }
                    Some(value) => {
                        if modified_nested_fields.contains_key(field) && value.is_object() {
                            let nested_modified = &modified_nested_fields[field];
                            let mut merged_nested = match merged_settings.get(field) {
                                Some(Value::Object(map)) => map.clone(),
                                _ => Map::new(),
                            };
                            if let Value::Object(in_memory_nested) = value {
                                let mut nested_keys: Vec<&String> =
                                    nested_modified.iter().collect();
                                nested_keys.sort();
                                for nested_key in nested_keys {
                                    match in_memory_nested.get(nested_key) {
                                        Some(nested_value) => {
                                            merged_nested
                                                .insert(nested_key.clone(), nested_value.clone());
                                        }
                                        None => {
                                            merged_nested.shift_remove(nested_key);
                                        }
                                    }
                                }
                            }
                            merged_settings.insert(field.clone(), Value::Object(merged_nested));
                        } else {
                            merged_settings.insert(field.clone(), value.clone());
                        }
                    }
                }
            }

            serde_json::to_string_pretty(&Value::Object(merged_settings))
                .map(Some)
                .map_err(RpiError::Json)
        })
    }

    /// `save` (settings-manager.ts:609-623): persists the global scope; a
    /// prior global load error blocks the write so a broken file is never
    /// overwritten with partial data.
    fn save(&mut self) {
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);

        if self.global_settings_load_error.is_some() {
            return;
        }

        let snapshot = self.global_settings.clone();
        let modified_fields = self.modified_fields.clone();
        let modified_nested_fields = self.modified_nested_fields.clone();
        self.enqueue_write(
            SettingsScope::Global,
            snapshot,
            modified_fields,
            modified_nested_fields,
        );
    }

    /// `saveProjectSettings` (settings-manager.ts:625-640).
    fn save_project_settings(&mut self, settings: Settings) -> Result<(), RpiError> {
        self.assert_project_trusted_for_write()?;
        self.project_settings = settings;
        self.settings = deep_merge_settings(&self.global_settings, &self.project_settings);

        if self.project_settings_load_error.is_some() {
            return Ok(());
        }

        let snapshot = self.project_settings.clone();
        let modified_fields = self.modified_project_fields.clone();
        let modified_nested_fields = self.modified_project_nested_fields.clone();
        self.enqueue_write(
            SettingsScope::Project,
            snapshot,
            modified_fields,
            modified_nested_fields,
        );
        Ok(())
    }

    /// `updateProjectSettings` (settings-manager.ts:642-648).
    fn update_project_settings(
        &mut self,
        field: &str,
        update: impl FnOnce(&mut Settings),
    ) -> Result<(), RpiError> {
        self.assert_project_trusted_for_write()?;
        let mut project_settings = self.project_settings.clone();
        update(&mut project_settings);
        self.mark_project_modified(field, None);
        self.save_project_settings(project_settings)
    }

    /// `flush` (settings-manager.ts:650-652) — no-op: this port writes
    /// synchronously inside each setter (see module header).
    pub fn flush(&mut self) {}

    /// `drainErrors` (settings-manager.ts:654-658).
    pub fn drain_errors(&mut self) -> Vec<SettingsError> {
        std::mem::take(&mut self.errors)
    }

    // =======================================================================
    // Getters / setters (settings-manager.ts:660-1234)
    // =======================================================================

    /// `getLastChangelogVersion` (settings-manager.ts:660-662).
    pub fn get_last_changelog_version(&self) -> Option<String> {
        self.settings
            .get_str("lastChangelogVersion")
            .map(str::to_string)
    }

    /// `setLastChangelogVersion` (settings-manager.ts:664-668).
    pub fn set_last_changelog_version(&mut self, version: &str) {
        self.global_settings
            .set("lastChangelogVersion", Value::String(version.to_string()));
        self.mark_modified("lastChangelogVersion", None);
        self.save();
    }

    pub fn get_extension_changelog_version(&self, key: &str) -> Option<String> {
        self.settings
            .nested("extensionChangelogVersions", key)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    }

    pub fn set_extension_changelog_version(&mut self, key: &str, version: &str) {
        let mut versions = self
            .global_settings
            .get("extensionChangelogVersions")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        versions.insert(key.to_owned(), Value::String(version.to_owned()));
        self.global_settings
            .set("extensionChangelogVersions", Value::Object(versions));
        self.mark_modified("extensionChangelogVersions", Some(key));
        self.save();
    }

    /// `getSessionDir` (settings-manager.ts:670-673): `normalizePath` (tilde
    /// expansion) applied to a non-empty value.
    pub fn get_session_dir(&self) -> Option<String> {
        self.normalized_optional("sessionDir")
    }

    /// `sessionDir ? normalizePath(sessionDir) : sessionDir`
    /// (settings-manager.ts:672, 880).
    fn normalized_optional(&self, key: &str) -> Option<String> {
        match self.settings.get_str(key) {
            Some(value) if !value.is_empty() => Some(normalize_path(value)),
            other => other.map(str::to_string),
        }
    }

    /// `getDefaultProvider` (settings-manager.ts:675-677).
    pub fn get_default_provider(&self) -> Option<String> {
        self.settings.get_str("defaultProvider").map(str::to_string)
    }

    /// `getDefaultModel` (settings-manager.ts:679-681).
    pub fn get_default_model(&self) -> Option<String> {
        self.settings.get_str("defaultModel").map(str::to_string)
    }

    /// `setDefaultProvider` (settings-manager.ts:683-687).
    pub fn set_default_provider(&mut self, provider: &str) {
        self.global_settings
            .set("defaultProvider", Value::String(provider.to_string()));
        self.mark_modified("defaultProvider", None);
        self.save();
    }

    /// `setDefaultModel` (settings-manager.ts:689-693).
    pub fn set_default_model(&mut self, model_id: &str) {
        self.global_settings
            .set("defaultModel", Value::String(model_id.to_string()));
        self.mark_modified("defaultModel", None);
        self.save();
    }

    /// `setDefaultModelAndProvider` (settings-manager.ts:695-701).
    pub fn set_default_model_and_provider(&mut self, provider: &str, model_id: &str) {
        self.global_settings
            .set("defaultProvider", Value::String(provider.to_string()));
        self.global_settings
            .set("defaultModel", Value::String(model_id.to_string()));
        self.mark_modified("defaultProvider", None);
        self.mark_modified("defaultModel", None);
        self.save();
    }

    /// `getSteeringMode` (settings-manager.ts:703-705) —
    /// `this.settings.steeringMode || "one-at-a-time"`. The value type is
    /// [`QueueMode`]: the setting is the renamed `queueMode`
    /// (migration 1).
    pub fn get_steering_mode(&self) -> QueueMode {
        match self.settings.get_str("steeringMode") {
            Some("all") => QueueMode::All,
            _ => QueueMode::OneAtATime,
        }
    }

    /// `setSteeringMode` (settings-manager.ts:707-711).
    pub fn set_steering_mode(&mut self, mode: QueueMode) {
        self.global_settings.set("steeringMode", json_value(&mode));
        self.mark_modified("steeringMode", None);
        self.save();
    }

    /// `getFollowUpMode` (settings-manager.ts:713-715).
    pub fn get_follow_up_mode(&self) -> QueueMode {
        match self.settings.get_str("followUpMode") {
            Some("all") => QueueMode::All,
            _ => QueueMode::OneAtATime,
        }
    }

    /// `setFollowUpMode` (settings-manager.ts:717-721).
    pub fn set_follow_up_mode(&mut self, mode: QueueMode) {
        self.global_settings.set("followUpMode", json_value(&mode));
        self.mark_modified("followUpMode", None);
        self.save();
    }

    /// `getThemeSetting` (settings-manager.ts:723-727): the raw theme value,
    /// including slash-separated auto themes.
    pub fn get_theme_setting(&self) -> Option<String> {
        self.settings.get_str("theme").map(str::to_string)
    }

    /// `getSessionShareDestination` (settings-manager.ts:804-812 @
    /// cea257439): only `gist`/`radius` are recognized; anything else
    /// (including absent/invalid values) falls back to `auto`.
    pub fn get_session_share_destination(&self) -> SessionShareDestination {
        match self.settings.get_str("sessionShareDestination") {
            Some("gist") => SessionShareDestination::Gist,
            Some("radius") => SessionShareDestination::Radius,
            _ => SessionShareDestination::Auto,
        }
    }

    /// `setSessionShareDestination` (settings-manager.ts:814-817).
    pub fn set_session_share_destination(&mut self, destination: SessionShareDestination) {
        self.global_settings
            .set("sessionShareDestination", json_value(&destination));
        self.mark_modified("sessionShareDestination", None);
        self.save();
    }

    /// `getTheme` (settings-manager.ts:729-732): slash-separated automatic
    /// theme settings (e.g. `"light/dark"`) are not fixed theme names and
    /// return `None` here.
    pub fn get_theme(&self) -> Option<String> {
        let theme = self.get_theme_setting()?;
        if theme.contains('/') {
            None
        } else {
            Some(theme)
        }
    }

    /// `setTheme` (settings-manager.ts:734-738).
    pub fn set_theme(&mut self, theme: &str) {
        self.global_settings
            .set("theme", Value::String(theme.to_string()));
        self.mark_modified("theme", None);
        self.save();
    }

    /// `getDefaultThinkingLevel` (settings-manager.ts:740-742).
    pub fn get_default_thinking_level(&self) -> Option<ThinkingLevel> {
        self.settings
            .get("defaultThinkingLevel")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// `setDefaultThinkingLevel` (settings-manager.ts:744-748).
    pub fn set_default_thinking_level(&mut self, level: ThinkingLevel) {
        self.global_settings
            .set("defaultThinkingLevel", json_value(&level));
        self.mark_modified("defaultThinkingLevel", None);
        self.save();
    }

    /// `getModelThinkingLevel` (settings-manager.ts:792-794 @ 2ff8ba622):
    /// per-model default thinking overrides keyed `"provider/modelId"`.
    pub fn get_model_thinking_level(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Option<ThinkingLevel> {
        self.settings
            .get("modelThinkingLevels")
            .and_then(|v| v.as_object())
            .and_then(|map| map.get(&format!("{provider}/{model_id}")))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// `getAllModelThinkingLevels` (settings-manager.ts:796-798).
    pub fn get_all_model_thinking_levels(
        &self,
    ) -> std::collections::BTreeMap<String, ThinkingLevel> {
        self.settings
            .get("modelThinkingLevels")
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(key, value)| {
                        serde_json::from_value(value.clone())
                            .ok()
                            .map(|level| (key.clone(), level))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `setModelThinkingLevel` (settings-manager.ts:800-806).
    pub fn set_model_thinking_level(
        &mut self,
        provider: &str,
        model_id: &str,
        level: ThinkingLevel,
    ) {
        let key = format!("{provider}/{model_id}");
        let mut map = self
            .global_settings
            .get("modelThinkingLevels")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        map.insert(key, json_value(&level));
        self.global_settings
            .set("modelThinkingLevels", Value::Object(map));
        self.mark_modified("modelThinkingLevels", None);
        self.save();
    }

    /// `removeModelThinkingLevel` (settings-manager.ts:808-816): deletes
    /// the key and removes the empty object.
    pub fn remove_model_thinking_level(&mut self, provider: &str, model_id: &str) {
        let Some(mut map) = self
            .global_settings
            .get("modelThinkingLevels")
            .and_then(|v| v.as_object())
            .cloned()
        else {
            return;
        };
        map.remove(&format!("{provider}/{model_id}"));
        if map.is_empty() {
            self.global_settings.remove("modelThinkingLevels");
        } else {
            self.global_settings
                .set("modelThinkingLevels", Value::Object(map));
        }
        self.mark_modified("modelThinkingLevels", None);
        self.save();
    }

    /// `getTransport` (settings-manager.ts:750-752) — `?? "auto"`.
    pub fn get_transport(&self) -> TransportSetting {
        self.settings
            .get("transport")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or(Transport::Auto)
    }

    /// `setTransport` (settings-manager.ts:754-758).
    pub fn set_transport(&mut self, transport: TransportSetting) {
        self.global_settings
            .set("transport", json_value(&transport));
        self.mark_modified("transport", None);
        self.save();
    }

    /// `getCompactionEnabled` (settings-manager.ts:760-762) — default true.
    pub fn get_compaction_enabled(&self) -> bool {
        self.settings
            .nested_bool("compaction", "enabled")
            .unwrap_or(true)
    }

    /// `setCompactionEnabled` (settings-manager.ts:764-771).
    pub fn set_compaction_enabled(&mut self, enabled: bool) {
        self.global_settings
            .set_nested("compaction", "enabled", Value::Bool(enabled));
        self.mark_modified("compaction", Some("enabled"));
        self.save();
    }

    /// `getCompactionReserveTokens(model?)` (settings-manager.ts:773-775 +
    /// 46bde88a1) — default 16384.
    pub fn get_compaction_reserve_tokens(&self, model: Option<CompactionModelRef<'_>>) -> u64 {
        self.get_compaction_token_setting("reserveTokens", model)
    }

    /// `getCompactionKeepRecentTokens(model?)` (settings-manager.ts:777-779
    /// + 46bde88a1) — default 20000.
    pub fn get_compaction_keep_recent_tokens(&self, model: Option<CompactionModelRef<'_>>) -> u64 {
        self.get_compaction_token_setting("keepRecentTokens", model)
    }

    /// `getCompactionTokenSetting` (settings-manager.ts:854-885 @ 46bde88a1):
    /// resolve each token setting through the model override, the ordinary
    /// setting, then the built-in default. Upstream throws on wrongly-typed
    /// values (safe-integer/object checks); the port follows the module's
    /// documented wrong-type deviation — malformed ordinary/override values
    /// fall back to the next tier instead of surfacing an error, valid files
    /// behave identically.
    fn get_compaction_token_setting(
        &self,
        field: &str,
        model: Option<CompactionModelRef<'_>>,
    ) -> u64 {
        let ordinary = value_u64(self.settings.nested("compaction", field));
        let model_override = model.map(CompactionModelRef::settings_key).and_then(|key| {
            self.settings
                .nested("compaction", "modelOverrides")
                .and_then(|overrides| overrides.as_object())
                .and_then(|entries| entries.get(&key))
                .and_then(|entry| entry.as_object())
                .and_then(|entry| entry.get(field))
        });
        value_u64(model_override)
            .or(ordinary)
            .unwrap_or(match field {
                "reserveTokens" => 16384,
                "keepRecentTokens" => 20000,
                // Invariant: both compaction token fields are covered above.
                _ => 16384,
            })
    }

    /// `getCompactionSettings(model?)` (settings-manager.ts:781-787 +
    /// 46bde88a1) — resolved values with defaults applied; the token
    /// settings resolve through the per-model override chain.
    pub fn get_compaction_settings(
        &self,
        model: Option<CompactionModelRef<'_>>,
    ) -> CompactionConfig {
        CompactionConfig {
            enabled: self.get_compaction_enabled(),
            reserve_tokens: self.get_compaction_reserve_tokens(model),
            keep_recent_tokens: self.get_compaction_keep_recent_tokens(model),
        }
    }

    /// `getBranchSummarySettings` (settings-manager.ts:789-794) — resolved
    /// values with defaults applied.
    pub fn get_branch_summary_settings(&self) -> BranchSummaryConfig {
        BranchSummaryConfig {
            reserve_tokens: value_u64(self.settings.nested("branchSummary", "reserveTokens"))
                .unwrap_or(16384),
            skip_prompt: self.get_branch_summary_skip_prompt(),
        }
    }

    /// `getBranchSummarySkipPrompt` (settings-manager.ts:796-798) —
    /// default false.
    pub fn get_branch_summary_skip_prompt(&self) -> bool {
        self.settings
            .nested_bool("branchSummary", "skipPrompt")
            .unwrap_or(false)
    }

    /// `getRetryEnabled` (settings-manager.ts:800-802) — default true.
    pub fn get_retry_enabled(&self) -> bool {
        self.settings
            .nested_bool("retry", "enabled")
            .unwrap_or(true)
    }

    /// `setRetryEnabled` (settings-manager.ts:804-811).
    pub fn set_retry_enabled(&mut self, enabled: bool) {
        self.global_settings
            .set_nested("retry", "enabled", Value::Bool(enabled));
        self.mark_modified("retry", Some("enabled"));
        self.save();
    }

    /// `getRetrySettings` (settings-manager.ts:813-819 @ c37b0e03b) —
    /// resolved values with defaults applied; `maxAgentDelayMs` defaults
    /// to 60s (#8826).
    pub fn get_retry_settings(&self) -> RetryConfig {
        RetryConfig {
            enabled: self.get_retry_enabled(),
            max_retries: value_u64(self.settings.nested("retry", "maxRetries")).unwrap_or(3),
            base_delay_ms: value_u64(self.settings.nested("retry", "baseDelayMs")).unwrap_or(2000),
            max_agent_delay_ms: value_u64(self.settings.nested("retry", "maxAgentDelayMs"))
                .unwrap_or(rpi_ai::utils::retry::DEFAULT_MAX_AGENT_RETRY_DELAY_MS),
        }
    }

    /// `getHttpIdleTimeoutMs` (settings-manager.ts:821-823) — default
    /// [`DEFAULT_HTTP_IDLE_TIMEOUT_MS`]; a present-but-invalid value is an
    /// error (upstream throws).
    pub fn get_http_idle_timeout_ms(&self) -> Result<u64, RpiError> {
        Ok(
            parse_timeout_setting(self.settings.get("httpIdleTimeoutMs"), "httpIdleTimeoutMs")?
                .unwrap_or(DEFAULT_HTTP_IDLE_TIMEOUT_MS),
        )
    }

    /// `setHttpIdleTimeoutMs` (settings-manager.ts:825-832). Upstream
    /// validates `Number.isFinite && >= 0` and floors; the `u64` type makes
    /// that unrepresentable here.
    pub fn set_http_idle_timeout_ms(&mut self, timeout_ms: u64) {
        self.global_settings
            .set("httpIdleTimeoutMs", Value::Number(timeout_ms.into()));
        self.mark_modified("httpIdleTimeoutMs", None);
        self.save();
    }

    /// `getProviderRetrySettings` (settings-manager.ts:834-840). Note:
    /// upstream returns `maxRetries` as-is (`undefined` when unset — the SDK
    /// layer interprets it as 0, docs/settings.md:142) and defaults only
    /// `maxRetryDelayMs` to 60000.
    pub fn get_provider_retry_settings(&self) -> ProviderRetryConfig {
        let provider = self.settings.nested("retry", "provider");
        ProviderRetryConfig {
            timeout_ms: value_u64(provider.and_then(|p| p.get("timeoutMs"))),
            max_retries: value_u64(provider.and_then(|p| p.get("maxRetries"))),
            max_retry_delay_ms: value_u64(provider.and_then(|p| p.get("maxRetryDelayMs")))
                .unwrap_or(60000),
        }
    }

    /// `getCacheWarmingMode` (#9668, c596d09d9; settings-manager.ts:955-959):
    /// read from global settings only because warming costs money —
    /// project `cacheWarming` is ignored; invalid values fall back to
    /// `"idle"`.
    pub fn get_cache_warming_mode(&self) -> CacheWarmingMode {
        CacheWarmingMode::from_setting(self.global_settings.get("cacheWarming"))
    }

    /// `setCacheWarmingMode` (settings-manager.ts:960-964) — persists
    /// globally.
    pub fn set_cache_warming_mode(&mut self, mode: CacheWarmingMode) {
        self.global_settings
            .set("cacheWarming", Value::String(mode.as_str().to_owned()));
        self.mark_modified("cacheWarming", None);
        self.save();
    }

    /// `getWebSocketConnectTimeoutMs` (settings-manager.ts:842-844) — no
    /// default at this layer (docs/settings.md:172 documents 15000, applied
    /// by the SDK transport layer); a present-but-invalid value is an error.
    pub fn get_websocket_connect_timeout_ms(&self) -> Result<Option<u64>, RpiError> {
        parse_timeout_setting(
            self.settings.get("websocketConnectTimeoutMs"),
            "websocketConnectTimeoutMs",
        )
    }

    /// `getHideThinkingBlock` (settings-manager.ts:846-848) — default false.
    pub fn get_hide_thinking_block(&self) -> bool {
        self.settings.get_bool("hideThinkingBlock").unwrap_or(false)
    }

    /// `getNotices()` (settings-manager.ts:1454-1456 @ fb0fe823): which
    /// transcript notices to show, with the all-`false` defaults filled in.
    pub fn get_notices(&self) -> Notices {
        self.notice_settings().resolve()
    }

    /// The raw `notices` object as stored (keys not set are `None`).
    pub fn notice_settings(&self) -> NoticeSettings {
        self.settings
            .get("notices")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// `setNotice()` (settings-manager.ts:1458-1462 @ fb0fe823): show or
    /// hide one transcript notice. Writes only that key, so the other
    /// notices keep following their defaults.
    pub fn set_notice(&mut self, key: NoticeKey, shown: bool) {
        let mut notices: NoticeSettings = self
            .global_settings
            .get("notices")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        notices.set(key, shown);
        self.global_settings.set("notices", json_value(&notices));
        self.mark_modified("notices", Some(key.as_str()));
        self.save();
    }

    /// `getExternalEditorCommand` (settings-manager.ts:854-864): non-blank
    /// `externalEditor` setting → `VISUAL` → `EDITOR` → platform default
    /// (`notepad` on Windows, `nano` elsewhere).
    pub fn get_external_editor_command(&self) -> String {
        if let Some(editor) = self.settings.get_str("externalEditor")
            && !editor.trim().is_empty()
        {
            return editor.to_string();
        }
        if let Some(editor) = environment::external_editor_from_env() {
            return editor;
        }
        if cfg!(windows) {
            "notepad".to_string()
        } else {
            "nano".to_string()
        }
    }

    /// `setHideThinkingBlock` (settings-manager.ts:866-870).
    pub fn set_hide_thinking_block(&mut self, hide: bool) {
        self.global_settings
            .set("hideThinkingBlock", Value::Bool(hide));
        self.mark_modified("hideThinkingBlock", None);
        self.save();
    }

    /// `getShellPath` (settings-manager.ts:878-881): `normalizePath` applied
    /// to a non-empty value.
    pub fn get_shell_path(&self) -> Option<String> {
        self.normalized_optional("shellPath")
    }

    /// `setShellPath` (settings-manager.ts:883-887). `None` assigns
    /// `undefined` upstream, which drops the key from the persisted JSON.
    pub fn set_shell_path(&mut self, path: Option<String>) {
        match path {
            Some(path) => self.global_settings.set("shellPath", Value::String(path)),
            None => self.global_settings.remove("shellPath"),
        }
        self.mark_modified("shellPath", None);
        self.save();
    }

    /// `getQuietStartup` (settings-manager.ts:1089-1092 @ f29ea3deb):
    /// default `false`; `true` hides all startup output, `"header"` keeps
    /// only the startup header.
    pub fn get_quiet_startup(&self) -> QuietStartup {
        let value = self.settings.get("quietStartup");
        match value {
            Some(Value::Bool(true)) => QuietStartup::True,
            Some(Value::String(text)) if text == "header" => QuietStartup::Header,
            _ => QuietStartup::False,
        }
    }

    /// `setQuietStartup` (settings-manager.ts:1094-1098).
    pub fn set_quiet_startup(&mut self, quiet: QuietStartup) {
        let value = match quiet {
            QuietStartup::True => Value::Bool(true),
            QuietStartup::Header => Value::String("header".to_string()),
            QuietStartup::False => Value::Bool(false),
        };
        self.global_settings.set("quietStartup", value);
        self.mark_modified("quietStartup", None);
        self.save();
    }

    /// `getDefaultProjectTrust` (settings-manager.ts:899-902): reads the
    /// **global** settings only; anything but `"always"`/`"never"` is `"ask"`.
    pub fn get_default_project_trust(&self) -> DefaultProjectTrust {
        match self.global_settings.get_str("defaultProjectTrust") {
            Some("always") => DefaultProjectTrust::Always,
            Some("never") => DefaultProjectTrust::Never,
            _ => DefaultProjectTrust::Ask,
        }
    }

    /// `setDefaultProjectTrust` (settings-manager.ts:904-908).
    pub fn set_default_project_trust(&mut self, default_project_trust: DefaultProjectTrust) {
        self.global_settings
            .set("defaultProjectTrust", json_value(&default_project_trust));
        self.mark_modified("defaultProjectTrust", None);
        self.save();
    }

    /// `getShellCommandPrefix` (settings-manager.ts:910-912).
    pub fn get_shell_command_prefix(&self) -> Option<String> {
        self.settings
            .get_str("shellCommandPrefix")
            .map(str::to_string)
    }

    /// `setShellCommandPrefix` (settings-manager.ts:914-918). `None` drops
    /// the key (see [`SettingsManager::set_shell_path`]).
    pub fn set_shell_command_prefix(&mut self, prefix: Option<String>) {
        match prefix {
            Some(prefix) => self
                .global_settings
                .set("shellCommandPrefix", Value::String(prefix)),
            None => self.global_settings.remove("shellCommandPrefix"),
        }
        self.mark_modified("shellCommandPrefix", None);
        self.save();
    }

    /// `getNpmCommand` (settings-manager.ts:920-928) — returns a copy.
    pub fn get_npm_command(&self) -> Option<Vec<String>> {
        let array = self.settings.get("npmCommand")?.as_array()?;
        Some(
            array
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        )
    }

    /// `setNpmCommand` (settings-manager.ts:924-928). `None` drops the key.
    pub fn set_npm_command(&mut self, command: Option<Vec<String>>) {
        match command {
            Some(command) => self.global_settings.set(
                "npmCommand",
                Value::Array(command.into_iter().map(Value::String).collect()),
            ),
            None => self.global_settings.remove("npmCommand"),
        }
        self.mark_modified("npmCommand", None);
        self.save();
    }

    /// `getCollapseChangelog` (settings-manager.ts:930-932) — default false.
    pub fn get_collapse_changelog(&self) -> bool {
        self.settings.get_bool("collapseChangelog").unwrap_or(false)
    }

    /// `setCollapseChangelog` (settings-manager.ts:934-938).
    pub fn set_collapse_changelog(&mut self, collapse: bool) {
        self.global_settings
            .set("collapseChangelog", Value::Bool(collapse));
        self.mark_modified("collapseChangelog", None);
        self.save();
    }

    /// `versionCheckUrl` setting — rpi-specific (ADR-0002 §8, no upstream
    /// counterpart): overrides the version-check endpoint; `off` disables
    /// it. Resolution lives in [`crate::core::version_check`].
    pub fn get_version_check_url(&self) -> Option<String> {
        self.settings.get_str("versionCheckUrl").map(str::to_string)
    }

    /// `modelCatalogUrl` setting — rpi-specific (ADR-0002 §8): overrides the
    /// remote model catalog base URL; `off` disables it. Resolution lives in
    /// [`crate::core::remote_catalog_provider`].
    pub fn get_model_catalog_url(&self) -> Option<String> {
        self.settings.get_str("modelCatalogUrl").map(str::to_string)
    }

    /// `getEnableAnalytics` (settings-manager.ts:950-952) — default false.
    pub fn get_enable_analytics(&self) -> bool {
        self.settings.get_bool("enableAnalytics").unwrap_or(false)
    }

    /// `getTrackingId` (settings-manager.ts:954-956).
    pub fn get_tracking_id(&self) -> Option<String> {
        self.settings.get_str("trackingId").map(str::to_string)
    }

    /// `getOrCreateDeviceId` (settings-manager.ts:1172-1178 @ `02eed88fd`):
    /// stable ID of this installation, created on first use and persisted to
    /// the **global** settings file. Project settings are ignored so a
    /// committed project settings file cannot give every clone the same ID.
    pub fn get_or_create_device_id(&mut self) -> String {
        if let Some(existing) = self
            .global_settings
            .get_str("deviceId")
            .map(str::to_string)
            .filter(|id| !id.is_empty())
        {
            return existing;
        }
        let id = random_uuid_v4();
        self.global_settings
            .set("deviceId", Value::String(id.clone()));
        self.mark_modified("deviceId", None);
        self.save();
        id
    }

    /// `setEnableAnalytics` (settings-manager.ts:958-967): generates a
    /// tracking identifier (UUID v4) on first opt-in — when the stored
    /// `trackingId` is absent, null, or empty (JS falsy check).
    pub fn set_enable_analytics(&mut self, enabled: bool) {
        self.global_settings
            .set("enableAnalytics", Value::Bool(enabled));
        self.mark_modified("enableAnalytics", None);
        let has_tracking_id = self
            .global_settings
            .get_str("trackingId")
            .map(|id| !id.is_empty())
            .unwrap_or(false);
        if enabled && !has_tracking_id {
            self.global_settings
                .set("trackingId", Value::String(random_uuid_v4()));
            self.mark_modified("trackingId", None);
        }
        self.save();
    }

    /// `getPackages` (settings-manager.ts:969-971) — returns a copy.
    /// Elements that match neither the string nor the object form are
    /// skipped (upstream passes them through raw).
    pub fn get_packages(&self) -> Vec<PackageSource> {
        self.settings
            .get("packages")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Merge extension-provided defaults into the global settings.
    ///
    /// Only top-level keys that are ABSENT are inserted; an existing value
    /// (including an explicit `null` or command-mode `statusLine`) is never
    /// overwritten. The read-modify-write runs under the shared A+B settings
    /// locks and the in-memory view is reloaded on success. Returns whether
    /// anything was written.
    pub fn apply_global_defaults(
        &mut self,
        defaults: &Map<String, Value>,
    ) -> Result<bool, RpiError> {
        if defaults.is_empty() {
            return Ok(false);
        }
        if let Some(error) = &self.global_settings_load_error {
            return Err(RpiError::Settings(format!(
                "Cannot apply extension defaults while settings.json has load errors: {error}"
            )));
        }
        let mut applied = false;
        self.storage
            .with_lock(SettingsScope::Global, &mut |current| {
                let mut root = match current {
                    Some(content) if !content.is_empty() => {
                        let value: Value = serde_json::from_str(content)?;
                        match value {
                            Value::Object(map) => map,
                            _ => {
                                return Err(RpiError::Settings(
                                    "Failed to parse settings: top level is not a JSON object"
                                        .to_string(),
                                ));
                            }
                        }
                    }
                    _ => Map::new(),
                };
                migrate_settings(&mut root);
                let mut changed = false;
                for (key, value) in defaults {
                    if !root.contains_key(key) {
                        root.insert(key.clone(), value.clone());
                        changed = true;
                    }
                }
                if !changed {
                    return Ok(None);
                }
                applied = true;
                serde_json::to_string_pretty(&Value::Object(root))
                    .map(Some)
                    .map_err(RpiError::Json)
            })?;
        if applied {
            self.reload();
        }
        Ok(applied)
    }

    /// `setPackages` (settings-manager.ts:973-977).
    pub fn set_packages(&mut self, packages: Vec<PackageSource>) {
        let array = packages.iter().map(json_value).collect();
        self.global_settings.set("packages", Value::Array(array));
        self.mark_modified("packages", None);
        self.save();
    }

    /// `setProjectPackages` (settings-manager.ts:979-983).
    pub fn set_project_packages(&mut self, packages: Vec<PackageSource>) -> Result<(), RpiError> {
        let array = packages.iter().map(json_value).collect();
        self.update_project_settings("packages", |settings| {
            settings.set("packages", Value::Array(array));
        })
    }

    /// `getExtensionPaths` (settings-manager.ts:985-987).
    pub fn get_extension_paths(&self) -> Vec<String> {
        self.string_array("extensions")
    }

    /// `setExtensionPaths` (settings-manager.ts:989-993).
    pub fn set_extension_paths(&mut self, paths: Vec<String>) {
        self.global_settings.set(
            "extensions",
            Value::Array(paths.into_iter().map(Value::String).collect()),
        );
        self.mark_modified("extensions", None);
        self.save();
    }

    /// `setProjectExtensionPaths` (settings-manager.ts:995-999).
    pub fn set_project_extension_paths(&mut self, paths: Vec<String>) -> Result<(), RpiError> {
        self.update_project_settings("extensions", |settings| {
            settings.set(
                "extensions",
                Value::Array(paths.into_iter().map(Value::String).collect()),
            );
        })
    }

    /// `getSkillPaths` (settings-manager.ts:1001-1003).
    pub fn get_skill_paths(&self) -> Vec<String> {
        self.string_array("skills")
    }

    /// `setSkillPaths` (settings-manager.ts:1005-1009).
    pub fn set_skill_paths(&mut self, paths: Vec<String>) {
        self.global_settings.set(
            "skills",
            Value::Array(paths.into_iter().map(Value::String).collect()),
        );
        self.mark_modified("skills", None);
        self.save();
    }

    /// `setProjectSkillPaths` (settings-manager.ts:1011-1015).
    pub fn set_project_skill_paths(&mut self, paths: Vec<String>) -> Result<(), RpiError> {
        self.update_project_settings("skills", |settings| {
            settings.set(
                "skills",
                Value::Array(paths.into_iter().map(Value::String).collect()),
            );
        })
    }

    /// `getPromptTemplatePaths` (settings-manager.ts:1017-1019).
    pub fn get_prompt_template_paths(&self) -> Vec<String> {
        self.string_array("prompts")
    }

    /// `setPromptTemplatePaths` (settings-manager.ts:1021-1025).
    pub fn set_prompt_template_paths(&mut self, paths: Vec<String>) {
        self.global_settings.set(
            "prompts",
            Value::Array(paths.into_iter().map(Value::String).collect()),
        );
        self.mark_modified("prompts", None);
        self.save();
    }

    /// `setProjectPromptTemplatePaths` (settings-manager.ts:1027-1031).
    pub fn set_project_prompt_template_paths(
        &mut self,
        paths: Vec<String>,
    ) -> Result<(), RpiError> {
        self.update_project_settings("prompts", |settings| {
            settings.set(
                "prompts",
                Value::Array(paths.into_iter().map(Value::String).collect()),
            );
        })
    }

    /// `getThemePaths` (settings-manager.ts:1033-1035).
    pub fn get_theme_paths(&self) -> Vec<String> {
        self.string_array("themes")
    }

    /// `setThemePaths` (settings-manager.ts:1037-1041).
    pub fn set_theme_paths(&mut self, paths: Vec<String>) {
        self.global_settings.set(
            "themes",
            Value::Array(paths.into_iter().map(Value::String).collect()),
        );
        self.mark_modified("themes", None);
        self.save();
    }

    /// `setProjectThemePaths` (settings-manager.ts:1043-1047).
    pub fn set_project_theme_paths(&mut self, paths: Vec<String>) -> Result<(), RpiError> {
        self.update_project_settings("themes", |settings| {
            settings.set(
                "themes",
                Value::Array(paths.into_iter().map(Value::String).collect()),
            );
        })
    }

    /// `[...(settings[key] ?? [])]` (settings-manager.ts:970,986,1002,1018,1034).
    /// A non-array value reads as empty instead of throwing (upstream throws
    /// a TypeError on such malformed data).
    fn string_array(&self, key: &str) -> Vec<String> {
        self.settings
            .get(key)
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `getEnableSkillCommands` (settings-manager.ts:1049-1051) —
    /// default true.
    pub fn get_enable_skill_commands(&self) -> bool {
        self.settings
            .get_bool("enableSkillCommands")
            .unwrap_or(true)
    }

    /// `setEnableSkillCommands` (settings-manager.ts:1053-1057).
    pub fn set_enable_skill_commands(&mut self, enabled: bool) {
        self.global_settings
            .set("enableSkillCommands", Value::Bool(enabled));
        self.mark_modified("enableSkillCommands", None);
        self.save();
    }

    /// `getThinkingBudgets` (settings-manager.ts:1059-1061).
    pub fn get_thinking_budgets(&self) -> Option<ThinkingBudgetsSettings> {
        self.settings
            .get("thinkingBudgets")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    /// `getShowImages` (settings-manager.ts:1063-1065) — default true.
    pub fn get_show_images(&self) -> bool {
        self.settings
            .nested_bool("terminal", "showImages")
            .unwrap_or(true)
    }

    /// `getTerminalCapabilityOverrides` (settings-manager.ts:1131-1141 @
    /// 9841914, e86823096 / #8665): map `terminal.images` (`"kitty"`/
    /// `"iterm2"` → protocol, `false` → disabled, `"auto"`/absent → no
    /// override) and boolean `terminal.trueColor` / `terminal.hyperlinks`
    /// (`"auto"`/absent → no override) into the programmatic capability
    /// override set.
    pub fn get_terminal_capability_overrides(&self) -> TerminalCapabilityOverrides {
        let images = match self.settings.nested("terminal", "images") {
            Some(Value::String(protocol)) if protocol == "kitty" => {
                Some(Some(ImageProtocol::Kitty))
            }
            Some(Value::String(protocol)) if protocol == "iterm2" => {
                Some(Some(ImageProtocol::ITerm2))
            }
            Some(Value::Bool(false)) => Some(None),
            _ => None,
        };
        TerminalCapabilityOverrides {
            images,
            true_color: self.settings.nested_bool("terminal", "trueColor"),
            hyperlinks: self.settings.nested_bool("terminal", "hyperlinks"),
        }
    }

    /// `setShowImages` (settings-manager.ts:1067-1074).
    pub fn set_show_images(&mut self, show: bool) {
        self.global_settings
            .set_nested("terminal", "showImages", Value::Bool(show));
        self.mark_modified("terminal", Some("showImages"));
        self.save();
    }

    /// `getImageWidthCells` (settings-manager.ts:1076-1082) — default 60;
    /// non-numeric values fall back to 60; `Math.max(1, Math.floor(w))`.
    pub fn get_image_width_cells(&self) -> u64 {
        match value_u64(self.settings.nested("terminal", "imageWidthCells")) {
            Some(width) => width.max(1),
            None => 60,
        }
    }

    /// `setImageWidthCells` (settings-manager.ts:1084-1091) —
    /// `Math.max(1, Math.floor(width))` (floor is implicit in `u64`).
    pub fn set_image_width_cells(&mut self, width: u64) {
        self.global_settings.set_nested(
            "terminal",
            "imageWidthCells",
            Value::Number(width.max(1).into()),
        );
        self.mark_modified("terminal", Some("imageWidthCells"));
        self.save();
    }

    /// `getClearOnShrink` (settings-manager.ts:1093-1099): setting first,
    /// then the `RPI_CLEAR_ON_SHRINK === "1"` env fallback, default false.
    pub fn get_clear_on_shrink(&self) -> bool {
        if let Some(clear_on_shrink) = self.settings.nested_bool("terminal", "clearOnShrink") {
            return clear_on_shrink;
        }
        environment::clear_on_shrink_enabled()
    }

    /// `setClearOnShrink` (settings-manager.ts:1101-1108).
    pub fn set_clear_on_shrink(&mut self, enabled: bool) {
        self.global_settings
            .set_nested("terminal", "clearOnShrink", Value::Bool(enabled));
        self.mark_modified("terminal", Some("clearOnShrink"));
        self.save();
    }

    /// `getShowTerminalProgress` (settings-manager.ts:1110-1112) —
    /// default false.
    pub fn get_show_terminal_progress(&self) -> bool {
        self.settings
            .nested_bool("terminal", "showTerminalProgress")
            .unwrap_or(false)
    }

    /// `setShowTerminalProgress` (settings-manager.ts:1114-1121).
    pub fn set_show_terminal_progress(&mut self, enabled: bool) {
        self.global_settings
            .set_nested("terminal", "showTerminalProgress", Value::Bool(enabled));
        self.mark_modified("terminal", Some("showTerminalProgress"));
        self.save();
    }

    /// `getImageAutoResize` (settings-manager.ts:1123-1125) — default true.
    pub fn get_image_auto_resize(&self) -> bool {
        self.settings
            .nested_bool("images", "autoResize")
            .unwrap_or(true)
    }

    /// `setImageAutoResize` (settings-manager.ts:1127-1134).
    pub fn set_image_auto_resize(&mut self, enabled: bool) {
        self.global_settings
            .set_nested("images", "autoResize", Value::Bool(enabled));
        self.mark_modified("images", Some("autoResize"));
        self.save();
    }

    /// `getBlockImages` (settings-manager.ts:1136-1138) — default false.
    pub fn get_block_images(&self) -> bool {
        self.settings
            .nested_bool("images", "blockImages")
            .unwrap_or(false)
    }

    /// `setBlockImages` (settings-manager.ts:1140-1147).
    pub fn set_block_images(&mut self, blocked: bool) {
        self.global_settings
            .set_nested("images", "blockImages", Value::Bool(blocked));
        self.mark_modified("images", Some("blockImages"));
        self.save();
    }

    /// `getEnabledModels` (settings-manager.ts:1149-1151).
    pub fn get_enabled_models(&self) -> Option<Vec<String>> {
        let array = self.settings.get("enabledModels")?.as_array()?;
        Some(
            array
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        )
    }

    /// `getDefaultTools` (settings-manager.ts:1273-1277 @ 4d9aa837c): the
    /// initial built-in tool selection — `None` when unset; `Some(vec![])`
    /// (empty array) means "no built-in tools, keep extension/SDK tools".
    /// Project scope replaces (not merges) the global value via the normal
    /// settings merge semantics.
    pub fn get_default_tools(&self) -> Option<Vec<String>> {
        let tools = self.settings.get("defaultTools")?;
        // `getDefaultTools` (settings-manager.ts:1433-1438): non-string
        // entries are dropped before resolving; a non-array value resolves
        // like an empty list.
        let entries: Vec<String> = tools
            .as_array()
            .map(|array| {
                array
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Some(resolve_default_tools(&entries))
    }

    /// `setEnabledModels` (settings-manager.ts:1153-1157). `None` drops the
    /// key.
    pub fn set_enabled_models(&mut self, patterns: Option<Vec<String>>) {
        match patterns {
            Some(patterns) => self.global_settings.set(
                "enabledModels",
                Value::Array(patterns.into_iter().map(Value::String).collect()),
            ),
            None => self.global_settings.remove("enabledModels"),
        }
        self.mark_modified("enabledModels", None);
        self.save();
    }

    /// `getDoubleEscapeAction` (settings-manager.ts:1159-1161) —
    /// default "tree".
    pub fn get_double_escape_action(&self) -> DoubleEscapeAction {
        match self.settings.get_str("doubleEscapeAction") {
            Some("fork") => DoubleEscapeAction::Fork,
            Some("none") => DoubleEscapeAction::None,
            _ => DoubleEscapeAction::Tree,
        }
    }

    /// `setDoubleEscapeAction` (settings-manager.ts:1163-1167).
    pub fn set_double_escape_action(&mut self, action: DoubleEscapeAction) {
        self.global_settings
            .set("doubleEscapeAction", json_value(&action));
        self.mark_modified("doubleEscapeAction", None);
        self.save();
    }

    /// `getTreeFilterMode` (settings-manager.ts:1169-1173): values outside
    /// the valid list fall back to "default".
    pub fn get_tree_filter_mode(&self) -> TreeFilterMode {
        match self.settings.get_str("treeFilterMode") {
            Some("no-tools") => TreeFilterMode::NoTools,
            Some("user-only") => TreeFilterMode::UserOnly,
            Some("labeled-only") => TreeFilterMode::LabeledOnly,
            Some("all") => TreeFilterMode::All,
            _ => TreeFilterMode::Default,
        }
    }

    /// `setTreeFilterMode` (settings-manager.ts:1175-1179).
    pub fn set_tree_filter_mode(&mut self, mode: TreeFilterMode) {
        self.global_settings
            .set("treeFilterMode", json_value(&mode));
        self.mark_modified("treeFilterMode", None);
        self.save();
    }

    /// `getShowHardwareCursor` (settings-manager.ts:1181-1183): setting,
    /// then the `RPI_HARDWARE_CURSOR === "1"` env fallback.
    pub fn get_show_hardware_cursor(&self) -> bool {
        self.settings
            .get_bool("showHardwareCursor")
            .unwrap_or_else(environment::hardware_cursor_enabled)
    }

    /// `setShowHardwareCursor` (settings-manager.ts:1185-1189).
    pub fn set_show_hardware_cursor(&mut self, enabled: bool) {
        self.global_settings
            .set("showHardwareCursor", Value::Bool(enabled));
        self.mark_modified("showHardwareCursor", None);
        self.save();
    }

    /// `getEditorPaddingX` (settings-manager.ts:1191-1193) — default 0.
    pub fn get_editor_padding_x(&self) -> u64 {
        value_u64(self.settings.get("editorPaddingX")).unwrap_or(0)
    }

    /// `setEditorPaddingX` (settings-manager.ts:1195-1199) —
    /// `Math.max(0, Math.min(3, Math.floor(v)))`.
    pub fn set_editor_padding_x(&mut self, padding: u64) {
        self.global_settings
            .set("editorPaddingX", Value::Number(padding.min(3).into()));
        self.mark_modified("editorPaddingX", None);
        self.save();
    }

    /// `getOutputPad` (settings-manager.ts:1201-1203) — `=== 0 ? 0 : 1`:
    /// any non-zero (or missing) value yields 1.
    pub fn get_output_pad(&self) -> u8 {
        if self.settings.get("outputPad").and_then(Value::as_f64) == Some(0.0) {
            0
        } else {
            1
        }
    }

    /// `setOutputPad` (settings-manager.ts:1205-1209).
    pub fn set_output_pad(&mut self, padding: u8) {
        self.global_settings
            .set("outputPad", Value::Number(u64::from(padding).into()));
        self.mark_modified("outputPad", None);
        self.save();
    }

    /// `getAutocompleteMaxVisible` (settings-manager.ts:1211-1213) —
    /// default 5.
    pub fn get_autocomplete_max_visible(&self) -> u64 {
        value_u64(self.settings.get("autocompleteMaxVisible")).unwrap_or(5)
    }

    /// `setAutocompleteMaxVisible` (settings-manager.ts:1215-1219) —
    /// `Math.max(3, Math.min(20, Math.floor(v)))`.
    pub fn set_autocomplete_max_visible(&mut self, max_visible: u64) {
        self.global_settings.set(
            "autocompleteMaxVisible",
            Value::Number(max_visible.clamp(3, 20).into()),
        );
        self.mark_modified("autocompleteMaxVisible", None);
        self.save();
    }

    /// `getCodeBlockIndent` (settings-manager.ts:1221-1223) —
    /// default two spaces.
    pub fn get_code_block_indent(&self) -> String {
        self.settings
            .nested("markdown", "codeBlockIndent")
            .and_then(Value::as_str)
            .unwrap_or("  ")
            .to_string()
    }

    /// `getMermaidRenderingMode` (settings-manager.ts:1263-1266) — anything
    /// that is not `"off"` or `"final"` resolves to `"streaming"`.
    pub fn get_mermaid_rendering_mode(&self) -> MermaidRenderingMode {
        match self
            .settings
            .nested("markdown", "mermaid")
            .and_then(Value::as_str)
        {
            Some("off") => MermaidRenderingMode::Off,
            Some("final") => MermaidRenderingMode::Final,
            _ => MermaidRenderingMode::Streaming,
        }
    }

    /// `setMermaidRenderingMode` (settings-manager.ts:1268-1273).
    pub fn set_mermaid_rendering_mode(&mut self, mode: MermaidRenderingMode) {
        let changed = self.get_mermaid_rendering_mode() != mode;
        self.global_settings
            .set_nested("markdown", "mermaid", json_value(&mode));
        self.mark_modified("markdown", Some("mermaid"));
        self.save();
        if changed {
            bump_mermaid_mode_generation();
        }
    }

    /// `getTuiMode` (settings-manager.ts:1370-1372 @ 88ff80b98): default
    /// `"fullscreen"`; only `"regular"` returns regular.
    pub fn get_tui_mode(&self) -> TuiMode {
        match self.settings.get_str("tuiMode") {
            Some("regular") => TuiMode::Regular,
            _ => TuiMode::Fullscreen,
        }
    }

    /// `setTuiMode` (settings-manager.ts:1134-1138 @ 5446cd754).
    pub fn set_tui_mode(&mut self, mode: TuiMode) {
        self.global_settings.set("tuiMode", json_value(&mode));
        self.mark_modified("tuiMode", None);
        self.save();
    }

    /// `getFullscreenExitOutput` (settings-manager.ts:1140-1142 @ 5446cd754):
    /// default `"transcript"`; only `"resume-hint"` returns resume-hint.
    pub fn get_fullscreen_exit_output(&self) -> FullscreenExitOutput {
        match self.settings.get_str("fullscreenExitOutput") {
            Some("resume-hint") => FullscreenExitOutput::ResumeHint,
            _ => FullscreenExitOutput::Transcript,
        }
    }

    /// `setFullscreenExitOutput` (settings-manager.ts:1144-1148 @ 5446cd754).
    pub fn set_fullscreen_exit_output(&mut self, output: FullscreenExitOutput) {
        self.global_settings
            .set("fullscreenExitOutput", json_value(&output));
        self.mark_modified("fullscreenExitOutput", None);
        self.save();
    }

    /// `getFullscreenScrollbar` (settings-manager.ts:1150-1153 @ 5446cd754):
    /// default `"auto"`; only `"always"` / `"hidden"` pass through.
    pub fn get_fullscreen_scrollbar(&self) -> ScrollbarMode {
        match self.settings.get_str("fullscreenScrollbar") {
            Some("always") => ScrollbarMode::Always,
            Some("hidden") => ScrollbarMode::Hidden,
            _ => ScrollbarMode::Auto,
        }
    }

    /// `setFullscreenScrollbar` (settings-manager.ts:1155-1159 @ 5446cd754).
    pub fn set_fullscreen_scrollbar(&mut self, mode: ScrollbarMode) {
        self.global_settings
            .set("fullscreenScrollbar", json_value(&mode));
        self.mark_modified("fullscreenScrollbar", None);
        self.save();
    }

    /// `getFullscreenCopyOnSelect` (settings-manager.ts:1232-1235 @ 9841914,
    /// 4e4949299): default `true`; no effect in regular TUI mode.
    pub fn get_fullscreen_copy_on_select(&self) -> bool {
        self.settings
            .get_bool("fullscreenCopyOnSelect")
            .unwrap_or(true)
    }

    /// `setFullscreenCopyOnSelect` (settings-manager.ts:1237-1241).
    pub fn set_fullscreen_copy_on_select(&mut self, enabled: bool) {
        self.global_settings
            .set("fullscreenCopyOnSelect", Value::Bool(enabled));
        self.mark_modified("fullscreenCopyOnSelect", None);
        self.save();
    }

    /// `getFullscreenWheelScrollLines` (settings-manager.ts:1388-1393 @
    /// f1927c2d5, #9758): `"auto"` default; finite numbers are floored and
    /// clamped to 1-100, everything else falls back to `"auto"`.
    pub fn get_fullscreen_wheel_scroll_lines(&self) -> WheelScrollLines {
        match self.settings.get("fullscreenWheelScrollLines") {
            Some(Value::Number(number)) => match number.as_f64() {
                Some(lines) if lines.is_finite() => {
                    let lines = lines.floor().clamp(1.0, 100.0) as u64;
                    WheelScrollLines::lines(lines)
                }
                _ => WheelScrollLines::Auto,
            },
            _ => WheelScrollLines::Auto,
        }
    }

    /// `setFullscreenWheelScrollLines` (settings-manager.ts:1395-1399):
    /// numbers persist clamped to 1-100.
    pub fn set_fullscreen_wheel_scroll_lines(&mut self, lines: WheelScrollLines) {
        let value = match lines {
            WheelScrollLines::Auto => Value::String("auto".to_string()),
            WheelScrollLines::Lines(lines) => Value::Number(lines.clamp(1, 100).into()),
        };
        self.global_settings
            .set("fullscreenWheelScrollLines", value);
        self.mark_modified("fullscreenWheelScrollLines", None);
        self.save();
    }

    /// `getWarnings` (settings-manager.ts:1225-1227) — returns a copy;
    /// defaults are applied by consumers (`anthropicExtraUsage`: true).
    pub fn get_warnings(&self) -> WarningSettings {
        self.settings
            .get("warnings")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    /// `setWarnings` (settings-manager.ts:1229-1233).
    pub fn set_warnings(&mut self, warnings: &WarningSettings) {
        self.global_settings.set("warnings", json_value(warnings));
        self.mark_modified("warnings", None);
        self.save();
    }

    /// `codemode` keys (settings-manager.ts:103-108; V16-13 FR-D R1/R2).
    /// Malformed values follow the upstream readers: mode falls back to
    /// `on`, a non-finite/negative `inlineBudget` counts as unset. Project
    /// values override global ones per key (deep merge).
    pub fn get_codemode_settings(&self) -> CodemodeSettings {
        let object = self
            .settings
            .get("codemode")
            .and_then(|value| value.as_object());
        let mode = match object
            .and_then(|object| object.get("mode"))
            .and_then(|value| value.as_str())
        {
            Some("only") => CodemodeMode::Only,
            _ => CodemodeMode::On,
        };
        let inline_budget = object
            .and_then(|object| object.get("inlineBudget"))
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.floor() as u64);
        CodemodeSettings {
            mode,
            inline_budget,
        }
    }

    /// `codemode` key writer (global scope, like the other setters).
    pub fn set_codemode_settings(&mut self, settings: &CodemodeSettings) {
        let mut object = serde_json::Map::new();
        object.insert(
            "mode".to_string(),
            Value::String(
                match settings.mode {
                    CodemodeMode::On => "on",
                    CodemodeMode::Only => "only",
                }
                .to_string(),
            ),
        );
        if let Some(budget) = settings.inline_budget {
            object.insert("inlineBudget".to_string(), Value::Number(budget.into()));
        }
        self.global_settings.set("codemode", Value::Object(object));
        self.mark_modified("codemode", None);
        self.save();
    }

    /// `usage` keys consumed by the host usage-provider framework (V16-05
    /// FR-A; rpi-own). Malformed values follow the codemode reader
    /// convention: a non-object `usage` section yields the defaults, a
    /// non-string/non-object provider entry is skipped, and a
    /// non-finite/negative `timeoutMs` counts as unset. Project values
    /// override global ones per key (deep merge).
    pub fn get_usage_settings(&self) -> UsageSettings {
        let Some(object) = self
            .settings
            .get("usage")
            .and_then(|value| value.as_object())
        else {
            return UsageSettings::default();
        };
        let mut providers = BTreeMap::new();
        if let Some(entries) = object.get("providers").and_then(|value| value.as_object()) {
            for (provider, value) in entries {
                if provider.is_empty() {
                    continue;
                }
                match value {
                    Value::String(script) if !script.is_empty() => {
                        providers.insert(
                            provider.clone(),
                            UsageProviderConfig {
                                script: script.clone(),
                                ..UsageProviderConfig::default()
                            },
                        );
                    }
                    Value::Object(entry) => {
                        let Some(script) = entry
                            .get("script")
                            .and_then(Value::as_str)
                            .filter(|script| !script.is_empty())
                        else {
                            continue;
                        };
                        providers.insert(
                            provider.clone(),
                            UsageProviderConfig {
                                script: script.to_owned(),
                                base_url: entry
                                    .get("baseUrl")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                api_key_env: entry
                                    .get("apiKeyEnv")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                model: entry
                                    .get("model")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
        let timeout_ms = object
            .get("timeoutMs")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.floor() as u64);
        UsageSettings {
            providers,
            timeout_ms,
        }
    }
}

/// `Pick<Model, "provider" | "id">` (settings-manager.ts:858 @ 46bde88a1):
/// the model identity the per-model compaction overrides key on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionModelRef<'a> {
    pub provider: &'a str,
    pub id: &'a str,
}

impl CompactionModelRef<'_> {
    /// `${provider}/${id}` settings key (settings-manager.ts:866-867 @
    /// 46bde88a1) — the per-model key convention shared with the models.json
    /// `modelOverrides` face (V15-01 FR-E seam, design baseline §1.3
    /// ruling 3).
    pub fn settings_key(self) -> String {
        format!("{}/{}", self.provider, self.id)
    }
}

/// Resolved return type of [`SettingsManager::get_compaction_settings`]
/// (settings-manager.ts:781-787).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionConfig {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

/// Resolved return type of [`SettingsManager::get_branch_summary_settings`]
/// (settings-manager.ts:789-794).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BranchSummaryConfig {
    pub reserve_tokens: u64,
    pub skip_prompt: bool,
}

/// Resolved return type of [`SettingsManager::get_retry_settings`]
/// (settings-manager.ts:813-819 @ c37b0e03b — adds `maxAgentDelayMs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryConfig {
    pub enabled: bool,
    pub max_retries: u64,
    pub base_delay_ms: u64,
    /// Max agent-level retry delay (`retry.maxAgentDelayMs`, default
    /// 60s — #8826).
    pub max_agent_delay_ms: u64,
}

/// Resolved return type of [`SettingsManager::get_provider_retry_settings`]
/// (settings-manager.ts:834-840).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRetryConfig {
    pub timeout_ms: Option<u64>,
    pub max_retries: Option<u64>,
    pub max_retry_delay_ms: u64,
}

// ---------------------------------------------------------------------------
// randomUUID (settings-manager.ts:962)
// ---------------------------------------------------------------------------

/// `crypto.randomUUID()` — UUID v4. Entropy comes from `/dev/urandom` on
/// unix; the fallback mixes time, pid, and a counter (not cryptographically
/// secure — see module header).
fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    fill_random_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 1
    let mut out = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn fill_random_bytes(bytes: &mut [u8; 16]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut file) = std::fs::File::open("/dev/urandom")
            && file.read_exact(bytes).is_ok()
        {
            return;
        }
    }
    // Fallback: time/pid/counter mix (same approach as tools::random_hex_16).
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let lo = (nanos as u64) ^ ((std::process::id() as u64) << 32);
    let hi = ((nanos >> 64) as u64).wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed));
    bytes[..8].copy_from_slice(&lo.to_le_bytes());
    bytes[8..].copy_from_slice(&hi.to_le_bytes());
}

#[cfg(test)]
mod tests {
    //! Port of `packages/coding-agent/test/settings-manager.test.ts` (511
    //! lines) plus unit tests for `deepMergeSettings` and the four legacy
    //! migrations. `flush()` calls from the upstream async tests are omitted
    //! (this port writes synchronously). Env-manipulating tests are
    //! serialized through `ENV_LOCK` (the process environment is global).
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard};

    use serde_json::json;

    use super::*;
    use crate::tools::test_helpers::TempDir;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn set(vars: &[(&'static str, Option<&str>)]) -> (MutexGuard<'static, ()>, Self) {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = vars
                .iter()
                .map(|(name, _)| (*name, std::env::var(name).ok()))
                .collect();
            for (name, value) in vars {
                match value {
                    Some(v) => rpi_test_env::set_var(name, v),
                    None => rpi_test_env::remove_var(name),
                }
            }
            (lock, EnvGuard { saved })
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, value) in &self.saved {
                match value {
                    Some(v) => rpi_test_env::set_var(name, v),
                    None => rpi_test_env::remove_var(name),
                }
            }
        }
    }

    struct TestDirs {
        _tmp: TempDir,
        agent_dir: PathBuf,
        project_dir: PathBuf,
    }

    /// Upstream `beforeEach`: fresh agent dir and `project/.rpi`.
    fn test_dirs() -> TestDirs {
        let tmp = TempDir::new();
        let agent_dir = tmp.path().join("agent");
        let project_dir = tmp.path().join("project");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(project_dir.join(".rpi")).unwrap();
        TestDirs {
            _tmp: tmp,
            agent_dir,
            project_dir,
        }
    }

    fn global_path(dirs: &TestDirs) -> PathBuf {
        dirs.agent_dir.join("settings.json")
    }

    fn project_path(dirs: &TestDirs) -> PathBuf {
        dirs.project_dir.join(".rpi").join("settings.json")
    }

    fn write_json(path: &Path, value: Value) {
        std::fs::write(path, serde_json::to_string(&value).unwrap()).unwrap();
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn create(dirs: &TestDirs) -> SettingsManager {
        SettingsManager::create(
            &dirs.project_dir,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions::default(),
        )
    }

    fn settings(value: Value) -> Settings {
        Settings::from_map(value.as_object().unwrap().clone())
    }

    /// `retry.maxAgentDelayMs` (#8826): explicit value overrides the 60s
    /// default; the key rides the existing `retry` object untouched.
    #[test]
    fn test_get_retry_settings_max_agent_delay_ms_override() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"retry": {"enabled": true, "maxRetries": 5, "baseDelayMs": 30000, "maxAgentDelayMs": 90000}}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_retry_settings(),
            RetryConfig {
                enabled: true,
                max_retries: 5,
                base_delay_ms: 30000,
                max_agent_delay_ms: 90_000,
            }
        );
    }

    // `defaultTools` (settings-manager.ts:128 @ 4d9aa837c; docs/settings.md
    // Tools §244): a project array replaces (not merges) the global array.
    #[test]
    fn default_tools_project_scope_replaces_global() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["read", "bash"]}),
        );
        write_json(
            &project_path(&dirs),
            serde_json::json!({"defaultTools": ["grep"]}),
        );
        let manager = create(&dirs);
        assert_eq!(manager.get_default_tools(), Some(vec!["grep".to_string()]));
    }

    #[test]
    fn default_tools_global_only_when_project_unset() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["read", "bash"]}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_default_tools(),
            Some(vec!["read".to_string(), "bash".to_string()])
        );
    }

    // V16-13 FR-C (settings-manager.ts:212-247 @ 30a1d1849): a modifier-only
    // override list appends to the inherited list; plain names replace.
    #[test]
    fn default_tools_modifier_only_project_appends_to_global() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["read", "bash"]}),
        );
        write_json(
            &project_path(&dirs),
            serde_json::json!({"defaultTools": ["+codemode", "-bash"]}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_default_tools(),
            Some(vec!["read".to_string(), "codemode".to_string()])
        );
    }

    #[test]
    fn default_tools_modifier_only_without_global_resolves_from_defaults() {
        let dirs = test_dirs();
        write_json(
            &project_path(&dirs),
            serde_json::json!({"defaultTools": ["+tool_search", "-write"]}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_default_tools(),
            Some(vec![
                "read".to_string(),
                "bash".to_string(),
                "edit".to_string(),
                "tool_search".to_string()
            ])
        );
    }

    #[test]
    fn default_tools_resolution_applies_modifiers_in_order() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["+x", "-x", "-bash", "+bash"]}),
        );
        let manager = create(&dirs);
        // `+x` adds, `-x` removes, `-bash` removes, `+bash` re-adds at the
        // end: order is observable.
        assert_eq!(
            manager.get_default_tools(),
            Some(vec![
                "read".to_string(),
                "edit".to_string(),
                "write".to_string(),
                "bash".to_string()
            ])
        );
    }

    #[test]
    fn default_tools_malformed_project_value_replaces() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["read", "bash"]}),
        );
        write_json(
            &project_path(&dirs),
            serde_json::json!({"defaultTools": "nope"}),
        );
        let manager = create(&dirs);
        assert!(manager.project_settings_load_error.is_some());
        assert_eq!(
            manager.get_default_tools(),
            Some(vec!["read".to_string(), "bash".to_string()])
        );
    }

    #[test]
    fn default_tools_plus_empty_name_and_missing_removal_are_noops() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            serde_json::json!({"defaultTools": ["+", "-missing"]}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_default_tools(),
            Some(vec![
                "read".to_string(),
                "bash".to_string(),
                "edit".to_string(),
                "write".to_string()
            ])
        );
    }

    // V16-13 FR-D R1/R2: `codemode.mode` / `codemode.inlineBudget` typed
    // accessors (settings-manager.ts:95-108 @ 8562bcf66).
    #[test]
    fn codemode_settings_keys_validate_and_round_trip() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"codemode": {"mode": "only", "inlineBudget": 12.9}}),
        );
        let manager = create(&dirs);
        let settings = manager.get_codemode_settings();
        assert_eq!(settings.mode, CodemodeMode::Only);
        assert_eq!(settings.inline_budget, Some(12));

        write_json(
            &global_path(&dirs),
            json!({"codemode": {"mode": "weird", "inlineBudget": -1}}),
        );
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_some());
        let settings = manager.get_codemode_settings();
        assert_eq!(settings.mode, CodemodeMode::On);
        assert_eq!(settings.inline_budget, None);

        // Unset object → defaults (`on`, unset budget).
        write_json(&global_path(&dirs), json!({}));
        let manager = create(&dirs);
        assert_eq!(manager.get_codemode_settings(), CodemodeSettings::default());
    }

    #[test]
    fn set_codemode_settings_writes_known_keys() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        manager.set_codemode_settings(&CodemodeSettings {
            mode: CodemodeMode::Only,
            inline_budget: Some(3000),
        });
        assert_eq!(read_json(&global_path(&dirs))["codemode"]["mode"], "only");
        assert_eq!(
            read_json(&global_path(&dirs))["codemode"]["inlineBudget"],
            3000
        );
        assert_eq!(
            manager.get_codemode_settings(),
            CodemodeSettings {
                mode: CodemodeMode::Only,
                inline_budget: Some(3000)
            }
        );
    }

    /// V16-05 FR-A: the host consumption face of `usage` (explicit provider
    /// map + timeout), accepting the string and object provider forms.
    #[test]
    fn usage_settings_keys_validate_and_round_trip() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "usage": {
                    "providers": {
                        "str-p": "/tmp/str.py",
                        "obj-p": {
                            "script": "/tmp/obj.py",
                            "baseUrl": "https://example.test",
                            "apiKeyEnv": "OBJ_KEY",
                            "model": "m1"
                        }
                    },
                    "timeoutMs": 1500.9
                }
            }),
        );
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_none());
        let settings = manager.get_usage_settings();
        assert_eq!(
            settings.providers.get("str-p"),
            Some(&UsageProviderConfig {
                script: "/tmp/str.py".to_owned(),
                ..UsageProviderConfig::default()
            })
        );
        assert_eq!(
            settings.providers.get("obj-p"),
            Some(&UsageProviderConfig {
                script: "/tmp/obj.py".to_owned(),
                base_url: Some("https://example.test".to_owned()),
                api_key_env: Some("OBJ_KEY".to_owned()),
                model: Some("m1".to_owned()),
            })
        );
        assert_eq!(settings.timeout_ms, Some(1500));

        write_json(&global_path(&dirs), json!({"usage": "nope"}));
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(manager.get_usage_settings(), UsageSettings::default());
        write_json(&global_path(&dirs), json!({}));
        let manager = create(&dirs);
        assert_eq!(manager.get_usage_settings(), UsageSettings::default());
    }

    #[test]
    fn usage_settings_reject_malformed_provider_entries() {
        for (name, entry) in [
            ("empty", serde_json::json!("")),
            (
                "missing-script",
                serde_json::json!({"baseUrl": "https://x.test"}),
            ),
            ("bad", serde_json::json!(42)),
        ] {
            let dirs = test_dirs();
            write_json(
                &global_path(&dirs),
                serde_json::json!({"usage": {"providers": {name: entry}}}),
            );
            let manager = create(&dirs);
            assert!(
                manager.global_settings_load_error.is_some(),
                "{name} must fail startup validation"
            );
            assert!(manager.get_usage_settings().providers.is_empty());
        }
    }

    // V16-13 FR-D R6: `quietStartup` tri-state (settings-manager.ts:1089-1098
    // @ f29ea3deb).
    #[test]
    fn quiet_startup_tri_state_round_trips() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        assert_eq!(manager.get_quiet_startup(), QuietStartup::False);
        manager.set_quiet_startup(QuietStartup::Header);
        assert_eq!(manager.get_quiet_startup(), QuietStartup::Header);
        assert_eq!(read_json(&global_path(&dirs))["quietStartup"], "header");
        manager.set_quiet_startup(QuietStartup::True);
        assert_eq!(manager.get_quiet_startup(), QuietStartup::True);
        manager.set_quiet_startup(QuietStartup::False);
        assert_eq!(manager.get_quiet_startup(), QuietStartup::False);
    }

    // =======================================================================
    // describe("preserves externally added settings")
    // =======================================================================

    // Port of "should preserve enabledModels when changing thinking level".
    #[test]
    fn test_preserves_enabled_models_when_changing_thinking_level() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"theme": "dark", "defaultModel": "claude-sonnet"}),
        );

        let mut manager = create(&dirs);

        // User edits settings.json externally to add enabledModels.
        let mut current = read_json(&global_path(&dirs));
        current["enabledModels"] = json!(["claude-opus-4-5", "gpt-5.2-codex"]);
        write_json(&global_path(&dirs), current);

        manager.set_default_thinking_level(ThinkingLevel::High);

        let saved = read_json(&global_path(&dirs));
        assert_eq!(
            saved["enabledModels"],
            json!(["claude-opus-4-5", "gpt-5.2-codex"])
        );
        assert_eq!(saved["defaultThinkingLevel"], json!("high"));
        assert_eq!(saved["theme"], json!("dark"));
        assert_eq!(saved["defaultModel"], json!("claude-sonnet"));
    }

    // Port of "should preserve custom settings when changing theme".
    #[test]
    fn test_preserves_custom_settings_when_changing_theme() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"defaultModel": "claude-sonnet"}),
        );

        let mut manager = create(&dirs);

        let mut current = read_json(&global_path(&dirs));
        current["shellPath"] = json!("/bin/zsh");
        current["extensions"] = json!(["/path/to/extension.ts"]);
        write_json(&global_path(&dirs), current);

        manager.set_theme("light");

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["shellPath"], json!("/bin/zsh"));
        assert_eq!(saved["extensions"], json!(["/path/to/extension.ts"]));
        assert_eq!(saved["theme"], json!("light"));
    }

    // Port of "should let in-memory changes override file changes for same key".
    #[test]
    fn test_in_memory_changes_override_file_changes_for_same_key() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        let mut manager = create(&dirs);

        let mut current = read_json(&global_path(&dirs));
        current["defaultThinkingLevel"] = json!("low");
        write_json(&global_path(&dirs), current);

        manager.set_default_thinking_level(ThinkingLevel::High);

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["defaultThinkingLevel"], json!("high"));
    }

    // =======================================================================
    // describe("packages migration")
    // =======================================================================

    // Port of "should keep local-only extensions in extensions array".
    #[test]
    fn test_keeps_local_only_extensions_in_extensions_array() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"extensions": ["/local/ext.ts", "./relative/ext.ts"]}),
        );

        let manager = create(&dirs);

        assert_eq!(manager.get_packages(), Vec::<PackageSource>::new());
        assert_eq!(
            manager.get_extension_paths(),
            vec!["/local/ext.ts".to_string(), "./relative/ext.ts".to_string()]
        );
    }

    // Port of "should handle packages with filtering objects".
    #[test]
    fn test_handles_packages_with_filtering_objects() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "packages": [
                    "npm:simple-pkg",
                    {"source": "npm:shitty-extensions", "extensions": ["extensions/oracle.ts"], "skills": []}
                ]
            }),
        );

        let manager = create(&dirs);

        let packages = manager.get_packages();
        assert_eq!(packages.len(), 2);
        assert_eq!(
            packages[0],
            PackageSource::Source("npm:simple-pkg".to_string())
        );
        assert_eq!(
            packages[1],
            PackageSource::Filtered(PackageSourceFilter {
                source: "npm:shitty-extensions".to_string(),
                autoload: None,
                extensions: Some(vec!["extensions/oracle.ts".to_string()]),
                skills: Some(Vec::new()),
                prompts: None,
                themes: None,
            })
        );
    }

    // =======================================================================
    // describe("reload")
    // =======================================================================

    // Port of "should reload global settings from disk".
    #[test]
    fn test_reloads_global_settings_from_disk() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"theme": "dark", "extensions": ["/before.ts"]}),
        );

        let mut manager = create(&dirs);

        write_json(
            &global_path(&dirs),
            json!({"theme": "light", "extensions": ["/after.ts"], "defaultModel": "claude-sonnet"}),
        );

        manager.reload();

        assert_eq!(manager.get_theme().as_deref(), Some("light"));
        assert_eq!(manager.get_extension_paths(), vec!["/after.ts".to_string()]);
        assert_eq!(
            manager.get_default_model().as_deref(),
            Some("claude-sonnet")
        );
    }

    // Port of "should keep previous settings when file is invalid".
    #[test]
    fn test_keeps_previous_settings_when_file_invalid() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        let mut manager = create(&dirs);

        std::fs::write(global_path(&dirs), "{ invalid json").unwrap();
        manager.reload();

        assert_eq!(manager.get_theme().as_deref(), Some("dark"));
    }

    // =======================================================================
    // describe("theme setting")
    // =======================================================================

    // Port of "stores slash-separated automatic theme settings separately
    // from fixed theme names".
    #[test]
    fn test_slash_separated_theme_setting() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "light/dark"}));

        let mut manager = create(&dirs);

        assert_eq!(manager.get_theme(), None);
        assert_eq!(manager.get_theme_setting().as_deref(), Some("light/dark"));

        manager.set_theme("solarized-light/tokyo-night");

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["theme"], json!("solarized-light/tokyo-night"));
    }

    // =======================================================================
    // describe("error tracking")
    // =======================================================================

    // Port of "should collect and clear load errors via drainErrors".
    #[test]
    fn test_drain_errors_collects_and_clears() {
        let dirs = test_dirs();
        std::fs::write(global_path(&dirs), "{ invalid global json").unwrap();
        std::fs::write(project_path(&dirs), "{ invalid project json").unwrap();

        let mut manager = create(&dirs);
        let errors = manager.drain_errors();

        assert_eq!(errors.len(), 2);
        let mut scopes: Vec<&str> = errors.iter().map(|e| e.scope.as_str()).collect();
        scopes.sort();
        assert_eq!(scopes, vec!["global", "project"]);
        assert!(manager.drain_errors().is_empty());
    }

    /// V17-01 R2.2.2 (rpi-own [VARIANT]): legacy Azure provider keys in
    /// settings.json are diagnosed per scope with file + key position; the
    /// settings still load and are never rewritten.
    #[test]
    fn legacy_azure_provider_keys_are_diagnosed_without_rewriting() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "defaultProvider": "azure-openai-responses",
                "enabledModels": ["azure-openai-responses/gpt-5.4", "azure/*"],
                "modelThinkingLevels": {"azure-openai-responses/gpt-5.4": "high"}
            }),
        );
        let mut manager = create(&dirs);
        let errors = manager.drain_errors();
        assert_eq!(errors.len(), 3, "{errors:?}");
        let messages: Vec<String> = errors
            .iter()
            .map(|error| error.error.raw_message())
            .collect();
        assert!(messages.iter().any(|m| m.contains("defaultProvider")));
        assert!(messages.iter().any(|m| m.contains("enabledModels[0]")));
        assert!(
            messages
                .iter()
                .any(|m| m.contains("modelThinkingLevels.azure-openai-responses/gpt-5.4"))
        );
        for message in &messages {
            assert!(message.contains(&global_path(&dirs).display().to_string()));
            assert!(message.contains("renamed"));
        }
        // The settings still load (no rewrite, no alias): the old value
        // remains visible so the user can see exactly what must change.
        assert_eq!(
            manager.get_default_provider().as_deref(),
            Some("azure-openai-responses")
        );
        let stored = read_json(&global_path(&dirs));
        assert_eq!(stored["defaultProvider"], "azure-openai-responses");
        // The `azure/*` entry is legitimate and never triggers.
        assert_eq!(manager.get_enabled_models().unwrap().len(), 2);
    }

    // =======================================================================
    // describe("project trust")
    // =======================================================================

    // Port of "should skip project settings when project is not trusted".
    #[test]
    fn test_skips_project_settings_when_not_trusted() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "global"}));
        write_json(&project_path(&dirs), json!({"theme": "project"}));

        let manager = SettingsManager::create(
            &dirs.project_dir,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );

        assert!(!manager.is_project_trusted());
        assert_eq!(manager.get_theme().as_deref(), Some("global"));
        assert_eq!(manager.get_project_settings(), Settings::new());
    }

    // Port of "should reload project settings after trust changes to true".
    #[test]
    fn test_reloads_project_settings_after_trust_true() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "global"}));
        write_json(&project_path(&dirs), json!({"theme": "project"}));
        let mut manager = SettingsManager::create(
            &dirs.project_dir,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );

        manager.set_project_trusted(true);

        assert!(manager.is_project_trusted());
        assert_eq!(manager.get_theme().as_deref(), Some("project"));
    }

    // Port of "should fail project settings writes when project is not trusted".
    #[test]
    fn test_fails_project_writes_when_not_trusted() {
        let dirs = test_dirs();
        write_json(&project_path(&dirs), json!({"packages": ["npm:existing"]}));
        let mut manager = SettingsManager::create(
            &dirs.project_dir,
            Some(&dirs.agent_dir),
            SettingsManagerCreateOptions {
                project_trusted: false,
            },
        );

        let result =
            manager.set_project_packages(vec![PackageSource::Source("npm:new".to_string())]);
        match result {
            Err(RpiError::Settings(message)) => {
                assert_eq!(
                    message,
                    "Project is not trusted; refusing to write project settings"
                );
            }
            other => panic!("expected settings error, got {other:?}"),
        }

        assert_eq!(manager.get_project_settings(), Settings::new());
        assert_eq!(
            read_json(&project_path(&dirs)),
            json!({"packages": ["npm:existing"]})
        );
    }

    // Port of "should read default project trust from global settings only".
    #[test]
    fn test_default_project_trust_global_only() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"defaultProjectTrust": "always"}),
        );
        write_json(
            &project_path(&dirs),
            json!({"defaultProjectTrust": "never"}),
        );

        let manager = create(&dirs);

        assert_eq!(
            manager.get_default_project_trust(),
            DefaultProjectTrust::Always
        );
    }

    // Port of "should default invalid project trust settings to ask".
    #[test]
    fn test_invalid_project_trust_defaults_to_ask() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"defaultProjectTrust": "sometimes"}),
        );

        let manager = create(&dirs);

        assert_eq!(
            manager.get_default_project_trust(),
            DefaultProjectTrust::Ask
        );
    }

    // =======================================================================
    // describe("project settings directory creation")
    // =======================================================================

    // Port of "should not create .pi folder when only reading project settings".
    #[test]
    fn test_does_not_create_rpi_dir_when_only_reading() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        std::fs::remove_dir_all(dirs.project_dir.join(".rpi")).unwrap();

        let manager = create(&dirs);

        assert!(!dirs.project_dir.join(".rpi").exists());
        assert_eq!(manager.get_theme().as_deref(), Some("dark"));
    }

    // Port of "should create .pi folder when writing project settings".
    #[test]
    fn test_creates_rpi_dir_when_writing_project_settings() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        std::fs::remove_dir_all(dirs.project_dir.join(".rpi")).unwrap();

        let mut manager = create(&dirs);

        assert!(!dirs.project_dir.join(".rpi").exists());

        manager
            .set_project_packages(vec![PackageSource::Filtered(PackageSourceFilter {
                source: "npm:test-pkg".to_string(),
                ..PackageSourceFilter::default()
            })])
            .unwrap();

        let errors = manager.drain_errors();
        assert!(errors.is_empty(), "settings errors: {errors:?}");
        assert!(dirs.project_dir.join(".rpi").exists());
        assert!(project_path(&dirs).exists());
    }

    // =======================================================================
    // describe("cacheWarming") — #9668 (V15-05 FR-A)
    // =======================================================================

    // Port of the v1.5.2 idle default; project settings stay ignored because
    // each refresh costs money. Explicit streaming/off remain unchanged.
    #[test]
    fn test_cache_warming_defaults_to_idle_and_ignores_project() {
        let dirs = test_dirs();
        assert_eq!(
            create(&dirs).get_cache_warming_mode(),
            CacheWarmingMode::Idle
        );

        write_json(&project_path(&dirs), json!({"cacheWarming": "off"}));
        assert_eq!(
            create(&dirs).get_cache_warming_mode(),
            CacheWarmingMode::Idle
        );

        write_json(&global_path(&dirs), json!({"cacheWarming": "streaming"}));
        assert_eq!(
            create(&dirs).get_cache_warming_mode(),
            CacheWarmingMode::Streaming
        );

        write_json(&global_path(&dirs), json!({"cacheWarming": "bogus"}));
        assert_eq!(
            create(&dirs).get_cache_warming_mode(),
            CacheWarmingMode::Idle
        );
    }

    // Port of "persists the mode globally" (settings-manager.test.ts:410-421).
    #[test]
    fn test_cache_warming_persists_globally() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        manager.set_cache_warming_mode(CacheWarmingMode::Off);

        assert_eq!(
            create(&dirs).get_cache_warming_mode(),
            CacheWarmingMode::Off
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                &std::fs::read_to_string(global_path(&dirs)).unwrap()
            )
            .unwrap(),
            json!({"cacheWarming": "off"})
        );
    }

    // =======================================================================
    // describe("httpIdleTimeoutMs")
    // =======================================================================

    // Port of "should default to 5 minutes" — rpi#54 / D-103 (V15-12
    // FR-C, G2: old expectation `300_000` → new expectation `0`):
    // upstream still defaults to 5 min (http-dispatcher.ts:4); rpi flips
    // the default to disabled (unlimited) — see the constant's doc comment.
    #[test]
    fn test_http_idle_timeout_defaults_to_disabled() {
        let dirs = test_dirs();
        let manager = create(&dirs);
        assert_eq!(
            manager.get_http_idle_timeout_ms().unwrap(),
            DEFAULT_HTTP_IDLE_TIMEOUT_MS
        );
        assert_eq!(DEFAULT_HTTP_IDLE_TIMEOUT_MS, 0);
    }

    // rpi#54 (V15-12 FR-A): an explicit `httpIdleTimeoutMs` must still apply
    // verbatim — only the *default* flipped.
    #[test]
    fn test_http_idle_timeout_explicit_value_still_applies() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"httpIdleTimeoutMs": 600000}));
        let manager = create(&dirs);
        assert_eq!(manager.get_http_idle_timeout_ms().unwrap(), 600_000);
    }

    // Port of "should use merged global and project settings".
    #[test]
    fn test_http_idle_timeout_merged_global_project() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"httpIdleTimeoutMs": 300000}));
        write_json(&project_path(&dirs), json!({"httpIdleTimeoutMs": 0}));

        let manager = create(&dirs);

        assert_eq!(manager.get_http_idle_timeout_ms().unwrap(), 0);
    }

    // Port of "should reject invalid timeout values".
    #[test]
    fn test_http_idle_timeout_rejects_invalid() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"httpIdleTimeoutMs": -1}));
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(
            manager.get_http_idle_timeout_ms().unwrap(),
            DEFAULT_HTTP_IDLE_TIMEOUT_MS
        );
    }

    /// V19-07 FR-A R2 (R5.1.3): the host typed `statusLine` scope rejects an
    /// illegal `liveTokens.calculation`. At startup the scope is empty and the
    /// error is recorded; on reload the previous in-memory host settings stay.
    /// A missing `calculation` (and the legacy bool/object shapes) stay valid.
    #[test]
    fn test_status_line_calculation_scope_is_strict() {
        let dirs = test_dirs();
        // Legacy shapes and the two legal values load.
        for live_tokens in [
            json!(true),
            json!({"refreshMs": 400}),
            json!({"calculation": "auto"}),
            json!({"calculation": "estimate"}),
        ] {
            write_json(
                &global_path(&dirs),
                json!({"theme": "dark", "statusLine": {"type": "items", "liveTokens": live_tokens}}),
            );
            let manager = create(&dirs);
            assert!(
                manager.global_settings_load_error.is_none(),
                "{live_tokens}"
            );
            assert_eq!(manager.get_theme().as_deref(), Some("dark"));
        }
        // Startup with an illegal value: empty settings plus the error.
        write_json(
            &global_path(&dirs),
            json!({"theme": "dark", "statusLine": {"type": "items", "liveTokens": {"calculation": "fast"}}}),
        );
        let mut manager = create(&dirs);
        let error = manager
            .global_settings_load_error
            .as_ref()
            .expect("illegal calculation fails the scope");
        assert!(error.to_string().contains("statusLine"), "{error}");
        assert_eq!(
            manager.get_theme(),
            None,
            "startup failure leaves the scope empty"
        );
        assert!(
            manager.drain_errors().iter().any(|issue| {
                issue.scope == SettingsScope::Global
                    && issue.error.to_string().contains("statusLine")
            }),
            "the startup error is reported"
        );
        // A valid file reloads cleanly, then an illegal value keeps the
        // previous in-memory host settings.
        write_json(
            &global_path(&dirs),
            json!({"theme": "light", "statusLine": {"type": "items", "liveTokens": {"calculation": "estimate"}}}),
        );
        manager.reload();
        assert!(manager.global_settings_load_error.is_none());
        assert_eq!(manager.get_theme().as_deref(), Some("light"));
        write_json(
            &global_path(&dirs),
            json!({"theme": "solarized", "statusLine": {"type": "items", "liveTokens": {"calculation": "Auto"}}}),
        );
        manager.reload();
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(
            manager.get_theme().as_deref(),
            Some("light"),
            "reload failure keeps the previous host settings"
        );
    }

    // =======================================================================
    // describe("externalEditor")
    // =======================================================================

    // Port of "should resolve editor commands by precedence".
    #[test]
    fn test_external_editor_precedence() {
        let (_lock, _guard) = EnvGuard::set(&[
            (environment::ENV_VISUAL, Some("vim")),
            (environment::ENV_EDITOR, Some("nano")),
        ]);
        assert_eq!(
            SettingsManager::in_memory(
                settings(json!({"externalEditor": "code --wait"})),
                SettingsManagerCreateOptions::default(),
            )
            .get_external_editor_command(),
            "code --wait"
        );
        assert_eq!(
            SettingsManager::in_memory(Settings::new(), SettingsManagerCreateOptions::default())
                .get_external_editor_command(),
            "vim"
        );

        rpi_test_env::remove_var(environment::ENV_VISUAL);
        rpi_test_env::set_var(environment::ENV_EDITOR, "emacs");
        assert_eq!(
            SettingsManager::in_memory(Settings::new(), SettingsManagerCreateOptions::default())
                .get_external_editor_command(),
            "emacs"
        );
    }

    // Port of "should fall back to platform defaults" (the win32/darwin/linux
    // branches collapse to a cfg!(windows) check in Rust).
    #[test]
    fn test_external_editor_platform_default() {
        let (_lock, _guard) = EnvGuard::set(&[
            (environment::ENV_VISUAL, None),
            (environment::ENV_EDITOR, None),
        ]);
        let expected = if cfg!(windows) { "notepad" } else { "nano" };
        assert_eq!(
            SettingsManager::in_memory(Settings::new(), SettingsManagerCreateOptions::default())
                .get_external_editor_command(),
            expected
        );
    }

    // =======================================================================
    // describe("outputPad")
    // =======================================================================

    // Port of "should default to 1 and persist binary values".
    #[test]
    fn test_output_pad_default_and_persist() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        assert_eq!(manager.get_output_pad(), 1);

        manager.set_output_pad(0);

        assert_eq!(manager.get_output_pad(), 0);
        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["outputPad"], json!(0));
    }

    // Port of "should treat unsupported outputPad values as default padding".
    #[test]
    fn test_output_pad_unsupported_value_defaults() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"outputPad": 2}));

        let manager = create(&dirs);

        assert_eq!(manager.get_output_pad(), 1);
    }

    // =======================================================================
    // describe("shellCommandPrefix")
    // =======================================================================

    // Port of "should load shellCommandPrefix from settings".
    #[test]
    fn test_shell_command_prefix_loaded() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"shellCommandPrefix": "shopt -s expand_aliases"}),
        );

        let manager = create(&dirs);

        assert_eq!(
            manager.get_shell_command_prefix().as_deref(),
            Some("shopt -s expand_aliases")
        );
    }

    // Port of "should return undefined when shellCommandPrefix is not set".
    #[test]
    fn test_shell_command_prefix_undefined() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        let manager = create(&dirs);

        assert_eq!(manager.get_shell_command_prefix(), None);
    }

    // Port of "should preserve shellCommandPrefix when saving unrelated settings".
    #[test]
    fn test_shell_command_prefix_preserved_on_unrelated_save() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"shellCommandPrefix": "shopt -s expand_aliases"}),
        );

        let mut manager = create(&dirs);
        manager.set_theme("light");

        let saved = read_json(&global_path(&dirs));
        assert_eq!(
            saved["shellCommandPrefix"],
            json!("shopt -s expand_aliases")
        );
        assert_eq!(saved["theme"], json!("light"));
    }

    // =======================================================================
    // describe("getSessionDir")
    // =======================================================================

    // Port of "should return undefined when not set".
    #[test]
    fn test_session_dir_undefined() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));
        let manager = create(&dirs);
        assert_eq!(manager.get_session_dir(), None);
    }

    // Port of "should return global sessionDir".
    #[test]
    fn test_session_dir_global() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"sessionDir": "/tmp/sessions"}));
        let manager = create(&dirs);
        assert_eq!(manager.get_session_dir().as_deref(), Some("/tmp/sessions"));
    }

    // Port of "should return project sessionDir, overriding global".
    #[test]
    fn test_session_dir_project_overrides() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"sessionDir": "/global/sessions"}),
        );
        write_json(&project_path(&dirs), json!({"sessionDir": "./sessions"}));
        let manager = create(&dirs);
        assert_eq!(manager.get_session_dir().as_deref(), Some("./sessions"));
    }

    // Port of "should expand ~ in sessionDir".
    #[test]
    fn test_session_dir_expands_tilde() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"sessionDir": "~/sessions"}));
        let manager = create(&dirs);
        if let Some(home) = std::env::var_os("HOME") {
            let expected = PathBuf::from(home).join("sessions");
            assert_eq!(
                manager.get_session_dir().as_deref(),
                Some(expected.to_string_lossy().as_ref())
            );
        }
    }

    // =======================================================================
    // describe("getShellPath")
    // =======================================================================

    // Port of "should return undefined when not set".
    #[test]
    fn test_shell_path_undefined() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));
        let manager = create(&dirs);
        assert_eq!(manager.get_shell_path(), None);
    }

    // Port of "should return an absolute shellPath unchanged".
    #[test]
    fn test_shell_path_absolute() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"shellPath": "/bin/zsh"}));
        let manager = create(&dirs);
        assert_eq!(manager.get_shell_path().as_deref(), Some("/bin/zsh"));
    }

    // Port of "should expand ~ in shellPath".
    #[test]
    fn test_shell_path_expands_tilde() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"shellPath": "~/.local/bin/agent-shell-sandbox"}),
        );
        let manager = create(&dirs);
        if let Some(home) = std::env::var_os("HOME") {
            let expected = PathBuf::from(home).join(".local/bin/agent-shell-sandbox");
            assert_eq!(
                manager.get_shell_path().as_deref(),
                Some(expected.to_string_lossy().as_ref())
            );
        }
    }

    // Port of "should expand a bare ~ in shellPath".
    #[test]
    fn test_shell_path_bare_tilde() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"shellPath": "~"}));
        let manager = create(&dirs);
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                manager.get_shell_path().as_deref(),
                Some(PathBuf::from(home).to_string_lossy().as_ref())
            );
        }
    }

    // =======================================================================
    // deepMergeSettings unit tests (settings-manager.ts:141-167, commit 97f0ccdd9)
    // =======================================================================

    #[test]
    fn test_deep_merge_top_level_union_and_scalar_replace() {
        let base = settings(json!({"theme": "dark", "defaultModel": "a"}));
        let overrides = settings(json!({"theme": "light", "defaultProvider": "p"}));
        let merged = deep_merge_settings(&base, &overrides);
        assert_eq!(
            merged.as_map(),
            &json!({"theme": "light", "defaultModel": "a", "defaultProvider": "p"})
                .as_object()
                .unwrap()
                .clone()
        );
    }

    #[test]
    fn test_deep_merge_nested_objects_one_level() {
        // Depth 1: override sub-keys win, base-only sub-keys survive.
        let base = settings(json!({"compaction": {"enabled": false, "reserveTokens": 100}}));
        let overrides = settings(json!({"compaction": {"reserveTokens": 200}}));
        let merged = deep_merge_settings(&base, &overrides);
        assert_eq!(
            merged.as_map()["compaction"],
            json!({"enabled": false, "reserveTokens": 200})
        );
    }

    #[test]
    fn test_deep_merge_depth_two_merges_recursively() {
        // Depth >= 2: retry.provider merges recursively (commit 97f0ccdd9),
        // so global-only sub-keys survive alongside the project override.
        let base = settings(
            json!({"retry": {"enabled": true, "provider": {"timeoutMs": 1000, "maxRetries": 2}}}),
        );
        let overrides = settings(json!({"retry": {"provider": {"maxRetries": 5}}}));
        let merged = deep_merge_settings(&base, &overrides);
        assert_eq!(
            merged.as_map()["retry"],
            json!({"enabled": true, "provider": {"timeoutMs": 1000, "maxRetries": 5}})
        );
    }

    #[test]
    fn test_deep_merge_7572_project_partial_global_full_recursive() {
        // #7572 golden: project-level settings carries only a partial slice
        // of a nested object (retry.provider.{maxRetries,baseURL}); the
        // global settings carries the rest of `retry` plus unrelated
        // top-level keys. The merge must recurse so the project override
        // wins its slice while the global remainder survives at every depth.
        let global = settings(json!({
            "theme": "dark",
            "defaultModel": "global-model",
            "retry": {
                "enabled": true,
                "provider": {
                    "timeoutMs": 1000,
                    "maxRetries": 2,
                    "baseURL": "https://global.example.com"
                }
            },
            "compaction": {"enabled": true, "reserveTokens": 100}
        }));
        let project = settings(json!({
            "retry": {"provider": {"maxRetries": 5, "baseURL": "https://project.example.com"}}
        }));
        let merged = deep_merge_settings(&global, &project);
        // Unrelated global-only keys survive untouched.
        assert_eq!(merged.as_map()["theme"], json!("dark"));
        assert_eq!(merged.as_map()["defaultModel"], json!("global-model"));
        assert_eq!(
            merged.as_map()["compaction"],
            json!({"enabled": true, "reserveTokens": 100})
        );
        // retry.enabled (global-only) survives; retry.provider merges:
        // timeoutMs (global-only) survives, maxRetries + baseURL (project) win.
        assert_eq!(
            merged.as_map()["retry"],
            json!({
                "enabled": true,
                "provider": {
                    "timeoutMs": 1000,
                    "maxRetries": 5,
                    "baseURL": "https://project.example.com"
                }
            })
        );
    }

    #[test]
    fn test_deep_merge_arrays_and_null_replace_wholesale() {
        let base = settings(json!({"extensions": ["/a.ts"], "theme": "dark"}));
        let overrides = settings(json!({"extensions": ["/b.ts"], "theme": null}));
        let merged = deep_merge_settings(&base, &overrides);
        assert_eq!(merged.as_map()["extensions"], json!(["/b.ts"]));
        assert_eq!(merged.as_map()["theme"], Value::Null);

        // An object override replaces a non-object base wholesale.
        let base = settings(json!({"compaction": "oops"}));
        let overrides = settings(json!({"compaction": {"enabled": false}}));
        let merged = deep_merge_settings(&base, &overrides);
        assert_eq!(merged.as_map()["compaction"], json!({"enabled": false}));
    }

    // =======================================================================
    // migrateSettings unit tests (settings-manager.ts:381-440)
    // =======================================================================

    #[test]
    fn test_migrate_queue_mode_to_steering_mode() {
        let mut map = json!({"queueMode": "all"}).as_object().unwrap().clone();
        migrate_settings(&mut map);
        assert_eq!(map["steeringMode"], json!("all"));
        assert!(!map.contains_key("queueMode"));

        // Existing steeringMode wins; queueMode is kept verbatim upstream
        // (the condition requires steeringMode absent).
        let mut map = json!({"queueMode": "all", "steeringMode": "one-at-a-time"})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["steeringMode"], json!("one-at-a-time"));
        assert_eq!(map["queueMode"], json!("all"));
    }

    /// `migrateSettings` showCacheMissNotices → notices.* (settings-manager
    /// ts:412-424 @ fb0fe823, Pi v1.6.1 BREAKING): a boolean legacy value seeds
    /// all four keys, keys already set under `notices` win, and the legacy
    /// key is always removed (also when it is not a boolean or absent).
    #[test]
    fn test_migrate_show_cache_miss_notices_to_notices() {
        let mut map = json!({"showCacheMissNotices": true})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(
            map["notices"],
            json!({
                "cacheMisses": true,
                "cacheWarming": true,
                "compactionCosts": true,
                "reasoningDrops": true,
            })
        );
        assert!(!map.contains_key("showCacheMissNotices"));

        // Keys already set under `notices` win over the legacy value.
        let mut map = json!({
            "showCacheMissNotices": true,
            "notices": {"cacheMisses": false, "reasoningDrops": false},
        })
        .as_object()
        .unwrap()
        .clone();
        migrate_settings(&mut map);
        assert_eq!(
            map["notices"],
            json!({
                "cacheMisses": false,
                "cacheWarming": true,
                "compactionCosts": true,
                "reasoningDrops": false,
            })
        );
        assert!(!map.contains_key("showCacheMissNotices"));

        // A non-boolean legacy value is dropped without seeding.
        let mut map = json!({"showCacheMissNotices": "yes", "notices": {"cacheMisses": true}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["notices"], json!({"cacheMisses": true}));
        assert!(!map.contains_key("showCacheMissNotices"));

        // Nothing to migrate: the legacy key is simply absent afterwards.
        let mut map = json!({"theme": "dark"}).as_object().unwrap().clone();
        migrate_settings(&mut map);
        assert!(!map.contains_key("notices"));
        assert!(!map.contains_key("showCacheMissNotices"));
    }

    #[test]
    fn test_migrate_websockets_bool_to_transport() {
        let mut map = json!({"websockets": true}).as_object().unwrap().clone();
        migrate_settings(&mut map);
        assert_eq!(map["transport"], json!("websocket"));
        assert!(!map.contains_key("websockets"));

        let mut map = json!({"websockets": false}).as_object().unwrap().clone();
        migrate_settings(&mut map);
        assert_eq!(map["transport"], json!("sse"));

        // Non-boolean websockets is left alone; existing transport wins.
        let mut map = json!({"websockets": "yes"}).as_object().unwrap().clone();
        migrate_settings(&mut map);
        assert_eq!(map["websockets"], json!("yes"));
        assert!(!map.contains_key("transport"));

        let mut map = json!({"websockets": true, "transport": "auto"})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["transport"], json!("auto"));
        assert_eq!(map["websockets"], json!(true));
    }

    #[test]
    fn test_migrate_legacy_skills_object() {
        // customDirectories promotes to the skills array;
        // enableSkillCommands lifts to the top level.
        let mut map =
            json!({"skills": {"enableSkillCommands": false, "customDirectories": ["/a", "/b"]}})
                .as_object()
                .unwrap()
                .clone();
        migrate_settings(&mut map);
        assert_eq!(map["skills"], json!(["/a", "/b"]));
        assert_eq!(map["enableSkillCommands"], json!(false));

        // Empty customDirectories deletes the skills key.
        let mut map = json!({"skills": {"customDirectories": []}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert!(!map.contains_key("skills"));

        // Missing customDirectories deletes the skills key.
        let mut map = json!({"skills": {"enableSkillCommands": true}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert!(!map.contains_key("skills"));
        assert_eq!(map["enableSkillCommands"], json!(true));

        // Top-level enableSkillCommands wins over the legacy nested one.
        let mut map =
            json!({"skills": {"enableSkillCommands": false}, "enableSkillCommands": true})
                .as_object()
                .unwrap()
                .clone();
        migrate_settings(&mut map);
        assert_eq!(map["enableSkillCommands"], json!(true));
    }

    #[test]
    fn test_migrate_retry_max_delay_ms() {
        // Moved into retry.provider.maxRetryDelayMs.
        let mut map = json!({"retry": {"maxDelayMs": 5000}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["retry"], json!({"provider": {"maxRetryDelayMs": 5000}}));

        // Existing provider keys survive; null maxRetryDelayMs is overwritten.
        let mut map = json!({"retry": {"maxDelayMs": 5000, "provider": {"timeoutMs": 100, "maxRetryDelayMs": null}}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(
            map["retry"],
            json!({"provider": {"timeoutMs": 100, "maxRetryDelayMs": 5000}})
        );

        // Existing provider.maxRetryDelayMs wins; maxDelayMs is still deleted
        // (the delete is unconditional upstream).
        let mut map = json!({"retry": {"maxDelayMs": 5000, "provider": {"maxRetryDelayMs": 9000}}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["retry"], json!({"provider": {"maxRetryDelayMs": 9000}}));

        // Non-number maxDelayMs is deleted without migration.
        let mut map = json!({"retry": {"maxDelayMs": "5000"}})
            .as_object()
            .unwrap()
            .clone();
        migrate_settings(&mut map);
        assert_eq!(map["retry"], json!({}));
    }

    // =======================================================================
    // Field-level write persistence (settings-manager.ts:578-607)
    // =======================================================================

    // =======================================================================
    // Terminal capability overrides (settings-manager.ts:1131-1141)
    // =======================================================================

    // =======================================================================
    // Env fallback chain: showHardwareCursor / clearOnShrink
    // (settings-manager.ts:1093-1099, 1305-1308; V14-18 FR-A R4 — the env
    // reads moved from pi-tui into the app layer, c505f4c19 / #8699, and the
    // rpi binary's observable behavior must not change)
    // =======================================================================

    /// `getShowHardwareCursor` — setting first, then `RPI_HARDWARE_CURSOR
    /// === "1"`, default false (settings-manager.ts:1305-1308).
    #[test]
    fn test_get_show_hardware_cursor_env_fallback_chain() {
        // Each phase re-locks ENV_LOCK, so earlier guards are dropped in
        // nested blocks.
        {
            let dirs = test_dirs();
            let (_lock, _env) = EnvGuard::set(&[("RPI_HARDWARE_CURSOR", Some("1"))]);
            let manager = create(&dirs);
            assert!(manager.get_show_hardware_cursor(), "env=1 with no setting");

            // The stored setting wins over the env.
            write_json(&global_path(&dirs), json!({"showHardwareCursor": false}));
            let manager = create(&dirs);
            assert!(!manager.get_show_hardware_cursor());
        }
        // Env unset / not "1" → default false.
        {
            let dirs = test_dirs();
            let (_lock, _env) = EnvGuard::set(&[("RPI_HARDWARE_CURSOR", None)]);
            let manager = create(&dirs);
            assert!(!manager.get_show_hardware_cursor());
        }
        {
            let dirs = test_dirs();
            let (_lock, _env) = EnvGuard::set(&[("RPI_HARDWARE_CURSOR", Some("true"))]);
            let manager = create(&dirs);
            assert!(!manager.get_show_hardware_cursor(), "===\"1\" is exact");
        }
    }

    /// `getClearOnShrink` — setting first, then `RPI_CLEAR_ON_SHRINK === "1"`,
    /// default false (settings-manager.ts:1093-1099).
    #[test]
    fn test_get_clear_on_shrink_env_fallback_chain() {
        {
            let dirs = test_dirs();
            let (_lock, _env) = EnvGuard::set(&[("RPI_CLEAR_ON_SHRINK", Some("1"))]);
            let manager = create(&dirs);
            assert!(manager.get_clear_on_shrink(), "env=1 with no setting");

            write_json(
                &global_path(&dirs),
                json!({"terminal": {"clearOnShrink": false}}),
            );
            let manager = create(&dirs);
            assert!(!manager.get_clear_on_shrink());
        }
        {
            let dirs = test_dirs();
            let (_lock, _env) = EnvGuard::set(&[("RPI_CLEAR_ON_SHRINK", None)]);
            let manager = create(&dirs);
            assert!(!manager.get_clear_on_shrink());
        }
    }

    /// FR-B R3 集成 seam（V14-18）：settings → `set_capability_overrides` →
    /// `get_capabilities` 的完整注入链（interactive-mode.ts:522, 1940 @
    /// 9841914 在 rpi 侧的两处调用即此 wiring）。`terminal.trueColor=false`
    /// 设置在能力面生效。
    #[test]
    fn test_terminal_capability_overrides_compose_with_tui_layer() {
        // Serialize with theme-loading tests that read the same overrides.
        let _capability_guard = crate::test_support::CAPABILITY_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"terminal": {"trueColor": false, "hyperlinks": true}}),
        );
        let manager = create(&dirs);
        let overrides = manager.get_terminal_capability_overrides();
        // Same wiring as `interactive_mode.rs` `with_terminal` /
        // `apply_runtime_settings`.
        rpi_tui::terminal_image::set_capability_overrides(overrides);
        let caps = rpi_tui::terminal_image::get_capabilities();
        assert!(
            !caps.true_color,
            "terminal.trueColor=false must take effect"
        );
        assert!(caps.hyperlinks);
        // Cleanup: restore defaults so later tests see no overrides.
        rpi_tui::terminal_image::set_capability_overrides(Default::default());
        rpi_tui::terminal_image::reset_capabilities_cache();
    }

    /// `getTerminalCapabilityOverrides` (settings-manager.ts:1131-1141 @
    /// 9841914, e86823096 / #8665): `terminal.images` maps
    /// `"kitty"`/`"iterm2"`/`false` and leaves `"auto"`/absent alone;
    /// boolean `trueColor`/`hyperlinks` override while `"auto"`/absent do
    /// not.
    #[test]
    fn test_get_terminal_capability_overrides_maps_settings() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "terminal": {
                    "images": "kitty",
                    "trueColor": false,
                    "hyperlinks": true
                }
            }),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_terminal_capability_overrides(),
            TerminalCapabilityOverrides {
                images: Some(Some(ImageProtocol::Kitty)),
                true_color: Some(false),
                hyperlinks: Some(true),
            }
        );

        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "terminal": {
                    "images": "iterm2",
                    "trueColor": "auto",
                    "hyperlinks": "auto"
                }
            }),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_terminal_capability_overrides(),
            TerminalCapabilityOverrides {
                images: Some(Some(ImageProtocol::ITerm2)),
                true_color: None,
                hyperlinks: None,
            }
        );

        // `images: false` disables; `"auto"` and absent produce no override.
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"terminal": {"images": false}}));
        let manager = create(&dirs);
        assert_eq!(
            manager.get_terminal_capability_overrides(),
            TerminalCapabilityOverrides {
                images: Some(None),
                true_color: None,
                hyperlinks: None,
            }
        );

        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"terminal": {"images": "auto"}}));
        let manager = create(&dirs);
        assert_eq!(
            manager.get_terminal_capability_overrides(),
            TerminalCapabilityOverrides::default()
        );
    }

    /// Nested objects write per modified sub-key: sub-keys added externally
    /// on disk survive a nested write (settings-manager.ts:591-599).
    #[test]
    fn test_nested_persistence_merges_per_modified_key() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"terminal": {"showImages": true}}),
        );

        let mut manager = create(&dirs);

        // External edit adds another terminal sub-key.
        let mut current = read_json(&global_path(&dirs));
        current["terminal"]["clearOnShrink"] = json!(true);
        write_json(&global_path(&dirs), current);

        // Session modifies only terminal.showImages.
        manager.set_show_images(false);

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["terminal"]["showImages"], json!(false));
        assert_eq!(saved["terminal"]["clearOnShrink"], json!(true));
    }

    /// A disk-side legacy key is migrated when read back during a write
    /// (settings-manager.ts:586).
    #[test]
    fn test_write_remigrates_disk_content() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"theme": "dark"}));

        let mut manager = create(&dirs);

        // External edit reintroduces a legacy key.
        write_json(
            &global_path(&dirs),
            json!({"theme": "dark", "queueMode": "all"}),
        );

        manager.set_quiet_startup(QuietStartup::True);

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["steeringMode"], json!("all"));
        assert!(!saved.as_object().unwrap().contains_key("queueMode"));
    }

    /// Default values never hit the disk: a fresh write contains only the
    /// key the session actually set (settings-manager.ts:578-607).
    #[test]
    fn test_defaults_are_not_persisted() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        manager.set_theme("light");

        let saved = read_json(&global_path(&dirs));
        let map = saved.as_object().unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(saved["theme"], json!("light"));
    }

    /// Serialized output is 2-space pretty JSON without a trailing newline
    /// (`JSON.stringify(obj, null, 2)`).
    #[test]
    fn test_serialization_format_two_space_no_trailing_newline() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        manager.set_theme("light");

        let raw = std::fs::read_to_string(global_path(&dirs)).unwrap();
        assert_eq!(raw, "{\n  \"theme\": \"light\"\n}");
    }

    /// `setEnableAnalytics` generates a trackingId (UUID v4 shape) on first
    /// opt-in only (settings-manager.ts:958-967).
    #[test]
    fn test_enable_analytics_generates_tracking_id_once() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        manager.set_enable_analytics(true);
        let first = manager.get_tracking_id().expect("trackingId generated");
        let uuid_shape = first.len() == 36 && first.chars().filter(|c| *c == '-').count() == 4;
        assert!(uuid_shape, "not a UUID: {first}");

        manager.set_enable_analytics(false);
        manager.set_enable_analytics(true);
        assert_eq!(manager.get_tracking_id().as_deref(), Some(first.as_str()));
    }

    /// `getNotices()` / `setNotice()` (settings-manager.ts:1454-1462 @
    /// fb0fe823): defaults are all `false`, `setNotice` writes only its own
    /// key, and a migrated legacy value shows through as four enabled
    /// notices.
    #[test]
    fn test_notices_defaults_set_single_key_and_migration() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        assert_eq!(manager.get_notices(), Notices::default());

        manager.set_notice(NoticeKey::CompactionCosts, true);
        assert_eq!(
            manager.get_notices(),
            Notices {
                cache_misses: false,
                cache_warming: false,
                compaction_costs: true,
                reasoning_drops: false,
            }
        );
        let saved = read_json(&global_path(&dirs));
        assert_eq!(
            saved["notices"],
            json!({"compactionCosts": true}),
            "only the written key is persisted"
        );

        manager.set_notice(NoticeKey::CompactionCosts, false);
        assert_eq!(saved["notices"]["cacheMisses"], Value::Null);
        assert_eq!(
            manager.get_notices(),
            Notices {
                compaction_costs: false,
                ..Notices::default()
            }
        );

        // Legacy file: migrated on load, legacy key gone after the next save.
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"showCacheMissNotices": true, "theme": "dark"}),
        );
        let mut manager = create(&dirs);
        assert_eq!(
            manager.get_notices(),
            Notices {
                cache_misses: true,
                cache_warming: true,
                compaction_costs: true,
                reasoning_drops: true,
            }
        );
        manager.set_theme("light");
        let saved = read_json(&global_path(&dirs));
        assert!(
            !saved
                .as_object()
                .unwrap()
                .contains_key("showCacheMissNotices")
        );
        assert_eq!(saved["notices"]["cacheMisses"], json!(true));
    }

    /// The rpi-specific endpoint URL settings (ADR-0002 §8): absent by
    /// default, read as raw camelCase strings when present (disable/off
    /// semantics live in [`crate::config::resolve_endpoint`]).
    #[test]
    fn test_endpoint_url_settings_read_raw_strings() {
        let dirs = test_dirs();
        let manager = create(&dirs);
        assert_eq!(manager.get_version_check_url(), None);
        assert_eq!(manager.get_model_catalog_url(), None);

        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({
                "versionCheckUrl": "https://mirror.test/latest",
                "modelCatalogUrl": "https://mirror.test",
            }),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_version_check_url().as_deref(),
            Some("https://mirror.test/latest")
        );
        assert_eq!(
            manager.get_model_catalog_url().as_deref(),
            Some("https://mirror.test")
        );
    }

    /// `getOrCreateDeviceId` (`02eed88fd`): first call generates a UUID and
    /// persists it to the **global** settings file; later calls return the
    /// same ID; project settings never supply it.
    #[test]
    fn test_get_or_create_device_id_generates_once_and_ignores_project() {
        let dirs = test_dirs();
        // A project settings file that tries to pin the ID is ignored.
        write_json(
            &project_path(&dirs),
            json!({"deviceId": "11111111-2222-3333-4444-555555555555"}),
        );
        let mut manager = create(&dirs);
        let first = manager.get_or_create_device_id();
        assert_ne!(first, "11111111-2222-3333-4444-555555555555");
        assert!(is_uuid_shape(&first));

        let second = manager.get_or_create_device_id();
        assert_eq!(first, second);

        // Persisted in the global file (and only there).
        assert_eq!(read_json(&global_path(&dirs))["deviceId"], json!(first));
        assert_eq!(
            read_json(&project_path(&dirs))["deviceId"],
            json!("11111111-2222-3333-4444-555555555555")
        );

        // A fresh manager re-reads the stored ID instead of generating one.
        let mut reopened = create(&dirs);
        assert_eq!(reopened.get_or_create_device_id(), first);

        // An empty stored value counts as missing (JS falsy).
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"deviceId": ""}));
        let mut manager = create(&dirs);
        let generated = manager.get_or_create_device_id();
        assert!(!generated.is_empty());
        assert!(is_uuid_shape(&generated));
    }

    /// UUIDv4 shape used by `deviceId` assertions.
    fn is_uuid_shape(value: &str) -> bool {
        let parts: Vec<&str> = value.split('-').collect();
        parts.len() == 5
            && [8, 4, 4, 4, 12]
                == [
                    parts[0].len(),
                    parts[1].len(),
                    parts[2].len(),
                    parts[3].len(),
                    parts[4].len(),
                ]
            && parts
                .iter()
                .flat_map(|part| part.chars())
                .all(|c| c.is_ascii_hexdigit())
    }

    /// `InMemorySettingsStorage` round-trips writes within a manager
    /// (settings-manager.ts:257-272, 343-348).
    #[test]
    fn test_in_memory_storage_round_trip() {
        let mut manager = SettingsManager::in_memory(
            settings(json!({"theme": "dark"})),
            SettingsManagerCreateOptions::default(),
        );
        assert_eq!(manager.get_theme().as_deref(), Some("dark"));

        manager.set_theme("light");
        assert_eq!(manager.get_theme().as_deref(), Some("light"));

        manager.reload();
        assert_eq!(manager.get_theme().as_deref(), Some("light"));
    }

    /// Getter defaults on an empty settings file (docs/settings.md).
    #[test]
    fn test_getter_defaults() {
        let dirs = test_dirs();
        let manager = create(&dirs);

        assert_eq!(manager.get_steering_mode(), QueueMode::OneAtATime);
        assert_eq!(manager.get_follow_up_mode(), QueueMode::OneAtATime);
        assert_eq!(manager.get_transport(), Transport::Auto);
        assert!(manager.get_compaction_enabled());
        assert_eq!(manager.get_compaction_reserve_tokens(None), 16384);
        assert_eq!(manager.get_compaction_keep_recent_tokens(None), 20000);
        assert_eq!(
            manager.get_branch_summary_settings(),
            BranchSummaryConfig {
                reserve_tokens: 16384,
                skip_prompt: false,
            }
        );
        assert_eq!(
            manager.get_retry_settings(),
            RetryConfig {
                enabled: true,
                max_retries: 3,
                base_delay_ms: 2000,
                max_agent_delay_ms: 60_000,
            }
        );
        assert_eq!(
            manager.get_provider_retry_settings(),
            ProviderRetryConfig {
                timeout_ms: None,
                max_retries: None,
                max_retry_delay_ms: 60000,
            }
        );
        assert!(!manager.get_hide_thinking_block());
        assert_eq!(manager.get_notices(), Notices::default());
        assert_eq!(manager.get_quiet_startup(), QuietStartup::False);
        assert_eq!(
            manager.get_default_project_trust(),
            DefaultProjectTrust::Ask
        );
        assert!(!manager.get_collapse_changelog());
        assert!(!manager.get_enable_analytics());
        assert_eq!(manager.get_tracking_id(), None);
        assert!(manager.get_enable_skill_commands());
        assert!(manager.get_show_images());
        assert_eq!(manager.get_image_width_cells(), 60);
        assert!(!manager.get_show_terminal_progress());
        assert!(manager.get_image_auto_resize());
        assert!(!manager.get_block_images());
        assert_eq!(manager.get_double_escape_action(), DoubleEscapeAction::Tree);
        assert_eq!(manager.get_tree_filter_mode(), TreeFilterMode::Default);
        assert_eq!(manager.get_editor_padding_x(), 0);
        assert_eq!(manager.get_output_pad(), 1);
        assert_eq!(manager.get_autocomplete_max_visible(), 5);
        assert_eq!(manager.get_code_block_indent(), "  ");
        assert_eq!(
            manager.get_mermaid_rendering_mode(),
            MermaidRenderingMode::Streaming
        );
        assert_eq!(manager.get_websocket_connect_timeout_ms().unwrap(), None);
    }

    // =======================================================================
    // Per-model compaction token budgets (#8133, 46bde88a1 —
    // settings-manager-compaction.test.ts)
    // =======================================================================

    fn model_ref<'a>(provider: &'a str, id: &'a str) -> super::CompactionModelRef<'a> {
        super::CompactionModelRef { provider, id }
    }

    const MODEL_KEY: &str = "provider/family/model";

    /// "uses defaults without compaction settings" — both with and
    /// without a model reference.
    #[test]
    fn test_compaction_model_overrides_default_without_settings() {
        let dirs = test_dirs();
        let manager = create(&dirs);
        let expected = CompactionConfig {
            enabled: true,
            reserve_tokens: 16384,
            keep_recent_tokens: 20000,
        };
        assert_eq!(manager.get_compaction_settings(None), expected);
        assert_eq!(
            manager.get_compaction_settings(Some(model_ref("provider", "family/model"))),
            expected
        );
    }

    /// "resolves each field independently and keeps individual getters
    /// consistent" — the override wins for its field only; a later
    /// project-tier override replaces that field per deep-merge while the
    /// global override keeps the other.
    #[test]
    fn test_compaction_model_overrides_resolve_each_field_independently() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {
                "reserveTokens": 8192,
                "keepRecentTokens": 10000,
                "modelOverrides": {MODEL_KEY: {"reserveTokens": 400000}},
            }}),
        );
        let manager = create(&dirs);
        let model = model_ref("provider", "family/model");
        assert_eq!(
            manager.get_compaction_settings(Some(model)),
            CompactionConfig {
                enabled: true,
                reserve_tokens: 400000,
                keep_recent_tokens: 10000
            }
        );
        assert_eq!(manager.get_compaction_reserve_tokens(Some(model)), 400000);
        assert_eq!(
            manager.get_compaction_keep_recent_tokens(Some(model)),
            10000
        );
        // No model reference: the ordinary settings apply.
        assert_eq!(
            manager.get_compaction_settings(None),
            CompactionConfig {
                enabled: true,
                reserve_tokens: 8192,
                keep_recent_tokens: 10000
            }
        );

        // Project-tier entry replaces `keepRecentTokens` only; the global
        // override's `reserveTokens` survives the per-field deep merge
        // ("merges project model overrides per field").
        write_json(
            &project_path(&dirs),
            json!({"compaction": {"modelOverrides": {MODEL_KEY: {"keepRecentTokens": 2000}}}}),
        );
        let manager = create(&dirs);
        assert_eq!(manager.get_compaction_keep_recent_tokens(Some(model)), 2000);
        assert_eq!(manager.get_compaction_reserve_tokens(Some(model)), 400000);
    }

    /// "falls back to built-in defaults for missing fields" — an override
    /// object with one field leaves the other at the built-in default.
    #[test]
    fn test_compaction_model_overrides_fall_back_for_missing_fields() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {"modelOverrides": {MODEL_KEY: {"keepRecentTokens": 1024}}}}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_compaction_settings(Some(model_ref("provider", "family/model"))),
            CompactionConfig {
                enabled: true,
                reserve_tokens: 16384,
                keep_recent_tokens: 1024
            }
        );
    }

    /// "matches exact provider/model IDs, including IDs containing
    /// slashes" — near-miss keys (`provider/*`, bare model id, other
    /// provider/id, case change) never match.
    #[test]
    fn test_compaction_model_overrides_match_exact_model_ids() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {"modelOverrides": {
                MODEL_KEY: {"reserveTokens": 400000},
                "provider/*": {"reserveTokens": 1},
                "family/model": {"reserveTokens": 2},
            }}}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_compaction_reserve_tokens(Some(model_ref("provider", "family/model"))),
            400000
        );
        let defaults = CompactionConfig {
            enabled: true,
            reserve_tokens: 16384,
            keep_recent_tokens: 20000,
        };
        for (provider, id) in [
            ("other", "family/model"),
            ("provider", "other"),
            ("provider", "family/Model"),
        ] {
            assert_eq!(
                manager.get_compaction_settings(Some(model_ref(provider, id))),
                defaults,
                "{provider}/{id} must not match"
            );
        }
    }

    /// "keeps enabled global and preserves overrides when saving the
    /// toggle" — `enabled` inside an override entry is ignored, and
    /// `setCompactionEnabled` writes only `compaction.enabled` (the
    /// `modelOverrides` object rides along untouched).
    #[test]
    fn test_compaction_model_overrides_enabled_stays_global() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {"modelOverrides": {
                MODEL_KEY: {"enabled": false, "reserveTokens": 400000},
            }}}),
        );
        let mut manager = create(&dirs);
        let model = model_ref("provider", "family/model");
        assert!(manager.get_compaction_settings(Some(model)).enabled);
        manager.set_compaction_enabled(false);
        manager.reload();
        assert_eq!(
            manager.get_compaction_settings(Some(model)),
            CompactionConfig {
                enabled: false,
                reserve_tokens: 400000,
                keep_recent_tokens: 20000
            }
        );
    }

    /// "accepts zero in ordinary settings and model overrides".
    #[test]
    fn test_compaction_model_overrides_accept_zero() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {"reserveTokens": 0, "keepRecentTokens": 0}}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_compaction_settings(Some(model_ref("provider", "family/model"))),
            CompactionConfig {
                enabled: true,
                reserve_tokens: 0,
                keep_recent_tokens: 0
            }
        );
        write_json(
            &project_path(&dirs),
            json!({"compaction": {
                "reserveTokens": 1000,
                "keepRecentTokens": 1000,
                "modelOverrides": {MODEL_KEY: {"reserveTokens": 0, "keepRecentTokens": 0}},
            }}),
        );
        let manager = create(&dirs);
        assert_eq!(
            manager.get_compaction_settings(Some(model_ref("provider", "family/model"))),
            CompactionConfig {
                enabled: true,
                reserve_tokens: 0,
                keep_recent_tokens: 0
            }
        );
    }

    /// Invalid token values and malformed entries fail the shared typed
    /// document validation, leaving the scope empty and the error recorded.
    #[test]
    fn test_compaction_model_overrides_invalid_values_fall_back() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"compaction": {
                "reserveTokens": 8192,
                "modelOverrides": {MODEL_KEY: {
                    "reserveTokens": "400000",
                    "keepRecentTokens": -5,
                }},
            }}),
        );
        let manager = create(&dirs);
        let model = model_ref("provider", "family/model");
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(manager.get_compaction_reserve_tokens(Some(model)), 16384);
        assert_eq!(
            manager.get_compaction_keep_recent_tokens(Some(model)),
            20000
        );

        write_json(
            &global_path(&dirs),
            json!({"compaction": {
                "reserveTokens": 8192,
                "modelOverrides": {MODEL_KEY: 42},
            }}),
        );
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(manager.get_compaction_reserve_tokens(Some(model)), 16384);

        write_json(
            &global_path(&dirs),
            json!({"compaction": {
                "reserveTokens": "oops",
                "modelOverrides": {MODEL_KEY: {"reserveTokens": 4096}},
            }}),
        );
        let manager = create(&dirs);
        assert!(manager.global_settings_load_error.is_some());
        assert_eq!(manager.get_compaction_reserve_tokens(Some(model)), 16384);
        assert_eq!(manager.get_compaction_reserve_tokens(None), 16384);
    }

    // =======================================================================
    // Mermaid rendering mode (settings-manager.ts:1263-1273)
    // =======================================================================

    fn mermaid_manager(value: Value) -> SettingsManager {
        SettingsManager::in_memory(settings(value), SettingsManagerCreateOptions::default())
    }

    /// The three on-disk values parse to their modes; anything else
    /// (missing, `null`, unknown strings) resolves to `"streaming"`
    /// (settings-manager.ts:1264-1265).
    #[test]
    fn test_mermaid_rendering_mode_parses_three_states() {
        assert_eq!(
            mermaid_manager(json!({"markdown": {"mermaid": "off"}})).get_mermaid_rendering_mode(),
            MermaidRenderingMode::Off
        );
        assert_eq!(
            mermaid_manager(json!({"markdown": {"mermaid": "final"}})).get_mermaid_rendering_mode(),
            MermaidRenderingMode::Final
        );
        assert_eq!(
            mermaid_manager(json!({"markdown": {"mermaid": "streaming"}}))
                .get_mermaid_rendering_mode(),
            MermaidRenderingMode::Streaming
        );
    }

    /// Non-`"off"`/`"final"` values fall back to `"streaming"`.
    #[test]
    fn test_mermaid_rendering_mode_falls_back_to_streaming() {
        for value in [
            json!({}),
            json!({"markdown": {}}),
            json!({"markdown": {"mermaid": "bogus"}}),
            json!({"markdown": {"mermaid": null}}),
            json!({"markdown": {"mermaid": 5}}),
        ] {
            assert_eq!(
                mermaid_manager(value).get_mermaid_rendering_mode(),
                MermaidRenderingMode::Streaming
            );
        }
    }

    /// Set then get round-trips, persists to the `markdown.mermaid` nested
    /// key, and merges with other `markdown` sub-keys on disk
    /// (settings-manager.ts:591-599, 1268-1273).
    #[test]
    fn test_set_mermaid_rendering_mode_writes_nested_key() {
        let dirs = test_dirs();
        write_json(
            &global_path(&dirs),
            json!({"markdown": {"codeBlockIndent": "    "}}),
        );

        let mut manager = create(&dirs);
        manager.set_mermaid_rendering_mode(MermaidRenderingMode::Final);

        assert_eq!(
            manager.get_mermaid_rendering_mode(),
            MermaidRenderingMode::Final
        );

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["markdown"]["mermaid"], json!("final"));
        // The sibling sub-key survives the nested write.
        assert_eq!(saved["markdown"]["codeBlockIndent"], json!("    "));

        // The in-memory view was refreshed too (the setter's save reloads).
        manager.set_mermaid_rendering_mode(MermaidRenderingMode::Off);
        assert_eq!(
            manager.get_mermaid_rendering_mode(),
            MermaidRenderingMode::Off
        );
        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["markdown"]["mermaid"], json!("off"));
    }

    // =======================================================================
    // TUI mode + fullscreen settings
    // (settings-manager.ts:1130-1159 @ 5446cd754 @ 4181f66,
    //  test/settings-manager.test.ts:400-450)
    // =======================================================================

    // Port of "defaults to fullscreen and persists regular mode"
    // (settings-manager.test.ts @ 88ff80b98).
    #[test]
    fn test_tui_mode_defaults_to_fullscreen_and_persists_regular() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        assert_eq!(manager.get_tui_mode(), TuiMode::Fullscreen);

        manager.set_tui_mode(TuiMode::Regular);

        assert_eq!(manager.get_tui_mode(), TuiMode::Regular);
        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["tuiMode"], json!("regular"));
    }

    // Port of "falls back to fullscreen for unsupported values".
    #[test]
    fn test_tui_mode_falls_back_to_fullscreen_for_unsupported_values() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"tuiMode": "other"}));

        let manager = create(&dirs);

        assert_eq!(manager.get_tui_mode(), TuiMode::Fullscreen);
    }

    // Port of "does not recognize the old uiMode setting".
    #[test]
    fn test_tui_mode_does_not_recognize_old_ui_mode_setting() {
        let dirs = test_dirs();
        write_json(&global_path(&dirs), json!({"uiMode": "regular"}));

        let manager = create(&dirs);

        assert_eq!(manager.get_tui_mode(), TuiMode::Fullscreen);
    }

    // Port of "persists fullscreen wheel scroll lines" (#9758, f1927c2d5).
    #[test]
    fn test_fullscreen_wheel_scroll_lines_validates_and_persists() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        assert_eq!(
            manager.get_fullscreen_wheel_scroll_lines(),
            WheelScrollLines::Auto
        );

        manager.set_fullscreen_wheel_scroll_lines(WheelScrollLines::lines(3));
        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["fullscreenWheelScrollLines"], json!(3));

        for (value, expected) in [
            (json!(7.9), WheelScrollLines::lines(7)),
            (json!(1), WheelScrollLines::lines(1)),
            (json!(0), WheelScrollLines::lines(1)),
            (json!(100), WheelScrollLines::lines(100)),
            (json!(101), WheelScrollLines::lines(100)),
            (json!(1000), WheelScrollLines::lines(100)),
            (json!("fast"), WheelScrollLines::Auto),
            (json!(null), WheelScrollLines::Auto),
        ] {
            let invalid = value == "fast";
            write_json(
                &global_path(&dirs),
                json!({"fullscreenWheelScrollLines": value}),
            );
            let manager = create(&dirs);
            assert_eq!(manager.get_fullscreen_wheel_scroll_lines(), expected);
            assert_eq!(manager.global_settings_load_error.is_some(), invalid);
        }
    }

    // Port of "validates and persists fullscreen settings".
    #[test]
    fn test_fullscreen_settings_validate_and_persist() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);

        // Defaults
        assert_eq!(
            manager.get_fullscreen_exit_output(),
            FullscreenExitOutput::Transcript
        );
        assert_eq!(manager.get_fullscreen_scrollbar(), ScrollbarMode::Auto);
        assert!(manager.get_fullscreen_copy_on_select());

        manager.set_fullscreen_exit_output(FullscreenExitOutput::ResumeHint);
        manager.set_fullscreen_scrollbar(ScrollbarMode::Hidden);
        manager.set_fullscreen_copy_on_select(false);

        let saved = read_json(&global_path(&dirs));
        assert_eq!(saved["fullscreenExitOutput"], json!("resume-hint"));
        assert_eq!(saved["fullscreenScrollbar"], json!("hidden"));
        assert_eq!(saved["fullscreenCopyOnSelect"], json!(false));

        // Invalid values fall back to defaults
        write_json(
            &global_path(&dirs),
            json!({"fullscreenExitOutput": "nothing", "fullscreenScrollbar": "sometimes", "fullscreenCopyOnSelect": "yes"}),
        );
        let reloaded = create(&dirs);
        assert_eq!(
            reloaded.get_fullscreen_exit_output(),
            FullscreenExitOutput::Transcript
        );
        assert_eq!(reloaded.get_fullscreen_scrollbar(), ScrollbarMode::Auto);
        assert!(reloaded.get_fullscreen_copy_on_select());
    }

    // V14-12 FR-G: BOM normalization (#8337) + error paths
    // (`1e1a6e27b`/`913bcf339`, #7829).

    #[test]
    fn bom_prefixed_settings_load_like_clean_files() {
        let dirs = test_dirs();
        let clean = r#"{"defaultModel": "m1"}"#;
        std::fs::write(global_path(&dirs), format!("\u{FEFF}{clean}")).unwrap();
        let mut manager = create(&dirs);
        assert_eq!(manager.get_default_model().as_deref(), Some("m1"));
        assert!(manager.drain_errors().is_empty(), "BOM is not an error");
    }

    #[test]
    fn settings_errors_carry_the_source_path() {
        let dirs = test_dirs();
        std::fs::write(global_path(&dirs), "{invalid json").unwrap();
        let mut manager = create(&dirs);
        let errors = manager.drain_errors();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].scope, SettingsScope::Global);
        assert_eq!(
            errors[0].path.as_deref(),
            Some(global_path(&dirs).to_str().expect("utf8 path"))
        );
    }
    #[test]
    fn session_share_destination_defaults_and_round_trips() {
        let dirs = test_dirs();
        let mut manager = create(&dirs);
        assert_eq!(
            manager.get_session_share_destination(),
            SessionShareDestination::Auto
        );
        manager.set_session_share_destination(SessionShareDestination::Gist);
        assert_eq!(
            manager.get_session_share_destination(),
            SessionShareDestination::Gist
        );
        manager.set_session_share_destination(SessionShareDestination::Radius);
        assert_eq!(
            manager.get_session_share_destination(),
            SessionShareDestination::Radius
        );
        // Invalid values fall back to auto (settings are not schema-validated
        // at runtime, like upstream).
        manager
            .settings
            .set("sessionShareDestination", json!("gist-invalid"));
        assert_eq!(
            manager.get_session_share_destination(),
            SessionShareDestination::Auto
        );
    }
}
