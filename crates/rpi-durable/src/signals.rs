//! Signals: typed JSON values delivered to a live task from outside, kept in
//! its memos until a wake uses them (port of `packages/durable/src/signals.ts`
//! @ fb0fe823, durable `473515f9c` "suspendable work").
//!
//! [`define_signal`] builds a [`SignalToken`] from a name, a version and a JSON
//! Schema; [`deliver_signal`] decides a delivery against a task record (stored
//! in the memo `pi.signal.<name>/<key>`), [`read_signal`] reads a key's state,
//! migrated to the token's version, and [`check_sleep`]/[`sleep_due`]/
//! [`sleep_wake`] are the scheduler's rules for a sleep on signals.
//!
//! Rust shape notes (registered V110-02 §7.2): upstream's `SignalKey<T>`/
//! `SignalToken<T>` carry a phantom value type; the Rust port drops it so
//! `TaskRuntime`/`HookApi`/`ToolExecutionApi` stay dyn-compatible, and a value
//! is read as its type with [`SignalState::value_as`]. A schema that is not
//! valid JSON Schema fails to compile, as upstream's does for pi-schema's
//! non-JSON types (`bytes`, `bigint`, `undefined`), which it also names.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value as Json;

use crate::chord::json::{JsonObject, JsonValue};
use crate::types::{SubmissionRecord, TaskRecord, TaskState, WakeReason};

/// The key of one wait for a signal: JSON, used in sleeps and parks (upstream
/// `SignalKey<T>`, whose phantom value type the Rust port reads from the
/// JSON value on demand; see [`SignalState::value_as`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalKey {
    /// Signal name.
    pub signal: String,
    /// Key under the signal.
    pub key: String,
}

impl SignalKey {
    /// A key of signal `signal`.
    pub fn new(signal: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            signal: signal.into(),
            key: key.into(),
        }
    }
}

/// Migrates a value stored by an older signal version to the current shape;
/// `Err` names the failure.
pub type SignalMigrate = Arc<dyn Fn(JsonValue, u64) -> Result<JsonValue, String> + Send + Sync>;

/// A signal kind, built by [`define_signal`] (upstream `SignalToken<T>`, whose
/// phantom value type the Rust port gives up so the runtime traits stay
/// dyn-compatible; values are JSON, read with [`SignalState::value_as`]).
#[derive(Clone)]
pub struct SignalToken {
    /// Signal name; unique like a task or document kind, without `/`.
    pub name: String,
    /// Positive integer version of the value shape.
    pub version: u64,
    schema: JsonValue,
    validator: Arc<jsonschema::Validator>,
    migrate: Option<SignalMigrate>,
}

impl std::fmt::Debug for SignalToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalToken")
            .field("name", &self.name)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl SignalToken {
    /// The JSON Schema every value of this signal matches.
    pub fn schema(&self) -> &JsonValue {
        &self.schema
    }

    /// The key of one wait; fails for an empty key.
    pub fn key(&self, key: &str) -> Result<SignalKey, SignalError> {
        if key.is_empty() {
            return Err(SignalError::InvalidKey(format!(
                "Signal {} key must be non-empty",
                self.name
            )));
        }
        Ok(SignalKey::new(self.name.clone(), key))
    }
}

/// What [`define_signal`] takes (upstream `SignalDefinition<S>`); the value
/// type is whatever the schema describes, read with [`SignalState::value_as`].
#[derive(Clone)]
pub struct SignalDefinition {
    /// Unique like a task or document kind; must not contain `/`.
    pub name: String,
    /// Positive integer version of the value shape.
    pub version: u64,
    /// A JSON Schema of a JSON value.
    pub schema: JsonValue,
    /// A value stored by an older version, to the current shape.
    pub migrate: Option<SignalMigrate>,
}

impl SignalDefinition {
    /// A definition without a migration.
    pub fn new(name: impl Into<String>, version: u64, schema: JsonValue) -> Self {
        Self {
            name: name.into(),
            version,
            schema,
            migrate: None,
        }
    }

    /// The same definition with `migrate`.
    pub fn with_migrate(mut self, migrate: SignalMigrate) -> Self {
        self.migrate = Some(migrate);
        self
    }
}

