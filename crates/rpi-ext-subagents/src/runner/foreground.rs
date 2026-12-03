//! Foreground blocking child run: spawn, stream parse, timeout ladder, exit
//! synthesis, artifacts (FR-P0-01/06/09).
//!
//! Port of pi-subagents `src/runs/foreground/execution.ts` `runSync` @
//! v0.48.0 (56f97234) (P0 subset), driving the rpi child process with the
//! argv/env from [`crate::launch::args`].
//!
//! Signal ladders (execution.ts:571-623, 1021-1079):
//! - timeout: SIGINT → 1s → SIGTERM → 4s → SIGKILL;
//! - terminal drain: 1s grace → SIGTERM → 3s → SIGKILL;
//! - shutdown sweep (session_shutdown): SIGTERM → 3s → SIGKILL.
//!
//! Intentional differences: the post-exit stdio guard (idle 2s / hard 8s) is
//! approximated by draining pipes until EOF after exit with the same 8s hard
//! cap (TE-D18); rpi's extension ABI has no toolExecute abort channel, so
//! user-level aborts surface through `kill_on_drop` and the shutdown sweep
//! instead (registered as an ABI candidate gap).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use crate::artifacts::{self, ArtifactPaths};
use crate::launch::args::{self, BuildArgsInput, TaskDelivery};
use crate::launch::binary;
use crate::runner::budget;
use crate::runner::events::{
    self, BoundedByteTail, BoundedLineReader, ChildLifecycleAction, ChildRunState,
    DEFAULT_MAX_OUTPUT_BYTES, DEFAULT_MAX_OUTPUT_LINES, MAX_CHILD_PENDING_LINE_BYTES,
    MAX_CHILD_STDERR_BYTES,
};
use crate::runner::streaming::{self, StreamMeta};

/// One streaming frame push (`onUpdate` payload, execution.ts:824-845):
/// `(content text, details JSON)`. Bound to the FFI sink in `tool.rs`,
/// collectors in tests — same seam pattern as the smart-fetch FramePush.
pub type StreamFrameSink = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// Async step-activity projection (FR-C): `(child index, {currentTool,
/// currentPath, turnCount, toolCount})` written into the run status so
/// `subagent_wait` can show live tool lines.
pub type StepStatusSink = Arc<dyn Fn(u32, &Value) + Send + Sync>;

/// Control-event sink (long-running guard): parent/background consumers that
/// need every `needs_attention` / `active_long_running` transition.
pub type ControlEventSink = Arc<dyn Fn(&crate::runner::control::ControlEvent) + Send + Sync>;

/// Cooperative abort probe (extension-ABI abort-channel gap): polls the
/// host's `ctx.aborted` for the dispatch's toolCallId. The native dispatch
/// is a synchronous FFI call the runtime cannot cancel — a foreground run
/// checks this between child events / each activity tick and shuts its
/// child down when the user aborts the turn.
pub type AbortProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// The activity-timer tick upstream arms whenever `onUpdate` is present
/// (execution.ts:1009-1019). The derivation engine the timer also feeds is
/// out of TE09 scope; the tick still pushes a frame so long quiet stretches
/// keep the durationMs/lastActivityAt projection fresh.
const ACTIVITY_TICK_MS: u64 = 1000;
/// Abort-probe cadence for non-streaming foreground waits (the streaming
/// path piggybacks on the 1s activity tick).
const ABORT_POLL_MS: u64 = 500;

pub const DEFAULT_FOREGROUND_TIMEOUT_MS: u64 = 30 * 60 * 1000;

/// S39 (#3245): a final assistant response that hit the output-token limit is
/// a failure; the partial text is still returned.
pub const TRUNCATED_RESPONSE_ERROR: &str =
    "Response was truncated: the model reached its maximum output length.";
const FINAL_STOP_GRACE_MS: u64 = 1000;
const TIMEOUT_SIGINT_TO_TERM_MS: u64 = 1000;
const TIMEOUT_TERM_TO_KILL_MS: u64 = 4000;
const DRAIN_TERM_TO_KILL_MS: u64 = 3000;
/// Upper bound on how long a post-final compaction may hold the drain open.
/// Compaction is allowed to finish, but a stuck child must not hang the run
/// forever (R18.9.2: the wait is bounded).
const FINAL_COMPACTION_MAX_MS: u64 = 5 * 60 * 1000;
const SHUTDOWN_TERM_TO_KILL_MS: u64 = 3000;
const POST_EXIT_DRAIN_HARD_MS: u64 = 8000;
/// After a steer is delivered, keep the terminal drain open long enough for
/// the child to start its follow-up turn (upstream `queuedDrainHold`,
/// execution.ts:699-720). The child's ack file is the delivery signal; a
/// pending request file holds the drain until the child consumes it.
const STEER_DRAIN_HOLD_MS: u64 = 5000;
/// Upper bound on the contiguous steer hold so an unconsumed inbox file
/// cannot keep the child alive forever (TE-D55; mirrors the bounded
/// compaction wait).
const STEER_DRAIN_HOLD_MAX_MS: u64 = 60_000;

fn file_mtime_ms(path: &std::path::Path) -> Option<u64> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
}

/// `childSessionHasQueuedMessages` approximation for the subprocess model:
/// a steer request is queued while it sits in the inbox, and a recent ack
/// means `sendUserMessage` was accepted but the child may not have started
/// its turn yet. Holding the drain prevents a SIGTERM (now classified as a
/// successful forced drain) from silently discarding a post-terminal steer.
fn steer_hold_active(inbox: &std::path::Path, now_ms: u64) -> bool {
    if let Ok(entries) = std::fs::read_dir(inbox) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "capability.json"
                || name == "steer-inbox-closed.json"
                || !name.ends_with(".json")
            {
                continue;
            }
            return true;
        }
    }
    let Some(ack_dir) = inbox
        .parent()
        .and_then(|parent| parent.parent())
        .map(|control| control.join("steer-acks"))
    else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(ack_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        name.ends_with(".json")
            && file_mtime_ms(&entry.path())
                .is_some_and(|mtime| now_ms.saturating_sub(mtime) < STEER_DRAIN_HOLD_MS)
    })
}

/// Live children registry for the shutdown sweep. `kill_on_drop(true)` covers
/// future-drop and process-exit; this covers `session_shutdown` events and the
/// async `stop` action (FR-P1-04: stop is terminal, so the running child is
/// signalled through the registry by run id). The child index rides along
/// for child-scoped stops (#1367/#1603: stop one child of a multi-child
/// async run without widening to the whole run).
type LiveChildEntry = (u32, String, u32, Arc<tokio::sync::Mutex<Child>>);
static LIVE_CHILDREN: Mutex<BTreeMap<u64, LiveChildEntry>> = Mutex::new(BTreeMap::new());
static NEXT_CHILD_ID: AtomicU64 = AtomicU64::new(1);

fn register_child(
    child: Child,
    run_id: &str,
    child_index: u32,
) -> (u64, u32, Arc<tokio::sync::Mutex<Child>>) {
    let id = NEXT_CHILD_ID.fetch_add(1, Ordering::Relaxed);
    let pid = child.id().unwrap_or(0);
    let shared = Arc::new(tokio::sync::Mutex::new(child));
    LIVE_CHILDREN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, (pid, run_id.to_string(), child_index, shared.clone()));
    (id, pid, shared)
}

fn unregister_child(id: u64) {
    LIVE_CHILDREN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
}

/// Whether the child behind `pid` is still running. The run task usually
/// holds the child across `wait()`; when the mutex is free, `try_wait` both
/// checks and reaps an exited child (the run's later `wait()` still returns
/// the cached status). Otherwise probe the pid directly on Unix.
fn child_alive(pid: u32, child: &Arc<tokio::sync::Mutex<Child>>) -> bool {
    if pid == 0 {
        return false;
    }
    // `Child::try_wait` needs a Tokio reactor (pidfd reaper on Linux). The
    // session_shutdown harvest runs inside `block_on`, but the `stop` action
    // can call the ladder straight from the host dispatch thread — there the
    // pid probe below is the only safe check.
    if tokio::runtime::Handle::try_current().is_ok()
        && let Ok(mut guard) = child.try_lock()
    {
        return match guard.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            // Already reaped (or the handle is unusable): treat as gone so
            // the shutdown ladder cannot spin until the deadline.
            Err(_) => false,
        };
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only probes process existence; it never delivers
        // a signal. ESRCH = gone, EPERM = alive under another owner.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        // No pid probe without the guard; the shared deadline still bounds
        // the stop.
        true
    }
}

