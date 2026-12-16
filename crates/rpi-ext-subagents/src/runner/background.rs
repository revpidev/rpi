//! Background (async) run registry: in-host detached runner tasks,
//! `status.json` + `events.jsonl` + control-channel files under the run dir,
//! completion notification via `sendMessage` + `events.emit`, and the
//! session-level budget ledgers (FR-P1-04).
//!
//! rpi shape per ADR-0019: the runner is a tokio task on the plugin runtime
//! (no separate runner process — rpi has no JS host and rpi CLI re-exec would
//! need new flags, both out of bounds). Headless hosts auto-drain at
//! `agent_end`; interactive hosts harvest on `session_shutdown`; orphans from
//! crashed hosts are reaped at plugin init by the stale-run reconciler
//! (`owner_pid` liveness). Upstream map: `src/runs/background/async-execution.ts`
//! (spawnRunner/dir layout), `subagent-runner.ts` (status lifecycle),
//! `control-channel.ts` (file channel), `notify.ts` (result file + sendMessage),
//! `spawn-budget.ts`, `active-async-capacity.ts`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::p1::launch_child::RunCtx;

/// Run dir layout under the temp root (types.ts:2024-2028).
pub fn async_runs_dir() -> PathBuf {
    crate::paths::temp_root_dir().join("async-subagent-runs")
}
pub fn async_results_dir() -> PathBuf {
    crate::paths::temp_root_dir().join("async-subagent-results")
}
/// Current parent session id for completion delivery (S24 leave/take): the
/// run's recorded owner must match this before `sendMessage` fires. `None`
/// keeps the single-window fallback.
static CURRENT_SESSION_ID: Mutex<Option<String>> = Mutex::new(None);

/// Tests mutate the process-global binding; production binds on
/// `session_start`. Test builds serialize every write through this lock so a
/// concurrent `session_start` test cannot change the owner observed by a
/// completion-delivery test. Tests that need to bind and then assert across
/// an await hold the guard and use [`set_current_session_for_test`].
#[cfg(test)]
pub(crate) static CURRENT_SESSION_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn set_current_session(session_id: Option<&str>) {
    *CURRENT_SESSION_ID.lock().unwrap_or_else(|e| e.into_inner()) =
        session_id.filter(|id| !id.is_empty()).map(str::to_string);
}

pub fn bind_current_session(session_id: Option<&str>) {
    #[cfg(test)]
    let _guard = CURRENT_SESSION_TEST_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    set_current_session(session_id);
}

/// Test seam: write the binding while the caller holds
/// [`CURRENT_SESSION_TEST_MUTEX`].
#[cfg(test)]
pub(crate) fn set_current_session_for_test(session_id: Option<&str>) {
    set_current_session(session_id);
}

/// Test seam: clear the process-global binding.
#[cfg(test)]
pub(crate) fn reset_current_session_for_test() {
    set_current_session(None);
}

fn current_session_id() -> Option<String> {
    CURRENT_SESSION_ID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn spawn_budgets_dir() -> PathBuf {
    crate::paths::temp_root_dir().join("spawn-budgets")
}

/// `AsyncStatus.state` machine (types.ts:1331).
pub const STATE_QUEUED: &str = "queued";
pub const STATE_RUNNING: &str = "running";
pub const STATE_COMPLETE: &str = "complete";
pub const STATE_FAILED: &str = "failed";
pub const STATE_PAUSED: &str = "paused";
pub const STATE_STOPPED: &str = "stopped";
pub const STATE_REJECTED: &str = "rejected";
pub const STATE_PARTIAL: &str = "partial";

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn iso8601(millis: u64) -> String {
    crate::artifacts::format_iso8601(millis)
}

/// In-process handle to one async run. `control` carries the cooperative
/// flags the runner task polls between children (`stop` → terminal,
/// `interrupt` → pause).
#[derive(Debug)]
pub struct AsyncRunHandle {
    pub run_id: String,
    pub status: Arc<RwLock<Value>>,
    pub control: Arc<AsyncControl>,
    pub run_dir: PathBuf,
    /// Wall-clock start (epoch ms) for the completion-notification
    /// `durationMs` (notify.ts buildCompletionDetails).
    pub started_ms: u64,
    /// R7.1.7.1: latched once a non-terminal status write exhausts the
    /// retry ladder (dedupes `run.status_write_failed` events until a
    /// write succeeds again — upstream `statusPersistenceDegraded`,
    /// subagent-executor.ts:5130-5164 @ 0fc0eebb).
    pub status_write_degraded: std::sync::atomic::AtomicBool,
    /// R7.1.7.1: a terminal status-write failure deferred until after the
    /// terminal event line, so consumers see the terminal state first and
    /// the diagnostic second (task TE17 §3.2). Flushed by the finish paths.
    pub pending_status_write_failure: std::sync::Mutex<Option<Value>>,
}

#[derive(Debug, Default)]
pub struct AsyncControl {
    pub stop_requested: Mutex<bool>,
    pub interrupt_requested: Mutex<bool>,
    /// S29 (#3202): stop admitting new children; started children finish.
    pub drain_requested: Mutex<bool>,
}

impl AsyncControl {
    pub fn request_stop(&self) {
        *self
            .stop_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
    }
    pub fn stop_requested(&self) -> bool {
        *self
            .stop_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    pub fn request_interrupt(&self) {
        *self
            .interrupt_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
    }
    pub fn interrupt_requested(&self) -> bool {
        *self
            .interrupt_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
    pub fn request_drain(&self) {
        *self
            .drain_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
    }
    pub fn drain_requested(&self) -> bool {
        *self
            .drain_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }
}

/// Registry of live and recently finished async runs (process-wide; one host
/// process at a time owns each run, per ADR-0019 ownership rules).
pub static ASYNC_RUNS: Mutex<BTreeMap<String, Arc<AsyncRunHandle>>> = Mutex::new(BTreeMap::new());

fn register_run(handle: Arc<AsyncRunHandle>) {
    ASYNC_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle.run_id.clone(), handle);
}

/// Crate-visible wrapper for action-path tests (unregister_run is private).
#[cfg(test)]
#[doc(hidden)]
pub(crate) fn unregister_run_for_test(run_id: &str) {
    unregister_run(run_id);
}

fn unregister_run(run_id: &str) {
    ASYNC_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(run_id);
    // Drop the per-run status-write gate with the run (V13-01 FR-C).
    remove_status_gate(run_id);
}

// -------------------------------------------------------------------------
// Status write coalescing (V13-01 FR-C)
// -------------------------------------------------------------------------
//
// Port of upstream `writeStatusPayload(false)` + the 100ms FileCoalescer
// (subagent-runner.ts:2286-2294, file-coalescer.ts): hot-path updates
// (step status / activity fields that do NOT change `state`) coalesce at
// 100ms; terminal transitions and ANY `state`-field change flush
// synchronously (upstream `writeStatusPayload(immediate=true)`), so the
// status.json on disk is always the last memory state once a run finishes
// (FR-C R5). The gate is event-driven rather than a setTimeout timer —
// final-equivalence holds via the immediate exits (deviation TE-D35).

/// Coalescing window — same value as upstream FileCoalescer `100ms`.
const STATUS_WRITE_GATE_MS: std::time::Duration = std::time::Duration::from_millis(100);

/// Per-run gate: `last_write` of the previous successful disk write
/// (`None` = never — the first update always writes) plus a `dirty` flag
/// for the coalesced-later semantics.
#[derive(Debug, Clone, Default)]
struct StatusWriteGate {
    last_write: Option<std::time::Instant>,
    dirty: bool,
}

/// Side table keyed by run_id (keeps `AsyncRunHandle` field-free, so no
/// struct-construction churn anywhere); pruned in `unregister_run`.
static STATUS_GATES: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, StatusWriteGate>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Run `f` against the run's gate (creating it lazily) under one map lock.
fn with_status_gate(run_id: &str, f: impl FnOnce(&mut StatusWriteGate)) {
    let mut map = STATUS_GATES.lock().unwrap_or_else(|e| e.into_inner());
    f(map.entry(run_id.to_string()).or_default());
}

fn remove_status_gate(run_id: &str) {
    STATUS_GATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(run_id);
}

/// The non-active terminal states (upstream status.model.raw.states
/// terminal set): complete/failed/stopped/paused/rejected.
pub(crate) fn is_terminal_state(state: &str) -> bool {
    matches!(
        state,
        STATE_COMPLETE
            | STATE_FAILED
            | STATE_STOPPED
            | STATE_PAUSED
            | STATE_REJECTED
            | STATE_PARTIAL
    )
}

/// Terminal runs stay registered (the registry doc contract: "live and
/// recently finished"). `subagent_wait` and the `stop` action observe the
/// terminal transition by polling this table — unregistering on finish made
/// the run vanish from their snapshot set, so both waited out their full
/// timeout instead of returning within one poll cycle (upstream keeps
/// terminal runs in the provider items too; `subagent-wait.ts:552` filters
/// them at wait START, not on completion). Bound the retention so a long
/// session does not accumulate handles: past the cap the oldest terminal
/// entries (by `started_ms`) drop off.
const MAX_RETAINED_TERMINAL_RUNS: usize = 64;

fn prune_terminal_runs() {
    let terminal_states = [
        STATE_COMPLETE,
        STATE_FAILED,
        STATE_STOPPED,
        STATE_PAUSED,
        STATE_REJECTED,
        STATE_PARTIAL,
    ];
    let is_terminal = |handle: &Arc<AsyncRunHandle>| {
        let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
        terminal_states.contains(&status["state"].as_str().unwrap_or(""))
    };
    let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    let mut terminal: Vec<(u64, String)> = runs
        .values()
        .filter(|handle| is_terminal(handle))
        .map(|handle| (handle.started_ms, handle.run_id.clone()))
        .collect();
    if terminal.len() <= MAX_RETAINED_TERMINAL_RUNS {
        return;
    }
    terminal.sort_by_key(|(started, _)| *started);
    let excess = terminal.len() - MAX_RETAINED_TERMINAL_RUNS;
    for (_, run_id) in terminal.into_iter().take(excess) {
        runs.remove(&run_id);
    }
}

/// Find a run by exact id or unique id prefix (async-status id resolution).
pub fn find_run(query: &str) -> Option<Arc<AsyncRunHandle>> {
    let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(handle) = runs.get(query) {
        return Some(handle.clone());
    }
    let mut matches: Vec<&Arc<AsyncRunHandle>> = runs
        .values()
        .filter(|h| h.run_id.starts_with(query))
        .collect();
    if matches.len() == 1 {
        return Some(matches.remove(0).clone());
    }
    None
}

/// `find_run` restricted to non-terminal runs — the candidate set for the
/// control actions (steer/interrupt). Terminal runs stay registered for
/// wait/status reads, but steering a finished run would write an inbox no
/// child will ever read.
pub fn find_active_run(query: &str) -> Option<Arc<AsyncRunHandle>> {
    let handle = find_run(query)?;
    let terminal = {
        let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
        matches!(
            status["state"].as_str().unwrap_or(""),
            STATE_COMPLETE
                | STATE_FAILED
                | STATE_STOPPED
                | STATE_PAUSED
                | STATE_REJECTED
                | STATE_PARTIAL
        )
    };
    if terminal { None } else { Some(handle) }
}

/// Snapshot the status document.
pub fn status_snapshot(handle: &AsyncRunHandle) -> Value {
    handle
        .status
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// [`status_snapshot`] plus the nested children a background child of this
/// run launched on its own (R110-S11, #3316/#3333): status documents under
/// the shared runs dir whose `rootRunId` is this run. Projections are read
/// from disk because the nested runs live in the child's own process
/// registry; bounded to [`MAX_NESTED_CHILDREN`], oldest first.
pub fn status_snapshot_with_nested(handle: &AsyncRunHandle) -> Value {
    let mut status = status_snapshot(handle);
    let nested = nested_children_for(&handle.run_id);
    if !nested.is_empty() {
        status["nestedChildren"] = Value::Array(nested);
    }
    status
}

/// Most nested children reported under one root run.
pub const MAX_NESTED_CHILDREN: usize = 32;

/// The nested runs of a root run, as `[{runId, agent, state, parentRunId,
/// label?, mode, sessionId}]` (upstream `NestedRunSummary` subset rpi can
/// fill from a status document).
pub fn nested_children_for(root_run_id: &str) -> Vec<Value> {
    nested_children_in(&async_runs_dir(), root_run_id)
}

/// [`nested_children_for`] over an explicit runs directory (KI-31: the
/// retention sweep and its tests share one directory seam instead of the
/// process-global temp root).
fn nested_children_in(runs_dir: &Path, root_run_id: &str) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, Value)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Some(run_id) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if run_id == root_run_id {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(dir.join("status.json")) else {
            continue;
        };
        let Ok(status) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if status.get("rootRunId").and_then(Value::as_str) != Some(root_run_id) {
            continue;
        }
        let agent = status["steps"]
            .as_array()
            .and_then(|steps| steps.first())
            .and_then(|step| step.get("agent"))
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let label = status["steps"]
            .as_array()
            .and_then(|steps| steps.first())
            .and_then(|step| step.get("label"))
            .and_then(Value::as_str);
        let mut child = json!({
            "runId": run_id,
            "agent": agent,
            "state": status.get("state").and_then(Value::as_str).unwrap_or("unknown"),
            "parentRunId": status.get("parentRunId").and_then(Value::as_str).unwrap_or(root_run_id),
            "mode": status.get("mode").and_then(Value::as_str).unwrap_or("single"),
            "sessionId": status.get("sessionId"),
        });
        if let Some(label) = label {
            child["label"] = json!(label);
        }
        let created = status
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        found.push((created, child));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
        .into_iter()
        .take(MAX_NESTED_CHILDREN)
        .map(|(_, child)| child)
        .collect()
}

/// R110-S22: whether any nested child of `root_run_id` (status documents
/// carrying `rootRunId`) is still queued, running or paused.
fn nested_children_active_in(runs_dir: &Path, root_run_id: &str) -> bool {
    nested_children_in(runs_dir, root_run_id)
        .iter()
        .any(|child| {
            matches!(
                child["state"].as_str(),
                Some(STATE_QUEUED) | Some(STATE_RUNNING) | Some(STATE_PAUSED)
            )
        })
}

/// V110-04 R110-S11: lineage of a run launched by a background child — the
/// root run and the direct parent run come from the nested-route
/// environment the launching run set (`RPI_SUBAGENT_PARENT_ROOT_RUN_ID`,
/// `RPI_SUBAGENT_PARENT_RUN_ID`, `RPI_SUBAGENT_PARENT_PATH`; pi-args.ts
/// :672-736), so the root's status/fleet/completion can file the run under
/// the right root instead of a wrong run id (#3316). `None` for a top-level
/// run (the env is cleared/absent outside an authorized child).
pub fn nested_lineage_from_env() -> Option<Value> {
    let root = std::env::var(crate::launch::args::SUBAGENT_PARENT_ROOT_RUN_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())?;
    let parent = std::env::var(crate::launch::args::SUBAGENT_PARENT_RUN_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| root.clone());
    let path = std::env::var(crate::launch::args::SUBAGENT_PARENT_PATH_ENV)
        .ok()
        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
        .unwrap_or(Value::Null);
    Some(json!({ "rootRunId": root, "parentRunId": parent, "path": path }))
}

fn update_status(handle: &Arc<AsyncRunHandle>, mutate: impl FnOnce(&mut Value)) {
    let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
    let state_before = status.get("state").cloned();
    mutate(&mut status);
    // R4: `updatedAt` refreshes on EVERY in-memory update — coalescing only
    // affects the disk write frequency, not the document's freshness.
    status["updatedAt"] = json!(iso8601(now_millis()));
    let state_after = status.get("state").cloned();
    // FR-C R2: terminal transitions and any `state`-field change flush
    // synchronously (`writeStatusPayload(immediate=true)`); everything else
    // coalesces at STATUS_WRITE_GATE_MS (FR-C R1).
    let immediate = state_after != state_before
        || state_after
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(is_terminal_state);
    // A terminal document defers its write-failure diagnostic until after
    // the terminal event line (TE17 §3.2); the run is ending either way.
    let terminal_doc = state_after
        .as_ref()
        .and_then(Value::as_str)
        .is_some_and(is_terminal_state);
    if immediate {
        persist_status(handle, &status, terminal_doc);
        with_status_gate(&handle.run_id, |gate| {
            gate.last_write = Some(std::time::Instant::now());
            gate.dirty = false;
        });
        return;
    }
    // Lock order: status write lock is held while taking the gate lock
    // (R3: never the reverse) — the gate is a thin map lookup under the
    // coalescing condition.
    with_status_gate(&handle.run_id, |gate| {
        let due = gate
            .last_write
            .is_none_or(|last| last.elapsed() >= STATUS_WRITE_GATE_MS);
        if due {
            persist_status(handle, &status, false);
            gate.last_write = Some(std::time::Instant::now());
            gate.dirty = false;
        } else {
            // Deferred flush; the next due update coalesces this one, and
            // the terminal/teardown immediate exits cover the tail (R5).
            gate.dirty = true;
        }
    });
}

/// Diagnostic payload for an exhausted status/result write (R7.1.7.1;
/// minimal set per task TE17 §3.2 — `{runId, path, kind, attempts}` plus the
/// error text, mirroring upstream's message-bearing event,
/// subagent-executor.ts:5110-5115 @ 0fc0eebb).
fn write_failure_payload(run_id: &str, path: &Path, error: &std::io::Error) -> Value {
    json!({
        "runId": run_id,
        "path": path.to_string_lossy(),
        "kind": format!("{:?}", error.kind()),
        "attempts": crate::artifacts::write_attempts_for(error),
        "error": error.to_string(),
    })
}

/// Persist one status document, classifying an exhausted write (TE17
/// R7.1.7.1): terminal documents defer their diagnostic until the terminal
/// event line has been appended (consumers see the state first); non-terminal
/// writes emit `run.status_write_failed` immediately, deduped by the
/// degraded latch until a write succeeds again.
/// One status write; tests inject a writer that fails with a lock-class
/// error while the real path is [`crate::artifacts::write_metadata`].
type StatusWriter<'a> = &'a (dyn Fn(&Path, &Value) -> std::io::Result<()> + Sync);

fn persist_status(handle: &Arc<AsyncRunHandle>, status: &Value, terminal_doc: bool) {
    persist_status_with(handle, status, terminal_doc, &|path, status| {
        crate::artifacts::write_metadata(path, status)
    });
}

// Test-only observer invoked right before a status document is written
// (KI-03 ordering assertions run against the on-disk events file).
#[cfg(test)]
type StatusWriteObserver = Box<dyn FnMut(&Value)>;

#[cfg(test)]
thread_local! {
    static STATUS_WRITE_OBSERVER: std::cell::RefCell<Option<StatusWriteObserver>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_status_write_observer<T>(
    observer: impl FnMut(&Value) + 'static,
    f: impl FnOnce() -> T,
) -> T {
    STATUS_WRITE_OBSERVER.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(observer));
    });
    let result = f();
    STATUS_WRITE_OBSERVER.with(|slot| {
        *slot.borrow_mut() = None;
    });
    result
}

fn persist_status_with(
    handle: &Arc<AsyncRunHandle>,
    status: &Value,
    terminal_doc: bool,
    write: StatusWriter<'_>,
) {
    use std::sync::atomic::Ordering;
    let path = handle.run_dir.join("status.json");
    #[cfg(test)]
    STATUS_WRITE_OBSERVER.with(|slot| {
        if let Some(observer) = slot.borrow_mut().as_mut() {
            observer(status);
        }
    });
    match write(&path, status) {
        Ok(()) => {
            handle.status_write_degraded.store(false, Ordering::Relaxed);
        }
        Err(error) => {
            // R110-S23 (#3325, `shouldDeferRunWrite`/`reportStatusWriteFailure`
            // subagent-executor.ts:5978-6022 @ f8248a7d): a status.json held
            // by another process's lock (Windows EPERM/share violation, or a
            // permission error) is recorded as
            // `subagent.workflow.status_write_failed` and retried in the
            // background for up to a minute without blocking — the run's
            // result is still delivered and the file catches up once the
            // lock clears. The host never crashes on it.
            if is_status_lock_error(&error) {
                let message = format!(
                    "Failed to persist async workflow state {}: {error}",
                    path.display()
                );
                if !handle.status_write_degraded.swap(true, Ordering::Relaxed) {
                    append_event(
                        handle.run_dir.as_path(),
                        "subagent.workflow.status_write_failed",
                        json!({ "runId": handle.run_id, "path": path.to_string_lossy(), "error": message }),
                    );
                }
                schedule_status_lock_catch_up(handle.clone());
                return;
            }
            let payload = write_failure_payload(&handle.run_id, &path, &error);
            if terminal_doc {
                *handle
                    .pending_status_write_failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(payload);
            } else if !handle.status_write_degraded.swap(true, Ordering::Relaxed) {
                append_event(handle.run_dir.as_path(), "run.status_write_failed", payload);
            }
        }
    }
}

/// `WORKFLOW_STATUS_LOCK_RETRY_WINDOW_MS` (subagent-executor.ts:3940 @
/// f8248a7d) and the resilient writer's 1 s retry tick.
pub const STATUS_LOCK_RETRY_WINDOW_MS: u64 = 60_000;
pub const STATUS_LOCK_RETRY_DELAY_MS: u64 = 1_000;

/// Whether a failed `status.json` write is a lock/permission error another
/// process may release: `EACCES`/`EPERM` on unix; the Windows share
/// violation (32) and access denied (5) codes elsewhere.
pub fn is_status_lock_error(error: &std::io::Error) -> bool {
    match error.raw_os_error() {
        #[cfg(unix)]
        Some(code) => code == libc::EACCES || code == libc::EPERM,
        #[cfg(not(unix))]
        Some(code) => code == 32 || code == 5,
        None => false,
    }
}

/// The retry loop itself, separated from the spawn so tests can drive it
/// synchronously: every [`STATUS_LOCK_RETRY_DELAY_MS`] write the newest
/// snapshot; stop on the first success or when the window closes (then the
/// exhausted-write diagnostic is recorded like any other failure).
pub async fn status_lock_catch_up_loop(handle: Arc<AsyncRunHandle>) {
    status_lock_catch_up_loop_with(handle, &|path, status| {
        crate::artifacts::write_metadata(path, status)
    })
    .await
}

async fn status_lock_catch_up_loop_with(handle: Arc<AsyncRunHandle>, write: StatusWriter<'_>) {
    use std::sync::atomic::Ordering;
    let path = handle.run_dir.join("status.json");
    let mut waited = 0u64;
    loop {
        tokio::time::sleep(Duration::from_millis(STATUS_LOCK_RETRY_DELAY_MS)).await;
        let newest = status_snapshot(&handle);
        match write(&path, &newest) {
            Ok(()) => {
                handle.status_write_degraded.store(false, Ordering::SeqCst);
                return;
            }
            Err(error) => {
                let still_locked = is_status_lock_error(&error);
                if still_locked {
                    waited += STATUS_LOCK_RETRY_DELAY_MS;
                    if waited < STATUS_LOCK_RETRY_WINDOW_MS {
                        continue;
                    }
                }
                append_event(
                    handle.run_dir.as_path(),
                    "run.status_write_failed",
                    write_failure_payload(&handle.run_id, &path, &error),
                );
                return;
            }
        }
    }
}

fn schedule_status_lock_catch_up(handle: Arc<AsyncRunHandle>) {
    crate::spawn_on_plugin_runtime(status_lock_catch_up_loop(handle));
}

/// Flush a terminal status-write failure after the terminal event line
/// (finish paths call this between `run.finished`/`run.failed`/`control.stop`
/// and the completion notification).
fn flush_pending_status_write_failure(handle: &AsyncRunHandle) {
    if let Some(payload) = handle
        .pending_status_write_failure
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        append_event(handle.run_dir.as_path(), "run.status_write_failed", payload);
    }
}

fn append_event(run_dir: &Path, event: &str, data: Value) {
    let mut line = json!({
        "type": event,
        "ts": iso8601(now_millis()),
    });
    if let (Some(target), Some(source)) = (line.as_object_mut(), data.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    crate::artifacts::append_jsonl(&run_dir.join("events.jsonl"), &line.to_string());
}

// ---------------------------------------------------------------------------
// Budget ledgers (ADR-0019 §4)
// ---------------------------------------------------------------------------

fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    // ADR-0019 §4: ledger/slot file names are `<sha256(sessionId)>.json`
    // (same as upstream).
    let digest = Sha256::digest(input.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Session spawn budget file (spawn-budget.ts `state.subagentSpawns`):
/// `{sessionId, count, configuredLimit, granted, grantHistory}`; spawn before
/// run, atomically bumped, never decremented.
pub struct SpawnBudgetLedger {
    path: PathBuf,
}

impl SpawnBudgetLedger {
    pub fn open(session_id: &str) -> Self {
        let dir = spawn_budgets_dir();
        Self {
            path: dir.join(format!("{}.json", sha256_hex(session_id))),
        }
    }

    fn read(&self) -> Value {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(|| json!({ "count": 0, "granted": 0, "grantHistory": [] }))
    }

    fn write(&self, value: &Value) {
        // TE17 R7.1.7.1: the ledger is a cross-process advisory file with no
        // run-scoped event channel — an exhausted write logs instead of
        // being silently dropped (`let _ =` is banned crate-wide).
        if let Err(error) = crate::artifacts::write_metadata(&self.path, value) {
            tracing::warn!(
                path = %self.path.display(),
                error = %error,
                "spawn-budget ledger write failed after retrying"
            );
        }
    }

    /// Run `body` under the ledger's advisory cross-process lock (flock on a
    /// sibling lockfile): the read-modify-write of `reserve`/`grant` is
    /// atomic against other host processes (ADR-0019 §4 "atomically
    /// bumped"). The lock lives on the fd — a crashed holder releases it
    /// automatically.
    fn with_lock<T>(&self, body: impl FnOnce(&Self) -> T) -> Result<T, String> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            if let Some(parent) = self.path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let lock_path = self.path.with_extension("lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
                .map_err(|e| format!("failed to open the spawn-budget lock: {e}"))?;
            // Safety: flock(2) on a regular file fd we own.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc != 0 {
                return Err("failed to lock the spawn-budget ledger".to_string());
            }
            let result = body(self);
            let _ = file.sync_data();
            Ok(result)
        }
        #[cfg(not(unix))]
        {
            // No flock on this platform — degrade to the unlocked RMW (the
            // ledger still resolves to a whole file via atomic rename).
            Ok(body(self))
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> Value {
        self.read()
    }

    /// `preflight/reserveSpawnBudget` (spawn-budget.ts:59-86): the effective
    /// ceiling is `configured + granted` (grants extend it); the used count
    /// never resets within a session. The check-then-bump runs under the
    /// ledger lock so concurrent hosts cannot oversubscribe.
    pub fn reserve(&self, amount: u64, configured_limit: Option<u64>) -> Result<(), String> {
        self.with_lock(|ledger| {
            let mut state = ledger.read();
            let count = state["count"].as_u64().unwrap_or(0);
            let granted = state["granted"].as_u64().unwrap_or(0);
            if let Some(limit) = configured_limit
                && count + amount > limit + granted {
                    return Err(format!(
                        "Subagent spawn budget exhausted for this session: {} of {} spawns used (grant more with subagent({{action:\"grant-spawn-budget\"}})).",
                        count,
                        limit + granted
                    ));
                }
            state["count"] = json!(count + amount);
            ledger.write(&state);
            Ok(())
        })?
    }

    /// `grantSpawnBudget` (spawn-budget.ts:99-118): grants extend the
    /// effective ceiling; the cumulative grant is capped at the *original*
    /// configured limit (`grantRemaining`). Locked like `reserve`.
    pub fn grant(&self, extra: u64, configured_limit: Option<u64>) -> Result<u64, String> {
        if extra == 0 {
            return Err(
                "action='grant-spawn-budget' requires additional to be a positive integer."
                    .to_string(),
            );
        }
        self.with_lock(|ledger| {
            let mut state = ledger.read();
            let granted = state["granted"].as_u64().unwrap_or(0);
            let Some(limit) = configured_limit else {
                return Err(
                    "The current session has no configured spawn cap, so it does not need a budget grant."
                        .to_string(),
                );
            };
            let grant_remaining = limit.saturating_sub(granted);
            if extra > grant_remaining {
                return Err(format!(
                    "Spawn budget grant rejected: {extra} requested but only {grant_remaining} of the original configured limit remains grantable."
                ));
            }
            let next = granted + extra;
            state["granted"] = json!(next);
            if let Some(history) = state["grantHistory"].as_array_mut() {
                history.push(json!({
                    "at": iso8601(now_millis()),
                    "granted": extra,
                }));
                // grantHistory keeps the last 20 entries (spawn-budget.ts).
                let overflow = history.len().saturating_sub(20);
                for _ in 0..overflow {
                    history.remove(0);
                }
            }
            ledger.write(&state);
            Ok(next)
        })?
    }
}

/// Active async capacity slots (active-async-capacity.ts): one owner file per
/// slot; terminal runs release theirs. File-based so concurrent host
/// processes in the same scope share the ledger.
pub struct ActiveAsyncCapacity {
    dir: PathBuf,
}

impl ActiveAsyncCapacity {
    pub fn open(session_id: &str) -> Self {
        Self {
            dir: spawn_budgets_dir()
                .parent()
                .map(|p| p.join("session-active-async-capacity"))
                .unwrap_or_else(|| {
                    crate::paths::temp_root_dir().join("session-active-async-capacity")
                })
                .join(sha256_hex(session_id)),
        }
    }

    /// Acquire the first free slot ≤ limit; `Err` when all are taken.
    pub fn acquire(&self, run_id: &str, limit: u64) -> Result<PathBuf, String> {
        for slot in 0..limit.max(1) {
            let slot_dir = self.dir.join(format!("slot-{slot}"));
            let owner = slot_dir.join("owner.json");
            if owner.exists() {
                // Steal slots whose owner process died (reconcile semantics).
                if let Some(owner_pid) = std::fs::read_to_string(&owner)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .and_then(|v| v["ownerPid"].as_u64())
                {
                    if !pid_alive(owner_pid) {
                        let _ = std::fs::remove_dir_all(&slot_dir);
                    } else {
                        continue;
                    }
                } else {
                    continue;
                }
            }
            let _ = std::fs::create_dir_all(&slot_dir);
            #[cfg(unix)]
            {
                // Slot dirs are 0700 like upstream (active-async-capacity.ts:
                // 125,244 — `mkdirSync(..., {mode: 0o700})`).
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&slot_dir, std::fs::Permissions::from_mode(0o700));
            }
            let claimed = std::fs::create_dir(slot_dir.join("capacity.claim"));
            if claimed.is_err() {
                continue;
            }
            let owner_payload = json!({
                "reservationToken": run_id,
                "runId": run_id,
                "reservedAt": iso8601(now_millis()),
                "ownerPid": std::process::id(),
                "kind": "runner",
            });
            if let Err(error) = crate::artifacts::write_metadata(&owner, &owner_payload) {
                // TE17 R7.1.7.1: capacity-slot owner files are advisory
                // cross-process markers (no run event channel) — log the
                // exhausted write instead of dropping it silently.
                tracing::warn!(
                    run_id,
                    path = %owner.display(),
                    error = %error,
                    "capacity slot owner write failed after retrying"
                );
            }
            return Ok(slot_dir);
        }
        Err(format!(
            "Active async run limit reached for this session ({limit} concurrent background runs)."
        ))
    }

    pub fn release(&self, slot_dir: &Path) {
        let _ = std::fs::remove_dir_all(slot_dir);
    }
}

pub(crate) fn pid_alive(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    // kill(0) probes liveness without sending a signal.
    #[cfg(unix)]
    {
        // Safety: kill(2) with pid>0 and signal 0.
        let result = unsafe { libc::kill(pid as i32, 0) };
        if result == 0 {
            return true;
        }
        // ESRCH → gone; EPERM → alive but owned by someone else.
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        // Best-effort on non-unix: assume alive so slots are never stolen
        // from running owners.
        let _ = pid;
        true
    }
}

/// Kernel boot-relative start time of `pid` (`/proc/<pid>/stat` field 22,
/// ADR-0019 §3 `ownerBootId`): distinguishes a live pid from a reused one.
pub fn process_boot_id(pid: u64) -> Option<u64> {
    #[cfg(unix)]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after the comm paren (which may contain spaces) — overall
        // field 3 is the first after it, so starttime (field 22) is index 19.
        let after_comm = raw.rsplit_once(')')?.1;
        after_comm
            .split_whitespace()
            .nth(19)
            .and_then(|token| token.parse().ok())
    }
    #[cfg(not(unix))]
    {
        // /proc is linux-only; callers degrade to a plain liveness check.
        let _ = pid;
        None
    }
}