/// A signal key's state: the value delivered under it, or expired because its
/// sleep's deadline came first (upstream tagged `SignalState<T>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum SignalState<T = JsonValue> {
    /// The value delivered under the key, migrated to the token's version.
    Value {
        /// The value.
        value: T,
    },
    /// The key's sleep ended at its deadline before a value came.
    Expired,
}

impl SignalState {
    /// The value read as `T`, when the key holds one.
    pub fn value_as<T: DeserializeOwned>(&self) -> Result<Option<T>, SignalError> {
        match self {
            SignalState::Value { value } => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|error| SignalError::Read(error.to_string())),
            SignalState::Expired => Ok(None),
        }
    }
}

/// What a delivery did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalResult {
    /// Durably accepted, not necessarily consumed.
    Delivered,
    /// The key already holds a value.
    Duplicate,
    /// Not JSON, or not matching the schema.
    Invalid,
    /// The task ended, holds its outcome, is abort-marked, or the key expired.
    Closed,
    /// No such task.
    NotFound,
}

/// A signal definition or read that breaks its contract.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalError {
    /// [`define_signal`] rejected a name, version, schema or key.
    #[error("{0}")]
    InvalidDefinition(String),
    /// A key is empty.
    #[error("{0}")]
    InvalidKey(String),
    /// A stored value cannot be read at the token's version.
    #[error("{0}")]
    Read(String),
}

/// Keywords whose value is a schema or an array of schemas. Annotations
/// (`examples`, `default`) are not walked.
const SCHEMA_KEYWORDS: [&str; 15] = [
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "if",
    "then",
    "else",
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
];

/// Keywords whose value maps names to schemas; draft 7's `dependencies` may
/// also map to name arrays, which hold none.
const SCHEMA_MAP_KEYWORDS: [&str; 6] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "$defs",
    "definitions",
];

/// A non-JSON type a schema names anywhere (upstream: pi-schema's `bytes`,
/// `bigint`, TypeBox's `undefined`), if any.
fn non_json_type(schema: &Json) -> Option<String> {
    let Json::Object(node) = schema else {
        return None;
    };
    let types: Vec<&Json> = match node.get("type") {
        Some(Json::Array(types)) => types.iter().collect(),
        Some(value) => vec![value],
        None => Vec::new(),
    };
    for value in types {
        if let Json::String(found) = value
            && matches!(found.as_str(), "bytes" | "bigint" | "undefined")
        {
            return Some(found.clone());
        }
    }
    let mut children: Vec<&Json> = Vec::new();
    for keyword in SCHEMA_KEYWORDS {
        match node.get(keyword) {
            Some(Json::Array(values)) => children.extend(values.iter()),
            Some(value) => children.push(value),
            None => {}
        }
    }
    for keyword in SCHEMA_MAP_KEYWORDS {
        if let Some(Json::Object(map)) = node.get(keyword) {
            children.extend(map.values());
        }
    }
    children.into_iter().find_map(non_json_type)
}

/// Define a signal kind. Fails for a name with `/`, a version that is not a
/// positive integer, or a schema that is not valid JSON Schema (which includes
/// the non-JSON types other schema libraries admit).
pub fn define_signal(definition: SignalDefinition) -> Result<SignalToken, SignalError> {
    let SignalDefinition {
        name,
        version,
        schema,
        migrate,
    } = definition;
    if name.is_empty() || name.contains('/') {
        return Err(SignalError::InvalidDefinition(format!(
            "Signal name {} must be non-empty, without \"/\"",
            Json::String(name.clone())
        )));
    }
    if version < 1 {
        return Err(SignalError::InvalidDefinition(format!(
            "Signal {name} version must be a positive integer"
        )));
    }
    if let Some(found) = non_json_type(&schema) {
        return Err(SignalError::InvalidDefinition(format!(
            "Signal {name} schema admits non-JSON values ({found})"
        )));
    }
    let validator = jsonschema::draft7::new(&schema).map_err(|error| {
        SignalError::InvalidDefinition(format!(
            "Signal {name} schema is not valid JSON Schema: {error}"
        ))
    })?;
    Ok(SignalToken {
        name,
        version,
        schema,
        validator: Arc::new(validator),
        migrate,
    })
}

