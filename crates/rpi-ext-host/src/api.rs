//! Extension API (the `pi` object) + host-injected bridges @ pi 0.82.1
//! (2efa728).
//!
//! Ports:
//! - `createExtensionAPI` (extensions/loader.ts:230-393) — registration
//!   methods write into the extension object, action methods delegate to the
//!   shared runtime
//! - `createExtensionRuntime` throwing-stub semantics (loader.ts:166-223):
//!   action methods fail with [`ExtError::Unbound`] until the host binds
//!   [`HostActions`]
//! - `EventBus` (core/event-bus.ts)
//! - `Extension` (extensions/types.ts:1662-1675) as [`LoadedExtension`]
//!
//! [`HostActions`] / [`UiBridge`] are defined here (rpi-ext-host) and
//! implemented by the `rpi` crate per mode (W3/W4); the W1 host runs
//! unbound, in which case every action/UI method returns
//! [`ExtError::Unbound`].

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::ExtError;
use crate::interactive_ui::{
    ComponentEvent, ComponentFrame, ComponentHandle, DisposeReason, InteractiveUiError,
    InteractiveUiErrorKind, MountOptions,
};
use crate::types::{
    ArgumentCompletionsFn, CommandHandlerFn, ComponentTree, EntryRenderFn, ExtSourceInfo,
    ExtensionFlag, ExtensionMode, ExtensionShortcut, FlagType, FlagValue, MessageRenderFn,
    PendingNamespace, PendingNamespaceReady, RegisteredCommand, RegisteredTool, ShortcutHandlerFn,
    ToolDefinition, ToolExposure,
};

/// Boxed future used throughout the host boundary.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Shared per-registration `throttleMs` state (rpi#78). The runtime owns the
/// registry so unsubscribe can release a pending payload immediately, even
/// when no later event or flush occurs.
pub(crate) type ThrottleKey = (String, String, u64);
pub(crate) type SharedThrottleRegistry = Arc<Mutex<HashMap<ThrottleKey, ThrottleSlot>>>;

#[derive(Debug, Default)]
pub(crate) struct ThrottleSlot {
    pub last: Option<std::time::Instant>,
    pub pending: Option<Value>,
}

/// Unsubscribe closure (`() => void` upstream).
pub type Unsubscribe = Box<dyn FnOnce() + Send>;

/// `pi.on()` unsubscribe handle (#8967, loader.ts:288-293 @ 46c9de402):
/// call [`Self::unsubscribe`] to remove exactly that registration —
/// repeatable and idempotent (upstream's JS closure can be invoked
/// repeatedly; removal by id makes that natural here). Dropping the handle
/// does NOT unsubscribe (explicit call only, like upstream).
pub struct OnUnsubscribe(Box<dyn Fn() + Send>);

impl OnUnsubscribe {
    /// Remove the registration. A second call is a silent no-op
    /// (upstream `indexOf === -1` guard).
    pub fn unsubscribe(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for OnUnsubscribe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnUnsubscribe").finish_non_exhaustive()
    }
}

fn read<T>(m: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(m: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

// ============================================================================
// Event bus (core/event-bus.ts)
// ============================================================================

type BusHandler = Arc<dyn Fn(Value) + Send + Sync>;

/// `EventBus` (event-bus.ts:3-14) — shared per extension runtime, exposed to
/// extensions as `pi.events`. Synchronous dispatch; handler errors are
/// logged, not propagated (upstream `safeHandler`, event-bus.ts:15-18).
/// Upstream handlers may return promises; ours are sync — a handler that
/// needs async work must spawn it (documented deviation: the bus never
/// awaits).
#[derive(Clone, Default)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

#[derive(Default)]
struct EventBusInner {
    handlers: RwLock<HashMap<String, Vec<(u64, BusHandler)>>>,
    next_id: AtomicU64,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// `emit(channel, data)`.
    pub fn emit(&self, channel: &str, data: Value) {
        let snapshot: Vec<BusHandler> = match read(&self.inner.handlers).get(channel) {
            Some(handlers) => handlers.iter().map(|(_, h)| h.clone()).collect(),
            None => return,
        };
        for handler in snapshot {
            // std::panic::catch_unwind would be overkill; a panicking bus
            // handler is a bug (coding-standards §5.3), unlike upstream's
            // per-handler try/catch which guards user JS.
            handler(data.clone());
        }
    }

    /// `on(channel, handler)` — returns an unsubscribe closure.
    pub fn on(&self, channel: &str, handler: BusHandler) -> Unsubscribe {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        write(&self.inner.handlers)
            .entry(channel.to_owned())
            .or_default()
            .push((id, handler));
        let inner = self.inner.clone();
        let channel = channel.to_owned();
        Box::new(move || {
            if let Some(handlers) = write(&inner.handlers).get_mut(&channel) {
                handlers.retain(|(hid, _)| *hid != id);
            }
        })
    }

    /// `clear()` (EventBusController).
    pub fn clear(&self) {
        write(&self.inner.handlers).clear();
    }
}

/// Extension-facing wrapper around [`EventBus`] that enforces `assertActive`
/// and tracks subscriptions for auto-unsubscribe on `invalidate()`
/// (6ca423447, loader.ts:410-419). The raw bus is still reachable via
/// [`Self::bus`] for host-internal use.
/// `TrackedEventBus` — `pi.events` with load-transaction awareness.
/// During factory execution the unsubscribe is also retained by the load
/// transaction (`loadingUnsubscribers`, loader.ts:464-468 @ a69bef789 /
/// V14-11 FR-F) so a failed factory's subscriptions are rolled back.
pub struct TrackedEventBus {
    bus: EventBus,
    runtime: ExtensionRuntime,
    load: Option<Arc<LoadTransaction>>,
}

impl TrackedEventBus {
    pub(crate) fn new(bus: EventBus, runtime: ExtensionRuntime) -> Self {
        TrackedEventBus {
            bus,
            runtime,
            load: None,
        }
    }

    fn with_load(bus: EventBus, runtime: ExtensionRuntime, load: Arc<LoadTransaction>) -> Self {
        TrackedEventBus {
            bus,
            runtime,
            load: Some(load),
        }
    }

    /// Access the underlying raw bus (host-internal callers that need to emit
    /// without an active-extension check).
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    /// `events.emit` (loader.ts:411-413 after 6ca423447).
    pub fn emit(&self, channel: &str, data: Value) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        if let Some(load) = &self.load {
            load.assert_active()?;
        }
        self.bus.emit(channel, data);
        Ok(())
    }

    /// `events.on` (loader.ts:414-417 after 6ca423447): like upstream, a
    /// stale context throws instead of registering (T23.2).
    pub fn on(&self, channel: &str, handler: BusHandler) -> Result<Unsubscribe, ExtError> {
        self.runtime.assert_active()?;
        if let Some(load) = &self.load {
            load.assert_active()?;
        }
        let unsubscribe = self.bus.on(channel, handler);
        let unsubscribe = self.runtime.track_event_bus_subscription(unsubscribe);
        if let Some(load) = &self.load {
            return Ok(load.share_and_track_unsubscribe(unsubscribe));
        }
        Ok(unsubscribe)
    }
}

// ============================================================================
// Load transaction (loader.ts:252-277, 458-482 @ a69bef789 — V14-11 FR-F)
// ============================================================================

/// One deferred runtime mutation captured while a factory runs
/// (`pendingRuntimeChanges` entries — provider registrations made through
/// `applyRuntimeChange`). Prefixed to satisfy clippy's variant-postfix lint
/// without diverging from the upstream names in spirit.
pub(crate) enum PendingRuntimeChange {
    Register {
        name: String,
        config: Value,
    },
    RegisterNative {
        provider: Arc<dyn rpi_ai::models::Provider>,
    },
    RegisterVirtual {
        definition: Value,
        route: crate::types::VirtualModelRouteFn,
    },
    Unregister {
        name: String,
    },
    UnregisterVirtual {
        provider: String,
        id: String,
    },
}

/// The `createExtensionAPI` load state: registration writes that target
/// SHARED runtime state (flag defaults, provider registrations, event-bus
/// subscriptions) are buffered while the factory runs, applied on
/// `commit`, and dropped (with the subscriptions unsubscribed) on
/// `discard`. Writes into the extension object itself need no buffering —
/// a failed extension is dropped whole.
///
/// State machine: `Loading` → `Active` (commit) | `Failed` (discard);
/// both terminal. Mirrors the upstream `state` closure field.
pub(crate) struct LoadTransaction {
    extension_path: String,
    state: std::sync::atomic::AtomicU8,
    /// `pendingFlagValues` — first registration per name wins (Map.set
    /// guard), applied only where the runtime has no value yet.
    pending_flag_values: Mutex<Vec<(String, FlagValue)>>,
    pending_runtime_changes: Mutex<Vec<PendingRuntimeChange>>,
    /// `loadingUnsubscribers` — bus subscriptions to undo on discard.
    loading_unsubscribers: Mutex<Vec<Unsubscribe>>,
}

const LOAD_LOADING: u8 = 0;
const LOAD_ACTIVE: u8 = 1;
const LOAD_FAILED: u8 = 2;

impl LoadTransaction {
    pub(crate) fn new(extension_path: &str) -> Self {
        LoadTransaction {
            extension_path: extension_path.to_owned(),
            state: std::sync::atomic::AtomicU8::new(LOAD_LOADING),
            pending_flag_values: Mutex::new(Vec::new()),
            pending_runtime_changes: Mutex::new(Vec::new()),
            loading_unsubscribers: Mutex::new(Vec::new()),
        }
    }

    /// Already-committed view for late-bound API handles
    /// (`ExtensionApi::for_extension`).
    pub(crate) fn active(extension_path: &str) -> Self {
        let transaction = Self::new(extension_path);
        transaction
            .state
            .store(LOAD_ACTIVE, std::sync::atomic::Ordering::Release);
        transaction
    }

    fn is_loading(&self) -> bool {
        self.state.load(std::sync::atomic::Ordering::Acquire) == LOAD_LOADING
    }

    /// `assertActive` on the api level: a discarded (failed) load rejects
    /// further use of the captured API object (loader.ts:262-267).
    pub(crate) fn assert_active(&self) -> Result<(), ExtError> {
        if self.state.load(std::sync::atomic::Ordering::Acquire) == LOAD_FAILED {
            return Err(ExtError::Call(format!(
                "Extension \"{}\" failed to load and its API is no longer active.",
                self.extension_path
            )));
        }
        Ok(())
    }

    /// Buffer a flag default — first registration per name wins
    /// (`if (!pendingFlagValues.has(name)) …`, loader.ts:278-280).
    pub(crate) fn push_flag_default(&self, name: String, value: FlagValue) {
        let mut pending = self.pending_flag_values.lock_inner();
        if !pending.iter().any(|(existing, _)| *existing == name) {
            pending.push((name, value));
        }
    }

    /// Read side of the pending buffer for `pi.getFlag` during loading
    /// (`pendingFlagValues.get(name)`, loader.ts:353-357 @ 9841914, #8423).
    pub(crate) fn pending_flag_value(&self, name: &str) -> Option<FlagValue> {
        self.pending_flag_values
            .lock_inner()
            .iter()
            .find(|(existing, _)| existing == name)
            .map(|(_, value)| value.clone())
    }

    pub(crate) fn push_runtime_change(&self, change: PendingRuntimeChange) {
        self.pending_runtime_changes.lock_inner().push(change);
    }

    /// Retain a bus unsubscribe for rollback (`loadingUnsubscribers.push`,
    /// loader.ts:465-467). Returns the shareable idempotent wrapper the
    /// caller hands out — `Unsubscribe` is `FnOnce`, so the same
    /// subscription is shared through an `Option` slot.
    pub(crate) fn share_and_track_unsubscribe(&self, unsubscribe: Unsubscribe) -> Unsubscribe {
        let shared: Arc<Mutex<Option<Unsubscribe>>> = Arc::new(Mutex::new(Some(unsubscribe)));
        let rollback = {
            let shared = shared.clone();
            let rollback: Unsubscribe = Box::new(move || {
                if let Some(unsubscribe) = shared.lock_inner().take() {
                    unsubscribe();
                }
            });
            rollback
        };
        if self.is_loading() {
            self.loading_unsubscribers.lock_inner().push(rollback);
        }
        Box::new(move || {
            if let Some(unsubscribe) = shared.lock_inner().take() {
                unsubscribe();
            }
        })
    }

    /// `clearPending` + apply-on-commit read side.
    pub(crate) fn take_flag_values(&self) -> Vec<(String, FlagValue)> {
        std::mem::take(&mut *self.pending_flag_values.lock_inner())
    }

    pub(crate) fn take_runtime_changes(&self) -> Vec<PendingRuntimeChange> {
        std::mem::take(&mut *self.pending_runtime_changes.lock_inner())
    }

    pub(crate) fn take_unsubscribers(&self) -> Vec<Unsubscribe> {
        std::mem::take(&mut *self.loading_unsubscribers.lock_inner())
    }

    /// `state = "active"` (loader.ts:467). Returns false when already
    /// terminal (commit/discard are idempotent like upstream).
    pub(crate) fn set_active(&self) -> bool {
        self.state
            .compare_exchange(
                LOAD_LOADING,
                LOAD_ACTIVE,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    /// `state = "failed"` (loader.ts:471-476). Returns whether this call
    /// transitioned (only the first discard runs the unsubscribers).
    pub(crate) fn set_failed(&self) -> bool {
        self.state
            .compare_exchange(
                LOAD_LOADING,
                LOAD_FAILED,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }
}

/// Poison-proof `Mutex` access for the load transaction buffers.
trait LockInner<T> {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockInner<T> for Mutex<T> {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// ============================================================================
// Insertion-ordered string map
// ============================================================================

/// JS `Map<string, V>` semantics needed by the conflict rules: iteration in
/// first-insertion order, `set` on an existing key replaces the value but
/// keeps its position (runner.ts:446-629 iterates `ext.tools.values()` etc.).
#[derive(Debug, Clone)]
pub struct InsertionMap<V> {
    entries: Vec<(String, V)>,
    index: HashMap<String, usize>,
}

impl<V> Default for InsertionMap<V> {
    fn default() -> Self {
        InsertionMap {
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }
}

impl<V> InsertionMap<V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `Map.set` — replace in place when the key exists (position kept).
    pub fn set(&mut self, key: String, value: V) {
        if let Some(&i) = self.index.get(&key) {
            self.entries[i].1 = value;
        } else {
            self.index.insert(key.clone(), self.entries.len());
            self.entries.push((key, value));
        }
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.index.get(key).map(|&i| &self.entries[i].1)
    }

    pub fn contains(&self, key: &str) -> bool {
        self.index.contains_key(key)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `Map.delete` — remove the key; returns whether it was present.
    /// Rebuilds the index (registration maps are small and removals rare).
    pub fn remove(&mut self, key: &str) -> bool {
        if !self.index.contains_key(key) {
            return false;
        }
        self.entries.retain(|(k, _)| k != key);
        self.index.clear();
        for (i, (k, _)) in self.entries.iter().enumerate() {
            self.index.insert(k.clone(), i);
        }
        true
    }

    /// `Map.values()` — insertion order.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.iter().map(|(_, v)| v)
    }

    /// `Map.entries()` — insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}

// ============================================================================
// Host actions (ExtensionActions, types.ts:1591-1610 + provider/exec surface)
// ============================================================================

/// `deliverAs` for `sendMessage` (`"steer" | "followUp" | "nextTurn"`,
/// types.ts:1282).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliverAs {
    #[serde(rename = "steer")]
    Steer,
    #[serde(rename = "followUp")]
    FollowUp,
    #[serde(rename = "nextTurn")]
    NextTurn,
}

/// `sendMessage` options (types.ts:1280-1283).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_turn: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver_as: Option<DeliverAs>,
}

/// `sendUserMessage` options (types.ts:1289-1292). No `nextTurn`: upstream
/// rejects it for streaming delivery. `expandPromptTemplates` (b987ead35,
/// V14-11 FR-D): whether to dispatch extension commands and expand skill
/// commands and prompt templates — default `false`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendUserMessageOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver_as: Option<DeliverAs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand_prompt_templates: Option<bool>,
}

/// `ExecOptions` (exec.ts:11-28 @ b4afdddf). `signal` stays process-local;
/// `maxBuffer` is additive on the JSON ABI and defaults to the shared cap.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_buffer: Option<usize>,
    #[serde(skip)]
    pub signal: Option<CancellationToken>,
}

impl PartialEq for ExecOptions {
    fn eq(&self, other: &Self) -> bool {
        self.timeout == other.timeout
            && self.cwd == other.cwd
            && self.max_buffer == other.max_buffer
    }
}

impl Eq for ExecOptions {}

/// `ExecResult` (exec.ts:31-41 @ b4afdddf).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
    pub killed: bool,
    #[serde(default)]
    pub truncated: bool,
}

/// `ExecuteToolOptions` (types.ts:368-373 @ b4afdddf) for
/// [`ExtensionContext::execute_tool`]. `on_update` and the cancellation
/// signal cannot cross a JSON ABI boundary; wasm guests use the host-call
/// form documented in `docs/extension-abi.md`.
#[derive(Default)]
pub struct ExecuteToolOptions {
    /// Receives partial results of the nested tool.
    pub on_update: Option<rpi_agent::types::AgentToolUpdateCallback>,
    /// Effective cancellation signal; defaults to the calling tool's signal.
    pub signal: Option<CancellationToken>,
}

/// V19-03 S13/S46 additive host surface: the aggregated outcome of the
/// `tool_call` handler chain for a synthetic call that is never executed.
/// Extensions use it to offer workflow child launches to permission
/// handlers (`subagent_launch`) without re-entering their own tool dispatch.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallApproval {
    #[serde(default)]
    pub block: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The input after every handler ran (`None` when no handler changed it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// `AgentToolCallOutcome` (packages/agent/src/types.ts:449-453 @ b4afdddf)
/// carried over the
/// host boundary: the tool call JSON, its result, and the error flag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteToolOutcome {
    pub tool_call: Value,
    pub result: rpi_agent::types::AgentToolResult,
    pub is_error: bool,
}

/// Host-side implementations behind the `pi.*` action methods
/// (`ExtensionActions`, types.ts:1591-1610, plus `exec` and provider
/// registration from the same interface). Complex payloads cross as
/// camelCase JSON ([`Value`]) matching the upstream shapes:
/// `CustomMessage` pick, `ToolInfo`, `SlashCommandInfo`, `ProviderConfig`,
/// `Model`.
///
/// Implemented by the `rpi` crate in W3 (`bindCore`, runner.ts:311-408).
#[async_trait::async_trait]
pub trait HostActions: Send + Sync {
    /// `sendMessage` (types.ts:1280-1283). `message` is the
    /// `Pick<CustomMessage, "customType"|"content"|"display"|"details">` JSON.
    fn send_message(&self, message: Value, options: Option<SendMessageOptions>);

    /// `sendUserMessage` (types.ts:1289-1292). `content` is a string or
    /// `(TextContent | ImageContent)[]` JSON.
    fn send_user_message(&self, content: Value, options: Option<SendUserMessageOptions>);

    /// `appendEntry` (types.ts:1295).
    fn append_entry(&self, custom_type: &str, data: Option<Value>);

    /// `appendUsage` (types.ts:1830 @ 23b38e60): record model-attributed
    /// usage that does not participate in the LLM context. Default no-op so
    /// legacy/mock action sets keep compiling.
    fn append_usage(&self, _record: crate::types::UsageRecord) -> Result<(), ExtError> {
        Ok(())
    }

    /// `setSessionName` / `getSessionName` (types.ts:1302-1305).
    fn set_session_name(&self, name: &str);
    fn get_session_name(&self) -> Option<String>;

    /// `setLabel` (types.ts:1308).
    fn set_label(&self, entry_id: &str, label: Option<&str>);

    /// `exec` (types.ts:1311 → exec.ts `execCommand`).
    async fn exec(
        &self,
        command: &str,
        args: &[String],
        options: Option<ExecOptions>,
    ) -> Result<ExecResult, ExtError>;

    /// `getActiveTools` (types.ts:1314).
    fn get_active_tools(&self) -> Vec<String>;

    /// `getAllTools` (types.ts:1317) — `ToolInfo[]` JSON (types.ts:1546-1548).
    fn get_all_tools(&self) -> Vec<Value>;

    /// Evaluate a tool's `reachesTools(input)` declaration (types.ts:614-621
    /// @ b4afdddf; native/L0 only). Returns the JSON `"all"` or a word
    /// array, or `None` when the tool has no declaration/does not exist.
    fn tool_reaches(&self, _name: &str, _input: Value) -> Option<Value> {
        None
    }

    /// `setActiveTools` (types.ts:1320).
    fn set_active_tools(&self, tool_names: Vec<String>);

    /// `refreshTools` (types.ts:1556) — rebuild tool-dependent state after
    /// `registerTool` post-bind; a no-op pre-bind (loader.ts:191-192).
    fn refresh_tools(&self);

    /// `setToolExposures` (V16-14, rpi-own additive): apply session-scoped
    /// exposure overrides for the named tools; unknown names are ignored
    /// and one registry rebuild runs per non-empty call. Returns the
    /// applied names in input order. Legacy/unbound action sets answer
    /// empty.
    fn set_tool_exposures(&self, _exposures: Vec<(String, ToolExposure)>) -> Vec<String> {
        Vec::new()
    }

    /// `clearToolExposures` (V16-14, rpi-own additive): drop the exposure
    /// overrides for the named tools so they return to their registered
    /// exposure (one rebuild per call). Returns the cleared names in input
    /// order. Legacy/unbound action sets answer empty.
    fn clear_tool_exposures(&self, _names: Vec<String>) -> Vec<String> {
        Vec::new()
    }

    /// `getCommands` (types.ts:1323) — `SlashCommandInfo[]` JSON.
    fn get_commands(&self) -> Vec<Value>;

    /// `setModel` (types.ts:1330). `model` is the `Model` JSON; returns
    /// false when no API key is available.
    async fn set_model(&self, model: Value) -> bool;

    /// `getThinkingLevel` / `setThinkingLevel` (types.ts:1333-1336); the
    /// level is the upstream `ThinkingLevel` string (host clamps).
    fn get_thinking_level(&self) -> String;
    fn set_thinking_level(&self, level: &str);

    /// `getMode()` (V16-05 FR-B R4; rpi-own): the session's permission mode
    /// wire value (`"default"` / `"plan"`). Unbound/legacy action sets
    /// answer `"default"`.
    fn get_mode(&self) -> String {
        "default".to_owned()
    }

    /// `setMode(mode)` (V16-05 FR-B R4): set the session's permission mode.
    /// Unknown wire values are ignored; an actual change dispatches
    /// `mode_change`. Unbound/legacy action sets no-op.
    fn set_mode(&self, _mode: &str) {}

    // -- V16-05 usage-provider framework (rpi-own, FR-A R5) ---------------

    /// `ctx.usage.listProviders()`: every provider id reachable through the
    /// explicit settings map, the user script directory, or plugin
    /// registration, sorted and deduplicated.
    fn usage_list_providers(&self) -> Vec<String> {
        Vec::new()
    }

    /// `ctx.usage.fetch(provider, force?)`: the latest successful usage
    /// envelope JSON, or `None` when no fetch ever succeeded. Fresh-cache
    /// hits return without running a script; failures keep the last
    /// success. Serialized execution, timeout, and output limits are host
    /// governance.
    async fn usage_fetch(&self, _provider: &str, _force: bool) -> Option<Value> {
        None
    }

    /// `ctx.usage.cached(provider)` (V18-10 / ADR-0039): the same-identity
    /// cached envelope with `source:"cache"` and `stale` per TTL, or a
    /// classified `cache-miss` / `auth-unavailable` / `origin-mismatch`.
    /// This path never runs a script or touches the network.
    async fn usage_cached(&self, _provider: &str) -> Value {
        crate::usage::UsageFetchResult::failure(crate::usage::UsageError::new(
            crate::usage::UsageErrorKind::AuthUnavailable,
        ))
        .to_json()
    }

    /// `ctx.usage.fetchDetailed(provider, force?)` (V18-10 / ADR-0039):
    /// `{envelope?, source?, stale, error?}` with the full network/cache,
    /// stale-fallback and offline combinations.
    async fn usage_fetch_detailed(&self, _provider: &str, _force: bool) -> Value {
        crate::usage::UsageFetchResult::failure(crate::usage::UsageError::new(
            crate::usage::UsageErrorKind::AuthUnavailable,
        ))
        .to_json()
    }

    /// `ctx.usage.register(provider, scriptPath)`: register (or replace) a
    /// provider's script path. Pre-bind calls queue in the extension API
    /// and flush on `bindCore`.
    fn usage_register(&self, _provider: &str, _script_path: &str) -> Result<(), String> {
        Err("usage providers are not bound to a session".to_owned())
    }

    /// `registerProvider(name, config)` post-bind direct call
    /// (runner.ts:387-393). `config` is the `ProviderConfig` JSON. `Err` is
    /// reported as a `"register_provider"` extension error (runner.ts:358-364).
    async fn register_provider(&self, name: &str, config: Value) -> Result<(), String>;

    /// `registerProvider(provider)` — the native-provider overload
    /// (loader.ts:374-382): a rpi-ai `Provider` trait object. Only native
    /// (L0) extensions can use it; there is no JSON shape.
    async fn register_native_provider(
        &self,
        provider: Arc<dyn rpi_ai::models::Provider>,
    ) -> Result<(), String>;

    /// `unregisterProvider` post-bind direct call (runner.ts:401-407).
    async fn unregister_provider(&self, name: &str);

    /// `registerVirtualModel(definition)` post-bind direct call
    /// (runner.ts:497-513; `loader.ts:493-507`): register or replace a
    /// virtual catalog entry. `definition` is the `VirtualModelDefinition`
    /// JSON without `route`; `route` is the host→extension callback (the
    /// JSON boundary cannot carry the upstream in-process closure). `Err` is
    /// reported as a `"register_virtual_model"` extension error
    /// (runner.ts:506-512).
    async fn register_virtual_model(
        &self,
        definition: Value,
        route: crate::types::VirtualModelRouteFn,
    ) -> Result<(), String>;

    /// `unregisterVirtualModel(provider, id)` post-bind direct call
    /// (runner.ts:538-542).
    async fn unregister_virtual_model(&self, provider: &str, id: &str);

    // -- v0.11 additions (model-registry.ts @ 4181f66) -----------------------

    /// `ctx.modelRegistry.complete(model, context, options)` — extension
    /// LLM call entry (model-registry.ts:138-142). Returns `AssistantMessage`
    /// JSON or `None` on failure.
    async fn model_registry_complete(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Option<Value>;

    /// `ctx.modelRegistry.find(provider, modelId)` — provider+id lookup
    /// (model-registry.ts:70). Returns `Model` JSON or `None`.
    fn model_registry_find(&self, provider: &str, model_id: &str) -> Option<Value>;

    /// `ctx.modelRegistry.findOfType(type, provider, modelId)` — non-chat
    /// catalog lookup (model-registry.ts:76-77 @ b4afdddf). `model_type`
    /// is the wire tag `"chat" | "image" | "classifier"`; returns the
    /// `AnyModel` JSON or `None` for an unknown type/entry.
    fn model_registry_find_of_type(
        &self,
        model_type: &str,
        provider: &str,
        model_id: &str,
    ) -> Option<Value>;

    /// `ctx.modelRegistry.classify(model, context, options)` — structured
    /// classification with request-time authentication
    /// (model-registry.ts:173-179 @ b4afdddf). Never rejects: parse
    /// failures return an error `ClassifierResult` JSON. Callback-bearing
    /// options cannot cross the JSON boundary and are ignored.
    async fn model_registry_classify(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Option<Value>;

    /// `ctx.modelRegistry.stream(model, context, options)` (#8964,
    /// 1f78cea7a — model-registry.ts:105-110): stream through the
    /// configured provider with request-time authentication. Options are
    /// pre-parsed by the caller (the JSON boundary cannot carry the
    /// callback-bearing `StreamOptions`; only the portable subset
    /// survives).
    fn model_registry_stream(
        &self,
        model: rpi_ai::types::Model,
        context: rpi_ai::types::Context,
        options: Option<rpi_ai::models::ModelsStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream;

    /// `ctx.modelRegistry.streamSimple(model, context, options)` (#8964,
    /// 1f78cea7a — model-registry.ts:112-116): the provider-neutral
    /// options variant (`reasoning` / `toolChoice` mapping lives in the
    /// adapters' `stream_simple`).
    fn model_registry_stream_simple(
        &self,
        model: rpi_ai::types::Model,
        context: rpi_ai::types::Context,
        options: Option<rpi_ai::models::ModelsSimpleStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream;

    /// `ctx.modelRegistry.hasConfiguredAuth(model)` — auth check
    /// (model-registry.ts:76). `provider_id` is the provider string.
    fn model_registry_has_configured_auth(&self, provider_id: &str) -> bool;

    /// `ctx.modelRegistry.getApiKeyAndHeaders(model)` — auth resolution
    /// (model-registry.ts:64-93 @ 4181f66). Returns `ResolvedRequestAuth`
    /// JSON. **#7030**: `headers` may contain `null` deletion markers that
    /// MUST be passed through unchanged to prevent placeholder credential
    /// leakage through AI Gateway.
    async fn get_api_key_and_headers(&self, model: Value) -> Value;

    /// `ctx.setRuntimeApiKey(providerId, apiKey)` (model-runtime.ts:536-547
    /// @ 4181f66) — async, serialized per-provider, with auth cancellation.
    async fn set_runtime_api_key(
        &self,
        provider_id: &str,
        api_key: &str,
        options: Option<crate::types::AuthOperationOptions>,
    ) -> Result<(), String>;

    /// `ctx.removeRuntimeApiKey(providerId)` (model-runtime.ts:549-560).
    async fn remove_runtime_api_key(&self, provider_id: &str) -> Result<(), String>;

    /// V19-03 S13 additive: run the session's `tool_call` handler chain for a
    /// synthetic tool call and return the aggregated block/rewrite decision.
    /// Unlike `execute_tool` this never dispatches a tool, so a native plugin
    /// can offer a workflow child launch to permission handlers without
    /// re-entering its own tool dispatch. Default: unbound.
    async fn approve_tool_call(
        &self,
        _tool_name: &str,
        _input: Value,
    ) -> Result<ToolCallApproval, ExtError> {
        Err(ExtError::Unbound(
            "approveToolCall is not bound to a session".to_owned(),
        ))
    }

    /// Backs `ExtensionToolContext.executeTool()` (types.ts:390-394 @
    /// b4afdddf; `_executeNestedToolCall`, agent-session.ts:702-735): run
    /// another tool through the same validation, hooks, and permission
    /// checks as model-issued calls. Never rejects for tool failures — they
    /// come back as `is_error: true`. Default: unbound (the action surface
    /// has no session).
    async fn execute_tool(
        &self,
        _caller_id: &str,
        _name: &str,
        _args: Value,
        _options: Option<ExecuteToolOptions>,
    ) -> Result<ExecuteToolOutcome, ExtError> {
        Err(ExtError::Unbound(
            "executeTool is not bound to a session".to_owned(),
        ))
    }
}

// ============================================================================
// UI bridge (ExtensionUIContext, types.ts:130-281)
// ============================================================================

/// `blockedKind` (types.ts:120-125 @ fb0fe823, Pi v1.6.1 #12439): what an
/// extension dialog waits for, reported as the `kind` of the blocked
/// program status (OSC 7501). Defaults to `permission` for `confirm()` and
/// `question` for `select()`/`input()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiBlockedKind {
    Permission,
    #[default]
    Question,
    /// A sign-in dialog (`/login` reports `auth`).
    Auth,
}

impl UiBlockedKind {
    /// The OSC 7501 `kind` token (`ProgramStatus["kind"]`).
    pub fn as_str(self) -> &'static str {
        match self {
            UiBlockedKind::Permission => "permission",
            UiBlockedKind::Question => "question",
            UiBlockedKind::Auth => "auth",
        }
    }

    /// Parse the `kind` token; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "permission" => Some(UiBlockedKind::Permission),
            "question" => Some(UiBlockedKind::Question),
            "auth" => Some(UiBlockedKind::Auth),
            _ => None,
        }
    }
}

/// `ExtensionUIDialogOptions` (types.ts:95-126 @ fb0fe823). `signal` is not
/// serializable; programmatic dismiss lands with the W4 bridges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiDialogOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// Additive (Pi v1.6.1): the blocked program-status kind; `None` keeps
    /// the per-method default (see [`UiBlockedKind`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_kind: Option<UiBlockedKind>,
}

/// `notify` type parameter (types.ts:141).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotifyType {
    #[serde(rename = "info")]
    Info,
    #[serde(rename = "warning")]
    Warning,
    #[serde(rename = "error")]
    Error,
}