/// Shared stop ladder: SIGTERM every matched child, poll for actual exit,
/// and SIGKILL only the survivors at one shared deadline. Returns immediately
/// when nothing matches — terminal/finished runs keep their registry entry but
/// have no live children, so they must never pay the grace.
fn stop_matching_children(matches: impl Fn(&LiveChildEntry) -> bool) {
    let children: Vec<LiveChildEntry> = {
        let live = LIVE_CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
        live.values()
            .filter(|entry| matches(entry))
            .cloned()
            .collect()
    };
    if children.is_empty() {
        return;
    }
    for (pid, ..) in &children {
        signal_pid(*pid, Signal::Term);
    }
    let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_TERM_TO_KILL_MS);
    loop {
        if children
            .iter()
            .all(|(pid, _, _, child)| !child_alive(*pid, child))
        {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
    for (pid, _, _, child) in &children {
        if child_alive(*pid, child) {
            signal_pid(*pid, Signal::Kill);
        }
    }
}

/// Signal every live child spawned for `run_id` (async stop): SIGTERM now,
/// SIGKILL for survivors after the shared shutdown grace. Returns immediately
/// when the run has no live children (the common `session_shutdown` case:
/// finished async runs stay registered for `status`/`wait`).
pub fn request_stop_for_run(run_id: &str) {
    stop_matching_children(|entry| entry.1 == run_id);
}

/// V110-03 FR-D (R5.4.1–R5.4.3): the interrupt ladder. Same signal ladder as
/// [`request_stop_for_run`] — one SIGTERM to the child's process group (the
/// rpi child aborts its current turn cooperatively: `request_abort()` →
/// `agent_settled{aborted:true}` → exit 143), then SIGKILL for survivors at
/// the shared 3 s hard-settle deadline (upstream `interruptRunner()` →
/// `abortChild()` + the 3000 ms `hardTimer` in execution.ts:1435-1455 @
/// v0.90.0). Kept as its own entry point so the two actions can diverge
/// (stop is terminal, interrupt pauses); the terminal classification is the
/// caller's (`interrupt_requested` vs `stop_requested`), never the signal's.
/// [VARIANT] The upstream channel is the in-process session abort; rpi's
/// child is a separate `rpi --mode json -p` process, so the signal is the
/// channel (ADR-0052 decision 8).
pub fn interrupt_children_for_run(run_id: &str) {
    stop_matching_children(|entry| entry.1 == run_id);
}

/// Stop the live children of several runs under one shared grace (the
/// `session_shutdown` harvest path): total stall is one grace, not one per
/// run, and it is skipped entirely when no run has a live child.
pub fn request_stop_for_runs(run_ids: &[String]) {
    let ids: std::collections::HashSet<&str> = run_ids.iter().map(String::as_str).collect();
    stop_matching_children(|entry| ids.contains(entry.1.as_str()));
}

/// Signal only the live children of one child index within `run_id`
/// (#1367/#1603 child-scoped stop — the model-attempt loop re-spawns under
/// the same index, so every live pid of that index is signalled; siblings
/// keep running). SIGTERM now, SIGKILL for survivors after the shared grace.
pub fn request_stop_for_run_child(run_id: &str, child_index: u32) {
    stop_matching_children(|entry| entry.1 == run_id && entry.2 == child_index);
}

/// Kill every live child (SIGTERM → shared grace → SIGKILL). Called from the
/// `session_shutdown` event handler; runs on the plugin runtime. Returns
/// immediately when no child is live.
pub async fn kill_all_children_for_shutdown() {
    let children: Vec<LiveChildEntry> = {
        LIVE_CHILDREN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    };
    if children.is_empty() {
        return;
    }
    for (pid, ..) in &children {
        signal_pid(*pid, Signal::Term);
    }
    let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_TERM_TO_KILL_MS);
    loop {
        if children
            .iter()
            .all(|(pid, _, _, child)| !child_alive(*pid, child))
        {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(25))).await;
    }
    for (pid, _, _, child) in &children {
        if child_alive(*pid, child) {
            signal_pid(*pid, Signal::Kill);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Int,
    Term,
    Kill,
}

/// Signal the child by pid. The child mutex stays with the run (held across
/// `wait()`), so ladders must never contend for it — signals are pid-direct,
/// matching the upstream `proc.kill(...)` calls.
fn signal_pid(pid: u32, signal: Signal) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        let signum = match signal {
            Signal::Int => libc::SIGINT,
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // Safety: kill(2) with a checked pid. The child is its own process
        // group leader (`process_group(0)`), so signal the whole group first
        // to terminate a launcher wrapper's children too; fall back to the
        // direct pid if the group is already gone.
        unsafe {
            if libc::kill(-(pid as i32), signum) != 0 {
                libc::kill(pid as i32, signum);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
    }
}

/// #55 intercom coordination detach context: host channel + orchestrator
/// session identity for a foreground single run whose child may block on
/// `contact_supervisor`. Present only on the sync single dispatch (async
/// runs wake the idle parent through the fleet-loop ask delivery instead —
/// `fleet::deliver_supervisor_asks`; composite sync paths do not detach,
/// matching the observed upstream surface where the blocking face is the
/// single delegation).
#[derive(Clone)]
pub struct IntercomDetachContext {
    pub calls: crate::AsyncHostCalls,
    pub session_id: String,
}

#[derive(Clone, Default)]
pub struct ForegroundRunInput {
    pub agent_name: String,
    pub agent_system_prompt: String,
    pub agent_system_prompt_mode: &'static str,
    pub agent_tools: Option<Vec<String>>,
    /// #1776 (R7.1.4.2): agent deny-list → `--exclude-tools`.
    pub agent_exclude_tools: Vec<String>,
    /// S32/S47: agent `mcp:server.tool` selectors.
    pub mcp_direct_tools: Vec<String>,
    /// Agent `mutationTools` (long-running guard classification).
    pub mutation_tools: Vec<String>,
    pub agent_extensions: Option<Vec<String>>,
    pub agent_subagent_only_extensions: Option<Vec<String>>,
    /// The agent's declared `allowedAgents` (#2338): the child's own
    /// descendant launches run under its intersection with the inherited
    /// session ceiling.
    pub agent_allowed_agents: Option<Vec<String>>,
    /// Reviewer diff baseline (#2333): captured at launch when the agent's
    /// tools include `watchdog_diff`; the child registers the bounded diff
    /// tool only when present.
    pub diff_baseline: Option<String>,
    /// Resolved tool budget env value (#2302); `None` leaves the env unset.
    pub tool_budget_env: Option<String>,
    /// S17: raw structured_output schema for this child.
    pub output_schema: Option<Value>,
    /// Parent session's project-trust decision (#2570); `Some(false)` adds
    /// `--no-approve` to the child argv.
    pub project_trusted: Option<bool>,
    pub agent_inherit_project_context: bool,
    /// `inheritGlobalContext` (#3206) — see `BuildArgsInput`.
    pub agent_inherit_global_context: bool,
    pub agent_inherit_skills: bool,
    /// V19-03 S11: the resolved runner launcher (recorded in the trusted
    /// recovery record; the argv below wraps the spawn).
    #[allow(dead_code)]
    pub launcher: Option<crate::recovery::LauncherRecord>,
    /// The launcher argv (`[...launcher argv, program, ...args]`).
    pub launcher_argv: Option<Vec<String>>,
    pub task: String,
    pub task_delivery: Option<TaskDelivery>,
    pub cwd: PathBuf,
    pub session_dir: Option<PathBuf>,
    /// `session_dir` is this run's own derived root (`<runId>` below the
    /// parent session dir), so a post-run `.jsonl` lookup cannot pick up
    /// another run's transcript. Explicit/shared roots stay `false`.
    pub session_dir_is_derived: bool,
    pub session_file: Option<PathBuf>,
    /// V110-04 R110-S05: tracked-file snapshot of `cwd` taken before the
    /// child starts; a timeout compares against it for the recovery summary.
    pub mutation_snapshot: Option<crate::p1::mutation_evidence::TrackedMutationSnapshot>,
    /// TE-D57 completion (execution.ts:1650-1654): the requested report a
    /// timeout's recovery summary can observe — a `file-only` output file
    /// with its pre-launch snapshot, or a structured-output run.
    pub requested_report: Option<crate::p1::mutation_evidence::RequestedReport>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub run_id: String,
    pub timeout_ms: Option<u64>,
    /// Child position within the run (0 for single delegation; the parallel
    /// runner assigns each task its index — artifact naming
    /// `{runId}_{agent}_{index}_*` and `RPI_SUBAGENT_CHILD_INDEX` derive from
    /// it, executor 5929-5966).
    pub child_index: u32,
    /// Effective cap the child's own nesting checks enforce.
    pub child_max_subagent_depth: u64,
    pub artifacts_dir: Option<PathBuf>,
    pub include_jsonl: bool,
    pub include_transcript: bool,
    pub parent_session_id: Option<String>,
    pub self_extension: Option<String>,
    pub fanout_authorized: bool,
    /// Resolved skill names (`shared.resolvedSkillNames`) for the streaming
    /// progress snapshot; None drops the `skills` field (upstream spreads
    /// undefined away).
    pub resolved_skill_names: Option<Vec<String>>,
    /// Context mode label ("fresh"/"fork") carried by the streaming result
    /// snapshot (the terminal `context` field's streaming counterpart).
    pub context_label: String,
    /// Steer inbox for async children (FR-P1-04); None clears the env.
    pub steer_inbox: Option<PathBuf>,
    /// Effective thinking ceiling (#1397 `subagents.maxThinking` + inherited
    /// env intersection) propagated to the child env; `None` clears it.
    pub thinking_ceiling: Option<String>,
    /// Child session display name (#1615 `deriveChildSessionName`);
    /// `None` clears the env.
    pub session_name: Option<String>,
    /// Supervisor channel dir (FR-P1-10); None clears the env.
    pub supervisor_channel: Option<PathBuf>,
    /// #55: when Some (sync single dispatch + active supervisor channel —
    /// upstream `allowIntercomDetach` = the intercom bridge marker), a
    /// blocking ask detaches this run instead of deadlocking the dispatch.
    pub intercom_detach: Option<IntercomDetachContext>,
    /// Streaming frame sink (TE09 FR-A): every progress-bearing child event
    /// and each 1s activity tick pushes a `{mode:"single", ...}` snapshot
    /// (execution.ts fireUpdate). None = non-streaming run (no dispatch id).
    pub stream_sink: Option<StreamFrameSink>,
    /// Step activity projection (TE09 FR-C): async runs mirror currentTool/
    /// currentPath into their status document so `subagent_wait` shows live
    /// tool lines. None for plain foreground runs.
    pub step_status: Option<StepStatusSink>,
    /// Resolved control config + event sink (long-running guard).
    pub control: crate::runner::control::ResolvedControlConfig,
    pub control_sink: Option<ControlEventSink>,
    /// Cooperative abort probe (see [`AbortProbe`]): checked on every
    /// activity tick and between stdout events while waiting for the child.
    /// None = no abort channel (test fakes, detached async runs).
    pub abort_probe: Option<AbortProbe>,
}

#[derive(Debug, Clone, Default)]
pub struct ForegroundRunResult {
    pub exit_code: i32,
    pub error: Option<String>,
    pub final_output: String,
    pub usage: Value,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub timed_out: bool,
    pub process_signal: Option<String>,
    /// #2653 (9bc8f2d1): the final output is unfinished streamed text
    /// recovered from a timeout or a child session/prompt error. It is
    /// labeled in `final_output`, never satisfies acceptance, and is never
    /// written to a bound output file.
    pub output_partial: bool,
    /// S40 (#3227): a terminal acceptance report closed guidance; steer and
    /// follow-up requests must be rejected until an explicit resume.
    pub acceptance_final: bool,
    pub tool_count: u64,
    /// Assistant turns (`AgentProgress.turnCount` terminal projection).
    pub turns: u64,
    pub activity_state: Option<crate::runner::control::ActivityState>,
    /// Live `result.toolBudget` projection (execution.ts:490/1108-1110):
    /// present whenever this child runs with a budget. Terminal `outcome` is
    /// `within-budget` / `soft-reached` / `hard-reached` / `hard-blocked`
    /// (#2876).
    pub tool_budget: Option<Value>,
    /// `result.toolBudgetBlocked` (execution.ts:1201-1209).
    pub tool_budget_blocked: bool,
    pub control_events: Vec<crate::runner::control::ControlEvent>,
    pub last_activity_at: Option<u64>,
    pub duration_ms: u64,
    pub artifact_paths: Option<ArtifactPaths>,
    pub session_file: Option<PathBuf>,
    /// #55: the dispatch returned early for intercom coordination — the
    /// child keeps running under a background continuation and its result
    /// arrives as a completion session message (upstream "detached"
    /// receipt family).
    pub detached: bool,
    pub detach_reason: Option<String>,
    /// Raw assistant/toolResult messages from the child; P0 consumers are
    /// tests (details compact them away upstream).
    #[allow(dead_code)]
    pub messages: Vec<Value>,
    pub truncation: Option<Value>,
}

const PROMPT_REDACTED: &str = "[prompt redacted]";

/// Per-run metadata for control events (the state itself stays lock-protected).
#[derive(Clone)]
struct GuardContext {
    control: crate::runner::control::ResolvedControlConfig,
    run_id: String,
    agent: String,
    index: u32,
    thinking: Option<String>,
    /// The launch's resolved budget, so a blocked mutating call is not
    /// counted as a failure and the tool-end projection stays exact.
    tool_budget: Option<crate::p1::tool_budget::ResolvedToolBudget>,
    /// Task text for `ControlEvent.taskPreview` (subagent-control.ts:184;
    /// execution.ts:914 passes the task on every foreground event).
    task_preview: Option<String>,
}

const MUTATING_FAILURE_WINDOW_MS: u64 = 5 * 60 * 1000;

fn control_event_for(
    state: &crate::runner::events::ChildRunState,
    guard: &GuardContext,
    now: u64,
    to: crate::runner::control::ActivityState,
    reason: &str,
    message: Option<String>,
    recent_failure_summary: Option<String>,
) -> crate::runner::control::ControlEvent {
    crate::runner::control::build_control_event(crate::runner::control::ControlEventInput {
        to: Some(to),
        from: state.activity_state,
        run_id: guard.run_id.clone(),
        agent: guard.agent.clone(),
        index: Some(guard.index),
        ts: now,
        last_activity_at: state.last_activity_at,
        message,
        reason: Some(reason.to_string()),
        turns: Some(state.turns),
        tokens: Some(state.usage_input + state.usage_output),
        tool_count: Some(state.tool_count),
        current_tool: state.current_tool.clone(),
        tool_call_id: state.current_tool_call_id.clone(),
        current_tool_duration_ms: state
            .current_tool_started_at
            .map(|started| now.saturating_sub(started)),
        current_path: state.current_path.clone(),
        elapsed_ms: matches!(
            reason,
            "time_threshold" | "turn_threshold" | "token_threshold"
        )
        .then(|| now.saturating_sub(state.started_at_ms.unwrap_or(now))),
        task_preview: guard.task_preview.clone(),
        recent_failure_summary,
        ..crate::runner::control::ControlEventInput::default()
    })
}

fn record_control_event(
    state: &mut crate::runner::events::ChildRunState,
    event: crate::runner::control::ControlEvent,
    events: &mut Vec<crate::runner::control::ControlEvent>,
) {
    state.control_events.push(event.clone());
    state.pending_control_events.push(event.clone());
    let overflow = state.control_events.len().saturating_sub(64);
    if overflow > 0 {
        state.control_events.drain(..overflow);
    }
    let pending_overflow = state.pending_control_events.len().saturating_sub(64);
    if pending_overflow > 0 {
        state.pending_control_events.drain(..pending_overflow);
    }
    if event.to == crate::runner::control::ActivityState::NeedsAttention {
        state.attention_sticky = true;
        state.attention_activity_at = state.last_activity_at;
    }
    events.push(event);
}

fn evaluate_control(
    state: &mut crate::runner::events::ChildRunState,
    guard: &GuardContext,
    now: u64,
) -> Vec<crate::runner::control::ControlEvent> {
    let mut events = Vec::new();
    if !guard.control.enabled {
        state.activity_state = None;
        state.attention_sticky = false;
        return events;
    }
    // A failure/idle notice stays visible until the child produces new
    // activity (upstream keeps `progress.activityState` across ticks), but a
    // second open tool that crosses its own threshold while the latch is set
    // must still get its event.
    let attention_sticky =
        state.attention_sticky && state.last_activity_at == state.attention_activity_at;
    if attention_sticky {
        state.activity_state = Some(crate::runner::control::ActivityState::NeedsAttention);
    } else {
        state.attention_sticky = false;
        state.activity_state = None;
    }
    // Pick the oldest open call that has not had its own threshold notice
    // yet. Eligibility (including the timeout-exempt tools) is filtered in
    // the same pass, exactly like upstream `openToolAttentionTarget`
    // (execution.ts:884-886): an exempt `contact_supervisor`/`subagent_wait`
    // call must not shadow a concurrent non-exempt tool. Filtering before
    // claiming is what lets a second/third parallel call get attention while
    // the first remains open.
    let pending_candidate = state
        .pending_tool_calls
        .iter()
        .filter(|(_, pending)| {
            !pending.attention_emitted
                && crate::runner::control::should_emit_open_tool_attention(
                    &guard.control,
                    Some(pending.tool.as_str()),
                    Some(pending.started_at),
                    now,
                )
        })
        .min_by_key(|(_, pending)| pending.started_at)
        .map(|(id, pending)| (id.clone(), pending.clone()));
    let current_tool_open = state.current_tool.is_some()
        && !state.current_tool_attention_emitted
        && crate::runner::control::should_emit_open_tool_attention(
            &guard.control,
            state.current_tool.as_deref(),
            state.current_tool_started_at,
            now,
        );
    let open_tool = pending_candidate
        .as_ref()
        .map(|(_, pending)| pending.tool.as_str())
        .or(state.current_tool.as_deref());
    let can_emit_open_tool = pending_candidate.is_some() || current_tool_open;
    if can_emit_open_tool {
        let open_started = pending_candidate
            .as_ref()
            .map(|(_, pending)| pending.started_at)
            .or(state.current_tool_started_at);
        let duration_ms = open_started.map(|started| now.saturating_sub(started));
        let mut event = control_event_for(
            state,
            guard,
            now,
            crate::runner::control::ActivityState::NeedsAttention,
            "tool_open_threshold",
            Some(format!(
                "{} has had tool '{}' open for {}s",
                guard.agent,
                open_tool.unwrap_or("tool"),
                duration_ms.unwrap_or(0) / 1000
            )),
            None,
        );
        if let Some((id, pending)) = &pending_candidate {
            event.current_tool = Some(pending.tool.clone());
            event.tool_call_id = Some(id.clone());
            event.current_path = pending.path.clone();
            event.current_tool_duration_ms = Some(now.saturating_sub(pending.started_at));
        }
        // Mark before the notification claim: a `notifyOn` filter must not
        // make the same call eligible forever and starve later calls.
        if let Some((id, _)) = &pending_candidate {
            if let Some(pending) = state.pending_tool_calls.get_mut(id) {
                pending.attention_emitted = true;
            }
        } else {
            state.current_tool_attention_emitted = true;
        }
        state.activity_state = Some(crate::runner::control::ActivityState::NeedsAttention);
        if crate::runner::control::claim_notification(
            &guard.control,
            &event,
            &mut state.seen_control_keys,
        ) {
            record_control_event(state, event, &mut events);
        }
    } else if !attention_sticky
        && crate::runner::control::derive_activity_state(
            &guard.control,
            state.started_at_ms.unwrap_or(now),
            state.last_activity_at,
            state.turns,
            open_tool,
            guard.thinking.as_deref(),
            now,
        )
        .is_some()
    {
        let event = control_event_for(
            state,
            guard,
            now,
            crate::runner::control::ActivityState::NeedsAttention,
            "idle",
            None,
            None,
        );
        state.activity_state = Some(crate::runner::control::ActivityState::NeedsAttention);
        if crate::runner::control::claim_notification(
            &guard.control,
            &event,
            &mut state.seen_control_keys,
        ) {
            record_control_event(state, event, &mut events);
        }
    } else if !attention_sticky
        && !state.active_long_running_notified
        && let Some(trigger) = crate::runner::guard::next_long_running_trigger(
            &guard.control,
            &crate::runner::guard::LongRunningMetrics {
                started_at: state.started_at_ms.unwrap_or(now),
                now,
                turns: state.turns,
                tokens: state.usage_input + state.usage_output,
            },
        )
    {
        let event = control_event_for(
            state,
            guard,
            now,
            crate::runner::control::ActivityState::ActiveLongRunning,
            trigger.as_str(),
            None,
            None,
        );
        state.active_long_running_notified = true;
        state.activity_state = Some(crate::runner::control::ActivityState::ActiveLongRunning);
        if crate::runner::control::claim_notification(
            &guard.control,
            &event,
            &mut state.seen_control_keys,
        ) {
            record_control_event(state, event, &mut events);
        }
    } else if !attention_sticky && state.active_long_running_notified {
        state.activity_state = Some(crate::runner::control::ActivityState::ActiveLongRunning);
    }
    events
}

fn process_tool_end(
    state: &mut crate::runner::events::ChildRunState,
    guard: &GuardContext,
    signal: &crate::runner::events::ToolEndSignal,
) -> Vec<crate::runner::control::ControlEvent> {
    let mut events = Vec::new();
    if !guard.control.enabled || !signal.mutates {
        return events;
    }
    // #2876/#2302: a hard-budget block has its own signal and is not a
    // failing mutation. The message must match this run's exact shape
    // (count + hard + tool attribution), never a loose substring: an
    // ordinary error that merely mentions the budget must not reset the
    // failure streak. `events` classified the full result text; the guard
    // check is the fallback for test-constructed signals.
    let budget_blocked = signal.budget_blocked
        || guard.tool_budget.as_ref().is_some_and(|budget| {
            crate::p1::tool_budget::is_tool_budget_blocked_message(
                budget,
                &signal.error,
                Some(signal.tool.as_str()),
            )
        });
    if budget_blocked && let Some(budget) = guard.tool_budget.as_ref() {
        state.tool_budget = Some(crate::p1::tool_budget::tool_budget_state(
            budget,
            state.tool_count.max(budget.hard + 1),
            Some(signal.tool.as_str()),
        ));
        state.tool_budget_blocked = true;
    }
    if !crate::runner::guard::did_mutating_tool_fail(signal.is_error) || budget_blocked {
        crate::runner::guard::reset_mutating_failure_state(&mut state.mutating_failures);
        return events;
    }
    crate::runner::guard::record_mutating_failure(
        &mut state.mutating_failures,
        crate::runner::guard::FailedMutatingAttempt {
            tool: signal.tool.clone(),
            path: signal.path.clone(),
            error: signal.error.clone(),
            ts: signal.ts,
        },
        MUTATING_FAILURE_WINDOW_MS,
    );
    if crate::runner::guard::should_escalate_mutating_failures(
        &state.mutating_failures,
        guard.control.failed_tool_attempts_before_attention,
    ) {
        let summary =
            crate::runner::guard::summarize_recent_mutating_failures(&state.mutating_failures);
        let mut event = control_event_for(
            state,
            guard,
            signal.ts,
            crate::runner::control::ActivityState::NeedsAttention,
            "tool_failures",
            Some(format!(
                "{} needs attention after repeated mutating tool failures",
                guard.agent
            )),
            Some(summary),
        );
        // The display slot may already point at another overlapping call by
        // the time the end event is processed. The ended call's own facts are
        // authoritative (execution.ts:1181-1189 passes `toolSnapshot` fields
        // explicitly instead of reading the current progress slot).
        event.current_tool = Some(signal.tool.clone());
        event.current_path = signal.path.clone();
        event.tool_call_id = Some(signal.tool_call_id.clone());
        event.current_tool_duration_ms = signal
            .started_at
            .map(|started| signal.ts.saturating_sub(started));
        state.activity_state = Some(crate::runner::control::ActivityState::NeedsAttention);
        if crate::runner::control::claim_notification(
            &guard.control,
            &event,
            &mut state.seen_control_keys,
        ) {
            record_control_event(state, event, &mut events);
        }
    }
    events
}

/// The artifact paths of one foreground child (`getArtifactsDir` + the
/// `{runId}_{agent}_{index}_*` naming), `None` without an artifacts dir.
fn foreground_artifact_paths(input: &ForegroundRunInput) -> Option<ArtifactPaths> {
    input.artifacts_dir.as_ref().map(|dir| {
        artifacts::get_artifact_paths(
            dir,
            &input.run_id,
            &input.agent_name,
            Some(input.child_index),
        )
    })
}

/// Run one child to completion (blocking the caller's async context — the
/// plugin runs it on its private runtime while the host dispatch thread
/// waits).
pub async fn run_foreground(input: &ForegroundRunInput) -> ForegroundRunResult {
    let start = std::time::Instant::now();
    let artifact_paths = foreground_artifact_paths(input);

    let effective_agent_tools = if input.output_schema.is_some() {
        let mut tools = input.agent_tools.clone().unwrap_or_default();
        if !tools.iter().any(|tool| tool == "structured_output") {
            tools.push("structured_output".to_string());
        }
        Some(tools)
    } else {
        input.agent_tools.clone()
    };
    let launch = args::build_rpi_args(&BuildArgsInput {
        base_args: vec!["--mode".into(), "json".into(), "-p".into()],
        task: input.task.clone(),
        task_delivery: input.task_delivery,
        session_enabled: true,
        session_dir: input.session_dir.clone(),
        session_file: input.session_file.clone(),
        model: input.model.clone(),
        thinking: input.thinking.clone(),
        system_prompt: Some(input.agent_system_prompt.clone()),
        system_prompt_mode: input.agent_system_prompt_mode,
        inherit_project_context: input.agent_inherit_project_context,
        inherit_global_context: input.agent_inherit_global_context,
        inherit_skills: input.agent_inherit_skills,
        require_read_tool: false,
        tools: effective_agent_tools,
        exclude_tools: input.agent_exclude_tools.clone(),
        extensions: input.agent_extensions.clone(),
        subagent_only_extensions: input.agent_subagent_only_extensions.clone(),
        mcp_direct_tools: input.mcp_direct_tools.clone(),
        prompt_file_stem: Some(input.agent_name.clone()),
        run_id: Some(input.run_id.clone()),
        child_agent_name: Some(input.agent_name.clone()),
        child_index: Some(input.child_index as usize),
        parent_session_id: input.parent_session_id.clone(),
        fanout_authorized: input.fanout_authorized,
        self_extension: input.self_extension.clone(),
        steer_inbox: input.steer_inbox.clone(),
        thinking_ceiling: input.thinking_ceiling.clone(),
        session_name: input.session_name.clone(),
        supervisor_channel: input.supervisor_channel.clone(),
        descendant_allowed_agents: args::effective_descendant_allowlist(
            input.agent_allowed_agents.as_deref(),
            &input.agent_name,
        ),
        diff_baseline: input.diff_baseline.clone(),
        tool_budget_env: input.tool_budget_env.clone(),
        project_trusted: input.project_trusted,
    });

    let mut launch = match launch {
        Ok(launch) => launch,
        Err(error) => return failed_result(input, artifact_paths, start, error.to_string()),
    };
    if let Some(schema) = &input.output_schema {
        launch.env.insert(
            "RPI_SUBAGENT_STRUCTURED_OUTPUT_SCHEMA".into(),
            Some(serde_json::to_string(schema).unwrap_or_default()),
        );
        launch.env.insert(
            "RPI_SUBAGENT_STRUCTURED_OUTPUT_PATH".into(),
            Some(
                launch
                    .temp_dir
                    .join("structured-output.json")
                    .to_string_lossy()
                    .to_string(),
            ),
        );
    }

    // Depth env rides on top of the shared env (execution.ts:476). #2440:
    // strip inherited Git routing variables so a child's Git commands act on
    // its own cwd, not the parent repository (git-environment.ts @ b6bda32f).
    let mut env: BTreeMap<String, String> = std::env::vars()
        .filter(|(key, _)| !args::is_git_routing_variable(key))
        .collect();
    for (key, value) in &launch.env {
        match value {
            Some(value) => {
                env.insert(key.clone(), value.clone());
            }
            None => {
                env.remove(key);
            }
        }
    }
    for (key, value) in budget::depth_env_for_child(input.child_max_subagent_depth) {
        env.insert(key, value);
    }

    let spawn_command = binary::apply_launcher(
        binary::resolve_spawn_command(&launch.args),
        input.launcher_argv.as_deref(),
    );
    let mut command = Command::new(&spawn_command.program);
    command
        .args(&spawn_command.args)
        .current_dir(&input.cwd)
        .env_clear()
        .envs(&env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // New process group so our signals don't fan out to the host's group.
        command.process_group(0);
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            args::cleanup_temp_dir(&launch.temp_dir);
            return failed_result(
                input,
                artifact_paths,
                start,
                format!(
                    "Failed to spawn subagent process '{}': {}",
                    spawn_command.program, error
                ),
            );
        }
    };

    if let Some(paths) = &artifact_paths {
        let _ = artifacts::ensure_artifacts_dir(paths.input_path.parent().unwrap_or(&input.cwd));
        let _ = artifacts::write_artifact(
            &paths.input_path,
            &format!(
                "# Task for {}\n\n{}; live Prompt Audit only.\n",
                input.agent_name, PROMPT_REDACTED
            ),
        );
    }

    let (child_id, child_pid, child_handle) =
        register_child(child, &input.run_id, input.child_index);
    // Persist the pid for the stale-run reconciler (ADR-0019 crash branch):
    // a host crash orphans these children (independent process group, full
    // stdout pipe), and the next plugin init reaps them by recorded pid.
    crate::runner::background::record_child_pid(&input.run_id, child_pid);
    // V110-03: a stop/interrupt that landed in the spawn window — after the
    // run task's early control check, before this registration — found no
    // live child to signal. Apply the shared TERM → 3 s → KILL ladder now
    // (off the async runtime; the exit classification below reads the same
    // control flags) so the child cannot outlive the request, SIGTERM-ignoring
    // children included. Foreground runs are not in the registry and are
    // unaffected.
    if crate::runner::background::find_run(&input.run_id).is_some_and(|handle| {
        handle.control.stop_requested() || handle.control.interrupt_requested()
    }) {
        let run_id = input.run_id.clone();
        let _ =
            tokio::task::spawn_blocking(move || stop_matching_children(|entry| entry.1 == run_id))
                .await;
    }
    // Take the pipes under a short lock; the run must NOT hold the child lock
    // while streams are open (the wait below re-acquires it).
    let (stdout, stderr) = {
        let mut guard = child_handle.lock().await;
        (guard.stdout.take(), guard.stderr.take())
    };

    let run_started = artifacts::now_millis();
    let state = Arc::new(Mutex::new(ChildRunState::default()));
    let tool_budget = input
        .tool_budget_env
        .as_deref()
        .and_then(crate::p1::tool_budget::budget_from_value);
    {
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        state.mutation_tools = input.mutation_tools.clone();
        state.started_at_ms = Some(run_started);
        state.tool_budget_config = tool_budget.clone();
        if let Some(budget) = tool_budget.as_ref() {
            // execution.ts:490: the result starts at `within-budget`.
            state.tool_budget = Some(crate::p1::tool_budget::tool_budget_state(budget, 0, None));
        }
    }
    let raw_tail = Arc::new(Mutex::new(BoundedByteTail::new(MAX_CHILD_STDERR_BYTES)));
    // V13-01 (FR-A/FR-B): one persistent write handle per child run instead
    // of per-line open/close — events.jsonl from stdout, the transcript
    // shared between the stdout and stderr readers (the two tasks share via
    // the Mutex; each line is a synchronous write, same environment as the
    // old per-line append). Writers drop (closing the handles) when the
    // reader tasks end (stdout EOF / run teardown) — FR-A R5.
    let jsonl_writer: Option<Arc<Mutex<artifacts::JsonlWriter>>> = artifact_paths
        .as_ref()
        .filter(|_| input.include_jsonl)
        .map(|p| {
            Arc::new(Mutex::new(artifacts::JsonlWriter::create(
                &p.jsonl_path,
                artifacts::DEFAULT_MAX_JSONL_BYTES,
            )))
        });
    let transcript_writer: Option<Arc<Mutex<artifacts::JsonlWriter>>> = artifact_paths
        .as_ref()
        .filter(|_| input.include_transcript)
        .map(|p| {
            Arc::new(Mutex::new(artifacts::JsonlWriter::create(
                &p.transcript_path,
                artifacts::DEFAULT_MAX_JSONL_BYTES,
            )))
        });
    let stderr_transcript_writer = transcript_writer.clone();

    // Shared run flags.
    let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let child_exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stream_error = Arc::new(Mutex::new(None::<String>));
    let drain_state = state.clone();
    let drain_exited = child_exited.clone();

    // Timeout ladder: SIGINT → 1s → SIGTERM → 4s → SIGKILL (1021-1044).
    // S38 (#3246/#3248): the budget is monotonic and pauses while the child
    // blocks on a supervisor decision/interview.
    let timeout_ms = input.timeout_ms;
    let timed_out_flag = timed_out.clone();
    let timeout_exited = child_exited.clone();
    let timeout_task = timeout_ms.map(|timeout_ms| {
        crate::runner::pausable::PausableTimeout::start(
            Duration::from_millis(timeout_ms),
            move || {
                timed_out_flag.store(true, Ordering::SeqCst);
                if timeout_exited.load(Ordering::SeqCst) {
                    return;
                }
                tokio::spawn(async move {
                    signal_pid(child_pid, Signal::Int);
                    tokio::time::sleep(Duration::from_millis(TIMEOUT_SIGINT_TO_TERM_MS)).await;
                    if timeout_exited.load(Ordering::SeqCst) {
                        return;
                    }
                    signal_pid(child_pid, Signal::Term);
                    tokio::time::sleep(Duration::from_millis(TIMEOUT_TERM_TO_KILL_MS)).await;
                    if !timeout_exited.load(Ordering::SeqCst) {
                        signal_pid(child_pid, Signal::Kill);
                    }
                });
            },
        )
    });

    let timeout_for_events = timeout_task.clone();
    // Terminal-drain ladder: after the terminal event, 1s grace then
    // SIGTERM → 3s → SIGKILL (571-623). The event parser owns the lifecycle
    // flags: a compaction started after the terminal event holds the grace
    // open until `compaction_end`, a retry cancels it, and a fresh arm
    // restarts the 1s window. Upstream records the "did not exit within
    // 1000ms" error only when the drain fired WITHOUT a clean terminal state
    // (watchdog/budget triggers — P1 surfaces); the P0 trigger set only starts
    // this ladder on a clean terminal, so no error is recorded here.
    let drain_run_id = input.run_id.clone();
    let drain_inbox = input.steer_inbox.clone();
    let acceptance_inbox = input.steer_inbox.clone();
    let drain_task = tokio::spawn(async move {
        let mut steer_hold_since: Option<u64> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if drain_exited.load(Ordering::SeqCst) {
                return;
            }
            let (armed, armed_at, compaction_open) = {
                let state = drain_state.lock().unwrap_or_else(|e| e.into_inner());
                (
                    state.lifecycle.drain_armed,
                    state.lifecycle.drain_armed_at,
                    state.lifecycle.compaction_after_final_open,
                )
            };
            let Some(armed_at) = armed_at.filter(|_| armed) else {
                continue;
            };
            let now = artifacts::now_millis();
            let elapsed = now.saturating_sub(armed_at);
            // Upstream re-arms the final drain while the child session has
            // queued messages. Without this a steer delivered just after the
            // terminal stop can be lost to the SIGTERM.
            if let Some(inbox) = drain_inbox.as_deref()
                && steer_hold_active(inbox, now)
            {
                let since = *steer_hold_since.get_or_insert(now);
                if now.saturating_sub(since) < STEER_DRAIN_HOLD_MAX_MS {
                    let mut state = drain_state.lock().unwrap_or_else(|e| e.into_inner());
                    state.lifecycle.drain_armed_at = Some(now);
                    continue;
                }
            } else {
                steer_hold_since = None;
            }
            if compaction_open {
                if elapsed < FINAL_COMPACTION_MAX_MS {
                    continue;
                }
                tracing::warn!(
                    run = %drain_run_id,
                    elapsed_ms = elapsed,
                    "post-final compaction exceeded the bounded drain wait; terminating the child"
                );
            } else if elapsed < FINAL_STOP_GRACE_MS {
                continue;
            }
            if drain_exited.load(Ordering::SeqCst) {
                return;
            }
            // Upstream execution.ts:1375 `forcedDrainAfterFinalSuccess`: a
            // drain forced after a clean terminal stop (or `agent_settled`)
            // without a child error is a successful run, so the SIGTERM we
            // are about to send must not classify it as failed. A bounded
            // compaction that overran (TE-D53) is not silently converted.
            if !compaction_open {
                let mut state = drain_state.lock().unwrap_or_else(|e| e.into_inner());
                if (state.lifecycle.clean_terminal_stop_received || state.agent_settled_received)
                    && state.assistant_error.is_none()
                {
                    state.lifecycle.forced_drain_after_final_success = true;
                }
            }
            signal_pid(child_pid, Signal::Term);
            tokio::time::sleep(Duration::from_millis(DRAIN_TERM_TO_KILL_MS)).await;
            if !drain_exited.load(Ordering::SeqCst) {
                signal_pid(child_pid, Signal::Kill);
            }
            return;
        }
    });

    // stdout reader: bounded line reader + event accumulation + artifacts.
    // The child state lives in the shared slot directly (the streaming face
    // reads snapshots between lines); the run no longer copies it out.
    let stdout_state = state.clone();
    let stdout_raw = raw_tail.clone();
    let stdout_protocol_error = stream_error.clone();
    let stream_meta = StreamMeta {
        index: input.child_index,
        agent: input.agent_name.clone(),
        skills: input.resolved_skill_names.clone(),
        model: input.model.clone(),
        thinking: input.thinking.clone(),
        started_at_ms: run_started,
        // R110-S04: progress rows name the child's session file.
        session_file: input.session_file.clone(),
        session_dir: input.session_dir.clone(),
        session_dir_is_derived: input.session_dir_is_derived,
    };
    let guard = GuardContext {
        control: input.control.clone(),
        run_id: input.run_id.clone(),
        agent: input.agent_name.clone(),
        index: input.child_index,
        thinking: input.thinking.clone(),
        tool_budget: tool_budget.clone(),
        task_preview: (!input.task.is_empty()).then(|| input.task.clone()),
    };
    let frame_sink = input.stream_sink.clone();
    let step_status = input.step_status.clone();
    let control_sink = input.control_sink.clone();
    let stdout_guard = guard.clone();
    let child_index = input.child_index;
    let context_label = input.context_label.clone();
    // Ticker-side copies (the stdout task above owns the originals).
    let ticker_meta = stream_meta.clone();
    let ticker_context = context_label.clone();
    // execution.ts:1009 fires the initial update synchronously when the
    // line handler is attached — BEFORE any child event can exist. Push it
    // before spawning the stdout reader: the reader is a separate task, and
    // under load its first event frame could otherwise land first, making
    // the "initial frame" arrive after progress already exists.
    if let Some(sink) = &frame_sink {
        let (text, details) = {
            let snapshot = state.lock().unwrap_or_else(|e| e.into_inner());
            streaming::single_update_details(
                &snapshot,
                &ticker_meta,
                &ticker_context,
                artifacts::now_millis(),
            )
        };
        sink(&text, &details);
    }
    let stdout_exited = child_exited.clone();
    let stdout_task = tokio::spawn(async move {
        let Some(mut stdout) = stdout else {
            return;
        };
        let mut buffer = vec![0u8; 64 * 1024];
        let mut terminal = false;
        // V13-03 FR-A: last PUSHED event-path frame signature + time (the
        // 1s activity ticker runs separately and stays unchanged).
        let mut last_pushed: Option<(String, std::time::Instant)> = None;

        // Protocol-limit path (execution.ts:1047-1062): record the error and
        // run the SIGTERM → 3s → SIGKILL ladder.
        let limit_exited = stdout_exited.clone();
        let on_limit = {
            let error_slot = stdout_protocol_error.clone();
            move |limit: &events::ProtocolOutputLimit| {
                *error_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(limit.message());
                let limit_exited = limit_exited.clone();
                tokio::spawn(async move {
                    if limit_exited.load(Ordering::SeqCst) {
                        return;
                    }
                    signal_pid(child_pid, Signal::Term);
                    tokio::time::sleep(Duration::from_millis(DRAIN_TERM_TO_KILL_MS)).await;
                    if !limit_exited.load(Ordering::SeqCst) {
                        signal_pid(child_pid, Signal::Kill);
                    }
                });
            }
        };

        let mut line_reader = BoundedLineReader::new(
            "stdout",
            MAX_CHILD_PENDING_LINE_BYTES,
            |line: &str| {
                // V13-01: persistent writers (one handle per run) — no more
                // per-line open/close.
                if let Some(jsonl) = &jsonl_writer {
                    jsonl
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .write_line(line);
                }
                if let Some(transcript) = &transcript_writer {
                    transcript
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .write_line(&format!("stdout: {line}"));
                }
                let trimmed = line.trim();
                let parsed: Option<Value> = serde_json::from_str(trimmed).ok();
                let is_event = parsed
                    .as_ref()
                    .and_then(|value| value.get("type"))
                    .and_then(Value::as_str)
                    .map(|t| t != "session")
                    .unwrap_or(false);
                if !is_event {
                    stdout_raw
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(line.as_bytes());
                    return;
                }
                let now_ms = artifacts::now_millis();
                // Build the bounded snapshot products UNDER the lock — no
                // full-state clone (upstream holds the live result object by
                // reference; cloning `messages` per event is an O(n²) face
                // it does not have). `messages` never leaves the lock: the
                // frame builder walks it for the bounded summaries only.
                let (outcome, status_fields, frame, control_events, drained_control) = {
                    let mut state = stdout_state.lock().unwrap_or_else(|e| e.into_inner());
                    let outcome = state.process_line(trimmed, now_ms);
                    // S40: the acceptance report closes guidance immediately,
                    // not only when the child finally exits. The marker is
                    // the parent-visible signal `deliver_steer` checks during
                    // the finishing window.
                    if state.acceptance_final
                        && let Some(inbox) = &acceptance_inbox
                        && !inbox.join("steer-inbox-closed.json").exists()
                    {
                        let _ = std::fs::write(inbox.join("steer-inbox-closed.json"), "{}");
                    }
                    let control_events = outcome
                        .tool_end
                        .as_ref()
                        .map(|signal| process_tool_end(&mut state, &stdout_guard, signal))
                        .unwrap_or_default();
                    if !outcome.progress_event {
                        (outcome, None, None, control_events, Vec::new())
                    } else {
                        let status_fields = step_status.as_ref().map(|_| {
                            json!({
                                "currentTool": state.current_tool.clone(),
                                "currentToolArgs": state.current_tool_args.clone(),
                                "currentToolStartedAt": state.current_tool_started_at,
                                "currentPath": state.current_path.clone(),
                                "turnCount": state.turns,
                                "toolCount": state.tool_count,
                                "activityState": state.activity_state.map(|state| state.as_str()),
                                "lastActivityAt": state.last_activity_at,
                            })
                        });
                        let drained = if frame_sink.is_some() {
                            std::mem::take(&mut state.pending_control_events)
                        } else {
                            Vec::new()
                        };
                        let frame = frame_sink.as_ref().map(|_| {
                            streaming::single_update_details_with_control(
                                &state,
                                &stream_meta,
                                &context_label,
                                now_ms,
                                &drained,
                            )
                        });
                        (outcome, status_fields, frame, control_events, drained)
                    }
                };
                if let Some(timer) = &timeout_for_events {
                    if let Some(start) = &outcome.tool_start
                        && crate::runner::pausable::is_blocking_supervisor_tool(
                            &start.tool,
                            &start.args,
                        )
                    {
                        timer.pause(&start.tool_call_id);
                    }
                    if let Some(end) = &outcome.tool_end {
                        timer.resume(&end.tool_call_id);
                    }
                }
                for event in &control_events {
                    if let Some(sink) = &control_sink {
                        sink(event);
                    }
                }
                match outcome.lifecycle {
                    ChildLifecycleAction::StartDrain => terminal = true,
                    ChildLifecycleAction::CancelDrain => terminal = false,
                    ChildLifecycleAction::None => {}
                }
                // Per-event streaming face (execution.ts:914/929/972/1005
                // fireUpdate): one frame per progress-bearing event.
                if let Some(ref fields) = status_fields
                    && let Some(status) = &step_status
                {
                    status(child_index, fields);
                }
                if let Some((text, details)) = frame
                    && let Some(sink) = &frame_sink
                {
                    // V13-03 FR-A event-path signature gate: same
                    // activity signature as the last PUSHED frame is
                    // skipped, except for the 1s heartbeat fallback
                    // (R3) and the must-push frames (R4: first frame,
                    // terminal/drain frame).
                    let signature = frame_signature(status_fields.as_ref(), &text);
                    let must_push = last_pushed.is_none()
                        || terminal
                        || last_pushed
                            .as_ref()
                            .is_some_and(|(prev, _)| *prev != signature);
                    let heartbeat = last_pushed.as_ref().is_some_and(|(_, at)| {
                        at.elapsed() >= Duration::from_millis(ACTIVITY_TICK_MS)
                    });
                    if must_push || heartbeat {
                        sink(&text, &details);
                        last_pushed = Some((signature, std::time::Instant::now()));
                        // The frame carried `drained_control`; a delivered
                        // frame owns them. A signature-throttled frame puts
                        // them back so the next emitted snapshot keeps them.
                    } else if !drained_control.is_empty()
                        && let Ok(mut state) = stdout_state.lock()
                    {
                        state
                            .pending_control_events
                            .splice(0..0, drained_control.iter().cloned());
                    }
                }
            },
            on_limit,
        );
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => line_reader.push(&buffer[..read]),
                Err(error) => {
                    *stdout_protocol_error
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) =
                        Some(format!("Failed to read subagent stdout: {error}"));
                    break;
                }
            }
        }
        line_reader.end();
        let exceeded = line_reader.exceeded();
        drop(line_reader);
        if exceeded {
            // The on_limit callback already recorded the protocol error and
            // started the kill ladder; this keeps the flag observable.
            tracing::debug!("child stdout line limit exceeded");
        }
    });

    // stderr reader: 128 KiB line-capped transcript + ring tail
    // (child-protocol.ts:7, 370-392).
    let stderr_raw = raw_tail.clone();
    let stderr_task = tokio::spawn(async move {
        let Some(mut stderr) = stderr else {
            return;
        };
        let mut buffer = vec![0u8; 16 * 1024];
        let mut line_bytes: Vec<u8> = Vec::new();
        let mut transcript_bytes = 0usize;
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    stderr_raw
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(&buffer[..read]);
                    if let Some(transcript) = &stderr_transcript_writer {
                        line_bytes.extend_from_slice(&buffer[..read]);
                        while let Some(pos) = line_bytes.iter().position(|b| *b == b'\n') {
                            let line: Vec<u8> = line_bytes.drain(..=pos).collect();
                            if transcript_bytes < MAX_CHILD_STDERR_BYTES {
                                let text =
                                    String::from_utf8_lossy(&line[..line.len().saturating_sub(1)])
                                        .to_string();
                                transcript
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .write_line(&format!("stderr: {text}"));
                                transcript_bytes += line.len();
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Wait for the process itself first — piped readers can outlive the child
    // when a grandchild inherits the descriptors. Post-exit stdio guard
    // (execution.ts:1075 idleMs 2s/hardMs 8s) approximated by the hard cap.
    // With a streaming sink the wait races the 1s activity tick
    // (execution.ts:1009-1019: the interval fires updateActivityState +
    // fireUpdate while onUpdate is attached. TE51 runs the ported guard's
    // idle/open-tool/active-long-running derivation on this tick; it also
    // runs for async status/control sinks, not only streaming frames.)
    //
    // Abort probe (extension-ABI abort-channel gap): on a user abort the
    // child gets an immediate SIGKILL — upstream user-level aborts surface
    // through `kill_on_drop`/direct kills, not a signal ladder. The wait
    // then settles through the normal exit path with `user_aborted` set so
    // the synthesized error names the abort instead of the signal.
    let mut user_aborted = false;
    let kill_child = |user_aborted: &mut bool| {
        if !*user_aborted {
            *user_aborted = true;
            tracing::info!(run = %input.run_id, "subagent run aborted by user; killing child");
            signal_pid(child_pid, Signal::Kill);
        }
    };
    // #55: the intercom detach gate — only a bridged sync single dispatch
    // scans for blocking asks while waiting (async children surface asks
    // through the fleet loop; test fakes and detached continuations have
    // no channel or host calls).
    let ask_ready = input.supervisor_channel.is_some() && input.intercom_detach.is_some();
    let pending_ask = |input: &ForegroundRunInput| {
        if !ask_ready {
            return None;
        }
        let channel = input.supervisor_channel.as_ref()?;
        crate::p1::supervisor::first_blocking_ask_in(channel)
    };
    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Detached(Value),
    }
    let needs_ticker = input.stream_sink.is_some()
        || input.step_status.is_some()
        || input.control.enabled
        || input.control_sink.is_some();
    let wait_outcome = if needs_ticker {
        let ticker_state = state.clone();
        let ticker_step_status = input.step_status.clone();
        let ticker_guard = guard.clone();
        let ticker_control_sink = input.control_sink.clone();
        let ticker_has_frame = input.stream_sink.is_some();
        let ticker_sink = input
            .stream_sink
            .clone()
            .unwrap_or_else(|| Arc::new(|_text: &str, _details: &Value| {}));
        let ticker_meta = ticker_meta.clone();
        let ticker_context = ticker_context.clone();
        let tick_ms = if input.stream_sink.is_some() {
            ACTIVITY_TICK_MS
        } else {
            ABORT_POLL_MS
        };
        let mut tick = tokio::time::interval(Duration::from_millis(tick_ms));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await; // intervals fire immediately; upstream waits 1s
        // (the initial frame itself already fired before the
        // stdout reader was spawned — see above.)
        let mut child_guard = child_handle.lock().await;
        loop {
            tokio::select! {
                status = child_guard.wait() => break WaitOutcome::Exited(status),
                _ = tick.tick() => {
                    if let Some(probe) = &input.abort_probe
                        && probe() {
                            kill_child(&mut user_aborted);
                        }
                    // #55 intercom coordination (upstream execution.ts
                    // :1054 arms detach on the contact_supervisor tool
                    // start; rpi detects the persisted ask on the activity
                    // tick — same 1s worst-case latency as the poller).
                    if let Some(ask) = pending_ask(input) {
                        break WaitOutcome::Detached(ask);
                    }
                    let now_ms = artifacts::now_millis();
                    // Build under the lock, push outside it (same discipline
                    // as the per-event path — no full-state clone).
                    let (frame, control_events, status_fields) = {
                        let mut state =
                            ticker_state.lock().unwrap_or_else(|e| e.into_inner());
                        let control_events = evaluate_control(&mut state, &ticker_guard, now_ms);
                        let status_fields = ticker_step_status.as_ref().map(|_| {
                            json!({
                                "currentTool": state.current_tool.clone(),
                                "currentToolArgs": state.current_tool_args.clone(),
                                "currentToolStartedAt": state.current_tool_started_at,
                                "currentPath": state.current_path.clone(),
                                "turnCount": state.turns,
                                "toolCount": state.tool_count,
                                "activityState": state.activity_state.map(|state| state.as_str()),
                                "lastActivityAt": state.last_activity_at,
                            })
                        });
                        // Drain under the same lock that builds the frame; the
                        // ticker always pushes it, so the events cannot be
                        // duplicated into a concurrent event-path frame.
                        let drained = if ticker_has_frame {
                            std::mem::take(&mut state.pending_control_events)
                        } else {
                            Vec::new()
                        };
                        let frame = ticker_has_frame.then(|| {
                            streaming::single_update_details_with_control(
                                &state,
                                &ticker_meta,
                                &ticker_context,
                                now_ms,
                                &drained,
                            )
                        });
                        (frame, control_events, status_fields)
                    };
                    for event in &control_events {
                        if let Some(sink) = &ticker_control_sink {
                            sink(event);
                        }
                    }
                    if let Some(fields) = &status_fields
                        && let Some(status) = &ticker_step_status
                    {
                        status(input.child_index, fields);
                    }
                    if let Some((text, details)) = frame {
                        ticker_sink(&text, &details);
                    }
                }
            }
        }
    } else {
        // No streaming sink → no ticker; poll the probe on a plain interval.
        let mut child_guard = child_handle.lock().await;
        loop {
            if let Some(probe) = &input.abort_probe
                && probe()
            {
                kill_child(&mut user_aborted);
            }
            if let Some(ask) = pending_ask(input) {
                break WaitOutcome::Detached(ask);
            }
            tokio::select! {
                status = child_guard.wait() => break WaitOutcome::Exited(status),
                _ = tokio::time::sleep(Duration::from_millis(ABORT_POLL_MS)) => {
                    continue;
                }
            }
        }
    };
    let exit_status = match wait_outcome {
        WaitOutcome::Exited(status) => {
            // The child has been reaped: stop the signal ladders before any
            // further await (the post-exit pipe drain can outlive the child
            // when a grandchild inherited the descriptors). The `child_exited`
            // flag closes the check-then-signal window for a task that is
            // already past its sleep.
            child_exited.store(true, Ordering::SeqCst);
            if let Some(timer) = &timeout_task {
                timer.clear();
            }
            drain_task.abort();
            status
        }
        WaitOutcome::Detached(ask) => {
            // #55 intercom coordination detach (upstream
            // INTERCOM_DETACH_REQUEST_EVENT → detachForeground("intercom
            // coordination"), execution.ts:614-660/750-770): free the
            // blocked dispatch, keep the child alive under a background
            // continuation, surface the ask to the parent session, and
            // return a detached receipt. The queued `sendMessage` lands as
            // the parent's next turn once this tool call returns.
            let detach_ctx = input.intercom_detach.clone().expect("ask gated on detach");
            send_supervisor_ask_message(&detach_ctx.calls, &ask);
            // V110-03 FR-E (R5.4.4): the detached child is registered in
            // ASYNC_RUNS so `status`/`stop`/`interrupt` can locate it. An
            // unknown parent session registers as `None` (the local
            // single-window default) rather than an empty id — an empty id
            // would fail every later ownership check against a real session
            // id and hide the run from `status`/`stop`.
            let detach_session = (!detach_ctx.session_id.trim().is_empty())
                .then_some(detach_ctx.session_id.as_str());
            let handle = crate::runner::background::register_detached_run(
                &input.run_id,
                detach_session,
                &input.agent_name,
            );
            // Capacity: a best-effort slot so `maxActiveAsyncRunsPerSession`
            // keeps counting the detached child — a full ledger must not
            // veto the recovery detach (warning only, run unregistered in
            // the ledger but visible in ASYNC_RUNS).
            let ledger_session = if detach_ctx.session_id.is_empty() {
                "no-session".to_string()
            } else {
                detach_ctx.session_id.clone()
            };
            let capacity = crate::runner::background::ActiveAsyncCapacity::open(&ledger_session);
            let limit = crate::config::load_config()
                .max_active_async_runs_per_session()
                .unwrap_or(u64::MAX);
            let slot = capacity.acquire(&input.run_id, limit).ok();
            if slot.is_none() {
                tracing::warn!(
                    run = %input.run_id,
                    "detached run skipped the active-async capacity slot (ledger full)"
                );
            }
            let mut continuation_input = input.clone();
            continuation_input.stream_sink = None;
            // Keep the detached run's status/activity projection live while
            // the continuation owns the child (upstream keeps the interval).
            let status_handle = handle.clone();
            continuation_input.step_status =
                Some(std::sync::Arc::new(move |index: u32, activity: &Value| {
                    crate::runner::background::project_step_activity(
                        &status_handle,
                        index,
                        activity,
                    );
                }));
            continuation_input.abort_probe = None;
            let notify = crate::runner::background::AsyncNotify {
                calls: Some(detach_ctx.calls),
                session_id: Some(detach_ctx.session_id.clone()),
            };
            let diagnostic_path = launch.tool_diagnostic_path.clone();
            let temp_dir = launch.temp_dir.clone();
            let continuation_start = start;
            let stdout_task = stdout_task;
            let stderr_task = stderr_task;
            tokio::spawn(async move {
                finish_detached_child(
                    continuation_input,
                    child_handle,
                    state,
                    raw_tail,
                    stdout_task,
                    stderr_task,
                    timeout_task,
                    drain_task,
                    timed_out,
                    stream_error,
                    artifact_paths,
                    diagnostic_path,
                    temp_dir,
                    child_id,
                    child_pid,
                    continuation_start,
                    handle,
                    notify,
                    slot,
                    ledger_session,
                )
                .await;
            });
            return ForegroundRunResult {
                detached: true,
                detach_reason: Some("intercom coordination".to_string()),
                exit_code: 0,
                error: None,
                final_output: format!(
                    "Detached for intercom coordination: the subagent asked for a supervisor decision (run {}). The run continues in the background; answer the supervisor request — the completion arrives as a session message.",
                    input.run_id
                ),
                duration_ms: start.elapsed().as_millis() as u64,
                ..Default::default()
            };
        }
    };
    let mut stdout_task = Some(stdout_task);
    let mut stderr_task = Some(stderr_task);
    let drained = tokio::time::timeout(Duration::from_millis(POST_EXIT_DRAIN_HARD_MS), async {
        if let Some(task) = stdout_task.take() {
            let _ = task.await;
        }
        if let Some(task) = stderr_task.take() {
            let _ = task.await;
        }
    })
    .await;
    if drained.is_err() {
        // Grandchild holding the pipes: force-close the readers.
        if let Some(task) = stdout_task.take() {
            task.abort();
        }
        if let Some(task) = stderr_task.take() {
            task.abort();
        }
    }
    if let Some(timer) = &timeout_task {
        timer.clear();
    }
    drain_task.abort();
    unregister_child(child_id);
    args::cleanup_temp_dir(&launch.temp_dir);

    let child_state = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let stream_error_text = stream_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    // Tool availability diagnostic the child wrote (execution.ts:1085-1121
    // `toolDiagnosticError` slot; ADR-0017).
    let tool_diagnostic_error =
        crate::diagnostic::read_child_tool_diagnostic_error(launch.tool_diagnostic_path.as_deref());
    let raw_tail_text = raw_tail.lock().unwrap_or_else(|e| e.into_inner()).text();

    let duration_ms = start.elapsed().as_millis() as u64;
    let mut result = synthesize_exit(
        input,
        child_state,
        exit_status,
        timed_out.load(Ordering::SeqCst),
        user_aborted,
        stream_error_text.as_deref(),
        tool_diagnostic_error.as_deref(),
        raw_tail_text,
        duration_ms,
    );
    if let Some(paths) = &artifact_paths {
        persist_artifacts(input, paths, &result, &input.task);
    }
    result.artifact_paths = artifact_paths;
    result
}

/// #55: surface one blocking ask to the parent session — the same
/// `sendMessage` + `triggerTurn: true` shape the fleet-loop delivery uses
/// (upstream `poll()` → `pi.sendMessage`, native-supervisor-channel.ts
/// :745-764). Fired at detach time, the message queues behind the current
/// (blocked) tool dispatch and triggers the parent's next turn as soon as
/// the detached receipt returns.
fn send_supervisor_ask_message(calls: &crate::AsyncHostCalls, ask: &Value) {
    let request_id = ask["id"].as_str().unwrap_or("?");
    let message = json!({
        "customType": "subagent_supervisor_request",
        "content": crate::p1::supervisor::request_visible_text(ask),
        "display": true,
        "details": {
            "id": request_id,
            "requestId": request_id,
            "reason": ask["reason"].clone(),
            "expectsReply": true,
            "runId": ask["runId"].clone(),
            "agent": ask["agent"].clone(),
            "childIndex": ask["childIndex"].clone(),
            "replyHint": crate::p1::supervisor::reply_hint(request_id),
        },
    });
    let response = crate::host_call_static(
        calls,
        "sendMessage",
        json!({ "message": message, "options": { "triggerTurn": true } }),
    );
    if response.get("error").is_some() {
        // Upstream: a sendMessage failure must not lose the ask — the
        // request file stays and `subagent_supervisor({action:"pending"})`
        // still lists it.
        tracing::warn!(
            request = request_id,
            "supervisor ask sendMessage rejected at detach"
        );
    }
}

/// #55: the detached-run continuation — the tail of `run_foreground` moved
/// onto a background task (upstream's detached attempt keeps driving in the
/// executor). Waits for the child (honoring the registered handle's stop
/// flag), drains the pipes, synthesizes and persists the result, finishes
/// the ASYNC_RUNS registration (completion `sendMessage`), and releases the
/// capacity slot.
#[allow(clippy::too_many_arguments)]
async fn finish_detached_child(
    input: ForegroundRunInput,
    child_handle: Arc<tokio::sync::Mutex<Child>>,
    state: Arc<Mutex<ChildRunState>>,
    raw_tail: Arc<Mutex<BoundedByteTail>>,
    stdout_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
    timeout_task: Option<crate::runner::pausable::PausableTimeout>,
    drain_task: tokio::task::JoinHandle<()>,
    timed_out: Arc<std::sync::atomic::AtomicBool>,
    stream_error: Arc<Mutex<Option<String>>>,
    artifact_paths: Option<ArtifactPaths>,
    diagnostic_path: Option<PathBuf>,
    temp_dir: PathBuf,
    child_id: u64,
    child_pid: u32,
    started: std::time::Instant,
    handle: Arc<crate::runner::background::AsyncRunHandle>,
    notify: crate::runner::background::AsyncNotify,
    slot: Option<PathBuf>,
    ledger_session: String,
) {
    // The detached continuation keeps evaluating the long-running guard on
    // the same cadence as a foreground child (upstream keeps the interval).
    let guard = GuardContext {
        control: input.control.clone(),
        run_id: input.run_id.clone(),
        agent: input.agent_name.clone(),
        index: input.child_index,
        thinking: input.thinking.clone(),
        tool_budget: input
            .tool_budget_env
            .as_deref()
            .and_then(crate::p1::tool_budget::budget_from_value),
        task_preview: (!input.task.is_empty()).then(|| input.task.clone()),
    };
    let detached_step_status = input.step_status.clone();
    let detached_control_sink = input.control_sink.clone();
    let eval_state = state.clone();
    // Cooperative stop through `subagent({action:"stop"})`: the registered
    // handle's control flag, drained on the abort-poll cadence (TERM →
    // grace → KILL, the shutdown ladder shape).
    let exit_status = {
        let mut child_guard = child_handle.lock().await;
        loop {
            if handle.control.stop_requested() {
                signal_pid(child_pid, Signal::Term);
                tokio::time::sleep(Duration::from_millis(SHUTDOWN_TERM_TO_KILL_MS)).await;
                signal_pid(child_pid, Signal::Kill);
            }
            tokio::select! {
                status = child_guard.wait() => break status,
                _ = tokio::time::sleep(Duration::from_millis(ABORT_POLL_MS)) => {
                    let now = artifacts::now_millis();
                    let (events, fields) = {
                        let mut state = eval_state.lock().unwrap_or_else(|e| e.into_inner());
                        let events = evaluate_control(&mut state, &guard, now);
                        let fields = detached_step_status.as_ref().map(|_| {
                            json!({
                                "currentTool": state.current_tool.clone(),
                                "currentToolArgs": state.current_tool_args.clone(),
                                "currentToolStartedAt": state.current_tool_started_at,
                                "currentPath": state.current_path.clone(),
                                "turnCount": state.turns,
                                "toolCount": state.tool_count,
                                "activityState": state.activity_state.map(|state| state.as_str()),
                                "lastActivityAt": state.last_activity_at,
                            })
                        });
                        (events, fields)
                    };
                    for event in &events {
                        if let Some(sink) = &detached_control_sink {
                            sink(event);
                        }
                    }
                    if let Some(fields) = &fields
                        && let Some(status) = &detached_step_status
                    {
                        status(input.child_index, fields);
                    }
                    continue;
                }
            }
        }
    };
    // Post-exit drain (same shape as the foreground tail).
    let mut stdout_task = Some(stdout_task);
    let mut stderr_task = Some(stderr_task);
    let drained = tokio::time::timeout(Duration::from_millis(POST_EXIT_DRAIN_HARD_MS), async {
        if let Some(task) = stdout_task.take() {
            let _ = task.await;
        }
        if let Some(task) = stderr_task.take() {
            let _ = task.await;
        }
    })
    .await;
    if drained.is_err() {
        if let Some(task) = stdout_task.take() {
            task.abort();
        }
        if let Some(task) = stderr_task.take() {
            task.abort();
        }
    }
    if let Some(timer) = &timeout_task {
        timer.clear();
    }
    drain_task.abort();
    unregister_child(child_id);
    args::cleanup_temp_dir(&temp_dir);

    let child_state = state.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let stream_error_text = stream_error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let tool_diagnostic_error =
        crate::diagnostic::read_child_tool_diagnostic_error(diagnostic_path.as_deref());
    let raw_tail_text = raw_tail.lock().unwrap_or_else(|e| e.into_inner()).text();
    let duration_ms = started.elapsed().as_millis() as u64;
    let mut result = synthesize_exit(
        &input,
        child_state,
        exit_status,
        timed_out.load(Ordering::SeqCst),
        false,
        stream_error_text.as_deref(),
        tool_diagnostic_error.as_deref(),
        raw_tail_text,
        duration_ms,
    );
    if let Some(paths) = &artifact_paths {
        persist_artifacts(&input, paths, &result, &input.task);
    }
    result.artifact_paths = artifact_paths;
    crate::runner::background::finish_detached_with_result(&handle, &result, &notify, &input.cwd)
        .await;
    if let Some(slot) = slot {
        crate::runner::background::ActiveAsyncCapacity::open(&ledger_session).release(&slot);
    }
}

/// V13-03 FR-A R1: event-path frame signature — the activity projection
/// fields (currentTool/currentToolArgs/currentToolStartedAt/currentPath/
/// turnCount/toolCount) plus the frame's content text. Deliberately
/// excludes any monotonic time-varying field (elapsed/duration), so
/// consecutive frames describing the same activity compare equal; the 1s
/// heartbeat (R3) and terminal frames (R4) push regardless.
/// `currentToolStartedAt` is tool identity — constant while the tool runs,
/// a real change when it switches.
fn frame_signature(fields: Option<&Value>, text: &str) -> String {
    let mut key = serde_json::Map::new();
    if let Some(fields) = fields {
        for name in [
            "currentTool",
            "currentToolArgs",
            "currentToolStartedAt",
            "currentPath",
            "turnCount",
            "toolCount",
        ] {
            if let Some(value) = fields.get(name) {
                key.insert(name.to_string(), value.clone());
            }
        }
    }
    key.insert("text".to_string(), json!(text));
    serde_json::to_string(&serde_json::Value::Object(key)).unwrap_or_default()
}

/// Persist artifacts for a finished run (`persistSingleResultMetadata` P0
/// subset + output/input writes).
fn persist_artifacts(
    input: &ForegroundRunInput,
    paths: &ArtifactPaths,
    result: &ForegroundRunResult,
    _task: &str,
) {
    let output_content = artifacts::format_output_artifact_content(
        &result.final_output,
        result.error.as_deref(),
        Some(&paths.transcript_path),
        Some(&paths.metadata_path),
    );
    let _ = artifacts::write_artifact(&paths.output_path, &output_content);
    let metadata = json!({
        "runId": input.run_id,
        "agent": input.agent_name,
        "task": PROMPT_REDACTED,
        "exitCode": result.exit_code,
        "processSignal": result.process_signal,
        "usage": result.usage,
        "model": result.model,
        "durationMs": result.duration_ms,
        "toolCount": result.tool_count,
        "error": result.error,
        "timestamp": artifacts::format_iso8601(artifacts::now_millis()),
    });
    // TE17 R7.1.7.1: foreground child metadata is an auxiliary artifact —
    // an exhausted write logs instead of dropping silently.
    if let Err(error) = artifacts::write_metadata(&paths.metadata_path, &metadata) {
        tracing::warn!(
            path = %paths.metadata_path.display(),
            error = %error,
            "foreground child metadata write failed after retrying"
        );
    }
}

/// Exit-code and error synthesis (execution.ts:1085-1121, 1204-1247,
/// 1449-1468 @ v0.66.0). Priority: timeout > stream/protocol error >
/// toolDiagnosticError > assistantError > unexplained signal > raw non-JSON
/// stdout, then the empty-terminal-response diagnosis when no error is
/// pending (R7.1.1.2). Error with a zero exit forces exit 1.
#[allow(clippy::too_many_arguments)]
fn synthesize_exit(
    input: &ForegroundRunInput,
    state: ChildRunState,
    exit_status: std::io::Result<std::process::ExitStatus>,
    timed_out: bool,
    user_aborted: bool,
    stream_error: Option<&str>,
    tool_diagnostic_error: Option<&str>,
    raw_stdout: String,
    duration_ms: u64,
) -> ForegroundRunResult {
    let status = exit_status.ok();
    #[cfg(unix)]
    let signal_of_status = status.and_then(|status| {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    });
    #[cfg(not(unix))]
    let signal_of_status: Option<i32> = None;
    synthesize_exit_from_parts(
        input,
        state,
        status.and_then(|status| status.code()),
        signal_of_status,
        timed_out,
        user_aborted,
        stream_error,
        tool_diagnostic_error,
        raw_stdout,
        duration_ms,
    )
}

/// Process-status-free core of [`synthesize_exit`]: `code`/`signal` replace
/// the platform `ExitStatus` so the terminal classification stays unit-testable
/// on every target.
/// The `error` of a child the user aborted (stop/interrupt); the lifecycle
/// phase of such a run is `aborted` (R110-S18).
pub(crate) const ABORTED_BY_USER_ERROR: &str = "Subagent run aborted by user.";

#[allow(clippy::too_many_arguments)]
fn synthesize_exit_from_parts(
    input: &ForegroundRunInput,
    state: ChildRunState,
    code: Option<i32>,
    signal_of_status: Option<i32>,
    timed_out: bool,
    user_aborted: bool,
    stream_error: Option<&str>,
    tool_diagnostic_error: Option<&str>,
    raw_stdout: String,
    duration_ms: u64,
) -> ForegroundRunResult {
    let final_output_raw = events::get_final_output(&state.messages);
    // execution.ts:1375-1383: a clean terminal (or `agent_settled`) followed
    // by a forced drain is exit 0 and carries no process signal — the drain
    // is the runner's cleanup, not the child's outcome. The empty-terminal
    // variant still fails through the empty-output gate below.
    let forced_drain_after_final_success = state.lifecycle.forced_drain_after_final_success;
    let forced_drain_after_empty_terminal = forced_drain_after_final_success
        && events::has_empty_terminal_assistant_response(&state.messages);

    // finalCode = (signal) ? (code ?? 1) : (code ?? 0), overridden by a
    // successful forced drain.
    let mut exit_code = match (code, signal_of_status) {
        (_, Some(_)) => code.unwrap_or(1),
        (Some(0), _) => 0,
        (Some(other), _) => other,
        (None, _) => 1,
    };
    if forced_drain_after_final_success && !forced_drain_after_empty_terminal {
        exit_code = 0;
    }
    // A forced drain is the runner's cleanup, never the child's cause of
    // death — including the empty-terminal variant, which must surface the
    // empty-output diagnostic rather than "terminated by signal SIGTERM".
    let process_signal = if forced_drain_after_final_success {
        None
    } else {
        signal_of_status.map(signal_name)
    };

    let mut error = if timed_out {
        Some(format!(
            "Subagent timed out after {}ms.",
            input.timeout_ms.unwrap_or_default()
        ))
    } else if user_aborted {
        // Named before the signal synthesis below: an abort-kill reads as
        // "aborted by user", not "terminated by signal SIGKILL".
        Some(ABORTED_BY_USER_ERROR.to_string())
    } else {
        None
    };
    if error.is_none()
        && let Some(stream_error) = stream_error
    {
        error = Some(stream_error.to_string());
    }
    if error.is_none()
        && let Some(tool_diagnostic) = tool_diagnostic_error
    {
        error = Some(tool_diagnostic.to_string());
    }
    if error.is_none()
        && let Some(assistant_error) = &state.assistant_error
    {
        error = Some(assistant_error.clone());
    }
    // Unexplained signal: a signal we did not order (timed_out covered above).
    if error.is_none() && process_signal.is_some() {
        error = Some(format!(
            "Subagent process terminated by signal {}.",
            process_signal.clone().unwrap_or_default()
        ));
    }
    // A forced drain's 143/signal code must not turn the child's own stdout
    // into the failure reason (the JSON event stream is not an error).
    if error.is_none()
        && exit_code != 0
        && !forced_drain_after_final_success
        && !raw_stdout.trim().is_empty()
    {
        error = Some(raw_stdout.trim().to_string());
    }

    let mut final_output = final_output_raw;
    // The explicit session file (fork/`sessionFile`/resume) known at launch.
    let resolved_session_file = input.session_file.clone();
    // #2653 (9bc8f2d1): text still streaming when the child timed out or its
    // session/prompt failed never reached a completed message. The partial
    // text is kept for those two causes only; stop, interrupt, abort, and
    // ordinary non-zero exits are unchanged.
    let child_prompt_failed = stream_error.is_some() || state.assistant_error.is_some();
    let partial_cause = if timed_out {
        Some("timeout")
    } else if child_prompt_failed && !user_aborted && process_signal.is_none() {
        Some("child error")
    } else {
        None
    };
    let mut output_partial = false;
    if let Some(cause) = partial_cause
        && let Some(streamed) = state.partial_output_text()
    {
        final_output = if cause == "timeout" {
            streamed
        } else {
            format!("Partial output before child error:\n{streamed}")
        };
        output_partial = true;
    }
    // R110-S05 (#3287, execution.ts:1644-1665 @ f8248a7d): a timed-out child
    // leaves a bounded recovery summary — the changed tracked files, or one
    // line saying they are unavailable (a cwd outside Git never reads git's
    // option reference) — between the timeout cause and any partial output.
    if timed_out {
        let timeout_note = format!(
            "Subagent timed out after {}ms.",
            input.timeout_ms.unwrap_or_default()
        );
        let evidence = match &input.mutation_snapshot {
            Some(snapshot) => crate::p1::mutation_evidence::collect_tracked_mutation_evidence(
                snapshot, &input.cwd,
            ),
            None => crate::p1::mutation_evidence::TrackedMutationEvidence::default(),
        };
        // TE-D57 completion (execution.ts:1648-1660): the transcript line
        // needs a transcript writer, the artifact lines an artifacts
        // directory, and the report status follows the requested report.
        let artifact_paths = foreground_artifact_paths(input);
        let summary = crate::p1::mutation_evidence::build_timeout_recovery_summary(
            crate::p1::mutation_evidence::TimeoutRecoveryInput {
                termination: "timed-out",
                evidence,
                required_output_missing: input.requested_report.as_ref().and_then(|report| {
                    report.required_output_missing(state.structured_output_called)
                }),
                current_tool: state.current_tool.clone(),
                current_tool_args: state
                    .current_tool_args
                    .as_ref()
                    .map(|args| args.to_string()),
                current_path: state.current_path.clone(),
                session_file: resolved_session_file
                    .as_ref()
                    .map(|file| file.to_string_lossy().to_string()),
                transcript_path: artifact_paths
                    .as_ref()
                    .filter(|_| input.include_transcript)
                    .map(|paths| paths.transcript_path.to_string_lossy().to_string()),
                output_artifact_path: artifact_paths
                    .as_ref()
                    .map(|paths| paths.output_path.to_string_lossy().to_string()),
                metadata_artifact_path: artifact_paths
                    .as_ref()
                    .map(|paths| paths.metadata_path.to_string_lossy().to_string()),
            },
        );
        final_output = crate::p1::mutation_evidence::format_timeout_output(
            &timeout_note,
            &summary,
            &final_output,
        );
    }

    // A forced drain is exit 0 only when no child error won; the
    // empty-terminal variant then flows into the empty-output gate and gets
    // the real diagnostic (upstream `finalCode = forcedDrainAfterFinalSuccess
    // && !forcedDrainAfterEmptyTerminal ? 0 : ...`).
    if forced_drain_after_final_success && error.is_none() {
        exit_code = 0;
    }
    // Empty terminal response (execution.ts:1449-1468 @ v0.66.0, R7.1.1.2
    // #1921): a clean exit with no final text, or a final assistant message
    // that carries no text, is an empty-output failure. Upstream gates this
    // block on `exitCode === 0 && !result.error`; `toolDiagnosticError` and
    // `assistantError` are already folded into `error` above (`closeError`,
    // execution.ts:1298), so an unrecovered provider error still wins.
    if exit_code == 0 && error.is_none() {
        let missing_output = final_output.trim().is_empty();
        let terminal_empty_after_useful_work =
            events::has_empty_terminal_assistant_response(&state.messages)
                && (state.tool_count > 0 || !final_output.trim().is_empty());
        if missing_output || terminal_empty_after_useful_work {
            exit_code = 1;
            error = Some(events::format_empty_terminal_assistant_response_error(
                &state.messages,
            ));
        }
    }
    // S17/S28: a structured child must finish with a validated
    // structured_output; the raw JSON is the answer.
    if state.structured_output_schema.is_some() && exit_code == 0 && error.is_none() {
        if state.structured_output_valid {
            if let Some(value) = &state.structured_output {
                final_output =
                    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
            }
        } else {
            exit_code = 1;
            error = Some(crate::structured_output::MISSING_OUTPUT_ERROR.to_string());
        }
    }
    // S39 (#3245): a terminal `length` stop is a failed run unless a
    // validated structured_output already supplied the answer. Earlier
    // errors keep precedence; the partial text stays in `final_output`.
    if exit_code == 0
        && error.is_none()
        && !state.structured_output_valid
        && events::get_terminal_assistant_stop_reason(&state.messages) == Some("length")
    {
        exit_code = 1;
        error = Some(TRUNCATED_RESPONSE_ERROR.to_string());
    }
    if error.is_some() && exit_code == 0 {
        exit_code = 1;
    }

    let output_artifact = input.artifacts_dir.as_ref().map(|dir| {
        artifacts::get_artifact_paths(dir, &input.run_id, &input.agent_name, Some(0))
            .output_path
            .to_string_lossy()
            .to_string()
    });
    let truncation = events::truncate_output(
        &final_output,
        DEFAULT_MAX_OUTPUT_BYTES,
        DEFAULT_MAX_OUTPUT_LINES,
        output_artifact.as_deref(),
    );
    let truncation_json = if truncation.truncated {
        Some(json!({
            "truncated": true,
            "originalBytes": truncation.original_bytes,
            "originalLines": truncation.original_lines,
        }))
    } else {
        None
    };

    ForegroundRunResult {
        exit_code,
        error,
        detached: false,
        detach_reason: None,
        final_output: truncation.text,
        usage: state.usage_json(),
        model: state.model,
        thinking: input.thinking.clone(),
        timed_out,
        process_signal,
        output_partial,
        acceptance_final: state.acceptance_final,
        tool_count: state.tool_count,
        turns: state.turns,
        // Upstream keeps the terminal `progress.activityState` on the result
        // (it is only cleared by interrupt/abort paths). `None` here threw
        // away a live `needs_attention`/`active_long_running` value.
        activity_state: state.activity_state,
        tool_budget: state.tool_budget.clone(),
        tool_budget_blocked: state.tool_budget_blocked,
        control_events: state.control_events.clone(),
        last_activity_at: state.last_activity_at,
        duration_ms,
        artifact_paths: None,
        session_file: resolved_session_file.clone().or_else(|| {
            // Fresh children get a host-assigned filename under the derived
            // per-run root; without this lookup a completed run had no
            // sessionFile to resume from. Explicit/shared roots are skipped
            // (the newest .jsonl there may belong to another run).
            if !input.session_dir_is_derived {
                return None;
            }
            super::foreground_history::newest_session_file(input.session_dir.as_deref()?)
        }),
        messages: state.messages,
        truncation: truncation_json,
    }
}

fn failed_result(
    input: &ForegroundRunInput,
    artifact_paths: Option<ArtifactPaths>,
    start: std::time::Instant,
    message: String,
) -> ForegroundRunResult {
    ForegroundRunResult {
        exit_code: 1,
        error: Some(message),
        detached: false,
        detach_reason: None,
        final_output: String::new(),
        usage: events::json_usage(0, 0, 0, 0, 0.0, 0),
        model: None,
        thinking: input.thinking.clone(),
        timed_out: false,
        process_signal: None,
        output_partial: false,
        acceptance_final: false,
        tool_count: 0,
        turns: 0,
        activity_state: None,
        tool_budget: None,
        tool_budget_blocked: false,
        control_events: Vec::new(),
        last_activity_at: None,
        duration_ms: start.elapsed().as_millis() as u64,
        artifact_paths,
        session_file: None,
        messages: Vec::new(),
        truncation: None,
    }
}

fn signal_name(signal: i32) -> String {
    match signal {
        2 => "SIGINT".to_string(),
        9 => "SIGKILL".to_string(),
        15 => "SIGTERM".to_string(),
        other => format!("signal {other}"),
    }
}

/// V13-03 FR-A: frame-signature tests — identical activity compares equal,
/// changed activity differs, monotonic time/duration fields never enter the
/// signature (regression guard: a signature field that changes on every
/// frame would defeat the throttler).
#[cfg(test)]
mod frame_signature_tests {
    use super::*;
    use serde_json::json;

    fn fields_of() -> Value {
        json!({
            "currentTool": "read",
            "currentToolArgs": "{\"path\":\"/tmp/a.rs\"}",
            "currentToolStartedAt": 1_700_000_000_000u64,
            "currentPath": "/tmp/a.rs",
            "turnCount": 3,
            "toolCount": 7,
        })
    }

    #[test]
    fn identical_activity_yields_equal_signature() {
        let a = frame_signature(Some(&fields_of()), "same output");
        let b = frame_signature(Some(&fields_of()), "same output");
        assert_eq!(a, b);
    }

    #[test]
    fn changed_tool_yields_different_signature() {
        let mut changed = fields_of();
        changed["currentTool"] = json!("bash");
        assert_ne!(
            frame_signature(Some(&fields_of()), "output"),
            frame_signature(Some(&changed), "output"),
            "a real activity change must produce a new signature"
        );
        assert_ne!(
            frame_signature(Some(&fields_of()), "output"),
            frame_signature(Some(&fields_of()), "changed output"),
            "frame content text is part of the signature"
        );
    }

    #[test]
    fn absent_fields_still_signature_stable() {
        let fields = json!({ "turnCount": 2, "toolCount": 4 });
        assert_eq!(
            frame_signature(Some(&fields), "x"),
            frame_signature(Some(&fields), "x")
        );
        assert_eq!(
            frame_signature(None, "x"),
            frame_signature(None, "x"),
            "no status fields yet (first events) still compares equal"
        );
    }
}

/// TE14 terminal classification (R7.1.1.1/.2): the recorded v0.66 event-stream
/// groups are replayed through the real parser + `synthesize_exit_from_parts`
/// and compared against `fixtures/subagents-v066/events/expected.json`.
#[cfg(test)]
mod terminal_classification_tests {
    use super::*;

    fn guard_config() -> crate::runner::control::ResolvedControlConfig {
        crate::runner::control::ResolvedControlConfig {
            needs_attention_after_ms: 100,
            needs_attention_after_ms_is_explicit: true,
            failed_tool_attempts_before_attention: 2,
            ..crate::runner::control::ResolvedControlConfig::default()
        }
    }

    fn guard() -> GuardContext {
        GuardContext {
            control: guard_config(),
            run_id: "run-control".to_string(),
            agent: "worker".to_string(),
            index: 0,
            thinking: None,
            tool_budget: None,
            task_preview: None,
        }
    }

    #[test]
    fn control_guard_emits_idle_and_mutating_failure_attention_once() {
        let mut state = crate::runner::events::ChildRunState {
            started_at_ms: Some(0),
            last_activity_at: Some(0),
            turns: 1,
            ..crate::runner::events::ChildRunState::default()
        };
        let events = evaluate_control(&mut state, &guard(), 150);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].event_type,
            crate::runner::control::ControlEventType::NeedsAttention
        );
        assert_eq!(events[0].reason.as_deref(), Some("idle"));
        assert_eq!(
            state.activity_state,
            Some(crate::runner::control::ActivityState::NeedsAttention)
        );
        // Same state: the dedupe key suppresses a second notice.
        assert!(evaluate_control(&mut state, &guard(), 160).is_empty());
        // Activity resumes.
        state.last_activity_at = Some(200);
        let events = evaluate_control(&mut state, &guard(), 210);
        assert!(events.is_empty());
        assert_eq!(state.activity_state, None);
        // Mutating failures escalate at the configured threshold. The display
        // slot has already been re-pointed at another overlapping call; the
        // event must still name the call that actually failed.
        state.current_tool = Some("read".to_string());
        state.current_path = Some("src/other.ts".to_string());
        state.current_tool_call_id = Some("read-1".to_string());
        state.current_tool_started_at = Some(10);
        let signal = crate::runner::events::ToolEndSignal {
            tool_call_id: "edit-1".to_string(),
            tool: "edit".to_string(),
            path: Some("src/a.ts".to_string()),
            mutates: true,
            is_error: true,
            error: "boom".to_string(),
            ts: 220,
            started_at: Some(0),
            ..crate::runner::events::ToolEndSignal::default()
        };
        assert!(process_tool_end(&mut state, &guard(), &signal).is_empty());
        let events = process_tool_end(&mut state, &guard(), &signal);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].reason.as_deref(), Some("tool_failures"));
        assert_eq!(events[0].current_tool.as_deref(), Some("edit"));
        assert_eq!(events[0].current_path.as_deref(), Some("src/a.ts"));
        assert_eq!(events[0].tool_call_id.as_deref(), Some("edit-1"));
        assert_eq!(events[0].current_tool_duration_ms, Some(220));
        assert!(
            events[0]
                .recent_failure_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("edit(src/a.ts)"))
        );
    }

    fn test_budget() -> crate::p1::tool_budget::ResolvedToolBudget {
        crate::p1::tool_budget::ResolvedToolBudget {
            hard: 2,
            soft: None,
            block: crate::p1::tool_budget::BlockList::All,
        }
    }

    #[test]
    fn budget_blocked_mutating_end_is_not_a_failure() {
        let budget = test_budget();
        let mut state = crate::runner::events::ChildRunState {
            tool_count: 3,
            ..crate::runner::events::ChildRunState::default()
        };
        let mut guard = guard();
        guard.tool_budget = Some(budget.clone());
        let signal = crate::runner::events::ToolEndSignal {
            tool: "edit".to_string(),
            mutates: true,
            is_error: true,
            error: crate::p1::tool_budget::tool_budget_blocked_message(&budget, "edit", 3),
            ts: 220,
            ..crate::runner::events::ToolEndSignal::default()
        };
        assert!(process_tool_end(&mut state, &guard, &signal).is_empty());
        assert_eq!(state.mutating_failures.consecutive_failures, 0);
        assert!(state.tool_budget_blocked);
        assert_eq!(
            state.tool_budget.expect("projection")["outcome"],
            "hard-blocked"
        );
    }

    #[test]
    fn an_error_that_merely_mentions_the_budget_still_counts_as_a_failure() {
        // The old loose substring check treated any error containing
        // "tool budget" as a block and reset the failure streak.
        let mut guard = guard();
        guard.tool_budget = Some(test_budget());
        let signal = crate::runner::events::ToolEndSignal {
            tool: "edit".to_string(),
            path: Some("budget.toml".to_string()),
            mutates: true,
            is_error: true,
            error: "could not read the tool budget file: EACCES".to_string(),
            ts: 1,
            ..crate::runner::events::ToolEndSignal::default()
        };
        let mut state = crate::runner::events::ChildRunState::default();
        assert!(process_tool_end(&mut state, &guard, &signal).is_empty());
        assert_eq!(state.mutating_failures.consecutive_failures, 1);
        assert!(!state.tool_budget_blocked);
    }

    #[test]
    fn terminal_drain_holds_while_a_steer_is_pending_or_recently_delivered() {
        let root = std::env::temp_dir().join(format!("rpi-sub-steer-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let inbox = root.join("control/steer-targets/0");
        let acks = root.join("control/steer-acks");
        std::fs::create_dir_all(&inbox).unwrap();
        std::fs::create_dir_all(&acks).unwrap();
        let now = crate::artifacts::now_millis();
        assert!(!steer_hold_active(&inbox, now));
        // Reserved bookkeeping files never hold the drain.
        std::fs::write(inbox.join("capability.json"), "{}").unwrap();
        std::fs::write(inbox.join("steer-inbox-closed.json"), "{}").unwrap();
        std::fs::write(inbox.join("notes.txt"), "x").unwrap();
        assert!(!steer_hold_active(&inbox, now));
        // A queued steer request holds it.
        std::fs::write(inbox.join("req-1.json"), "{}").unwrap();
        assert!(steer_hold_active(&inbox, now));
        std::fs::remove_file(inbox.join("req-1.json")).unwrap();
        // A just-delivered steer has not started its turn yet.
        std::fs::write(acks.join("req-1.json"), "{}").unwrap();
        assert!(steer_hold_active(&inbox, now));
        assert!(!steer_hold_active(
            &inbox,
            now + STEER_DRAIN_HOLD_MS + 1_000
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn control_events_carry_the_task_preview() {
        let mut guard = guard();
        guard.task_preview = Some("Fix the parser regression".to_string());
        let state = crate::runner::events::ChildRunState {
            started_at_ms: Some(0),
            last_activity_at: Some(0),
            turns: 1,
            ..crate::runner::events::ChildRunState::default()
        };
        let event = control_event_for(
            &state,
            &guard,
            150,
            crate::runner::control::ActivityState::NeedsAttention,
            "idle",
            None,
            None,
        );
        assert_eq!(
            event.task_preview.as_deref(),
            Some("Fix the parser regression")
        );
    }

    #[test]
    fn open_tool_attention_uses_the_oldest_pending_call_in_a_parallel_batch() {
        let mut state = crate::runner::events::ChildRunState {
            started_at_ms: Some(0),
            last_activity_at: Some(90),
            turns: 1,
            current_tool: Some("edit".to_string()),
            current_tool_call_id: Some("b".to_string()),
            current_tool_started_at: Some(50),
            current_path: Some("src/b.ts".to_string()),
            ..crate::runner::events::ChildRunState::default()
        };
        state.pending_tool_calls.insert(
            "a".to_string(),
            crate::runner::events::PendingToolCall {
                tool: "bash".to_string(),
                path: Some("run.log".to_string()),
                mutates: false,
                started_at: 0,
                args: String::new(),
                command: None,
                command_truncated: false,
                attention_emitted: false,
            },
        );
        state.pending_tool_calls.insert(
            "b".to_string(),
            crate::runner::events::PendingToolCall {
                tool: "edit".to_string(),
                path: Some("src/b.ts".to_string()),
                mutates: true,
                started_at: 50,
                args: String::new(),
                command: None,
                command_truncated: false,
                attention_emitted: false,
            },
        );
        let open_guard = GuardContext {
            control: crate::runner::control::ResolvedControlConfig {
                active_notice_after_ms: 100,
                ..guard_config()
            },
            ..guard()
        };
        let events = evaluate_control(&mut state, &open_guard, 120);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].reason.as_deref(), Some("tool_open_threshold"));
        assert_eq!(events[0].current_tool.as_deref(), Some("bash"));
        assert_eq!(events[0].tool_call_id.as_deref(), Some("a"));
        assert_eq!(events[0].current_path.as_deref(), Some("run.log"));

        // The first call was notified, but the second open call must still
        // get its own event once it crosses the threshold; the oldest call
        // must not starve it (the attention latch is still set here).
        let events = evaluate_control(&mut state, &open_guard, 170);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].reason.as_deref(), Some("tool_open_threshold"));
        assert_eq!(events[0].current_tool.as_deref(), Some("edit"));
        assert_eq!(events[0].tool_call_id.as_deref(), Some("b"));
        assert!(state.pending_tool_calls["b"].attention_emitted);
    }

    #[test]
    fn open_tool_attention_skips_exempt_calls_and_reaches_a_concurrent_tool() {
        // Upstream filters `!attentionEmitted && shouldEmitOpenToolAttention`
        // together (execution.ts:884-886): a blocking supervisor ask must not
        // shadow a concurrent non-exempt call.
        let mut state = crate::runner::events::ChildRunState {
            started_at_ms: Some(0),
            last_activity_at: Some(90),
            turns: 1,
            current_tool: Some("contact_supervisor".to_string()),
            current_tool_call_id: Some("sup".to_string()),
            current_tool_started_at: Some(0),
            ..crate::runner::events::ChildRunState::default()
        };
        state.pending_tool_calls.insert(
            "sup".to_string(),
            crate::runner::events::PendingToolCall {
                tool: "contact_supervisor".to_string(),
                started_at: 0,
                ..crate::runner::events::PendingToolCall::default()
            },
        );
        state.pending_tool_calls.insert(
            "cmd".to_string(),
            crate::runner::events::PendingToolCall {
                tool: "bash".to_string(),
                path: Some("build.log".to_string()),
                mutates: false,
                started_at: 50,
                args: String::new(),
                command: None,
                command_truncated: false,
                attention_emitted: false,
            },
        );
        let open_guard = GuardContext {
            control: crate::runner::control::ResolvedControlConfig {
                active_notice_after_ms: 100,
                ..guard_config()
            },
            ..guard()
        };
        let events = evaluate_control(&mut state, &open_guard, 1_250);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].reason.as_deref(), Some("tool_open_threshold"));
        assert_eq!(events[0].current_tool.as_deref(), Some("bash"));
        assert_eq!(events[0].tool_call_id.as_deref(), Some("cmd"));
        assert_eq!(events[0].current_path.as_deref(), Some("build.log"));
        assert_eq!(events[0].message, "worker has had tool 'bash' open for 1s");
        assert!(state.pending_tool_calls["cmd"].attention_emitted);
        assert!(!state.pending_tool_calls["sup"].attention_emitted);
    }

    fn test_input() -> ForegroundRunInput {
        ForegroundRunInput {
            intercom_detach: None,
            control: crate::runner::control::ResolvedControlConfig::default(),
            control_sink: None,
            mutation_tools: Vec::new(),
            agent_name: "scout".to_string(),
            agent_system_prompt: String::new(),
            agent_system_prompt_mode: "replace",
            agent_tools: None,
            agent_exclude_tools: Vec::new(),
            agent_extensions: None,
            agent_subagent_only_extensions: None,
            agent_allowed_agents: None,
            diff_baseline: None,
            tool_budget_env: None,
            mcp_direct_tools: Vec::new(),
            output_schema: None,
            project_trusted: None,
            agent_inherit_project_context: true,
            agent_inherit_global_context: true,
            agent_inherit_skills: false,
            launcher: None,
            launcher_argv: None,
            task: "replay".to_string(),
            task_delivery: None,
            cwd: std::env::temp_dir(),
            session_dir: None,
            session_dir_is_derived: false,
            session_file: None,
            mutation_snapshot: None,
            requested_report: None,
            model: None,
            thinking: None,
            run_id: "00000000".to_string(),
            timeout_ms: Some(30_000),
            child_index: 0,
            child_max_subagent_depth: 2,
            artifacts_dir: None,
            include_jsonl: false,
            include_transcript: false,
            parent_session_id: None,
            self_extension: None,
            fanout_authorized: false,
            resolved_skill_names: None,
            context_label: "fresh".to_string(),
            steer_inbox: None,
            thinking_ceiling: None,
            session_name: None,
            supervisor_channel: None,
            stream_sink: None,
            step_status: None,
            abort_probe: None,
        }
    }

    fn fixture_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/subagents-v066/events")
    }

    /// Replay one recorded stdout JSONL group through the real parser and the
    /// terminal classifier with a clean synthetic exit.
    fn replay_group(file: &str) -> ForegroundRunResult {
        let path = fixture_dir().join(file);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let mut state = events::ChildRunState::default();
        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            state.process_line(line, 0);
        }
        synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        )
    }

    #[test]
    fn recorded_event_stream_groups_match_upstream_expected() {
        let raw = std::fs::read_to_string(fixture_dir().join("expected.json"))
            .expect("expected.json readable");
        let expected: Value = serde_json::from_str(&raw).expect("expected.json parses");
        let groups = expected["groups"].as_array().expect("groups array");
        assert!(!groups.is_empty(), "fixture must cover the three groups");
        for group in groups {
            let file = group["file"].as_str().expect("group file");
            let want = &group["expected"];
            let result = replay_group(file);
            assert_eq!(
                result.exit_code,
                want["exitCode"].as_i64().expect("exitCode") as i32,
                "{file}: exit code"
            );
            assert_eq!(
                result.error,
                want["error"].as_str().map(str::to_string),
                "{file}: error text"
            );
            assert_eq!(
                result.final_output,
                want["finalOutput"].as_str().expect("finalOutput"),
                "{file}: final output"
            );
        }
    }

    #[test]
    fn length_stop_fails_and_keeps_partial_output() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"cut off"}],"stopReason":"length","usage":{"output":9}}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 1);
        assert_eq!(result.error.as_deref(), Some(TRUNCATED_RESPONSE_ERROR));
        assert_eq!(result.final_output, "cut off");
    }

    #[test]
    fn validated_structured_output_survives_length_stop() {
        let mut state = events::ChildRunState {
            structured_output_schema: Some(json!({"type": "object"})),
            structured_output: Some(json!({"ok": true})),
            structured_output_valid: true,
            ..Default::default()
        };
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"cut off"}],"stopReason":"length","usage":{"output":9}}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 0, "{:?}", result.error);
        assert!(result.final_output.contains("\"ok\""));
    }

    #[test]
    fn terminal_acceptance_report_closes_guidance() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"```acceptance-report\n{\"criteriaSatisfied\":true}\n```"}],"stopReason":"stop","usage":{"output":9}}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert!(result.acceptance_final);
    }

    #[test]
    fn terminal_empty_after_useful_work_is_empty_output() {
        // finalText is non-empty (earlier turn), but the final assistant
        // message is an empty terminal stop: upstream
        // `terminalEmptyAfterUsefulWork` still reports empty-output.
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"useful work"}],"stopReason":"stop","usage":{"output":3}}}"#,
            0,
        );
        state.process_line(r#"{"type":"tool_execution_start","toolName":"read"}"#, 1);
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"stop","usage":{"output":0}}}"#,
            2,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 1);
        assert_eq!(
            result.error.as_deref(),
            Some("Subagent produced no output (possible model cold-start or empty response).")
        );
    }

    #[test]
    fn forced_drain_after_an_empty_terminal_surfaces_the_empty_output_error() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"stop","usage":{"output":0}}}"#,
            0,
        );
        state.lifecycle.forced_drain_after_final_success = true;
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(143),
            None,
            false,
            false,
            None,
            None,
            r#"{"type":"agent_start"}"#.to_string(),
            0,
        );
        assert_eq!(result.exit_code, 1);
        assert_eq!(result.process_signal, None);
        assert_eq!(
            result.error.as_deref(),
            Some("Subagent produced no output (possible model cold-start or empty response).")
        );
        assert!(
            !result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("SIGTERM")
        );
    }

    #[test]
    fn forced_drain_after_a_terminal_reply_is_a_success() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop","usage":{"output":1}}}"#,
            0,
        );
        state.lifecycle.forced_drain_after_final_success = true;
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(143),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.process_signal, None);
        assert_eq!(result.error, None);
        assert_eq!(result.final_output, "done");
    }

    /// #2653 (9bc8f2d1): text still streaming when the run times out is
    /// returned, labeled, and marked `outputPartial`.
    #[test]
    fn timeout_returns_streamed_partial_text() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}"#,
            0,
        );
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"half a rep"}}"#,
            1,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            None,
            Some(9),
            true,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert!(result.output_partial);
        assert!(
            result
                .final_output
                .contains("Partial output before timeout:"),
            "{}",
            result.final_output
        );
        assert!(result.final_output.contains("half a rep"));
        assert!(result.final_output.starts_with("Subagent timed out after"));
    }

    /// TE-D57 completion (execution.ts:1644-1665): a timed-out child's
    /// recovery summary names its transcript and artifact files and states the
    /// requested report — `missing` until a structured-output child calls
    /// `structured_output`, `written` once it did.
    #[test]
    fn timeout_summary_names_artifacts_and_the_structured_report() {
        let scratch = crate::test_support::ScratchDir::new("te57-structured");
        let mut input = test_input();
        input.artifacts_dir = Some(scratch.to_path_buf());
        input.include_transcript = true;
        input.output_schema = Some(serde_json::json!({"type": "object"}));
        input.requested_report =
            Some(crate::p1::mutation_evidence::RequestedReport::StructuredOutput);
        let paths = foreground_artifact_paths(&input).expect("artifact paths");
        let result = synthesize_exit_from_parts(
            &input,
            events::ChildRunState::default(),
            None,
            Some(9),
            true,
            false,
            None,
            None,
            String::new(),
            0,
        );
        let output = result.final_output;
        assert!(
            output.contains("- requested report: missing"),
            "the tool was never called: {output}"
        );
        assert!(
            output.contains(&format!(
                "- transcript: {}",
                paths.transcript_path.display()
            )) && output.contains(&format!(
                "- output artifact: {}",
                paths.output_path.display()
            )) && output.contains(&format!(
                "- metadata artifact: {}",
                paths.metadata_path.display()
            )),
            "{output}"
        );
        // Upstream line order: report, transcript, output artifact,
        // metadata artifact, warning.
        let positions: Vec<usize> = [
            "- requested report: missing",
            "- transcript:",
            "- output artifact:",
            "- metadata artifact:",
            "Warning: Inspect",
        ]
        .iter()
        .map(|needle| output.find(needle).expect(needle))
        .collect();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{output}"
        );
        // A structured-output child that called the tool wrote its report.
        let mut state = events::ChildRunState {
            structured_output_schema: input.output_schema.clone(),
            ..Default::default()
        };
        state.process_line(
            r#"{"type":"tool_execution_start","toolCallId":"s1","toolName":"structured_output","args":{"value":{}}}"#,
            0,
        );
        assert!(state.structured_output_called);
        let result = synthesize_exit_from_parts(
            &input,
            state,
            None,
            Some(9),
            true,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert!(
            result.final_output.contains("- requested report: written"),
            "{}",
            result.final_output
        );
        // No transcript writer (include_transcript off): no transcript line,
        // the artifact lines stay (they only need the artifacts directory).
        input.include_transcript = false;
        let result = synthesize_exit_from_parts(
            &input,
            events::ChildRunState::default(),
            None,
            Some(9),
            true,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert!(
            !result.final_output.contains("- transcript:"),
            "{}",
            result.final_output
        );
        assert!(result.final_output.contains("- output artifact: "));
    }

    /// TE-D57 completion: a `file-only` run's report status follows its
    /// declared output file — untouched is `missing`, rewritten by the child
    /// is `written`; without an artifacts directory there are no artifact
    /// lines.
    #[test]
    fn timeout_summary_follows_the_file_only_output_file() {
        use crate::p1::mutation_evidence::{RequestedReport, capture_single_output_snapshot};
        let scratch = crate::test_support::ScratchDir::new("te57-file-only");
        let report = scratch.join("report.md");
        std::fs::write(&report, "earlier report").unwrap();
        let mut input = test_input();
        input.requested_report = Some(RequestedReport::OutputFile {
            path: report.clone(),
            before: Some(capture_single_output_snapshot(&report)),
        });
        let synthesize = |input: &ForegroundRunInput| {
            synthesize_exit_from_parts(
                input,
                events::ChildRunState::default(),
                None,
                Some(9),
                true,
                false,
                None,
                None,
                String::new(),
                0,
            )
            .final_output
        };
        let output = synthesize(&input);
        assert!(output.contains("- requested report: missing"), "{output}");
        assert!(
            !output.contains("- transcript:") && !output.contains("- artifact"),
            "{output}"
        );
        std::fs::write(&report, "the child's own, longer report").unwrap();
        let output = synthesize(&input);
        assert!(output.contains("- requested report: written"), "{output}");
        // No requested report (an inline run): no report line at all.
        input.requested_report = None;
        let output = synthesize(&input);
        assert!(!output.contains("- requested report"), "{output}");
    }

    /// #2653: a child session/prompt error returns the unfinished streamed
    /// text labeled `Partial output before child error:`.
    #[test]
    fn child_error_returns_streamed_partial_text() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"partial reasoning"}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(1),
            None,
            false,
            false,
            Some("provider blew up"),
            None,
            String::new(),
            0,
        );
        assert!(result.output_partial);
        assert_eq!(
            result.final_output,
            "Partial output before child error:\npartial reasoning"
        );
        assert_eq!(result.error.as_deref(), Some("provider blew up"));
    }

    /// #2653: a completed reply clears the partial text, so a later timeout
    /// reports the completed output rather than stale streamed text.
    #[test]
    fn completed_reply_leaves_no_partial_text() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"draft"}}"#,
            0,
        );
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"final"}],"stopReason":"stop"}}"#,
            1,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            None,
            Some(9),
            true,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert!(!result.output_partial);
        assert!(result.final_output.contains("final"));
    }

    /// #2653: stop, interrupt, abort, and ordinary non-zero exits are
    /// unchanged — no partial recovery on a user-ordered kill.
    #[test]
    fn user_aborted_run_does_not_return_partial_text() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"partial"}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            None,
            Some(9),
            false,
            true,
            None,
            None,
            String::new(),
            0,
        );
        assert!(!result.output_partial);
        assert!(result.final_output.is_empty());
    }

    #[test]
    fn unrecovered_assistant_error_still_wins_over_empty_output() {
        // Upstream folds assistantError into closeError before the empty-output
        // block (execution.ts:1298/1449): an error that was never recovered is
        // reported even when the terminal response is empty.
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"rate limit exceeded"}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            None,
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 1);
        assert_eq!(result.error.as_deref(), Some("rate limit exceeded"));
    }

    #[test]
    fn tool_diagnostic_wins_over_assistant_error_and_empty_output() {
        let mut state = events::ChildRunState::default();
        state.process_line(
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"provider down"}}"#,
            0,
        );
        let result = synthesize_exit_from_parts(
            &test_input(),
            state,
            Some(0),
            None,
            false,
            false,
            None,
            Some("Subagent missing required tool: edit"),
            String::new(),
            0,
        );
        assert_eq!(result.exit_code, 1);
        assert_eq!(
            result.error.as_deref(),
            Some("Subagent missing required tool: edit")
        );
    }
}