/// Whether a submission settled: answered (`done`) or not (`unanswered`).
pub fn is_settled(record: &SubmissionRecord) -> bool {
    record.status() == "done" || record.status() == "unanswered"
}

fn settled_schema(
    kind: &str,
    status: &str,
    required: &[&str],
    properties: &[(&str, Json)],
) -> Json {
    let mut props = serde_json::Map::new();
    props.insert("id".to_string(), int_schema());
    props.insert("conversationId".to_string(), int_schema());
    props.insert(
        "requestId".to_string(),
        ref_schema("#/definitions/optionalString"),
    );
    props.insert(
        "notify".to_string(),
        serde_json::json!({
            "type": "object",
            "required": ["taskId", "key"],
            "properties": {
                "taskId": int_schema(),
                "key": { "type": "string" }
            }
        }),
    );
    props.insert("type".to_string(), serde_json::json!({ "const": kind }));
    props.insert("status".to_string(), serde_json::json!({ "const": status }));
    for (name, schema) in properties {
        props.insert((*name).to_string(), schema.clone());
    }
    let mut all = vec![
        "id".to_string(),
        "conversationId".to_string(),
        "type".to_string(),
        "status".to_string(),
    ];
    all.extend(required.iter().map(|name| name.to_string()));
    serde_json::json!({
        "type": "object",
        "required": all,
        "properties": props,
        "additionalProperties": true
    })
}

fn int_schema() -> Json {
    serde_json::json!({ "type": "integer", "minimum": 0 })
}

fn ref_schema(reference: &str) -> Json {
    serde_json::json!({ "$ref": reference })
}

/// Built in: delivered to `SubmissionDraft.notify` when the submission settles,
/// in the settling commit (upstream `SubmissionSettled`). Its value is the
/// settled record, what `Submission::wait()` resolves to; its schema checks
/// each variant's required fields, so another delivery cannot take the key
/// with something else.
pub static SUBMISSION_SETTLED: LazyLock<SignalToken> = LazyLock::new(|| {
    define_signal(SignalDefinition::new(
        "pi.submission-settled",
        1,
        serde_json::json!({
            "anyOf": [
                settled_schema("input", "done", &["entry", "answer"], &[
                    ("entry", int_schema()),
                    ("answer", int_schema())
                ]),
                settled_schema("write", "done", &["entry"], &[("entry", int_schema())]),
                settled_schema("continue", "done", &["answer"], &[("answer", int_schema())]),
                settled_schema("input", "unanswered", &["reason"], &[
                    ("entry", ref_schema("#/definitions/optionalInt")),
                    ("reason", serde_json::json!({ "type": "string" }))
                ]),
                settled_schema("write", "unanswered", &["reason"], &[
                    ("reason", serde_json::json!({ "type": "string" }))
                ]),
                settled_schema("continue", "unanswered", &["reason"], &[
                    ("reason", serde_json::json!({ "type": "string" }))
                ])
            ],
            "definitions": {
                "optionalInt": { "type": "integer", "minimum": 0 },
                "optionalString": { "type": "string" }
            }
        }),
    ))
    .expect("invariant: the SubmissionSettled schema is valid JSON Schema")
});

/// Stored state of one key, in the task's memo `pi.signal.<name>/<key>`, told
/// apart by `expired`: the stored shape stays as records already hold it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum SignalMemo {
    /// A key that expired at its deadline.
    Expired {
        #[serde(rename = "expired")]
        expired: bool,
    },
    /// A key that holds a value: its version, and whether a wake used it.
    Value {
        version: u64,
        value: JsonValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        consumed: Option<bool>,
    },
}

type Memos = JsonObject;

/// The memo holding a key's state. Signal names contain no `/`, so names never
/// collide.
pub(crate) fn signal_memo_name(signal: &str, key: &str) -> String {
    format!("pi.signal.{signal}/{key}")
}

