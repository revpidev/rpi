//! Durable code mode: a tool that runs a host-provided deterministic sandbox
//! whose nested tool calls survive a restart (port of
//! `packages/durable/src/codemode/codemode.ts` @ `fb0fe823`,
//! v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! The sandbox is the host's: rpi supplies the durable half. A run stores its
//! start data in `pi.codemode.run` before the sandbox starts, the host's start
//! reply, and its outcome when it settles. Each nested tool result is recorded
//! in `pi.codemode.journal`, keyed by the call key, before the script receives
//! it; a rerun hands the stored results back instead of executing the call
//! again. The tool is replay-safe, so the task runtime reruns it after a crash.
//!
//! The script's `store()`/`load()` values live in `pi.codemode.store`, a
//! conversation-scoped rewindable document initialized as of a fork. The
//! sandbox's discovery globals (`searchTools()`, `ALL_TOOLS`, ...) answer from
//! the run's start data, so a replay sees what the first run saw. The `models.*`
//! catalog globals read [`rpi_ai::models::Models`]; the paid classifier and
//! image calls are hidden internal tools.

pub mod describe;
pub mod models;
pub mod output;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use rpi_ai::types::{Tool, ToolResultContent};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::chord::context::Context;
use crate::chord::json::{JsonObject, JsonValue};
use crate::documents::{DocDefinition, DocScope, DocToken, define_doc};
use crate::harness::define::{define_extension, section};
use crate::harness::types::{
    Agent, DiagnosticSeverity, Extension, NestedCallOptions, NestedToolExecutionResult,
    PromptRender, ToolCaller, ToolCommitFn, ToolDiagnostic, ToolExecute, ToolExecuteError,
    ToolExecutionApi, ToolExecutionResult, ToolRegistration, ToolReplay, read_state, write_state,
};
use crate::ids::{ConversationId, TaskId};
use crate::session::{DocOwner, Transaction};
use crate::tools::tool_error;
use crate::types::{DocumentFork, DocumentHistory};

pub use describe::{
    CodemodeCatalog, CodemodeDeclaration, CodemodeGlobalInfo, CodemodeNamespaceInfo,
    CodemodeToolInfo, DEFAULT_CODEMODE_INLINE_BUDGET, DEFAULT_SEARCH_LIMIT, ToolNamespace,
    codemode_description, codemode_section, declaration_of, declared_namespaces, discovery_catalog,
    sample_of, schema_to_type, to_codemode_identifier,
};
pub use models::{
    CATALOG_GLOBALS, CLASSIFY_TOOL, CODEMODE_INTERNAL_PREFIX, GENERATE_IMAGES_TOOL,
    MAX_CONCURRENT_MODEL_CALLS, MODEL_CALLS, MODELS_DESCRIPTION, catalog_call, create_model_tools,
    model_call_arguments, model_tool_for,
};
pub use output::{
    CodemodeCallStatus, CodemodeNestedCall, CodemodeToolDetails, DEFAULT_MAX_OUTPUT_TOKENS,
    EnvOutputFile, FormattedOutput, OutputFileWriter, OutputLimits, format_outcome,
    format_with_limits,
};

/// Version of the stored script contract; a different version refuses replay.
pub const CODEMODE_MODULE_VERSION: u64 = 3;
/// Name of the tool.
pub const CODEMODE_TOOL_NAME: &str = "codemode";
/// The code mode tool's own output bounds (upstream `OUTPUT_LIMITS`): the
/// formatter keeps the result inside them, so the Harness must not cut the
/// formatted head and tail again.
const CODEMODE_OUTPUT_LIMITS: crate::harness::types::OutputLimits =
    crate::harness::types::OutputLimits {
        max_bytes: Some(4 * 1024 * 1024),
        max_lines: Some(100_000),
        retain: None,
    };
/// Globals for finding tools, answered from the live discovery catalog.
pub use rpi_codemode::discovery::DISCOVERY_GLOBALS;

const MAX_TRUNCATION_EXAMPLES: usize = 5;
const MAX_TRUNCATION_MESSAGE_CHARS: usize = 2048;

fn default_max_output_tokens() -> u64 {
    DEFAULT_MAX_OUTPUT_TOKENS
}

fn default_store() -> JsonValue {
    Value::Object(JsonObject::new())
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Start data of one script run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeStart {
    /// Module version that produced it.
    #[serde(default = "default_module_version")]
    pub version: u64,
    /// The script source, without the options line.
    #[serde(default)]
    pub code: String,
    /// The Harness clock when the run started.
    #[serde(default)]
    pub started_at: f64,
    /// The sandbox's deterministic seed.
    #[serde(default)]
    pub seed: u64,
    /// The sandbox's fingerprint at start.
    #[serde(default)]
    pub fingerprint: String,
    /// `started_at + timeout_ms` when the script set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<f64>,
    /// `max_output_tokens` of the script's options line, or the default.
    #[serde(default = "default_max_output_tokens")]
    pub max_output_tokens: u64,
    /// The conversation's `store()` document at start.
    #[serde(default = "default_store")]
    pub store: JsonValue,
    /// Tools the script can call.
    #[serde(default)]
    pub tools: Vec<CodemodeToolInfo>,
    /// Namespaces whose tools may still arrive (`ToolNamespace.pending`): the
    /// script calls their tools by name.
    #[serde(default)]
    pub pending_namespaces: Vec<String>,
    /// Globals the sandbox exposes.
    #[serde(default)]
    pub globals: Vec<CodemodeGlobalInfo>,
}

fn default_module_version() -> u64 {
    CODEMODE_MODULE_VERSION
}

impl Default for CodemodeStart {
    fn default() -> Self {
        Self {
            version: CODEMODE_MODULE_VERSION,
            code: String::new(),
            started_at: 0.0,
            seed: 0,
            fingerprint: String::new(),
            deadline: None,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            store: default_store(),
            tools: Vec::new(),
            pending_namespaces: Vec::new(),
            globals: Vec::new(),
        }
    }
}

/// One text item a script emitted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeTextItem {
    /// Text.
    pub text: String,
    /// A `console.log(...)` line rather than the script's output.
    #[serde(default, skip_serializing_if = "is_false")]
    pub console: bool,
}

/// One image a script emitted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeImage {
    /// Base64-encoded image data.
    pub data: String,
    /// MIME type, such as `image/png`.
    pub mime_type: String,
}

/// Result of one sandbox run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeOutcome {
    /// Text the model receives; used when `text_items` is empty.
    #[serde(default)]
    pub output: String,
    /// Structured text items, in emission order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub text_items: Vec<CodemodeTextItem>,
    /// Images the script emitted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<CodemodeImage>,
    /// Value programs receive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<JsonValue>,
    /// Whether the script ended as an error.
    #[serde(default)]
    pub is_error: bool,
    /// Diagnostics.
    #[serde(default)]
    pub diagnostics: Vec<ToolDiagnostic>,
}

impl CodemodeOutcome {
    /// A successful run with `output`.
    pub fn output(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            ..Default::default()
        }
    }

    /// An error run with one error diagnostic.
    pub fn error(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            output: String::new(),
            structured_output: None,
            is_error: true,
            diagnostics: vec![ToolDiagnostic {
                severity: DiagnosticSeverity::Error,
                message,
                code: Some("codemode".to_string()),
            }],
            ..Default::default()
        }
    }

    /// Add text items.
    pub fn with_text_items(mut self, text_items: Vec<CodemodeTextItem>) -> Self {
        self.text_items = text_items;
        self
    }

    /// Add images.
    pub fn with_images(mut self, images: Vec<CodemodeImage>) -> Self {
        self.images = images;
        self
    }

    /// A simple tool result without formatting, used when nothing ran.
    pub fn into_result(self) -> ToolExecutionResult {
        let mut output = Vec::new();
        if !self.output.is_empty() {
            output.push(ToolResultContent::Text(rpi_ai::types::TextContent {
                text: self.output.clone(),
                text_signature: None,
            }));
        }
        for item in &self.text_items {
            output.push(ToolResultContent::Text(rpi_ai::types::TextContent {
                text: item.text.clone(),
                text_signature: None,
            }));
        }
        if output.is_empty() && self.is_error {
            let message = self
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if !message.is_empty() {
                output.push(ToolResultContent::Text(rpi_ai::types::TextContent {
                    text: message,
                    text_signature: None,
                }));
            }
        }
        for image in &self.images {
            output.push(ToolResultContent::Image(rpi_ai::types::ImageContent {
                data: image.data.clone(),
                mime_type: image.mime_type.clone(),
            }));
        }
        ToolExecutionResult {
            output: (!output.is_empty()).then_some(output),
            structured_output: None,
            is_error: Some(self.is_error),
            diagnostics: Some(self.diagnostics),
            ..Default::default()
        }
    }
}