/// Parent pid of `pid` (`/proc/<pid>/stat` field 4).
fn process_parent_pid(pid: u64) -> Option<u64> {
    #[cfg(unix)]
    {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = raw.rsplit_once(')')?.1;
        after_comm
            .split_whitespace()
            .nth(1)
            .and_then(|token| token.parse().ok())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// Refuse to signal the host itself, init, one of the host's ancestors, or a
/// pid that is not a subagent process-group leader. The ledger lives in the
/// parent-owned launch folder, but the reconciler still validates every
/// target before sending a signal (R19-S11: never trust a reported pid).
fn is_safe_reap_target(pid: u64) -> bool {
    if pid == 0 || pid == 1 || pid == u64::from(std::process::id()) {
        return false;
    }
    let mut current = u64::from(std::process::id());
    for _ in 0..64 {
        let Some(parent) = process_parent_pid(current) else {
            break;
        };
        if parent == 0 {
            break;
        }
        if parent == pid {
            return false;
        }
        current = parent;
    }
    #[cfg(unix)]
    {
        // Subagent children are spawned with `process_group(0)`, so a real
        // recorded child is its own group leader. A forged unrelated pid
        // almost never satisfies this.
        if unsafe { libc::getpgid(pid as i32) } != pid as i32 {
            return false;
        }
    }
    true
}

/// Whether `pid` is alive AND started at `boot_id` (pid-reuse guard). A
/// recorded `boot_id` of `None` (non-unix) degrades to a liveness check.
pub(crate) fn pid_matches(pid: u64, boot_id: Option<u64>) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match boot_id {
        Some(expected) => process_boot_id(pid) == Some(expected),
        None => true,
    }
}

/// Crate-visible liveness probe for other run-history surfaces
/// (`foreground_history`); the boot-id guard is the same one the stale-run
/// reconciler uses.
#[cfg(unix)]
pub(crate) fn recorded_pid_matches(pid: u64, boot_id: Option<u64>) -> bool {
    pid_matches(pid, boot_id)
}

/// Persist a spawned child pid for `run_id` (ADR-0019 crash branch): the
/// stale-run reconciler reads these to signal orphaned children whose owner
/// host died. The ledger is parent-owned (launch folder, beside
/// `recovery.json`) so a child cannot seed arbitrary pids through its
/// writable run folder. Append-only, so parallel children never clobber each
/// other. A same-uid malicious child is outside this ledger's threat model;
/// signal targets are still validated (self/init/ancestors/process-group
/// leader) before any kill.
pub fn record_child_pid(run_id: &str, pid: u32) {
    if pid == 0 {
        return;
    }
    let run_dir = async_runs_dir().join(run_id);
    // Only async/detached runs keep a run directory; foreground runs have no
    // reconciler surface (their dispatch dies with the host).
    if !run_dir.is_dir() {
        return;
    }
    let launch_dir = crate::recovery::launch_dir(run_id);
    if crate::paths::create_private_dir_all(&launch_dir).is_err() {
        return;
    }
    crate::artifacts::append_jsonl(
        &crate::recovery::child_pid_ledger_path(run_id),
        &json!({
            "pid": pid,
            "bootId": process_boot_id(pid as u64),
            "startedAt": iso8601(now_millis()),
        })
        .to_string(),
    );
}

/// Read the recorded child pids for a run id (empty when absent).
fn recorded_child_pids(run_id: &str) -> Vec<(u64, Option<u64>)> {
    std::fs::read_to_string(crate::recovery::child_pid_ledger_path(run_id))
        .ok()
        .map(|raw| {
            raw.lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter_map(|entry| {
                    let pid = entry["pid"].as_u64()?;
                    let boot_id = entry["bootId"].as_u64();
                    Some((pid, boot_id))
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Runner lifecycle
// ---------------------------------------------------------------------------

/// The composite body to execute — mirrors the foreground dispatch shapes
/// (single / parallel tasks / chain steps). `Single` carries the full
/// resolved `ChildSpec` so async keeps every foreground field (output, gate,
/// model, cwd, budgets…); only the steer inbox is re-pointed at the run dir.
pub enum AsyncBody {
    Single {
        spec: Box<crate::p1::launch_child::ChildSpec>,
    },
    Tasks {
        entries: Vec<crate::p1::parallel::TaskEntry>,
        concurrency: usize,
        worktree_plan: Option<std::sync::Arc<crate::p1::parallel::WorktreePlan>>,
    },
    Steps {
        steps: Vec<crate::p1::chain::StepSpec>,
        original_task: String,
    },
}

/// Receipt returned to the model immediately (async-execution.ts receipt).
pub fn receipt(run_id: &str, run_dir: &Path) -> Value {
    json!({
        "mode": "async",
        "runId": run_id,
        "status": "running",
        "statusFile": run_dir.join("status.json").to_string_lossy(),
        "eventsFile": run_dir.join("events.jsonl").to_string_lossy(),
        "hint": "Continue other work; completion arrives as a session message. Inspect with subagent({action:\"status\"}); control with stop/interrupt/steer/resume.",
    })
}

/// Seed a pending step with the launch model/thinking when the caller
/// specified them, so status/inspect show the planned model before the
/// child's first terminal result (#2893).
fn pending_step(
    agent: &str,
    model: Option<&str>,
    thinking: Option<&str>,
    key: Option<&str>,
    cwd: Option<&std::path::Path>,
) -> Value {
    pending_step_with_label(agent, model, thinking, key, cwd, None)
}

/// [`pending_step`] with the launch label (V110-04 R110-S17: a labeled run's
/// status step carries `label`, which the status/Fleet rows render as
/// `label (agent)` until the child's `sessionName` lands).
fn pending_step_with_label(
    agent: &str,
    model: Option<&str>,
    thinking: Option<&str>,
    key: Option<&str>,
    cwd: Option<&std::path::Path>,
    label: Option<&str>,
) -> Value {
    let mut step = json!({ "agent": agent, "status": "pending" });
    if let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) {
        step["label"] = json!(label);
    }
    if let Some(key) = key {
        step["key"] = json!(key);
    }
    if let Some(model) = model {
        step["model"] = json!(model);
    }
    if let Some(thinking) = thinking {
        step["thinking"] = json!(thinking);
    }
    // Resume must revive the selected child in its own working directory
    // (`resolveAsyncResumeTarget` carries `cwd`); the launch spec is the only
    // place that knows a per-child override before the child starts.
    if let Some(cwd) = cwd {
        step["cwd"] = json!(cwd.to_string_lossy());
    }
    step
}

/// Initialize the run directory and status document, register the run.
pub fn start_run(run_id: &str, session_id: Option<&str>, body: &AsyncBody) -> Arc<AsyncRunHandle> {
    let run_dir = async_runs_dir().join(run_id);
    // 0700 (C3): the run dir holds status/events/steer messages — task text
    // and model output other local users should not read.
    let _ = crate::paths::create_private_dir_all(&run_dir);
    let _ = std::fs::create_dir_all(run_dir.join("control"));
    let status = Arc::new(RwLock::new(json!({
        "runId": run_id,
        "sessionId": session_id,
        "mode": match body {
            AsyncBody::Single { .. } => "single",
            AsyncBody::Tasks { .. } => "parallel",
            AsyncBody::Steps { .. } => "chain",
        },
        "state": STATE_RUNNING,
        "createdAt": iso8601(now_millis()),
        "updatedAt": iso8601(now_millis()),
        "ownerPid": std::process::id(),
        "ownerBootId": process_boot_id(std::process::id() as u64),
        "steps": [],
    })));
    // R110-S11: a nested launch records its lineage so the root run can
    // aggregate it.
    let lineage = nested_lineage_from_env();
    if let Some(lineage) = &lineage {
        let mut status = status.write().unwrap_or_else(|e| e.into_inner());
        status["rootRunId"] = lineage["rootRunId"].clone();
        status["parentRunId"] = lineage["parentRunId"].clone();
        status["nestedRoute"] = lineage.clone();
    }
    let handle = Arc::new(AsyncRunHandle {
        run_id: run_id.to_string(),
        status: status.clone(),
        control: Arc::new(AsyncControl::default()),
        run_dir: run_dir.clone(),
        started_ms: now_millis(),
        status_write_degraded: std::sync::atomic::AtomicBool::new(false),
        pending_status_write_failure: std::sync::Mutex::new(None),
    });
    {
        let mut current = status.write().unwrap_or_else(|e| e.into_inner());
        let step_agents: Vec<Value> = match body {
            AsyncBody::Single { spec, .. } => {
                vec![pending_step_with_label(
                    &spec.agent_name,
                    spec.model.as_deref(),
                    spec.thinking.as_deref(),
                    None,
                    spec.cwd.as_deref(),
                    spec.label.as_deref(),
                )]
            }
            AsyncBody::Tasks { entries, .. } => entries
                .iter()
                .map(|entry| {
                    pending_step_with_label(
                        &entry.spec.agent_name,
                        entry.spec.model.as_deref(),
                        entry.spec.thinking.as_deref(),
                        Some(&entry.key),
                        entry.spec.cwd.as_deref(),
                        entry.spec.label.as_deref(),
                    )
                })
                .collect(),
            AsyncBody::Steps { steps, .. } => steps
                .iter()
                .map(|step| {
                    pending_step(
                        &step.agent_name,
                        step.model.as_deref(),
                        step.thinking.as_deref(),
                        None,
                        step.cwd.as_deref(),
                    )
                })
                .collect(),
        };
        current["steps"] = Value::Array(step_agents);
        // R110-S04 (#3290): a child launched against a known session file
        // (fork/explicit `sessionFile`, resume) names it from the start; a
        // fresh child's host-assigned file lands on its step with the result.
        let step_session_files: Vec<Option<PathBuf>> = match body {
            AsyncBody::Single { spec, .. } => vec![spec.session_file.clone()],
            AsyncBody::Tasks { entries, .. } => entries
                .iter()
                .map(|entry| entry.spec.session_file.clone())
                .collect(),
            // Chain steps always start a fresh child (no session file).
            AsyncBody::Steps { steps, .. } => steps.iter().map(|_| None).collect(),
        };
        if let Some(steps) = current["steps"].as_array_mut() {
            for (step, session_file) in steps.iter_mut().zip(step_session_files) {
                if let Some(session_file) = session_file {
                    step["sessionFile"] = json!(session_file.to_string_lossy());
                }
            }
        }
    }
    update_status(&handle, |_| {});
    append_event(&run_dir, "run.started", json!({ "runId": run_id }));
    register_run(handle.clone());
    // V19-03 S11: the parent-owned trusted record exists before any child.
    if let Err(error) = crate::recovery::start_record(
        run_id,
        match body {
            AsyncBody::Single { .. } => "single",
            AsyncBody::Tasks { .. } => "parallel",
            AsyncBody::Steps { .. } => "chain",
        },
        session_id,
    ) {
        tracing::warn!(run_id, error = %error, "failed to persist trusted recovery record");
    }
    handle
}

/// #55 foreground detach registration: a blocking supervisor ask detached
/// a foreground single run — register it in `ASYNC_RUNS` so `status`,
/// `wait`, the fleet strip, and `stop` see the still-running child (upstream
/// detaches the blocking attempt into a background job; the rpi
/// continuation task in `runner/foreground.rs` drives it to a terminal
/// state through the normal `finish` path). Mirrors `start_run`'s layout:
/// private run dir, 0700, `run.detached` event, single running step.
pub fn register_detached_run(
    run_id: &str,
    session_id: Option<&str>,
    agent_name: &str,
) -> Arc<AsyncRunHandle> {
    let run_dir = async_runs_dir().join(run_id);
    let _ = crate::paths::create_private_dir_all(&run_dir);
    let _ = std::fs::create_dir_all(run_dir.join("control"));
    let status = Arc::new(RwLock::new(json!({
        "runId": run_id,
        "sessionId": session_id,
        "mode": "single",
        "state": STATE_RUNNING,
        "detached": true,
        "detachReason": "intercom coordination",
        "createdAt": iso8601(now_millis()),
        "updatedAt": iso8601(now_millis()),
        "ownerPid": std::process::id(),
        "ownerBootId": process_boot_id(std::process::id() as u64),
        "steps": [json!({ "agent": agent_name, "status": "running" })],
    })));
    let handle = Arc::new(AsyncRunHandle {
        run_id: run_id.to_string(),
        status,
        control: Arc::new(AsyncControl::default()),
        run_dir,
        started_ms: now_millis(),
        status_write_degraded: std::sync::atomic::AtomicBool::new(false),
        pending_status_write_failure: std::sync::Mutex::new(None),
    });
    append_event(
        handle.run_dir.as_path(),
        "run.detached",
        json!({
            "runId": run_id,
            "reason": "intercom coordination",
        }),
    );
    register_run(handle.clone());
    handle
}

/// #55: terminal projection for a detached foreground run — the
/// continuation task's single seam (step terminal via `record_step_result`,
/// then the shared `finish`: run state transition, result file,
/// completion `sendMessage`, prune). Mirrors the async single path's
/// `record_step_result` + `finish` pair.
pub(crate) async fn finish_detached_with_result(
    handle: &Arc<AsyncRunHandle>,
    result: &crate::runner::foreground::ForegroundRunResult,
    notify: &AsyncNotify,
    child_cwd: &Path,
) {
    record_step_result(handle, 0, result);
    // Detached runs are resumable like async single runs; keep the same
    // terminal projections (the resume reader depends on `sessionFile` and
    // the selected child's `cwd`).
    update_status(handle, |status| {
        status["cwd"] = json!(child_cwd.to_string_lossy());
    });
    set_step_field(handle, 0, |step| {
        step["cwd"] = json!(child_cwd.to_string_lossy());
        if let Some(session_file) = &result.session_file {
            step["sessionFile"] = json!(session_file.to_string_lossy());
        }
        if let Some(paths) = &result.artifact_paths {
            step["artifactPaths"] = paths.to_json();
        }
        if let Some(budget) = &result.tool_budget {
            step["toolBudget"] = budget.clone();
            step["toolBudgetBlocked"] =
                json!(budget.get("outcome") == Some(&json!("hard-blocked")));
        }
    });
    let state = if result.exit_code == 0 {
        STATE_COMPLETE
    } else {
        STATE_FAILED
    };
    finish(handle, state, &result.final_output, notify).await;
}

/// Drive one async run to a terminal state. Called as a spawned runtime
/// task; performs the composite body, updates the status document, writes the
/// result file, notifies the parent session via `sendMessage`, and emits the
/// bus event.
pub async fn drive_run(
    handle: Arc<AsyncRunHandle>,
    mut ctx: RunCtx,
    body: AsyncBody,
    notify: AsyncNotify,
) {
    // Cooperative stop: honor a request that arrived before the child spawn.
    if handle.control.stop_requested() {
        finish_stopped(&handle, &notify).await;
        return;
    }
    // V110-03 FR-D: an interrupt that landed before the first spawn (the
    // receipt-to-spawn window, where the action's ladder found no live child)
    // pauses the run without launching anything — the same early exit the
    // stop above takes.
    if handle.control.interrupt_requested() {
        finish(&handle, STATE_PAUSED, INTERRUPTED_OUTPUT, &notify).await;
        return;
    }
    // TE09 FR-C: single/chain runs mirror each child's currentTool/currentPath
    // into their status steps so `subagent_wait` shows live tool lines
    // (upstream asyncWaitUpdate reads step.currentTool, subagent-wait.ts:327).
    // rpi#29: tasks batches join them — the per-child `child_index` IS the
    // step index, so the same sink serves the parallel path.
    // The dispatch-owned frame sink never crosses into the background task.
    ctx.frame_sink = None;
    // Resume needs the run-level working directory as a fallback when the
    // selected step did not carry a per-child `cwd` override.
    let base_cwd = ctx.base_cwd.to_string_lossy().to_string();
    update_status(&handle, |status| {
        status["cwd"] = json!(base_cwd);
    });
    if matches!(
        body,
        AsyncBody::Single { .. } | AsyncBody::Steps { .. } | AsyncBody::Tasks { .. }
    ) {
        let status_handle = handle.clone();
        ctx.step_status = Some(std::sync::Arc::new(move |index: u32, activity: &Value| {
            project_step_activity(&status_handle, index, activity);
        }));
        // Long-running-guard notices: status + JSONL + session message +
        // event bus. The foreground guard has already deduped/claimed them.
        let control_handle = handle.clone();
        let control_calls = notify.calls;
        let control_config = ctx.control.clone();
        ctx.control_sink = Some(std::sync::Arc::new(
            move |event: &crate::runner::control::ControlEvent| {
                let event_json = serde_json::to_value(event).unwrap_or(Value::Null);
                update_status(&control_handle, |status| {
                    let mut needs =
                        event.to == crate::runner::control::ActivityState::NeedsAttention;
                    let mut long =
                        event.to == crate::runner::control::ActivityState::ActiveLongRunning;
                    if let Some(steps) = status["steps"].as_array() {
                        for step in steps {
                            match step["activityState"].as_str() {
                                Some("needs_attention") => needs = true,
                                Some("active_long_running") => long = true,
                                _ => {}
                            }
                        }
                    }
                    status["activityState"] = json!(if needs {
                        "needs_attention"
                    } else if long {
                        "active_long_running"
                    } else {
                        event.to.as_str()
                    });
                    let events = status["controlEvents"].as_array_mut();
                    if let Some(events) = events {
                        events.push(event_json.clone());
                        if events.len() > 16 {
                            let overflow = events.len() - 16;
                            events.drain(..overflow);
                        }
                    } else {
                        status["controlEvents"] = json!([event_json.clone()]);
                    }
                });
                if let Some(index) = event.index {
                    set_step_field(&control_handle, index as usize, |step| {
                        step["activityState"] = json!(event.to.as_str());
                    });
                }
                let channels: Vec<&str> = control_config
                    .notify_channels
                    .iter()
                    .map(|channel| match channel {
                        crate::runner::control::ControlNotificationChannel::Event => "event",
                        crate::runner::control::ControlNotificationChannel::Async => "async",
                        crate::runner::control::ControlNotificationChannel::Intercom => "intercom",
                    })
                    .collect();
                let notice_text = crate::runner::control::format_control_notice(event);
                append_event(
                    control_handle.run_dir.as_path(),
                    "subagent.control",
                    json!({
                        "event": event_json.clone(),
                        "channels": channels,
                        "noticeText": notice_text.clone(),
                    }),
                );
                if let Some(calls) = &control_calls {
                    use crate::runner::control::ControlNotificationChannel;
                    // Only `needs_attention` becomes a parent message;
                    // upstream `handleSubagentControlNotice` filters
                    // `active_long_running` (status/fleet still carry it).
                    if event.to == crate::runner::control::ActivityState::NeedsAttention
                        && control_config
                            .notify_channels
                            .contains(&ControlNotificationChannel::Async)
                    {
                        let _ = crate::host_call_static(
                            calls,
                            "sendMessage",
                            json!({
                                "message": {
                                    "customType": "subagent_control_notice",
                                    "content": notice_text,
                                    "display": true,
                                    "details": { "event": event_json.clone() },
                                },
                                "options": { "triggerTurn": true },
                            }),
                        );
                    }
                    if control_config
                        .notify_channels
                        .contains(&ControlNotificationChannel::Event)
                    {
                        let _ = crate::host_call_static(
                            calls,
                            "events.emit",
                            json!({
                                "channel": "subagent:control-event",
                                "data": event_json,
                            }),
                        );
                    }
                }
            },
        ));
    }
    let agents = match ctx.discover("both") {
        Ok(agents) => agents,
        Err(error) => {
            finish_failed(&handle, &error, &notify).await;
            return;
        }
    };
    // R7.1.6.3 defence in depth: the dispatch paths already reject explicit
    // output collisions before the receipt, but a programmatically built
    // AsyncBody must not spawn either.
    if let Some(error) = async_body_output_collision(&body, &agents) {
        finish_failed(&handle, &error, &notify).await;
        return;
    }
    match body {
        AsyncBody::Single { mut spec } => {
            let agent = match crate::agents::discover::resolve_agent_name(&agents, &spec.agent_name)
            {
                Ok(Some(agent)) => agent.clone(),
                Ok(None) => {
                    finish_failed(
                        &handle,
                        &crate::agents::discover::unknown_agent_error(&spec.agent_name, &agents),
                        &notify,
                    )
                    .await;
                    return;
                }
                Err(message) => {
                    finish_failed(&handle, &message, &notify).await;
                    return;
                }
            };
            // The run dir steer inbox is the async control surface; every
            // other field keeps its foreground meaning (B2: no silent loss).
            spec.steer_inbox = Some(steer_inbox_dir(&handle.run_dir, 0));
            // Live transcript pointer (#1963): the derived transcript
            // artifact path rides the step from launch so `status
            // view:"transcript"` can read a running child on demand.
            set_step_transcript_path(&handle, &ctx, &spec.agent_name, 0);
            mark_step(&handle, 0, "running");
            emit_async_started(
                notify.calls.as_ref(),
                AsyncStartedChild {
                    run_id: &handle.run_id,
                    session_id: ctx.parent_session_id.as_deref(),
                    step_index: 0,
                    agent_name: &spec.agent_name,
                    agents: &agents,
                    label: spec.label.as_deref(),
                    workflow_key: None,
                    cwd: spec.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                    run_dir: &handle.run_dir,
                },
            );
            match crate::p1::launch_child::run_child_async(&spec, &agent, &ctx).await {
                Ok(outcome) => {
                    record_step_result(&handle, 0, &outcome.result);
                    if let Some(session_file) = &outcome.result.session_file {
                        set_step_field(&handle, 0, |step| {
                            step["sessionFile"] = json!(session_file.to_string_lossy());
                        });
                    }
                    // #1615: the child display name rides the step so status
                    // surfaces can label rows; #1305 records the effective
                    // output mode alongside the saved-output path.
                    set_step_field(&handle, 0, |step| {
                        if let Some(name) = &outcome.session_name {
                            step["sessionName"] = json!(name);
                        }
                        step["outputMode"] = json!(outcome.output_mode);
                    });
                    // Same step fields as the parallel/chain paths so the
                    // completion notice can resolve the saved output path
                    // (R7.1.7.2: `artifactPaths.outputPath` →
                    // `savedOutputPath`, parallel.rs/chain.rs parity).
                    if let Some(paths) = &outcome.result.artifact_paths {
                        set_step_field(&handle, 0, |step| {
                            step["artifactPaths"] = paths.to_json();
                        });
                    }
                    if let Some(saved) = &outcome.saved_output_path {
                        set_step_field(&handle, 0, |step| {
                            step["savedOutputPath"] = json!(saved.to_string_lossy());
                        });
                    }
                    let ok = outcome.result.exit_code == 0;
                    finish(
                        &handle,
                        if ok { STATE_COMPLETE } else { STATE_FAILED },
                        &outcome.result.final_output,
                        &notify,
                    )
                    .await;
                }
                Err(error) => finish_failed(&handle, &error, &notify).await,
            }
        }
        AsyncBody::Tasks {
            entries,
            concurrency,
            worktree_plan,
        } => {
            for (index, _) in entries.iter().enumerate() {
                mark_step(&handle, index, "queued");
            }
            // rpi#29: per-child live transitions — `running` at launch,
            // terminal (status/exitCode/error + live-field drop) as each
            // child settles while the batch keeps running (upstream writes
            // the step terminal inside each task, subagent-runner.ts:
            // 3740-3755; pre-fix every step hung on `queued` until the
            // whole batch finished, misleading subagent_wait readers).
            let event_handle = handle.clone();
            let step_transcripts: Vec<Option<PathBuf>> = entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    ctx.artifacts_dir.as_ref().map(|dir| {
                        crate::artifacts::get_artifact_paths(
                            dir,
                            &ctx.run_id,
                            &entry.spec.agent_name,
                            Some(index as u32),
                        )
                        .transcript_path
                    })
                })
                .collect();
            // R110-S17/S18: each task child announces itself on the bus with
            // its key as `workflowKey` and its label as `description`.
            let started_calls = notify.calls;
            let started_handle = handle.clone();
            let started_session = ctx.parent_session_id.clone();
            let started_agents = agents.clone();
            let started_base_cwd = ctx.base_cwd.clone();
            let started_entries: Vec<(String, Option<String>, Option<PathBuf>)> = entries
                .iter()
                .map(|entry| {
                    (
                        entry.key.clone(),
                        entry.spec.label.clone(),
                        entry.spec.cwd.clone(),
                    )
                })
                .collect();
            let started_entries_agent_names: Vec<String> = entries
                .iter()
                .map(|entry| entry.spec.agent_name.clone())
                .collect();
            let on_step: crate::p1::parallel::ParallelStepSink =
                std::sync::Arc::new(move |index, event| {
                    match event {
                        crate::p1::parallel::ParallelStepEvent::Started => {
                            mark_step(&event_handle, index, "running");
                            if let Some(path) = &step_transcripts[index] {
                                set_step_field(&event_handle, index, |step| {
                                    step["transcriptPath"] = json!(path.to_string_lossy());
                                });
                            }
                            if let Some((key, label, cwd)) = started_entries.get(index) {
                                let agent_name = &started_entries_agent_names[index];
                                let cwd = cwd.as_deref().unwrap_or(started_base_cwd.as_path());
                                emit_async_started(
                                    started_calls.as_ref(),
                                    AsyncStartedChild {
                                        run_id: &started_handle.run_id,
                                        session_id: started_session.as_deref(),
                                        step_index: index,
                                        agent_name,
                                        agents: &started_agents,
                                        label: label.as_deref(),
                                        workflow_key: Some(key),
                                        cwd,
                                        run_dir: &started_handle.run_dir,
                                    },
                                );
                            }
                        }
                        crate::p1::parallel::ParallelStepEvent::Finished {
                            exit_code,
                            error,
                            terminal,
                            details,
                        } => {
                            mark_step(&event_handle, index, terminal.as_status());
                            set_step_field(&event_handle, index, |step| {
                                step["exitCode"] = json!(exit_code);
                                step["terminal"] = json!(terminal.as_status());
                                // V110-03 FR-D: the paused projection carries
                                // `interrupted` (upstream pausedStepResult).
                                if terminal == crate::p1::parallel::StepTerminal::Paused {
                                    step["interrupted"] = json!(true);
                                }
                                if let Some(error) = &error {
                                    step["error"] = json!(error);
                                }
                                if let Some(details) = &details {
                                    apply_step_result_details(step, details);
                                }
                                // Terminal steps drop the live-activity
                                // fields (same rule as record_step_result).
                                clear_step_live_fields(step);
                            });
                        }
                    }
                });
            let control_handle = handle.clone();
            let control_probe: crate::p1::parallel::RunControlProbe =
                std::sync::Arc::new(move || crate::p1::parallel::RunControlFlags {
                    stop_requested: control_handle.control.stop_requested(),
                    interrupt_requested: control_handle.control.interrupt_requested(),
                    drain_requested: control_handle.control.drain_requested(),
                });
            let outcome = crate::p1::parallel::run_parallel_async(
                &entries,
                &agents,
                &ctx,
                concurrency,
                worktree_plan.clone(),
                Some(on_step),
                Some(control_probe),
            )
            .await;
            // Parallel handoff manifest path rides the completion
            // notification (`SubagentNotifyDetails.handoffPath`).
            let handoff_path = worktree_plan.as_ref().and_then(|plan| {
                crate::p1::parallel::finalize_worktree_handoff(plan, &ctx.run_id, &ctx.base_cwd)
            });
            match outcome {
                Ok(outcomes) => {
                    let mut aggregate = String::new();
                    for outcome in outcomes.iter() {
                        aggregate.push_str(outcome.details["finalOutput"].as_str().unwrap_or(""));
                        aggregate.push('\n');
                    }
                    let any_failed = outcomes.iter().any(|o| o.exit_code != 0);
                    finish_with_handoff(
                        &handle,
                        if handle.control.drain_requested() {
                            STATE_STOPPED
                        } else if any_failed {
                            STATE_FAILED
                        } else {
                            STATE_COMPLETE
                        },
                        aggregate.trim(),
                        handoff_path.as_deref(),
                        &notify,
                    )
                    .await;
                }
                Err(error) => finish_failed(&handle, &error, &notify).await,
            }
        }
        AsyncBody::Steps {
            steps,
            original_task,
        } => {
            // Every step goes pending → running at its own launch
            // (upstream subagent-runner.ts:4540-4550); the sink also clears
            // stale live fields and the run-level activity, so a long chain
            // never shows later steps as pending once they start.
            let step_handle = handle.clone();
            // R110-S18: chain steps announce themselves too (no label; the
            // structured chain has no label field).
            let started_calls = notify.calls;
            let started_handle = handle.clone();
            let started_session = ctx.parent_session_id.clone();
            let started_agents = agents.clone();
            let started_base_cwd = ctx.base_cwd.clone();
            let started_steps: Vec<(String, Option<PathBuf>)> = steps
                .iter()
                .map(|step| (step.agent_name.clone(), step.cwd.clone()))
                .collect();
            let on_step: crate::p1::chain::ChainStepSink =
                std::sync::Arc::new(move |event| match event {
                    crate::p1::chain::ChainStepEvent::Started { index } => {
                        begin_step(&step_handle, index);
                        if let Some((agent_name, cwd)) = started_steps.get(index) {
                            emit_async_started(
                                started_calls.as_ref(),
                                AsyncStartedChild {
                                    run_id: &started_handle.run_id,
                                    session_id: started_session.as_deref(),
                                    step_index: index,
                                    agent_name,
                                    agents: &started_agents,
                                    label: None,
                                    workflow_key: None,
                                    cwd: cwd.as_deref().unwrap_or(started_base_cwd.as_path()),
                                    run_dir: &started_handle.run_dir,
                                },
                            );
                        }
                    }
                    crate::p1::chain::ChainStepEvent::Finished { outcome } => {
                        // Per-step terminal projection (upstream writes each
                        // step as it settles, not at chain end).
                        record_chain_step_outcome(&step_handle, &outcome);
                    }
                    crate::p1::chain::ChainStepEvent::Failed { index, error } => {
                        fail_step(&step_handle, index, &error);
                    }
                    crate::p1::chain::ChainStepEvent::Stopped { index } => {
                        stop_step(&step_handle, index);
                    }
                    crate::p1::chain::ChainStepEvent::Paused { index } => {
                        pause_step(&step_handle, index);
                    }
                });
            let control_handle = handle.clone();
            let control_probe: crate::p1::parallel::RunControlProbe =
                std::sync::Arc::new(move || crate::p1::parallel::RunControlFlags {
                    stop_requested: control_handle.control.stop_requested(),
                    interrupt_requested: control_handle.control.interrupt_requested(),
                    drain_requested: control_handle.control.drain_requested(),
                });
            match crate::p1::chain::run_chain_async_with_step_sink(
                &steps,
                &agents,
                &ctx,
                &original_task,
                Some(on_step),
                Some(&control_probe),
            )
            .await
            {
                Ok((completed, failed)) => {
                    // Every step already settled through the chain sink
                    // (`record_chain_step_outcome`); re-classifying here
                    // would downgrade a completed step to stopped when a
                    // stop arrives after it finished. Keep only the chain
                    // terminal transition.
                    let last_output = completed
                        .last()
                        .map(|s| s.output.clone())
                        .unwrap_or_default();
                    match failed {
                        Some(failure) => {
                            let error = failure.error.as_deref().unwrap_or("chain step failed");
                            if handle.control.stop_requested() || handle.control.drain_requested() {
                                finish(&handle, STATE_STOPPED, error, &notify).await
                            } else {
                                finish_failed(&handle, error, &notify).await
                            }
                        }
                        None if handle.control.drain_requested() => {
                            finish(&handle, STATE_STOPPED, &last_output, &notify).await
                        }
                        None => finish(&handle, STATE_COMPLETE, &last_output, &notify).await,
                    }
                }
                Err(error) => {
                    if handle.control.stop_requested() || handle.control.drain_requested() {
                        finish(&handle, STATE_STOPPED, &error, &notify).await
                    } else {
                        finish_failed(&handle, &error, &notify).await
                    }
                }
            }
        }
    }
}

/// Live-activity fields that only make sense while a step is pending or
/// running (upstream `resetStepLiveDetail`, subagent-runner.ts:484-491, and
/// the terminal step writes at :3740-3755).
const STEP_LIVE_FIELDS: [&str; 6] = [
    "currentTool",
    "currentToolArgs",
    "currentToolStartedAt",
    "currentPath",
    "activityState",
    "lastActivityAt",
];

fn clear_step_live_fields(step: &mut Value) {
    if let Some(object) = step.as_object_mut() {
        for key in STEP_LIVE_FIELDS {
            object.remove(key);
        }
    }
}

fn clear_steps_terminal(status: &mut Value) {
    if let Some(steps) = status["steps"].as_array_mut() {
        for step in steps {
            clear_step_live_fields(step);
        }
    }
}

/// Merge the terminal child details that `status`/`resume` need into one
/// step (the same fields `record_step_result` and the single-run path
/// persist). Only additive fields are copied; the caller owns status,
/// exitCode and live-field cleanup.
fn apply_step_result_details(step: &mut Value, details: &Value) {
    for key in [
        "model",
        "thinking",
        "outputPartial",
        "sessionFile",
        "artifactPaths",
        "savedOutputPath",
        "toolBudget",
        "toolBudgetBlocked",
    ] {
        if let Some(value) = details.get(key) {
            step[key] = value.clone();
        }
    }
}

/// Settle queued/pending/running steps that never produced a terminal
/// outcome. Without this, a stop or budget failure leaves `pending` steps in
/// a terminal run (status readers and resume treat them as live).
fn settle_unfinished_steps(status: &mut Value, state: &str, error: &str) {
    let Some(steps) = status["steps"].as_array_mut() else {
        return;
    };
    for step in steps {
        let current = step["status"].as_str().unwrap_or("");
        if matches!(current, "pending" | "queued" | "running") {
            step["status"] = json!(state);
            step["terminal"] = json!(state);
            step["exitCode"] = json!(-1);
            step["error"] = json!(error);
            clear_step_live_fields(step);
        }
    }
}

fn mark_step(handle: &Arc<AsyncRunHandle>, index: usize, state: &str) {
    update_status(handle, |status| {
        if let Some(steps) = status["steps"].as_array_mut()
            && let Some(step) = steps.get_mut(index)
        {
            step["status"] = json!(state);
        }
    });
}

/// One launching background child, as [`emit_async_started`] reports it.
pub(crate) struct AsyncStartedChild<'a> {
    pub run_id: &'a str,
    pub session_id: Option<&'a str>,
    pub step_index: usize,
    pub agent_name: &'a str,
    pub agents: &'a [crate::agents::discover::AgentConfig],
    pub label: Option<&'a str>,
    pub workflow_key: Option<&'a str>,
    pub cwd: &'a Path,
    pub run_dir: &'a Path,
}

/// V110-04 R110-S17/S18 (#3324/#3335, #3318): `subagent:async-started`
/// (`SUBAGENT_ASYNC_STARTED_EVENT`, types.ts:2503 @ f8248a7d) emitted on the
/// extension event bus when a background child launches, so hosts that list
/// running children can tell several runs of the same agent apart. The rpi
/// payload is the upstream subset rpi can fill at launch: `id`/`runId`, the
/// owning `sessionId`, `mode: "single"` per child, the step `index`, the
/// agent name, the run `description` (the launch label, else the agent
/// description, else the agent name — `agentRunDescription`), the child
/// `cwd`, the `asyncDir` and the task `workflowKey` for `tasks` children.
/// Never the task prompt. Observation-only: a missing channel is a no-op.
pub(crate) fn emit_async_started(
    calls: Option<&crate::AsyncHostCalls>,
    child: AsyncStartedChild<'_>,
) {
    let Some(calls) = calls else {
        return;
    };
    let AsyncStartedChild {
        run_id,
        session_id,
        step_index,
        agent_name,
        agents,
        label,
        workflow_key,
        cwd,
        run_dir,
    } = child;
    let agent = crate::agents::discover::resolve_agent_name(agents, agent_name)
        .ok()
        .flatten();
    let mut data = json!({
        "id": run_id,
        "runId": run_id,
        "sessionId": session_id,
        "mode": "single",
        "index": step_index,
        "agent": agent_name,
        "description": crate::p1::launch_child::agent_run_description(agent_name, agent, label),
        "cwd": cwd.to_string_lossy(),
        "asyncDir": run_dir.to_string_lossy(),
    });
    if let Some(key) = workflow_key {
        data["workflowKey"] = json!(key);
    }
    // R110-S11: a nested launch carries its route (upstream `nestedRoute`).
    if let Some(lineage) = nested_lineage_from_env() {
        data["nestedRoute"] = lineage;
    }
    let _ = crate::host_call_static(
        calls,
        "events.emit",
        json!({ "channel": "subagent:async-started", "data": data }),
    );
}

/// Mark a chain step failed when its child never produced an outcome
/// (spawn/dispatch error), so a started step cannot stay `running`.
fn fail_step(handle: &Arc<AsyncRunHandle>, index: usize, error: &str) {
    set_step_field(handle, index, |step| {
        step["status"] = json!("failed");
        step["terminal"] = json!("failed");
        step["exitCode"] = json!(-1);
        step["error"] = json!(error);
        clear_step_live_fields(step);
    });
}

/// Mark a queued chain step stopped when a stop request arrived before its
/// launch (the child never starts).
fn stop_step(handle: &Arc<AsyncRunHandle>, index: usize) {
    set_step_field(handle, index, |step| {
        step["status"] = json!("stopped");
        step["terminal"] = json!("stopped");
        step["exitCode"] = json!(-1);
        step["error"] = json!("Stopped before completion.");
        clear_step_live_fields(step);
    });
}

/// V110-03 FR-D: mark a chain step paused when an interrupt paused the run
/// before its launch (upstream `pausedStepResult`: exit 0, `interrupted`).
fn pause_step(handle: &Arc<AsyncRunHandle>, index: usize) {
    set_step_field(handle, index, |step| {
        step["status"] = json!(STATE_PAUSED);
        step["terminal"] = json!(STATE_PAUSED);
        step["exitCode"] = json!(0);
        step["interrupted"] = json!(true);
        if let Some(object) = step.as_object_mut() {
            object.remove("error");
        }
        clear_step_live_fields(step);
    });
}

/// Step start for chain runs (upstream subagent-runner.ts:4540-4550): mark
/// the step running, drop any prior error/live detail, stamp activity time
/// and clear the run-level activity state.
fn begin_step(handle: &Arc<AsyncRunHandle>, index: usize) {
    let at = now_millis();
    update_status(handle, |status| {
        if let Some(steps) = status["steps"].as_array_mut()
            && let Some(step) = steps.get_mut(index)
        {
            step["status"] = json!("running");
            if let Some(object) = step.as_object_mut() {
                object.remove("error");
            }
            clear_step_live_fields(step);
            step["lastActivityAt"] = json!(at);
        }
        status["lastActivityAt"] = json!(at);
        if let Some(object) = status.as_object_mut() {
            object.remove("activityState");
        }
        sync_aggregate_activity_state(status);
    });
}

/// Recompute the run-level `activityState` from the steps on every step
/// write (subagent-runner.ts:2778-2786 `syncAggregateActivityState`). Without
/// this, a step that finished kept the run in `needs_attention` until
/// `finish`, and `subagent_wait` (which checks attention before terminal)
/// could report attention for a completed run in that window.
fn sync_aggregate_activity_state(status: &mut Value) {
    let mut needs_attention = false;
    let mut active_long_running = false;
    if let Some(steps) = status["steps"].as_array() {
        for step in steps {
            match step["activityState"].as_str() {
                Some("needs_attention") => needs_attention = true,
                Some("active_long_running") => active_long_running = true,
                _ => {}
            }
        }
    }
    if needs_attention {
        status["activityState"] = json!("needs_attention");
    } else if active_long_running {
        status["activityState"] = json!("active_long_running");
    } else if let Some(object) = status.as_object_mut() {
        object.remove("activityState");
    }
}

fn set_step_field(handle: &Arc<AsyncRunHandle>, index: usize, mutate: impl FnOnce(&mut Value)) {
    update_status(handle, |status| {
        if let Some(steps) = status["steps"].as_array_mut()
            && let Some(step) = steps.get_mut(index)
        {
            mutate(step);
        }
        sync_aggregate_activity_state(status);
    });
}

/// Mirror one foreground activity snapshot into an async/detached step. Shared
/// by `drive_run` and the detached continuation so both keep status,
/// `lastActivityAt`, and guard state live.
pub(crate) fn project_step_activity(handle: &Arc<AsyncRunHandle>, index: u32, activity: &Value) {
    set_step_field(handle, index as usize, |step| {
        step["currentTool"] = activity["currentTool"].clone();
        step["currentPath"] = activity["currentPath"].clone();
        // R110-S13: the whole `bash` command for the expanded Fleet view.
        step["currentToolCommand"] = activity["currentToolCommand"].clone();
        step["currentToolCommandTruncated"] = activity["currentToolCommandTruncated"].clone();
        if let Some(started_at) = activity["currentToolStartedAt"].as_u64() {
            step["currentToolStartedAt"] = json!(started_at);
        }
        if let Some(turns) = activity["turnCount"].as_u64() {
            step["turnCount"] = json!(turns);
        }
        if let Some(tools) = activity["toolCount"].as_u64() {
            step["toolCount"] = json!(tools);
        }
        if let Some(activity_state) = activity["activityState"].as_str() {
            step["activityState"] = json!(activity_state);
        } else if let Some(object) = step.as_object_mut() {
            object.remove("activityState");
        }
        if let Some(last_activity) = activity["lastActivityAt"].as_u64() {
            step["lastActivityAt"] = json!(last_activity);
        } else if let Some(object) = step.as_object_mut() {
            object.remove("lastActivityAt");
        }
    });
}

/// Stamp one step's derived transcript artifact path (#1963 live transcript
/// pointer — additive field; absent when artifacts are disabled).
fn set_step_transcript_path(
    handle: &Arc<AsyncRunHandle>,
    ctx: &RunCtx,
    agent_name: &str,
    index: usize,
) {
    let Some(dir) = &ctx.artifacts_dir else {
        return;
    };
    let path =
        crate::artifacts::get_artifact_paths(dir, &ctx.run_id, agent_name, Some(index as u32))
            .transcript_path;
    set_step_field(handle, index, |step| {
        step["transcriptPath"] = json!(path.to_string_lossy());
    });
}

fn record_step_result(
    handle: &Arc<AsyncRunHandle>,
    index: usize,
    result: &crate::runner::foreground::ForegroundRunResult,
) {
    // R7.1.6.1/.2: classify the terminal from the child result + run control
    // state, and persist the effective thinking alongside the other terminal
    // fields (04 §3.3.5, upstream subagent-runner.ts:1601).
    let terminal = crate::p1::parallel::classify_terminal(
        result.exit_code,
        result.timed_out,
        result.process_signal.as_deref(),
        run_control_flags(handle),
    );
    set_step_field(handle, index, |step| {
        step["status"] = json!(terminal.as_status());
        step["terminal"] = json!(terminal.as_status());
        if terminal == crate::p1::parallel::StepTerminal::Paused {
            // V110-03 FR-D R2: the upstream `pausedStepResult` projection —
            // exit 0, `interrupted: true`, no error; the signal death that
            // the ladder produced is the interrupt, not a child failure
            // (subagent-runner.ts:3928-3929/4529-4531 @ v0.90.0).
            step["exitCode"] = json!(0);
            step["interrupted"] = json!(true);
            if let Some(object) = step.as_object_mut() {
                object.remove("error");
                object.remove("stopped");
            }
        } else {
            step["exitCode"] = json!(result.exit_code);
            if let Some(error) = &result.error {
                step["error"] = json!(error);
            }
        }
        if let Some(model) = &result.model {
            step["model"] = json!(model);
        }
        if let Some(thinking) = &result.thinking {
            step["thinking"] = json!(thinking);
        }
        // #2653 (9bc8f2d1): the recovered unfinished text is marked partial
        // on the terminal step.
        if result.output_partial {
            step["outputPartial"] = json!(true);
        }
        // S40 (#3227): a terminal acceptance report closes guidance until an
        // explicit resume; steer/follow-up must not open a new turn.
        if result.acceptance_final {
            step["acceptanceFinal"] = json!(true);
        }
        // Terminal steps drop the live-activity fields (upstream shows
        // currentTool only for pending/running steps).
        clear_step_live_fields(step);
    });
    crate::recovery::update_child_session(
        &handle.run_id,
        index as u32,
        result.session_file.as_deref(),
        terminal.as_status(),
    );
}

/// Persist one settled chain step: terminal classification plus the
/// resume/artifact fields the chain's own details shape does not carry
/// (`sessionFile`, `savedOutputPath`).
fn record_chain_step_outcome(
    handle: &Arc<AsyncRunHandle>,
    outcome: &crate::p1::chain::StepOutcome,
) {
    record_step_result(handle, outcome.index, &outcome.result);
    set_step_field(handle, outcome.index, |step| {
        if let Some(thinking) = &outcome.thinking {
            step["thinking"] = json!(thinking);
        }
        if outcome.timed_out {
            step["timedOut"] = json!(true);
        }
        if let Some(signal) = &outcome.process_signal {
            step["processSignal"] = json!(signal);
        }
        if let Some(session_file) = &outcome.result.session_file {
            step["sessionFile"] = json!(session_file.to_string_lossy());
        }
        if let Some(paths) = &outcome.result.artifact_paths {
            step["artifactPaths"] = paths.to_json();
        }
        if let Some(saved) = outcome.details["savedOutputPath"].as_str() {
            step["savedOutputPath"] = json!(saved);
        }
    });
}

/// Run-level control snapshot for terminal classification (a stop/interrupt
/// can arrive mid-run; the flags are read when the child settles).
fn run_control_flags(handle: &Arc<AsyncRunHandle>) -> crate::p1::parallel::RunControlFlags {
    crate::p1::parallel::RunControlFlags {
        stop_requested: handle.control.stop_requested(),
        interrupt_requested: handle.control.interrupt_requested(),
        drain_requested: handle.control.drain_requested(),
    }
}

/// Output collisions for a composite async body (R7.1.6.3; explicit and
/// inherited-absolute claims, same rule as the dispatch paths).
fn async_body_output_collision(
    body: &AsyncBody,
    agents: &[crate::agents::discover::AgentConfig],
) -> Option<String> {
    let agent_output = |agent_name: &str| {
        crate::agents::discover::resolve_agent_name(agents, agent_name)
            .ok()
            .flatten()
            .and_then(|agent| agent.output.as_deref())
    };
    let claims = match body {
        AsyncBody::Single { .. } => return None,
        AsyncBody::Tasks { entries, .. } => entries
            .iter()
            .filter_map(|entry| {
                crate::p1::parallel::output_claim(
                    format!(
                        "tasks[{}] ({})",
                        entry.spec.child_index, entry.spec.agent_name
                    ),
                    &entry.spec.output,
                    agent_output(&entry.spec.agent_name),
                )
            })
            .collect::<Vec<_>>(),
        AsyncBody::Steps { steps, .. } => steps
            .iter()
            .enumerate()
            .filter_map(|(index, step)| {
                crate::p1::parallel::output_claim(
                    format!("steps[{index}] ({})", step.agent_name),
                    &step.output,
                    agent_output(&step.agent_name),
                )
            })
            .collect::<Vec<_>>(),
    };
    crate::p1::parallel::validate_output_collisions(&claims).err()
}

/// Drive a run and release its capacity slot on any terminal path — named
/// async fn (an async *block* wrapping `drive_run` trips rustc's HRTB-closure
/// limitation, rust#89937).
pub async fn drive_run_and_release(
    handle: Arc<AsyncRunHandle>,
    ctx: RunCtx,
    body: AsyncBody,
    notify: AsyncNotify,
    session_id: Option<String>,
    slot_dir: PathBuf,
) {
    drive_run(handle, ctx, body, notify).await;
    let capacity = ActiveAsyncCapacity::open(session_id.as_deref().unwrap_or("no-session"));
    capacity.release(&slot_dir);
}

/// Completion notification channel (notify.ts): result file first, then
/// `sendMessage`; the result file is removed after the message is accepted.
#[derive(Clone)]
pub struct AsyncNotify {
    pub calls: Option<crate::AsyncHostCalls>,
    /// S45: the owning session, used to defer a wake during manual compaction.
    pub session_id: Option<String>,
}

impl AsyncNotify {
    /// `sendCompletion` (notify.ts:169-187 + buildCompletionDetails
    /// :196-238) over the rpi status document. The wire shape is upstream's:
    /// `{customType: "subagent-notify", content, display}` — the details
    /// live inside the content text and the renderer re-parses
    /// (`parseSubagentNotifyContent`). `display` is true for anything a
    /// completed background run would not show inline (upstream:
    /// `source === "foreground" || status !== "completed"`; rpi has no
    /// detached foreground face, so just the status test).
    async fn send(
        &self,
        handle: &Arc<AsyncRunHandle>,
        state: &str,
        output: &str,
        handoff_path: Option<&Path>,
    ) {
        let status = status_snapshot(handle);
        let run_id = &handle.run_id;
        let result_path = async_results_dir().join(format!("{run_id}.json"));
        let completed_at = now_millis();
        let duration_ms = completed_at.saturating_sub(handle.started_ms);
        let mut result = json!({
            "runId": run_id,
            "state": state,
            "output": output,
            "completedAt": iso8601(completed_at),
            "durationMs": duration_ms,
        });
        if let Some(handoff_path) = handoff_path {
            result["handoffPath"] = json!(handoff_path.to_string_lossy());
        }
        // R110-S11 (#3316): the completion result lists the nested runs a
        // background child of this run launched, filed under the right root.
        let nested = nested_children_for(run_id);
        if !nested.is_empty() {
            result["nestedChildren"] = Value::Array(nested);
        }
        // R7.1.7.3 (#1981): the result file is persisted BEFORE
        // sendMessage — save first, report success after. An exhausted
        // write (R7.1.7.1) flips the notice to failure semantics with the
        // upstream message (subagent-runner.ts:4981-4988 @ 0fc0eebb) and
        // never advertises a saved-output path that does not exist.
        let result_write = crate::artifacts::write_metadata(&result_path, &result);
        if let Err(error) = &result_write {
            append_event(
                handle.run_dir.as_path(),
                "run.result_write_failed",
                write_failure_payload(run_id, &result_path, error),
            );
        }

        let details = completion_details(&CompletionNotice {
            status: &status,
            state,
            output,
            result_write: &result_write,
            result_path: &result_path,
            run_id,
            duration_ms: Some(duration_ms),
            handoff_path,
        });
        if let Some(calls) = &self.calls {
            // S24 leave/take: only deliver into the run's owner session. The
            // host-call channel belongs to the session that launched the run;
            // after a take the status owner changes but the channel does not,
            // so the owner must match BOTH the channel and the active session.
            // A mismatch keeps the result file for `resend_pending_results`
            // when the owner becomes active again.
            let owner = status["sessionId"].as_str();
            let channel_session = self.session_id.as_deref();
            let current = current_session_id();
            let owned = match (owner, channel_session, current.as_deref()) {
                (Some(owner), Some(channel), Some(current)) => owner == channel && owner == current,
                (Some(owner), Some(channel), None) => owner == channel,
                (Some(owner), None, Some(current)) => owner == current,
                _ => true,
            };
            if !owned {
                append_event(
                    handle.run_dir.as_path(),
                    "run.completion_deferred",
                    json!({
                        "runId": run_id,
                        "reason": "owner-session-mismatch",
                        "owner": owner,
                        "channel": channel_session,
                        "current": current,
                    }),
                );
            } else {
                // sendMessage is synchronous through the ABI envelope; acceptance
                // is any non-error response. A failed delivery keeps the result
                // file for `resend_pending_results` on the next session start
                // (#3032/#2968) and records one diagnostic event.
                // The owner may have changed via take; defer against the
                // current owner, not the launch-time binding.
                let notice_session = status["sessionId"].as_str().or(self.session_id.as_deref());
                let trigger_turn = !crate::compaction_wake::defer_wake(notice_session);
                match send_completion_message(calls, &details, trigger_turn) {
                    Ok(()) => {
                        let _ = std::fs::remove_file(&result_path);
                    }
                    Err(error) => {
                        append_event(
                            handle.run_dir.as_path(),
                            "run.result_delivery_failed",
                            json!({
                                "runId": run_id,
                                "error": error,
                                "resultPath": result_path.to_string_lossy(),
                            }),
                        );
                    }
                }
            }
            // Bus event (subagent:async-complete) is observation-only.
            let _ = crate::host_call_static(
                calls,
                "events.emit",
                json!({
                    "channel": "subagent:async-complete",
                    "data": { "runId": run_id, "state": state },
                }),
            );
        }
    }
}

/// Inputs for one completion notice.
struct CompletionNotice<'a> {
    status: &'a Value,
    state: &'a str,
    output: &'a str,
    result_write: &'a std::io::Result<()>,
    result_path: &'a Path,
    run_id: &'a str,
    duration_ms: Option<u64>,
    handoff_path: Option<&'a Path>,
}

/// Build the notification details from a status document. Shared by the
/// terminal send and the session-start resend path.
fn completion_details(notice: &CompletionNotice<'_>) -> crate::messages::SubagentNotifyDetails {
    let steps = notice.status["steps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let (notify_status, notice_output, output_path) = resolve_notice(
        notice.state,
        notice.output,
        &steps,
        notice.result_write,
        notice.result_path,
    );
    let agent = steps
        .iter()
        .rev()
        .find_map(|step| step["agent"].as_str().map(str::to_string))
        .unwrap_or_else(|| {
            notice.status["mode"]
                .as_str()
                .unwrap_or("unknown")
                .to_string()
        });
    let session_file = steps
        .iter()
        .find_map(|step| step["sessionFile"].as_str().map(str::to_string));
    crate::messages::SubagentNotifyDetails {
        agent,
        status: notify_status,
        source: None,
        task_info: None,
        result_preview: notice_output,
        duration_ms: notice.duration_ms,
        run_id: Some(notice.run_id.to_string()),
        output_path,
        handoff_path: notice.handoff_path.map(|p| p.to_string_lossy().to_string()),
        // R110-S06: the kept-branch lines ride the completion notice; they
        // are read back from the written handoff manifest.
        kept_branches: notice
            .handoff_path
            .and_then(crate::p1::worktree::read_handoff_reference)
            .map(|reference| {
                reference
                    .kept_branches
                    .into_iter()
                    .map(|kept| (kept.branch, kept.tip))
                    .collect()
            })
            .unwrap_or_default(),
        session_label: session_file.as_deref().map(|_| "Session file".to_string()),
        session_value: session_file,
    }
}

/// Send one completion message. `Err` means the host rejected the call; the
/// caller decides whether to keep the result file for a later retry.
fn send_completion_message(
    calls: &crate::AsyncHostCalls,
    details: &crate::messages::SubagentNotifyDetails,
    trigger_turn: bool,
) -> Result<(), String> {
    let content = crate::messages::format_single_completion(details);
    let display = details.status != "completed";
    let message = json!({
        "customType": "subagent-notify",
        "content": content,
        "display": display,
    });
    // triggerTurn wakes the parent session; the rpi host default is false
    // (notify.ts:178-182: `result.triggerTurn !== false`, true by default).
    let response = crate::host_call_static(
        calls,
        "sendMessage",
        json!({ "message": message, "options": { "triggerTurn": trigger_turn } }),
    );
    match response.get("error") {
        None => Ok(()),
        Some(error) => Err(error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string())),
    }
}