fn memo_of(memos: Option<&Memos>, name: &str) -> Option<SignalMemo> {
    memos
        .and_then(|memos| memos.get(name))
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

/// Decide a delivery to `record` (spec suspendable §3.2): the result, and the
/// record to write when it changes, with the value stored, or the key marked
/// expired when the task sleeps on it past its deadline.
///
/// `value` is the serialized delivery: `None` when it could not be made JSON
/// (upstream `isJsonValue()`), which is `invalid`.
pub fn deliver_signal(
    record: Option<&TaskRecord>,
    token: &SignalToken,
    key: &str,
    value: Option<&JsonValue>,
    now: f64,
) -> (SignalResult, Option<TaskRecord>) {
    let Some(record) = record else {
        return (SignalResult::NotFound, None);
    };
    let state = &record.state;
    if matches!(
        state,
        TaskState::Terminal { .. } | TaskState::Completing { .. }
    ) || record.abort_requested
    {
        return (SignalResult::Closed, None);
    }
    // Values come from outside: the trust boundary of the signal's schema.
    let valid = value.is_some_and(|value| token.validator.is_valid(value));
    if key.is_empty() || !valid {
        return (SignalResult::Invalid, None);
    }
    let value = value.expect("checked value");
    let name = signal_memo_name(&token.name, key);
    match memo_of(record.memos.as_ref(), &name) {
        Some(SignalMemo::Expired { .. }) => return (SignalResult::Closed, None),
        Some(SignalMemo::Value { .. }) => return (SignalResult::Duplicate, None),
        None => {}
    }
    if let TaskState::Sleeping {
        until: Some(until),
        signals,
        ..
    } = state
        && *until <= now
        && signals.as_ref().is_some_and(|signals| {
            signals
                .iter()
                .any(|listed| listed.signal == token.name && listed.key == key)
        })
    {
        let expired =
            serde_json::to_value(SignalMemo::Expired { expired: true }).unwrap_or(JsonValue::Null);
        return (
            SignalResult::Closed,
            Some(with_memos(record, &name, expired)),
        );
    }
    let memo = serde_json::to_value(SignalMemo::Value {
        version: token.version,
        value: value.clone(),
        consumed: None,
    })
    .unwrap_or(JsonValue::Null);
    (
        SignalResult::Delivered,
        Some(with_memos(record, &name, memo)),
    )
}

/// A key's state in `memos`, the value migrated to the token's version;
/// `Ok(None)` while nothing came. Fails for a stored version newer than the
/// token's, a missing or failing `migrate`, or a migrated value the schema
/// rejects.
pub fn read_signal(
    memos: Option<&Memos>,
    token: &SignalToken,
    key: &str,
) -> Result<Option<SignalState>, SignalError> {
    let Some(stored) = memo_of(memos, &signal_memo_name(&token.name, key)) else {
        return Ok(None);
    };
    let SignalMemo::Value {
        version,
        value,
        consumed: _,
    } = stored
    else {
        return Ok(Some(SignalState::Expired));
    };
    let value = if version == token.version {
        value
    } else if version > token.version {
        return Err(SignalError::Read(format!(
            "Signal {} value has version {version}, newer than {}",
            token.name, token.version
        )));
    } else {
        let Some(migrate) = &token.migrate else {
            return Err(SignalError::Read(format!(
                "Signal {} has no migration from version {version}",
                token.name
            )));
        };
        let migrated = migrate(value, version).map_err(SignalError::Read)?;
        if !token.validator.is_valid(&migrated) {
            return Err(SignalError::Read(format!(
                "Signal {} migration from version {version} returned an invalid value",
                token.name
            )));
        }
        migrated
    };
    Ok(Some(SignalState::Value { value }))
}

/// Throws unless a sleep waits for something (`until` or a non-empty
/// `signals`) and none of its keys served a wait.
pub fn check_sleep(
    state: &TaskState,
    memos: Option<&Memos>,
    task: crate::ids::TaskId,
) -> Result<(), String> {
    let TaskState::Sleeping { until, signals, .. } = state else {
        return Ok(());
    };
    if until.is_none() && signals.as_ref().is_none_or(Vec::is_empty) {
        return Err(format!("Task {task} cannot sleep without until or signals"));
    }
    for SignalKey { signal, key } in signals.iter().flatten() {
        let Some(stored) = memo_of(memos, &signal_memo_name(signal, key)) else {
            continue;
        };
        match stored {
            SignalMemo::Expired { .. } => {
                return Err(format!(
                    "Task {task} cannot sleep on signal {signal} key {key}: it expired"
                ));
            }
            SignalMemo::Value {
                consumed: Some(true),
                ..
            } => {
                return Err(format!(
                    "Task {task} cannot sleep on signal {signal} key {key}: it already woke a wait"
                ));
            }
            SignalMemo::Value { .. } => {}
        }
    }
    Ok(())
}

/// Whether a sleep can wake now: a listed key holds a value no wake used, or
/// its deadline came.
pub fn sleep_due(state: &TaskState, memos: Option<&Memos>, now: f64) -> bool {
    let TaskState::Sleeping { until, signals, .. } = state else {
        return false;
    };
    ready_key(signals.as_deref(), memos).is_some() || until.is_some_and(|until| until <= now)
}

/// The wake of a sleep that can wake now, and the memos the waking reservation
/// writes: the first listed key holding a value no wake used, marked consumed;
/// otherwise the deadline, with every listed key that holds nothing marked
/// expired. `None` when the sleep cannot wake yet.
pub fn sleep_wake(
    state: &TaskState,
    memos: Option<&Memos>,
    now: f64,
) -> Option<(WakeReason, JsonObject)> {
    let TaskState::Sleeping { until, signals, .. } = state else {
        return None;
    };
    if let Some((ready, name, stored)) = ready_key(signals.as_deref(), memos) {
        // `ready_key()` found an unused value there.
        let SignalMemo::Value {
            version,
            value,
            consumed: _,
        } = stored
        else {
            unreachable!("ready_key() returns a key holding a value");
        };
        let consumed = serde_json::to_value(SignalMemo::Value {
            version,
            value,
            consumed: Some(true),
        })
        .unwrap_or(JsonValue::Null);
        let mut writes = JsonObject::new();
        writes.insert(name, consumed);
        return Some((
            WakeReason::Signal {
                signal: ready.signal.clone(),
                key: ready.key.clone(),
            },
            writes,
        ));
    }
    let until = (*until)?;
    if until > now {
        return None;
    }
    let signals = signals.as_ref().filter(|signals| !signals.is_empty());
    let Some(signals) = signals else {
        return Some((WakeReason::Time, JsonObject::new()));
    };
    let mut expired = JsonObject::new();
    for SignalKey { signal, key } in signals {
        let name = signal_memo_name(signal, key);
        if memo_of(memos, &name).is_none() {
            let value = serde_json::to_value(SignalMemo::Expired { expired: true })
                .unwrap_or(JsonValue::Null);
            expired.insert(name, value);
        }
    }
    Some((WakeReason::Expired, expired))
}

/// The first listed key, in `signals` order, holding a value no wake used,
/// with its memo name and stored state.
fn ready_key<'a>(
    signals: Option<&'a [SignalKey]>,
    memos: Option<&Memos>,
) -> Option<(&'a SignalKey, String, SignalMemo)> {
    signals?.iter().find_map(|listed| {
        let name = signal_memo_name(&listed.signal, &listed.key);
        match memo_of(memos, &name) {
            Some(
                stored @ SignalMemo::Value {
                    consumed: None | Some(false),
                    ..
                },
            ) => Some((listed, name, stored)),
            _ => None,
        }
    })
}