/// `ui.hasOverlay()` result (rpi additive, ADR-0041 / V18-02): the current
/// session's visible overlay state. `visible` counts any visible overlay
/// (capturing or not, host or extension); `capturing` counts visible
/// capturing overlays only, so `capturing == true` implies `visible == true`.
/// Hidden and inline-only components are excluded. The object is always
/// truthy on the wire — callers must read the fields, not the object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HasOverlayState {
    pub visible: bool,
    pub capturing: bool,
}

/// Failure reason of the additive `ui.emitText` / `ui.emitStructured` output
/// channels
/// (ADR-0040 / V18-02). `UnsupportedOutput` is answered by
/// [`crate::bridges::NullUiBridge`] and any other bridge that has no
/// machine-readable output path (NullUi / subagent). Its wire string is
/// exactly `unsupported-output`, so command handlers can check the channel
/// before fetching or scripting anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiOutputError {
    /// This bridge/mode has no output channel for command text.
    UnsupportedOutput,
    /// The structured-output method/data pair is not part of the frozen
    /// `ui.emitStructured` contract.
    InvalidRequest,
}

impl std::fmt::Display for UiOutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedOutput => f.write_str("unsupported-output"),
            Self::InvalidRequest => f.write_str("invalid-request"),
        }
    }
}

impl std::error::Error for UiOutputError {}

/// `WorkingIndicatorOptions` (types.ts:115-120).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingIndicatorOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u64>,
}

/// `WidgetPlacement` (types.ts:103).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WidgetPlacement {
    #[serde(rename = "aboveEditor")]
    AboveEditor,
    #[serde(rename = "belowEditor")]
    BelowEditor,
}

/// `ExtensionWidgetOptions` (types.ts:106-109). V110-04 R110-TE59 adds the
/// additive `onHeadingClick` (rpiv-mono v2.16.0 #323): the host reports a
/// plain left click on the widget's first rendered row as
/// [`EVENT_WIDGET_HEADING_CLICK`] on the extension event bus, so a widget
/// can toggle itself without synthesizing keys. Old hosts ignore the field
/// and the widget keeps its keyboard-only behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionWidgetOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<WidgetPlacement>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub on_heading_click: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// V110-04 R110-TE59: the bus channel a widget heading click is reported
/// on — `{ key }` names the `setWidget` key. The extension subscribes with
/// `events.on` (events capability); the host emits only for widgets that
/// asked for it through [`ExtensionWidgetOptions::on_heading_click`].
pub const EVENT_WIDGET_HEADING_CLICK: &str = "rpi:widget:heading-click";

/// `setWidget` content (types.ts:169-174): plain lines, or a declarative
/// component tree where upstream takes a component factory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WidgetContent {
    Lines(Vec<String>),
    Component(ComponentTree),
}

/// `TerminalInputHandler` result (types.ts:112).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInputResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consume: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// Raw terminal input listener (types.ts:112).
pub type TerminalInputHandler = Arc<dyn Fn(String) -> Option<TerminalInputResult> + Send + Sync>;

/// `getAllThemes()` entry (types.ts:268).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeInfo {
    pub name: String,
    pub path: Option<String>,
}