/// A global's journaled call and outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeGlobalOutcome {
    /// Global name.
    pub name: String,
    /// Arguments as the script gave them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<JsonValue>,
    /// The resolved value.
    pub outcome: JsonValue,
}

/// One journaled nested call result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeJournalEntry {
    /// Call key within this script run.
    pub key: String,
    /// Tool or global name.
    pub name: String,
    /// Deterministic fingerprint of the arguments, so a replay can detect a
    /// different call under the same key without storing its content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_fingerprint: Option<String>,
    /// The VM clock while it processed this result.
    #[serde(default)]
    pub at: f64,
    /// Calls the VM had issued after processing this result; absent until
    /// acknowledged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_after: Option<u64>,
    /// A global's call and outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global: Option<CodemodeGlobalOutcome>,
    /// A tool's nested result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<NestedToolExecutionResult>,
}

impl Default for CodemodeJournalEntry {
    fn default() -> Self {
        Self {
            key: String::new(),
            name: String::new(),
            args_fingerprint: None,
            at: 0.0,
            issued_after: None,
            global: None,
            result: None,
        }
    }
}

/// Why a journal could not accept an entry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodemodeJournalError {
    /// The same key names another tool, global, or arguments.
    #[error("call {key} was {expected}, but is now {actual}")]
    Divergence {
        /// Call key.
        key: String,
        /// What the journal recorded.
        expected: String,
        /// What the replay made.
        actual: String,
    },
}

/// The replay journal of one code mode call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeJournal {
    /// Number of calls issued before the first result was delivered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_issued: Option<u64>,
    /// Delivered results in delivery order.
    #[serde(default)]
    pub entries: Vec<CodemodeJournalEntry>,
}

/// Deterministic, order-independent JSON text.
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_default(),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            let entries: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_json(&object[key])
                    )
                })
                .collect();
            format!("{{{}}}", entries.join(","))
        }
    }
}

/// Fingerprint of a call's arguments; the journal never stores their content.
pub fn args_fingerprint(args: &JsonObject) -> String {
    let canonical = canonical_json(&Value::Object(args.clone()));
    let digest = Sha256::digest(canonical.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl CodemodeJournal {
    /// The entry for `key`, if any.
    pub fn entry(&self, key: &str) -> Option<&CodemodeJournalEntry> {
        self.entries.iter().find(|entry| entry.key == key)
    }

    /// The stored tool result for `key`, if the call already ran it.
    pub fn get(&self, key: &str) -> Option<&NestedToolExecutionResult> {
        self.entry(key).and_then(|entry| entry.result.as_ref())
    }

    /// The stored global outcome for `key`.
    pub fn get_global(&self, key: &str) -> Option<&CodemodeGlobalOutcome> {
        self.entry(key).and_then(|entry| entry.global.as_ref())
    }

    /// Reject a call whose key names another tool, global, or arguments.
    pub fn validate(
        &self,
        key: &str,
        name: &str,
        args: &JsonObject,
    ) -> Result<(), CodemodeJournalError> {
        let Some(entry) = self.entry(key) else {
            return Ok(());
        };
        let fingerprint = args_fingerprint(args);
        let actual = format!("{name}({})", canonical_json(&Value::Object(args.clone())));
        if entry.name != name || entry.args_fingerprint.as_ref() != Some(&fingerprint) {
            return Err(CodemodeJournalError::Divergence {
                key: key.to_string(),
                expected: entry.name.clone(),
                actual,
            });
        }
        Ok(())
    }

    /// Record one tool result; an existing key keeps its first result. A
    /// different tool or arguments under the same key diverges.
    pub fn record(
        &mut self,
        key: &str,
        name: &str,
        args: &JsonObject,
        at: f64,
        result: NestedToolExecutionResult,
    ) -> Result<(), CodemodeJournalError> {
        self.validate(key, name, args)?;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            if entry.result.is_none() && entry.global.is_none() {
                entry.result = Some(result);
                entry.at = at;
            }
            return Ok(());
        }
        self.entries.push(CodemodeJournalEntry {
            key: key.to_string(),
            name: name.to_string(),
            args_fingerprint: Some(args_fingerprint(args)),
            at,
            issued_after: None,
            global: None,
            result: Some(result),
        });
        Ok(())
    }

    /// Record one global outcome.
    pub fn record_global(
        &mut self,
        key: &str,
        name: &str,
        args: &Value,
        at: f64,
        outcome: JsonValue,
    ) -> Result<(), CodemodeJournalError> {
        let args_object = args.as_object().cloned().unwrap_or_default();
        self.validate(key, name, &args_object)?;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            if entry.result.is_none() && entry.global.is_none() {
                entry.global = Some(CodemodeGlobalOutcome {
                    name: name.to_string(),
                    args: Some(args.clone()),
                    outcome,
                });
                entry.at = at;
            }
            return Ok(());
        }
        self.entries.push(CodemodeJournalEntry {
            key: key.to_string(),
            name: name.to_string(),
            args_fingerprint: Some(args_fingerprint(&args_object)),
            at,
            issued_after: None,
            global: Some(CodemodeGlobalOutcome {
                name: name.to_string(),
                args: Some(args.clone()),
                outcome,
            }),
            result: None,
        });
        Ok(())
    }

    /// Record the authoritative issued-call count of `key`, replacing a
    /// fallback recorded before the sandbox reported idle.
    pub fn record_issued_after(&mut self, key: &str, issued: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.issued_after = Some(issued);
        }
    }
}

/// State of one code mode call, retired with its task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeRunState {
    /// Written once before the sandbox starts; a rerun starts from exactly this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<CodemodeStart>,
    /// Reply of the host's `start()` hook; reused on replay. A stored JSON
    /// `null` is a present reply, not an absent one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    pub start_reply: Option<JsonValue>,
    /// Written once when the call decides its outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolExecutionResult>,
}

/// What scripts keep with `store()` and read with `load()`, per conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeStoreState {
    /// Stored values.
    #[serde(default)]
    pub values: JsonObject,
}

fn empty_object(_seed: Option<&JsonValue>) -> JsonObject {
    JsonObject::new()
}

/// Deserialize any present JSON value, including `null`, as `Some`. The field's
/// `default` handles an absent field; this keeps a persisted `null` reply
/// distinguishable from "no reply yet".
fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<JsonValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(JsonValue::deserialize(deserializer)?))
}

fn store_initial(_seed: Option<&JsonValue>) -> JsonObject {
    let mut object = JsonObject::new();
    object.insert("values".to_string(), Value::Object(JsonObject::new()));
    object
}

/// The task-scoped run document (`pi.codemode.run`).
pub static CODEMODE_RUN_DOC: LazyLock<DocToken> = LazyLock::new(|| {
    define_doc(DocDefinition {
        kind: "pi.codemode.run".to_string(),
        version: 1,
        scope: DocScope::Task,
        history: None,
        fork: None,
        family: false,
        initial: Arc::new(empty_object),
        migrate: None,
        checkpoint_when: Arc::new(|_value, _ops, _revision| false),
    })
});

/// The task-scoped journal (`pi.codemode.journal`).
pub static CODEMODE_JOURNAL_DOC: LazyLock<DocToken> = LazyLock::new(|| {
    define_doc(DocDefinition {
        kind: "pi.codemode.journal".to_string(),
        version: 1,
        scope: DocScope::Task,
        history: None,
        fork: None,
        family: false,
        initial: Arc::new(empty_object),
        migrate: None,
        checkpoint_when: Arc::new(|_value, _ops, _revision| false),
    })
});