/// Shutdown-ladder timing regressions: a stop request with no live child must
/// not pay the SIGTERM→SIGKILL grace. This was the background-subagent exit
/// stall (every finished async run retained in `ASYNC_RUNS` cost 3s).
#[cfg(test)]
mod shutdown_ladder_tests {
    use super::*;

    /// Serializes the tests that touch the process-global live-child registry.
    static LIVE_CHILDREN_TEST_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn stop_with_no_live_child_returns_immediately() {
        let _guard = LIVE_CHILDREN_TEST_MUTEX
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let started = Instant::now();
        request_stop_for_run("shutdown-tests-no-such-run");
        request_stop_for_runs(&["shutdown-tests-no-such-run".to_string()]);
        request_stop_for_run_child("shutdown-tests-no-such-run", 0);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "empty stop ladder paid the grace: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_returns_when_the_termed_child_exits() {
        let _guard = LIVE_CHILDREN_TEST_MUTEX
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let child = Command::new("sh")
            .arg("-c")
            .arg("exec sleep 60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep child");
        let (id, _pid, handle) = register_child(child, "shutdown-tests-live", 0);
        // The production run task owns the child and reaps it; simulate that
        // so the pid probe observes the process leaving.
        tokio::spawn(async move {
            let mut guard = handle.lock().await;
            let _ = guard.wait().await;
        });
        let started = Instant::now();
        // Sync ladder: blocks the test thread, the reaper runs on a worker.
        request_stop_for_run("shutdown-tests-live");
        let elapsed = started.elapsed();
        unregister_child(id);
        assert!(
            elapsed < Duration::from_secs(2),
            "SIGTERM-ed child still waited the full grace: {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // process-global registry guard, same as the registry tests
    async fn kill_all_returns_when_the_termed_children_exit() {
        let _guard = LIVE_CHILDREN_TEST_MUTEX
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let first = Command::new("sh")
            .arg("-c")
            .arg("exec sleep 60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn first sleep child");
        let second = Command::new("sh")
            .arg("-c")
            .arg("exec sleep 60")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn second sleep child");
        let (first_id, _first_pid, _first_handle) = register_child(first, "shutdown-tests-all", 0);
        let (second_id, _second_pid, _second_handle) =
            register_child(second, "shutdown-tests-all", 1);
        let started = Instant::now();
        kill_all_children_for_shutdown().await;
        let elapsed = started.elapsed();
        unregister_child(first_id);
        unregister_child(second_id);
        assert!(
            elapsed < Duration::from_secs(2),
            "two SIGTERM-ed children waited the serial grace: {elapsed:?}"
        );
    }
}