/// `setTheme` result (types.ts:274).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetThemeResult {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The 28 UI methods behind `ctx.ui` (`ExtensionUIContext`,
/// types.ts:130-281). Implemented per mode in W4 (`InteractiveUiBridge` /
/// `RpcUiBridge` / `NullUiBridge`); the W1 host leaves the slot empty and
/// [`ExtensionContext::ui`] returns [`ExtError::Unbound`].
///
/// Component-factory parameters (widget/footer/header/custom/editor) are
/// declarative [`ComponentTree`] JSON — the L0/L1-shared render protocol
/// (design §13 open item 3); `theme` values are theme JSON. The
/// `AutocompleteProviderFactory` / editor-factory closures of upstream have
/// no serializable equivalent and are carried as opaque descriptors until
/// W4 finalizes them.
#[async_trait::async_trait]
pub trait UiBridge: Send + Sync {
    /// `select` (types.ts:132).
    async fn select(
        &self,
        title: &str,
        options: &[String],
        opts: Option<UiDialogOptions>,
    ) -> Option<String>;

    /// `confirm` (types.ts:135).
    async fn confirm(&self, title: &str, message: &str, opts: Option<UiDialogOptions>) -> bool;

    /// `input` (types.ts:138).
    async fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        opts: Option<UiDialogOptions>,
    ) -> Option<String>;

    /// `notify` (types.ts:141).
    fn notify(&self, message: &str, kind: NotifyType);

    /// `ui.emitText {text, validateOnly?}` (rpi additive, ADR-0040 /
    /// V18-02): command text output for statusline configuration/help.
    /// TUI routes to `notify`; RPC and `--mode json` emit an
    /// `extension_ui_request{method:"notify"}` frame; text print writes to
    /// controlled RawStdout; NullUi/subagents answer
    /// [`UiOutputError::UnsupportedOutput`]. `validate_only` only checks the
    /// channel and produces no output. The default stays unsupported so a
    /// bridge must opt in explicitly.
    fn emit_text(&self, _text: &str, _validate_only: bool) -> Result<(), UiOutputError> {
        Err(UiOutputError::UnsupportedOutput)
    }

    /// `ui.emitStructured {method, data, validateOnly?}` (rpi additive,
    /// ADR-0039 / V18-10): machine-readable usage reports. `method` is
    /// `usageText` (data is a string) or `usageReport` (data is an object or
    /// array). TUI converts both to a notification body (pretty JSON for
    /// reports); RPC and `--mode json` emit `usageReport` as its own
    /// `extension_ui_request` frame; print writes the text or one compact
    /// JSON line to controlled RawStdout. NullUi/subagents answer
    /// [`UiOutputError::UnsupportedOutput`] for `validate_only` and actual
    /// output alike. The default stays unsupported so a bridge must opt in.
    fn emit_structured(
        &self,
        _method: &str,
        _data: &Value,
        _validate_only: bool,
    ) -> Result<(), UiOutputError> {
        Err(UiOutputError::UnsupportedOutput)
    }

    /// `ui.hasOverlay` (rpi additive, ADR-0041 / V18-02): the current
    /// session's `{visible,capturing}` overlay state. Interactive returns the
    /// real state; RPC/NullUi and other non-interactive bridges return both
    /// `false` (never a bare boolean). The default keeps old/third-party
    /// bridges fail-closed.
    fn has_overlay(&self) -> HasOverlayState {
        HasOverlayState::default()
    }

    /// `onTerminalInput` (types.ts:144) — interactive mode only.
    fn on_terminal_input(&self, handler: TerminalInputHandler) -> Unsubscribe;

    /// `setStatus` (types.ts:147). `None` clears.
    fn set_status(&self, key: &str, text: Option<&str>);

    /// `setWorkingMessage` (types.ts:150). `None` restores the default.
    fn set_working_message(&self, message: Option<&str>);

    /// `setWorkingVisible` (types.ts:153).
    fn set_working_visible(&self, visible: bool);

    /// `setWorkingIndicator` (types.ts:163). `None` restores the default.
    fn set_working_indicator(&self, options: Option<WorkingIndicatorOptions>);

    /// `setHiddenThinkingLabel` (types.ts:166). `None` restores the default.
    fn set_hidden_thinking_label(&self, label: Option<&str>);

    /// `setWidget` (types.ts:169-174). `None` removes the widget.
    fn set_widget(
        &self,
        key: &str,
        content: Option<WidgetContent>,
        options: Option<ExtensionWidgetOptions>,
    );

    /// `setFooter` (types.ts:182-186). `None` restores the built-in footer.
    fn set_footer(&self, component: Option<ComponentTree>);

    /// `setHeader` (types.ts:189). `None` restores the built-in header.
    fn set_header(&self, component: Option<ComponentTree>);

    /// `setTitle` (types.ts:192).
    fn set_title(&self, title: &str);

    /// `custom` (types.ts:195-209): show a component with keyboard focus,
    /// resolving with its `done(result)` value (`None` = `undefined`).
    async fn custom(&self, component: ComponentTree, options: Option<Value>) -> Option<Value>;

    /// `pasteToEditor` (types.ts:212).
    fn paste_to_editor(&self, text: &str);

    /// `setEditorText` / `getEditorText` (types.ts:215-218).
    fn set_editor_text(&self, text: &str);
    fn get_editor_text(&self) -> String;

    /// `editor` (types.ts:221).
    async fn editor(&self, title: &str, prefill: Option<&str>) -> Option<String>;

    /// `addAutocompleteProvider` (types.ts:224). Opaque descriptor until W4.
    fn add_autocomplete_provider(&self, provider: Value);

    /// `setEditorComponent` / `getEditorComponent` (types.ts:259-262).
    fn set_editor_component(&self, component: Option<ComponentTree>);
    fn get_editor_component(&self) -> Option<ComponentTree>;

    /// `theme` getter (types.ts:265) — current theme JSON.
    fn theme(&self) -> Value;

    /// `getAllThemes` (types.ts:268).
    fn get_all_themes(&self) -> Vec<ThemeInfo>;

    /// `getTheme` (types.ts:271) — theme JSON without switching.
    fn get_theme(&self, name: &str) -> Option<Value>;

    /// `setTheme` (types.ts:274) — name or theme JSON.
    fn set_theme(&self, theme: Value) -> SetThemeResult;

    /// `getToolsExpanded` / `setToolsExpanded` (types.ts:277-280).
    fn get_tools_expanded(&self) -> bool;
    fn set_tools_expanded(&self, expanded: bool);

    // -- Interactive custom UI ABI (ADR-0024; V14-20 C0 protocol,
    //    V14-21 C1 native implementation) ---------------------------------

    /// Whether this bridge implements the interactive custom UI ABI
    /// (ADR-0024). The dispatch layer asks this **before** validating args,
    /// so a guest probe (R-U9.2) on a mode without an interactive UI
    /// (RPC/print/null) still gets `unknownMethod` instead of a misleading
    /// `invalidRequest`. Decorators forward it; only the TUI bridge answers
    /// `true` in v0.1.4.
    fn supports_interactive_ui(&self) -> bool {
        false
    }

    /// `ui.mountComponent` (R-U1.1 / R-U4): mount an interactive component
    /// (overlay or editor region) and return its handle. Non-blocking.
    ///
    /// `owner` is the calling extension's identity (the
    /// [`crate::bridges::NamespacedUiBridge`] namespace); the registry keeps
    /// one active slot per owner (R-U1.6). Host modes without an
    /// interactive UI (RPC/print/null) keep the default `unknownMethod`.
    async fn mount_component(
        &self,
        _owner: &str,
        _options: MountOptions,
    ) -> Result<ComponentHandle, InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.mountComponent"))
    }

    /// `ui.pollComponent` (R-U1.2): **blocking** wait for the next event of
    /// `handle` (the guest thread parks; the host runtime keeps running).
    async fn poll_component(
        &self,
        _owner: &str,
        _handle: ComponentHandle,
    ) -> Result<ComponentEvent, InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.pollComponent"))
    }

    /// `ui.renderComponent` (R-U1.3 / R-U3): replace the component frame and
    /// request a redraw (no-op when the frame exceeds the limits).
    fn render_component(
        &self,
        _owner: &str,
        _handle: ComponentHandle,
        _frame: ComponentFrame,
    ) -> Result<(), InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.renderComponent"))
    }

    /// `ui.setComponentHidden` (R-U4.3 / R-U4.4): collapse/expand and echo a
    /// `visibility` event.
    fn set_component_hidden(
        &self,
        _owner: &str,
        _handle: ComponentHandle,
        _hidden: bool,
    ) -> Result<(), InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.setComponentHidden"))
    }

    /// `ui.wakeComponent` (R-U5.2): wake a blocked `pollComponent` with a
    /// `render` event. C1 keeps the queue/`Notify` infrastructure but the
    /// method itself landed with C2 (native background threads + wasm tick).
    fn wake_component(
        &self,
        _owner: &str,
        _handle: ComponentHandle,
    ) -> Result<(), InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.wakeComponent"))
    }

    /// `ui.disposeComponent` (R-U1.4 / R-U6.4): guest-side unmount; repeated
    /// calls are idempotent no-ops.
    fn dispose_component(
        &self,
        _owner: &str,
        _handle: ComponentHandle,
    ) -> Result<(), InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.disposeComponent"))
    }

    /// `ui.editExternal` (R-U11, V14-23 C3): host external editor — pause the
    /// TUI, edit `text` in the configured external editor, return the edited
    /// text or `None` when the user cancelled (non-zero editor exit). No
    /// configuration / launch failure is a structured error that never
    /// blocks the TUI (R-U11.2); a bridge without an interactive UI keeps
    /// the `unknownMethod` default (R-U9.2 probe signal).
    async fn edit_external(
        &self,
        _owner: &str,
        _text: &str,
        _language: Option<&str>,
    ) -> Result<Option<String>, InteractiveUiError> {
        Err(interactive_ui_unsupported("ui.editExternal"))
    }

    /// Carrier-failure cleanup (V14-22 C2; R-U6.2): a guest died mid-component
    /// (wasm fuel exhaustion / trap), so the host force-unmounts whatever the
    /// owner has mounted without waiting for a protocol call the dead guest
    /// can no longer make. Returns the unmounted handle when one was active.
    ///
    /// This is a **host-internal** seam (not a wire method): the wasm carrier
    /// invokes it from the guest thread when `rpi_dispatch` traps. Bridges
    /// without interactive components keep the no-op default.
    fn abort_active_component(
        &self,
        _owner: &str,
        _reason: DisposeReason,
    ) -> Option<ComponentHandle> {
        None
    }

    /// Host-forced dispose with protocol delivery (R-U1.5; V14-23 C3):
    /// unlike [`UiBridge::abort_active_component`] the guest receives
    /// `dispose{reason}` and a bounded grace window to submit a final
    /// frame before the host force-unmounts. `owner` scopes the dispose to
    /// one extension's component (tool-abort path); `None` disposes the
    /// active component regardless of owner (session shutdown / extension
    /// unload paths, where every extension loses its UI access at once).
    /// Returns the disposed handle when a matching component was active.
    ///
    /// This is a **host-internal** seam (not a wire method): session
    /// lifecycle and tool-abort paths call it when the guest's ability to
    /// finish the component protocol is about to end. Bridges without
    /// interactive components keep the no-op default.
    fn begin_forced_dispose(
        &self,
        _owner: Option<&str>,
        _reason: DisposeReason,
    ) -> Option<ComponentHandle> {
        None
    }

    /// Identity of the no-op bridge: upstream computes
    /// `hasUI = uiContext !== noOpUIContext` (runner.ts:438-440), so the
    /// null bridge must be recognizable. Real bridges leave this false.
    fn is_noop(&self) -> bool {
        false
    }

    /// Downcast support for L0 built-in extensions that legitimately need
    /// the concrete bridge (the llama.cpp manager mounts its native TUI
    /// view through `InteractiveUiBridge`). Never useful across L1.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Default `unknownMethod` for the interactive UI ABI (R-U9.2 probe signal)
/// on hosts/modes that do not implement it (RPC/print/null bridges).
fn interactive_ui_unsupported(method: &str) -> InteractiveUiError {
    InteractiveUiError::new(
        InteractiveUiErrorKind::UnknownMethod,
        format!("{method}: interactive UI ABI is not supported by this host mode"),
    )
}

// ============================================================================
// Context actions (ExtensionContextActions / ExtensionCommandContextActions,
// types.ts:1612-1654)
// ============================================================================

/// `ContextUsage` (types.ts:287-293).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    /// Estimated context tokens; `None` right after compaction before the
    /// next LLM response.
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
}

/// `CompactOptions` (types.ts:295-299). The completion/error callbacks are
/// host-side closures (upstream `onComplete(result)` /
/// `onError(error)`).
#[derive(Clone, Default)]
pub struct CompactOptions {
    pub custom_instructions: Option<String>,
    pub on_complete: Option<Arc<dyn Fn(Value) + Send + Sync>>,
    pub on_error: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// `ExtensionContextActions` (types.ts:1612-1628 @ 4181f66) — session-bound context
/// methods behind `ctx.*`. Unbound methods fall back to the upstream
/// runner defaults (runner.ts:275-285).
#[async_trait::async_trait]
pub trait ContextActions: Send + Sync {
    /// Current model JSON (`Model` shape), `None` when unset.
    fn get_model(&self) -> Option<Value>;
    fn is_idle(&self) -> bool;
    fn is_project_trusted(&self) -> bool;
    fn get_signal(&self) -> Option<tokio_util::sync::CancellationToken>;
    fn abort(&self);
    fn has_pending_messages(&self) -> bool;
    /// Mode-specific shutdown (docs/extensions.md:1018-1034: interactive/rpc
    /// defer to idle; print is a no-op).
    fn shutdown(&self);
    fn get_context_usage(&self) -> Option<ContextUsage>;
    /// Fire-and-forget compaction trigger (agent-session.ts:2423-2433).
    fn compact(&self, options: CompactOptions);
    fn get_system_prompt(&self) -> String;
    /// `getSystemPromptOptions` (types.ts:1627) — `BuildSystemPromptOptions`
    /// JSON.
    fn get_system_prompt_options(&self) -> Value;
    // -- v0.11 additions (types.ts @ 4181f66) ------------------------------

    /// `getScopedModels` (types.ts:1649 @ 4181f66, runner.ts:706-709):
    /// read-only snapshot of the session's resolved model scope. Default
    /// empty when unbound (runner.ts:278).
    fn get_scoped_models(&self) -> Vec<crate::types::ScopedModel> {
        Vec::new()
    }

    /// `getSystemPromptSource` (resource-loader.ts:327-329, T24): resolved
    /// filesystem path of the system prompt source. Default `None`.
    fn get_system_prompt_source_path(&self) -> Option<String> {
        None
    }

    /// `getAppendSystemPromptSources` (resource-loader.ts:335-337, T24):
    /// resolved filesystem paths of append system prompt sources. Default
    /// empty.
    fn get_append_system_prompt_source_paths(&self) -> Vec<String> {
        Vec::new()
    }

    /// `ctx.sessionFile()` (rpi additive, ADR-0022): authoritative
    /// `{path, id}` of the current session — `path: null` for in-memory
    /// sessions. `None` when unbound (the caller falls back to its own
    /// derivation).
    fn get_session_file(&self) -> Option<crate::types::SessionFileInfo> {
        None
    }

    /// `ctx.sessionEntries` (rpi additive, ADR-0027): read-only `custom`
    /// entries of the active branch (root→leaf). `custom_type` filters by
    /// exact match; `limit` (already validated positive and capped by the
    /// dispatch layer at [`crate::types::SESSION_ENTRIES_MAX_LIMIT`]) keeps
    /// the filtered tail. Default empty — unbound hosts fail closed (`[]`).
    fn get_session_entries(
        &self,
        _custom_type: Option<&str>,
        _limit: Option<u64>,
    ) -> Vec<crate::types::SessionEntryInfo> {
        Vec::new()
    }

    /// `ctx.sessionToolResults` (rpi additive, ADR-0030): read-only
    /// `role:"toolResult"` entries of the active branch (root→leaf)
    /// filtered by exact `tool_name`. `limit` (already validated positive
    /// and capped by the dispatch layer at
    /// [`crate::types::SESSION_ENTRIES_MAX_LIMIT`]) keeps the filtered
    /// tail. The projection carries the six ADR-0030 fields only — `content`
    /// blocks never cross the boundary. Default empty — unbound hosts fail
    /// closed (`[]`).
    fn get_session_tool_results(
        &self,
        _tool_name: &str,
        _limit: Option<u64>,
    ) -> Vec<crate::types::SessionToolResultInfo> {
        Vec::new()
    }

    /// `ctx.sessionStats()` (rpi additive, ADR-0040 / V18-02): one absolute
    /// snapshot from a single `SessionManager` lock. `None` when no session
    /// is bound (the dispatch layer answers `null` so guests can
    /// feature-detect).
    fn session_stats(&self) -> Option<crate::types::SessionStatsSnapshot> {
        None
    }