/// The conversation's `store()` document (`pi.codemode.store`).
pub static CODEMODE_STORE_DOC: LazyLock<DocToken> = LazyLock::new(|| {
    define_doc(DocDefinition {
        kind: "pi.codemode.store".to_string(),
        version: 1,
        scope: DocScope::Conversation,
        history: Some(DocumentHistory::Rewindable),
        fork: Some(DocumentFork::AsOf),
        family: false,
        initial: Arc::new(store_initial),
        migrate: None,
        checkpoint_when: Arc::new(|_value, _ops, revision| revision >= 64),
    })
});

/// What the sandbox may use: nested tool calls, the clock, the store, and the
/// discovery and model globals.
#[async_trait]
pub trait CodemodeHost: Send + Sync {
    /// Run `name` as a nested call keyed by `key`; a replay returns the stored
    /// result without executing it again.
    async fn call_tool(
        &self,
        name: &str,
        args: JsonObject,
        key: &str,
    ) -> Result<NestedToolExecutionResult, String>;

    /// The Harness clock.
    fn now(&self) -> Result<f64, String>;

    /// The sandbox has processed result `seq` and is idle after issuing
    /// `issued` calls. `seq` `0` means that the first batch of calls has been
    /// issued and the VM waits before any result is delivered; do not report
    /// `idle(0, 0)` at script start when the first batch is issued afterwards.
    /// Every call future in that batch must have been driven at least once
    /// before reporting idle, so `issued` matches the host's count. The sandbox
    /// reports idle at every point where it has drained the delivered results;
    /// replay validates and persists the acknowledged count here, then
    /// releases calls not present in the journal.
    async fn idle(&self, seq: u64, issued: u64) -> Result<(), String>;

    /// The host's reply to the script start; persisted with the start data and
    /// reused on replay. The default replies `null`.
    async fn start(&self, _start: &CodemodeStart) -> Result<JsonValue, String> {
        Ok(JsonValue::Null)
    }

    /// The start reply this attempt runs with.
    fn start_reply(&self) -> JsonValue {
        JsonValue::Null
    }

    /// The conversation's stored values at start, plus writes of this attempt.
    fn store(&self) -> JsonObject {
        JsonObject::new()
    }

    /// Read one stored value.
    async fn load(&self, _key: &str) -> Result<Option<JsonValue>, String> {
        Ok(None)
    }

    /// Write one stored value.
    async fn set(&self, _key: &str, _value: JsonValue) -> Result<(), String> {
        Err("the host has no code mode store".to_string())
    }

    /// Delete one stored value (`store(key, undefined)` in the script).
    async fn delete(&self, _key: &str) -> Result<(), String> {
        Err("the host has no code mode store".to_string())
    }

    /// `searchTools()`: BM25 over the callable tools.
    async fn search_tools(
        &self,
        _query: &str,
        _limit: usize,
        _namespace: Option<&str>,
    ) -> Result<Vec<JsonValue>, String> {
        Ok(Vec::new())
    }

    /// `describeTool()`.
    async fn describe_tool(&self, _name: &str) -> Result<Option<JsonValue>, String> {
        Ok(None)
    }

    /// `describeNamespace()`.
    async fn describe_namespace(&self, _name: &str) -> Result<Option<JsonValue>, String> {
        Ok(None)
    }

    /// `ALL_TOOLS`.
    async fn all_tools(&self) -> Result<Vec<JsonValue>, String> {
        Ok(Vec::new())
    }

    /// Run a global such as `models.getModelsOfType`; journaled by `key`.
    async fn call_global(
        &self,
        _key: &str,
        name: &str,
        _args: &JsonValue,
    ) -> Result<JsonValue, String> {
        Err(format!("Unknown global {name}"))
    }

    /// Tool calls this attempt made, for the result's details.
    fn calls(&self) -> Vec<CodemodeNestedCall> {
        Vec::new()
    }
}

/// A deterministic sandbox: given the same start data, clock, and journaled
/// results in order, it makes the same calls with the same arguments.
#[async_trait]
pub trait CodemodeSandbox: Send + Sync {
    /// Identifies everything that turns stored results into script behavior; a
    /// changed fingerprint refuses replay.
    fn fingerprint(&self) -> String;
    /// Run the script from `start`. Call [`CodemodeHost::idle`] whenever the VM
    /// has processed everything delivered and waits again; replay requires that
    /// signal to validate counts and admit new calls.
    async fn run(
        &self,
        start: CodemodeStart,
        host: &dyn CodemodeHost,
        context: &Context,
    ) -> Result<CodemodeOutcome, String>;
}

/// A global a host exposes beyond the built-in discovery and model globals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodemodeGlobalSpec {
    /// Global name.
    pub name: String,
    /// Whether the sandbox exposes it as a spread namespace object.
    #[serde(default, skip_serializing_if = "is_false")]
    pub spread: bool,
}

/// Options of [`create_codemode_tool`] and [`create_codemode_extension`].
pub struct CodemodeToolOptions {
    /// The host's deterministic sandbox.
    pub sandbox: Arc<dyn CodemodeSandbox>,
    /// Estimated tokens the tool declarations in the section may use.
    pub inline_budget: usize,
    /// Give scripts `models.*`.
    pub models: bool,
    /// Host functions scripts call as globals.
    pub globals: Vec<CodemodeGlobalSpec>,
}

struct MissingSandbox;

#[async_trait]
impl CodemodeSandbox for MissingSandbox {
    fn fingerprint(&self) -> String {
        "missing".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        _host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        Err("no code mode sandbox configured".to_string())
    }
}

impl Default for CodemodeToolOptions {
    fn default() -> Self {
        Self {
            sandbox: Arc::new(MissingSandbox),
            inline_budget: DEFAULT_CODEMODE_INLINE_BUDGET,
            models: true,
            globals: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct CodemodeSourceOptions {
    max_output_tokens: Option<u64>,
    timeout_ms: Option<f64>,
}

/// Parse the optional `// @options: {...}` first line.
fn parse_source(source: &str) -> (String, CodemodeSourceOptions) {
    let Some((first, rest)) = source.split_once('\n') else {
        return (source.to_string(), CodemodeSourceOptions::default());
    };
    let Some(raw) = first.trim_start().strip_prefix("// @options:") else {
        return (source.to_string(), CodemodeSourceOptions::default());
    };
    let Ok(value) = serde_json::from_str::<Value>(raw.trim()) else {
        return (source.to_string(), CodemodeSourceOptions::default());
    };
    let options = CodemodeSourceOptions {
        max_output_tokens: value.get("max_output_tokens").and_then(Value::as_u64),
        timeout_ms: value.get("timeout_ms").and_then(Value::as_f64),
    };
    (rest.to_string(), options)
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": { "type": "string", "description": "JavaScript to run in the sandbox." }
        },
        "required": ["code"]
    })
}

fn is_internal(name: &str) -> bool {
    name.starts_with(CODEMODE_INTERNAL_PREFIX)
}

/// Images in an image-generation result's `structuredOutput` (upstream
/// `countImages`).
fn count_generated_images(value: Option<&JsonValue>) -> usize {
    value
        .and_then(|value| value.get("output"))
        .and_then(JsonValue::as_array)
        .map(|output| {
            output
                .iter()
                .filter(|item| item.get("type").and_then(JsonValue::as_str) == Some("image"))
                .count()
        })
        .unwrap_or(0)
}

fn agent_tools(agent: &Agent) -> Vec<ToolRegistration> {
    agent.callable.clone()
}

fn globals_of(options_models: bool, globals: &[CodemodeGlobalSpec]) -> Vec<CodemodeGlobalInfo> {
    let mut built: Vec<CodemodeGlobalInfo> = DISCOVERY_GLOBALS
        .iter()
        .map(|name| CodemodeGlobalInfo {
            name: (*name).to_string(),
            spread: true,
        })
        .collect();
    if options_models {
        for name in CATALOG_GLOBALS {
            built.push(CodemodeGlobalInfo {
                name: name.to_string(),
                spread: true,
            });
        }
        for (name, _) in MODEL_CALLS {
            built.push(CodemodeGlobalInfo {
                name: name.to_string(),
                spread: true,
            });
        }
    }
    for global in globals {
        built.push(CodemodeGlobalInfo {
            name: global.name.clone(),
            spread: global.spread,
        });
    }
    built
}