/// Resend completion notices whose original `sendMessage` failed (the run
/// outlived the host that launched it, or the host call errored). Runs at
/// each parent `session_start`; a successful send removes the result file,
/// so a notice is not duplicated. `MAX_RESEND` bounds the scan.
pub fn resend_pending_results(calls: &crate::AsyncHostCalls, session_id: Option<&str>) {
    // No current session id means no safe recipient: upstream replays only
    // the notices bound to the starting session.
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return;
    };
    const MAX_RESEND: usize = 20;
    let Ok(entries) = std::fs::read_dir(async_results_dir()) else {
        return;
    };
    let mut attempted = 0usize;
    for entry in entries.flatten() {
        if attempted >= MAX_RESEND {
            break;
        }
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(result) = serde_json::from_str::<Value>(&raw) else {
            tracing::warn!(path = %path.display(), "skipping corrupt pending async result");
            continue;
        };
        let Some(run_id) = result["runId"].as_str() else {
            continue;
        };
        let status = match read_run_status(run_id) {
            Ok(Some(status)) => status,
            // A corrupt/missing status must not abort the scan (#3042).
            _ => continue,
        };
        // Never deliver another session's result into this parent context.
        if status["sessionId"].as_str() != Some(session_id) {
            continue;
        }
        if !matches!(
            status["state"].as_str().unwrap_or(""),
            STATE_COMPLETE
                | STATE_FAILED
                | STATE_STOPPED
                | STATE_PAUSED
                | STATE_REJECTED
                | STATE_PARTIAL
        ) {
            continue;
        }
        let state = result["state"].as_str().unwrap_or(STATE_COMPLETE);
        let output = result["output"].as_str().unwrap_or_default();
        let handoff = result["handoffPath"].as_str().map(std::path::PathBuf::from);
        let duration_ms = result["durationMs"].as_u64();
        attempted += 1;
        let details = completion_details(&CompletionNotice {
            status: &status,
            state,
            output,
            result_write: &Ok(()),
            result_path: &path,
            run_id,
            duration_ms,
            handoff_path: handoff.as_deref(),
        });
        if send_completion_message(calls, &details, true).is_ok() {
            let _ = std::fs::remove_file(&path);
            let _ = crate::host_call_static(
                calls,
                "events.emit",
                json!({
                    "channel": "subagent:async-complete",
                    "data": { "runId": run_id, "state": state },
                }),
            );
        }
    }
}

/// Saved output artifact path from the run's step records (R7.1.7.2):
/// `artifactPaths.outputPath` first, `savedOutputPath` as fallback — same
/// resolution as render.rs `artifact_output_path` / upstream
/// `childSavedOutputPath` (notify.ts:160-163 @ 0fc0eebb).
fn saved_output_path(steps: &[Value]) -> Option<String> {
    steps.iter().rev().find_map(|step| {
        step.get("artifactPaths")
            .and_then(|paths| paths.get("outputPath"))
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .or_else(|| {
                step.get("savedOutputPath")
                    .and_then(Value::as_str)
                    .filter(|path| !path.is_empty())
            })
            .map(str::to_string)
    })
}

/// Notice resolution for one completion (TE17 R7.1.7.2/.3): how the result
/// write outcome shapes the notice. `Ok` keeps the run's real terminal
/// status and may advertise the saved output path; `Err` (retry ladder
/// exhausted, R7.1.7.1) flips the notice to failure semantics with the
/// upstream message (subagent-runner.ts:4981-4988 @ 0fc0eebb) and never
/// advertises an output path. Pure — unit-tested with injected failures.
fn resolve_notice(
    state: &str,
    output: &str,
    steps: &[Value],
    result_write: &std::io::Result<()>,
    result_path: &Path,
) -> (&'static str, String, Option<String>) {
    // V110-03 FR-D: a paused run notifies as `paused` (the renderer already
    // projects `paused` with the ■ warning family), never as a failure.
    let status: &'static str = match state {
        STATE_COMPLETE => "completed",
        STATE_STOPPED => "stopped",
        STATE_PAUSED => "paused",
        _ => "failed",
    };
    match result_write {
        Ok(()) => (status, output.to_string(), saved_output_path(steps)),
        Err(error) => (
            "failed",
            format!(
                "Failed to write result file {}: {}",
                result_path.display(),
                error
            ),
            None,
        ),
    }
}

/// `finish` without a handoff manifest (single/chain paths).
async fn finish(handle: &Arc<AsyncRunHandle>, state: &str, output: &str, notify: &AsyncNotify) {
    finish_with_handoff(handle, state, output, None, notify).await;
}

/// V110-03 FR-D R2 (R5.4.1): the step/run output of an interrupted run —
/// upstream `result.finalOutput = "Interrupted. Waiting for explicit next
/// action."` (execution.ts:1445 @ v0.90.0). Replaces whatever the killed
/// child produced; the child's partial text is not a paused result.
pub const INTERRUPTED_OUTPUT: &str = "Interrupted. Waiting for explicit next action.";