    /// `ctx.sessionStats({countsOnly:true})` (rpi additive, ADR-0049
    /// decision 8 / V19-07): identity plus counts, answered in O(1) by a
    /// host that implements it. `None` when unbound or not implemented; the
    /// dispatch layer then falls back to the full snapshot so an old host
    /// stays compatible (`rpiAbi` unchanged).
    fn session_counts(&self) -> Option<crate::types::SessionCountsSnapshot> {
        None
    }
}

/// `withSession` callback (types.ts:358): receives the
/// [`ReplacedSessionContext`] of the replacement session.
pub type WithSessionFn =
    Arc<dyn Fn(ReplacedSessionContext) -> BoxFuture<'static, ()> + Send + Sync>;

/// `navigateTree` options (types.ts:368-371).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavigateTreeOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summarize: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_instructions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// `ExtensionCommandContextActions` (types.ts:1630-1654): session-control
/// methods only safe in user-initiated command handlers. `newSession`'s
/// `setup` callback is not representable across the host boundary (it
/// receives a rpi `SessionManager`) — v1 deviation: use `with_session`.
/// Unbound methods return the upstream defaults (runner.ts:421-427):
/// `{cancelled: false}` / no-op.
#[async_trait::async_trait]
pub trait CommandContextActions: Send + Sync {
    async fn wait_for_idle(&self);
    /// Returns `cancelled`.
    async fn new_session(
        &self,
        parent_session: Option<String>,
        with_session: Option<WithSessionFn>,
    ) -> bool;
    /// `position`: `"before" | "at"`; `"at"` = clone. Returns `cancelled`.
    async fn fork(
        &self,
        entry_id: &str,
        position: Option<String>,
        with_session: Option<WithSessionFn>,
    ) -> bool;
    /// Returns `cancelled`.
    async fn navigate_tree(&self, target_id: &str, options: NavigateTreeOptions) -> bool;
    /// Returns `cancelled`.
    async fn switch_session(&self, session_path: &str, with_session: Option<WithSessionFn>)
    -> bool;
    async fn reload(&self);
}

// ============================================================================
// Shared runtime (ExtensionRuntime, types.ts:1566-1660)
// ============================================================================

/// Default stale message (loader.ts:202-204 / runner.ts:540).
pub const DEFAULT_STALE_MESSAGE: &str = "This extension ctx is stale after session replacement or reload. Do not use a captured rpi or command ctx after ctx.newSession(), ctx.fork(), ctx.switchSession(), or ctx.reload(). For newSession, fork, and switchSession, move post-replacement work into withSession and use the ctx passed to withSession. For reload, do not use the old ctx after await ctx.reload().";

/// Message of the throwing action stubs (loader.ts:171-173).
pub const NOT_INITIALIZED_MESSAGE: &str =
    "Extension runtime not initialized. Action methods cannot be called during extension loading.";

/// A provider registration queued before the host bound actions
/// (`pendingProviderRegistrations`, types.ts:1573).
#[derive(Debug, Clone)]
pub struct PendingProviderRegistration {
    pub name: String,
    /// `ProviderConfig` JSON.
    pub config: Value,
    pub extension_path: String,
}

/// A native-provider registration queued before bind
/// (`pendingNativeProviderRegistrations`, types.ts:1575).
pub struct PendingNativeProviderRegistration {
    pub provider: Arc<dyn rpi_ai::models::Provider>,
    pub extension_path: String,
}

/// A virtual-model registration queued before bind
/// (`pendingVirtualModelRegistrations`, types.ts:1577-1579).
#[derive(Clone)]
pub struct PendingVirtualModelRegistration {
    /// `VirtualModelDefinition` JSON without `route`.
    pub definition: Value,
    /// Host→extension route callback (`virtual-models.ts:84-102`).
    pub route: crate::types::VirtualModelRouteFn,
    pub extension_path: String,
}

/// A usage-provider registration queued before bind (V16-05 FR-A R5;
/// rpi-own). The registration flushes through
/// `HostActions::usage_register` on `bindCore`.
#[derive(Debug, Clone)]
pub struct PendingUsageRegistration {
    pub provider: String,
    pub script_path: String,
    pub extension_path: String,
}

/// Shared state created by the loader, bound by the host
/// (`ExtensionRuntime`, types.ts:1660 = state + actions). Cloning shares the
/// underlying state (the upstream runtime is a single mutable object every
/// extension API references).
#[derive(Clone)]
pub struct ExtensionRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    flag_values: RwLock<HashMap<String, FlagValue>>,
    pending_provider_registrations: RwLock<Vec<PendingProviderRegistration>>,
    pending_native_provider_registrations: RwLock<Vec<PendingNativeProviderRegistration>>,
    pending_virtual_model_registrations: RwLock<Vec<PendingVirtualModelRegistration>>,
    pending_usage_registrations: RwLock<Vec<PendingUsageRegistration>>,
    /// Namespaces whose tools are still coming (`runtime.pendingNamespaces`,
    /// types.ts:2238-2239 at Pi v1.10.0), keyed by namespace name with a
    /// monotonic generation for race-free cleanup.
    pending_namespaces: RwLock<HashMap<String, (u64, PendingNamespace)>>,
    next_pending_namespace_generation: AtomicU64,
    stale_message: RwLock<Option<String>>,
    actions: RwLock<Option<Arc<dyn HostActions>>>,
    context_actions: RwLock<Option<Arc<dyn ContextActions>>>,
    command_actions: RwLock<Option<Arc<dyn CommandContextActions>>>,
    ui_bridge: RwLock<Option<Arc<dyn UiBridge>>>,
    mcp_servers: Arc<std::sync::Mutex<crate::types::McpServerRegistry>>,
    mode: RwLock<ExtensionMode>,
    event_bus: EventBus,
    throttled: SharedThrottleRegistry,
    /// Tracked event-bus subscriptions that are auto-unsubscribed on
    /// `invalidate()` (6ca423447, loader.ts:179-180). Keyed by a monotonically
    /// increasing ID so the returned wrapper can remove itself on early
    /// unsubscribe without scanning closures. Uses `Mutex` because
    /// `Unsubscribe` (`Box<dyn FnOnce + Send>`) is not `Sync`.
    event_bus_unsubscribers: std::sync::Mutex<HashMap<u64, Unsubscribe>>,
    next_bus_subscription_id: AtomicU64,
}

impl Default for ExtensionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionRuntime {
    /// `createExtensionRuntime` (loader.ts:170-223): actions/UI unbound,
    /// mode defaults to `"print"` (runner.ts:270).
    pub fn new() -> Self {
        ExtensionRuntime {
            inner: Arc::new(RuntimeInner {
                flag_values: RwLock::new(HashMap::new()),
                pending_provider_registrations: RwLock::new(Vec::new()),
                pending_native_provider_registrations: RwLock::new(Vec::new()),
                pending_virtual_model_registrations: RwLock::new(Vec::new()),
                pending_usage_registrations: RwLock::new(Vec::new()),
                pending_namespaces: RwLock::new(HashMap::new()),
                next_pending_namespace_generation: AtomicU64::new(0),
                stale_message: RwLock::new(None),
                actions: RwLock::new(None),
                context_actions: RwLock::new(None),
                command_actions: RwLock::new(None),
                ui_bridge: RwLock::new(None),
                mcp_servers: Arc::new(std::sync::Mutex::new(
                    crate::types::McpServerRegistry::default(),
                )),
                mode: RwLock::new(ExtensionMode::Print),
                event_bus: EventBus::new(),
                throttled: Arc::new(Mutex::new(HashMap::new())),
                event_bus_unsubscribers: std::sync::Mutex::new(HashMap::new()),
                next_bus_subscription_id: AtomicU64::new(0),
            }),
        }
    }

    pub(crate) fn throttle_registry(&self) -> SharedThrottleRegistry {
        Arc::clone(&self.inner.throttled)
    }

    pub(crate) fn clear_throttle_slot(&self, key: &ThrottleKey) {
        self.inner
            .throttled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(key);
    }

    /// `runtime.mcpServers` (loader.ts:440-492): the extension-registered
    /// MCP server registry (V16-08 FR-E).
    pub fn mcp_servers(&self) -> Arc<std::sync::Mutex<crate::types::McpServerRegistry>> {
        self.inner.mcp_servers.clone()
    }

    /// `assertActive` (loader.ts:175-179).
    pub fn assert_active(&self) -> Result<(), ExtError> {
        match read(&self.inner.stale_message).clone() {
            Some(message) => Err(ExtError::Stale(message)),
            None => Ok(()),
        }
    }

    /// `invalidate` (loader.ts:201-205 after 6ca423447): first message wins,
    /// then unsubscribe all tracked event-bus subscriptions to prevent leaks.
    pub fn invalidate(&self, message: Option<String>) {
        let mut stale = write(&self.inner.stale_message);
        if stale.is_some() {
            return;
        }
        *stale = Some(message.unwrap_or_else(|| DEFAULT_STALE_MESSAGE.to_owned()));
        drop(stale);
        // 6ca423447: drain and fire tracked unsubscribers so stale extension
        // contexts can't keep receiving bus events from the new runtime.
        let unsubscribers = std::mem::take(
            &mut *self
                .inner
                .event_bus_unsubscribers
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for (_, unsubscribe) in unsubscribers {
            unsubscribe();
        }
    }

    pub fn is_stale(&self) -> bool {
        read(&self.inner.stale_message).is_some()
    }

    /// `trackEventBusSubscription` (loader.ts:207-216 after 6ca423447):
    /// wrap an unsubscribe closure so it is retained until `invalidate()`.
    /// Calling the returned closure early removes it from the tracking set
    /// and fires the inner unsubscribe, making it idempotent.
    pub fn track_event_bus_subscription(&self, unsubscribe: Unsubscribe) -> Unsubscribe {
        let id = self
            .inner
            .next_bus_subscription_id
            .fetch_add(1, Ordering::Relaxed);
        self.inner
            .event_bus_unsubscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, unsubscribe);
        let inner = self.inner.clone();
        let removed = Arc::new(AtomicBool::new(false));
        let removed_clone = removed.clone();
        Box::new(move || {
            if removed_clone.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(unsub) = inner
                .event_bus_unsubscribers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id)
            {
                unsub();
            }
        })
    }

    // -- flag values (types.ts:1571) ----------------------------------------

    pub fn flag_values(&self) -> HashMap<String, FlagValue> {
        read(&self.inner.flag_values).clone()
    }

    pub fn get_flag_value(&self, name: &str) -> Option<FlagValue> {
        read(&self.inner.flag_values).get(name).cloned()
    }

    pub fn set_flag_value(&self, name: &str, value: FlagValue) {
        write(&self.inner.flag_values).insert(name.to_owned(), value);
    }

    /// Set the registration default when no value exists (loader.ts:280-282).
    pub fn set_flag_default(&self, name: &str, default: FlagValue) {
        let mut values = write(&self.inner.flag_values);
        values.entry(name.to_owned()).or_insert(default);
    }

    // -- provider registration queue (loader.ts:208-219) --------------------

    /// Pre-bind: queue the registration. Post-bind: direct call; a failure
    /// surfaces as `Err` for the caller (the API layer) to report.
    pub async fn register_provider(
        &self,
        name: &str,
        config: Value,
        extension_path: &str,
    ) -> Result<(), String> {
        if let Some(actions) = self.actions() {
            return actions.register_provider(name, config).await;
        }
        write(&self.inner.pending_provider_registrations).push(PendingProviderRegistration {
            name: name.to_owned(),
            config,
            extension_path: extension_path.to_owned(),
        });
        Ok(())
    }

    /// Native-provider overload (loader.ts:374-382): same queue-then-direct
    /// pattern as [`Self::register_provider`].
    pub async fn register_native_provider(
        &self,
        provider: Arc<dyn rpi_ai::models::Provider>,
        extension_path: &str,
    ) -> Result<(), String> {
        if let Some(actions) = self.actions() {
            return actions.register_native_provider(provider).await;
        }
        write(&self.inner.pending_native_provider_registrations).push(
            PendingNativeProviderRegistration {
                provider,
                extension_path: extension_path.to_owned(),
            },
        );
        Ok(())
    }

    /// Pre-bind: drop queued registrations for `name` (loader.ts:214-219).
    /// Post-bind: direct call (runner.ts:401-407).
    pub async fn unregister_provider(&self, name: &str) {
        if let Some(actions) = self.actions() {
            actions.unregister_provider(name).await;
            return;
        }
        write(&self.inner.pending_provider_registrations)
            .retain(|registration| registration.name != name);
        write(&self.inner.pending_native_provider_registrations)
            .retain(|registration| registration.provider.id() != name);
    }

    /// Queued registrations, drained by the host on bind (runner.ts:350-366).
    pub fn take_pending_provider_registrations(&self) -> Vec<PendingProviderRegistration> {
        std::mem::take(&mut *write(&self.inner.pending_provider_registrations))
    }

    /// Queued native registrations, drained on bind (runner.ts:367-383).
    pub fn take_pending_native_provider_registrations(
        &self,
    ) -> Vec<PendingNativeProviderRegistration> {
        std::mem::take(&mut *write(
            &self.inner.pending_native_provider_registrations,
        ))
    }

    // -- virtual-model registration queue (loader.ts:225-231) --------------

    /// Pre-bind: queue the registration. Post-bind: direct call through the
    /// bound actions (runner.ts:497-513).
    pub async fn register_virtual_model(
        &self,
        definition: Value,
        route: crate::types::VirtualModelRouteFn,
        extension_path: &str,
    ) -> Result<(), String> {
        if let Some(actions) = self.actions() {
            return actions.register_virtual_model(definition, route).await;
        }
        write(&self.inner.pending_virtual_model_registrations).push(
            PendingVirtualModelRegistration {
                definition,
                route,
                extension_path: extension_path.to_owned(),
            },
        );
        Ok(())
    }

    /// Pre-bind: drop queued registrations for the provider/id pair
    /// (loader.ts:228-231). Post-bind: direct call (runner.ts:538-542).
    pub async fn unregister_virtual_model(&self, provider: &str, id: &str) {
        if let Some(actions) = self.actions() {
            actions.unregister_virtual_model(provider, id).await;
            return;
        }
        write(&self.inner.pending_virtual_model_registrations).retain(|registration| {
            let definition = &registration.definition;
            definition.get("provider").and_then(Value::as_str) != Some(provider)
                || definition.get("id").and_then(Value::as_str) != Some(id)
        });
    }

    /// Queued virtual-model registrations, drained on bind
    /// (runner.ts:497-513).
    pub fn take_pending_virtual_model_registrations(&self) -> Vec<PendingVirtualModelRegistration> {
        std::mem::take(&mut *write(&self.inner.pending_virtual_model_registrations))
    }

    // -- usage-provider registration queue (V16-05 FR-A R5) ----------------

    /// Pre-bind: queue the usage-provider registration. Post-bind: direct
    /// call through the bound actions.
    pub fn usage_register(
        &self,
        provider: &str,
        script_path: &str,
        extension_path: &str,
    ) -> Result<(), String> {
        if let Some(actions) = self.actions() {
            return actions.usage_register(provider, script_path);
        }
        write(&self.inner.pending_usage_registrations).push(PendingUsageRegistration {
            provider: provider.to_owned(),
            script_path: script_path.to_owned(),
            extension_path: extension_path.to_owned(),
        });
        Ok(())
    }

    /// Queued usage-provider registrations, drained on bind.
    pub fn take_pending_usage_registrations(&self) -> Vec<PendingUsageRegistration> {
        std::mem::take(&mut *write(&self.inner.pending_usage_registrations))
    }

    // -- pending namespaces (loader.ts:455-470 at Pi v1.10.0) ---------------

    /// `runtime.pendingNamespaces.set(...)` (loader.ts:455-465): a later
    /// declaration of the name replaces the earlier one; its end is the later
    /// one's. Cleanup checks the generation so a slow settle cannot remove a
    /// newer registration.
    pub fn register_pending_namespace(
        &self,
        namespace: crate::types::ToolNamespace,
        ready: PendingNamespaceReady,
    ) {
        let generation = self
            .inner
            .next_pending_namespace_generation
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let name = namespace.name.clone();
        write(&self.inner.pending_namespaces).insert(
            name.clone(),
            (
                generation,
                PendingNamespace {
                    namespace,
                    ready: ready.clone(),
                },
            ),
        );
        let inner = self.inner.clone();
        let cleanup = async move {
            let _ = ready.await;
            let mut entries = write(&inner.pending_namespaces);
            if entries
                .get(&name)
                .is_some_and(|(current, _)| *current == generation)
            {
                entries.remove(&name);
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(cleanup);
        }
    }

    /// `runtime.pendingNamespaces.values()` (loader.ts:467-469).
    pub fn get_pending_namespaces(&self) -> Vec<PendingNamespace> {
        read(&self.inner.pending_namespaces)
            .values()
            .map(|(_, entry)| entry.clone())
            .collect()
    }

    // -- host binding (bindCore / setUIContext slots) ------------------------

    pub fn actions(&self) -> Option<Arc<dyn HostActions>> {
        read(&self.inner.actions).clone()
    }

    /// Context actions (`ExtensionContextActions` slot, bound by the
    /// session-side bridge).
    pub fn context_actions(&self) -> Option<Arc<dyn ContextActions>> {
        read(&self.inner.context_actions).clone()
    }

    pub fn set_context_actions(&self, actions: Option<Arc<dyn ContextActions>>) {
        *write(&self.inner.context_actions) = actions;
    }

    /// Command-context actions (`bindCommandContext`, runner.ts:410-427).
    pub fn command_actions(&self) -> Option<Arc<dyn CommandContextActions>> {
        read(&self.inner.command_actions).clone()
    }

    pub fn set_command_actions(&self, actions: Option<Arc<dyn CommandContextActions>>) {
        *write(&self.inner.command_actions) = actions;
    }

    pub fn bind_actions(&self, actions: Arc<dyn HostActions>) {
        *write(&self.inner.actions) = Some(actions);
    }

    pub fn ui_bridge(&self) -> Option<Arc<dyn UiBridge>> {
        read(&self.inner.ui_bridge).clone()
    }

    /// `setUIContext` (runner.ts:429-432). `None` restores the no-UI state.
    pub fn set_ui_bridge(&self, ui_bridge: Option<Arc<dyn UiBridge>>, mode: ExtensionMode) {
        *write(&self.inner.ui_bridge) = ui_bridge;
        *write(&self.inner.mode) = mode;
    }

    /// Drop the bridge, keep the mode (dispose paths).
    pub fn clear_ui_bridge(&self) {
        *write(&self.inner.ui_bridge) = None;
    }

    pub fn mode(&self) -> ExtensionMode {
        *read(&self.inner.mode)
    }

    /// `hasUI` (runner.ts:438-440): a real (non-null) bridge is bound.
    pub fn has_ui(&self) -> bool {
        read(&self.inner.ui_bridge)
            .as_ref()
            .is_some_and(|bridge| !bridge.is_noop())
    }

    pub fn event_bus(&self) -> EventBus {
        self.inner.event_bus.clone()
    }

    /// Action access for [`ExtensionApi`] methods — the throwing stub
    /// (loader.ts:171-173).
    pub fn require_actions(&self) -> Result<Arc<dyn HostActions>, ExtError> {
        self.actions()
            .ok_or_else(|| ExtError::Unbound(NOT_INITIALIZED_MESSAGE.to_owned()))
    }
}