// The start snapshot is assembled from independent run inputs; a builder would
// only add indirection.
#[allow(clippy::too_many_arguments)]
fn start_for(
    code: String,
    now: f64,
    seed: u64,
    fingerprint: String,
    options: &CodemodeSourceOptions,
    store: JsonObject,
    tools: Vec<CodemodeToolInfo>,
    pending_namespaces: Vec<String>,
    globals: Vec<CodemodeGlobalInfo>,
) -> CodemodeStart {
    CodemodeStart {
        version: CODEMODE_MODULE_VERSION,
        code,
        started_at: now,
        seed,
        fingerprint,
        deadline: options
            .timeout_ms
            .filter(|timeout| timeout.is_finite() && *timeout > 0.0)
            .map(|timeout| now + timeout),
        max_output_tokens: options
            .max_output_tokens
            .filter(|tokens| *tokens > 0)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
        store: Value::Object(store),
        tools,
        pending_namespaces,
        globals,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodemodeLookup {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    done: Option<ToolExecutionResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start: Option<CodemodeStart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_reply: Option<JsonValue>,
    #[serde(default)]
    journal: CodemodeJournal,
    #[serde(default)]
    rerun: bool,
}

struct CodemodeTool {
    sandbox: Arc<dyn CodemodeSandbox>,
    models: bool,
    globals: Vec<CodemodeGlobalSpec>,
}

#[derive(Default)]
struct ReplayState {
    issued: u64,
    next: usize,
    delivered: BTreeSet<String>,
    pending: BTreeSet<String>,
    released: bool,
    divergence: Option<String>,
}

struct PendingCall<'a> {
    host: &'a DurableHost<'a>,
    key: &'a str,
}

impl Drop for PendingCall<'_> {
    fn drop(&mut self) {
        if let Ok(mut replay) = self.host.replay.lock() {
            replay.pending.remove(self.key);
            self.host.replay_changed.notify_waiters();
        }
    }
}

/// Store values one attempt set or deleted (`store(key, undefined)`).
#[derive(Debug, Default)]
struct StoreChanges {
    set: BTreeMap<String, JsonValue>,
    delete: BTreeSet<String>,
}

/// Host backed by one tool invocation, the run's journal, and the store.
struct DurableHost<'a> {
    api: &'a dyn ToolExecutionApi,
    journal: Mutex<CodemodeJournal>,
    journal_commit: tokio::sync::Mutex<()>,
    replay: Mutex<ReplayState>,
    replay_changed: tokio::sync::Notify,
    replay_len: usize,
    rerun: bool,
    store: Mutex<JsonObject>,
    store_changes: Mutex<StoreChanges>,
    task_id: TaskId,
    context: Context,
    start_reply: Mutex<JsonValue>,
    rows: Mutex<Vec<(String, CodemodeNestedCall)>>,
    declared_tools: BTreeSet<String>,
    pending_namespaces: Vec<String>,
    truncations: Mutex<Vec<(u64, String)>>,
    truncated_calls: AtomicUsize,
    stopped: AtomicBool,
    generated_images: AtomicUsize,
}