/// V110-03 FR-D R2: the run document of an interrupted run — `state=paused`,
/// `interrupted=true`, every unfinished step `paused` (exit 0, no error),
/// live-activity fields dropped (upstream `interruptRunner()` sets
/// `statusPayload.state = "paused"` and rewrites running steps to `paused`).
fn pause_unfinished_steps(status: &mut Value) {
    let Some(steps) = status["steps"].as_array_mut() else {
        return;
    };
    for step in steps {
        let current = step["status"].as_str().unwrap_or("");
        // A step the interrupt already flipped to `paused` is re-projected
        // idempotently (exit 0, `interrupted`, no error).
        if matches!(current, "pending" | "queued" | "running" | STATE_PAUSED) {
            step["status"] = json!(STATE_PAUSED);
            step["terminal"] = json!(STATE_PAUSED);
            step["exitCode"] = json!(0);
            step["interrupted"] = json!(true);
            if let Some(object) = step.as_object_mut() {
                object.remove("error");
            }
            clear_step_live_fields(step);
        }
    }
}

async fn finish_with_handoff(
    handle: &Arc<AsyncRunHandle>,
    state: &str,
    output: &str,
    handoff_path: Option<&Path>,
    notify: &AsyncNotify,
) {
    let drained = handle.control.drain_requested();
    let stopped = handle.control.stop_requested() || drained;
    // V110-03 FR-D R2/R3: an interrupt pauses the run (`paused`, resumable);
    // a stop requested alongside it wins — upstream `stopRunner` sets
    // `interrupted = false` and rewrites paused results to stopped.
    let interrupted = !stopped && handle.control.interrupt_requested();
    let state = if stopped {
        STATE_STOPPED
    } else if interrupted {
        STATE_PAUSED
    } else {
        state
    };
    let output = if interrupted {
        INTERRUPTED_OUTPUT
    } else {
        output
    };
    // KI-03 (V110-04): the terminal event line is appended BEFORE the
    // terminal status document lands, so a consumer that observes the
    // terminal `status.json` (or the in-memory transition the wait loop
    // polls) always finds `run.finished` already in `events.jsonl`; the
    // previous order let `subagent_wait` return in the window between the
    // two and an immediate events read miss the line.
    //
    // Upstream has no `subagent.run.finished` for a paused run — the
    // lifecycle line is the single `subagent.run.paused` that
    // `interrupt_run_for_session` appends at the interrupt moment; rpi keeps
    // the same single `run.paused` (the terminal status write, result file
    // and completion notice below still happen because the runner task ends).
    if !interrupted {
        append_event(
            handle.run_dir.as_path(),
            "run.finished",
            json!({ "runId": handle.run_id, "state": state }),
        );
    }
    update_status(handle, |status| {
        status["state"] = json!(state);
        status["processTerminal"] = json!({
            "kind": "runner-exit",
            "at": iso8601(now_millis()),
        });
        if stopped {
            status["stopped"] = json!(true);
            status["stoppedReason"] = json!(if drained {
                "drain-request"
            } else {
                "stop-request"
            });
        }
        if interrupted {
            status["interrupted"] = json!(true);
            if let Some(object) = status.as_object_mut() {
                // A pause is not a failure: drop any error an earlier
                // update recorded (upstream paused results carry no error).
                object.remove("error");
            }
        }
        if let Some(object) = status.as_object_mut() {
            object.remove("activityState");
            object.remove("lastActivityAt");
        }
        if interrupted {
            pause_unfinished_steps(status);
        } else {
            let (unfinished_state, unfinished_error) = if stopped {
                ("stopped", "Stopped before completion.")
            } else if state == STATE_COMPLETE {
                ("failed", "Run finished before this step settled.")
            } else {
                ("failed", "Run failed before this step settled.")
            };
            settle_unfinished_steps(status, unfinished_state, unfinished_error);
        }
        clear_steps_terminal(status);
    });
    crate::recovery::finish_record(&handle.run_id, state);
    crate::p1::supervisor::clear_progress_for_run(&handle.run_id);
    // Terminal status-write failures surface after the terminal event line
    // (TE17 R7.1.7.1: state first, diagnostic second).
    flush_pending_status_write_failure(handle);
    // A terminal child cannot consume a supervisor reply; close its asks so
    // they do not keep a later wait/drain yielding on a dead run.
    crate::p1::supervisor::close_requests_for_run_with_kind(
        &handle.run_id,
        if stopped {
            "stopped"
        } else if interrupted {
            "interrupted"
        } else {
            "closed"
        },
    );
    notify.send(handle, state, output, handoff_path).await;
    // Terminal handle stays registered (see prune_terminal_runs): wait/stop
    // poll this table for the terminal transition.
    prune_terminal_runs();
}

async fn finish_failed(handle: &Arc<AsyncRunHandle>, error: &str, notify: &AsyncNotify) {
    if handle.control.stop_requested() || handle.control.drain_requested() {
        finish(handle, STATE_STOPPED, error, notify).await;
        return;
    }
    // V110-03 FR-D R2: an interrupted child dies by signal (the ladder),
    // which reads as a launch/child failure here — the interrupt owns that
    // exit, so the run pauses instead of failing.
    if handle.control.interrupt_requested() {
        finish(handle, STATE_PAUSED, error, notify).await;
        return;
    }
    // A stop/drain request already routed to `finish` above; this path is
    // only a genuine failure (upstream `stopRunner` outranks child failures).
    let state = STATE_FAILED;
    // KI-03 (V110-04): the terminal event line precedes the terminal status
    // document (see `finish_with_handoff`).
    append_event(
        handle.run_dir.as_path(),
        "run.failed",
        json!({ "runId": handle.run_id, "error": error }),
    );
    update_status(handle, |status| {
        status["state"] = json!(state);
        status["processTerminal"] = json!({
            "kind": "runner-exit",
            "at": iso8601(now_millis()),
        });
        status["error"] = json!(error);
        if let Some(object) = status.as_object_mut() {
            object.remove("activityState");
            object.remove("lastActivityAt");
        }
        // A failed chain leaves its last step with live activity fields
        // (currentTool/activityState); terminal steps must not keep them, or
        // `subagent_wait` can report attention for a dead run.
        settle_unfinished_steps(status, "failed", error);
        clear_steps_terminal(status);
    });
    flush_pending_status_write_failure(handle);
    crate::recovery::finish_record(&handle.run_id, state);
    crate::p1::supervisor::close_requests_for_run_with_kind(&handle.run_id, "closed");
    notify.send(handle, state, error, None).await;
    prune_terminal_runs();
}

async fn finish_stopped(handle: &Arc<AsyncRunHandle>, notify: &AsyncNotify) {
    finish(handle, STATE_STOPPED, "Stopped before completion.", notify).await;
}

// ---------------------------------------------------------------------------
// Control actions (control-channel.ts file semantics)
// ---------------------------------------------------------------------------

/// Steer inbox dir for child `<index>` of a run (control-channel.ts
/// `steer-targets/<index>`).
pub fn steer_inbox_dir(run_dir: &Path, index: usize) -> PathBuf {
    run_dir
        .join("control")
        .join("steer-targets")
        .join(index.to_string())
}

/// `SteerRequest` (control-channel.ts:66-77) written into the child inbox.
///
/// Delivery gates (R7.1.8.1/.2, #1980/#1976/#1983 — checked in order, all
/// BEFORE any filesystem write so a rejected steer leaves no half-written
/// inbox or `control.steer` event):
/// 1. unknown id → error;
/// 2. terminal/shutdown state → `… cannot be steered` (same terminal set
///    as `find_active_run`);
/// 3. single-child run blocked on an unanswered supervisor ask →
///    `need_decision` guidance listing the request ids (upstream
///    `steerAsyncRun`'s pending-ask gate, async-steering-action.ts:44-58 @
///    0fc0eebb — applies only to `mode == "single"`, exactly one
///    running/pending step, target index 0);
/// 4. explicit target index out of range / non-steerable child → error
///    naming the available range;
/// 5. no steerable child at all → error.
pub fn deliver_steer(
    run_id: &str,
    message: &str,
    mode: &str,
    target_index: Option<usize>,
    current_session: Option<&str>,
) -> Result<Value, String> {
    let handle =
        find_run(run_id).ok_or_else(|| format!("No active background run matches '{run_id}'."))?;
    if !run_owned_by(&handle, current_session) {
        return Err(format!("No active background run matches '{run_id}'."));
    }
    let status = status_snapshot(&handle);
    let state = status["state"].as_str().unwrap_or("").to_string();
    if is_terminal_state(&state) {
        // #1976/#1983: a run past shutdown never accepts steering — report
        // instead of queueing a request no child will read.
        return Err(format!(
            "Background run {} is {state} and cannot be steered. Inspect it with subagent({{ action: \"status\", id: \"{id}\" }}); if it is resumable, continue with subagent({{ action: \"resume\", id: \"{id}\", task: \"<continuation>\" }}).",
            handle.run_id,
            id = handle.run_id
        ));
    }
    let steps: Vec<Value> = status["steps"].as_array().cloned().unwrap_or_default();
    if steps
        .iter()
        .any(|step| step["acceptanceFinal"].as_bool() == Some(true))
    {
        return Err(
            "Child completed its acceptance report; resume it for further guidance.".to_string(),
        );
    }
    // S40: the child writes this marker as soon as its final assistant
    // message is an acceptance report, before the run records the terminal
    // step. Steer must be rejected during that finishing window too.
    if steer_inbox_dir(&handle.run_dir, target_index.unwrap_or(0))
        .join("steer-inbox-closed.json")
        .exists()
    {
        return Err(
            "Child completed its acceptance report; resume it for further guidance.".to_string(),
        );
    }
    let step_live = |step: &Value| {
        matches!(
            step["status"].as_str(),
            Some("running") | Some("pending") | Some("queued")
        )
    };
    // Pending-ask gate (#1980): single-child runs only.
    if status["mode"].as_str() == Some("single")
        && steps.len() == 1
        && target_index.unwrap_or(0) == 0
        && steps.first().is_some_and(&step_live)
    {
        let asks = crate::p1::supervisor::pending_asks(&handle.run_id, 0);
        if !asks.is_empty() {
            return Err(steer_needs_decision_message(&handle.run_id, &asks));
        }
    }
    let index = target_index.unwrap_or(0);
    if let Some(explicit) = target_index {
        if steps.is_empty() || explicit >= steps.len() {
            return Err(format!(
                "Background run {} has {} children. Index {explicit} is out of range.",
                handle.run_id,
                steps.len()
            ));
        }
        let step = &steps[explicit];
        if !step_live(step) {
            let step_state = step["status"].as_str().unwrap_or("unknown");
            return Err(format!(
                "Background run {} child {explicit} is {step_state} and cannot be steered. Inspect it with subagent({{ action: \"status\", id: \"{run}\" }}); if it is resumable, continue with subagent({{ action: \"resume\", id: \"{run}\", task: \"<continuation>\" }}).",
                handle.run_id,
                run = handle.run_id
            ));
        }
    } else if !steps.is_empty() && !steps.iter().any(step_live) {
        return Err(format!(
            "Background run {} has no running child to steer.",
            handle.run_id
        ));
    }
    let inbox = steer_inbox_dir(&handle.run_dir, index);
    std::fs::create_dir_all(&inbox).map_err(|e| e.to_string())?;
    let request_id = crate::runner::budget::random_run_id();
    let request = json!({
        "type": "steer",
        "id": request_id,
        "ts": iso8601(now_millis()),
        "message": message,
        "mode": match mode {
            "steer" | "follow_up" | "auto" => mode,
            _ => "steer",
        },
        "targetIndex": index,
    });
    let request_path = inbox.join(format!("{request_id}.json"));
    std::fs::write(&request_path, request.to_string()).map_err(|e| e.to_string())?;
    append_event(
        handle.run_dir.as_path(),
        "control.steer",
        json!({ "runId": handle.run_id, "id": request_id, "targetIndex": index }),
    );
    Ok(request)
}

/// The #1980 rejection text: the parent must answer the pending ask first;
/// each ask's request id is rendered as a ready-to-paste `subagent_supervisor`
/// reply call (upstream shapes the same guidance,
/// async-steering-action.ts:50-57).
fn steer_needs_decision_message(run_id: &str, asks: &[Value]) -> String {
    let ambiguous = asks.len() > 1;
    let replies = asks
        .iter()
        .map(|ask| {
            let id = ask["id"].as_str().unwrap_or("?");
            format!(
                "subagent_supervisor({{\"action\":\"reply\",\"replyTo\":\"{id}\",\"message\":\"<explicit answer>\"}})"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "need_decision: steering not delivered or queued — background run {run_id} is blocked on {} pending supervisor ask(s). No reply was attempted. Reply explicitly{} first:\n{replies}",
        asks.len(),
        if ambiguous {
            " to the intended request ID"
        } else {
            ""
        }
    )
}

/// Read a finished or live run's status.json by id (resume lookup). The id
/// is model-controlled and joins a filesystem path — path-shaped ids are
/// rejected before the lookup (C1). A corrupt status file is a parse error,
/// not "run not found" (FR-D R2 / #3042): callers must not silently skip an
/// explicitly named bad run.
pub fn read_run_status(run_id: &str) -> Result<Option<Value>, String> {
    if crate::paths::ensure_safe_component(run_id, "Run id").is_err() {
        return Ok(None);
    }
    if let Some(handle) = find_run(run_id) {
        return Ok(Some(status_snapshot(&handle)));
    }
    let path = async_runs_dir().join(run_id).join("status.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Failed to read status for run '{run_id}' at {}: {error}",
                path.display()
            ));
        }
    };
    let status: Value = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "Corrupt status for run '{run_id}' at {}: {error}",
            path.display()
        )
    })?;
    // V19-03 S11 (#3116): the status file must name the run whose folder it
    // sits in; a mismatch is refused with both names instead of resuming the
    // id the child-controlled file claims.
    if let Some(named) = status["runId"].as_str()
        && named != run_id
    {
        return Err(format!(
            "Status file '{}' names run '{}', but the run directory is '{}'; resume is refused.",
            path.display(),
            named,
            run_id
        ));
    }
    Ok(Some(status))
}

/// `requestAsyncInterrupt`: pause marker; the run becomes `paused` and can
/// be `resume`d. V110-03 FR-D (R5.4.1–R5.4.3): the interrupt is immediate —
/// the status document flips to `paused` (running steps `paused`) and the
/// live child's process group receives the TERM→3 s→KILL ladder, so the
/// child aborts its current turn instead of running to natural completion.
/// Upstream `interruptRunner()` (subagent-runner.ts:3412-3439 @ v0.90.0):
/// state/steps first, then `interruptActiveChildren()`.
#[allow(dead_code)]
pub fn interrupt_run(query: &str) -> Result<Value, String> {
    interrupt_run_for_session(query, None)
}

/// V19-03 S24: owner-scoped interrupt — a run owned by another session is
/// invisible to this one (local ownership; no cross-window routing).
pub fn interrupt_run_for_session(
    query: &str,
    current_session: Option<&str>,
) -> Result<Value, String> {
    let handle =
        find_active_run(query).ok_or_else(|| format!("No active async run matches '{query}'."))?;
    if !run_owned_by(&handle, current_session) {
        return Err(format!("No active async run matches '{query}'."));
    }
    handle.control.request_interrupt();
    // V19-03 S11: a paused run is resumable; the trusted record must say so.
    crate::recovery::set_record_state(&handle.run_id, STATE_PAUSED);
    let control_dir = handle.run_dir.join("control");
    let _ = std::fs::create_dir_all(&control_dir);
    let _ = std::fs::write(
        control_dir.join("interrupt.json"),
        json!({ "requestId": crate::runner::budget::random_run_id(), "ts": iso8601(now_millis()) })
            .to_string(),
    );
    append_event(
        handle.run_dir.as_path(),
        "control.interrupt",
        json!({ "runId": handle.run_id }),
    );
    // The run is paused from this moment (upstream writes `state: "paused"`
    // and marks running steps before aborting the child); the run task's
    // exit classification keeps it paused (`interrupt_requested`, never
    // `stopped`) and `finish` re-asserts the terminal projection.
    update_status(&handle, |status| {
        status["state"] = json!(STATE_PAUSED);
        status["interrupted"] = json!(true);
        if let Some(object) = status.as_object_mut() {
            object.remove("activityState");
            object.remove("lastActivityAt");
        }
        if let Some(steps) = status["steps"].as_array_mut() {
            for step in steps {
                if step["status"].as_str() == Some("running") {
                    step["status"] = json!(STATE_PAUSED);
                    step["terminal"] = json!(STATE_PAUSED);
                    step["interrupted"] = json!(true);
                    clear_step_live_fields(step);
                }
            }
        }
    });
    crate::runner::foreground::interrupt_children_for_run(&handle.run_id);
    append_event(
        handle.run_dir.as_path(),
        "run.paused",
        json!({ "runId": handle.run_id }),
    );
    Ok(status_snapshot(&handle))
}

/// V110-03 FR-A R4 ([RPI-OWN]): the active (non-terminal) runs owned by
/// `current_session`, newest first, for the id-less control-action error.
/// `None` keeps the single-window default (every run).
pub fn list_active_run_ids_for_session(current_session: Option<&str>, limit: usize) -> Vec<String> {
    let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    let mut active: Vec<(u64, String)> = runs
        .values()
        .filter(|handle| run_owned_by(handle, current_session))
        .filter(|handle| {
            let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
            !is_terminal_state(status["state"].as_str().unwrap_or(""))
        })
        .map(|handle| (handle.started_ms, handle.run_id.clone()))
        .collect();
    active.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    active.into_iter().take(limit).map(|(_, id)| id).collect()
}

/// V19-03 S24: run ownership is the parent session id recorded at launch
/// (a fork gets a new id). `None` on either side keeps the local default
/// (single-window hosts).
pub fn run_owned_by(handle: &AsyncRunHandle, current_session: Option<&str>) -> bool {
    let status = handle
        .status
        .read()
        .unwrap_or_else(|error| error.into_inner());
    status_owned_by(&status, current_session)
}

/// Ownership check for a status snapshot (list/fleet/wait surfaces).
pub fn status_owned_by(status: &Value, current_session: Option<&str>) -> bool {
    let Some(current) = current_session else {
        return true;
    };
    match status["sessionId"].as_str() {
        Some(owner) => owner == current,
        None => true,
    }
}

/// All live runs for the status listing.
pub fn list_runs() -> Vec<Value> {
    let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    runs.values().map(|h| status_snapshot(h)).collect()
}

/// Live runs owned by `current_session` (S24: list/status must not expose
/// another session's runs). `None` keeps the single-window default.
pub fn list_runs_for_session(current_session: Option<&str>) -> Vec<Value> {
    let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    // R110-S11: nested children a run's background child launched ride each
    // owned run's document (`nestedChildren`).
    runs.values()
        .filter(|handle| run_owned_by(handle, current_session))
        .map(|h| status_snapshot_with_nested(h))
        .collect()
}

/// S12: result files whose completion notice has not reached this session
/// yet. A result file is removed after a successful `sendMessage`.
pub fn pending_result_count(session_id: Option<&str>) -> usize {
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return 0;
    };
    let Ok(entries) = std::fs::read_dir(async_results_dir()) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(result) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(run_id) = result["runId"].as_str() else {
            continue;
        };
        let status = async_runs_dir().join(run_id).join("status.json");
        let Ok(raw) = std::fs::read_to_string(status) else {
            continue;
        };
        let Ok(status) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if status["sessionId"].as_str() == Some(session_id) {
            count += 1;
        }
    }
    count
}

/// S12: move this process's live run ownership to the successor session.
pub fn reassign_owner(old_session: &str, new_session: &str) {
    if old_session.is_empty() || new_session.is_empty() || old_session == new_session {
        return;
    }
    let handles: Vec<Arc<AsyncRunHandle>> = ASYNC_RUNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for handle in handles {
        let owned = {
            let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
            status["sessionId"].as_str() == Some(old_session)
        };
        if owned {
            update_status(&handle, |status| {
                status["sessionId"] = json!(new_session);
            });
        }
    }
    // Runs retained on disk but not in this process's registry.
    let Ok(entries) = std::fs::read_dir(async_runs_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path().join("status.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut status) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if status["sessionId"].as_str() != Some(old_session) {
            continue;
        }
        status["sessionId"] = json!(new_session);
        status["updatedAt"] = json!(iso8601(now_millis()));
        let _ = crate::artifacts::write_metadata(&path, &status);
    }
}

/// Has any run in the non-terminal states? (auto-drain probe)
fn has_outstanding_work() -> bool {
    let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    runs.values().any(|h| {
        matches!(
            status_snapshot(h)["state"].as_str().unwrap_or(""),
            STATE_QUEUED | STATE_RUNNING
        )
    })
}