// ============================================================================
// Extension context (ExtensionContext, types.ts:306-341) — W1 subset
// ============================================================================

/// Context passed to event handlers and tool execution (`ExtensionContext`,
/// types.ts:306-341). Session-bound methods delegate to the bound
/// [`ContextActions`]; unbound they return the upstream runner defaults
/// (runner.ts:275-285). Every accessor asserts active first, mirroring the
/// guarded getters of `createContext()` (runner.ts:665-738).
#[derive(Clone)]
pub struct ExtensionContext {
    runtime: ExtensionRuntime,
    cwd: String,
    /// The owning extension's identity, when the context is known to belong
    /// to exactly one extension (`ExtensionApi::context()`; TE11 FR-E.1).
    /// Namespaces `setWidget` keys via [`crate::bridges::NamespacedUiBridge`]
    /// so extensions cannot collide on widget keys. Host-level contexts
    /// (runner-core event dispatch, which serves whichever extension
    /// registered the handler) stay `None` and keep raw keys.
    extension_id: Option<String>,
    /// `before_agent_start` chains system-prompt replacements and exposes
    /// the current value through `ctx.getSystemPrompt()`
    /// (runner.ts:1075-1082).
    system_prompt_override: Option<Arc<RwLock<String>>>,
    /// `createToolContext` binding (runner.ts:952-980 @ b4afdddf): set for a
    /// tool's execution context; `ctx.executeTool()` is only available then.
    /// The signal is the calling tool's default signal.
    tool_call: Option<ToolCallBinding>,
}

/// The calling tool's execution binding carried by [`ExtensionContext`].
#[derive(Clone)]
pub(crate) struct ToolCallBinding {
    pub tool_call_id: String,
    pub signal: CancellationToken,
}

impl ExtensionContext {
    pub(crate) fn new(runtime: ExtensionRuntime, cwd: String) -> Self {
        ExtensionContext {
            runtime,
            cwd,
            extension_id: None,
            system_prompt_override: None,
            tool_call: None,
        }
    }

    /// Context bound to one tool execution (`createToolContext`,
    /// runner.ts:952-980 @ b4afdddf): the calling id and signal back
    /// `ctx.executeTool()` (V16-06 FR-E).
    pub(crate) fn for_tool(
        runtime: ExtensionRuntime,
        cwd: String,
        tool_call_id: String,
        signal: CancellationToken,
    ) -> Self {
        ExtensionContext {
            runtime,
            cwd,
            extension_id: None,
            system_prompt_override: None,
            tool_call: Some(ToolCallBinding {
                tool_call_id,
                signal,
            }),
        }
    }

    /// Context bound to one extension's identity (TE11 FR-E.1): `ui()`
    /// returns a widget-key-namespaced view of the shared bridge.
    pub(crate) fn for_extension(
        runtime: ExtensionRuntime,
        cwd: String,
        extension_id: String,
    ) -> Self {
        ExtensionContext {
            runtime,
            cwd,
            extension_id: Some(extension_id),
            system_prompt_override: None,
            tool_call: None,
        }
    }

    /// Context with the `getSystemPrompt` override (runner.ts:1079-1082).
    pub(crate) fn with_system_prompt_override(
        runtime: ExtensionRuntime,
        cwd: String,
        current: Arc<RwLock<String>>,
    ) -> Self {
        ExtensionContext {
            runtime,
            cwd,
            extension_id: None,
            system_prompt_override: Some(current),
            tool_call: None,
        }
    }

    fn context_actions(&self) -> Result<Option<Arc<dyn ContextActions>>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.context_actions())
    }

    pub fn runtime(&self) -> ExtensionRuntime {
        self.runtime.clone()
    }

    /// `ctx.executeTool(name, args, options?)` (types.ts:390-394 @
    /// b4afdddf; V16-06 FR-E): run another tool through the same
    /// validation, hooks, and permission checks as model-issued calls. Only
    /// available while a tool executes; tool failures come back as
    /// `is_error: true` outcomes.
    pub async fn execute_tool(
        &self,
        name: &str,
        args: Value,
        options: Option<ExecuteToolOptions>,
    ) -> Result<ExecuteToolOutcome, ExtError> {
        self.runtime.assert_active()?;
        let binding = self.tool_call.as_ref().ok_or_else(|| {
            ExtError::Call("ctx.executeTool() is only available while a tool executes".to_owned())
        })?;
        let mut options = options.unwrap_or_default();
        if options.signal.is_none() {
            options.signal = Some(binding.signal.clone());
        }
        self.runtime
            .require_actions()?
            .execute_tool(&binding.tool_call_id, name, args, Some(options))
            .await
    }

    /// `ctx.mode` (runner.ts:673-676).
    pub fn mode(&self) -> Result<ExtensionMode, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.mode())
    }

    /// `ctx.hasUI` (runner.ts:677-680).
    pub fn has_ui(&self) -> Result<bool, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.has_ui())
    }

    /// `ctx.cwd` (runner.ts:681-684).
    pub fn cwd(&self) -> Result<&str, ExtError> {
        self.runtime.assert_active()?;
        Ok(&self.cwd)
    }

    /// `ctx.ui` (runner.ts:669-672). Upstream defaults to `noOpUIContext`
    /// rather than throwing (runner.ts:269), so an unbound slot yields a
    /// shared [`crate::bridges::NullUiBridge`]. Extension-bound contexts
    /// (TE11 FR-E.1) get a [`crate::bridges::NamespacedUiBridge`] view so
    /// `setWidget` keys cannot collide across extensions.
    pub fn ui(&self) -> Result<Arc<dyn UiBridge>, ExtError> {
        self.runtime.assert_active()?;
        let bridge: Arc<dyn UiBridge> = self
            .runtime
            .ui_bridge()
            .unwrap_or_else(|| crate::bridges::NullUiBridge::shared());
        Ok(match &self.extension_id {
            Some(namespace) => Arc::new(crate::bridges::NamespacedUiBridge::new(
                bridge,
                namespace.clone(),
            )),
            None => bridge,
        })
    }

    /// `pi.events` — tracked bus wrapper (6ca423447). Enforces `assertActive`
    /// and auto-unsubscribes on `invalidate()`. During a factory the
    /// subscriptions are additionally retained by the load transaction
    /// (FR-F rollback).
    pub fn events(&self) -> TrackedEventBus {
        TrackedEventBus::new(self.runtime.event_bus(), self.runtime.clone())
    }

    // -- session-bound accessors (types.ts:324-341; defaults runner.ts:275-285)

    /// `ctx.model` (runner.ts:693-696) — current model JSON.
    pub fn model(&self) -> Result<Option<Value>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.get_model()))
    }

    /// `ctx.isIdle()` — default true when unbound (runner.ts:276).
    pub fn is_idle(&self) -> Result<bool, ExtError> {
        Ok(self
            .context_actions()?
            .is_none_or(|actions| actions.is_idle()))
    }

    /// `ctx.isProjectTrusted()` — default true when unbound.
    pub fn is_project_trusted(&self) -> Result<bool, ExtError> {
        Ok(self
            .context_actions()?
            .is_none_or(|actions| actions.is_project_trusted()))
    }

    /// `ctx.signal` (runner.ts:711-713) — `None` when idle/unbound.
    pub fn signal(&self) -> Result<Option<tokio_util::sync::CancellationToken>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.get_signal()))
    }

    /// `ctx.abort()` (runner.ts:713-716).
    pub fn abort(&self) -> Result<(), ExtError> {
        if let Some(actions) = self.context_actions()? {
            actions.abort();
        }
        Ok(())
    }

    /// `ctx.hasPendingMessages()` — default false when unbound.
    pub fn has_pending_messages(&self) -> Result<bool, ExtError> {
        Ok(self
            .context_actions()?
            .is_some_and(|actions| actions.has_pending_messages()))
    }

    /// `ctx.shutdown()` (mode-specific behavior rides the bound handler).
    pub fn shutdown(&self) -> Result<(), ExtError> {
        if let Some(actions) = self.context_actions()? {
            actions.shutdown();
        }
        Ok(())
    }

    /// `ctx.getContextUsage()` — default `None` when unbound.
    pub fn get_context_usage(&self) -> Result<Option<ContextUsage>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.get_context_usage()))
    }

    /// `ctx.compact(options?)` — fire-and-forget
    /// (agent-session.ts:2423-2433); no-op when unbound.
    pub fn compact(&self, options: CompactOptions) -> Result<(), ExtError> {
        if let Some(actions) = self.context_actions()? {
            actions.compact(options);
        }
        Ok(())
    }

    /// `ctx.getSystemPrompt()`. During `before_agent_start` this reflects
    /// the chained per-turn replacement (runner.ts:1079-1082); otherwise the
    /// session's effective prompt. Default "" when unbound.
    pub fn get_system_prompt(&self) -> Result<String, ExtError> {
        self.runtime.assert_active()?;
        if let Some(override_) = &self.system_prompt_override {
            return Ok(read(override_).clone());
        }
        Ok(self
            .runtime
            .context_actions()
            .map_or_else(String::new, |actions| actions.get_system_prompt()))
    }

    /// `ctx.scopedModels` (runner.ts:706-709 @ 4181f66) — read-only snapshot
    /// of the resolved model scope. Default empty when unbound.
    pub fn scoped_models(&self) -> Result<Vec<crate::types::ScopedModel>, ExtError> {
        Ok(self
            .context_actions()?
            .map(|actions| actions.get_scoped_models())
            .unwrap_or_default())
    }

    /// `ctx.getSystemPromptSource()` — resolved filesystem path
    /// (resource-loader.ts:327-329, T24). Default `None`.
    pub fn get_system_prompt_source(&self) -> Result<Option<String>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.get_system_prompt_source_path()))
    }

    /// `ctx.getAppendSystemPromptSources()` — resolved filesystem paths
    /// (resource-loader.ts:335-337, T24). Default empty.
    pub fn get_append_system_prompt_sources(&self) -> Result<Vec<String>, ExtError> {
        Ok(self
            .context_actions()?
            .map(|actions| actions.get_append_system_prompt_source_paths())
            .unwrap_or_default())
    }

    /// Evaluate a tool's `reachesTools(input)` declaration (see
    /// [`HostActions::tool_reaches`]). Unbound/legacy action sets answer
    /// `None`.
    pub fn tool_reaches(&self, name: &str, input: Value) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.tool_reaches(name, input))
    }

    /// `ctx.sessionFile()` (rpi additive, ADR-0022) — authoritative
    /// `{path, id}` of the current session; `path: null` for in-memory
    /// sessions. Default `None` when unbound.
    pub fn session_file(&self) -> Result<Option<crate::types::SessionFileInfo>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.get_session_file()))
    }

    /// `ctx.sessionEntries` (rpi additive, ADR-0027) — read-only `custom`
    /// entries of the active branch (root→leaf order), filtered by exact
    /// `customType` and tail-limited by `limit`. Default empty when
    /// unbound (fail-closed `[]`).
    pub fn session_entries(
        &self,
        custom_type: Option<&str>,
        limit: Option<u64>,
    ) -> Result<Vec<crate::types::SessionEntryInfo>, ExtError> {
        Ok(self
            .context_actions()?
            .map(|actions| actions.get_session_entries(custom_type, limit))
            .unwrap_or_default())
    }

    /// `ctx.sessionToolResults` (rpi additive, ADR-0030) — read-only
    /// `role:"toolResult"` entries of the active branch (root→leaf
    /// order), filtered by exact `toolName` and tail-limited by `limit`;
    /// the six-field projection never carries `content` blocks. Default
    /// empty when unbound (fail-closed `[]`).
    pub fn session_tool_results(
        &self,
        tool_name: &str,
        limit: Option<u64>,
    ) -> Result<Vec<crate::types::SessionToolResultInfo>, ExtError> {
        Ok(self
            .context_actions()?
            .map(|actions| actions.get_session_tool_results(tool_name, limit))
            .unwrap_or_default())
    }

    /// `ctx.sessionStats()` (rpi additive, ADR-0040 / V18-02) — the host's
    /// absolute session snapshot. `None` when unbound (wire `null`, so
    /// guests can feature-detect like `ctx.sessionFile`).
    pub fn session_stats(&self) -> Result<Option<crate::types::SessionStatsSnapshot>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.session_stats()))
    }

    /// `ctx.sessionStats({countsOnly:true})` — the O(1) identity + counts
    /// probe. `None` when the host does not implement it (the dispatch layer
    /// falls back to the full snapshot) or is unbound.
    pub fn session_counts(&self) -> Result<Option<crate::types::SessionCountsSnapshot>, ExtError> {
        Ok(self
            .context_actions()?
            .and_then(|actions| actions.session_counts()))
    }
}

// ============================================================================
// Command / replaced-session contexts (types.ts:347-398)
// ============================================================================

/// `ExtensionCommandContext` (types.ts:347-381) — base context plus
/// session-control methods for command handlers. Unbound methods return the
/// upstream defaults (runner.ts:421-427).
#[derive(Clone)]
pub struct ExtensionCommandContext {
    base: ExtensionContext,
}

impl ExtensionCommandContext {
    pub(crate) fn new(base: ExtensionContext) -> Self {
        ExtensionCommandContext { base }
    }

    /// The base event-handler context.
    pub fn base(&self) -> &ExtensionContext {
        &self.base
    }

    fn command_actions(&self) -> Result<Option<Arc<dyn CommandContextActions>>, ExtError> {
        self.base.runtime.assert_active()?;
        Ok(self.base.runtime.command_actions())
    }

    /// `getSystemPromptOptions` (types.ts:349). Default `{cwd}` when
    /// unbound (runner.ts:285, 347).
    pub fn get_system_prompt_options(&self) -> Result<Value, ExtError> {
        Ok(self
            .base
            .runtime
            .context_actions()
            .map(|actions| actions.get_system_prompt_options())
            .unwrap_or_else(|| serde_json::json!({ "cwd": self.base.cwd })))
    }

    pub async fn wait_for_idle(&self) -> Result<(), ExtError> {
        if let Some(actions) = self.command_actions()? {
            actions.wait_for_idle().await;
        }
        Ok(())
    }

    /// `newSession` (types.ts:355-359). Returns `cancelled`.
    pub async fn new_session(
        &self,
        parent_session: Option<String>,
        with_session: Option<WithSessionFn>,
    ) -> Result<bool, ExtError> {
        match self.command_actions()? {
            Some(actions) => Ok(actions.new_session(parent_session, with_session).await),
            None => Ok(false),
        }
    }

    /// `fork` (types.ts:362-365). `position`: `"before" | "at"`. Returns
    /// `cancelled`.
    pub async fn fork(
        &self,
        entry_id: &str,
        position: Option<String>,
        with_session: Option<WithSessionFn>,
    ) -> Result<bool, ExtError> {
        match self.command_actions()? {
            Some(actions) => Ok(actions.fork(entry_id, position, with_session).await),
            None => Ok(false),
        }
    }

    /// `navigateTree` (types.ts:368-371). Returns `cancelled`.
    pub async fn navigate_tree(
        &self,
        target_id: &str,
        options: NavigateTreeOptions,
    ) -> Result<bool, ExtError> {
        match self.command_actions()? {
            Some(actions) => Ok(actions.navigate_tree(target_id, options).await),
            None => Ok(false),
        }
    }

    /// `switchSession` (types.ts:374-377). Returns `cancelled`.
    pub async fn switch_session(
        &self,
        session_path: &str,
        with_session: Option<WithSessionFn>,
    ) -> Result<bool, ExtError> {
        match self.command_actions()? {
            Some(actions) => Ok(actions.switch_session(session_path, with_session).await),
            None => Ok(false),
        }
    }

    /// `reload` (types.ts:380).
    pub async fn reload(&self) -> Result<(), ExtError> {
        if let Some(actions) = self.command_actions()? {
            actions.reload().await;
        }
        Ok(())
    }
}

impl std::ops::Deref for ExtensionCommandContext {
    type Target = ExtensionContext;
    fn deref(&self) -> &ExtensionContext {
        &self.base
    }
}

/// `ReplacedSessionContext` (types.ts:388-398): a command-capable context
/// bound to the replacement session, plus `sendMessage`/`sendUserMessage`
/// routing into the NEW session's bound actions (agent-session.ts:3304-3312).
pub struct ReplacedSessionContext {
    command_context: ExtensionCommandContext,
    runtime: ExtensionRuntime,
}

impl ReplacedSessionContext {
    /// Built by the rpi side after a session replacement (the new
    /// session's command context + runtime).
    pub fn new(command_context: ExtensionCommandContext, runtime: ExtensionRuntime) -> Self {
        ReplacedSessionContext {
            command_context,
            runtime,
        }
    }

    pub fn command_context(&self) -> &ExtensionCommandContext {
        &self.command_context
    }

    /// `sendMessage` on the replacement session (types.ts:389-392).
    pub fn send_message(
        &self,
        message: Value,
        options: Option<SendMessageOptions>,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .send_message(message, options);
        Ok(())
    }

    /// `sendUserMessage` on the replacement session (types.ts:394-397).
    pub fn send_user_message(
        &self,
        content: Value,
        options: Option<SendUserMessageOptions>,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .send_user_message(content, options);
        Ok(())
    }
}

// ============================================================================
// Loaded extension (Extension, types.ts:1662-1675)
// ============================================================================

/// JSON-crossing event handler: receives the event payload (camelCase JSON
/// with the `type` tag stamped), returns the handler result (`Value::Null`
/// = upstream `undefined` / void). `Err(message)` mirrors a thrown error.
pub type EventHandler =
    Arc<dyn Fn(Value, ExtensionContext) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