impl<'a> DurableHost<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        api: &'a dyn ToolExecutionApi,
        task_id: TaskId,
        context: &Context,
        journal: CodemodeJournal,
        store: JsonObject,
        start: &CodemodeStart,
        start_reply: Option<JsonValue>,
        rerun: bool,
    ) -> Self {
        let replay_len = journal.entries.len();
        Self {
            api,
            journal: Mutex::new(journal),
            journal_commit: tokio::sync::Mutex::new(()),
            replay: Mutex::new(ReplayState {
                released: !rerun,
                ..Default::default()
            }),
            replay_changed: tokio::sync::Notify::new(),
            replay_len,
            rerun,
            store: Mutex::new(store),
            store_changes: Mutex::new(StoreChanges::default()),
            task_id,
            context: context.clone(),
            start_reply: Mutex::new(start_reply.unwrap_or(JsonValue::Null)),
            rows: Mutex::new(Vec::new()),
            declared_tools: start.tools.iter().map(|tool| tool.name.clone()).collect(),
            pending_namespaces: start.pending_namespaces.clone(),
            truncations: Mutex::new(Vec::new()),
            truncated_calls: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            generated_images: AtomicUsize::new(0),
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// Keep the tool's own truncation and spill notices off the script value
    /// and on the outer result.
    fn note_truncation(&self, call_id: u64, name: &str, diagnostics: &[ToolDiagnostic]) {
        let Some(truncated) = diagnostics
            .iter()
            .find(|note| note.code.as_deref() == Some("truncated"))
        else {
            return;
        };
        self.truncated_calls.fetch_add(1, Ordering::SeqCst);
        let mut truncations = match self.truncations.lock() {
            Ok(truncations) => truncations,
            Err(_) => return,
        };
        if truncations.len() == MAX_TRUNCATION_EXAMPLES {
            let Some(last) = truncations.last() else {
                return;
            };
            if call_id > last.0 {
                return;
            }
            truncations.pop();
        }
        let spill = diagnostics
            .iter()
            .find(|note| note.code.as_deref() == Some("full_output"));
        let mut message = cut(
            &format!(
                "tools.{}: {}",
                to_codemode_identifier(name),
                truncated.message
            ),
            MAX_TRUNCATION_MESSAGE_CHARS,
        );
        if let Some(spill) = spill {
            message.push('\n');
            message.push_str(&cut(&spill.message, MAX_TRUNCATION_MESSAGE_CHARS));
        }
        truncations.push((call_id, message));
        truncations.sort_by_key(|(id, _)| *id);
    }

    fn truncation_diagnostics(&self) -> Vec<ToolDiagnostic> {
        let truncations = self
            .truncations
            .lock()
            .map(|truncations| truncations.clone())
            .unwrap_or_default();
        let mut diagnostics: Vec<ToolDiagnostic> = truncations
            .into_iter()
            .map(|(_, message)| ToolDiagnostic {
                severity: DiagnosticSeverity::Warn,
                code: Some("nested_output_truncated".to_string()),
                message,
            })
            .collect();
        let omitted = self
            .truncated_calls
            .load(Ordering::SeqCst)
            .saturating_sub(diagnostics.len());
        if omitted > 0 {
            diagnostics.push(ToolDiagnostic {
                severity: DiagnosticSeverity::Warn,
                code: Some("nested_output_truncated".to_string()),
                message: format!("Additional nested calls with truncated output: {omitted}."),
            });
        }
        diagnostics
    }

    /// Images `models.generateImages()` returned in this run, shown or not.
    fn generated_images(&self) -> usize {
        self.generated_images.load(Ordering::SeqCst)
    }

    /// Count an image-generation result, also when it is replayed from the
    /// journal (upstream `callTool`).
    fn observe_generated_images(&self, name: &str, result: &NestedToolExecutionResult) {
        if name == GENERATE_IMAGES_TOOL {
            self.generated_images.fetch_add(
                count_generated_images(result.structured_output.as_ref()),
                Ordering::SeqCst,
            );
        }
    }

    fn set_start_reply(&self, reply: JsonValue) {
        if let Ok(mut stored) = self.start_reply.lock() {
            *stored = reply;
        }
    }

    fn take_store_changes(&self) -> StoreChanges {
        self.store_changes
            .lock()
            .map(|mut changes| std::mem::take(&mut *changes))
            .unwrap_or_default()
    }

    fn replay_divergence(&self, message: String) -> String {
        if let Ok(mut replay) = self.replay.lock()
            && replay.divergence.is_none()
        {
            replay.divergence = Some(message.clone());
        }
        self.replay_changed.notify_waiters();
        message
    }

    fn advance_call(&self, key: &str, counted: &mut bool) -> Result<bool, String> {
        let journal = self
            .journal
            .lock()
            .map_err(|_| "codemode journal lock poisoned".to_string())?
            .clone();
        let entries = &journal.entries;
        let mut replay = self
            .replay
            .lock()
            .map_err(|_| "codemode replay lock poisoned".to_string())?;
        if let Some(message) = &replay.divergence {
            return Err(message.clone());
        }
        if !*counted {
            replay.issued += 1;
            *counted = true;
        }
        if replay.delivered.contains(key) {
            return Ok(true);
        }
        if let Some(index) = entries.iter().position(|entry| entry.key == key) {
            if replay.next != index {
                return Ok(false);
            }
            replay.next += 1;
            replay.delivered.insert(key.to_string());
            drop(replay);
            self.replay_changed.notify_waiters();
            return Ok(true);
        }
        if replay.next != self.replay_len || !replay.released {
            return Ok(false);
        }
        Ok(true)
    }

    async fn wait_for_call(&self, key: &str) -> Result<(), String> {
        let _pending = PendingCall { host: self, key };
        let mut counted = false;
        loop {
            let changed = self.replay_changed.notified();
            tokio::pin!(changed);
            // Register before checking: `notify_waiters` does not store a
            // permit, so a notification between creating the future and its
            // first poll would otherwise be lost.
            changed.as_mut().enable();
            if self.advance_call(key, &mut counted)? {
                return Ok(());
            }
            self.replay
                .lock()
                .map_err(|_| "codemode replay lock poisoned".to_string())?
                .pending
                .insert(key.to_string());
            if let Some(signal) = self.context.abort_signal() {
                tokio::select! {
                    _ = &mut changed => {},
                    _ = signal.cancelled() => {
                        return Err("The code mode replay was aborted".to_string());
                    }
                }
            } else {
                changed.await;
            }
        }
    }

    fn mark_delivered(&self, key: &str) {
        if let Ok(mut replay) = self.replay.lock() {
            replay.delivered.insert(key.to_string());
        }
    }

    // Journal counts (`first_issued`/`issued_after`) are written only from the
    // sandbox's `idle()` report, as upstream does: the host's own count is a
    // lower bound that a crash can leave behind a boundary the sandbox never
    // reported, and persisting it would fake a divergence on replay.

    async fn idle(&self, seq: u64, issued: u64) -> Result<(), String> {
        let seq = usize::try_from(seq)
            .map_err(|_| "The code mode idle sequence is too large".to_string())?;
        let prepared = (|| {
            let journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?
                .clone();
            let replay = self
                .replay
                .lock()
                .map_err(|_| "codemode replay lock poisoned".to_string())?;
            if let Some(message) = &replay.divergence {
                return Err(message.clone());
            }
            if self.rerun && seq < replay.next {
                return Ok((false, false));
            }
            if self.rerun && seq != replay.next && seq <= self.replay_len {
                return Err(
                    "The script took a different path when resumed after a restart: the sandbox reported idle at an unexpected result"
                        .to_string(),
                );
            }
            // A recorded boundary is compared before any ordering shortcut: a
            // late or repeated report with a different count is divergent
            // (upstream `onIdle` compares first).
            if self.rerun && seq <= self.replay_len {
                let recorded = if seq == 0 {
                    journal.first_issued
                } else {
                    journal.entries[seq - 1].issued_after
                };
                if recorded.is_some_and(|expected| expected != issued) {
                    let message = if seq == 0 {
                        format!(
                            "The script took a different path when resumed after a restart: its first run issued {} calls, but it has now issued {issued}",
                            recorded.unwrap_or(0)
                        )
                    } else {
                        format!(
                            "The script took a different path when resumed after a restart: after call {} it had issued {} calls, but it has now issued {issued}",
                            journal.entries[seq - 1].key,
                            recorded.unwrap_or(0)
                        )
                    };
                    return Err(message);
                }
            }
            if self.rerun && seq < replay.next {
                return Ok((false, false));
            }
            if self.rerun && seq != replay.next && seq <= self.replay_len {
                return Err(
                    "The script took a different path when resumed after a restart: the sandbox reported idle at an unexpected result"
                        .to_string(),
                );
            }
            if self.rerun
                && seq <= self.replay_len
                && let Some(next) = journal.entries.get(replay.next)
                && replay.next < self.replay_len
                && !replay.pending.contains(&next.key)
            {
                return Err(format!(
                    "The script took a different path when resumed after a restart: it waits without making call {}, which it made before",
                    next.key
                ));
            }
            let acknowledge = if seq == 0 {
                if self.rerun {
                    journal.first_issued.is_none()
                } else {
                    journal.first_issued != Some(issued)
                }
            } else if self.rerun {
                journal
                    .entries
                    .get(seq - 1)
                    .is_some_and(|entry| entry.issued_after.is_none())
            } else {
                journal
                    .entries
                    .get(seq - 1)
                    .is_some_and(|entry| entry.issued_after != Some(issued))
            };
            let release = self.rerun && replay.next == self.replay_len && seq == self.replay_len;
            Ok((acknowledge, release))
        })();
        let (acknowledge, release) = match prepared {
            Ok(prepared) => prepared,
            Err(message) => return Err(self.replay_divergence(message)),
        };
        // The sandbox's report is authoritative for its own issue count; the
        // host's count only gates what it has delivered.
        if let Ok(mut replay) = self.replay.lock()
            && issued > replay.issued
        {
            replay.issued = issued;
        }
        if acknowledge {
            self.record_journal(|journal| {
                if seq == 0 {
                    journal.first_issued = Some(issued);
                } else if let Some(key) =
                    journal.entries.get(seq - 1).map(|entry| entry.key.clone())
                {
                    journal.record_issued_after(&key, issued);
                }
                Ok::<(), String>(())
            })
            .await?;
        }
        if release && let Ok(mut replay) = self.replay.lock() {
            replay.released = true;
        }
        self.replay_changed.notify_waiters();
        Ok(())
    }

    async fn finish_replay(&self) -> Result<(), String> {
        let (issued, complete, released, divergence) = self
            .replay
            .lock()
            .map(|replay| {
                (
                    replay.issued,
                    replay.next == self.replay_len,
                    replay.released,
                    replay.divergence.clone(),
                )
            })
            .unwrap_or((0, false, false, None));
        if let Some(message) = divergence {
            return Err(message);
        }
        if !complete {
            return Err(
                "The script took a different path when resumed after a restart: it ended before consuming the journal"
                    .to_string(),
            );
        }
        if self.rerun && !released && issued > self.replay_len as u64 {
            // New calls were issued after the journal ended but the sandbox
            // never reported the idle boundary that releases them.
            return Err(
                "The code mode sandbox ended without releasing its new calls after the replay"
                    .to_string(),
            );
        }
        self.record_journal(|journal| {
            if self.rerun {
                if journal
                    .first_issued
                    .is_some_and(|expected| expected > issued)
                {
                    return Err(format!(
                        "The script took a different path when resumed after a restart: its first run issued {} calls, but it has now issued {issued}",
                        journal.first_issued.unwrap_or(0)
                    ));
                }
                if let Some(entry) = journal
                    .entries
                    .iter()
                    .find(|entry| entry.issued_after.is_some_and(|expected| expected > issued))
                {
                    return Err(format!(
                        "The script took a different path when resumed after a restart: after call {} it had issued {} calls, but it has now issued {issued}",
                        entry.key,
                        entry.issued_after.unwrap_or(0)
                    ));
                }
            }
            Ok::<(), String>(())
        })
        .await
    }

    fn begin_row(&self, key: &str, name: &str, args: &JsonObject) -> u64 {
        let mut rows = match self.rows.lock() {
            Ok(rows) => rows,
            Err(_) => return 1,
        };
        if let Some(id) = rows
            .iter()
            .find(|(stored, _)| stored == key)
            .map(|(_, row)| row.id)
        {
            return id;
        }
        let id = rows.len() as u64 + 1;
        let args = serde_json::to_string(args).unwrap_or_default();
        let row = CodemodeNestedCall {
            id,
            name: name
                .strip_prefix(CODEMODE_INTERNAL_PREFIX)
                .unwrap_or(name)
                .to_string(),
            args: cut(&args, 200),
            status: CodemodeCallStatus::Running,
            duration_ms: None,
            error: None,
        };
        rows.push((key.to_string(), row));
        id
    }

    fn finish_row(&self, key: &str, result: &NestedToolExecutionResult) {
        if let Ok(mut rows) = self.rows.lock()
            && let Some((_, row)) = rows.iter_mut().find(|(stored, _)| stored == key)
        {
            row.status = if result.is_error {
                CodemodeCallStatus::Error
            } else {
                CodemodeCallStatus::Ok
            };
            row.duration_ms = result.duration_ms;
            if result.is_error {
                let error = result
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| {
                        matches!(
                            diagnostic.severity,
                            crate::harness::types::DiagnosticSeverity::Error
                        )
                    })
                    .map(|diagnostic| diagnostic.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !error.is_empty() {
                    row.error = Some(cut(&error, 500));
                }
            }
        }
    }

    async fn persist_journal(&self, state: &CodemodeJournal) -> Result<(), String> {
        let state = state.clone();
        let task_id = self.task_id;
        let commit: ToolCommitFn = Arc::new(move |tx: &mut Transaction| {
            let state = state.clone();
            Box::pin(async move {
                let doc = tx
                    .doc(&CODEMODE_JOURNAL_DOC, DocOwner::Task(task_id), None)
                    .await?;
                write_state(&doc, &state)?;
                Ok(JsonValue::Null)
            })
        });
        self.api
            .commit(commit, &self.context)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    async fn record_journal<F, E>(&self, record: F) -> Result<(), String>
    where
        F: FnOnce(&mut CodemodeJournal) -> Result<(), E>,
        E: std::fmt::Display,
    {
        let _guard = self.journal_commit.lock().await;
        let state = {
            let mut journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?;
            record(&mut journal).map_err(|error| error.to_string())?;
            journal.clone()
        };
        self.persist_journal(&state).await
    }

    fn divergence(key: &str, name: &str, entry: &CodemodeJournalEntry) -> String {
        format!(
            "The script took a different path when resumed after a restart: call {key} was {}, but is now {name}",
            entry.name
        )
    }

    async fn discover(&self, name: &str, args: &Value) -> Result<JsonValue, String> {
        let list = args.as_array().cloned().unwrap_or_default();
        let agent = self
            .api
            .agent(&self.context)
            .await
            .map_err(|error| error.to_string())?;
        rpi_codemode::discovery::discover(&discovery_catalog(&agent), name, &list)
    }
}

#[async_trait]
impl CodemodeHost for DurableHost<'_> {
    async fn call_tool(
        &self,
        name: &str,
        args: JsonObject,
        key: &str,
    ) -> Result<NestedToolExecutionResult, String> {
        let fingerprint = args_fingerprint(&args);
        let divergence = {
            let journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?;
            journal
                .entry(key)
                .filter(|entry| {
                    entry.name != name
                        || entry.args_fingerprint.as_ref() != Some(&fingerprint)
                        || entry.global.is_some()
                })
                .map(|entry| Self::divergence(key, name, entry))
        };
        if let Some(message) = divergence {
            return Err(self.replay_divergence(message));
        }
        self.wait_for_call(key).await?;
        let call_id = self.begin_row(key, name, &args);
        let stored = {
            let journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?;
            journal.entry(key).map(|entry| entry.result.clone())
        };
        if let Some(stored) = stored {
            let Some(stored) = stored else {
                return Err(self.replay_divergence(format!(
                    "The code mode journal has no delivered result for call {key}"
                )));
            };
            self.finish_row(key, &stored);
            self.observe_generated_images(name, &stored);
            if !self.stopped.load(Ordering::SeqCst)
                && stored.structured != Some(true)
                && !stored.diagnostics.is_empty()
            {
                self.note_truncation(call_id, name, &stored.diagnostics);
            }
            self.context.telemetry().add_event(
                "pi.durable.replay",
                json!({ "tool.name": name })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            return Ok(stored);
        }
        // A tool the script started without is a pending namespace's, which
        // may still arrive.
        let namespace = if self.declared_tools.contains(name) {
            None
        } else {
            rpi_codemode::pending_namespace_of(name, &self.pending_namespaces).map(str::to_string)
        };
        let result = self
            .api
            .execute_tool(
                name,
                args.clone(),
                &self.context,
                NestedCallOptions {
                    key: Some(key.to_string()),
                    progress: None,
                    namespace,
                },
            )
            .await
            .map_err(|error| self.replay_divergence(error.to_string()))?;
        self.finish_row(key, &result);
        self.observe_generated_images(name, &result);
        if !self.stopped.load(Ordering::SeqCst)
            && result.structured != Some(true)
            && !result.diagnostics.is_empty()
        {
            self.note_truncation(call_id, name, &result.diagnostics);
        }
        let at = self.now()?;
        let stored = result.clone();
        self.record_journal(|journal| journal.record(key, name, &args, at, stored))
            .await?;
        self.mark_delivered(key);
        Ok(result)
    }

    fn now(&self) -> Result<f64, String> {
        self.api.now().map_err(|error| error.to_string())
    }

    async fn idle(&self, seq: u64, issued: u64) -> Result<(), String> {
        DurableHost::idle(self, seq, issued).await
    }

    fn start_reply(&self) -> JsonValue {
        self.start_reply
            .lock()
            .map(|reply| reply.clone())
            .unwrap_or(JsonValue::Null)
    }

    fn store(&self) -> JsonObject {
        self.store
            .lock()
            .map(|store| store.clone())
            .unwrap_or_default()
    }

    async fn load(&self, key: &str) -> Result<Option<JsonValue>, String> {
        self.store
            .lock()
            .map(|store| store.get(key).cloned())
            .map_err(|_| "codemode store lock poisoned".to_string())
    }

    async fn set(&self, key: &str, value: JsonValue) -> Result<(), String> {
        {
            let mut store = self
                .store
                .lock()
                .map_err(|_| "codemode store lock poisoned".to_string())?;
            store.insert(key.to_string(), value.clone());
        }
        let mut changes = self
            .store_changes
            .lock()
            .map_err(|_| "codemode store lock poisoned".to_string())?;
        changes.delete.remove(key);
        changes.set.insert(key.to_string(), value);
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), String> {
        {
            let mut store = self
                .store
                .lock()
                .map_err(|_| "codemode store lock poisoned".to_string())?;
            store.remove(key);
        }
        let mut changes = self
            .store_changes
            .lock()
            .map_err(|_| "codemode store lock poisoned".to_string())?;
        changes.set.remove(key);
        changes.delete.insert(key.to_string());
        Ok(())
    }

    async fn search_tools(
        &self,
        query: &str,
        limit: usize,
        namespace: Option<&str>,
    ) -> Result<Vec<JsonValue>, String> {
        let mut options = serde_json::Map::new();
        options.insert("limit".to_string(), json!(limit));
        if let Some(namespace) = namespace {
            options.insert("namespace".to_string(), json!(namespace));
        }
        let value = self
            .discover("searchTools", &json!([query, Value::Object(options)]))
            .await?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    async fn describe_tool(&self, name: &str) -> Result<Option<JsonValue>, String> {
        let value = self.discover("describeTool", &json!([name])).await?;
        Ok((!value.is_null()).then_some(value))
    }

    async fn describe_namespace(&self, name: &str) -> Result<Option<JsonValue>, String> {
        let value = self.discover("describeNamespace", &json!([name])).await?;
        Ok((!value.is_null()).then_some(value))
    }

    async fn all_tools(&self) -> Result<Vec<JsonValue>, String> {
        let agent = self
            .api
            .agent(&self.context)
            .await
            .map_err(|error| error.to_string())?;
        let catalog = discovery_catalog(&agent);
        Ok(catalog
            .tools
            .into_iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "jsName": to_codemode_identifier(&tool.name),
                    "description": tool.description.unwrap_or_default(),
                })
            })
            .collect())
    }

    async fn call_global(
        &self,
        key: &str,
        name: &str,
        args: &JsonValue,
    ) -> Result<JsonValue, String> {
        // A paid model global is an internal tool: `call_tool` owns its journal
        // entry, including a stored result on replay.
        if let Some(tool) = model_tool_for(name) {
            let nested = model_call_arguments(args);
            let result = self.call_tool(tool, nested, key).await?;
            // Upstream `outcomeOf`: an error result that carries a structured
            // value resolves with it (`bash`'s nonzero exit has the same shape);
            // only an error without a value rejects, with its diagnostics.
            if result.is_error && result.structured_output.is_none() {
                let message = result
                    .diagnostics
                    .iter()
                    .filter(|diagnostic| {
                        matches!(
                            diagnostic.severity,
                            crate::harness::types::DiagnosticSeverity::Error
                        )
                    })
                    .map(|diagnostic| diagnostic.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(if message.is_empty() {
                    format!("Tool {name} failed")
                } else {
                    message
                });
            }
            return Ok(result.structured_output.unwrap_or(JsonValue::Null));
        }
        let divergence = {
            let journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?;
            journal.entry(key).and_then(|entry| {
                let different_args = entry.global.as_ref().is_none_or(|global| {
                    global
                        .args
                        .as_ref()
                        .is_none_or(|stored| canonical_json(stored) != canonical_json(args))
                });
                (entry.name != name || entry.result.is_some() || different_args)
                    .then(|| Self::divergence(key, name, entry))
            })
        };
        if let Some(message) = divergence {
            return Err(self.replay_divergence(message));
        }
        self.wait_for_call(key).await?;
        let stored = {
            let journal = self
                .journal
                .lock()
                .map_err(|_| "codemode journal lock poisoned".to_string())?;
            journal
                .entry(key)
                .map(|entry| entry.global.as_ref().map(|global| global.outcome.clone()))
        };
        if let Some(stored) = stored {
            let Some(outcome) = stored else {
                return Err(self.replay_divergence(format!(
                    "The code mode journal has no delivered global outcome for call {key}"
                )));
            };
            return Ok(outcome);
        }
        let outcome = if DISCOVERY_GLOBALS.contains(&name) {
            self.discover(name, args).await?
        } else if CATALOG_GLOBALS.contains(&name) {
            let models = self.api.models();
            catalog_call(name, args, &models).await?
        } else {
            return Err(format!("Unknown global {name}"));
        };
        let at = self.now()?;
        let outcome_for_record = outcome.clone();
        let name_owned = name.to_string();
        let args = args.clone();
        self.record_journal(move |journal| {
            journal.record_global(key, &name_owned, &args, at, outcome_for_record)
        })
        .await?;
        self.mark_delivered(key);
        Ok(outcome)
    }

    fn calls(&self) -> Vec<CodemodeNestedCall> {
        let mut rows: Vec<CodemodeNestedCall> = self
            .rows
            .lock()
            .map(|rows| rows.iter().map(|(_, row)| row.clone()).collect())
            .unwrap_or_default();
        rows.sort_by_key(|row| row.id);
        for row in &mut rows {
            if row.status == CodemodeCallStatus::Running {
                row.status = CodemodeCallStatus::Cancelled;
            }
        }
        rows
    }
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let mut cut: String = text.chars().take(max.saturating_sub(3)).collect();
        cut.push_str("...");
        cut
    } else {
        text.to_string()
    }
}