/// `record` with `memos` added; signal memos are written only to live records.
pub(crate) fn with_memos(record: &TaskRecord, name: &str, value: JsonValue) -> TaskRecord {
    let mut memos = record.memos.clone().unwrap_or_default();
    memos.insert(name.to_string(), value);
    let mut next = record.clone();
    next.memos = Some(memos);
    next
}

/// The signal memo names of a record's memos, for tests and diagnostics.
pub fn signal_memo_names(memos: Option<&Memos>) -> BTreeSet<String> {
    memos
        .map(|memos| {
            memos
                .keys()
                .filter(|name| name.starts_with("pi.signal."))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{Task, id_from_number};
    use crate::types::{TaskOutcome, TaskRecord};

    fn answer() -> SignalToken {
        define_signal(SignalDefinition::new(
            "test.answer",
            1,
            serde_json::json!({
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } }
            }),
        ))
        .unwrap()
    }

    fn record(id: u64, state: TaskState) -> TaskRecord {
        TaskRecord {
            id: id_from_number::<Task>(id),
            conversation_id: id_from_number::<crate::ids::Conversation>(1),
            kind: "test".to_string(),
            version: 1,
            input: JsonValue::Null,
            trace: None,
            links: Vec::new(),
            owner: None,
            background: false,
            abort_requested: false,
            abort_reason: None,
            abandon_on_restart: false,
            restarts: None,
            started_at: None,
            ended_at: None,
            state,
            memos: None,
        }
    }

    #[test]
    fn define_signal_rejects_slashes_bad_versions_and_non_json_schemas() {
        let str_schema = serde_json::json!({ "type": "string" });
        let slash = define_signal(SignalDefinition::new("a/b", 1, str_schema.clone()));
        assert!(slash.err().unwrap().to_string().contains("without \"/\""));
        let zero = define_signal(SignalDefinition::new("a", 0, str_schema.clone()));
        assert!(zero.err().unwrap().to_string().contains("positive integer"));
        let bigint = define_signal(SignalDefinition::new(
            "a",
            1,
            serde_json::json!({ "type": "object", "properties": { "n": { "type": "bigint" } } }),
        ));
        assert!(bigint.err().unwrap().to_string().contains("bigint"));
        let dependent = serde_json::json!({
            "type": "object",
            "dependencies": { "a": ["b"], "b": { "type": "object", "properties": { "n": { "type": "bigint" } } } }
        });
        let nested = define_signal(SignalDefinition::new("a", 1, dependent));
        assert!(nested.err().unwrap().to_string().contains("bigint"));
        // Annotations are values, not schemas.
        let annotated = define_signal(SignalDefinition::new(
            "a",
            1,
            serde_json::json!({ "type": "object", "properties": { "type": { "type": "string" } }, "examples": [{ "type": "bigint" }] }),
        ));
        assert!(annotated.is_ok());
        let token = answer();
        assert!(token.key("").is_err());
        assert_eq!(
            serde_json::to_value(token.key("k").unwrap()).unwrap(),
            serde_json::json!({ "signal": "test.answer", "key": "k" })
        );
    }

    #[test]
    fn delivery_answers_every_result() {
        let token = answer();
        let value = serde_json::json!({ "text": "yes" });
        let (result, written) = deliver_signal(None, &token, "a", Some(&value), 0.0);
        assert_eq!(result, SignalResult::NotFound);
        assert!(written.is_none());
        let running = record(
            2,
            TaskState::Running {
                checkpoint: JsonValue::Null,
                wake: None,
            },
        );
        let (result, _) = deliver_signal(
            Some(&running),
            &token,
            "a",
            Some(&serde_json::json!({ "text": 1 })),
            0.0,
        );
        assert_eq!(result, SignalResult::Invalid);
        let (result, _) = deliver_signal(Some(&running), &token, "a", None, 0.0);
        assert_eq!(result, SignalResult::Invalid);
        let (result, written) = deliver_signal(Some(&running), &token, "a", Some(&value), 0.0);
        assert_eq!(result, SignalResult::Delivered);
        let delivered = written.unwrap();
        assert_eq!(
            delivered
                .memos
                .as_ref()
                .unwrap()
                .get("pi.signal.test.answer/a"),
            Some(&serde_json::json!({ "version": 1, "value": { "text": "yes" } }))
        );
        let (result, written) = deliver_signal(Some(&delivered), &token, "a", Some(&value), 0.0);
        assert_eq!(result, SignalResult::Duplicate);
        assert!(written.is_none());
        let mut aborted = running.clone();
        aborted.abort_requested = true;
        let (result, _) = deliver_signal(Some(&aborted), &token, "a", Some(&value), 0.0);
        assert_eq!(result, SignalResult::Closed);
        let terminal = record(
            3,
            TaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: JsonValue::Null,
                },
            },
        );
        let (result, _) = deliver_signal(Some(&terminal), &token, "a", Some(&value), 0.0);
        assert_eq!(result, SignalResult::Closed);
    }

    #[test]
    fn a_delivery_after_the_deadline_closes_and_expires_the_key() {
        let token = answer();
        let sleeping = record(
            4,
            TaskState::Sleeping {
                checkpoint: JsonValue::Null,
                until: Some(2_000.0),
                signals: Some(vec![token.key("a").unwrap()]),
            },
        );
        let value = serde_json::json!({ "text": "late" });
        let (result, written) = deliver_signal(Some(&sleeping), &token, "a", Some(&value), 2_500.0);
        assert_eq!(result, SignalResult::Closed);
        assert_eq!(
            written
                .unwrap()
                .memos
                .as_ref()
                .unwrap()
                .get("pi.signal.test.answer/a"),
            Some(&serde_json::json!({ "expired": true }))
        );
        // Before the deadline the same delivery is stored.
        let (result, _) = deliver_signal(Some(&sleeping), &token, "a", Some(&value), 1_500.0);
        assert_eq!(result, SignalResult::Delivered);
    }

    #[test]
    fn sleeps_wake_on_a_signal_the_time_or_expiry() {
        let token = answer();
        let signals = Some(vec![token.key("a").unwrap(), token.key("b").unwrap()]);
        let sleeping = TaskState::Sleeping {
            checkpoint: JsonValue::Null,
            until: None,
            signals: signals.clone(),
        };
        assert!(!sleep_due(&sleeping, None, 100.0));
        assert!(sleep_wake(&sleeping, None, 100.0).is_none());
        // `b` holds a value, `a` is listed first without one: `b` wakes.
        let memos = with_memos(
            &record(5, sleeping.clone()),
            "pi.signal.test.answer/b",
            serde_json::json!({ "version": 1, "value": { "text": "bee" } }),
        );
        let memos = memos.memos.as_ref();
        assert!(sleep_due(&sleeping, memos, 100.0));
        let (wake, writes) = sleep_wake(&sleeping, memos, 100.0).unwrap();
        assert_eq!(
            wake,
            WakeReason::Signal {
                signal: "test.answer".to_string(),
                key: "b".to_string()
            }
        );
        assert_eq!(
            writes.get("pi.signal.test.answer/b"),
            Some(
                &serde_json::json!({ "version": 1, "value": { "text": "bee" }, "consumed": true })
            )
        );
        // Consumed: the key no longer wakes, and cannot be slept on again.
        let consumed = {
            let mut record = record(5, sleeping.clone());
            record.memos = Some(writes);
            record
        };
        assert!(!sleep_due(&sleeping, consumed.memos.as_ref(), 100.0));
        let error = check_sleep(&sleeping, consumed.memos.as_ref(), consumed.id).unwrap_err();
        assert!(error.contains("it already woke a wait"), "{error}");
        // The deadline expires the keys that hold nothing.
        let timed = TaskState::Sleeping {
            checkpoint: JsonValue::Null,
            until: Some(200.0),
            signals,
        };
        let (wake, writes) = sleep_wake(&timed, None, 200.0).unwrap();
        assert_eq!(wake, WakeReason::Expired);
        assert_eq!(
            writes.get("pi.signal.test.answer/a"),
            Some(&serde_json::json!({ "expired": true }))
        );
        assert_eq!(
            writes.get("pi.signal.test.answer/b"),
            Some(&serde_json::json!({ "expired": true }))
        );
        let plain = TaskState::Sleeping {
            checkpoint: JsonValue::Null,
            until: Some(200.0),
            signals: None,
        };
        assert_eq!(
            sleep_wake(&plain, None, 200.0).unwrap(),
            (WakeReason::Time, JsonObject::new())
        );
        let empty = TaskState::Sleeping {
            checkpoint: JsonValue::Null,
            until: None,
            signals: None,
        };
        assert!(
            check_sleep(&empty, None, consumed.id)
                .unwrap_err()
                .contains("without until or signals")
        );
    }

    #[test]
    fn reading_migrates_older_values_and_refuses_newer_ones() {
        let old: SignalToken = define_signal(SignalDefinition::new(
            "test.count",
            1,
            serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "string" } } }),
        ))
        .unwrap();
        let new = define_signal(SignalDefinition::new(
            "test.count",
            2,
            serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } }),
        )
        .with_migrate(Arc::new(|value, _version| {
            let n = value
                .get("n")
                .and_then(JsonValue::as_str)
                .and_then(|n| n.parse::<i64>().ok());
            n.map(|n| serde_json::json!({ "n": n }))
                .ok_or_else(|| "not a number".to_string())
        })))
        .unwrap();
        let stored = record(
            6,
            TaskState::Running {
                checkpoint: JsonValue::Null,
                wake: None,
            },
        );
        let stored = with_memos(
            &stored,
            "pi.signal.test.count/k",
            serde_json::json!({ "version": 1, "value": { "n": "42" } }),
        );
        let memos = stored.memos.as_ref();
        assert_eq!(
            read_signal(memos, &new, "k").unwrap(),
            Some(SignalState::Value {
                value: serde_json::json!({ "n": 42 })
            })
        );
        let typed: serde_json::Value = read_signal(memos, &new, "k")
            .unwrap()
            .unwrap()
            .value_as()
            .unwrap()
            .unwrap();
        assert_eq!(typed, serde_json::json!({ "n": 42 }));
        // The stored version reads as is under a token of that version.
        assert_eq!(
            read_signal(memos, &old, "k").unwrap(),
            Some(SignalState::Value {
                value: serde_json::json!({ "n": "42" })
            })
        );
        let newer = with_memos(
            &stored,
            "pi.signal.test.count/k",
            serde_json::json!({ "version": 2, "value": { "n": 2 } }),
        );
        let error = read_signal(newer.memos.as_ref(), &old, "k").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Signal test.count value has version 2, newer than 1"
        );
        let strict: SignalToken = define_signal(SignalDefinition::new(
            "test.count",
            3,
            serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } }),
        ))
        .unwrap();
        let error = read_signal(memos, &strict, "k").unwrap_err();
        assert_eq!(
            error.to_string(),
            "Signal test.count has no migration from version 1"
        );
        assert_eq!(read_signal(None, &new, "k").unwrap(), None);
    }

    #[test]
    fn submission_settled_accepts_every_settled_record_shape() {
        use crate::types::{InputSubmissionStatus, WriteSubmissionStatus};
        let token = &*SUBMISSION_SETTLED;
        assert_eq!(token.name, "pi.submission-settled");
        let done = serde_json::json!({
            "type": "input", "id": 1, "conversationId": 1, "status": "done", "entry": 2, "answer": 3
        });
        assert!(token.validator.is_valid(&done));
        let unanswered = serde_json::json!({
            "type": "write", "id": 1, "conversationId": 1, "status": "unanswered", "reason": "stale"
        });
        assert!(token.validator.is_valid(&unanswered));
        let queued = serde_json::json!({
            "type": "input", "id": 1, "conversationId": 1, "status": "queued"
        });
        assert!(!token.validator.is_valid(&queued));
        let other = serde_json::json!({ "text": "not a record" });
        assert!(!token.validator.is_valid(&other));
        let record = crate::types::SubmissionRecord::Write {
            id: id_from_number(7),
            conversation_id: id_from_number(1),
            trace: None,
            request_id: None,
            notify: None,
            status: WriteSubmissionStatus::Done {
                entry: id_from_number(9),
            },
        };
        let value = serde_json::to_value(&record).unwrap();
        assert!(token.validator.is_valid(&value), "{value}");
        let input = crate::types::SubmissionRecord::Input {
            id: id_from_number(7),
            conversation_id: id_from_number(1),
            trace: None,
            request_id: Some("r".to_string()),
            notify: None,
            status: InputSubmissionStatus::Done {
                entry: id_from_number(9),
                answer: id_from_number(10),
            },
        };
        let value = serde_json::to_value(&input).unwrap();
        assert!(token.validator.is_valid(&value), "{value}");
    }
}