/// `Extension` (types.ts:1662-1675). All collections are interior-mutable:
/// registration methods may run after load (e.g. `registerTool` from an
/// event handler, loader.ts:245-252), and the runner observes them live.
pub struct LoadedExtension {
    pub path: String,
    pub resolved_path: String,
    hidden: std::sync::atomic::AtomicBool,
    /// `replaceable` (types.ts:2010): loaded from a `builtin:<name>` path
    /// marked replaceable in the registry (V16-13 FR-F R4).
    replaceable: std::sync::atomic::AtomicBool,
    /// `builtin` (V16-13 FR-A): this extension supplies a `builtin:<name>`
    /// path rather than a file/inline path.
    builtin: std::sync::atomic::AtomicBool,
    pub source_info: ExtSourceInfo,
    /// Handler registrations keyed by event name. Each entry carries the
    /// registration id assigned by [`Self::insert_handler`] — the
    /// `pi.on()` unsubscribe handle removes exactly its own registration
    /// by id (#8967, loader.ts:277-293 @ 46c9de402; upstream wraps the
    /// handler and splices by identity, ids are the Rust equivalent).
    /// `throttleMs` per registration (rpi#78 A1/1.3): `0` = dispatch every
    /// event inline (upstream parity). A positive value opts the registration
    /// into trailing coalescing — see [`crate::runner::ExtensionRunnerCore::emit`].
    handler_throttle: RwLock<HashMap<u64, u64>>,
    handlers: RwLock<HashMap<String, Vec<(u64, EventHandler)>>>,
    next_handler_id: std::sync::atomic::AtomicU64,
    tools: RwLock<InsertionMap<RegisteredTool>>,
    message_renderers: RwLock<InsertionMap<MessageRenderFn>>,
    entry_renderers: RwLock<InsertionMap<EntryRenderFn>>,
    /// `extension.toolRenderers` (types.ts:2247 @ b4afdddf, #10285): the
    /// resolver chain this extension registered, in registration order.
    tool_renderers: RwLock<Vec<crate::types::ToolRendererResolver>>,
    commands: RwLock<InsertionMap<RegisteredCommand>>,
    flags: RwLock<InsertionMap<ExtensionFlag>>,
    shortcuts: RwLock<InsertionMap<ExtensionShortcut>>,
    /// `extension.markdownTransformer` (types.ts:1762 @ b4afdddf): one
    /// registration per extension, chained in load order by the runner.
    markdown_transformer: RwLock<Option<crate::types::MarkdownTransformerRegistration>>,
    /// The live wasm guest backing this extension (L1; T15 W6). Owns the
    /// guest thread; dropping the extension shuts it down.
    wasm_guest: RwLock<Option<crate::wasm::WasmGuest>>,
    /// The loaded native plugin backing this extension (L0 dynamic
    /// library, T15 W7); keeps the library mapped.
    native_plugin: RwLock<Option<crate::native::NativePlugin>>,
    /// Route-callback reentrancy marker (V16-12 §8-1): set while a host call
    /// synchronously drains a model request, so a `virtualModelRoute`
    /// dispatch back into this same extension fails closed instead of
    /// deadlocking.
    route_guard: Arc<RouteGuard>,
    /// Tool-dispatch reentrancy marker (v0.1.6 review P1-2): set while a
    /// host call synchronously waits on nested tool work (`executeTool`).
    /// A dispatch back into this extension during that window could never
    /// be answered (the guest/plugin thread is blocked in the host call),
    /// so the tool execute closure fails closed instead of deadlocking.
    host_call_guard: Arc<RouteGuard>,
}

/// Per-extension marker for a host call that synchronously blocks this
/// guest/plugin (V16-12 §8-1 model routes; v0.1.6 review P1-2 nested tool
/// dispatch).
///
/// While the marker is active the extension's thread is inside the host call
/// and cannot answer another dispatch; a nested dispatch back into it (a
/// virtual-model route, or a tool call from `executeTool`) would deadlock, so
/// the entry point checks this flag and fails closed instead.
#[derive(Default)]
pub struct RouteGuard {
    active: std::sync::atomic::AtomicBool,
}

impl RouteGuard {
    pub fn is_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Mark the current host call as route-blocking; the returned scope
    /// restores the previous value on drop (host calls are serial per
    /// extension, so nesting is only defensive).
    pub fn enter(self: &Arc<Self>) -> RouteGuardScope {
        let previous = self.active.swap(true, std::sync::atomic::Ordering::SeqCst);
        RouteGuardScope {
            guard: self.clone(),
            previous,
        }
    }
}

/// RAII scope of [`RouteGuard::enter`].
pub struct RouteGuardScope {
    guard: Arc<RouteGuard>,
    previous: bool,
}

impl Drop for RouteGuardScope {
    fn drop(&mut self) {
        self.guard
            .active
            .store(self.previous, std::sync::atomic::Ordering::SeqCst);
    }
}

impl LoadedExtension {
    /// `createExtension` (loader.ts:433-452): synthetic source info; the
    /// source of `<...>` paths is the inner text before `:` (default
    /// `"temporary"`), everything else is `"local"` with a `base_dir`.
    pub fn new(extension_path: &str, resolved_path: &str) -> Self {
        let is_angle = extension_path.starts_with('<') && extension_path.ends_with('>');
        let is_builtin = extension_path.starts_with("builtin:");
        let (source, base_dir) = if is_angle {
            let inner = &extension_path[1..extension_path.len() - 1];
            let source = inner.split(':').next().unwrap_or("temporary");
            let source = if source.is_empty() {
                "temporary"
            } else {
                source
            };
            (source.to_owned(), None)
        } else if is_builtin {
            // `getSyntheticPathSource` (source-info.ts:18-21): `builtin:name`
            // is a synthetic path whose source is `builtin`.
            ("builtin".to_owned(), None)
        } else {
            let base_dir = std::path::Path::new(resolved_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned());
            ("local".to_owned(), base_dir)
        };
        LoadedExtension {
            path: extension_path.to_owned(),
            resolved_path: resolved_path.to_owned(),
            hidden: std::sync::atomic::AtomicBool::new(false),
            replaceable: std::sync::atomic::AtomicBool::new(false),
            builtin: std::sync::atomic::AtomicBool::new(is_builtin),
            source_info: ExtSourceInfo::synthetic(extension_path, &source, base_dir),
            handler_throttle: RwLock::new(HashMap::new()),
            handlers: RwLock::new(HashMap::new()),
            next_handler_id: std::sync::atomic::AtomicU64::new(0),
            tools: RwLock::new(InsertionMap::new()),
            message_renderers: RwLock::new(InsertionMap::new()),
            entry_renderers: RwLock::new(InsertionMap::new()),
            tool_renderers: RwLock::new(Vec::new()),
            commands: RwLock::new(InsertionMap::new()),
            flags: RwLock::new(InsertionMap::new()),
            shortcuts: RwLock::new(InsertionMap::new()),
            markdown_transformer: RwLock::new(None),
            wasm_guest: RwLock::new(None),
            native_plugin: RwLock::new(None),
            route_guard: Arc::new(RouteGuard::default()),
            host_call_guard: Arc::new(RouteGuard::default()),
        }
    }

    /// The route-callback reentrancy marker (V16-12 §8-1).
    /// Route-callback reentrancy marker (V16-12 §8-1); see
    /// [`LoadedExtension::route_guard`].
    pub fn route_guard(&self) -> &Arc<RouteGuard> {
        &self.route_guard
    }

    /// Tool-dispatch reentrancy marker (v0.1.6 review P1-2); see
    /// [`LoadedExtension::host_call_guard`].
    pub fn host_call_guard(&self) -> &Arc<RouteGuard> {
        &self.host_call_guard
    }