#[async_trait]
impl ToolExecute for CodemodeTool {
    async fn execute_result(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        if context
            .abort_signal()
            .is_some_and(|signal| signal.is_cancelled())
        {
            // Not a decision about the script: leave `pi.codemode.run` without
            // an outcome so a later attempt replays it.
            return Err(tool_error(
                "The code mode run was aborted before it started",
            ));
        }
        let source = args
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if source.trim().is_empty() {
            return Ok(ToolExecutionResult {
                output: Some(Vec::new()),
                is_error: Some(true),
                diagnostics: Some(vec![ToolDiagnostic {
                    severity: DiagnosticSeverity::Error,
                    message: "code must not be empty".to_string(),
                    code: Some("invalid_arguments".to_string()),
                }]),
                ..Default::default()
            });
        }
        let (code, source_options) = parse_source(&source);
        let agent = api
            .agent(context)
            .await
            .map_err(|error| tool_error(error.to_string()))?;
        let tools = agent_tools(&agent);
        let declared: Vec<CodemodeToolInfo> = tools.iter().map(CodemodeToolInfo::of).collect();
        let pending = crate::harness::namespaces::pending_namespaces(&agent.extensions);
        let globals = globals_of(self.models, &self.globals);
        let task_id = api.task_id();
        let conversation_id = api.conversation_id();
        let now = api.now().map_err(|error| tool_error(error.to_string()))?;
        let seed = task_id.as_number();
        let fingerprint = self.sandbox.fingerprint();
        let source_options_for_commit = source_options.clone();
        let lookup: CodemodeLookup = {
            let code = code.clone();
            let fingerprint = fingerprint.clone();
            let declared = declared.clone();
            let pending = pending.clone();
            let globals = globals.clone();
            let commit: ToolCommitFn = Arc::new(move |tx: &mut Transaction| {
                let code = code.clone();
                let fingerprint = fingerprint.clone();
                let declared = declared.clone();
                let pending = pending.clone();
                let globals = globals.clone();
                let source_options = source_options_for_commit.clone();
                Box::pin(async move {
                    let doc = tx
                        .doc(&CODEMODE_RUN_DOC, DocOwner::Task(task_id), None)
                        .await?;
                    let mut state: CodemodeRunState = read_state(&doc)?;
                    if let Some(result) = state.result.clone() {
                        return Ok(serde_json::to_value(CodemodeLookup {
                            done: Some(result),
                            start: None,
                            start_reply: None,
                            journal: CodemodeJournal::default(),
                            rerun: true,
                        })
                        .unwrap_or(JsonValue::Null));
                    }
                    let rerun = state.start.is_some();
                    let start = match state.start.clone() {
                        Some(start) => start,
                        None => {
                            let store_doc = tx
                                .doc(
                                    &CODEMODE_STORE_DOC,
                                    DocOwner::Conversation(conversation_id),
                                    None,
                                )
                                .await?;
                            let store: CodemodeStoreState = read_state(&store_doc)?;
                            let start = start_for(
                                code,
                                now,
                                seed,
                                fingerprint,
                                &source_options,
                                store.values,
                                declared,
                                pending,
                                globals,
                            );
                            state.start = Some(start.clone());
                            write_state(&doc, &state)?;
                            start
                        }
                    };
                    let journal_doc = tx
                        .doc(&CODEMODE_JOURNAL_DOC, DocOwner::Task(task_id), None)
                        .await?;
                    let journal: CodemodeJournal = read_state(&journal_doc)?;
                    Ok(serde_json::to_value(CodemodeLookup {
                        done: None,
                        start: Some(start),
                        start_reply: state.start_reply.clone(),
                        journal,
                        rerun,
                    })
                    .unwrap_or(JsonValue::Null))
                })
            });
            let value = api
                .commit(commit, context)
                .await
                .map_err(|error| tool_error(error.to_string()))?;
            serde_json::from_value::<CodemodeLookup>(value)
                .map_err(|error| tool_error(error.to_string()))?
        };
        if let Some(done) = lookup.done {
            return Ok(done);
        }
        let start = lookup
            .start
            .ok_or_else(|| tool_error("code mode run has no start data"))?;
        if start.version != CODEMODE_MODULE_VERSION || start.fingerprint != fingerprint {
            let outcome = CodemodeOutcome::error(
                "The code mode sandbox or module changed; refusing to replay",
            );
            let result = outcome.clone().into_result();
            self.store_result(
                api,
                task_id,
                conversation_id,
                &result,
                &StoreChanges::default(),
                context,
            )
            .await?;
            return Ok(result);
        }
        let remaining = start.deadline.map(|deadline| deadline - now);
        if remaining.is_some_and(|remaining| remaining <= 0.0) {
            let outcome = CodemodeOutcome::error(
                "Script timed out: its deadline passed while it was interrupted.",
            );
            let result = outcome.clone().into_result();
            self.store_result(
                api,
                task_id,
                conversation_id,
                &result,
                &StoreChanges::default(),
                context,
            )
            .await?;
            return Ok(result);
        }
        let store = match start.store.as_object() {
            Some(store) => store.clone(),
            None => JsonObject::new(),
        };
        let host = DurableHost::new(
            api,
            task_id,
            context,
            lookup.journal,
            store,
            &start,
            lookup.start_reply.clone(),
            lookup.rerun,
        );
        if lookup.start_reply.is_none() {
            let reply = host
                .start(&start)
                .await
                .map_err(|error| tool_error(error.to_string()))?;
            host.set_start_reply(reply.clone());
            self.store_start_reply(api, task_id, reply, context).await?;
        }
        let run_result = self.sandbox.run(start.clone(), &host, context).await;
        host.stop();
        let outcome = match run_result {
            Ok(outcome) => {
                // A host close or caller abort is not the script's result.
                if context
                    .abort_signal()
                    .is_some_and(|signal| signal.is_cancelled())
                {
                    return Err(tool_error("The code mode run was aborted"));
                }
                match host.finish_replay().await {
                    Ok(()) => outcome,
                    Err(message) => CodemodeOutcome::error(message),
                }
            }
            Err(message) => {
                // Upstream distinguishes an abort it did not cause (host close)
                // from a script/sandbox failure: the former stores no result.
                if context
                    .abort_signal()
                    .is_some_and(|signal| signal.is_cancelled())
                {
                    return Err(tool_error(message));
                }
                CodemodeOutcome::error(message)
            }
        };
        let wall_ms = api.now().map(|now| now - start.started_at).unwrap_or(0.0);
        let writer = api
            .env()
            .map(|env| EnvOutputFile::new(env, context.clone()));
        let calls = host.calls();
        let formatted = format_outcome(
            &outcome,
            wall_ms,
            start.max_output_tokens,
            writer
                .as_ref()
                .map(|writer| writer as &dyn OutputFileWriter),
            &calls,
            host.generated_images(),
        )
        .await;
        let details = CodemodeToolDetails {
            calls,
            full_output_path: formatted.full_output_path.clone(),
            structured_output: outcome.structured_output.clone(),
        };
        let mut diagnostics = outcome.diagnostics.clone();
        diagnostics.extend(host.truncation_diagnostics());
        let result = ToolExecutionResult {
            output: Some(formatted.content),
            is_error: Some(outcome.is_error),
            details: Some(
                serde_json::to_value(&details).unwrap_or_else(|_| json!({ "calls": [] })),
            ),
            diagnostics: Some(diagnostics),
            ..Default::default()
        };
        // As upstream: a failed script does not commit its store writes.
        let changes = if outcome.is_error {
            StoreChanges::default()
        } else {
            host.take_store_changes()
        };
        self.store_result(api, task_id, conversation_id, &result, &changes, context)
            .await?;
        Ok(result)
    }
}