/// `drainOutstandingWork` (auto-drain.ts L37-73): headless `agent_end` —
/// wait for every outstanding run to reach a terminal state, bounded by the
/// total drain budget (default 30min). Returns an error on timeout.
pub async fn drain_outstanding_work(
    timeout_ms: u64,
    yield_on_pending_asks_for: Option<&str>,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    while has_outstanding_work() {
        // TE38 W7 (#2202 @ b72714de): a headless parent at agent_end cannot
        // answer supervisor asks — if this session owns an unanswered
        // blocking ask, yield immediately (upstream `drainOutstandingWork`
        // breaks on `hasPendingSupervisorRequest`) instead of burning the
        // drain budget on children nobody can unblock.
        if let Some(session_id) = yield_on_pending_asks_for
            && crate::p1::supervisor::has_pending_blocking_requests(session_id)
        {
            tracing::info!("auto-drain yielded: pending supervisor ask for session {session_id}");
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "Timed out waiting for background subagent runs to finish before exit.".to_string(),
            );
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Ok(())
}

/// Session-shutdown harvest (ADR-0019 interactive branch): stop everything,
/// bounded wait, then the P0 shutdown sweep reaps the children.
pub async fn harvest_for_shutdown() {
    let handles: Vec<Arc<AsyncRunHandle>> = {
        let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        runs.values().cloned().collect()
    };
    // One shared signal ladder for every live child of every run. Runs that
    // already finished stay in the registry (status/wait retention) but have
    // no live children, so this is a no-op — it must not pay the 3s grace per
    // retained run (a background-work session could carry dozens).
    let run_ids: Vec<String> = handles.iter().map(|handle| handle.run_id.clone()).collect();
    crate::runner::foreground::request_stop_for_runs(&run_ids);
    for handle in &handles {
        handle.control.request_stop();
        update_status(handle, |status| {
            if status["state"].as_str() == Some(STATE_RUNNING)
                || status["state"].as_str() == Some(STATE_QUEUED)
            {
                status["state"] = json!(STATE_STOPPED);
                status["stopped"] = json!(true);
                status["stoppedReason"] = json!("host-shutdown");
                if let Some(object) = status.as_object_mut() {
                    object.remove("activityState");
                    object.remove("lastActivityAt");
                }
                settle_unfinished_steps(status, "stopped", "Stopped before completion.");
                clear_steps_terminal(status);
            }
        });
        append_event(
            &handle.run_dir,
            "control.stop",
            json!({ "runId": handle.run_id, "reason": "host-shutdown" }),
        );
        // The host-shutdown stop is terminal too: surface a deferred
        // status-write failure after the terminal event (TE17 R7.1.7.1).
        flush_pending_status_write_failure(handle);
        crate::p1::supervisor::close_requests_for_run_with_kind(&handle.run_id, "stopped");
        crate::recovery::finish_record(&handle.run_id, STATE_STOPPED);
        unregister_run(&handle.run_id);
    }
}

/// Stale-run reconciliation at plugin init (ADR-0019 crash branch): runs
/// stuck in queued/running whose owner host pid is dead get their recorded
/// children signalled (SIGTERM → bounded poll → SIGKILL, bootId-guarded
/// against pid reuse) and are then marked failed(stale).
/// S49 (#3261): result files are written before the final status; when the
/// owner died in that window the result is better evidence than a generic
/// "stale" failure. Mirrors upstream `readResultRepairData` /
/// `terminalStatusFromResult` (stale-run-reconciler.ts:120-208).
struct ResultRepairData {
    state: &'static str,
    error: Option<String>,
    results: Vec<Value>,
}

fn read_result_repair_data(run_id: &str) -> Option<ResultRepairData> {
    let path = async_results_dir().join(format!("{run_id}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let state = if data["success"].as_bool() == Some(true) {
        STATE_COMPLETE
    } else {
        match data["state"].as_str() {
            Some("stopped") => STATE_STOPPED,
            Some("rejected") => STATE_REJECTED,
            Some("partial") => STATE_PARTIAL,
            Some("paused") => STATE_PAUSED,
            _ if data["exitCode"].as_i64() == Some(0) => STATE_PAUSED,
            _ => STATE_FAILED,
        }
    };
    let error = data["error"]
        .as_str()
        .map(str::trim)
        .filter(|error| !error.is_empty())
        .map(str::to_string)
        .or_else(|| {
            data["results"].as_array().and_then(|results| {
                results.iter().find_map(|child| {
                    (child["success"].as_bool() == Some(false))
                        .then(|| child["error"].as_str().map(str::trim))
                        .flatten()
                        .filter(|error| !error.is_empty())
                        .map(str::to_string)
                })
            })
        });
    Some(ResultRepairData {
        state,
        error,
        results: data["results"].as_array().cloned().unwrap_or_default(),
    })
}

fn apply_result_repair(status: &mut Value, repair: &ResultRepairData, now: u64) {
    let now_iso = iso8601(now);
    status["state"] = json!(repair.state);
    if let Some(error) = &repair.error
        && matches!(repair.state, STATE_FAILED | STATE_PARTIAL)
    {
        status["error"] = json!(error);
    }
    status["updatedAt"] = json!(now_iso);
    status["endedAt"] = status
        .get("endedAt")
        .cloned()
        .filter(|value| !value.is_null())
        .unwrap_or_else(|| json!(now_iso));
    if repair.state == STATE_STOPPED {
        status["stopped"] = json!(true);
    }
    if let Some(object) = status.as_object_mut() {
        object.remove("activityState");
        object.remove("lastActivityAt");
    }
    if let Some(steps) = status["steps"].as_array_mut() {
        for (index, step) in steps.iter_mut().enumerate() {
            let live = matches!(
                step["status"].as_str(),
                Some("running") | Some("pending") | Some("queued")
            );
            if !live {
                continue;
            }
            let child = repair.results.get(index);
            let child_state = match child.and_then(|child| child["success"].as_bool()) {
                Some(true) => STATE_COMPLETE,
                Some(false) => STATE_FAILED,
                None => repair.state,
            };
            step["status"] = json!(child_state);
            step["endedAt"] = json!(now_iso);
            if let Some(started) = step["startedAt"].as_u64()
                && step["durationMs"].is_null()
            {
                step["durationMs"] = json!(now.saturating_sub(started));
            }
            step["exitCode"] = json!(if matches!(child_state, STATE_COMPLETE | STATE_PAUSED) {
                0
            } else {
                1
            });
            if let Some(error) = child
                .and_then(|child| child["error"].as_str())
                .filter(|error| !error.trim().is_empty())
                && matches!(child_state, STATE_FAILED | STATE_PARTIAL | STATE_STOPPED)
            {
                step["error"] = json!(error);
            }
            if child_state == STATE_STOPPED {
                step["stopped"] = json!(true);
            }
            if let Some(child) = child {
                for key in ["sessionFile", "sessionName", "model", "thinking"] {
                    if step.get(key).is_none_or(Value::is_null)
                        && let Some(value) = child.get(key).cloned()
                    {
                        step[key] = value;
                    }
                }
            }
        }
    }
}

pub fn reconcile_stale_runs() {
    let Ok(entries) = std::fs::read_dir(async_runs_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let run_dir = entry.path();
        let status_path = run_dir.join("status.json");
        let Ok(raw) = std::fs::read_to_string(&status_path) else {
            continue;
        };
        let Ok(mut status) = serde_json::from_str::<Value>(&raw) else {
            // FR-D R2: skip one corrupt status, warn, keep sweeping the rest.
            tracing::warn!(
                path = %status_path.display(),
                "skipping corrupt async status during stale-run reconciliation"
            );
            continue;
        };
        if !matches!(
            status["state"].as_str().unwrap_or(""),
            STATE_QUEUED | STATE_RUNNING
        ) {
            continue;
        }
        let owner_alive = status["ownerPid"]
            .as_u64()
            .map(|pid| pid_matches(pid, status["ownerBootId"].as_u64()))
            .unwrap_or(false);
        if owner_alive {
            // Another live host process owns it — do not touch.
            continue;
        }
        // Reap the orphaned children (ADR-0019: "signal and reap"): the
        // recorded pids survive the host crash in an independent process
        // group and would otherwise hang forever on the full stdout pipe.
        let mut reaped = Vec::new();
        let run_id = status["runId"].as_str().unwrap_or_default();
        for (pid, boot_id) in recorded_child_pids(run_id) {
            if !pid_matches(pid, boot_id) {
                continue;
            }
            if !is_safe_reap_target(pid) {
                append_event(
                    &run_dir,
                    "run.reconcile_skipped_pid",
                    json!({ "reason": "unsafe-target", "pid": pid }),
                );
                continue;
            }
            reap_orphan_pid(pid);
            reaped.push(pid);
        }
        // S49: a result file written before the owner died carries the real
        // outcome; only runs without one get the generic stale failure.
        let repaired = read_result_repair_data(run_id);
        if let Some(repair) = &repaired {
            apply_result_repair(&mut status, repair, now_millis());
        } else {
            status["state"] = json!(STATE_FAILED);
            status["error"] = json!("stale: owning host process exited before the run finished");
            status["updatedAt"] = json!(iso8601(now_millis()));
            if let Some(object) = status.as_object_mut() {
                object.remove("activityState");
                object.remove("lastActivityAt");
            }
            settle_unfinished_steps(
                &mut status,
                "failed",
                "stale: owning host process exited before the run finished",
            );
            clear_steps_terminal(&mut status);
        }
        let write_result = crate::artifacts::write_metadata(&status_path, &status);
        append_event(
            &run_dir,
            "run.reconciled",
            json!({
                "reason": "owner-dead",
                "repairedState": status["state"],
                "reapedChildPids": reaped,
            }),
        );
        // The run is terminal now; close its pending supervisor asks so a
        // later wait/drain does not keep yielding on a dead owner.
        if let Some(run_id) = status["runId"].as_str() {
            crate::p1::supervisor::close_requests_for_run_with_kind(run_id, "interrupted");
        }
        // The reconciled write is terminal: a failure surfaces after
        // run.reconciled (TE17 R7.1.7.1 — no run handle exists here, so the
        // event carries the runId from the status document).
        if let Err(error) = write_result {
            let run_id = status["runId"].as_str().unwrap_or("unknown");
            append_event(
                &run_dir,
                "run.status_write_failed",
                write_failure_payload(run_id, &status_path, &error),
            );
        }
    }
}

/// V19-03 S09 (#3098): remove finished run folders on disk. A run whose
/// child session file still exists is kept for 90 days (resumable), any
/// other finished run for 30; active runs are never touched. The trusted
/// launch folder is removed with its run. Best-effort: a failed removal is a
/// warning, not a host exit.
pub fn cleanup_expired_runs() {
    let runs_dir = async_runs_dir();
    let launches_dir = crate::paths::temp_root_dir().join("async-subagent-launches");
    cleanup_expired_runs_in(&runs_dir, &launches_dir);
}

/// [`cleanup_expired_runs`] over explicit runs and launch directories. The
/// process-global temp root is shared by every test in this binary; the
/// retention tests drive this seam with an isolated sandbox so a concurrent
/// sweep cannot observe or reclaim another test's runs (KI-31).
fn cleanup_expired_runs_in(runs_dir: &Path, launches_dir: &Path) {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let now = std::time::SystemTime::now();
    let Ok(entries) = std::fs::read_dir(runs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let run_dir = entry.path();
        if !run_dir.is_dir() {
            continue;
        }
        let status_path = run_dir.join("status.json");
        let Ok(raw) = std::fs::read_to_string(&status_path) else {
            // A run folder without status is not a finished run this sweep
            // owns; stale reconciliation handles the crash branch.
            continue;
        };
        let Ok(status) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if matches!(
            status["state"].as_str().unwrap_or(""),
            STATE_QUEUED | STATE_RUNNING | STATE_PAUSED
        ) {
            continue;
        }
        let run_id = status["runId"]
            .as_str()
            .map(str::to_string)
            .or_else(|| entry.file_name().to_str().map(str::to_string));
        let Some(run_id) = run_id else {
            continue;
        };
        let age = status_path
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let session_exists = status["sessionFile"]
            .as_str()
            .map(|file| Path::new(file).is_file())
            .unwrap_or(false)
            || status["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|step| step["sessionFile"].as_str())
                .any(|file| Path::new(file).is_file());
        let max_age = if session_exists {
            90 * DAY_MS
        } else {
            30 * DAY_MS
        };
        if age <= max_age {
            continue;
        }
        // R110-S22 (#3326, `workflowKeepsChildren` async-retention.ts
        // :245-283 @ f8248a7d): a finished run past the window is reclaimed
        // together with its nested children — but kept while any of them is
        // still running, queued or resumable (paused). The children are
        // judged by the same sweep on their own state and age.
        if nested_children_active_in(runs_dir, &run_id) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(&run_dir) {
            tracing::warn!(run_id = %run_id, error = %error, "failed to remove expired async run");
            continue;
        }
        let _ = std::fs::remove_dir_all(launches_dir.join(&run_id));
        crate::p1::supervisor::close_requests_for_run_with_kind(&run_id, "expired");
    }
    // Orphaned launch folders (run folder already gone): 30 days.
    if let Ok(entries) = std::fs::read_dir(launches_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let age = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or(0);
            if age > 30 * DAY_MS {
                // A launch folder belongs to a run folder; the run sweep owns
                // its retention (30/90 days, paused kept). Only remove truly
                // orphaned folders, otherwise a 31-day-old launch folder
                // would delete the trusted record of a 90-day resumable run.
                let run_id = entry.file_name().to_string_lossy().to_string();
                if runs_dir.join(&run_id).exists() {
                    continue;
                }
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

/// Signal ladder for one orphaned child pid, bounded (the reconciler runs on
/// the plugin init path): SIGTERM, poll up to 1s, then SIGKILL.
fn reap_orphan_pid(pid: u64) {
    #[cfg(unix)]
    {
        // Safety: kill(2) with a checked pid.
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + Duration::from_millis(1000);
        while std::time::Instant::now() < deadline {
            if !pid_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// Wait for runs to reach a terminal state (`subagent_wait` core,
/// subagent-wait.ts waitForSubagents subset): first-terminal (default) or
/// all-terminal, bounded by `timeout_ms`.
pub async fn wait_for_runs(
    id: Option<&str>,
    all: bool,
    timeout_ms: u64,
    on_update: Option<&(dyn Fn(&str) + Send + Sync)>,
    is_aborted: Option<&(dyn Fn() -> bool + Send + Sync)>,
) -> Result<Value, String> {
    wait_for_runs_with_session_asks(id, all, timeout_ms, on_update, is_aborted, None, true).await
}

/// `subagent_wait` with the #2345 session-wide supervisor barrier: besides
/// the per-run attention check (#1315), the wait yields when the
/// orchestrator session owns ANY unanswered blocking ask — including asks
/// from runs outside the waited set (e.g. an owned nested child waiting on
/// `contact_supervisor`; upstream `hasPendingSupervisorRequest` wiring,
/// wait-tool.ts:577/752).
pub async fn wait_for_runs_with_session_asks(
    id: Option<&str>,
    all: bool,
    timeout_ms: u64,
    on_update: Option<&(dyn Fn(&str) + Send + Sync)>,
    is_aborted: Option<&(dyn Fn() -> bool + Send + Sync)>,
    orchestrator_session_id: Option<&str>,
    stop_on_attention: bool,
) -> Result<Value, String> {
    let started = std::time::Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms.max(1));
    let is_terminal = |state: &str| {
        matches!(
            state,
            STATE_COMPLETE
                | STATE_FAILED
                | STATE_STOPPED
                | STATE_PAUSED
                | STATE_REJECTED
                | STATE_PARTIAL
        )
    };
    // subagent-wait.ts:552-566: the wait tracks the runs ACTIVE WHEN IT
    // STARTED (`initialAsyncIds`) — runs launched during the wait never
    // join, and runs already terminal before it are not waitable (the id
    // path picks from the active candidates only, :518-545).
    let initial_ids: Vec<String> = {
        let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        match id {
            Some(query) => {
                let resolve = || {
                    runs.values()
                        .find(|h| h.run_id == query)
                        .or_else(|| {
                            let mut prefix_matches: Vec<_> = runs
                                .values()
                                .filter(|h| h.run_id.starts_with(query))
                                .collect();
                            if prefix_matches.len() == 1 {
                                prefix_matches.pop()
                            } else {
                                None
                            }
                        })
                        .filter(|h| {
                            let status = h.status.read().unwrap_or_else(|e| e.into_inner());
                            !is_terminal(status["state"].as_str().unwrap_or(""))
                                && status_owned_by(&status, orchestrator_session_id)
                        })
                        .map(|h| h.run_id.clone())
                };
                match resolve() {
                    Some(run_id) => vec![run_id],
                    // Unknown or already-terminal id (subagent-wait.ts:549).
                    None => {
                        return Err(format!(
                            "No active run matched \"{query}\". Nothing to wait for."
                        ));
                    }
                }
            }
            None => runs
                .values()
                .filter(|h| {
                    let status = h.status.read().unwrap_or_else(|e| e.into_inner());
                    !is_terminal(status["state"].as_str().unwrap_or(""))
                        && status_owned_by(&status, orchestrator_session_id)
                })
                .map(|h| h.run_id.clone())
                .collect(),
        }
    };
    if initial_ids.is_empty() {
        // subagent-wait.ts:548-551 (no provider items in rpi).
        return Err(
            "No active async runs or registered provider work in this session. Nothing to wait for."
                .to_string(),
        );
    }
    // V13-03 FR-B: signature of the last on_update frame pushed by the
    // poll loop (None = never pushed → first round always pushes).
    let mut last_signature: Option<String> = None;
    loop {
        // #1315 attention (upstream stops the wait on supervisor asks in
        // BOTH stopOnAttention modes, subagent-wait.ts:618-622): a waited
        // run blocked on an unanswered ask returns early — otherwise the
        // wait would burn its whole window on a child that cannot proceed.
        // Run-scoped (upstream `needsAttention`): any child of the run, not
        // just child 0 (review round 1, problem 2).
        for run_id in &initial_ids {
            let asks = crate::p1::supervisor::pending_asks_for_run(run_id);
            if let Some(ask) = asks.first() {
                let request_id = ask["id"].as_str().unwrap_or("?").to_string();
                let child_index = ask["childIndex"].as_u64().unwrap_or(0);
                let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
                let snapshots: Vec<Value> = initial_ids
                    .iter()
                    .filter_map(|id| {
                        runs.get(id.as_str())
                            .map(|h| status_snapshot_with_nested(h))
                    })
                    .collect();
                drop(runs);
                return Ok(json!({
                    "waited": 0,
                    "all": all,
                    "attention": {
                        "runId": run_id,
                        "requestId": request_id,
                        "childIndex": child_index,
                    },
                    "runs": snapshots,
                }));
            }
        }
        // Long-running guard: a waited run/step that transitioned to
        // needs_attention stops the wait only when the call opted in
        // (`stopOnAttention`, default true). Supervisor asks above always
        // stop, preserving the existing #1315 contract.
        if stop_on_attention {
            let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            for run_id in &initial_ids {
                let Some(handle) = runs.get(run_id.as_str()) else {
                    continue;
                };
                let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
                // A terminal run cannot need attention any more. Terminal
                // handles stay registered for the wait/status poll, so a
                // stale step `activityState` (or a step left live by an
                // older writer) must not outrank the terminal result.
                if is_terminal(status["state"].as_str().unwrap_or("")) {
                    continue;
                }
                let step_attention = status["steps"].as_array().and_then(|steps| {
                    steps.iter().enumerate().find_map(|(position, step)| {
                        (step["activityState"].as_str() == Some("needs_attention")).then(|| {
                            json!({
                                "index": position,
                                "agent": step.get("agent").and_then(Value::as_str).unwrap_or(""),
                            })
                        })
                    })
                });
                let run_attention = status["activityState"].as_str() == Some("needs_attention");
                if run_attention || step_attention.is_some() {
                    let snapshots: Vec<Value> = initial_ids
                        .iter()
                        .filter_map(|id| runs.get(id.as_str()).map(|h| status_snapshot(h)))
                        .collect();
                    let mut attention = json!({
                        "runId": run_id,
                        "reason": "needs_attention",
                        "activityState": "needs_attention",
                    });
                    if let Some(step) = step_attention {
                        attention["childIndex"] = step["index"].clone();
                        attention["agent"] = step["agent"].clone();
                    }
                    drop(status);
                    drop(runs);
                    return Ok(json!({
                        "waited": 0,
                        "all": all,
                        "attention": attention,
                        "runs": snapshots,
                    }));
                }
            }
        }
        // #2345 session-wide supervisor barrier: yield for pending blocking
        // asks this orchestrator session owns outside the waited runs.
        if let Some(session_id) = orchestrator_session_id
            && !session_id.is_empty()
            && crate::p1::supervisor::has_pending_blocking_requests(session_id)
        {
            let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            let snapshots: Vec<Value> = initial_ids
                .iter()
                .filter_map(|id| runs.get(id.as_str()).map(|h| status_snapshot(h)))
                .collect();
            drop(runs);
            return Ok(json!({
                "waited": 0,
                "all": all,
                "wait": {
                    "reason": "supervisor_request",
                    "timedOut": false,
                    "activeRunIds": initial_ids,
                },
                "runs": snapshots,
                "text": "Wait yielded for a pending supervisor request. Background work remains active and will continue after the supervisor reply.",
            }));
        }
        // User abort (extension-ABI abort-channel gap): the wait tool is a
        // synchronous dispatch the runtime cannot cancel, so it polls the
        // probe each cycle and returns promptly. The runs themselves keep
        // going — an aborted wait interrupts the *wait*, not the work
        // (upstream semantics: abort rejects the wait promise only).
        if let Some(is_aborted) = is_aborted
            && is_aborted()
        {
            let snapshots: Vec<Value> = {
                let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
                initial_ids
                    .iter()
                    .filter_map(|run_id| runs.get(run_id.as_str()).map(|h| status_snapshot(h)))
                    .collect()
            };
            return Ok(json!({
                "waited": 0,
                "all": all,
                "aborted": true,
                "runs": snapshots,
            }));
        }
        let snapshots: Vec<Value> = {
            // Single lock acquisition: `find_run` takes the same mutex and
            // std::sync::Mutex is not reentrant (deadlock otherwise).
            let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            initial_ids
                .iter()
                .filter_map(|run_id| runs.get(run_id.as_str()).map(|h| status_snapshot(h)))
                .collect()
        };
        let terminal: Vec<&Value> = snapshots
            .iter()
            .filter(|s| is_terminal(s["state"].as_str().unwrap_or("")))
            .collect();
        if !terminal.is_empty() && (!all || terminal.len() == snapshots.len()) {
            // FR-B R3: the frame right before returning must be pushed (the
            // terminal state otherwise never reaches on_update — the result
            // text itself rides the tool result, not this channel).
            if let Some(on_update) = on_update {
                on_update(&async_wait_update(
                    &snapshots,
                    0,
                    started.elapsed().as_millis() as u64,
                ));
            }
            return Ok(json!({
                "waited": terminal.len(),
                "all": all,
                "runs": terminal,
            }));
        }
        if let Some(on_update) = on_update {
            // Only the still-active subset of the initial set renders
            // (subagent-wait.ts:578-581 `activeInitialRuns`).
            let still_active: Vec<Value> = snapshots
                .iter()
                .filter(|s| !is_terminal(s["state"].as_str().unwrap_or("")))
                .cloned()
                .collect();
            // FR-B R1/R2 (V13-03): round dirty-check — a frame signature
            // of the snapshots the frame renders + the elapsed SECONDS (pure
            // sub-second drift is not a change). An unchanged steady wait
            // pushes nothing (audit #9: the 250ms poll had no dirty check).
            let elapsed_secs = started.elapsed().as_secs();
            let signature = serde_json::to_string(
                &json!({ "runs": still_active, "elapsed_secs": elapsed_secs }),
            )
            .unwrap_or_default();
            if last_signature.as_deref() != Some(signature.as_str()) {
                on_update(&async_wait_update(
                    &still_active,
                    0,
                    started.elapsed().as_millis() as u64,
                ));
                last_signature = Some(signature);
            }
        }
        if std::time::Instant::now() >= deadline {
            // FR-B R3: final frame before the timeout return.
            if let Some(on_update) = on_update {
                let still_active: Vec<Value> = snapshots
                    .iter()
                    .filter(|s| !is_terminal(s["state"].as_str().unwrap_or("")))
                    .cloned()
                    .collect();
                on_update(&async_wait_update(
                    &still_active,
                    0,
                    started.elapsed().as_millis() as u64,
                ));
            }
            return Ok(json!({
                "waited": 0,
                "all": all,
                "timedOut": true,
                "runs": snapshots,
            }));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// `asyncWaitUpdate` (subagent-wait.ts:322-338) over rpi status snapshots:
/// the headline plus one activity line per active step, joined with " · ",
/// then the run list below. rpi has no background provider items, so
/// `provider_count` is always 0 (the template keeps the upstream shape).
pub fn async_wait_update(runs: &[Value], provider_count: usize, elapsed_ms: u64) -> String {
    let mut headline_parts = vec![format!(
        "Waiting {} for {} async run(s) and {} provider item(s).",
        crate::runner::display::format_duration(elapsed_ms),
        runs.len(),
        provider_count,
    )];
    for run in runs {
        let steps = run["steps"].as_array().cloned().unwrap_or_default();
        let active: Vec<&Value> = steps
            .iter()
            .filter(|step| matches!(step["status"].as_str(), Some("pending") | Some("running")))
            .collect();
        if active.is_empty() {
            headline_parts.push(format!(
                "{}: {}",
                run["runId"].as_str().unwrap_or_default(),
                run["state"].as_str().unwrap_or_default(),
            ));
            continue;
        }
        for step in active {
            let current = match step["activityState"].as_str() {
                Some("needs_attention") => "needs attention".to_string(),
                Some("active_long_running") => "active long-running".to_string(),
                _ => match step["currentTool"].as_str() {
                    Some(tool) => tool.to_string(),
                    None if step["status"].as_str() == Some("pending") => "queued".to_string(),
                    None => "thinking…".to_string(),
                },
            };
            let mut line = format!("{}: {current}", step["agent"].as_str().unwrap_or_default());
            if let Some(path) = step["currentPath"].as_str() {
                line.push_str(&format!(" {}", crate::runner::display::shorten_path(path)));
            }
            headline_parts.push(line);
        }
    }
    let headline = headline_parts.join(" · ");
    let run_list = if runs.is_empty() {
        String::new()
    } else {
        format_async_run_list(runs)
    };
    [headline, run_list]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `formatActivityFacts` subset (async-status.ts:489-503) over a status
/// step: tool + running duration, currentPath, turns, tool count. Absent
/// fields drop (upstream filters undefined).
fn format_step_activity(step: &Value, now_ms: u64) -> Option<String> {
    let mut facts: Vec<String> = Vec::new();
    if let Some(activity) = step["activityState"].as_str() {
        facts.push(match activity {
            "needs_attention" => "needs attention".to_string(),
            "active_long_running" => "active long-running".to_string(),
            other => other.to_string(),
        });
    }
    if let Some(tool) = step["currentTool"].as_str() {
        let duration = step["currentToolStartedAt"]
            .as_u64()
            .map(|started| crate::runner::display::format_duration(now_ms.saturating_sub(started)));
        match duration {
            Some(duration) => facts.push(format!("tool {tool} {duration}")),
            None => facts.push(format!("tool {tool}")),
        }
    }
    if let Some(path) = step["currentPath"].as_str() {
        facts.push(crate::runner::display::shorten_path(path));
    }
    if let Some(turns) = step["turnCount"].as_u64() {
        facts.push(format!("{turns} turns"));
    }
    if let Some(tools) = step["toolCount"].as_u64() {
        facts.push(format!("{tools} tools"));
    }
    (!facts.is_empty()).then(|| facts.join(" | "))
}

/// `formatAsyncRunList` (async-status.ts:554-576) over the rpi status field
/// subset: run header line + per-step lines; the upstream fields rpi status
/// does not carry (cwd, context label, parallel groups, nested children,
/// output files) drop out of their segments. The `steps {n}` label follows
/// the `currentStep === undefined` branch (rpi status has no currentStep).
pub fn format_async_run_list(runs: &[Value]) -> String {
    if runs.is_empty() {
        return "No active async runs.".to_string();
    }
    let now_ms = crate::artifacts::now_millis();
    let mut lines = vec![format!("Active async runs: {}", runs.len()), String::new()];
    for run in runs {
        let steps = run["steps"].as_array().cloned().unwrap_or_default();
        lines.push(format!(
            "- {} | {} | {} | steps {}",
            run["runId"].as_str().unwrap_or_default(),
            run["state"].as_str().unwrap_or_default(),
            run["mode"].as_str().unwrap_or_default(),
            steps.len(),
        ));
        for (index, step) in steps.iter().enumerate() {
            // R110-S14/S17 (`formatStepLine`, async-status.ts:684 @ f8248a7d):
            // the child's session name, else `label (agent)` for a labeled
            // step, else the agent name.
            let agent = step["agent"].as_str().unwrap_or_default();
            let display = step["sessionName"]
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    step["label"]
                        .as_str()
                        .map(str::trim)
                        .filter(|label| !label.is_empty())
                        .map(|label| format!("{label} ({agent})"))
                })
                .unwrap_or_else(|| agent.to_string());
            let mut parts = vec![
                format!("{}. {}", index + 1, display),
                step["status"].as_str().unwrap_or_default().to_string(),
            ];
            if let Some(model) = step["model"].as_str().filter(|model| !model.is_empty()) {
                // #2734/#2825: show the provider-qualified model the child
                // actually reported (or the launch model before its result).
                parts.push(match step["thinking"].as_str() {
                    Some(thinking) if !thinking.is_empty() => {
                        format!("model {model} ({thinking})")
                    }
                    _ => format!("model {model}"),
                });
            }
            if let Some(activity) = format_step_activity(step, now_ms) {
                parts.push(activity);
            }
            lines.push(format!("  {}", parts.join(" | ")));
        }
        if let Some(error) = run["error"].as_str() {
            lines.push(format!("  Error: {error}"));
        }
        lines.push(String::new());
    }
    lines.join("\n").trim_end().to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// ASYNC_RUNS is process-global; tests that register handles or wait
    /// over the "all runs" candidate set must not interleave (a concurrent
    /// running handle would join another test's wait set). Crate-visible:
    /// the TE11 fleet tests register scratch handles too and share this
    /// lock.
    pub(crate) static REGISTRY_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn spawn_budget_reserve_and_grant() {
        let session = format!("test-session-{}", std::process::id());
        let ledger = SpawnBudgetLedger::open(&session);
        let _ = std::fs::remove_file(&ledger.path);
        ledger.reserve(3, Some(5)).unwrap();
        assert_eq!(ledger.snapshot()["count"], json!(3));
        // Over the effective ceiling (configured + granted).
        assert!(ledger.reserve(3, Some(5)).is_err());
        // Grant lifts the ceiling; cumulative grant is capped at the original
        // limit (grantRemaining = 5 - 2 = 3).
        ledger.grant(2, Some(5)).unwrap();
        ledger.reserve(3, Some(5)).unwrap();
        assert_eq!(ledger.snapshot()["count"], json!(6));
        assert!(ledger.grant(4, Some(5)).is_err());
        assert!(ledger.grant(0, Some(5)).is_err());
        let _ = std::fs::remove_file(&ledger.path);
    }

    #[test]
    fn active_capacity_slots() {
        let session = format!("cap-session-{}", std::process::id());
        let capacity = ActiveAsyncCapacity::open(&session);
        let _ = std::fs::remove_dir_all(&capacity.dir);
        let a = capacity.acquire("run-a", 2).unwrap();
        let b = capacity.acquire("run-b", 2).unwrap();
        assert_ne!(a, b);
        assert!(capacity.acquire("run-c", 2).is_err());
        capacity.release(&a);
        // The freed slot is reusable.
        let c = capacity.acquire("run-c", 2).unwrap();
        capacity.release(&b);
        capacity.release(&c);
        let _ = std::fs::remove_dir_all(&capacity.dir);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wait_stops_on_guard_attention_only_when_requested() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let spec = crate::p1::launch_child::ChildSpec::from_params(
            json!({"agent": "scout", "task": "wait attention"})
                .as_object()
                .unwrap(),
        );
        let handle = start_run(
            "te51-wait-attention",
            None,
            &AsyncBody::Single {
                spec: Box::new(spec),
            },
        );
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
            status["steps"][0]["activityState"] = json!("needs_attention");
            status["steps"][0]["lastActivityAt"] = json!(1);
            status["activityState"] = json!("needs_attention");
        });
        let stopped = wait_for_runs_with_session_asks(
            Some("te51-wait-attention"),
            false,
            5_000,
            None,
            None,
            None,
            true,
        )
        .await
        .expect("attention wait");
        assert_eq!(stopped["attention"]["reason"], json!("needs_attention"));
        assert_eq!(stopped["attention"]["runId"], json!("te51-wait-attention"));
        let not_stopped = wait_for_runs_with_session_asks(
            Some("te51-wait-attention"),
            false,
            20,
            None,
            None,
            None,
            false,
        )
        .await
        .expect("bounded wait");
        assert!(not_stopped.get("attention").is_none(), "{not_stopped}");
        // A child that ends clears both step and run activity; the wait must
        // not report stale attention in the window before `finish`. Only the
        // step result is recorded here — the run-level aggregate must follow
        // on its own.
        record_step_result(&handle, 0, &foreground_result(0, None));
        assert!(
            status_snapshot(&handle).get("activityState").is_none(),
            "run-level attention must clear with the step"
        );
        let cleared = wait_for_runs_with_session_asks(
            Some("te51-wait-attention"),
            false,
            20,
            None,
            None,
            None,
            true,
        )
        .await
        .expect("cleared wait");
        assert!(cleared.get("attention").is_none(), "{cleared}");
        unregister_run("te51-wait-attention");
    }

    /// The guard-attention wait must report the attention child's real index
    /// (no async status writer stores an `index` field; the position is the
    /// identity).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wait_reports_the_attention_child_position() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let steps = crate::p1::chain::parse_steps(&json!([
            {"agent": "scout", "task": "one"},
            {"agent": "worker", "task": "two"}
        ]))
        .unwrap();
        let handle = start_run(
            "te51-wait-attention-child",
            None,
            &AsyncBody::Steps {
                steps,
                original_task: "chain task".to_string(),
            },
        );
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("complete");
            status["steps"][1]["status"] = json!("running");
            status["steps"][1]["activityState"] = json!("needs_attention");
            status["activityState"] = json!("needs_attention");
        });
        let waited = wait_for_runs_with_session_asks(
            Some("te51-wait-attention-child"),
            false,
            5_000,
            None,
            None,
            None,
            true,
        )
        .await
        .expect("attention wait");
        assert_eq!(waited["attention"]["childIndex"], json!(1));
        assert_eq!(waited["attention"]["agent"], json!("worker"));
        unregister_run("te51-wait-attention-child");
        remove_status_gate("te51-wait-attention-child");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
    }

    /// TE51 re-review P1: `finish_failed` runs for a failed chain and must
    /// drop every step's live fields — a stale `activityState` would keep
    /// `subagent_wait` reporting attention for a dead run.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn finish_failed_clears_chain_step_live_fields() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let steps = crate::p1::chain::parse_steps(&json!([
            {"agent": "worker", "task": "one"},
            {"agent": "worker", "task": "two"}
        ]))
        .unwrap();
        let handle = start_run(
            "te51-chain-failed-cleanup",
            None,
            &AsyncBody::Steps {
                steps,
                original_task: "chain task".to_string(),
            },
        );
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("complete");
            status["steps"][0]["currentTool"] = json!("bash");
            status["steps"][0]["activityState"] = json!("needs_attention");
            status["steps"][1]["status"] = json!("running");
            status["steps"][1]["currentTool"] = json!("edit");
            status["steps"][1]["currentToolArgs"] = json!({"path": "x"});
            status["steps"][1]["currentToolStartedAt"] = json!(1);
            status["steps"][1]["currentPath"] = json!("/tmp/x");
            status["steps"][1]["activityState"] = json!("needs_attention");
            status["steps"][1]["lastActivityAt"] = json!(2);
            status["activityState"] = json!("needs_attention");
            status["lastActivityAt"] = json!(2);
        });
        finish_failed(
            &handle,
            "chain step failed",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_FAILED));
        assert!(status.get("activityState").is_none(), "{status}");
        assert!(status.get("lastActivityAt").is_none(), "{status}");
        for step in status["steps"].as_array().expect("steps") {
            for key in [
                "currentTool",
                "currentToolArgs",
                "currentToolStartedAt",
                "currentPath",
                "activityState",
                "lastActivityAt",
            ] {
                assert!(step.get(key).is_none(), "{key} survived: {step}");
            }
        }
        unregister_run("te51-chain-failed-cleanup");
        remove_status_gate("te51-chain-failed-cleanup");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
    }

    /// A stop request wins over a child/launch failure in `finish_failed`
    /// (same precedence as `finish_with_handoff`, upstream `stopRunner`).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn finish_failed_honors_a_stop_request() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let steps = crate::p1::chain::parse_steps(&json!([
            {"agent": "worker", "task": "one"}
        ]))
        .unwrap();
        let handle = start_run(
            "te51-finish-failed-stopped",
            None,
            &AsyncBody::Steps {
                steps,
                original_task: "chain task".to_string(),
            },
        );
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
            status["steps"][0]["currentTool"] = json!("bash");
        });
        handle.control.request_stop();
        finish_failed(
            &handle,
            "spawn failed",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_STOPPED));
        assert_eq!(status["stopped"], json!(true));
        assert_eq!(status["stoppedReason"], json!("stop-request"));
        assert!(status.get("processTerminal").is_some(), "{status}");
        assert_eq!(status["steps"][0]["status"], json!("stopped"));
        assert!(status["steps"][0].get("currentTool").is_none());
        unregister_run("te51-finish-failed-stopped");
        remove_status_gate("te51-finish-failed-stopped");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
    }

    /// TE51 re-review P1: an active wait must not turn a terminal (failed)
    /// chain back into an attention stop just because a step still carries a
    /// live `activityState` from the failure window.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wait_ignores_stale_step_attention_once_the_run_is_terminal() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let steps = crate::p1::chain::parse_steps(&json!([
            {"agent": "worker", "task": "one"},
            {"agent": "worker", "task": "two"}
        ]))
        .unwrap();
        let handle = start_run(
            "te51-chain-wait-terminal",
            None,
            &AsyncBody::Steps {
                steps,
                original_task: "chain task".to_string(),
            },
        );
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
        });
        let waiter = tokio::spawn(async move {
            wait_for_runs(Some("te51-chain-wait-terminal"), false, 5_000, None, None).await
        });
        // Let the wait take its initial (running) snapshot, then move the
        // run to the shape a pre-fix `finish_failed` left behind.
        tokio::time::sleep(Duration::from_millis(300)).await;
        update_status(&handle, |status| {
            status["state"] = json!(STATE_FAILED);
            status["steps"][1]["status"] = json!("failed");
            status["steps"][1]["currentTool"] = json!("edit");
            status["steps"][1]["activityState"] = json!("needs_attention");
            status["activityState"] = json!("needs_attention");
        });
        let started = std::time::Instant::now();
        let result = waiter
            .await
            .expect("wait task panicked")
            .expect("run was active at wait start");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait returned within a poll cycle, not the 5s timeout"
        );
        assert!(result.get("attention").is_none(), "{result}");
        assert_eq!(result["runs"][0]["state"], json!(STATE_FAILED));
        unregister_run("te51-chain-wait-terminal");
        remove_status_gate("te51-chain-wait-terminal");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn wait_for_unknown_run_errors() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(
            wait_for_runs(Some("nope"), false, 10, None, None)
                .await
                .is_err()
        );
    }

    /// TE38 W7 (#2202 @ b72714de): the headless drain yields immediately
    /// when the owning session has an unanswered blocking supervisor ask —
    /// no burn of the drain budget on children nobody can unblock — and
    /// drains normally once the ask is gone.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wait_yields_for_session_wide_pending_ask() {
        // #2345: a blocking ask from a run OUTSIDE the waited set still
        // yields the wait (upstream hasPendingSupervisorRequest wiring) with
        // the supervisor-yield shape.
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let session = format!("te39-wait-session-{}", std::process::id());
        let _waited = running_test_run("te39-wait-run");
        // The pending ask belongs to a DIFFERENT run owned by the session.
        let channel = crate::p1::supervisor::channel_dir("te39-other-run", "reviewer", 1);
        crate::p1::supervisor::ensure_channel(&channel);
        let request_path = channel.join("requests").join("te39-wait-ask.json");
        std::fs::write(
            &request_path,
            json!({
                "id": "te39-wait-ask",
                "reason": "interview_request",
                "runId": "te39-other-run",
                "agent": "reviewer",
                "childIndex": 1,
                "orchestratorSessionId": session,
                "message": "structured input?",
                "createdAt": "2026-09-27T00:00:00.000Z",
            })
            .to_string(),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let result = wait_for_runs_with_session_asks(
            Some("te39-wait-run"),
            false,
            30_000,
            None,
            None,
            Some(&session),
            true,
        )
        .await
        .expect("wait yields, not errors");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "yield must be immediate, took {:?}",
            started.elapsed()
        );
        assert_eq!(result["wait"]["reason"], json!("supervisor_request"));
        assert_eq!(result["waited"], json!(0));
        assert_eq!(
            result["text"],
            json!(
                "Wait yielded for a pending supervisor request. Background work remains active and will continue after the supervisor reply."
            )
        );
        // No session barrier → the wait proceeds normally (times out bounded).
        let _ = std::fs::remove_file(&request_path);
        let result = wait_for_runs_with_session_asks(
            Some("te39-wait-run"),
            false,
            50,
            None,
            None,
            Some(&session),
            true,
        )
        .await
        .expect("bounded wait returns");
        assert!(result.get("wait").is_none(), "{result}");
        unregister_run("te39-wait-run");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn drain_yields_on_pending_supervisor_ask() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let session = format!("te38-drain-session-{}", std::process::id());
        let run = running_test_run("te38-drain-run");
        // A blocking ask owned by this session (global supervisor channels
        // root; unique ids keep concurrent scanners untouched).
        let channel = crate::p1::supervisor::channel_dir("te38-drain-run", "worker", 0);
        crate::p1::supervisor::ensure_channel(&channel);
        let request_path = channel.join("requests").join("te38-drain-ask.json");
        std::fs::write(
            &request_path,
            json!({
                "id": "te38-drain-ask",
                "reason": "need_decision",
                "runId": "te38-drain-run",
                "agent": "worker",
                "childIndex": 0,
                "orchestratorSessionId": session,
                "message": "proceed?",
                "createdAt": "2026-09-26T00:00:00.000Z",
            })
            .to_string(),
        )
        .unwrap();
        assert!(crate::p1::supervisor::has_pending_blocking_requests(
            &session
        ));
        // With the ask pending: yield immediately (well under the 30s cap).
        let started = std::time::Instant::now();
        drain_outstanding_work(30_000, Some(&session))
            .await
            .expect("drain yields, not errors");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "yield must be immediate, took {:?}",
            started.elapsed()
        );
        // Without a session filter (legacy path) the drain keeps waiting —
        // bounded by a tiny budget here.
        let result = drain_outstanding_work(50, None).await;
        assert!(result.is_err(), "run still outstanding must time out");
        // Ask answered (file removed): the drain no longer yields on this
        // session — bounded by the tiny budget again.
        std::fs::remove_file(&request_path).unwrap();
        assert!(!crate::p1::supervisor::has_pending_blocking_requests(
            &session
        ));
        let result = drain_outstanding_work(50, Some(&session)).await;
        assert!(result.is_err(), "run still outstanding must time out");
        unregister_run("te38-drain-run");
        let _ = std::fs::remove_dir_all(&channel);
        let _ = run;
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn aborted_wait_returns_promptly_with_runs_kept_alive() {
        // The wait tool is a synchronous dispatch the runtime cannot cancel;
        // the abort probe is the cooperative substitute. An aborted wait must
        // return within a poll cycle and NOT touch the runs (they keep
        // running in the background — upstream aborts the wait promise only).
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handle = running_test_run("wait-aborted");
        let started = std::time::Instant::now();
        let result = wait_for_runs(Some("wait-aborted"), false, 60_000, None, Some(&|| true))
            .await
            .expect("run was active at wait start");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "aborted wait returns immediately, not after the 60s timeout"
        );
        assert_eq!(result["aborted"], json!(true));
        assert!(result.get("timedOut").is_none());
        assert_eq!(result["runs"][0]["state"], json!(STATE_RUNNING));
        // The run itself is untouched.
        let status = handle.status.read().unwrap_or_else(|e| e.into_inner());
        assert_eq!(status["state"], json!(STATE_RUNNING));
        unregister_run("wait-aborted");
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn wait_returns_when_run_reaches_terminal_state() {
        // Regression: finish used to unregister the handle right after the
        // terminal transition, so the run vanished from the wait's snapshot
        // set and the wait burned its whole timeout. The terminal handle
        // must stay observable until the retention cap prunes it.
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handle = running_test_run("wait-completes");
        let waiter = tokio::spawn(async move {
            wait_for_runs(Some("wait-completes"), false, 5_000, None, None).await
        });
        // Let the wait take its initial snapshot (running), then finish the
        // run the way `finish_with_handoff` does: terminal state, handle
        // retained.
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["state"] = json!(STATE_COMPLETE);
        }
        let started = std::time::Instant::now();
        let result = waiter
            .await
            .expect("wait task panicked")
            .expect("run was active when the wait started");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait returned within a poll cycle of the terminal transition, not the 5s timeout"
        );
        assert_eq!(result["waited"], json!(1));
        assert!(result.get("timedOut").is_none());
        unregister_run("wait-completes");
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn wait_all_requires_every_initial_run_terminal() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first = running_test_run("wait-all-a");
        let second = running_test_run("wait-all-b");
        let waiter =
            tokio::spawn(async move { wait_for_runs(None, true, 2_000, None, None).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        for run_id in ["wait-all-a", "wait-all-b"] {
            let handle = find_run(run_id).unwrap();
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["state"] = json!(STATE_COMPLETE);
        }
        let result = waiter
            .await
            .expect("wait task panicked")
            .expect("both runs were active at wait start");
        assert_eq!(result["waited"], json!(2), "{result}");
        assert!(result.get("timedOut").is_none());
        drop(first);
        drop(second);
        unregister_run("wait-all-a");
        unregister_run("wait-all-b");
    }

    #[tokio::test]
    async fn terminal_retention_is_bounded() {
        // finish keeps terminal handles for wait/status reads, but the
        // retention cap drops the oldest terminal entries.
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for index in 0..=MAX_RETAINED_TERMINAL_RUNS {
            let handle = running_test_run_started(&format!("prune-{index}"), index as u64);
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["state"] = json!(STATE_COMPLETE);
        }
        prune_terminal_runs();
        let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        let terminal = runs
            .values()
            .filter(|h| {
                let status = h.status.read().unwrap_or_else(|e| e.into_inner());
                status["state"] == json!(STATE_COMPLETE)
            })
            .count();
        assert_eq!(
            terminal, MAX_RETAINED_TERMINAL_RUNS,
            "cap holds exactly MAX_RETAINED_TERMINAL_RUNS terminal entries"
        );
        assert!(
            runs.contains_key(&format!("prune-{MAX_RETAINED_TERMINAL_RUNS}")),
            "newest terminal run survives"
        );
        assert!(!runs.contains_key("prune-0"), "oldest terminal run pruned");
        drop(runs);
        for index in 0..=MAX_RETAINED_TERMINAL_RUNS {
            unregister_run(&format!("prune-{index}"));
        }
    }

    /// A registry handle whose status doc is in the running state.
    fn running_test_run(run_id: &str) -> Arc<AsyncRunHandle> {
        running_test_run_started(run_id, 0)
    }

    /// [`running_test_run`] with an explicit start timestamp (retention
    /// ordering tests).
    fn running_test_run_started(run_id: &str, started_ms: u64) -> Arc<AsyncRunHandle> {
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.to_string(),
            status: Arc::new(RwLock::new(
                json!({ "runId": run_id, "state": STATE_RUNNING }),
            )),
            control: Arc::new(AsyncControl::default()),
            run_dir: std::env::temp_dir(),
            started_ms,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        register_run(handle.clone());
        handle
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn wait_without_active_runs_errors_instead_of_spinning() {
        // subagent-wait.ts:548-551: no active runs (a TERMINAL run left in
        // the registry does not count — :552 snapshots the active set only)
        // → the upstream "Nothing to wait for." message, not a poll loop
        // that burns the whole timeout.
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handle = terminal_test_run("wait-terminal");
        let error = wait_for_runs(None, false, 10, None, None)
            .await
            .expect_err("terminal-only registry has nothing to wait for");
        assert!(
            error.contains("Nothing to wait for"),
            "upstream message: {error}"
        );
        // An explicitly-requested id that is already terminal also fails
        // (the id path picks from ACTIVE candidates, :518-545).
        let error = wait_for_runs(Some("wait-terminal"), false, 10, None, None)
            .await
            .expect_err("terminal id is not waitable");
        assert!(error.contains("No active run matched"), "{error}");
        unregister_run(&handle.run_id);
    }

    /// A registry handle whose status doc is already terminal.
    fn terminal_test_run(run_id: &str) -> Arc<AsyncRunHandle> {
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.to_string(),
            status: Arc::new(RwLock::new(
                json!({ "runId": run_id, "state": STATE_COMPLETE }),
            )),
            control: Arc::new(AsyncControl::default()),
            run_dir: std::env::temp_dir(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        register_run(handle.clone());
        handle
    }

    // ---- TE17 (R7.1.7.1/.2/.3): write retry, diagnostics, notice v2 ----

    fn te17_handle(tag: &str) -> (Arc<AsyncRunHandle>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rpi-sub-te17-{tag}-{}-{}",
            std::process::id(),
            crate::artifacts::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let handle = Arc::new(AsyncRunHandle {
            run_id: format!("te17-{tag}"),
            status: Arc::new(RwLock::new(
                json!({ "runId": "te17", "state": STATE_RUNNING }),
            )),
            control: Arc::new(AsyncControl::default()),
            run_dir: dir.clone(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        (handle, dir)
    }

    /// Deterministic write failure: a DIRECTORY parked on the target path
    /// makes the atomic rename fail (EISDIR — not retryable) without any
    /// disk-full or permission orchestration (task §8.5 seam choice).
    fn block_target(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
    }

    #[test]
    fn write_failure_payload_carries_the_minimal_set() {
        let error = std::io::Error::from_raw_os_error(libc::ENOSPC);
        let payload = write_failure_payload("run-1", Path::new("/x/status.json"), &error);
        assert_eq!(payload["runId"], json!("run-1"));
        assert_eq!(payload["path"], json!("/x/status.json"));
        assert_eq!(
            payload["attempts"],
            json!(crate::artifacts::WRITE_METADATA_MAX_ATTEMPTS)
        );
        assert!(payload["kind"].is_string());
        assert!(payload["error"].is_string());
        // Non-retryable errors attribute a single attempt.
        let error = std::io::Error::from_raw_os_error(libc::EACCES);
        let payload = write_failure_payload("run-1", Path::new("/x/status.json"), &error);
        assert_eq!(payload["attempts"], json!(1));
    }

    /// V110-04 R110-S23 (#3325; upstream workflow-result-publication.test.ts
    /// "records a status write failure and keeps delivering the result"): a
    /// locked/forbidden `status.json` is recorded once as
    /// `subagent.workflow.status_write_failed`, the host never crashes, and
    /// the file catches up once the lock clears (retry ≤ 1 min, non-blocking);
    /// a lock that never clears ends with the exhausted-write diagnostic.
    #[tokio::test]
    async fn locked_status_write_is_recorded_and_catches_up() {
        // Classification: permission/lock errors defer; capacity errors keep
        // the synchronous ladder (EACCES/EPERM unix; 32/5 Windows).
        #[cfg(unix)]
        {
            assert!(is_status_lock_error(&std::io::Error::from_raw_os_error(
                libc::EACCES
            )));
            assert!(is_status_lock_error(&std::io::Error::from_raw_os_error(
                libc::EPERM
            )));
        }
        #[cfg(not(unix))]
        {
            assert!(is_status_lock_error(&std::io::Error::from_raw_os_error(32)));
            assert!(is_status_lock_error(&std::io::Error::from_raw_os_error(5)));
        }
        assert!(!is_status_lock_error(&std::io::Error::other("boom")));
        let (handle, dir) = te17_handle("lock-catchup");
        let status_path = dir.join("status.json");
        // Another process holds the file: every write answers EACCES while
        // `locked` is set (the Windows share-violation stand-in).
        let locked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write = {
            let locked = locked.clone();
            let attempts = attempts.clone();
            move |path: &Path, status: &Value| {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if locked.load(std::sync::atomic::Ordering::SeqCst) {
                    #[cfg(unix)]
                    return Err(std::io::Error::from_raw_os_error(libc::EACCES));
                    #[cfg(not(unix))]
                    return Err(std::io::Error::from_raw_os_error(32));
                }
                crate::artifacts::write_metadata(path, status)
            }
        };
        let terminal = json!({ "runId": "te17-lock-catchup", "state": STATE_COMPLETE });
        // The in-memory document already moved to its terminal state
        // (`update_status` mutates first, persists second).
        *handle.status.write().unwrap_or_else(|e| e.into_inner()) = terminal.clone();
        persist_status_with(&handle, &terminal, true, &write);
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let failures: Vec<&str> = events
            .lines()
            .filter(|line| line.contains("subagent.workflow.status_write_failed"))
            .collect();
        assert_eq!(failures.len(), 1, "{events}");
        let diagnostic: Value = serde_json::from_str(failures[0]).unwrap();
        assert_eq!(diagnostic["runId"], json!("te17-lock-catchup"));
        assert!(
            diagnostic["error"]
                .as_str()
                .unwrap()
                .starts_with("Failed to persist async workflow state "),
            "{diagnostic}"
        );
        // The terminal failure is not parked as an exhausted write: the
        // catch-up owns the file, and the result is delivered regardless.
        assert!(
            handle
                .pending_status_write_failure
                .lock()
                .unwrap()
                .is_none()
        );
        // A second failure while degraded is reported only once.
        persist_status_with(&handle, &terminal, true, &write);
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert_eq!(
            events
                .lines()
                .filter(|line| line.contains("subagent.workflow.status_write_failed"))
                .count(),
            1
        );
        // The file catches up on the loop's first tick after the lock clears.
        let catch_up = tokio::spawn({
            let handle = handle.clone();
            async move {
                status_lock_catch_up_loop_with(handle, &write).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        locked.store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), catch_up)
            .await
            .expect("catch-up finishes")
            .unwrap();
        let landed: Value =
            serde_json::from_str(&std::fs::read_to_string(&status_path).unwrap()).unwrap();
        assert_eq!(landed["state"], json!(STATE_COMPLETE));
        assert!(
            !handle
                .status_write_degraded
                .load(std::sync::atomic::Ordering::SeqCst)
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-03 (V110-04): the terminal event line lands before the terminal
    /// status document — a consumer that sees `complete`/`failed` in
    /// `status.json` (or the in-memory transition `subagent_wait` polls)
    /// always finds `run.finished`/`run.failed` in `events.jsonl`; the
    /// e2e read that used to race (`e2e_fixed_script.rs`) is covered by the
    /// same invariant.
    #[test]
    fn terminal_event_precedes_the_terminal_status_write() {
        // The run registry is process-global: serialize with the other
        // registry tests (an unlocked `start_run` here can leak a terminal row
        // into `fleet::tests::capture_partitions_active_and_lingering`).
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (state, event) in [
            (STATE_COMPLETE, "run.finished"),
            (STATE_FAILED, "run.failed"),
        ] {
            let (handle, dir) = te17_handle(&format!("ki03-{event}"));
            let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observer = {
                let seen = seen.clone();
                let dir = dir.clone();
                move |status: &Value| {
                    if !is_terminal_state(status["state"].as_str().unwrap_or("")) {
                        return;
                    }
                    let events =
                        std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
                    assert!(
                        events.contains(event),
                        "{event} must precede the terminal status write; events: {events:?}"
                    );
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            };
            let notify = AsyncNotify {
                calls: None,
                session_id: None,
            };
            with_status_write_observer(observer, || {
                // `finish*` are async; a current-thread runtime keeps the
                // terminal write on the thread the observer is installed on.
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async {
                    if state == STATE_FAILED {
                        finish_failed(&handle, "boom", &notify).await;
                    } else {
                        finish(&handle, STATE_COMPLETE, "done", &notify).await;
                    }
                });
            });
            assert!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                "the terminal write was observed"
            );
            let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
            assert!(events.contains(event), "{events}");
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&handle.run_id));
            let _ = std::fs::remove_dir_all(
                async_results_dir().join(format!("{}.json", handle.run_id)),
            );
            unregister_run(&handle.run_id);
        }
    }

    #[test]
    fn terminal_status_write_failure_defers_until_after_terminal_event() {
        let (handle, dir) = te17_handle("terminal-defer");
        block_target(&dir.join("status.json"));
        // A terminal document: the failure parks on the handle instead of
        // emitting immediately.
        persist_status(
            &handle,
            &json!({ "runId": "te17-terminal-defer", "state": STATE_COMPLETE }),
            true,
        );
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
        assert!(
            !events.contains("run.status_write_failed"),
            "deferred, not immediate"
        );
        // The finish path appends the terminal event line FIRST, then flushes.
        append_event(
            &dir,
            "run.finished",
            json!({ "runId": "te17-terminal-defer", "state": "complete" }),
        );
        flush_pending_status_write_failure(&handle);
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let finished = events
            .lines()
            .position(|line| line.contains("run.finished"))
            .expect("terminal event present");
        let failed = events
            .lines()
            .position(|line| line.contains("run.status_write_failed"))
            .expect("diagnostic flushed after the terminal event");
        assert!(finished < failed, "terminal state first, diagnostic second");
        let diagnostic: Value = serde_json::from_str(events.lines().nth(failed).unwrap()).unwrap();
        assert_eq!(diagnostic["runId"], json!("te17-terminal-defer"));
        assert!(
            diagnostic["path"]
                .as_str()
                .unwrap()
                .ends_with("status.json")
        );
        assert!(diagnostic["attempts"].is_u64());
        // Flushing is idempotent.
        flush_pending_status_write_failure(&handle);
        let again = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert_eq!(again.matches("run.status_write_failed").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nonterminal_status_write_failure_dedupes_until_recovery() {
        let (handle, dir) = te17_handle("dedupe");
        block_target(&dir.join("status.json"));
        let status = json!({ "runId": "te17-dedupe", "state": STATE_RUNNING });
        persist_status(&handle, &status, false);
        persist_status(&handle, &status, false);
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert_eq!(
            events.matches("run.status_write_failed").count(),
            1,
            "degraded latch dedupes repeated failures"
        );
        // Recovery: a succeeding write resets the latch (unblock the path).
        std::fs::remove_dir(dir.join("status.json")).unwrap();
        persist_status(&handle, &status, false);
        std::fs::remove_file(dir.join("status.json")).unwrap();
        block_target(&dir.join("status.json"));
        persist_status(&handle, &status, false);
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert_eq!(
            events.matches("run.status_write_failed").count(),
            2,
            "a new degradation after recovery emits again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_notice_keeps_real_terminal_on_success() {
        let steps = vec![json!({
            "agent": "scout",
            "artifactPaths": { "outputPath": "/artifacts/run-1_scout_output.md" },
        })];
        let (status, output, path) = resolve_notice(
            STATE_COMPLETE,
            "all mapped",
            &steps,
            &Ok(()),
            Path::new("/r/run-1.json"),
        );
        assert_eq!(status, "completed");
        assert_eq!(output, "all mapped");
        assert_eq!(path.as_deref(), Some("/artifacts/run-1_scout_output.md"));
        // savedOutputPath fallback + artifactPaths precedence.
        let steps = vec![json!({
            "savedOutputPath": "/artifacts/fallback.md",
            "artifactPaths": { "outputPath": "" },
        })];
        let (_, _, path) = resolve_notice(
            STATE_FAILED,
            "x",
            &steps,
            &Ok(()),
            Path::new("/r/run-1.json"),
        );
        assert_eq!(path.as_deref(), Some("/artifacts/fallback.md"));
    }

    #[test]
    fn resolve_notice_flips_to_failure_on_write_error() {
        // R7.1.7.3 anchor: a failed result publication reports failure —
        // never "completed" with an unopenable output reference.
        let steps = vec![json!({
            "agent": "scout",
            "artifactPaths": { "outputPath": "/artifacts/gone.md" },
        })];
        let error = std::io::Error::from_raw_os_error(libc::ENOSPC);
        let (status, output, path) = resolve_notice(
            STATE_COMPLETE,
            "all mapped",
            &steps,
            &Err(error),
            Path::new("/r/run-1.json"),
        );
        assert_eq!(status, "failed");
        assert!(output.starts_with("Failed to write result file /r/run-1.json:"));
        assert_eq!(path, None, "no saved-output line for a missing file");
    }

    static FAKE_SEND_FAILS: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static FAKE_SEND_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    extern "C" fn fake_notify_host_call(
        _cookie: rpi_ext_host::native::PluginCookie,
        request: abi_stable::std_types::RVec<u8>,
    ) -> abi_stable::std_types::RVec<u8> {
        let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
        let method = parsed.get("call").and_then(Value::as_str).unwrap_or("");
        let response = if method == "sendMessage" {
            FAKE_SEND_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if FAKE_SEND_FAILS.load(std::sync::atomic::Ordering::SeqCst) {
                json!({ "error": { "message": "host busy" } })
            } else {
                json!({ "ok": true })
            }
        } else {
            json!({ "ok": Value::Null })
        };
        abi_stable::std_types::RVec::from(serde_json::to_vec(&response).unwrap_or_default())
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn failed_completion_notice_is_kept_and_resent_on_session_start() {
        let _registry = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _session = CURRENT_SESSION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_current_session_for_test();
        let run_id = format!(
            "resend-{}-{}",
            std::process::id(),
            crate::artifacts::now_millis()
        );
        let run_dir = async_runs_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        let status = json!({
            "runId": run_id,
            "sessionId": "resend-session",
            "mode": "single",
            "state": STATE_COMPLETE,
            "steps": [{ "agent": "scout", "status": "complete" }],
        });
        crate::artifacts::write_metadata(&run_dir.join("status.json"), &status).unwrap();
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.clone(),
            status: Arc::new(RwLock::new(status.clone())),
            control: Arc::new(AsyncControl::default()),
            run_dir: run_dir.clone(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        let calls = crate::AsyncHostCalls {
            call: fake_notify_host_call,
            cookie: 0,
        };
        FAKE_SEND_FAILS.store(true, std::sync::atomic::Ordering::SeqCst);
        let notify = AsyncNotify {
            calls: Some(calls),
            session_id: None,
        };
        notify
            .send(&handle, STATE_COMPLETE, "report body", None)
            .await;
        let result_path = async_results_dir().join(format!("{run_id}.json"));
        assert!(
            result_path.exists(),
            "failed delivery keeps the result file"
        );
        let events = std::fs::read_to_string(run_dir.join("events.jsonl")).unwrap();
        assert!(events.contains("run.result_delivery_failed"), "{events}");

        FAKE_SEND_FAILS.store(false, std::sync::atomic::Ordering::SeqCst);
        let before = FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        // Another session must not receive this run's result.
        resend_pending_results(&calls, Some("other-session"));
        assert!(
            result_path.exists(),
            "other session leaves the result pending"
        );
        assert_eq!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "other session issues no sendMessage"
        );
        resend_pending_results(&calls, Some("resend-session"));
        assert!(!result_path.exists(), "successful resend removes the file");
        assert!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst) > before,
            "resend issued a sendMessage"
        );
        reset_current_session_for_test();
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn completion_is_not_delivered_to_a_non_owner_session() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _session = CURRENT_SESSION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_current_session_for_test();
        let run_id = format!("notify-owner-{}", std::process::id());
        let run_dir = async_runs_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        let status = json!({
            "runId": run_id,
            "sessionId": "session-old",
            "mode": "single",
            "state": STATE_COMPLETE,
            "steps": [{ "agent": "scout", "status": "complete" }],
        });
        crate::artifacts::write_metadata(&run_dir.join("status.json"), &status).unwrap();
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.clone(),
            status: Arc::new(RwLock::new(status)),
            control: Arc::new(AsyncControl::default()),
            run_dir: run_dir.clone(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        let calls = crate::AsyncHostCalls {
            call: fake_notify_host_call,
            cookie: 0,
        };
        let notify = AsyncNotify {
            calls: Some(calls),
            session_id: Some("session-old".to_string()),
        };
        let result_path = async_results_dir().join(format!("{run_id}.json"));
        let _ = std::fs::remove_file(&result_path);

        FAKE_SEND_FAILS.store(false, std::sync::atomic::Ordering::SeqCst);
        let before = FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        set_current_session_for_test(Some("session-new"));
        notify.send(&handle, STATE_COMPLETE, "done", None).await;
        assert_eq!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "non-owner session must not receive the completion"
        );
        assert!(result_path.exists(), "result stays pending for the owner");
        let events = std::fs::read_to_string(run_dir.join("events.jsonl")).unwrap_or_default();
        assert!(events.contains("run.completion_deferred"), "{events}");

        set_current_session_for_test(Some("session-old"));
        notify.send(&handle, STATE_COMPLETE, "done", None).await;
        assert!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst) > before,
            "owner session receives the completion"
        );
        assert!(!result_path.exists());
        reset_current_session_for_test();
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    /// S24 take: the run's status owner is the new session, but the host-call
    /// channel still belongs to the launch session. The completion must be
    /// deferred (result kept) so the new owner's `resend_pending_results`
    /// delivers it, not sent through the old channel.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn completion_take_is_deferred_to_the_new_owner() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _session = CURRENT_SESSION_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset_current_session_for_test();
        let run_id = format!("notify-take-{}", std::process::id());
        let run_dir = async_runs_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        let status = json!({
            "runId": run_id,
            "sessionId": "session-new",
            "mode": "single",
            "state": STATE_COMPLETE,
            "steps": [{ "agent": "scout", "status": "complete" }],
        });
        crate::artifacts::write_metadata(&run_dir.join("status.json"), &status).unwrap();
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.clone(),
            status: Arc::new(RwLock::new(status)),
            control: Arc::new(AsyncControl::default()),
            run_dir: run_dir.clone(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        let calls = crate::AsyncHostCalls {
            call: fake_notify_host_call,
            cookie: 0,
        };
        // Launched by session-old, then taken over by session-new.
        let notify = AsyncNotify {
            calls: Some(calls),
            session_id: Some("session-old".to_string()),
        };
        let result_path = async_results_dir().join(format!("{run_id}.json"));
        let _ = std::fs::remove_file(&result_path);

        FAKE_SEND_FAILS.store(false, std::sync::atomic::Ordering::SeqCst);
        let before = FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst);
        set_current_session_for_test(Some("session-new"));
        notify.send(&handle, STATE_COMPLETE, "done", None).await;
        assert_eq!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "a taken run must not send through the launch session's host channel"
        );
        assert!(
            result_path.exists(),
            "result stays pending for the new owner"
        );
        let events = std::fs::read_to_string(run_dir.join("events.jsonl")).unwrap_or_default();
        assert!(events.contains("run.completion_deferred"), "{events}");

        // The new owner's session_start resends the pending result.
        let calls = crate::AsyncHostCalls {
            call: fake_notify_host_call,
            cookie: 0,
        };
        resend_pending_results(&calls, Some("session-new"));
        assert!(
            FAKE_SEND_COUNT.load(std::sync::atomic::Ordering::SeqCst) > before,
            "new owner receives the pending completion"
        );
        assert!(!result_path.exists());
        reset_current_session_for_test();
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[tokio::test]
    async fn notify_send_records_result_write_failure_event() {
        let (handle, dir) = te17_handle("send-fail");
        let run_id = handle.run_id.clone();
        let result_dir = async_results_dir().join(format!("{run_id}.json"));
        let _ = std::fs::remove_dir_all(&result_dir);
        let _ = std::fs::remove_file(&result_dir);
        block_target(&result_dir);
        let notify = AsyncNotify {
            calls: None,
            session_id: None,
        };
        notify.send(&handle, STATE_COMPLETE, "done", None).await;
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let failure_line = events
            .lines()
            .find(|line| line.contains("run.result_write_failed"))
            .expect("result write failure recorded in the run event log");
        let diagnostic: Value = serde_json::from_str(failure_line).unwrap();
        assert_eq!(diagnostic["runId"], json!(run_id));
        assert!(
            diagnostic["path"]
                .as_str()
                .unwrap()
                .contains(&format!("{run_id}.json"))
        );
        assert!(diagnostic["attempts"].is_u64());
        let _ = std::fs::remove_dir_all(&result_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_steps_carry_the_launch_model_and_thinking() {
        let cwd = std::path::Path::new("/tmp/child-cwd");
        let step = pending_step(
            "worker",
            Some("anthropic/claude-5"),
            Some("high"),
            Some("impl"),
            Some(cwd),
        );
        assert_eq!(step["agent"], json!("worker"));
        assert_eq!(step["status"], json!("pending"));
        assert_eq!(step["key"], json!("impl"));
        assert_eq!(step["model"], json!("anthropic/claude-5"));
        assert_eq!(step["thinking"], json!("high"));
        assert_eq!(step["cwd"], json!("/tmp/child-cwd"));
        let bare = pending_step("scout", None, None, None, None);
        assert!(bare.get("model").is_none());
        assert!(bare.get("key").is_none());
    }

    #[test]
    fn corrupt_status_is_a_parse_error_not_a_missing_run() {
        let run_id = format!("corrupt-status-{}", std::process::id());
        let run_dir = async_runs_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(run_dir.join("status.json"), "{not json").unwrap();
        let error = read_run_status(&run_id).expect_err("corrupt status is an error");
        assert!(error.contains("Corrupt status"), "{error}");
        assert!(error.contains(&run_id), "{error}");
        let _ = std::fs::remove_dir_all(&run_dir);
        assert_eq!(read_run_status(&format!("missing-{run_id}")).unwrap(), None);
    }

    /// V110-04 R110-S14/S17 (`formatStepLine`, async-status.ts:684 @ f8248a7d):
    /// a labeled step renders `label (agent)` until the child's `sessionName`
    /// lands; an unlabeled step keeps the bare agent name.
    #[test]
    fn run_list_step_line_renders_the_label() {
        let runs = vec![json!({
            "runId": "run-1",
            "state": "running",
            "mode": "single",
            "steps": [
                {"agent": "echo", "status": "running", "label": "Validate sanitizer tests"},
                {"agent": "echo", "status": "pending"},
                {"agent": "echo", "status": "complete", "label": "Validate sanitizer tests",
                 "sessionName": "echo: Validate sanitizer tests"}
            ]
        })];
        let text = format_async_run_list(&runs);
        assert!(
            text.contains("1. Validate sanitizer tests (echo) | running"),
            "{text}"
        );
        assert!(text.contains("\n  2. echo | pending"), "{text}");
        assert!(
            text.contains("3. echo: Validate sanitizer tests | complete"),
            "{text}"
        );
        let step = pending_step_with_label(
            "echo",
            None,
            None,
            Some("task-1"),
            None,
            Some("  Map the tests  "),
        );
        assert_eq!(step["label"], json!("Map the tests"));
        assert_eq!(
            pending_step_with_label("echo", None, None, None, None, Some("   ")).get("label"),
            None
        );
    }

    #[test]
    fn stale_reconciler_marks_dead_owner_runs() {
        let dir = async_runs_dir().join(format!("recon-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": "deadrun",
                "state": STATE_RUNNING,
                "ownerPid": 4000000, // not a live pid on this system
            }),
        )
        .unwrap();
        // A pending ask from the dead run must be closed with it.
        let channel = crate::p1::supervisor::channels_root().join("deadrun-worker-0");
        let _ = std::fs::remove_dir_all(&channel);
        crate::p1::supervisor::ensure_channel(&channel);
        std::fs::write(
            channel.join("requests").join("ask.json"),
            json!({ "id": "ask", "reason": "need_decision", "runId": "deadrun",
                    "orchestratorSessionId": "s", "createdAt": "2026-09-26T00:00:00.000Z" })
            .to_string(),
        )
        .unwrap();
        reconcile_stale_runs();
        let status: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(status["state"], json!(STATE_FAILED));
        assert!(
            crate::p1::supervisor::read_requests(&channel).is_empty(),
            "dead run's pending ask is closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&channel);
    }

    #[test]
    fn stale_reconciler_repairs_from_a_result_file() {
        let cases = [
            (
                "complete",
                json!({ "success": true, "results": [{ "success": true }] }),
                STATE_COMPLETE,
                "complete",
            ),
            (
                "partial",
                json!({ "state": "partial", "results": [{ "success": true }, { "success": false, "error": "boom" }] }),
                STATE_PARTIAL,
                "complete",
            ),
            (
                "stopped",
                json!({ "state": "stopped" }),
                STATE_STOPPED,
                "stopped",
            ),
        ];
        for (tag, result, expected_state, expected_step) in cases {
            let run_id = format!("recon-result-{tag}-{}", std::process::id());
            let dir = async_runs_dir().join(&run_id);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            crate::artifacts::write_metadata(
                &dir.join("status.json"),
                &json!({
                    "runId": run_id,
                    "state": STATE_RUNNING,
                    "ownerPid": 4000000,
                    "steps": [
                        { "agent": "a", "status": "running" },
                        { "agent": "b", "status": "running" },
                    ],
                }),
            )
            .unwrap();
            std::fs::create_dir_all(async_results_dir()).unwrap();
            let result_path = async_results_dir().join(format!("{run_id}.json"));
            crate::artifacts::write_metadata(&result_path, &result).unwrap();
            reconcile_stale_runs();
            let status: Value =
                serde_json::from_str(&std::fs::read_to_string(dir.join("status.json")).unwrap())
                    .unwrap();
            assert_eq!(status["state"], json!(expected_state), "{tag}: {status}");
            assert_eq!(
                status["steps"][0]["status"],
                json!(expected_step),
                "{tag}: {status}"
            );
            if tag == "partial" {
                assert_eq!(status["steps"][1]["status"], json!("failed"));
                assert_eq!(status["steps"][1]["error"], json!("boom"));
            }
            let _ = std::fs::remove_file(result_path);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn drained_failure_routes_to_stopped() {
        // The run registry is process-global: serialize with the other
        // registry tests (an unlocked `start_run` here can leak a terminal row
        // into `fleet::tests::capture_partitions_active_and_lingering`). The
        // guard is held on the test thread; the async finish runs on a
        // current-thread runtime so no await crosses the lock.
        let _guard = crate::runner::background::tests::REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let run_id = format!("drain-failed-{}", std::process::id());
            let body = AsyncBody::Single {
                spec: Box::new(crate::p1::launch_child::ChildSpec::default()),
            };
            let handle = start_run(&run_id, Some("s"), &body);
            handle.control.request_drain();
            let notify = AsyncNotify {
                calls: None,
                session_id: Some("s".to_string()),
            };
            finish_failed(&handle, "launch failed", &notify).await;
            let status = status_snapshot(&handle);
            assert_eq!(status["state"], json!(STATE_STOPPED));
            assert_eq!(status["stoppedReason"], json!("drain-request"));
            ASYNC_RUNS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&run_id);
            let _ = std::fs::remove_dir_all(async_runs_dir().join(&run_id));
            let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
        });
    }

    #[test]
    fn drained_finish_marks_queued_steps_stopped() {
        // See `drained_failure_routes_to_stopped`: registry serialization on
        // the test thread, async finish on a current-thread runtime.
        let _guard = crate::runner::background::tests::REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let run_id = format!("drain-finish-{}", std::process::id());
            let body = AsyncBody::Single {
                spec: Box::new(crate::p1::launch_child::ChildSpec::default()),
            };
            let handle = start_run(&run_id, Some("s"), &body);
            handle.control.request_drain();
            let notify = AsyncNotify {
                calls: None,
                session_id: Some("s".to_string()),
            };
            finish_with_handoff(&handle, STATE_FAILED, "child failed", None, &notify).await;
            let status = status_snapshot(&handle);
            assert_eq!(status["state"], json!(STATE_STOPPED));
            assert_eq!(status["stoppedReason"], json!("drain-request"));
            assert_eq!(status["steps"][0]["status"], json!("stopped"));
            ASYNC_RUNS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&run_id);
            let _ = std::fs::remove_dir_all(async_runs_dir().join(&run_id));
            let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
        });
    }

    // ===== V110-03 FR-D (R5.4): interrupt pauses the run, never stops it =====

    fn v1103_single_run(run_id: &str) -> Arc<AsyncRunHandle> {
        let body = AsyncBody::Single {
            spec: Box::new(crate::p1::launch_child::ChildSpec {
                agent_name: "scout".into(),
                task: "t".into(),
                ..Default::default()
            }),
        };
        let handle = start_run(run_id, Some("s"), &body);
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
            status["steps"][0]["currentTool"] = json!("bash");
        });
        handle
    }

    fn v1103_cleanup(run_id: &str) {
        ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
        remove_status_gate(run_id);
        let _ = std::fs::remove_dir_all(async_runs_dir().join(run_id));
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(run_id));
    }

    /// `interrupt` flips the status document to `paused` immediately (upstream
    /// `interruptRunner` writes `state: "paused"` and marks running steps
    /// `paused` before aborting the child), latches the control flag, and the
    /// trusted record follows so `resume` is admitted.
    #[test]
    fn interrupt_pauses_the_status_document_and_the_record() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("v1103-interrupt-{}", std::process::id());
        let handle = v1103_single_run(&run_id);
        let snapshot = interrupt_run_for_session(&run_id, Some("s")).expect("interrupt");
        assert_eq!(snapshot["state"], json!(STATE_PAUSED));
        assert_eq!(snapshot["interrupted"], json!(true));
        assert_eq!(snapshot["steps"][0]["status"], json!("paused"));
        assert!(snapshot.get("stopped").is_none(), "{snapshot}");
        assert!(handle.control.interrupt_requested());
        assert!(!handle.control.stop_requested());
        assert!(
            handle
                .run_dir
                .join("control")
                .join("interrupt.json")
                .is_file(),
            "control/interrupt.json written"
        );
        let record = crate::recovery::read_record(&run_id)
            .expect("read")
            .expect("record");
        assert_eq!(record.state, STATE_PAUSED);
        let events =
            std::fs::read_to_string(handle.run_dir.join("events.jsonl")).unwrap_or_default();
        assert!(events.contains("control.interrupt"), "{events}");
        // A second interrupt finds no active run: the run is already paused.
        let again = interrupt_run_for_session(&run_id, Some("s"));
        assert_eq!(
            again,
            Err(format!("No active async run matches '{run_id}'."))
        );
        v1103_cleanup(&run_id);
    }

    /// The run task observes the interrupted exit and finishes the run as
    /// `paused` (interrupted=true, step `paused`), never as `stopped`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn finish_projects_an_interrupted_run_as_paused() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("v1103-finish-paused-{}", std::process::id());
        let handle = v1103_single_run(&run_id);
        interrupt_run_for_session(&run_id, Some("s")).expect("interrupt");
        finish(
            &handle,
            STATE_FAILED,
            "Interrupted. Waiting for explicit next action.",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_PAUSED));
        assert_eq!(status["interrupted"], json!(true));
        assert_eq!(status["steps"][0]["status"], json!("paused"));
        assert_eq!(status["steps"][0]["terminal"], json!("paused"));
        assert!(status.get("stopped").is_none(), "{status}");
        assert!(status.get("stoppedReason").is_none(), "{status}");
        assert!(status["steps"][0].get("currentTool").is_none());
        let events =
            std::fs::read_to_string(handle.run_dir.join("events.jsonl")).unwrap_or_default();
        // Exactly one lifecycle line for the pause (the interrupt moment),
        // and never a finished/stopped line for a paused run.
        assert_eq!(events.matches("run.paused").count(), 1, "{events}");
        assert!(!events.contains("run.finished"), "{events}");
        assert!(!events.contains("run.stopped"), "{events}");
        let record = crate::recovery::read_record(&run_id)
            .expect("read")
            .expect("record");
        assert_eq!(record.state, STATE_PAUSED);
        v1103_cleanup(&run_id);
    }

    /// A child/launch failure after an interrupt is still a pause, not a
    /// failure (the interrupt owns the exit, like a stop owns `finish_failed`).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn finish_failed_routes_an_interrupted_run_to_paused() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("v1103-finish-failed-paused-{}", std::process::id());
        let handle = v1103_single_run(&run_id);
        interrupt_run_for_session(&run_id, Some("s")).expect("interrupt");
        finish_failed(
            &handle,
            "Subagent process terminated by signal SIGTERM.",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_PAUSED));
        assert_eq!(status["interrupted"], json!(true));
        assert!(status.get("error").is_none(), "{status}");
        assert_eq!(status["steps"][0]["status"], json!("paused"));
        v1103_cleanup(&run_id);
    }

    /// FR-D R3: with both flags latched the stop wins (upstream `stopRunner`
    /// sets `interrupted = false` and rewrites paused results to stopped).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn stop_wins_when_stop_and_interrupt_are_both_requested() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("v1103-stop-wins-{}", std::process::id());
        let handle = v1103_single_run(&run_id);
        handle.control.request_interrupt();
        handle.control.request_stop();
        finish(
            &handle,
            STATE_FAILED,
            "child died",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_STOPPED));
        assert_eq!(status["stopped"], json!(true));
        assert_eq!(status["stoppedReason"], json!("stop-request"));
        assert!(status.get("interrupted").is_none(), "{status}");
        assert_eq!(status["steps"][0]["status"], json!("stopped"));
        v1103_cleanup(&run_id);
    }

    /// The interrupted child's exit (SIGTERM ladder: 143 or a signal death)
    /// records as a paused step — exit 0, `interrupted: true`, no error — the
    /// upstream `pausedStepResult` projection.
    #[test]
    fn interrupted_child_exit_records_as_a_paused_step() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("v1103-step-paused-{}", std::process::id());
        let handle = v1103_single_run(&run_id);
        handle.control.request_interrupt();
        let result = crate::runner::foreground::ForegroundRunResult {
            exit_code: 1,
            error: Some("Subagent process terminated by signal SIGTERM.".into()),
            process_signal: Some("SIGTERM".into()),
            ..Default::default()
        };
        record_step_result(&handle, 0, &result);
        let step = status_snapshot(&handle)["steps"][0].clone();
        assert_eq!(step["status"], json!("paused"));
        assert_eq!(step["terminal"], json!("paused"));
        assert_eq!(step["exitCode"], json!(0));
        assert_eq!(step["interrupted"], json!(true));
        assert!(step.get("error").is_none(), "{step}");
        assert!(step.get("stopped").is_none(), "{step}");
        // A 143 cooperative exit (the real rpi child) classifies the same way.
        handle.control.request_interrupt();
        let result = crate::runner::foreground::ForegroundRunResult {
            exit_code: 143,
            error: None,
            process_signal: None,
            ..Default::default()
        };
        record_step_result(&handle, 0, &result);
        let step = status_snapshot(&handle)["steps"][0].clone();
        assert_eq!(step["status"], json!("paused"));
        assert_eq!(step["exitCode"], json!(0));
        v1103_cleanup(&run_id);
    }

    #[test]
    fn live_runner_between_result_and_final_status_is_not_repaired() {
        // S49 (#3261): a result file written just before the final status
        // must not make reconciliation replace a live runner's status with a
        // placeholder terminal state.
        let run_id = format!("result-window-{}", std::process::id());
        let dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": run_id,
                "state": STATE_RUNNING,
                "sessionId": "s",
                "ownerPid": std::process::id(),
                "ownerBootId": process_boot_id(std::process::id() as u64),
                "mode": "single",
            }),
        )
        .unwrap();
        let result_path = async_results_dir().join(format!("{run_id}.json"));
        std::fs::create_dir_all(async_results_dir()).unwrap();
        crate::artifacts::write_metadata(
            &result_path,
            &json!({ "runId": run_id, "state": "complete", "output": "done" }),
        )
        .unwrap();
        reconcile_stale_runs();
        let status: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(status["state"], json!(STATE_RUNNING));
        assert_ne!(status["state"], json!("unknown(observer-unavailable)"));
        let _ = std::fs::remove_file(result_path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stale_reconciler_reaps_orphaned_child_processes() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        // A stand-in for a subagent child that outlived its crashed host:
        // independent process group, still running.
        let mut orphan = Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = orphan.id() as u64;
        let run_id = format!("recon-orphan-{}", std::process::id());
        let dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        // The ledger is parent-owned (launch folder); status.json is the
        // reconciler's entry condition, so write the pid first.
        crate::artifacts::append_jsonl(
            &crate::recovery::child_pid_ledger_path(&run_id),
            &json!({ "pid": pid, "bootId": process_boot_id(pid) }).to_string(),
        );
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": run_id,
                "state": STATE_RUNNING,
                "ownerPid": 4000000, // not a live pid on this system
            }),
        )
        .unwrap();
        reconcile_stale_runs();
        // The recorded pid was signalled through the ladder. The sleep child
        // is this test process's own child, so after SIGTERM it lingers as a
        // zombie until waited — poll try_wait (pid_alive stays true for
        // zombies, kill(pid,0) succeeds).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let exited = loop {
            match orphan.try_wait().expect("try_wait") {
                Some(_) => break true,
                None if std::time::Instant::now() >= deadline => break false,
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        assert!(exited, "orphan child should have been reaped");
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
        assert!(events.contains("run.reconciled"));
        assert!(events.contains(&format!("{pid}")));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
    }

    #[cfg(unix)]
    #[test]
    fn stale_reconciler_skips_reused_pids() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as u64;
        let run_id = format!("recon-reuse-{}", std::process::id());
        let dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        // bootId deliberately wrong → the live pid must not be signalled.
        // Written before status.json for the same race reason as above.
        crate::artifacts::append_jsonl(
            &crate::recovery::child_pid_ledger_path(&run_id),
            &json!({ "pid": pid, "bootId": 1 }).to_string(),
        );
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": run_id,
                "state": STATE_RUNNING,
                "ownerPid": 4000000,
            }),
        )
        .unwrap();
        reconcile_stale_runs();
        std::thread::sleep(Duration::from_millis(200));
        assert!(pid_alive(pid), "mismatched bootId must be left alone");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
    }

    #[cfg(unix)]
    #[test]
    fn reconciler_never_targets_self_init_or_ancestors() {
        assert!(!is_safe_reap_target(0));
        assert!(!is_safe_reap_target(1));
        assert!(!is_safe_reap_target(u64::from(std::process::id())));
        let parent = process_parent_pid(u64::from(std::process::id())).unwrap_or(0);
        if parent > 1 {
            assert!(
                !is_safe_reap_target(parent),
                "parent must never be signalled"
            );
        }
    }

    /// The ledger is advisory: even a forged entry must pass the process
    /// group-leader check before any signal. A child sharing the host's
    /// process group is not a subagent child and must be left alone.
    #[cfg(unix)]
    #[test]
    fn reconciler_skips_a_pid_that_is_not_a_process_group_leader() {
        use std::process::Command;
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as u64;
        let run_id = format!("recon-nonleader-{}", std::process::id());
        let dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        crate::artifacts::append_jsonl(
            &crate::recovery::child_pid_ledger_path(&run_id),
            &json!({ "pid": pid, "bootId": process_boot_id(pid) }).to_string(),
        );
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": run_id,
                "state": STATE_RUNNING,
                "ownerPid": 4000000,
            }),
        )
        .unwrap();
        reconcile_stale_runs();
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            pid_alive(pid),
            "a non-leader pid must not be signalled even when the ledger names it"
        );
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
        assert!(events.contains("run.reconcile_skipped_pid"), "{events}");
        assert!(events.contains("unsafe-target"), "{events}");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
    }

    #[cfg(unix)]
    #[test]
    fn reconciler_ignores_a_forged_run_dir_ledger() {
        // The child-writable run folder must not be able to seed pids; only
        // the parent-owned launch ledger is read.
        let run_id = format!("recon-forged-{}", std::process::id());
        let dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&dir).unwrap();
        let pid = u64::from(std::process::id());
        crate::artifacts::append_jsonl(
            &dir.join("children.jsonl"),
            &json!({ "pid": pid, "bootId": process_boot_id(pid) }).to_string(),
        );
        crate::artifacts::write_metadata(
            &dir.join("status.json"),
            &json!({
                "runId": run_id,
                "state": STATE_RUNNING,
                "ownerPid": 4000000,
            }),
        )
        .unwrap();
        reconcile_stale_runs();
        let events = std::fs::read_to_string(dir.join("events.jsonl")).unwrap_or_default();
        let reconciled: Value = events
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|event| event["type"] == json!("run.reconciled"))
            .expect("run.reconciled event");
        assert_eq!(reconciled["reapedChildPids"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_update_headline_and_run_list() {
        // subagent-wait.ts:322-338: headline + per-step activity lines
        // joined with " · ", run list below.
        let running = json!({
            "runId": "ab12cd34",
            "state": "running",
            "mode": "single",
            "steps": [
                { "agent": "scout", "status": "running", "currentTool": "read", "currentPath": "/tmp/a.rs" },
            ],
        });
        let text = async_wait_update(std::slice::from_ref(&running), 0, 2_500);
        assert!(
            text.starts_with(
                "Waiting 2.5s for 1 async run(s) and 0 provider item(s). · scout: read /tmp/a.rs"
            ),
            "{text}"
        );
        assert!(text.contains("\nActive async runs: 1"));
        assert!(text.contains("- ab12cd34 | running | single | steps 1"));
        assert!(text.contains("  1. scout | running"));

        // Steps without currentTool project queued/thinking (pending →
        // "queued", running → "thinking…").
        let pending = json!({
            "runId": "ff001122",
            "state": "running",
            "mode": "chain",
            "steps": [
                { "agent": "scout", "status": "complete" },
                { "agent": "worker", "status": "pending" },
                { "agent": "worker", "status": "running" },
            ],
        });
        let text = async_wait_update(&[pending], 0, 90_000);
        assert!(text.contains("worker: queued"), "{text}");
        assert!(text.contains("worker: thinking…"), "{text}");
        assert!(text.contains("Waiting 1m30s for 1 async run(s)"), "{text}");

        // Empty input: headline only (no run list).
        let text = async_wait_update(&[], 0, 100);
        assert_eq!(
            text,
            "Waiting 100ms for 0 async run(s) and 0 provider item(s)."
        );
    }

    #[test]
    fn run_list_activity_facts() {
        // async-status.ts formatStepLine subset: status + activity facts
        // (tool duration, path, turns, tools).
        let run = json!({
            "runId": "ab12cd34",
            "state": "running",
            "mode": "single",
            "steps": [
                {
                    "agent": "scout",
                    "status": "running",
                    "currentTool": "read",
                    "currentToolStartedAt": crate::artifacts::now_millis().saturating_sub(2_500),
                    "currentPath": "/tmp/a.rs",
                    "turnCount": 3,
                    "toolCount": 7,
                },
            ],
        });
        let text = format_async_run_list(&[run]);
        assert!(
            text.contains("1. scout | running | tool read 2.5s | /tmp/a.rs | 3 turns | 7 tools"),
            "{text}"
        );
    }

    #[test]
    fn record_child_pid_writes_only_for_async_runs() {
        // The async-runs root holds no directory for this id → no file.
        record_child_pid("no-such-run-id-xyz", 4242);
        assert!(!crate::recovery::child_pid_ledger_path("no-such-run-id-xyz").exists());
    }

    // ---- V13-01 FR-C: status write coalescing + terminal flush ---------

    /// Builds an isolated handle whose status.json lives in a fresh temp
    /// dir — deterministic, parallel-safe disk observations.
    fn gate_test_handle(tag: &str) -> Arc<AsyncRunHandle> {
        let dir = std::env::temp_dir().join(format!(
            "rpi-sub-gate-{tag}-{}-{}",
            std::process::id(),
            crate::artifacts::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(AsyncRunHandle {
            run_id: format!("gate-{tag}-{}", crate::artifacts::now_millis()),
            status: Arc::new(RwLock::new(json!({
                "state": STATE_RUNNING,
                "steps": [{"agent": "worker", "status": "pending"}],
            }))),
            control: Arc::new(AsyncControl::default()),
            run_dir: dir,
            started_ms: crate::artifacts::now_millis(),
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        })
    }

    fn disk_status(handle: &AsyncRunHandle) -> String {
        std::fs::read_to_string(handle.run_dir.join("status.json")).unwrap_or_default()
    }

    fn foreground_result(
        exit_code: i32,
        thinking: Option<&str>,
    ) -> crate::runner::foreground::ForegroundRunResult {
        crate::runner::foreground::ForegroundRunResult {
            exit_code,
            error: (exit_code != 0).then(|| "boom".to_string()),
            detached: false,
            detach_reason: None,
            final_output: "out".to_string(),
            usage: json!({}),
            model: Some("faux/1".to_string()),
            thinking: thinking.map(str::to_string),
            timed_out: false,
            process_signal: None,
            output_partial: false,
            acceptance_final: false,
            tool_count: 0,
            turns: 1,
            activity_state: None,
            tool_budget: None,
            tool_budget_blocked: false,
            control_events: Vec::new(),
            last_activity_at: None,
            duration_ms: 1,
            artifact_paths: None,
            session_file: None,
            messages: Vec::new(),
            truncation: None,
        }
    }

    /// TE51 re-review P2: every chain step enters `running` at its own
    /// launch and drops the previous live detail (upstream
    /// subagent-runner.ts:4540-4550).
    #[test]
    fn begin_step_moves_pending_to_running_and_clears_live_detail() {
        let handle = gate_test_handle("begin-step");
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("pending");
            status["steps"][0]["error"] = json!("old");
            status["steps"][0]["currentTool"] = json!("bash");
            status["steps"][0]["activityState"] = json!("needs_attention");
            status["activityState"] = json!("needs_attention");
        });
        begin_step(&handle, 0);
        let status = status_snapshot(&handle);
        assert_eq!(status["steps"][0]["status"], json!("running"));
        assert!(status["steps"][0].get("error").is_none(), "{status}");
        assert!(status["steps"][0].get("currentTool").is_none(), "{status}");
        assert!(
            status["steps"][0].get("activityState").is_none(),
            "{status}"
        );
        assert!(status["steps"][0]["lastActivityAt"].is_u64(), "{status}");
        assert!(status.get("activityState").is_none(), "{status}");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    /// TE51 re-review P2 follow-up: chain steps settle individually and
    /// carry the child `sessionFile`/saved path, so status/resume work while
    /// the rest of the chain runs (and after a failed chain).
    #[test]
    fn chain_step_settle_records_session_file_and_clears_live_fields() {
        let handle = gate_test_handle("chain-settle");
        update_status(&handle, |status| {
            status["steps"][0]["currentTool"] = json!("edit");
            status["steps"][0]["currentToolArgs"] = json!({"path": "x"});
            status["steps"][0]["activityState"] = json!("needs_attention");
            status["activityState"] = json!("needs_attention");
        });
        let mut result = foreground_result(0, Some("high"));
        result.session_file = Some(PathBuf::from("/tmp/chain-child.jsonl"));
        let outcome = crate::p1::chain::StepOutcome {
            index: 0,
            agent: "worker".to_string(),
            output: "out".to_string(),
            exit_code: 0,
            error: None,
            thinking: Some("high".to_string()),
            timed_out: false,
            process_signal: None,
            details: json!({ "savedOutputPath": "/tmp/chain-output.md" }),
            result,
        };
        record_chain_step_outcome(&handle, &outcome);
        let status = status_snapshot(&handle);
        let step = &status["steps"][0];
        assert_eq!(step["status"], json!("complete"));
        assert_eq!(step["terminal"], json!("complete"));
        assert_eq!(step["sessionFile"], json!("/tmp/chain-child.jsonl"));
        assert_eq!(step["savedOutputPath"], json!("/tmp/chain-output.md"));
        assert_eq!(step["thinking"], json!("high"));
        assert!(step.get("currentTool").is_none(), "{status}");
        assert!(step.get("currentToolArgs").is_none(), "{status}");
        assert!(step.get("activityState").is_none(), "{status}");
        assert!(status.get("activityState").is_none(), "{status}");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[test]
    fn fail_step_marks_running_step_failed_and_clears_live_fields() {
        let handle = gate_test_handle("fail-step");
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
            status["steps"][0]["currentTool"] = json!("bash");
            status["steps"][0]["activityState"] = json!("needs_attention");
            status["activityState"] = json!("needs_attention");
        });
        fail_step(&handle, 0, "spawn failed");
        let status = status_snapshot(&handle);
        let step = &status["steps"][0];
        assert_eq!(step["status"], json!("failed"));
        assert_eq!(step["terminal"], json!("failed"));
        assert_eq!(step["exitCode"], json!(-1));
        assert_eq!(step["error"], json!("spawn failed"));
        assert!(step.get("currentTool").is_none(), "{status}");
        assert!(step.get("activityState").is_none(), "{status}");
        assert!(status.get("activityState").is_none(), "{status}");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    /// TE51 re-review blocker: a stop after an earlier step settled must not
    /// rewrite that step's terminal status (which would make a completed
    /// child non-resumable).
    #[tokio::test]
    async fn finish_keeps_a_settled_chain_step_complete_after_stop() {
        let handle = gate_test_handle("settled-stop");
        update_status(&handle, |status| {
            status["steps"] = json!([
                { "agent": "worker", "status": "pending" },
                { "agent": "worker", "status": "running" }
            ]);
        });
        let mut result = foreground_result(0, None);
        result.session_file = Some(PathBuf::from("/tmp/settled-child.jsonl"));
        let outcome = crate::p1::chain::StepOutcome {
            index: 0,
            agent: "worker".to_string(),
            output: "out".to_string(),
            exit_code: 0,
            error: None,
            thinking: None,
            timed_out: false,
            process_signal: None,
            details: json!({}),
            result,
        };
        record_chain_step_outcome(&handle, &outcome);
        handle.control.request_stop();
        finish(
            &handle,
            STATE_COMPLETE,
            "stopped after step 1",
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(status["state"], json!(STATE_STOPPED));
        assert_eq!(status["steps"][0]["status"], json!("complete"));
        assert_eq!(status["steps"][0]["terminal"], json!("complete"));
        assert_eq!(
            status["steps"][0]["sessionFile"],
            json!("/tmp/settled-child.jsonl")
        );
        assert_eq!(status["steps"][1]["status"], json!("stopped"));
        assert_eq!(status["steps"][1]["terminal"], json!("stopped"));
        assert!(status["steps"][1].get("currentTool").is_none(), "{status}");
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[tokio::test]
    async fn detached_result_projects_session_file_for_resume() {
        let handle = gate_test_handle("detached-session");
        let mut result = foreground_result(0, None);
        result.session_file = Some(PathBuf::from("/tmp/detached-child.jsonl"));
        finish_detached_with_result(
            &handle,
            &result,
            &AsyncNotify {
                calls: None,
                session_id: None,
            },
            Path::new("/tmp/detached-cwd"),
        )
        .await;
        let status = status_snapshot(&handle);
        assert_eq!(
            status["steps"][0]["sessionFile"],
            json!("/tmp/detached-child.jsonl")
        );
        assert_eq!(status["state"], json!(STATE_COMPLETE));
        assert_eq!(status["cwd"], json!("/tmp/detached-cwd"));
        assert_eq!(status["steps"][0]["cwd"], json!("/tmp/detached-cwd"));
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[test]
    fn record_step_result_persists_terminal_and_thinking() {
        // T-9 (R7.1.6.2): the effective thinking lands in the same batched
        // write as status/exitCode/model/error.
        let handle = gate_test_handle("thinking");
        record_step_result(&handle, 0, &foreground_result(0, Some("high")));
        let status = status_snapshot(&handle);
        let step = &status["steps"][0];
        assert_eq!(step["status"], json!("complete"));
        assert_eq!(step["terminal"], json!("complete"));
        assert_eq!(step["thinking"], json!("high"));
        assert_eq!(step["model"], json!("faux/1"));
        assert_eq!(step["exitCode"], json!(0));
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);

        // D-R4: a stop-requested child is stopped, never failed.
        let handle = gate_test_handle("stopped");
        handle.control.request_stop();
        record_step_result(&handle, 0, &foreground_result(1, None));
        let status = status_snapshot(&handle);
        assert_eq!(status["steps"][0]["status"], json!("stopped"));
        assert_eq!(status["steps"][0]["terminal"], json!("stopped"));
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);

        // Interrupt-requested runs settle as paused (D-R1).
        let handle = gate_test_handle("paused");
        handle.control.request_interrupt();
        record_step_result(&handle, 0, &foreground_result(0, None));
        assert_eq!(
            status_snapshot(&handle)["steps"][0]["status"],
            json!("paused")
        );
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[test]
    fn async_body_output_collision_is_rejected() {
        // T-12/T-13 (R7.1.6.3): a programmatically built body with duplicate
        // explicit outputs fails before spawning; distinct/absent outputs
        // pass.
        let entry = |index: u32, output: Value| crate::p1::parallel::TaskEntry {
            key: format!("task-{index}"),
            worktree_override: None,
            spec: crate::p1::launch_child::ChildSpec {
                agent_name: "scout".to_string(),
                task: "t".to_string(),
                label: None,
                model: None,
                thinking: None,
                context: None,
                cwd: None,
                output: match output {
                    Value::String(path) => crate::p1::launch_child::OutputOverride::Path(
                        std::path::PathBuf::from(path),
                    ),
                    Value::Bool(false) => crate::p1::launch_child::OutputOverride::Disabled,
                    _ => crate::p1::launch_child::OutputOverride::Inherit,
                },
                inherited_output: None,
                timeout_ms: None,
                child_index: index,
                skills: None,
                gate: None,
                turn_budget: None,
                tool_budget: None,
                output_schema: None,
                session_file: None,
                steer_inbox: None,
                context_profile: false,
                output_mode: None,
                skill_fallback_cwd: None,
                skill_primary_cwd: None,
            },
        };
        let body = AsyncBody::Tasks {
            entries: vec![
                entry(0, json!("report.md")),
                entry(1, json!("other.md")),
                entry(2, json!("report.md")),
            ],
            concurrency: 2,
            worktree_plan: None,
        };
        let error = async_body_output_collision(&body, &[]).expect("duplicate explicit output");
        assert!(error.contains("tasks[0] (scout)"), "{error}");
        assert!(error.contains("tasks[2] (scout)"), "{error}");
        let clean = AsyncBody::Tasks {
            entries: vec![entry(0, json!("a.md")), entry(1, Value::Null)],
            concurrency: 2,
            worktree_plan: None,
        };
        assert!(async_body_output_collision(&clean, &[]).is_none());
        assert!(
            async_body_output_collision(
                &AsyncBody::Single {
                    spec: Box::new(entry(0, json!("a.md")).spec),
                },
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn status_writes_coalesce_at_gate_and_terminal_flushes() {
        use std::io::Read;
        let handle = gate_test_handle("coalesce");

        // First write lands (gate never flushed → always due).
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
        });
        let mut snapshot = std::fs::File::open(handle.run_dir.join("status.json")).unwrap();
        let mut first = String::new();
        snapshot.read_to_string(&mut first).unwrap();
        assert!(first.contains("running"));

        // 50 hot-path updates (no state change) inside the 100ms window:
        // none may reach the disk — the file bytes stay byte-identical
        // (pre-V13-01 every update rewrote it, changing updatedAt each time).
        for i in 0..50 {
            update_status(&handle, |status| {
                status["steps"][0]["status"] = json!(format!("step-{i}"));
            });
        }
        let now_file = disk_status(&handle);
        assert_eq!(
            now_file, first,
            "50 gated updates must not rewrite status.json inside the window"
        );
        assert!(
            handle.status.read().unwrap_or_else(|e| e.into_inner())["steps"][0]["status"]
                == json!("step-49"),
            "memory holds the latest value (coalescing never loses data)"
        );

        // A `state`-field transition flushes synchronously (FR-C R2/R5):
        // the whole current memory doc — including all 50 coalesced updates
        // and the final step value — lands on disk immediately.
        update_status(&handle, |status| {
            status["state"] = json!(STATE_COMPLETE);
        });
        let terminal = disk_status(&handle);
        assert!(terminal.contains("\"complete\""), "{terminal}");
        assert!(
            terminal.contains("step-49"),
            "final memory value persisted by the immediate terminal flush: {terminal}"
        );

        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[test]
    fn status_gate_due_elapses_and_writes() {
        let handle = gate_test_handle("due");
        // Force the gate to "never written": the next non-immediate update
        // must write immediately (first-write guarantee).
        with_status_gate(&handle.run_id, |gate| {
            gate.last_write = None;
            gate.dirty = false;
        });
        update_status(&handle, |status| {
            status["steps"][0]["status"] = json!("running");
        });
        assert!(
            disk_status(&handle).contains("\"running\""),
            "due gate writes"
        );
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    #[test]
    fn status_gate_state_field_change_flushes_immediately() {
        let handle = gate_test_handle("statechange");
        // running → queued is a state-field change (non-terminal): must
        // still flush synchronously (FR-C R2).
        update_status(&handle, |status| {
            status["state"] = json!(STATE_QUEUED);
        });
        assert!(
            disk_status(&handle).contains("\"queued\""),
            "state-field change flushes synchronously even inside the window"
        );
        let _ = std::fs::remove_dir_all(&handle.run_dir);
        remove_status_gate(&handle.run_id);
    }

    // ---- V13-03 FR-B: wait-poll dirty check (audit #9) ------------------

    fn wait_test_handle(tag: &str, state: &str) -> Arc<AsyncRunHandle> {
        let run_id = format!("wait-{tag}-{}", crate::artifacts::now_millis());
        Arc::new(AsyncRunHandle {
            run_id: run_id.clone(),
            status: Arc::new(RwLock::new(json!({
                "mode": "single",
                "state": state,
                "steps": [{"agent": "worker", "status": "running"}],
            }))),
            control: Arc::new(AsyncControl::default()),
            run_dir: std::env::temp_dir().join("rpi-sub-wait-test"),
            started_ms: crate::artifacts::now_millis(),
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        })
    }

    #[tokio::test]
    // The registry guard serializes tests against the process-global run
    // registry and must span the awaits below; every test here runs on the
    // current-thread runtime, so the std guard cannot deadlock.
    #[allow(clippy::await_holding_lock)]
    async fn wait_poll_dirty_check_suppresses_unchanged_frames() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let handle = wait_test_handle("steady", STATE_RUNNING);
        register_run(handle.clone());

        let pushes = AtomicUsize::new(0);
        let on_update = |_text: &str| {
            pushes.fetch_add(1, Ordering::Relaxed);
        };
        let result = wait_for_runs(None, true, 1100, Some(&on_update), None)
            .await
            .unwrap();
        assert_eq!(result["timedOut"], json!(true), "{result}");
        let pushes_seen = pushes.load(Ordering::Relaxed);
        // Steady state: 1100ms of 250ms polls → new code ≈ 3 pushes (first,
        // the 1s elapsed heartbeat, the timeout final frame); the pre-V13-03
        // loop pushed every round (5). Bound it well below per-round.
        assert!(
            pushes_seen <= 4,
            "unchanged steady wait must not push per poll round: {pushes_seen}"
        );
        assert!(pushes_seen >= 1, "first frame still pushes: {pushes_seen}");

        unregister_run(&handle.run_id);
    }

    #[tokio::test]
    // Same registry-guard discipline as the other wait tests: the global
    // registry must stay owned for the whole await window, otherwise a
    // parallel test's clear() can unregister this run mid-wait.
    #[allow(clippy::await_holding_lock)]
    async fn wait_poll_pushes_on_terminal_change_next_round() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let handle = wait_test_handle("flip", STATE_RUNNING);
        register_run(handle.clone());

        // A state change lands 300ms into the wait → the next poll (≤250ms
        // later) must push and return (FR-B: state change → next round
        // push; first + terminal frames always push).
        let flip = handle.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            update_status(&flip, |status| {
                status["state"] = json!(STATE_COMPLETE);
            });
        });
        let pushes = AtomicUsize::new(0);
        let on_update = |_text: &str| {
            pushes.fetch_add(1, Ordering::Relaxed);
        };
        let result = wait_for_runs(None, false, 3000, Some(&on_update), None)
            .await
            .unwrap();
        assert_eq!(
            result["runs"][0]["state"],
            json!(STATE_COMPLETE),
            "{result}"
        );
        let pushes_seen = pushes.load(Ordering::Relaxed);
        assert!(
            pushes_seen >= 2,
            "initial + state-change/terminal frames must push: {pushes_seen}"
        );
        assert!(pushes_seen <= 4, "bounded frames: {pushes_seen}");

        unregister_run(&handle.run_id);
    }

    // ---- TE19 (R7.1.8.1/.2): steer gates -------------------------------

    /// A running single-child handle with a real temp run dir.
    fn steer_test_run(run_id: &str, run_dir: &Path) -> Arc<AsyncRunHandle> {
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.to_string(),
            status: Arc::new(RwLock::new(json!({
                "runId": run_id,
                "mode": "single",
                "state": STATE_RUNNING,
                "steps": [{ "agent": "worker", "status": "running" }],
            }))),
            control: Arc::new(AsyncControl::default()),
            run_dir: run_dir.to_path_buf(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run_id.to_string(), handle.clone());
        handle
    }

    /// Write a pending blocking supervisor ask for `run_id` child 0.
    fn write_pending_ask(run_id: &str, request_id: &str) {
        let channel = crate::p1::supervisor::channel_dir(run_id, "worker", 0);
        crate::p1::supervisor::ensure_channel(&channel);
        std::fs::write(
            channel.join("requests").join(format!("{request_id}.json")),
            json!({
                "type": "subagent.supervisor.request",
                "id": request_id,
                "createdAt": "2026-09-10T00:00:00.000Z",
                "reason": "need_decision",
                "message": "Ship or hold?",
                "expectsReply": true,
                "orchestratorSessionId": "session-a",
                "runId": run_id,
                "agent": "worker",
                "childIndex": 0,
            })
            .to_string(),
        )
        .unwrap();
    }

    fn remove_ask(run_id: &str, request_id: &str) {
        let channel = crate::p1::supervisor::channel_dir(run_id, "worker", 0);
        let _ = std::fs::remove_file(channel.join("requests").join(format!("{request_id}.json")));
        let _ = std::fs::remove_dir_all(&channel);
    }

    #[test]
    fn steer_gate_blocks_on_pending_ask_without_touching_inbox() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("steer-gate-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let _handle = steer_test_run(&run_id, &run_dir);
        write_pending_ask(&run_id, "req-1");

        let error = deliver_steer(&run_id, "change of plans", "steer", None, None)
            .expect_err("pending ask must block the steer");
        // The rejection carries the guidance + the request id (FR-A).
        assert!(error.contains("need_decision"), "{error}");
        assert!(
            error.contains("blocked on 1 pending supervisor ask"),
            "{error}"
        );
        assert!(error.contains("req-1"), "{error}");
        assert!(error.contains("subagent_supervisor"), "{error}");
        // No inbox file, no control.steer event — the gate ran before any write.
        let inbox = steer_inbox_dir(&run_dir, 0);
        assert!(!inbox.exists(), "inbox dir must not be created");
        assert!(!run_dir.join("events.jsonl").exists());

        // Answering (consuming the ask) unblocks the normal path.
        remove_ask(&run_id, "req-1");
        let request = deliver_steer(&run_id, "change of plans", "steer", None, None)
            .expect("steer delivers once the ask is answered");
        assert_eq!(request["targetIndex"], json!(0));
        assert!(steer_inbox_dir(&run_dir, 0).is_dir());
        assert!(run_dir.join("events.jsonl").exists());

        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn steer_gate_only_counts_blocking_asks_for_that_run() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // progress_update asks never block; asks for other runs never match.
        assert!(crate::p1::supervisor::pending_asks("no-such-run", 0).is_empty());
        let run_id = format!("steer-scope-{}", std::process::id());
        let channel = crate::p1::supervisor::channel_dir(&run_id, "worker", 0);
        crate::p1::supervisor::ensure_channel(&channel);
        std::fs::write(
            channel.join("requests").join("p1.json"),
            json!({
                "id": "p1", "createdAt": "2026-09-10T00:00:00.000Z",
                "reason": "progress_update", "runId": run_id, "childIndex": 0,
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            crate::p1::supervisor::pending_asks(&run_id, 0).is_empty(),
            "progress_update never blocks"
        );
        let _ = std::fs::remove_dir_all(&channel);
    }

    #[test]
    fn steer_on_terminal_run_reports_undeliverable() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("steer-terminal-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let handle = steer_test_run(&run_id, &run_dir);
        {
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["state"] = json!(STATE_COMPLETE);
            status["steps"][0]["status"] = json!("complete");
        }
        let error = deliver_steer(&run_id, "hello?", "steer", None, None)
            .expect_err("terminal runs cannot be steered");
        assert!(
            error.contains("is complete and cannot be steered"),
            "{error}"
        );
        assert!(!run_dir.join("control").exists());
        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn steer_target_index_bounds_and_child_state() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("steer-bounds-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let handle = steer_test_run(&run_id, &run_dir);
        {
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["mode"] = json!("parallel");
            status["steps"] = json!([
                { "agent": "a", "status": "running" },
                { "agent": "b", "status": "complete" },
            ]);
        }
        // Out of range: names the available range.
        let error =
            deliver_steer(&run_id, "m", "steer", Some(5), None).expect_err("index 5 out of range");
        assert!(error.contains("has 2 children"), "{error}");
        assert!(error.contains("Index 5 is out of range"), "{error}");
        // Terminal child: refuses to steer it.
        let error = deliver_steer(&run_id, "m", "steer", Some(1), None)
            .expect_err("terminal child cannot be steered");
        assert!(
            error.contains("child 1 is complete and cannot be steered"),
            "{error}"
        );
        // Live child at an explicit index delivers to THAT inbox.
        let request = deliver_steer(&run_id, "m", "steer", Some(0), None).expect("index 0 steers");
        assert_eq!(request["targetIndex"], json!(0));
        assert!(steer_inbox_dir(&run_dir, 0).is_dir());
        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    /// #1315 run-scoped attention: a multi-child run blocked on child 1
    /// still stops the wait (review round 1, problem 2).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn wait_attention_covers_any_child_index() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("wait-attn-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.clone(),
            status: Arc::new(RwLock::new(json!({
                "runId": run_id,
                "mode": "parallel",
                "state": STATE_RUNNING,
                "steps": [
                    { "agent": "a", "status": "running" },
                    { "agent": "b", "status": "running" },
                ],
            }))),
            control: Arc::new(AsyncControl::default()),
            run_dir: run_dir.clone(),
            started_ms: 0,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run_id.clone(), handle.clone());
        // Pending ask for child 1 only.
        let channel = crate::p1::supervisor::channel_dir(&run_id, "b", 1);
        crate::p1::supervisor::ensure_channel(&channel);
        std::fs::write(
            channel.join("requests").join("req-c1.json"),
            json!({
                "id": "req-c1", "createdAt": "2026-09-10T00:00:00.000Z",
                "reason": "need_decision", "expectsReply": true,
                "runId": run_id, "childIndex": 1,
            })
            .to_string(),
        )
        .unwrap();
        // Child-0-scoped lookup misses; the run-scoped one hits.
        assert!(crate::p1::supervisor::pending_asks(&run_id, 0).is_empty());
        assert_eq!(
            crate::p1::supervisor::pending_asks_for_run(&run_id).len(),
            1
        );
        let started = std::time::Instant::now();
        let result = wait_for_runs(Some(&run_id), false, 60_000, None, None)
            .await
            .expect("run was active at wait start");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "attention returns immediately, not after the 60s window"
        );
        assert_eq!(
            result["attention"]["requestId"],
            json!("req-c1"),
            "{result}"
        );
        assert_eq!(result["attention"]["childIndex"], json!(1), "{result}");
        let _ = std::fs::remove_dir_all(&channel);
        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    /// Regression for the interactive-exit stall: finished async runs stay in
    /// `ASYNC_RUNS` (status/wait retention), and `harvest_for_shutdown` used
    /// to call the stop ladder per run. With no live child the ladder must be
    /// a no-op, so harvesting several terminal runs returns immediately.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // process-global registry guard, same as the other registry tests
    async fn harvest_terminal_runs_does_not_pay_the_stop_grace() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for index in 0..3 {
            terminal_test_run(&format!("tmp-harvest-terminal-{index}"));
        }
        let started = std::time::Instant::now();
        harvest_for_shutdown().await;
        let elapsed = started.elapsed();
        let remaining = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert_eq!(remaining, 0, "terminal runs must be harvested");
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "three terminal runs paid the shutdown grace: {elapsed:?}"
        );
    }

    #[test]
    fn steer_is_rejected_during_the_acceptance_finishing_window() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("steer-finishing-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let _handle = steer_test_run(&run_id, &run_dir);
        let inbox = steer_inbox_dir(&run_dir, 0);
        std::fs::create_dir_all(&inbox).unwrap();
        // The child writes this as soon as its terminal acceptance report is
        // seen; the run's step is still `running` at this point.
        std::fs::write(inbox.join("steer-inbox-closed.json"), "{}").unwrap();
        let error = deliver_steer(&run_id, "one more thing", "steer", None, None)
            .expect_err("acceptance finishing window must reject steer");
        assert!(error.contains("completed its acceptance report"), "{error}");
        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }

    #[test]
    fn steer_unknown_run_is_not_found() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let error = deliver_steer("no-such-run-xyz", "m", "steer", None, None).unwrap_err();
        assert!(
            error.contains("No active background run matches"),
            "{error}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn owner_scope_covers_list_steer_and_wait() {
        let _guard = REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let run_id = format!("owner-scope-{}", std::process::id());
        let run_dir = std::env::temp_dir().join(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
        let _handle = steer_test_run(&run_id, &run_dir);
        {
            let runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            let handle = runs.get(run_id.as_str()).expect("registered run");
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["sessionId"] = json!("session-a");
        }
        assert!(
            list_runs_for_session(Some("session-a"))
                .iter()
                .any(|run| run["runId"] == json!(run_id))
        );
        assert!(
            !list_runs_for_session(Some("session-b"))
                .iter()
                .any(|run| run["runId"] == json!(run_id))
        );
        assert!(
            deliver_steer(&run_id, "m", "steer", None, Some("session-b")).is_err(),
            "another session must not steer"
        );
        assert!(
            deliver_steer(&run_id, "m", "steer", None, Some("session-a")).is_ok(),
            "the owner may steer"
        );
        let error = wait_for_runs_with_session_asks(
            Some(&run_id),
            false,
            10,
            None,
            None,
            Some("session-b"),
            true,
        )
        .await
        .expect_err("another session must not wait on the run");
        assert!(error.contains("No active run matched"), "{error}");
        unregister_run(&run_id);
        let _ = std::fs::remove_dir_all(&run_dir);
    }
}

#[cfg(test)]
mod recovery_integration_tests {
    use super::*;

    #[test]
    fn status_file_naming_another_run_is_refused() {
        let run_id = format!("recovery-mismatch-{}", std::process::id());
        let run_dir = async_runs_dir().join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            run_dir.join("status.json"),
            serde_json::to_string(&json!({
                "runId": "some-other-run",
                "state": "complete",
                "steps": [],
            }))
            .unwrap(),
        )
        .unwrap();
        let error = read_run_status(&run_id).expect_err("mismatch refused");
        assert!(error.contains("some-other-run"), "{error}");
        assert!(error.contains(&run_id), "{error}");
        let _ = std::fs::remove_dir_all(&run_dir);
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
    }

    /// V110-04 R110-S11 (#3316/#3333; upstream async-job-tracker.test.ts
    /// "refreshes nested async children…"): a run launched by a background
    /// child records its lineage from the nested-route env (`rootRunId`,
    /// `parentRunId`, `nestedRoute`), and the root's status/fleet/completion
    /// projections file it under the right root — never under another run —
    /// ignoring unrelated or malformed documents.
    #[test]
    fn nested_runs_are_filed_under_their_root_run() {
        // Shares the global registry (and the env) with the wait/fleet
        // tests: serialize like the other registry tests.
        let _guard = crate::runner::background::tests::REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root_id = format!("nested-root-{}", std::process::id());
        let child_id = format!("nested-child-{}", std::process::id());
        let other_id = format!("nested-other-{}", std::process::id());
        let body = AsyncBody::Single {
            spec: Box::new(crate::p1::launch_child::ChildSpec {
                agent_name: "scout".into(),
                task: "t".into(),
                ..Default::default()
            }),
        };
        let root = start_run(&root_id, Some("session-a"), &body);
        // No lineage env → a top-level run records nothing.
        let snapshot = status_snapshot(&root);
        assert!(snapshot.get("rootRunId").is_none(), "{snapshot}");
        assert!(nested_children_for(&root_id).is_empty());
        // A nested launch inside an authorized child: the env names the root.
        rpi_test_env::set_var(
            crate::launch::args::SUBAGENT_PARENT_ROOT_RUN_ID_ENV,
            &root_id,
        );
        rpi_test_env::set_var(crate::launch::args::SUBAGENT_PARENT_RUN_ID_ENV, &root_id);
        rpi_test_env::set_var(
            crate::launch::args::SUBAGENT_PARENT_PATH_ENV,
            r#"[{"runId":"root","stepIndex":0,"agent":"scout"}]"#,
        );
        let child = start_run(&child_id, Some("child-session"), &body);
        let child_status = status_snapshot(&child);
        assert_eq!(child_status["rootRunId"], json!(root_id));
        assert_eq!(child_status["parentRunId"], json!(root_id));
        assert_eq!(
            child_status["nestedRoute"]["path"][0]["agent"],
            json!("scout")
        );
        // Unrelated nested run under another root and a malformed document.
        let other_dir = async_runs_dir().join(&other_id);
        let _ = std::fs::create_dir_all(&other_dir);
        std::fs::write(
            other_dir.join("status.json"),
            serde_json::to_vec(&json!({
                "runId": other_id, "state": "running", "rootRunId": "someone-else",
                "steps": [{ "agent": "worker" }]
            }))
            .unwrap(),
        )
        .unwrap();
        let malformed = async_runs_dir().join(format!("nested-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&malformed);
        std::fs::write(malformed.join("status.json"), b"{not json").unwrap();
        // The root projection lists only its own nested child, with the
        // label/agent/state routing fields.
        let snapshot = status_snapshot_with_nested(&root);
        let nested = snapshot["nestedChildren"]
            .as_array()
            .expect("nested children");
        assert_eq!(nested.len(), 1, "{nested:?}");
        assert_eq!(nested[0]["runId"], json!(child_id));
        assert_eq!(nested[0]["agent"], json!("scout"));
        assert_eq!(nested[0]["state"], json!("running"));
        assert_eq!(nested[0]["parentRunId"], json!(root_id));
        assert_eq!(nested[0]["sessionId"], json!("child-session"));
        // `status` lists them under the owning session's runs.
        let listed = list_runs_for_session(Some("session-a"));
        let root_entry = listed
            .iter()
            .find(|run| run["runId"] == json!(root_id))
            .expect("root listed");
        assert_eq!(root_entry["nestedChildren"][0]["runId"], json!(child_id));
        // Completion result carries them too.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            finish(
                &root,
                STATE_COMPLETE,
                "done",
                &AsyncNotify {
                    calls: None,
                    session_id: None,
                },
            )
            .await;
        });
        let result: Value = serde_json::from_str(
            &std::fs::read_to_string(async_results_dir().join(format!("{root_id}.json"))).unwrap(),
        )
        .unwrap_or(Value::Null);
        if result.get("runId").is_some() {
            assert_eq!(result["nestedChildren"][0]["runId"], json!(child_id));
        }
        for id in [child_id.as_str(), other_id.as_str()] {
            let _ = std::fs::remove_dir_all(async_runs_dir().join(id));
            let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(id));
            unregister_run(id);
        }
        let _ = std::fs::remove_dir_all(&malformed);
        let _ = std::fs::remove_dir_all(&root.run_dir);
        let _ = std::fs::remove_dir_all(async_results_dir().join(format!("{root_id}.json")));
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&root_id));
        unregister_run(&root_id);
        rpi_test_env::remove_var(crate::launch::args::SUBAGENT_PARENT_ROOT_RUN_ID_ENV);
        rpi_test_env::remove_var(crate::launch::args::SUBAGENT_PARENT_RUN_ID_ENV);
        rpi_test_env::remove_var(crate::launch::args::SUBAGENT_PARENT_PATH_ENV);
    }

    #[test]
    fn start_run_writes_the_trusted_record() {
        // The run registry is process-global: serialize with the other
        // registry tests (an unlocked `start_run` here can leak a terminal row
        // into `fleet::tests::capture_partitions_active_and_lingering`). The
        // guard stays on the test thread; the async finish runs on a
        // current-thread runtime so no await crosses the lock.
        let _guard = crate::runner::background::tests::REGISTRY_TEST_MUTEX
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let run_id = format!("recovery-start-{}", std::process::id());
            let body = AsyncBody::Single {
                spec: Box::new(crate::p1::launch_child::ChildSpec {
                    agent_name: "scout".into(),
                    task: "t".into(),
                    ..Default::default()
                }),
            };
            let handle = start_run(&run_id, Some("session-a"), &body);
            let record = crate::recovery::read_record(&run_id)
                .expect("read")
                .expect("record exists before children");
            assert_eq!(record.mode, "single");
            assert_eq!(record.parent_session_id.as_deref(), Some("session-a"));
            assert_eq!(record.state, "running");
            finish_failed(
                &handle,
                "test failure",
                &AsyncNotify {
                    calls: None,
                    session_id: None,
                },
            )
            .await;
            assert_eq!(
                crate::recovery::read_record(&run_id)
                    .unwrap()
                    .unwrap()
                    .state,
                "failed"
            );
            let _ = std::fs::remove_dir_all(&handle.run_dir);
            let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
            unregister_run(&run_id);
        });
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    /// Isolated runs/launches directories for the retention sweep tests.
    /// Every test gets its own sandbox so parallel test threads never share
    /// the process-global `async_runs_dir()` (KI-31).
    struct RetentionSandbox {
        root: PathBuf,
        runs_dir: PathBuf,
        launches_dir: PathBuf,
    }

    impl RetentionSandbox {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "rpi-retention-{}-{label}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0)
            ));
            let runs_dir = root.join("runs");
            let launches_dir = root.join("launches");
            std::fs::create_dir_all(&runs_dir).unwrap();
            std::fs::create_dir_all(&launches_dir).unwrap();
            Self {
                root,
                runs_dir,
                launches_dir,
            }
        }

        fn launch_dir(&self, run_id: &str) -> PathBuf {
            self.launches_dir.join(run_id)
        }

        fn cleanup(&self) {
            cleanup_expired_runs_in(&self.runs_dir, &self.launches_dir);
        }
    }

    impl Drop for RetentionSandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn backdate(path: &Path, days: u64) {
        let when =
            std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 60 * 60);
        // A read-only handle can still set times as the owner and also works
        // for directories (a write handle on a directory is EISDIR).
        let file = std::fs::File::open(path).expect("open");
        file.set_modified(when).expect("set mtime");
    }

    fn fake_run_in(runs_dir: &Path, run_id: &str, session_file: Option<&Path>, age_days: u64) {
        let run_dir = runs_dir.join(run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let status = json!({
            "runId": run_id,
            "state": "complete",
            "steps": [{
                "agent": "worker",
                "status": "complete",
                "sessionFile": session_file.map(|file| file.to_string_lossy().to_string()),
            }],
        });
        let path = run_dir.join("status.json");
        std::fs::write(&path, serde_json::to_string(&status).unwrap()).unwrap();
        backdate(&path, age_days);
    }

    /// V110-04 R110-S22 (#3326; upstream async-retention.test.ts "reclaims
    /// a finished workflow with its children and keeps workflows that are
    /// live, recent, or revived"): a finished composite run past the window
    /// is reclaimed with its nested children; it is kept while a nested
    /// child is still running or resumable, and while it is recent.
    #[test]
    fn retention_reclaims_finished_runs_with_their_children_and_keeps_live_ones() {
        let sandbox = RetentionSandbox::new("reclaims-finished");
        let runs_dir = &sandbox.runs_dir;
        let write_run =
            |run_id: &str, mode: &str, state: &str, root: Option<&str>, age_days: u64| {
                let run_dir = runs_dir.join(run_id);
                std::fs::create_dir_all(&run_dir).unwrap();
                let mut status = json!({
                    "runId": run_id,
                    "mode": mode,
                    "state": state,
                    "steps": [{ "agent": "worker", "status": state }],
                });
                if let Some(root) = root {
                    status["rootRunId"] = json!(root);
                    status["parentRunId"] = json!(root);
                }
                let path = run_dir.join("status.json");
                std::fs::write(&path, serde_json::to_string(&status).unwrap()).unwrap();
                backdate(&path, age_days);
            };
        // A finished parallel run (rpi's structured workflow) 31 days old with
        // a finished nested child: both reclaimed with the launch folder.
        let done = "retention-wf-done".to_string();
        let done_child = "retention-wf-done-child".to_string();
        write_run(&done, "parallel", "complete", None, 31);
        write_run(&done_child, "single", "complete", Some(&done), 31);
        std::fs::create_dir_all(sandbox.launch_dir(&done)).unwrap();
        // Same shape but a nested child still running: kept.
        let live = "retention-wf-live".to_string();
        let live_child = "retention-wf-live-child".to_string();
        write_run(&live, "parallel", "complete", None, 31);
        write_run(&live_child, "single", STATE_RUNNING, Some(&live), 31);
        // Same shape, nested child paused (resumable): kept.
        let paused = "retention-wf-paused".to_string();
        let paused_child = "retention-wf-paused-child".to_string();
        write_run(&paused, "parallel", "complete", None, 31);
        write_run(&paused_child, "single", STATE_PAUSED, Some(&paused), 31);
        // Recent finished run: kept.
        let fresh = "retention-wf-fresh".to_string();
        let fresh_child = "retention-wf-fresh-child".to_string();
        write_run(&fresh, "parallel", "complete", None, 10);
        write_run(&fresh_child, "single", "complete", Some(&fresh), 10);

        sandbox.cleanup();

        assert!(!runs_dir.join(&done).exists(), "finished run reclaimed");
        assert!(
            !runs_dir.join(&done_child).exists(),
            "finished child reclaimed"
        );
        assert!(
            !sandbox.launch_dir(&done).exists(),
            "launch folder reclaimed"
        );
        assert!(runs_dir.join(&live).exists(), "kept while a child runs");
        assert!(runs_dir.join(&live_child).exists());
        assert!(
            runs_dir.join(&paused).exists(),
            "kept while a child is resumable"
        );
        assert!(runs_dir.join(&paused_child).exists());
        assert!(runs_dir.join(&fresh).exists(), "recent run kept");
        assert!(runs_dir.join(&fresh_child).exists());
    }

    #[test]
    fn retention_uses_30_days_or_90_when_the_session_survives() {
        let sandbox = RetentionSandbox::new("session-window");
        let runs_dir = &sandbox.runs_dir;
        let base = sandbox.root.join("sessions");
        std::fs::create_dir_all(&base).unwrap();
        let session = base.join("child.jsonl");
        std::fs::write(&session, "{}").unwrap();

        let kept_run = "retention-keep".to_string();
        fake_run_in(runs_dir, &kept_run, Some(&session), 40);
        let old_run = "retention-old".to_string();
        fake_run_in(runs_dir, &old_run, Some(&session), 91);
        let no_session_run = "retention-nosession".to_string();
        fake_run_in(runs_dir, &no_session_run, None, 31);
        let fresh_run = "retention-fresh".to_string();
        fake_run_in(runs_dir, &fresh_run, None, 29);

        sandbox.cleanup();

        assert!(
            runs_dir.join(&kept_run).is_dir(),
            "40-day run with a live session is kept"
        );
        assert!(!runs_dir.join(&old_run).is_dir(), "91-day run is removed");
        assert!(
            !runs_dir.join(&no_session_run).is_dir(),
            "31-day run without a session is removed"
        );
        assert!(runs_dir.join(&fresh_run).is_dir(), "29-day run is kept");

        // The orphaned-launch-folder sweep must not delete the trusted record
        // of a run whose run folder is still retained (V19-03 S09/S42).
        let kept_launch = sandbox.launch_dir(&kept_run);
        std::fs::create_dir_all(&kept_launch).unwrap();
        let kept_record = kept_launch.join("recovery.json");
        std::fs::write(&kept_record, "{}").unwrap();
        backdate(&kept_record, 40);
        backdate(&kept_launch, 40);

        let paused_run = "retention-paused".to_string();
        fake_run_in(runs_dir, &paused_run, None, 40);
        let paused_status = runs_dir.join(&paused_run).join("status.json");
        let mut paused: Value =
            serde_json::from_str(&std::fs::read_to_string(&paused_status).unwrap()).unwrap();
        paused["state"] = json!("paused");
        std::fs::write(&paused_status, serde_json::to_string(&paused).unwrap()).unwrap();
        backdate(&paused_status, 40);
        let paused_launch = sandbox.launch_dir(&paused_run);
        std::fs::create_dir_all(&paused_launch).unwrap();
        let paused_record = paused_launch.join("recovery.json");
        std::fs::write(&paused_record, "{}").unwrap();
        backdate(&paused_record, 40);
        backdate(&paused_launch, 40);

        let orphan_launch = sandbox.launch_dir("retention-orphan");
        std::fs::create_dir_all(&orphan_launch).unwrap();
        let orphan_record = orphan_launch.join("recovery.json");
        std::fs::write(&orphan_record, "{}").unwrap();
        backdate(&orphan_record, 31);
        backdate(&orphan_launch, 31);

        sandbox.cleanup();

        assert!(
            kept_record.is_file(),
            "a 40-day launch folder whose 90-day run still exists is kept"
        );
        assert!(
            paused_record.is_file(),
            "a paused run's trusted record survives the orphan sweep"
        );
        assert!(
            !orphan_launch.exists(),
            "a 31-day launch folder without a run folder is removed"
        );
    }
}