    /// `hidden` flag (resource-loader.ts:905): named inline extensions may
    /// opt out of the startup Extensions list.
    pub fn hidden(&self) -> bool {
        self.hidden.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_hidden(&self, hidden: bool) {
        self.hidden
            .store(hidden, std::sync::atomic::Ordering::Relaxed);
    }

    /// `replaceable` flag (types.ts:2010).
    pub fn replaceable(&self) -> bool {
        self.replaceable.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_replaceable(&self, replaceable: bool) {
        self.replaceable
            .store(replaceable, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether this extension was loaded from a `builtin:<name>` path
    /// (V16-13 FR-A).
    pub fn builtin(&self) -> bool {
        self.builtin.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_builtin(&self, builtin: bool) {
        self.builtin
            .store(builtin, std::sync::atomic::Ordering::Relaxed);
    }

    /// Attach the guest instance after a wasm `rpi_extension_init`
    /// succeeds (T15 W6).
    pub fn set_wasm_guest(&self, guest: crate::wasm::WasmGuest) {
        *write(&self.wasm_guest) = Some(guest);
    }

    /// Attach a loaded native plugin (T15 W7).
    pub fn set_native_plugin(&self, plugin: crate::native::NativePlugin) {
        *write(&self.native_plugin) = Some(plugin);
    }

    /// The live wasm guest's dispatch handle (L1; T15 W6) — `None` for
    /// native-only extensions. Host-side code uses this for direct
    /// round trips (render paths).
    pub fn wasm_forward(&self) -> Option<crate::wasm::WasmForward> {
        read(&self.wasm_guest).as_ref().map(|guest| guest.forward())
    }

    /// `pi.on(event, handler)` registration (loader.ts:280-293 @ 46c9de402):
    /// append with a fresh registration id; the unsubscribe handle returned
    /// by [`ExtensionApi::on`] removes by that id.
    /// Register a handler with the opt-in `throttleMs` coalescing window
    /// (rpi#78 A1/1.3). `0` keeps per-event dispatch.
    pub(crate) fn insert_handler_with_throttle(
        &self,
        event: &str,
        handler: EventHandler,
        throttle_ms: u64,
    ) -> u64 {
        let id = self
            .next_handler_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if throttle_ms > 0 {
            write(&self.handler_throttle).insert(id, throttle_ms);
        }
        write(&self.handlers)
            .entry(event.to_owned())
            .or_default()
            .push((id, handler));
        id
    }

    /// Unsubscribe by registration id (#8967, loader.ts:288-293 @
    /// 46c9de402): removes exactly one registration; unknown ids are a
    /// silent no-op (upstream `indexOf === -1` guard); removing the last
    /// handler of an event drops the map entry (`handlers.delete(event)`).
    pub(crate) fn remove_handler(&self, event: &str, id: u64) -> bool {
        let mut handlers = write(&self.handlers);
        let removed = handlers.get_mut(event).is_some_and(|list| {
            let before = list.len();
            list.retain(|(handler_id, _)| *handler_id != id);
            before != list.len()
        });
        // `handlers.delete(event)` when the last registration goes away
        // (loader.ts:292-293 @ 46c9de402).
        if removed {
            let now_empty = handlers.get(event).is_none_or(std::vec::Vec::is_empty);
            if now_empty {
                handlers.remove(event);
            }
        }
        drop(handlers);
        write(&self.handler_throttle).remove(&id);
        removed
    }

    /// `(registration id, throttleMs, handler)` pairs for one event, in
    /// registration order.
    pub(crate) fn handlers_with_throttle_for(&self, event: &str) -> Vec<(u64, u64, EventHandler)> {
        let handlers = read(&self.handlers);
        let Some(list) = handlers.get(event) else {
            return Vec::new();
        };
        let throttle = read(&self.handler_throttle);
        list.iter()
            .map(|(id, handler)| (*id, throttle.get(id).copied().unwrap_or(0), handler.clone()))
            .collect()
    }

    pub(crate) fn has_handlers(&self, event: &str) -> bool {
        read(&self.handlers)
            .get(event)
            .is_some_and(|handlers| !handlers.is_empty())
    }

    /// One registration per extension — last call wins. This legacy setter
    /// keeps the original three surfaces.
    pub fn set_markdown_transformer(&self, transformer: crate::types::MarkdownTransformerFn) {
        self.set_markdown_transformer_registration(
            crate::types::MarkdownTransformerRegistration::new(
                transformer,
                crate::types::MarkdownTransformerOptions::default(),
            ),
        );
    }

    pub fn set_markdown_transformer_registration(
        &self,
        registration: crate::types::MarkdownTransformerRegistration,
    ) {
        *write(&self.markdown_transformer) = Some(registration);
    }

    pub fn markdown_transformer(&self) -> Option<crate::types::MarkdownTransformerFn> {
        read(&self.markdown_transformer)
            .as_ref()
            .map(|registration| registration.transformer.clone())
    }

    pub fn markdown_transformer_registration(
        &self,
    ) -> Option<crate::types::MarkdownTransformerRegistration> {
        read(&self.markdown_transformer).clone()
    }

    pub(crate) fn insert_tool(&self, tool: RegisteredTool) {
        write(&self.tools).set(tool.definition.name.clone(), tool);
    }

    pub(crate) fn remove_tool(&self, name: &str) -> bool {
        write(&self.tools).remove(name)
    }

    pub fn tools(&self) -> InsertionMap<RegisteredTool> {
        read(&self.tools).clone()
    }

    pub(crate) fn insert_command(&self, command: RegisteredCommand) {
        write(&self.commands).set(command.name.clone(), command);
    }

    pub fn commands(&self) -> InsertionMap<RegisteredCommand> {
        read(&self.commands).clone()
    }

    pub(crate) fn insert_flag(&self, flag: ExtensionFlag) {
        write(&self.flags).set(flag.name.clone(), flag);
    }

    pub fn flags(&self) -> InsertionMap<ExtensionFlag> {
        read(&self.flags).clone()
    }

    pub(crate) fn insert_shortcut(&self, shortcut: ExtensionShortcut) {
        write(&self.shortcuts).set(shortcut.shortcut.clone(), shortcut);
    }

    pub fn shortcuts(&self) -> InsertionMap<ExtensionShortcut> {
        read(&self.shortcuts).clone()
    }

    pub(crate) fn insert_message_renderer(&self, custom_type: &str, renderer: MessageRenderFn) {
        write(&self.message_renderers).set(custom_type.to_owned(), renderer);
    }

    pub(crate) fn insert_entry_renderer(&self, custom_type: &str, renderer: EntryRenderFn) {
        write(&self.entry_renderers).set(custom_type.to_owned(), renderer);
    }

    pub(crate) fn insert_tool_renderer(&self, resolver: crate::types::ToolRendererResolver) {
        write(&self.tool_renderers).push(resolver);
    }

    /// `extension.toolRenderers` flatMap source (runner.ts:790-793).
    pub fn tool_renderers(&self) -> Vec<crate::types::ToolRendererResolver> {
        read(&self.tool_renderers).clone()
    }

    pub fn message_renderer(&self, custom_type: &str) -> Option<MessageRenderFn> {
        read(&self.message_renderers).get(custom_type).cloned()
    }

    pub fn entry_renderer(&self, custom_type: &str) -> Option<EntryRenderFn> {
        read(&self.entry_renderers).get(custom_type).cloned()
    }
}

// ============================================================================
// Extension API (createExtensionAPI, loader.ts:230-393)
// ============================================================================

/// The widget-key namespace for an extension path (TE11 FR-E.1): the file
/// stem of the extension's path, restricted to identifier-safe characters
/// so the `{namespace}:{key}` form stays a plain, greppable string.
/// Synthetic paths (`<inline:…>`) collapse to their inner source name.
/// Widget-key namespace for one extension (TE11 FR-E.1): the stem of its
/// path (inline stubs keep their `<name:…>` head). Also the interactive-UI
/// component `owner` stamped by [`crate::bridges::NamespacedUiBridge`] and
/// the host-forced dispose paths (V14-23 C3).
pub(crate) fn extension_namespace(extension_path: &str) -> String {
    let stem = if extension_path.starts_with('<') && extension_path.ends_with('>') {
        extension_path[1..extension_path.len() - 1]
            .split(':')
            .next()
            .unwrap_or("temporary")
            .to_owned()
    } else {
        std::path::Path::new(extension_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "extension".to_owned())
    };
    if stem.is_empty() {
        "extension".to_owned()
    } else {
        stem
    }
}

/// The `pi` object handed to extension factories (`createExtensionAPI`'s
/// `api`, loader.ts:252-482; `ExtensionAPI`, types.ts:1179-1414). Cheap to
/// clone; clones share the extension registration maps, the runtime, and
/// the load transaction (FR-F: while the factory runs, shared-state
/// registration writes are buffered).
/// Structural validation for `registerMcpServer` (loader.ts:466): the deep
/// config validation lives with the MCP extension (V16-08).
fn validate_registered_mcp_config(name: &str, config: &Value) -> Result<(), String> {
    if name.is_empty()
        || !name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
    {
        return Err(format!(
            "invalid server name \"{name}\" (use letters, digits, \"_\" and \"-\")"
        ));
    }
    let Some(config) = config.as_object() else {
        return Err(format!("server \"{name}\" must be an object"));
    };
    let command = config.get("command").is_some_and(Value::is_string);
    let url = config.get("url").is_some_and(Value::is_string);
    if command == url {
        return Err(format!(
            "server \"{name}\" needs either \"command\" (stdio) or \"url\" (streamable HTTP)"
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub struct ExtensionApi {
    extension: Arc<LoadedExtension>,
    runtime: ExtensionRuntime,
    cwd: String,
    load: Arc<LoadTransaction>,
}

/// Portable wire subset of `ModelsStreamOptions` / `ModelsSimpleStreamOptions`
/// for the JSON host-call boundary (#8964): the callback-bearing inherited
/// fields (`signal`, `fetch`, `on_payload`, …) cannot cross JSON, so only
/// the portable knobs are accepted — same contract as
/// `ctx.modelRegistry.complete` (options accepted where expressible,
/// the rest left to provider defaults).
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StreamOptionsWire {
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    /// `stream`: `ModelThinkingLevel` ("off"-inclusive);
    /// `streamSimple`: `ThinkingLevel` (no "off").
    reasoning: Option<String>,
    tool_choice: Option<rpi_ai::types::SimpleToolChoice>,
}

fn parse_model_and_context(
    model: Value,
    context: Value,
) -> Result<(rpi_ai::types::Model, rpi_ai::types::Context), ExtError> {
    // `assertChatModel` (utils/model-operations.ts:26-30 @ b4afdddf): a
    // non-chat model reaching the chat stream entry is a caller error; the
    // `type` discriminator is lost when deserializing straight into `Model`,
    // so parse the union first and narrow.
    let model: rpi_ai::types::AnyModel = serde_json::from_value(model)
        .map_err(|error| ExtError::Call(format!("invalid model: {error}")))?;
    let model = rpi_ai::models::assert_chat_model(&model)
        .cloned()
        .map_err(|error| ExtError::Call(error.message))?;
    let context = serde_json::from_value(context)
        .map_err(|error| ExtError::Call(format!("invalid context: {error}")))?;
    Ok((model, context))
}

fn parse_wire(options: Option<Value>) -> Result<Option<StreamOptionsWire>, ExtError> {
    match options {
        Some(value) if !value.is_null() => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| ExtError::Call(format!("invalid options: {error}"))),
        _ => Ok(None),
    }
}

fn parse_level<L: serde::de::DeserializeOwned>(level: &str) -> Result<L, ExtError> {
    serde_json::from_value(Value::String(level.to_owned()))
        .map_err(|error| ExtError::Call(format!("invalid reasoning: {error}")))
}

/// `ctx.modelRegistry.stream` options: `reasoning` is `ModelThinkingLevel`
/// ("off"-inclusive, the agent-side union).
fn parse_stream_options(
    options: Option<Value>,
) -> Result<Option<rpi_ai::models::ModelsStreamOptions>, ExtError> {
    let Some(wire) = parse_wire(options)? else {
        return Ok(None);
    };
    let reasoning = match wire.reasoning.as_deref() {
        Some(level) => Some(parse_level::<rpi_ai::types::ModelThinkingLevel>(level)?),
        None => None,
    };
    Ok(Some(rpi_ai::models::ModelsStreamOptions {
        stream: rpi_ai::types::StreamOptions {
            temperature: wire.temperature,
            max_tokens: wire.max_tokens,
            reasoning,
            ..rpi_ai::types::StreamOptions::default()
        },
        transform_headers: None,
    }))
}

/// `ctx.modelRegistry.streamSimple` options: `reasoning` is `ThinkingLevel`
/// (no "off") and `toolChoice` maps provider-neutrally.
fn parse_simple_stream_options(
    options: Option<Value>,
) -> Result<Option<rpi_ai::models::ModelsSimpleStreamOptions>, ExtError> {
    let Some(wire) = parse_wire(options)? else {
        return Ok(None);
    };
    let reasoning = match wire.reasoning.as_deref() {
        Some(level) => Some(parse_level::<rpi_ai::types::ThinkingLevel>(level)?),
        None => None,
    };
    Ok(Some(rpi_ai::models::ModelsSimpleStreamOptions {
        simple: rpi_ai::types::SimpleStreamOptions {
            stream: rpi_ai::types::StreamOptions {
                temperature: wire.temperature,
                max_tokens: wire.max_tokens,
                ..rpi_ai::types::StreamOptions::default()
            },
            reasoning,
            thinking_budgets: None,
            tool_choice: wire.tool_choice,
        },
        transform_headers: None,
    }))
}

impl ExtensionApi {
    pub(crate) fn new(
        extension: Arc<LoadedExtension>,
        runtime: ExtensionRuntime,
        cwd: String,
    ) -> Self {
        let load = Arc::new(LoadTransaction::new(&extension.path));
        ExtensionApi {
            extension,
            runtime,
            cwd,
            load,
        }
    }

    /// Re-attach an API handle to an already-loaded extension (the upstream
    /// API object closes over the same extension/runtime, so this is
    /// equivalent; used by hosts handing `pi` to late-bound callbacks, and
    /// by tests). The load transaction is pre-committed (Active).
    pub fn for_extension(
        extension: Arc<LoadedExtension>,
        runtime: ExtensionRuntime,
        cwd: &str,
    ) -> Self {
        Self::new_committed(extension, runtime, cwd.to_owned())
    }

    pub(crate) fn new_committed(
        extension: Arc<LoadedExtension>,
        runtime: ExtensionRuntime,
        cwd: String,
    ) -> Self {
        let load = Arc::new(LoadTransaction::active(&extension.path));
        ExtensionApi {
            extension,
            runtime,
            cwd,
            load,
        }
    }

    /// The per-api `assertActive` (loader.ts:262-267): rejected after the
    /// load was discarded — a captured `pi` from a failed factory must not
    /// keep registering.
    fn assert_api_active(&self) -> Result<(), ExtError> {
        self.load.assert_active()
    }

    /// `load.commit()` (loader.ts:461-469): apply the buffered flag
    /// defaults and provider registrations, mark the API active. Fails
    /// when the runtime went stale mid-load (upstream commit throws —
    /// `initializeExtension` then discards and reports the error).
    pub(crate) async fn commit_load(&self) -> Result<(), ExtError> {
        if !self.load.is_loading() {
            return Ok(());
        }
        self.runtime.assert_active()?;
        for (name, value) in self.load.take_flag_values() {
            // `if (!runtime.flagValues.has(name))` — or_insert keeps any
            // existing (CLI-set) value.
            self.runtime.set_flag_default(&name, value);
        }
        for change in self.load.take_runtime_changes() {
            match change {
                PendingRuntimeChange::Register { name, config } => self
                    .runtime
                    .register_provider(&name, config, &self.extension.path)
                    .await
                    .map_err(ExtError::Call)?,
                PendingRuntimeChange::RegisterNative { provider } => self
                    .runtime
                    .register_native_provider(provider, &self.extension.path)
                    .await
                    .map_err(ExtError::Call)?,
                PendingRuntimeChange::RegisterVirtual { definition, route } => self
                    .runtime
                    .register_virtual_model(definition, route, &self.extension.path)
                    .await
                    .map_err(ExtError::Call)?,
                PendingRuntimeChange::Unregister { name } => {
                    self.runtime.unregister_provider(&name).await;
                }
                PendingRuntimeChange::UnregisterVirtual { provider, id } => {
                    self.runtime.unregister_virtual_model(&provider, &id).await;
                }
            }
        }
        self.load.set_active();
        Ok(())
    }

    /// `load.discard()` (loader.ts:471-476): mark failed, unsubscribe the
    /// subscriptions taken during the factory, drop the pending buffers.
    pub(crate) fn discard_load(&self) {
        if !self.load.set_failed() {
            return;
        }
        for unsubscribe in self.load.take_unsubscribers() {
            unsubscribe();
        }
        // V16-08 FR-E: a failed factory must not leave MCP server
        // registrations behind (loader.ts `applyRuntimeChange` rollback).
        self.runtime
            .mcp_servers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unregister_all_for(&self.extension.path);
        self.load.take_flag_values();
        self.load.take_runtime_changes();
    }

    /// The extension this API registers into.
    pub fn extension(&self) -> Arc<LoadedExtension> {
        self.extension.clone()
    }

    pub fn runtime(&self) -> ExtensionRuntime {
        self.runtime.clone()
    }

    /// The base extension context this API's extension sees
    /// (event-handler contexts come from the runner core,
    /// runner.ts:665). Bound to the extension's identity so `ui()` is
    /// widget-key-namespaced (TE11 FR-E.1).
    pub fn context(&self) -> ExtensionContext {
        ExtensionContext::for_extension(
            self.runtime.clone(),
            self.cwd.clone(),
            extension_namespace(&self.extension.path),
        )
    }

    // -- event subscription (loader.ts:238-243, :277-293 @ 46c9de402) ----

    /// `pi.on(event, handler)` — raw JSON handler (the L0/L1-shared shape).
    /// Returns the unsubscribe handle (#8967, loader.ts:280-293 @ 46c9de402):
    /// calling it removes only that registration (idempotent — a second
    /// call is a silent no-op). Handlers added or removed during a dispatch
    /// apply to later dispatches; the runner snapshots the handler list
    /// before each dispatch (`runner.ts:235-240` — `snapshotEventHandlers`).
    pub fn on(&self, event: &str, handler: EventHandler) -> Result<OnUnsubscribe, ExtError> {
        self.on_with_throttle(event, handler, 0)
    }

    /// [`Self::on`] with the opt-in `throttleMs` coalescing window (rpi#78
    /// A1/1.3). Only the cumulative `message_update` event supports coalescing:
    /// delta streams and result-bearing events would lose data or decisions.
    /// `message_end` flushes the newest held snapshot before carrying the
    /// authoritative final state.
    pub fn on_with_throttle(
        &self,
        event: &str,
        handler: EventHandler,
        throttle_ms: u64,
    ) -> Result<OnUnsubscribe, ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if throttle_ms > 0 && event != crate::types::EVENT_MESSAGE_UPDATE {
            return Err(ExtError::Call(format!(
                "throttleMs is only supported for {}, not {event}",
                crate::types::EVENT_MESSAGE_UPDATE
            )));
        }
        let id = self
            .extension
            .insert_handler_with_throttle(event, handler, throttle_ms);
        let extension = self.extension.clone();
        let runtime = self.runtime.clone();
        let event = event.to_owned();
        Ok(OnUnsubscribe(Box::new(move || {
            extension.remove_handler(&event, id);
            runtime.clear_throttle_slot(&(extension.path.clone(), event.clone(), id));
        })))
    }

    /// Typed convenience wrapper over [`ExtensionApi::on`]: the payload is
    /// deserialized to `E`, the optional result serialized from `R`.
    /// Deserialization failure is reported as a handler error. Returns the
    /// same unsubscribe handle as the raw form (#8967).
    pub fn on_typed<E, R, F, Fut>(&self, event: &str, handler: F) -> Result<OnUnsubscribe, ExtError>
    where
        E: serde::de::DeserializeOwned,
        R: Serialize,
        F: Fn(E, ExtensionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<R>, String>> + Send + 'static,
    {
        let wrapped: EventHandler = Arc::new(move |payload, ctx| {
            let future = serde_json::from_value::<E>(payload)
                .map(|event| handler(event, ctx))
                .map_err(|err| format!("failed to deserialize event payload: {err}"));
            Box::pin(async move {
                let future = future?;
                match future.await? {
                    Some(result) => serde_json::to_value(result)
                        .map_err(|err| format!("failed to serialize handler result: {err}")),
                    None => Ok(Value::Null),
                }
            })
        });
        self.on(event, wrapped)
    }

    // -- registration (loader.ts:245-294) ------------------------------------

    /// `pi.registerTool(tool)` (loader.ts:245-252, `acaa253cc` / #9300):
    /// same-extension re-registration overwrites in place (JS `Map.set`);
    /// cross-extension conflicts resolve at query time (runner.ts:447-457).
    /// Tools without an object parameter schema are rejected at
    /// registration instead of breaking provider request serialization
    /// later.
    pub fn register_tool(&self, tool: ToolDefinition) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if !tool.parameters.is_object() {
            return Err(ExtError::Call(format!(
                "Tool \"{}\" registered by extension \"{}\" must define an object parameter schema.",
                tool.name, self.extension.path
            )));
        }
        self.extension.insert_tool(RegisteredTool {
            definition: tool,
            source_info: self.extension.source_info.clone(),
        });
        // refreshTools is a no-op pre-bind (loader.ts:191-192).
        if let Some(actions) = self.runtime.actions() {
            actions.refresh_tools();
        }
        Ok(())
    }

    /// `pi.unregisterTool(name)` (ADR-0015, additive ABI v1 method): removes
    /// this extension's own registry entry; returns whether one was removed.
    /// Post-bind the removal triggers `refreshTools` (mirroring
    /// `registerTool`), which rebuilds the session tool registry and drops
    /// the name from the active set (agent-session.ts:926-941 silently skips
    /// names missing from the registry). Another extension's same-named
    /// registration survives and stays active. Unknown names (including
    /// built-ins and repeat calls) return `false` without error.
    pub fn unregister_tool(&self, name: &str) -> Result<bool, ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        let removed = self.extension.remove_tool(name);
        if removed {
            // refreshTools is a no-op pre-bind (loader.ts:191-192).
            if let Some(actions) = self.runtime.actions() {
                actions.refresh_tools();
            }
        }
        Ok(removed)
    }

    /// `pi.registerMcpServer(name, config)` (loader.ts:464-479 @ b4afdddf):
    /// validates the registration shape, enforces ownership and `-`/`_`
    /// namespace uniqueness, and registers into the runtime registry. The
    /// registration is not written to `mcp.json`. Deep config validation
    /// happens when the MCP extension consumes the registry (V16-08).
    pub fn register_mcp_server(&self, name: &str, config: Value) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        validate_registered_mcp_config(name, &config).map_err(|error| {
            ExtError::Call(format!(
                "Invalid MCP server registered by extension \"{}\": {error}",
                self.extension.path
            ))
        })?;
        self.runtime
            .mcp_servers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(crate::types::RegisteredMcpServer {
                name: name.to_owned(),
                config,
                extension_path: self.extension.path.clone(),
            })
            .map_err(ExtError::Call)
    }

    /// `pi.unregisterMcpServer(name)` (loader.ts:483-486).
    pub fn unregister_mcp_server(&self, name: &str) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.runtime
            .mcp_servers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unregister(name, &self.extension.path);
        Ok(())
    }

    /// `pi.getMcpServers()` (loader.ts:488-491): every server registered by
    /// extensions, in registration order.
    pub fn get_mcp_servers(&self) -> Result<Vec<Value>, ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .mcp_servers()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_json())
    }

    /// `registerCommand` name validation (loader.ts:302-310 @
    /// dc83372f8, #10054): an empty name fails the extension load instead
    /// of crashing the editor when typing `/`. The handler check is
    /// type-enforced (`CommandHandlerFn` cannot be absent).
    fn validate_command_name(&self, name: &str) -> Result<(), ExtError> {
        if name.is_empty() {
            return Err(ExtError::Call(format!(
                "Command registered by extension \"{}\" must have a non-empty string name. Use pi.registerCommand(\"name\", {{ description, handler }}).",
                self.extension.path
            )));
        }
        Ok(())
    }

    /// `pi.registerCommand(name, options)` (loader.ts:254-261).
    pub fn register_command(
        &self,
        name: &str,
        description: Option<String>,
        handler: CommandHandlerFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.validate_command_name(name)?;
        self.extension.insert_command(RegisteredCommand {
            name: name.to_owned(),
            source_info: self.extension.source_info.clone(),
            description,
            get_argument_completions: None,
            handler,
        });
        Ok(())
    }

    /// `registerCommand` with `getArgumentCompletions` (types.ts:1160).
    pub fn register_command_with_completions(
        &self,
        name: &str,
        description: Option<String>,
        get_argument_completions: Option<ArgumentCompletionsFn>,
        handler: CommandHandlerFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.validate_command_name(name)?;
        self.extension.insert_command(RegisteredCommand {
            name: name.to_owned(),
            source_info: self.extension.source_info.clone(),
            description,
            get_argument_completions,
            handler,
        });
        Ok(())
    }

    /// `pi.registerShortcut(shortcut, options)` (loader.ts:263-272). The key
    /// is stored normalized (lowercase), matching runner.ts:504.
    pub fn register_shortcut(
        &self,
        shortcut: &str,
        description: Option<String>,
        handler: ShortcutHandlerFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.extension.insert_shortcut(ExtensionShortcut {
            shortcut: shortcut.to_lowercase(),
            description,
            handler,
            extension_path: self.extension.path.clone(),
        });
        Ok(())
    }

    /// `pi.registerFlag(name, options)` (loader.ts:274-283 + :316-322 @
    /// 9841914, f47faf459/V14-11 FR-E): a `default` whose variant does not
    /// match the declared `type` is rejected — the error message mirrors
    /// upstream (`Invalid default for flag "…": expected <type>, got
    /// <typeof>`), and the throw fails the factory (hence the FR-F
    /// discard). During the factory the default is buffered in the load
    /// transaction and applied on commit.
    pub fn register_flag(
        &self,
        name: &str,
        description: Option<String>,
        flag_type: FlagType,
        default: Option<FlagValue>,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if let Some(default) = &default {
            let matches = matches!(
                (default, flag_type),
                (FlagValue::Boolean(_), FlagType::Boolean)
                    | (FlagValue::String(_), FlagType::String)
            );
            if !matches {
                let expected = match flag_type {
                    FlagType::Boolean => "boolean",
                    FlagType::String => "string",
                };
                let got = match default {
                    FlagValue::Boolean(_) => "boolean",
                    FlagValue::String(_) => "string",
                };
                return Err(ExtError::Call(format!(
                    "Invalid default for flag \"{name}\": expected {expected}, got {got}"
                )));
            }
        }
        self.extension.insert_flag(ExtensionFlag {
            name: name.to_owned(),
            description,
            flag_type,
            default: default.clone(),
            extension_path: self.extension.path.clone(),
        });
        if let Some(default) = default {
            // loader.ts:277-282: only where the runtime has no value yet;
            // during loading the default goes to the pending buffer (FR-F).
            if self.runtime.get_flag_value(name).is_none() {
                if self.load.is_loading() {
                    self.load.push_flag_default(name.to_owned(), default);
                } else {
                    self.runtime.set_flag_default(name, default);
                }
            }
        }
        Ok(())
    }

    /// `pi.getFlag(name)` (loader.ts:297-301): only flags registered by
    /// *this* extension are visible through its API. During loading, a
    /// default registered moments ago is visible through the pending
    /// buffer (`runtime.flagValues.has(name) ? … : pendingFlagValues
    /// .get(name)`, loader.ts:353-357 @ 9841914) — upstream regression
    /// 8423 pins `pi.getFlag(...) === default` inside the factory itself.
    pub fn get_flag(&self, name: &str) -> Result<Option<FlagValue>, ExtError> {
        self.runtime.assert_active()?;
        if !self.extension.flags().contains(name) {
            return Ok(None);
        }
        if let Some(value) = self.runtime.get_flag_value(name) {
            return Ok(Some(value));
        }
        if self.load.is_loading() {
            return Ok(self.load.pending_flag_value(name));
        }
        Ok(None)
    }

    /// `pi.registerMessageRenderer(customType, renderer)` (loader.ts:285-288).
    pub fn register_message_renderer(
        &self,
        custom_type: &str,
        renderer: MessageRenderFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.extension
            .insert_message_renderer(custom_type, renderer);
        Ok(())
    }

    /// `pi.registerEntryRenderer(customType, renderer)` (loader.ts:290-294).
    pub fn register_entry_renderer(
        &self,
        custom_type: &str,
        renderer: EntryRenderFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.extension.insert_entry_renderer(custom_type, renderer);
        Ok(())
    }

    /// `pi.registerToolRenderer(resolver)` (loader.ts:369-371 @ b4afdddf,
    /// #10285): choose how calls to a tool are drawn — including tools that
    /// are not registered (resumed-session MCP tools). Resolvers run in
    /// extension load order; each may defer to `next()`.
    ///
    /// Native/L0 only; the synchronous chain cannot cross the JSON boundary
    /// of wasm/native-cdylib carriers (`docs/extension-abi.md` §8.5).
    pub fn register_tool_renderer(
        &self,
        resolver: crate::types::ToolRendererResolver,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.extension.insert_tool_renderer(resolver);
        Ok(())
    }

    /// `pi.registerMarkdownTransformer(transformer)` keeps the original
    /// user/assistant/thinking surfaces.
    pub fn register_markdown_transformer(
        &self,
        transformer: crate::types::MarkdownTransformerFn,
    ) -> Result<(), ExtError> {
        self.register_markdown_transformer_with_options(
            transformer,
            crate::types::MarkdownTransformerOptions::default(),
        )
    }

    /// `pi.registerMarkdownTransformer(transformer, options)` @ b4afdddf.
    pub fn register_markdown_transformer_with_options(
        &self,
        transformer: crate::types::MarkdownTransformerFn,
        options: crate::types::MarkdownTransformerOptions,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.extension.set_markdown_transformer_registration(
            crate::types::MarkdownTransformerRegistration::new(transformer, options),
        );
        Ok(())
    }

    // -- actions (loader.ts:304-387, delegated to HostActions) ---------------

    /// `pi.sendMessage(message, options)` (loader.ts:304-307).
    pub fn send_message(
        &self,
        message: Value,
        options: Option<SendMessageOptions>,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .send_message(message, options);
        Ok(())
    }

    /// `pi.sendUserMessage(content, options)` (loader.ts:309-312).
    pub fn send_user_message(
        &self,
        content: Value,
        options: Option<SendUserMessageOptions>,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .send_user_message(content, options);
        Ok(())
    }

    /// `pi.appendEntry(customType, data)` (loader.ts:314-317).
    pub fn append_entry(&self, custom_type: &str, data: Option<Value>) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .append_entry(custom_type, data);
        Ok(())
    }

    /// `pi.appendUsage(record)` (loader.ts:420-423 @ 23b38e60). The
    /// capability check lives at the host-call boundary
    /// (`Capability::Session`); unbound action sets use the default no-op.
    pub fn append_usage(&self, record: crate::types::UsageRecord) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.append_usage(record)
    }