impl CodemodeTool {
    async fn store_start_reply(
        &self,
        api: &dyn ToolExecutionApi,
        task_id: TaskId,
        reply: JsonValue,
        context: &Context,
    ) -> Result<(), ToolExecuteError> {
        let commit: ToolCommitFn = Arc::new(move |tx: &mut Transaction| {
            let reply = reply.clone();
            Box::pin(async move {
                let doc = tx
                    .doc(&CODEMODE_RUN_DOC, DocOwner::Task(task_id), None)
                    .await?;
                let mut state: CodemodeRunState = read_state(&doc)?;
                state.start_reply = Some(reply);
                write_state(&doc, &state)?;
                Ok(JsonValue::Null)
            })
        });
        api.commit(commit, context)
            .await
            .map_err(|error| tool_error(error.to_string()))?;
        Ok(())
    }

    async fn store_result(
        &self,
        api: &dyn ToolExecutionApi,
        task_id: TaskId,
        conversation_id: ConversationId,
        result: &ToolExecutionResult,
        changes: &StoreChanges,
        context: &Context,
    ) -> Result<(), ToolExecuteError> {
        let result = result.clone();
        let writes = changes.set.clone();
        let deletes = changes.delete.clone();
        let commit: ToolCommitFn = Arc::new(move |tx: &mut Transaction| {
            let result = result.clone();
            let writes = writes.clone();
            let deletes = deletes.clone();
            Box::pin(async move {
                let doc = tx
                    .doc(&CODEMODE_RUN_DOC, DocOwner::Task(task_id), None)
                    .await?;
                let mut state: CodemodeRunState = read_state(&doc)?;
                state.result = Some(result);
                write_state(&doc, &state)?;
                if !writes.is_empty() || !deletes.is_empty() {
                    let store_doc = tx
                        .doc(
                            &CODEMODE_STORE_DOC,
                            DocOwner::Conversation(conversation_id),
                            None,
                        )
                        .await?;
                    let mut store: CodemodeStoreState = read_state(&store_doc)?;
                    for key in deletes {
                        store.values.remove(&key);
                    }
                    for (key, value) in writes {
                        store.values.insert(key, value);
                    }
                    write_state(&store_doc, &store)?;
                }
                Ok(JsonValue::Null)
            })
        });
        api.commit(commit, context)
            .await
            .map_err(|error| tool_error(error.to_string()))?;
        Ok(())
    }
}

/// `createCodemodeTool`.
pub fn create_codemode_tool(options: CodemodeToolOptions) -> ToolRegistration {
    ToolRegistration {
        tool: Tool {
            name: CODEMODE_TOOL_NAME.to_string(),
            description: codemode_description(options.models),
            parameters: parameters(),
            constrained_sampling: None,
        },
        namespace: None,
        replay: ToolReplay::Safe,
        execution_mode: None,
        prepare_arguments: None,
        output_limits: Some(CODEMODE_OUTPUT_LIMITS),
        structured_output_schema: None,
        callers: Some(vec![ToolCaller::Model]),
        deferred: false,
        execute: Arc::new(CodemodeTool {
            sandbox: options.sandbox,
            models: options.models,
            globals: options.globals,
        }),
    }
}

/// `createCodemodeExtension`: the code mode tool (and the internal model tools),
/// plus the `codemode` prompt section listing the tools scripts can call.
pub fn create_codemode_extension(options: CodemodeToolOptions) -> Extension {
    let inline_budget = options.inline_budget;
    let models = options.models;
    let mut tools = vec![create_codemode_tool(options)];
    if models {
        tools.extend(create_model_tools());
    }
    let render: PromptRender = Arc::new(move |input, _context| {
        let extensions = input.agent.extensions.clone();
        let callable: Vec<ToolRegistration> = input
            .agent
            .callable
            .iter()
            .filter(|tool| !is_internal(tool.name()) && !tool.deferred)
            .cloned()
            .collect();
        let offered: Vec<ToolRegistration> = callable
            .iter()
            .filter(|tool| {
                input
                    .agent
                    .tools
                    .iter()
                    .any(|candidate| candidate.name() == tool.name())
            })
            .cloned()
            .collect();
        let tools: Vec<ToolRegistration> = callable
            .iter()
            .filter(|tool| {
                !offered
                    .iter()
                    .any(|candidate| candidate.name() == tool.name())
            })
            .cloned()
            .collect();
        Box::pin(async move { codemode_section(&tools, &extensions, inline_budget, &offered) })
    });
    define_extension(Extension {
        name: "codemode".to_string(),
        tools,
        sections: vec![section("codemode", render, None)],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(value: i64) -> NestedToolExecutionResult {
        NestedToolExecutionResult {
            task_id: TaskId::from_number(1),
            structured_output: Some(json!({ "value": value })),
            structured: None,
            is_error: false,
            details: None,
            diagnostics: Vec::new(),
            usage: None,
            duration_ms: None,
        }
    }

    #[test]
    fn journal_keeps_the_first_result_and_rejects_another_call() {
        let mut journal = CodemodeJournal::default();
        let args = JsonObject::new();
        journal
            .record("1", "inner", &args, 0.0, result(1))
            .expect("record");
        journal
            .record("1", "inner", &args, 0.0, result(2))
            .expect("same call");
        assert_eq!(
            journal
                .get("1")
                .and_then(|result| result.structured_output.clone()),
            Some(json!({ "value": 1 }))
        );
        let other = json!({ "value": 1 })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert!(
            journal
                .record("1", "inner", &other, 0.0, result(3))
                .is_err()
        );
        assert!(journal.record("1", "other", &args, 0.0, result(3)).is_err());
    }

    #[test]
    fn journal_round_trips_and_corrupt_entries_are_rejected() {
        let mut journal = CodemodeJournal::default();
        journal
            .record("c1", "inner", &JsonObject::new(), 12.0, result(1))
            .expect("record");
        let encoded = serde_json::to_value(&journal).expect("encode");
        let decoded: CodemodeJournal = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded, journal);
        assert!(serde_json::from_value::<CodemodeJournal>(json!({ "entries": "wrong" })).is_err());
        assert_eq!(CodemodeJournal::default().entries.len(), 0);
    }

    #[test]
    fn source_options_are_parsed_and_stripped() {
        let (body, options) = parse_source(
            "// @options: {\"max_output_tokens\": 25, \"timeout_ms\": 1000}\nreturn 1",
        );
        assert_eq!(body, "return 1");
        assert_eq!(options.max_output_tokens, Some(25));
        assert_eq!(options.timeout_ms, Some(1000.0));
    }
}