    /// `pi.setSessionName(name)` (loader.ts:319-322).
    pub fn set_session_name(&self, name: &str) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.set_session_name(name);
        Ok(())
    }

    /// `pi.getSessionName()` (loader.ts:324-327).
    pub fn get_session_name(&self) -> Result<Option<String>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_session_name())
    }

    /// `pi.setLabel(entryId, label)` (loader.ts:329-332).
    pub fn set_label(&self, entry_id: &str, label: Option<&str>) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.set_label(entry_id, label);
        Ok(())
    }

    /// `pi.exec(command, args, options)` (loader.ts:334-337).
    pub async fn exec(
        &self,
        command: &str,
        args: &[String],
        options: Option<ExecOptions>,
    ) -> Result<ExecResult, ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .exec(command, args, options)
            .await
    }

    /// `pi.registerPendingNamespace(namespace, ready)` (loader.ts:455-465 at
    /// Pi v1.10.0). Native/L0 host surface only (ADR-0054 decision 6).
    pub fn register_pending_namespace(
        &self,
        namespace: crate::types::ToolNamespace,
        ready: PendingNamespaceReady,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.register_pending_namespace(namespace, ready);
        Ok(())
    }

    /// `pi.getPendingNamespaces()` (loader.ts:467-469 at Pi v1.10.0): the
    /// namespaces declared with `registerPendingNamespace` that are still
    /// pending.
    pub fn get_pending_namespaces(&self) -> Result<Vec<PendingNamespace>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.get_pending_namespaces())
    }

    /// `pi.getActiveTools()` (loader.ts:339-342).
    pub fn get_active_tools(&self) -> Result<Vec<String>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_active_tools())
    }

    /// `pi.getAllTools()` (loader.ts:344-347) — `ToolInfo[]` JSON.
    pub fn get_all_tools(&self) -> Result<Vec<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_all_tools())
    }

    /// `pi.setActiveTools(toolNames)` (loader.ts:349-352).
    pub fn set_active_tools(&self, tool_names: Vec<String>) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.set_active_tools(tool_names);
        Ok(())
    }

    /// `pi.setToolExposures(exposures)` (V16-14, rpi-own additive): apply
    /// session-scoped exposure overrides; returns the applied names.
    pub fn set_tool_exposures(
        &self,
        exposures: Vec<(String, ToolExposure)>,
    ) -> Result<Vec<String>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .set_tool_exposures(exposures))
    }

    /// `pi.clearToolExposures(names)` (V16-14, rpi-own additive): remove the
    /// overrides; returns the cleared names.
    pub fn clear_tool_exposures(&self, names: Vec<String>) -> Result<Vec<String>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.clear_tool_exposures(names))
    }

    /// `pi.getCommands()` (loader.ts:354-357) — `SlashCommandInfo[]` JSON.
    pub fn get_commands(&self) -> Result<Vec<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_commands())
    }

    /// `pi.setModel(model)` (loader.ts:359-362). `model` is the `Model` JSON.
    pub async fn set_model(&self, model: Value) -> Result<bool, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.set_model(model).await)
    }

    /// `pi.getThinkingLevel()` (loader.ts:364-367).
    pub fn get_thinking_level(&self) -> Result<String, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_thinking_level())
    }

    /// `pi.setThinkingLevel(level)` (loader.ts:369-372).
    pub fn set_thinking_level(&self, level: &str) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.set_thinking_level(level);
        Ok(())
    }

    /// `pi.getMode()` (V16-05 FR-B R4): the session permission mode wire
    /// value (`"default"` / `"plan"`).
    pub fn get_mode(&self) -> Result<String, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.get_mode())
    }

    /// `pi.setMode(mode)` (V16-05 FR-B R4): unknown values are ignored by
    /// the action layer; a change dispatches `mode_change`.
    pub fn set_mode(&self, mode: &str) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime.require_actions()?.set_mode(mode);
        Ok(())
    }

    /// `ctx.usage.listProviders()` (V16-05 FR-A R5): provider ids reachable
    /// through the explicit settings map, the user script directory, or
    /// plugin registration.
    pub fn usage_list_providers(&self) -> Result<Vec<String>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.usage_list_providers())
    }

    /// `ctx.usage.fetch(provider, force?)` (V16-05 FR-A R5): the latest
    /// successful usage envelope JSON, or `None` when nothing succeeded yet.
    pub async fn usage_fetch(
        &self,
        provider: &str,
        force: bool,
    ) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .usage_fetch(provider, force)
            .await)
    }

    /// `ctx.usage.cached(provider)` (V18-10 / ADR-0039): the same-identity
    /// cache-only view. Zero scripts, zero network.
    pub async fn usage_cached(&self, provider: &str) -> Result<Value, ExtError> {
        self.runtime.assert_active()?;
        Ok(self.runtime.require_actions()?.usage_cached(provider).await)
    }

    /// `ctx.usage.fetchDetailed(provider, force?)` (V18-10 / ADR-0039): the
    /// detailed network/cache result with `stale` and a classified error.
    pub async fn usage_fetch_detailed(
        &self,
        provider: &str,
        force: bool,
    ) -> Result<Value, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .usage_fetch_detailed(provider, force)
            .await)
    }

    /// `ctx.usage.register(provider, scriptPath)` (V16-05 FR-A R5):
    /// pre-bind calls queue in the runtime and flush on `bindCore`; post-bind
    /// they reach the session registry directly.
    pub fn usage_register(&self, provider: &str, script_path: &str) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        self.runtime
            .usage_register(provider, script_path, &self.extension.path)
            .map_err(ExtError::Call)
    }

    /// `pi.registerProvider(name, config)` (loader.ts:374-382, name+config
    /// signature; `applyRuntimeChange` @ a69bef789 — buffered during the
    /// factory, applied on commit, dropped on discard).
    pub async fn register_provider(&self, name: &str, config: Value) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if self.load.is_loading() {
            self.load
                .push_runtime_change(PendingRuntimeChange::Register {
                    name: name.to_owned(),
                    config,
                });
            return Ok(());
        }
        self.runtime
            .register_provider(name, config, &self.extension.path)
            .await
            .map_err(ExtError::Call)?;
        Ok(())
    }

    /// `pi.registerProvider(provider)` — native-provider overload
    /// (loader.ts:380-381).
    pub async fn register_native_provider(
        &self,
        provider: Arc<dyn rpi_ai::models::Provider>,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if self.load.is_loading() {
            self.load
                .push_runtime_change(PendingRuntimeChange::RegisterNative { provider });
            return Ok(());
        }
        self.runtime
            .register_native_provider(provider, &self.extension.path)
            .await
            .map_err(ExtError::Call)?;
        Ok(())
    }

    /// `pi.unregisterProvider(name)` (loader.ts:384-387).
    pub async fn unregister_provider(&self, name: &str) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if self.load.is_loading() {
            self.load
                .push_runtime_change(PendingRuntimeChange::Unregister {
                    name: name.to_owned(),
                });
            return Ok(());
        }
        self.runtime.unregister_provider(name).await;
        Ok(())
    }

    /// `pi.registerVirtualModel(model)` (loader.ts:493-507 @ upstream
    /// v0.99.0; `virtual-models.ts:84-102`): buffered during the factory,
    /// applied on commit, dropped on discard. `route` is the host-side
    /// callback created by the carrier's host-call layer (the JSON boundary
    /// cannot carry the upstream in-process closure).
    pub async fn register_virtual_model(
        &self,
        definition: Value,
        route: crate::types::VirtualModelRouteFn,
    ) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if self.load.is_loading() {
            self.load
                .push_runtime_change(PendingRuntimeChange::RegisterVirtual { definition, route });
            return Ok(());
        }
        self.runtime
            .register_virtual_model(definition, route, &self.extension.path)
            .await
            .map_err(ExtError::Call)?;
        Ok(())
    }

    /// `pi.unregisterVirtualModel(provider, id)` (loader.ts:504-507).
    pub async fn unregister_virtual_model(&self, provider: &str, id: &str) -> Result<(), ExtError> {
        self.assert_api_active()?;
        self.runtime.assert_active()?;
        if self.load.is_loading() {
            self.load
                .push_runtime_change(PendingRuntimeChange::UnregisterVirtual {
                    provider: provider.to_owned(),
                    id: id.to_owned(),
                });
            return Ok(());
        }
        self.runtime.unregister_virtual_model(provider, id).await;
        Ok(())
    }

    // -- v0.11 model-registry actions (model-registry.ts @ 4181f66) ---------

    /// `ctx.modelRegistry.complete(model, context, options?)` — extension
    /// LLM call entry (model-registry.ts:138-142).
    pub async fn model_registry_complete(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_complete(model, context, options)
            .await)
    }

    /// `ctx.modelRegistry.find(provider, modelId)` (model-registry.ts:70).
    pub fn model_registry_find(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_find(provider, model_id))
    }

    /// `ctx.modelRegistry.findOfType(type, provider, modelId)`
    /// (model-registry.ts:76-77 @ b4afdddf).
    pub fn model_registry_find_of_type(
        &self,
        model_type: &str,
        provider: &str,
        model_id: &str,
    ) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_find_of_type(model_type, provider, model_id))
    }

    /// `ctx.modelRegistry.classify(model, context, options?)` — never rejects;
    /// invalid model/context JSON becomes an error `ClassifierResult`.
    pub async fn model_registry_classify(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Result<Option<Value>, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_classify(model, context, options)
            .await)
    }

    /// `ctx.modelRegistry.stream(model, context, options?)` (#8964,
    /// 1f78cea7a — model-registry.ts:105-110): extension streaming call
    /// through the configured provider with resolved authentication.
    /// `model`/`context` are the upstream JSON; `options` carries the
    /// portable subset (`temperature` / `maxTokens` / `reasoning`) — the
    /// callback-bearing fields of `StreamOptions` cannot cross a JSON
    /// boundary (same contract as `ctx.modelRegistry.complete`). Returns
    /// the live event stream for native callers; the wasm host-call
    /// collects it (`{events, result}`).
    pub fn model_registry_stream(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Result<rpi_ai::utils::event_stream::AssistantMessageEventStream, ExtError> {
        let (model, context) = parse_model_and_context(model, context)?;
        let options = parse_stream_options(options)?;
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_stream(model, context, options))
    }

    /// `ctx.modelRegistry.streamSimple(model, context, options?)` (#8964,
    /// 1f78cea7a — model-registry.ts:112-116): the provider-neutral options
    /// variant — `reasoning` / `toolChoice` map onto api-specific request
    /// fields inside the adapters.
    pub fn model_registry_stream_simple(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Result<rpi_ai::utils::event_stream::AssistantMessageEventStream, ExtError> {
        let (model, context) = parse_model_and_context(model, context)?;
        let options = parse_simple_stream_options(options)?;
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_stream_simple(model, context, options))
    }

    /// `ctx.modelRegistry.hasConfiguredAuth(providerId)`
    /// (model-registry.ts:76).
    pub fn model_registry_has_configured_auth(&self, provider_id: &str) -> Result<bool, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .model_registry_has_configured_auth(provider_id))
    }

    /// `ctx.modelRegistry.getApiKeyAndHeaders(model)` (model-registry.ts:64-93).
    /// Returns `ResolvedRequestAuth` JSON. **#7030**: null header deletion
    /// markers are passed through unchanged.
    pub async fn get_api_key_and_headers(&self, model: Value) -> Result<Value, ExtError> {
        self.runtime.assert_active()?;
        Ok(self
            .runtime
            .require_actions()?
            .get_api_key_and_headers(model)
            .await)
    }

    /// `ctx.setRuntimeApiKey(providerId, apiKey)` (model-runtime.ts:536-547
    /// @ 4181f66) — async, serialized, with auth cancellation options.
    pub async fn set_runtime_api_key(
        &self,
        provider_id: &str,
        api_key: &str,
        options: Option<crate::types::AuthOperationOptions>,
    ) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .set_runtime_api_key(provider_id, api_key, options)
            .await
            .map_err(ExtError::Call)?;
        Ok(())
    }

    /// `ctx.removeRuntimeApiKey(providerId)` (model-runtime.ts:549-560).
    pub async fn remove_runtime_api_key(&self, provider_id: &str) -> Result<(), ExtError> {
        self.runtime.assert_active()?;
        self.runtime
            .require_actions()?
            .remove_runtime_api_key(provider_id)
            .await
            .map_err(ExtError::Call)?;
        Ok(())
    }

    /// `pi.events` (loader.ts:389 + 6ca423447 tracking wrapper). During a
    /// factory the subscriptions are additionally retained by the load
    /// transaction (FR-F rollback, a69bef789).
    pub fn events(&self) -> TrackedEventBus {
        let load = self.load.clone();
        if load.is_loading() {
            TrackedEventBus::with_load(self.runtime.event_bus(), self.runtime.clone(), load)
        } else {
            TrackedEventBus::new(self.runtime.event_bus(), self.runtime.clone())
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// T23.2: `events.on` on a stale context must fail instead of silently
    /// registering (upstream throws via `assertActive`, loader.ts:414-417).
    #[test]
    fn tracked_event_bus_on_rejects_stale_context() {
        let runtime = ExtensionRuntime::new();
        let bus = TrackedEventBus::new(runtime.event_bus(), runtime.clone());

        let received = Arc::new(std::sync::Mutex::new(0u32));
        let sink = received.clone();
        // Active context: registration succeeds.
        let _unsub = bus
            .on("chan", Arc::new(move |_| *sink.lock().unwrap() += 1))
            .expect("on while active");

        runtime.invalidate(Some("extension unloaded".to_owned()));
        assert!(runtime.is_stale());

        // Stale context: the error surfaces and nothing is registered.
        let error = bus
            .on(
                "chan",
                Arc::new(move |_| panic!("stale handler must not run")),
            )
            .err()
            .expect("on must fail when stale");
        assert!(matches!(error, ExtError::Stale(_)));
        assert_eq!(
            error.to_string(),
            "stale extension context: extension unloaded"
        );

        // invalidate() drained tracked subscriptions, and the rejected `on`
        // added no handler: an emit delivers nothing.
        runtime.event_bus().emit("chan", Value::Null);
        assert_eq!(*received.lock().unwrap(), 0);
    }

    /// `RpcClient` listener iteration (#9990, `92e8d4f02`): a listener that
    /// unsubscribes during dispatch must not make later listeners miss the
    /// event. The bus emits over a snapshot, so the third handler still
    /// runs after the second removes it.
    #[test]
    fn event_bus_keeps_dispatching_after_an_inline_unsubscribe() {
        let bus = EventBus::new();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

        let seen_first = seen.clone();
        // Dropping the unsubscribe handle leaves the handler registered.
        let _ = bus.on(
            "chan",
            Arc::new(move |_| seen_first.lock().unwrap().push("first")),
        );

        // The second handler removes the third during dispatch.
        let third_unsub: Arc<std::sync::Mutex<Option<Unsubscribe>>> =
            Arc::new(std::sync::Mutex::new(None));
        let unsub_slot = third_unsub.clone();
        let _ = bus.on(
            "chan",
            Arc::new(move |_| {
                if let Some(unsub) = unsub_slot.lock().unwrap().take() {
                    unsub();
                }
            }),
        );

        let seen_third = seen.clone();
        let unsub = bus.on(
            "chan",
            Arc::new(move |_| seen_third.lock().unwrap().push("third")),
        );
        *third_unsub.lock().unwrap() = Some(unsub);

        bus.emit("chan", Value::Null);
        assert_eq!(*seen.lock().unwrap(), vec!["first", "third"]);
    }
}
