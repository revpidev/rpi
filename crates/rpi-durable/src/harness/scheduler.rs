//! Task scheduler of one Harness (port of
//! `packages/durable/src/harness/scheduler.ts` @ `fb0fe823`,
//! v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! [`TaskScheduler`] mirrors every committed non-terminal task (`pending`,
//! `running`, `waiting`, `completing`) in memory; the synchronous commit
//! listener updates that mirror in Writer publication order, so a decision
//! after its publication barrier reads exactly the committed state. Tasks and conversations form one ownership
//! tree; walks up it decide cascades, idle scopes, and whether a task's ordinary
//! owned work is live (which holds its outcome as `completing` and delays its
//! abort handler).
//!
//! Invariant: every task transition is decided and written by one callback
//! serialized on the Session line. That covers reservation, marks, runtime
//! commits, finalization, and the synchronous step before each phase, which
//! applies the precedence rules and writes a fault or a handover. Handlers and
//! joins run off the line; an invocation ends inside the step that decides its
//! end, so a runtime commit it queued either lands before that decision or is
//! rejected.
//!
//! Rust shape notes (registered V17-14 §7.3): `queueMicrotask` kicks become a
//! `dirty` flag plus a spawned drain task; `AbortController`/`AbortSignal`
//! becomes [`tokio_util::sync::CancellationToken`] with Chord composition;
//! `Promise.withResolvers` waiters become [`crate::harness::util::Waiters`];
//! `Map`/`Set` iteration order is a `BTreeMap`/`BTreeSet`. Upstream phases are an
//! object indexed by `checkpoint.phase`; the port dispatches inside
//! [`TaskDefinition::run_phase`](crate::harness::types::TaskDefinition::run_phase).
//! The context-retention timer is not reproduced: expiry is rechecked at every
//! settle-idle pass (no unref'd timer exists here; V17-14 §7.3 shape difference).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_ai::models::Models;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::chord::context::{Context, await_with_context, with_abort_signal};
use crate::chord::json::{JsonObject, JsonValue};
use crate::chord::telemetry::TelemetrySpan;
use crate::documents::DocToken;
use crate::harness::context::{ContextRange, advance_range, read_context_from};
use crate::harness::live::{LiveRun, LiveState, SchedulerOutcome, settle_scheduler_outcome};
use crate::harness::registry::{COMPACTION_TASK_NAME, GENERATION_TASK_NAME};
use crate::harness::submissions::Submissions;
use crate::harness::types::{
    Agent, AgentState, AnyTask, BlockedReason, DocumentReader, EnvFactory, EnvTarget, ExecutionEnv,
    Migration, ModelsSource, NextTaskState, RegistryReader, RegistrySnapshot, ReportFn,
    RunningTask, Scheduling, Settings, SettingsSource, SettledTask, TaskAbort, TaskCommitFn,
    TaskInspection, TaskInspectionState, TaskRuntime, TimerDisarm, Wake, WakeFn, read_state,
    write_state,
};
use crate::harness::util::{WaitFuture, Waiters, closed_error};
use crate::ids::{ConversationId, EntryId, SubmissionId, TaskId};
use crate::session::{
    CommitChange, CommitPublication, CommittedWatch, DocDraft, DocOwner, NowFn, SessionError,
    SessionImpl, SessionResult, Subscription, TaskCreate, TaskOwnership, Transaction,
    TransactionScope, commit_fn,
};
use crate::signals::{SignalState, SignalToken};
use crate::timers::Timers;
// The scheduler couples to the conversation host through `bound_conversation`,
// which composes the invocation-bound handle from the composition module.
use crate::harness::harness::bound_conversation;
use crate::harness::types::ConversationHandle;
use crate::types::{
    JoinPolicy, Storage, StorageWrite, SubmissionQuery, SubmissionRecord, SubmissionStatusFilter,
    TaskOutcome, TaskOutcomeError, TaskQuery, TaskRecord, TaskState, TaskStatus, WakeReason,
};

/// Page size of scheduler scans (upstream `SCAN_PAGE_SIZE`).
const SCAN_PAGE_SIZE: usize = 256;

/// Ownership-walk steps the scheduler took so far (walks up and down, relist
/// and nearest-live-above iterations): a test diagnostic bounding the cost of
/// a change deep in an ownership chain (V110-02 FR-F, durable `628d8ab52`).
#[doc(hidden)]
pub static OWNERSHIP_STEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reset the [`OWNERSHIP_STEPS`] diagnostic and its per-site breakdown.
#[doc(hidden)]
pub fn reset_ownership_steps() {
    OWNERSHIP_STEPS.store(0, Ordering::SeqCst);
    for site in &OWNERSHIP_STEP_SITES {
        site.store(0, Ordering::SeqCst);
    }
}

/// The ownership-walk steps taken since the last [`reset_ownership_steps`].
#[doc(hidden)]
pub fn ownership_steps() -> u64 {
    OWNERSHIP_STEPS.load(Ordering::SeqCst)
}

/// Ownership-walk steps per site (walk up, relist, nearest live above, known,
/// walk down, quiet, load chain), for the scaling test's breakdown.
static OWNERSHIP_STEP_SITES: [std::sync::atomic::AtomicU64; 8] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

#[doc(hidden)]
pub fn ownership_step_sites() -> [u64; 8] {
    [
        OWNERSHIP_STEP_SITES[0].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[1].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[2].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[3].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[4].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[5].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[6].load(Ordering::Relaxed),
        OWNERSHIP_STEP_SITES[7].load(Ordering::Relaxed),
    ]
}

fn count_site(site: usize) {
    OWNERSHIP_STEPS.fetch_add(1, Ordering::Relaxed);
    OWNERSHIP_STEP_SITES[site].fetch_add(1, Ordering::Relaxed);
}

/// What `blocked_reason()` reads of a task: the task graph keeps only this of
/// each record (upstream `BlockedSubject`).
#[derive(Debug, Clone)]
pub struct BlockedSubject {
    /// Task identity.
    pub id: TaskId,
    /// Registered task name.
    pub kind: String,
    /// Stored definition version.
    pub version: u64,
    /// Durable abort mark.
    pub abort_requested: bool,
    /// Mark reason when the abort was not requested by the host.
    pub abort_reason: Option<String>,
    /// Consecutive restarts without progress.
    pub restarts: Option<u32>,
    /// Committed lifecycle status.
    pub status: TaskStatus,
}

impl BlockedSubject {
    /// The part of one record the task graph keeps.
    pub fn of(record: &TaskRecord) -> Self {
        Self {
            id: record.id,
            kind: record.kind.clone(),
            version: record.version,
            abort_requested: record.abort_requested,
            abort_reason: record.abort_reason.clone(),
            restarts: record.restarts,
            status: record.status(),
        }
    }
}

/// Listener notified when a blocked reason may have changed without a commit.
pub type BlockedListener = Arc<dyn Fn() + Send + Sync>;
/// Message every scheduler-backed operation reports while no scheduler is
/// installed (V17-14 staging seam).
pub const UNAVAILABLE_MESSAGE: &str =
    "Task scheduling is unavailable: no SchedulerService is installed in this Harness";

fn unavailable<T>() -> SessionResult<T> {
    Err(SessionError::message(UNAVAILABLE_MESSAGE))
}

/// The error a runtime operation rejects with once an invocation ended
/// (upstream `endedError`).
fn ended_error(task_id: TaskId) -> SessionError {
    SessionError::message(format!("Task {task_id} invocation has ended"))
}

/// Cancellation and liveness handle bound to one task invocation
/// (upstream `InvocationBinding`, `scheduler.ts:109`).
#[derive(Clone)]
pub struct InvocationBinding {
    /// Cancelled when the invocation ends (per-invocation child token).
    pub signal: CancellationToken,
    /// Rejects once the invocation is no longer running.
    pub check: Arc<dyn Fn() -> SessionResult<()> + Send + Sync>,
}

/// The harness's view of the task scheduler (upstream `TaskScheduler`).
// FORM: upstream constructs a concrete `TaskScheduler`; the port injects this
// trait so the composition and the scheduler land independently.
#[async_trait]
pub trait SchedulerService: Send + Sync {
    /// Enable scheduling (idempotent); upstream `TaskScheduler.resume()`.
    fn resume(&self) -> SessionResult<()>;

    /// When the Session next needs a running process.
    fn wake(&self) -> Wake;

    /// Load live tasks and rewind surviving `running` tasks to `pending`
    /// (upstream `open()`); part of `Harness.open`.
    async fn open(&self, context: &Context) -> SessionResult<()>;

    /// Await every active invocation (upstream `join()`); part of `Harness.close`.
    async fn join(&self) -> SessionResult<()>;

    /// Record a new generation run and create its `pi.generation` task
    /// (upstream `startRun()` in `generation.ts:664`).
    async fn start_run(
        &self,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        live: &DocDraft,
        inputs: Vec<SubmissionId>,
        first: Option<EntryId>,
    ) -> SessionResult<()>;

    /// Create a manual compaction task and return its ID.
    async fn compact(
        &self,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        instructions: Option<String>,
    ) -> SessionResult<TaskId>;

    /// Commit the abort mark and join the run invocation (upstream `abort()`).
    async fn abort(&self, id: TaskId, context: &Context) -> SessionResult<TaskAbort>;

    /// Withdraw queued inputs and abort the reachable live tasks of one
    /// conversation (upstream `abortConversation()`).
    async fn abort_conversation(
        &self,
        conversation_id: ConversationId,
        background: bool,
        context: &Context,
    ) -> SessionResult<()>;

    /// Resolve with the terminal receipt of one task (upstream `waitForTask`).
    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>>;

    /// Resolve when an ownerless conversation (or every one) is idle
    /// (upstream `waitForIdle`).
    async fn wait_for_idle(
        &self,
        conversation_id: Option<ConversationId>,
        context: &Context,
    ) -> SessionResult<()>;

    /// The scheduling state and live tasks the scheduler would act on
    /// (upstream `#inspect`).
    async fn inspect(
        &self,
        snapshot: Arc<dyn RegistrySnapshot>,
    ) -> SessionResult<(Scheduling, Vec<TaskInspection>)>;

    /// Why a live task cannot run here, if it cannot: its definition (missing,
    /// too old, failed migration) or the restart limit. A running task, an
    /// abort-marked one, and one holding its outcome are never blocked.
    fn blocked_reason(&self, _subject: &BlockedSubject) -> Option<BlockedReason> {
        None
    }

    /// Call `listener` when blocked reasons may have changed without a commit: a
    /// registry change or a failed migration.
    fn subscribe_blocked(&self, _listener: BlockedListener) -> Subscription {
        Subscription::new(|| {})
    }

    /// Bind the owning submissions so an invocation-bound conversation handle
    /// can admit input. Default: no-op (the recording double needs none).
    fn install_submissions(&self, submissions: Arc<Submissions>) {
        let _ = submissions;
    }

    /// Provider session IDs the task runtimes of this Harness used (upstream
    /// `providerSessionIds`): the Harness releases their process-local
    /// provider resources when it closes, after its invocations ended. A
    /// close clears them.
    fn provider_session_ids(&self) -> Vec<String> {
        Vec::new()
    }

    /// Forget the provider session IDs after their resources were released.
    fn clear_provider_session_ids(&self) {}

    /// The incremental idle state against a full recompute (upstream
    /// `SCHEDULER_IDLE_STATE`, for tests of the idleness accounting): kept
    /// context ranges, ranges marked idle, ranges whose mark disagrees with
    /// `inactive()`, and the full-scope checks so far. `None` without a real
    /// scheduler.
    #[doc(hidden)]
    fn idle_state(&self) -> Option<IdleState> {
        None
    }

    /// Per kept context: its conversation, whether it is marked idle, and
    /// whether a full recompute says inactive (for tests).
    #[doc(hidden)]
    fn idle_marks(&self) -> Option<Vec<(ConversationId, bool, bool)>> {
        None
    }
}

/// Counters of the scheduler's incremental idleness accounting, for tests
/// (upstream `SCHEDULER_IDLE_STATE`).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleState {
    /// Kept context ranges.
    pub contexts: usize,
    /// Ranges marked idle (`idle_since` set).
    pub idle_contexts: usize,
    /// Ranges whose mark disagrees with a full recompute (`inactive()`).
    pub idle_mismatches: usize,
    /// Full-scope idle checks so far.
    pub full_idle_checks: u64,
}

/// Everything the real scheduler needs from its owning Harness
/// (upstream `TaskSchedulerOptions`).
pub struct SchedulerDeps {
    /// Owning Session kernel.
    pub session: Arc<SessionImpl>,
    /// Storage backend.
    pub storage: Arc<dyn Storage>,
    /// pi-ai model catalog.
    pub models: ModelsSource,
    /// Application-owned registry reader.
    pub registry: Arc<dyn RegistryReader>,
    /// Resolved harness settings.
    pub settings: SettingsSource,
    /// Environment factory.
    pub env: Option<EnvFactory>,
    /// Receives extension failures through the single report channel.
    pub report: ReportFn,
    /// Wall clock.
    pub now: NowFn,
    /// Host timers.
    pub set_timer: Option<crate::harness::types::SetTimer>,
    /// Host wake callback, replacing the timer for sleeping tasks.
    pub on_wake: Option<WakeFn>,
    /// Host-owned content-free telemetry.
    pub telemetry: Option<crate::chord::telemetry::TelemetryContext>,
    /// Context of scheduler commits and invocations, without caller cancellation.
    pub context: Context,
}

/// A scheduler factory receiving the owning Harness internals.
pub type SchedulerFactory = Arc<dyn Fn(SchedulerDeps) -> Arc<dyn SchedulerService> + Send + Sync>;

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

/// Whether one invocation runs task code or its abort handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvocationMode {
    /// Runs phase handlers.
    Run,
    /// Runs the abort handler.
    Abort,
}

/// One in-memory execution of a task (upstream `Invocation`).
struct Invocation {
    task_id: TaskId,
    kind: String,
    conversation_id: ConversationId,
    mode: InvocationMode,
    /// Adapter-owned parent carrier stored on the task record.
    trace: Option<crate::chord::telemetry::TelemetryCarrier>,
    /// Immutable creation-time links, attached to every phase span.
    links: Option<Vec<crate::chord::telemetry::TelemetryCarrier>>,
    /// Outcome staged by a terminal commit; cleared if that commit fails.
    terminal_outcome: Mutex<Option<TaskOutcome>>,
    /// Scheduler-decided fault, retained even if its commit fails (upstream `invocation.fault`).
    fault: Mutex<Option<TaskOutcome>>,
    controller: CancellationToken,
    /// Context passed to handlers; cancelled by `controller`.
    context: Context,
    /// Watches acquired through the runtime; stopped at invocation end.
    watches: Mutex<Vec<CommittedWatch>>,
    /// Timers armed through the runtime; disarmed at invocation end.
    timers: Mutex<Vec<(u64, TimerDisarm)>>,
    next_timer_id: AtomicU64,
    ended: AtomicBool,
    done_tx: tokio::sync::watch::Sender<bool>,
    notify: Notify,
}

impl Invocation {
    fn finish(&self) {
        let _ = self.done_tx.send(true);
        self.notify.notify_waiters();
    }
}

/// Wait until one invocation ends.
async fn wait_invocation(invocation: &Arc<Invocation>) {
    loop {
        if invocation.ended.load(Ordering::SeqCst) {
            return;
        }
        let notified = invocation.notify.notified();
        tokio::pin!(notified);
        // Register before checking: `notify_waiters` stores no permit.
        notified.as_mut().enable();
        if invocation.ended.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Clears the reconcile-in-progress marker even if the pass panics.
struct ReconcilingGuard<'a>(&'a AtomicBool);

impl Drop for ReconcilingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// One reservation returned by a scheduling pass (upstream `Reservation`).
#[derive(Clone)]
struct Reservation {
    invocation: Arc<Invocation>,
    task: AnyTask,
    snapshot: Arc<dyn RegistrySnapshot>,
    /// Registry publications seen when `snapshot` was taken (`#publications`).
    publication: u64,
}

/// The ownership fields of a task (upstream `TaskNode`).
#[derive(Debug, Clone)]
struct TaskNode {
    conversation_id: ConversationId,
    owner: Option<TaskId>,
    background: bool,
}

/// Where a walk up the ownership tree continues (upstream `Up`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Up {
    Task(TaskId),
    Conversation(ConversationId),
}

/// One step of a walk up (upstream `Step`).
enum Step {
    Task(TaskId, TaskNode),
    Conversation,
    Unknown,
}

/// A node of the ownership tree: a task or a conversation (upstream `Node`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Node {
    Task(TaskId),
    Conversation(ConversationId),
}

/// One node a walk down reaches: the task, its ownership fields, and its
/// live record when it is live.
#[derive(Clone)]
struct Reached {
    id: TaskId,
    node: TaskNode,
    live: Option<TaskRecord>,
}

/// Candidate records a commit staged (upstream `Overlay`).
struct Overlay {
    tasks: BTreeMap<TaskId, TaskRecord>,
    edges: BTreeMap<ConversationId, Option<TaskId>>,
}

/// Outcome of resolving a record against a registry snapshot (upstream `Resolution`).
enum Resolution {
    Ready {
        task: AnyTask,
        record: Box<TaskRecord>,
    },
    Blocked {
        reason: BlockedReason,
    },
}

/// Whether a definition can take a record and whether it needs migration
/// (upstream `Fit`).
enum Fit {
    Ready {
        task: AnyTask,
        migrates: bool,
    },
    Blocked {
        reason: BlockedReason,
        error: Option<String>,
    },
}

/// What a step decided (upstream `Decision`).
#[derive(Clone)]
enum Decision {
    Continue,
    End,
    Fault(String),
}

/// Outcome of the phase that just returned (upstream `PhaseResult`).
#[derive(Clone)]
struct PhaseResult {
    checkpoint: JsonValue,
    phase: String,
    failure: Option<String>,
}

/// The decision a step applies (upstream `#step` parameter).
#[derive(Clone)]
enum Decider {
    Run {
        previous: Option<PhaseResult>,
        task: AnyTask,
        snapshot: Arc<Mutex<Arc<dyn RegistrySnapshot>>>,
        /// Registry publications seen when `snapshot` was last taken.
        publication: Arc<AtomicU64>,
        reported: Arc<Mutex<Option<Option<AnyTask>>>>,
    },
    Abort {
        failure: Option<String>,
    },
}

/// One kept context range of a conversation (upstream `#contexts` entry).
#[derive(Clone)]
struct KeptContext {
    range: ContextRange,
    idle_since: Option<f64>,
    expires_at: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct IdleDeadline(f64, ConversationId);

impl Eq for IdleDeadline {}

impl Ord for IdleDeadline {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0
            .total_cmp(&other.0)
            .then_with(|| self.1.cmp(&other.1))
    }
}

impl PartialOrd for IdleDeadline {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Outcome of `abort` staged inside its commit (upstream inline return).
struct AbortCommit {
    result: TaskAbort,
    run: Option<Arc<Invocation>>,
}

/// Shared scheduler state. Methods take `self: &Arc<Self>` so they can spawn.
struct FaultedTask {
    record: TaskRecord,
    message: String,
    durable: bool,
    reserve_id: u64,
}

/// Unsubscribes a temporary commit listener and drops that reserve's pending
/// faults even if `reserve` is dropped before it can report them.
struct ListenerGuard {
    subscription: Option<Subscription>,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl ListenerGuard {
    fn new(subscription: Subscription, cleanup: impl FnOnce() + Send + 'static) -> Self {
        Self {
            subscription: Some(subscription),
            cleanup: Some(Box::new(cleanup)),
        }
    }

    fn unsubscribe(&mut self) {
        if let Some(subscription) = self.subscription.take() {
            subscription.unsubscribe();
        }
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

struct SchedulerInner {
    session: Arc<SessionImpl>,
    storage: Arc<dyn Storage>,
    models: ModelsSource,
    registry: Arc<dyn RegistryReader>,
    settings: SettingsSource,
    env: Option<EnvFactory>,
    report: ReportFn,
    now: NowFn,
    timers: Arc<Timers>,
    on_wake: Option<WakeFn>,
    telemetry: crate::chord::telemetry::TelemetryContext,
    context: Context,
    /// Earliest sleep timer, without `onWake` while scheduling runs.
    wake_timer: Mutex<Option<(f64, TimerDisarm)>>,
    /// Background timer for the earliest idle-context expiry.
    expiry_timer: Mutex<Option<(f64, TimerDisarm)>>,
    /// Last value given to `onWake`, so an unchanged one is not repeated.
    last_wake: Mutex<Option<Wake>>,
    submissions: std::sync::OnceLock<Arc<Submissions>>,
    live: Mutex<BTreeMap<TaskId, TaskRecord>>,
    contexts: Mutex<BTreeMap<ConversationId, KeptContext>>,
    idle_order: Mutex<BTreeSet<IdleDeadline>>,
    runnable: Mutex<BTreeSet<TaskId>>,
    finalize_checks: Mutex<BTreeSet<TaskId>>,
    sleeping: Mutex<BTreeSet<TaskId>>,
    /// Registry publications so far: a phase that took its snapshot at an
    /// older count ran under a replaced registry.
    publications: AtomicU64,
    /// Sleeping calls parked at a gate that the registry or open wakes before
    /// their time (`wake_gate`).
    gate_wakes: Mutex<BTreeSet<TaskId>>,
    waiters: Mutex<BTreeMap<TaskId, BTreeSet<TaskId>>>,
    unloaded: Mutex<BTreeSet<TaskId>>,
    /// The tree downward around live work: each node's child nodes that are
    /// live tasks or have nodes listed below them (upstream `#below`).
    below: Mutex<BTreeMap<Node, BTreeSet<Node>>>,
    /// Ownerless conversations with work below them (upstream `#roots`).
    roots: Mutex<BTreeSet<ConversationId>>,
    /// Ended tasks and conversations found unneeded, dropped by `sweep()` at
    /// the end of the commit's publication (upstream `#dropQueue`).
    drop_queue: Mutex<BTreeSet<Node>>,
    /// Live tasks with cancellation intent, the sources of abort cascades
    /// (spec §5.4) (upstream `#intent`).
    intent: Mutex<BTreeSet<TaskId>>,
    /// Provider session IDs used by each task runtime's Harness (upstream
    /// `providerSessionIds`), released by the Harness at close.
    provider_session_ids: Mutex<BTreeSet<String>>,
    full_idle_checks: AtomicU64,
    candidate_visits: AtomicU64,
    invocations: Mutex<BTreeMap<TaskId, Arc<Invocation>>>,
    faulted: Mutex<Vec<FaultedTask>>,
    next_fault_reserve: AtomicU64,
    task_waiters: Waiters<TaskId, SettledTask<JsonValue>>,
    idle_waiters: Waiters<Option<ConversationId>, ()>,
    /// Definition whose migration failed per task; retried only for another definition.
    failed_migrations: Mutex<BTreeMap<TaskId, (AnyTask, String)>>,
    /// Tasks loaded by this Harness that have not run their first phase yet.
    resumed: Mutex<BTreeSet<TaskId>>,
    /// A panicking registry snapshot was reported once.
    registry_snapshot_reported: AtomicBool,
    /// Task-graph listeners for blocked reasons that changed without a commit.
    blocked_listeners: Mutex<BTreeMap<u64, BlockedListener>>,
    /// Next blocked-listener id.
    next_blocked_listener: std::sync::atomic::AtomicU64,
    /// Owner task of each loaded conversation, `None` when ownerless.
    edges: Mutex<BTreeMap<ConversationId, Option<TaskId>>>,
    /// Ownership fields of terminal tasks that walks pass through.
    settled: Mutex<BTreeMap<TaskId, TaskNode>>,
    /// `failFast` waiters the next reconcile checks for a failed task in `on`.
    fail_fast_checks: Mutex<BTreeSet<TaskId>>,
    cascade_pending: AtomicBool,
    /// A chain load resolved what `quiet` treats as unknown for a live task
    /// (upstream `#unknownsChanged`): the next idle settlement checks every
    /// scope.
    unknowns_changed: AtomicBool,
    reconcile_scheduled: AtomicBool,
    /// A reconcile pass is running; work that must land before the host may idle.
    reconciling: AtomicBool,
    /// One `onWake` delivery is queued on the runtime.
    wake_scheduled: AtomicBool,
    unsubscribe_registry: Mutex<Option<Subscription>>,
    enabled: AtomicBool,
    closing: AtomicBool,
    /// Cancelled at the seal: cancels the cleanups an abort must not cancel
    /// (`close_signal`), unlike a run invocation's own signal.
    closed: CancellationToken,
    dirty: AtomicBool,
    draining: AtomicBool,
}

impl SchedulerInner {
    fn new(deps: SchedulerDeps) -> Self {
        Self {
            session: deps.session,
            storage: deps.storage,
            models: deps.models,
            registry: deps.registry,
            settings: deps.settings,
            env: deps.env,
            report: Arc::clone(&deps.report),
            now: deps.now,
            timers: Timers::new(deps.set_timer, Arc::clone(&deps.report)),
            on_wake: deps.on_wake,
            telemetry: deps
                .telemetry
                .unwrap_or_else(crate::chord::telemetry::TelemetryContext::none),
            context: deps.context,
            wake_timer: Mutex::new(None),
            expiry_timer: Mutex::new(None),
            last_wake: Mutex::new(None),
            submissions: std::sync::OnceLock::new(),
            live: Mutex::new(BTreeMap::new()),
            contexts: Mutex::new(BTreeMap::new()),
            idle_order: Mutex::new(BTreeSet::new()),
            runnable: Mutex::new(BTreeSet::new()),
            finalize_checks: Mutex::new(BTreeSet::new()),
            sleeping: Mutex::new(BTreeSet::new()),
            publications: AtomicU64::new(0),
            gate_wakes: Mutex::new(BTreeSet::new()),
            closed: CancellationToken::new(),
            waiters: Mutex::new(BTreeMap::new()),
            unloaded: Mutex::new(BTreeSet::new()),
            below: Mutex::new(BTreeMap::new()),
            roots: Mutex::new(BTreeSet::new()),
            drop_queue: Mutex::new(BTreeSet::new()),
            intent: Mutex::new(BTreeSet::new()),
            provider_session_ids: Mutex::new(BTreeSet::new()),
            full_idle_checks: AtomicU64::new(0),
            candidate_visits: AtomicU64::new(0),
            invocations: Mutex::new(BTreeMap::new()),
            faulted: Mutex::new(Vec::new()),
            next_fault_reserve: AtomicU64::new(1),
            task_waiters: Waiters::new(),
            idle_waiters: Waiters::new(),
            failed_migrations: Mutex::new(BTreeMap::new()),
            resumed: Mutex::new(BTreeSet::new()),
            registry_snapshot_reported: AtomicBool::new(false),
            blocked_listeners: Mutex::new(BTreeMap::new()),
            next_blocked_listener: std::sync::atomic::AtomicU64::new(1),
            edges: Mutex::new(BTreeMap::new()),
            settled: Mutex::new(BTreeMap::new()),
            fail_fast_checks: Mutex::new(BTreeSet::new()),
            cascade_pending: AtomicBool::new(false),
            unknowns_changed: AtomicBool::new(false),
            reconcile_scheduled: AtomicBool::new(false),
            reconciling: AtomicBool::new(false),
            wake_scheduled: AtomicBool::new(false),
            unsubscribe_registry: Mutex::new(None),
            enabled: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            draining: AtomicBool::new(false),
        }
    }

    async fn resolve_agent(
        self: &Arc<Self>,
        id: ConversationId,
        snapshot: Arc<dyn RegistrySnapshot>,
        context: &Context,
    ) -> SessionResult<Agent> {
        use crate::harness::agent::{AGENT_DOC, resolve_agent};
        let value = self
            .session
            .snapshot(&AGENT_DOC, DocOwner::Conversation(id), context)
            .await?;
        let state: Option<AgentState> = match value {
            Some(value) => Some(
                serde_json::from_value(JsonValue::Object(value))
                    .map_err(|error| SessionError::message(error.to_string()))?,
            ),
            None => None,
        };
        let report_context = context.clone();
        let this = Arc::clone(self);
        let report: ReportFn = Arc::new(move |report| {
            this.report_error(report.error, report.info, Some(&report_context));
        });
        Ok(resolve_agent(
            state.as_ref(),
            snapshot.as_ref(),
            &self.settings(),
            &report,
        ))
    }

    async fn build_env(
        self: &Arc<Self>,
        id: ConversationId,
        context: &Context,
    ) -> SessionResult<Option<Arc<dyn ExecutionEnv>>> {
        use crate::harness::agent::AGENT_DOC;
        let Some(build) = &self.env else {
            return Ok(None);
        };
        let cwd = self
            .session
            .snapshot(&AGENT_DOC, DocOwner::Conversation(id), context)
            .await?
            .and_then(|value| {
                value
                    .get("cwd")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
            });
        let read: Arc<dyn DocumentReader> = Arc::new(SchedulerDocumentReader {
            session: Arc::clone(&self.session),
        });
        Ok(build(
            EnvTarget {
                conversation_id: id,
                cwd,
                read,
            },
            context.clone(),
        )
        .await)
    }

    // ─── Lifecycle ──────────────────────────────────────────────────────────

    async fn open(self: &Arc<Self>, context: &Context) -> SessionResult<()> {
        let observer = Arc::clone(self);
        self.session
            .subscribe_internal_commits(Arc::new(move |publication, context| {
                observer.observe(publication, context);
            }));
        let sealer = Arc::clone(self);
        self.session
            .subscribe_close(Arc::new(move || sealer.seal()));
        let kicker = Arc::clone(self);
        let subscription = self.registry.subscribe(Arc::new(move || {
            kicker.publications.fetch_add(1, Ordering::SeqCst);
            let ids: Vec<TaskId> = kicker
                .live
                .lock()
                .map(|live| live.keys().copied().collect())
                .unwrap_or_default();
            if let Ok(mut runnable) = kicker.runnable.lock() {
                runnable.extend(ids);
            }
            kicker.notify_blocked();
            // Calls parked at a gate are asked again: the gates installed now
            // decide (spec suspendable §5.2).
            // Locks are taken in turn, never nested: `wake_snapshot()` takes
            // `runnable`, then `sleeping`, then `live`.
            let sleeping: Vec<TaskId> = kicker
                .sleeping
                .lock()
                .map(|sleeping| sleeping.iter().copied().collect())
                .unwrap_or_default();
            let records: Vec<TaskRecord> = sleeping
                .iter()
                .filter_map(|id| {
                    kicker
                        .live
                        .lock()
                        .ok()
                        .and_then(|live| live.get(id).cloned())
                })
                .collect();
            for record in records {
                kicker.wake_gate(&record);
            }
            kicker.kick();
        }));
        if let Ok(mut slot) = self.unsubscribe_registry.lock() {
            *slot = Some(subscription);
        }
        if self.session.is_read_only() {
            self.open_read_only_tasks(context).await?;
        } else {
            let this = Arc::clone(self);
            self.session
                .commit_with(
                    commit_fn(move |tx| {
                        let this = Arc::clone(&this);
                        Box::pin(async move { this.open_tasks(tx).await })
                    }),
                    context,
                    None,
                )
                .await?;
        }
        // Derive abort marks a crash left unapplied below cancelled owners, and
        // finalize held outcomes. Read-only sessions only load the committed mirror.
        if !self.session.is_read_only() {
            self.cascade_pending.store(true, Ordering::SeqCst);
            self.schedule_reconcile();
        }
        Ok(())
    }

    async fn open_read_only_tasks(self: &Arc<Self>, context: &Context) -> SessionResult<()> {
        for status in [
            TaskStatus::Pending,
            TaskStatus::Running,
            TaskStatus::Waiting,
            TaskStatus::Sleeping,
            TaskStatus::Completing,
        ] {
            let mut cursor = None;
            loop {
                let page = self
                    .storage
                    .scan_tasks(
                        TaskQuery {
                            status: Some(status),
                            ..TaskQuery::default()
                        },
                        SCAN_PAGE_SIZE,
                        cursor,
                        context,
                    )
                    .await?;
                for record in page.items {
                    if let Ok(mut live) = self.live.lock() {
                        live.insert(record.id, record);
                    }
                }
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
        }
        Ok(())
    }

    async fn open_tasks(self: &Arc<Self>, tx: &mut Transaction) -> SessionResult<()> {
        // Every table read before the first write.
        let mut scans: Vec<Vec<TaskRecord>> = Vec::new();
        let statuses = [
            TaskStatus::Pending,
            TaskStatus::Running,
            TaskStatus::Waiting,
            TaskStatus::Sleeping,
            TaskStatus::Completing,
        ];
        for status in statuses {
            let mut records = Vec::new();
            let mut cursor = None;
            loop {
                let page = tx
                    .scan_tasks(
                        TaskQuery {
                            status: Some(status),
                            ..TaskQuery::default()
                        },
                        SCAN_PAGE_SIZE,
                        cursor,
                    )
                    .await?;
                records.extend(page.items);
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            scans.push(records);
        }
        let mut abandoned: Vec<TaskRecord> = Vec::new();
        for records in scans {
            for record in records {
                let mut record = record;
                if !self.session.is_read_only()
                    && let Ok(mut resumed) = self.resumed.lock()
                {
                    resumed.insert(record.id);
                }
                // A task its creator awaited only in memory is abandoned after a
                // restart: it is marked below, after every record is loaded, so
                // that its owner can keep it (spec suspendable §2.5) and the
                // mark's fresh count is the one the record ends with (upstream
                // counts first and marks in the first reservation pass).
                let is_abandoned = !self.session.is_read_only()
                    && record.abandon_on_restart
                    && !record.abort_requested;
                if !self.session.is_read_only()
                    && let TaskState::Running { checkpoint, wake } = &record.state
                {
                    // A crash, eviction, or reset cut the phase off: count it and
                    // write the task back as pending, with the wake it woke with.
                    // A normal close writes the same state in `join` without
                    // counting.
                    record.restarts = Some(record.restarts.unwrap_or(0) + 1);
                    let mut pending = with_state(
                        &record,
                        TaskState::Pending {
                            checkpoint: checkpoint.clone(),
                            wake: wake.clone(),
                        },
                    );
                    pending.restarts = record.restarts;
                    tx.set_task(pending.clone())?;
                    record = pending;
                }
                if is_abandoned {
                    abandoned.push(record.clone());
                }
                if let Ok(mut live) = self.live.lock() {
                    live.insert(record.id, record.clone());
                }
                self.track_transition(None, &record);
                // The registry may differ from the one a call parked at its
                // gates under.
                self.wake_gate(&record);
                self.telemetry.record_metric(
                    "pi.durable.tasks.active",
                    1.0,
                    serde_json::json!({ "task": record.kind })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
                if let TaskState::Waiting {
                    policy: JoinPolicy::FailFast,
                    ..
                } = &record.state
                    && let Ok(mut set) = self.fail_fast_checks.lock()
                {
                    set.insert(record.id);
                }
            }
        }
        // Mark it `restart` so its abort handler runs instead of a phase, and
        // let the cascade reach its owned work. The mark starts the restart
        // count over: it now counts cut-offs of the handler. The
        // `abandonOnRestart` children of an owner that keeps them survive
        // (spec suspendable §2.5): a tool call that was not cut off while
        // running, parked or not started yet.
        for record in abandoned {
            let kept = record.owner.is_some_and(|owner| {
                self.live
                    .lock()
                    .ok()
                    .and_then(|live| live.get(&owner).cloned())
                    .is_some_and(|owner| crate::harness::tool::keeps_children(&owner))
            });
            if kept {
                continue;
            }
            let marked = with_abort_mark(&record, Some("restart"));
            tx.set_task(marked.clone())?;
            if let Ok(mut live) = self.live.lock() {
                live.insert(marked.id, marked);
            }
            self.cascade_pending.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// The Session's failure cause, when it failed.
    fn failure(&self) -> Option<String> {
        self.session.failure()
    }

    /// The resolved restart limit.
    fn settings(&self) -> Settings {
        crate::harness::agent::resolve_settings(self.settings.current().as_ref())
    }

    fn restart_limit(&self) -> crate::harness::types::RestartLimit {
        self.settings().restart_limit
    }

    fn limits_restarts(kind: &str) -> bool {
        matches!(kind, "pi.generation" | "pi.tool" | "pi.compaction")
    }

    /// Why a live task cannot run here, if it cannot (upstream `blockedReason`).
    fn blocked_reason(&self, record: &BlockedSubject) -> Option<BlockedReason> {
        match record.status {
            TaskStatus::Running | TaskStatus::Completing | TaskStatus::Terminal => return None,
            _ => {}
        }
        // An abort request runs its handler or orphans the task; a `restart`
        // mark waits for the definition, blocked.
        if record.abort_requested && record.abort_reason.is_none() {
            return None;
        }
        let snapshot = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.registry.snapshot()
        })) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                if !self.registry_snapshot_reported.swap(true, Ordering::SeqCst) {
                    self.report_error(
                        "The task registry snapshot failed".to_string(),
                        crate::harness::types::ReportInfo::new(
                            crate::harness::types::ReportKind::HostError,
                        )
                        .with_callback("registry"),
                        None,
                    );
                }
                return None;
            }
        };
        let task = snapshot.task(&record.kind);
        match self.fit_subject(record.id, record.version, task.clone()) {
            Fit::Blocked { reason, .. } => Some(reason),
            Fit::Ready { migrates, .. } => {
                if migrates && task.is_some_and(|task| !task.has_migration()) {
                    Some(BlockedReason::MigrationFailed)
                } else {
                    None
                }
            }
        }
    }

    /// Call every task-graph listener; one that panics does not stop the others.
    fn notify_blocked(&self) {
        let listeners: Vec<BlockedListener> = self
            .blocked_listeners
            .lock()
            .map(|listeners| listeners.values().cloned().collect())
            .unwrap_or_default();
        for listener in listeners {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener()))
            {
                let message = crate::session::session::panic_message(payload);
                self.report_error(
                    format!("A blocked listener failed: {message}"),
                    crate::harness::types::ReportInfo::new(
                        crate::harness::types::ReportKind::ListenerError,
                    ),
                    None,
                );
            }
        }
    }

    fn report_fixed_with(
        &self,
        info: crate::harness::types::ReportInfo,
        context: Option<&Context>,
    ) {
        self.report_error(format!("{:?}", info.kind), info, context);
    }

    fn report_error(
        &self,
        message: String,
        info: crate::harness::types::ReportInfo,
        context: Option<&Context>,
    ) {
        emit_report_telemetry(&self.telemetry, &info, context);
        let report = crate::harness::types::Report::new(info, message);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.report)(report)));
    }

    fn resume(self: &Arc<Self>) -> SessionResult<()> {
        if self.session.is_read_only() {
            return Err(SessionError::ReadOnlySession);
        }
        self.enabled.store(true, Ordering::SeqCst);
        self.schedule_wake();
        self.kick();
        Ok(())
    }

    /// When this Session next needs a running process.
    fn wake_snapshot(self: &Arc<Self>) -> Wake {
        if self.session.is_read_only() {
            return Wake {
                active: false,
                at: None,
            };
        }
        let now = (self.now)();
        // A reconcile pass with work to do is work as well: it finalizes held
        // outcomes and marks cascades. Counting the scheduled/running pass
        // keeps a host from hibernating between the commit that created that
        // work and the pass that lands it.
        let mut active = self
            .invocations
            .lock()
            .map(|map| !map.is_empty())
            .unwrap_or(false)
            || self.reconcile_scheduled.load(Ordering::SeqCst)
            || self.reconciling.load(Ordering::SeqCst)
            || self.cascade_pending.load(Ordering::SeqCst)
            || self
                .finalize_checks
                .lock()
                .map(|checks| !checks.is_empty())
                .unwrap_or(false)
            || self
                .fail_fast_checks
                .lock()
                .map(|checks| !checks.is_empty())
                .unwrap_or(false);
        let mut at: Option<f64> = None;
        let mut snapshot: Option<Arc<dyn RegistrySnapshot>> = None;
        let mut snapshot_failed = false;
        let mut ids: BTreeSet<TaskId> = self
            .runnable
            .lock()
            .map(|runnable| runnable.iter().copied().collect())
            .unwrap_or_default();
        if let Ok(sleeping) = self.sleeping.lock() {
            ids.extend(sleeping.iter().copied());
        }
        let records: Vec<TaskRecord> = ids
            .into_iter()
            .filter_map(|id| {
                self.live
                    .lock()
                    .ok()
                    .and_then(|live| live.get(&id).cloned())
            })
            .collect();
        for record in records {
            if matches!(record.state, TaskState::Completing { .. }) {
                continue;
            }
            if !record.abort_requested
                && matches!(record.state, TaskState::Waiting { .. })
                && !self.waiting_on(&record).is_empty()
            {
                continue;
            }
            if self.asleep(&record, now) {
                // A sleep without `until` waits only for signals, which a
                // delivery's commit wakes.
                if let TaskState::Sleeping {
                    until: Some(until), ..
                } = &record.state
                {
                    at = Some(at.map_or(*until, |current| current.min(*until)));
                }
                continue;
            }
            if active {
                continue;
            }
            if record.abort_requested && !self.waiting_on(&record).is_empty() {
                continue;
            }
            if !record.abort_requested || record.abort_reason.is_some() {
                if snapshot.is_none() && !snapshot_failed {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        self.registry.snapshot()
                    })) {
                        Ok(value) => snapshot = Some(value),
                        Err(_) => {
                            snapshot_failed = true;
                            if !self.registry_snapshot_reported.swap(true, Ordering::SeqCst) {
                                self.report_error(
                                    "The task registry snapshot failed".to_string(),
                                    crate::harness::types::ReportInfo::new(
                                        crate::harness::types::ReportKind::HostError,
                                    )
                                    .with_callback("registry"),
                                    None,
                                );
                            }
                        }
                    }
                }
                // A failed snapshot says nothing about this task; keep the
                // host awake (upstream also treats it as runnable).
                if let Some(snapshot) = &snapshot
                    && matches!(
                        self.fit(&record, snapshot.task(&record.kind)),
                        Fit::Blocked { .. }
                    )
                {
                    continue;
                }
            }
            active = true;
        }
        Wake { active, at }
    }

    /// Deliver the current wake value to the host, or arm the earliest sleep.
    fn schedule_wake(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        if let Some(on_wake) = self.on_wake.clone() {
            // Like upstream's microtask: never call the host synchronously from
            // a commit listener, where a host callback that reads or commits
            // would deadlock on the Session line.
            if self.wake_scheduled.swap(true, Ordering::SeqCst) {
                return;
            }
            let this = Arc::clone(self);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    this.wake_scheduled.store(false, Ordering::SeqCst);
                    this.deliver_wake(&on_wake);
                });
            } else {
                self.wake_scheduled.store(false, Ordering::SeqCst);
                self.deliver_wake(&on_wake);
            }
            return;
        }
        let wake = self.wake_snapshot();
        self.arm_wake_timer(if self.enabled.load(Ordering::SeqCst) {
            wake.at
        } else {
            None
        });
    }

    /// Hand one wake value to `onWake`, deduplicating an unchanged one.
    fn deliver_wake(self: &Arc<Self>, on_wake: &WakeFn) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let wake = self.wake_snapshot();
        let same = self
            .last_wake
            .lock()
            .map(|last| {
                last.map(|last| last.active == wake.active && last.at == wake.at)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if same {
            return;
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_wake(wake))).is_ok() {
            if let Ok(mut last) = self.last_wake.lock() {
                *last = Some(wake);
            }
        } else {
            self.report_error(
                "HarnessOptions.onWake threw".to_string(),
                crate::harness::types::ReportInfo::new(
                    crate::harness::types::ReportKind::HostError,
                )
                .with_callback("onWake"),
                None,
            );
        }
    }

    fn arm_wake_timer(self: &Arc<Self>, at: Option<f64>) {
        let mut slot = match self.wake_timer.lock() {
            Ok(slot) => slot,
            Err(_) => return,
        };
        if slot
            .as_ref()
            .map(|(current, _)| Some(*current) == at)
            .unwrap_or(at.is_none())
        {
            return;
        }
        if let Some((_, disarm)) = slot.take() {
            disarm();
        }
        let Some(at) = at else {
            return;
        };
        let this = Arc::clone(self);
        let callback = Arc::new(move || {
            if let Ok(mut slot) = this.wake_timer.lock() {
                slot.take();
            }
            // Recheck the clock in the scheduling pass: an early wake arms again.
            this.schedule_wake();
            this.kick();
        });
        let delay = (at - (self.now)()).max(0.0);
        let disarm = self.timers.foreground(callback, delay);
        *slot = Some((at, disarm));
    }

    async fn join(self: &Arc<Self>) -> SessionResult<()> {
        // A close is not a crash: mark the scheduler closing before cancelling
        // invocations, so a phase ended by the close is `aborted`, not faulted.
        self.closing.store(true, Ordering::SeqCst);
        self.disarm_timers();
        let invocations: Vec<Arc<Invocation>> = self
            .invocations
            .lock()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        for invocation in &invocations {
            invocation.controller.cancel();
            wait_invocation(invocation).await;
        }
        if invocations.is_empty() {
            return Ok(());
        }
        // A close is not a crash: write what the stopped invocations ran back as
        // pending without counting a restart.
        let ids: Vec<TaskId> = invocations
            .iter()
            .map(|invocation| invocation.task_id)
            .collect();
        let this = Arc::clone(self);
        let result = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    let ids = ids.clone();
                    Box::pin(async move {
                        this.session.wait_for_all_writers().await?;
                        for id in ids {
                            let record = this
                                .live
                                .lock()
                                .ok()
                                .and_then(|live| live.get(&id).cloned());
                            if let Some(record) = record
                                && let TaskState::Running { .. } = &record.state
                            {
                                // A close does not count a restart, but it keeps
                                // the count a crash already accumulated, and the
                                // wake the task woke with.
                                let next =
                                    with_state(&record, pending_again(&record, &record.state));
                                tx.set_task(next)?;
                            }
                        }
                        Ok(())
                    })
                }),
                &self.context,
                None,
            )
            .await;
        result?;
        Ok(())
    }

    async fn abort(
        self: &Arc<Self>,
        id: TaskId,
        context: &Context,
        keep_restart: bool,
    ) -> SessionResult<TaskAbort> {
        let this = Arc::clone(self);
        let outcome = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    Box::pin(async move { this.abort_in(tx, id, keep_restart).await })
                }),
                context,
                None,
            )
            .await?;
        if let Some(run) = &outcome.run {
            // The commit listener signalled the run; join it, unless the Session
            // fails first: a run that ignores its signal must not outlive it
            // (upstream races the join against the Session failure).
            let invocation = Arc::clone(run);
            let joined = await_with_context(wait_invocation(&invocation), context);
            tokio::select! {
                result = joined => {
                    if result.is_err() {
                        return Err(SessionError::Aborted);
                    }
                }
                _ = self.session.closed() => {}
            }
        }
        Ok(outcome.result)
    }

    async fn abort_in(
        self: &Arc<Self>,
        tx: &mut Transaction,
        id: TaskId,
        keep_restart: bool,
    ) -> SessionResult<AbortCommit> {
        self.session.wait_for_all_writers().await?;
        let Some(current) = tx.task(id).await? else {
            return Err(SessionError::message(format!("Task {id} does not exist")));
        };
        if matches!(current.state, TaskState::Terminal { .. }) {
            return Ok(AbortCommit {
                result: TaskAbort::Terminal,
                run: None,
            });
        }
        let invocation = self
            .invocations
            .lock()
            .ok()
            .and_then(|map| map.get(&id).cloned());
        // An owner's own cleanup keeps a restart mark: the task waits for its
        // definition and is not orphaned (upstream `keepRestart`).
        if keep_restart && current.abort_reason.as_deref() == Some("restart") {
            return Ok(AbortCommit {
                result: TaskAbort::Marked,
                run: None,
            });
        }
        if invocation.is_none() && !matches!(current.state, TaskState::Completing { .. }) {
            self.load_scopes(false).await?;
            if !self.has_owned_live(id, None, None) {
                let snapshot = self.registry.snapshot();
                if let Resolution::Blocked { reason, .. } = self.resolve(&current, &snapshot) {
                    self.terminate(
                        tx,
                        &current,
                        TaskOutcome::Orphaned {
                            reason: blocked_reason_str(reason).to_string(),
                        },
                    )
                    .await?;
                    return Ok(AbortCommit {
                        result: TaskAbort::Marked,
                        run: None,
                    });
                }
            }
        }
        // A request replaces a restart mark; a plain request already written is
        // left alone, and so is a terminal or completing task's own cleanup.
        if !current.abort_requested || current.abort_reason.is_some() {
            tx.set_task(with_abort_mark(&current, None))?;
        }
        let run = invocation.filter(|invocation| invocation.mode == InvocationMode::Run);
        Ok(AbortCommit {
            result: TaskAbort::Marked,
            run,
        })
    }

    async fn wait_for_task(
        self: &Arc<Self>,
        id: TaskId,
        context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>> {
        let this = Arc::clone(self);
        let read_context = context.clone();
        let found: SessionResult<WaitFuture<SettledTask<JsonValue>>> = self
            .session
            .read_on_line(move || {
                let this = Arc::clone(&this);
                let read_context = read_context.clone();
                Box::pin(async move {
                    if let Some(cause) = this.failure() {
                        return Err(SessionError::Failed { cause });
                    }
                    if this.closing.load(Ordering::SeqCst) {
                        return Err(SessionError::Closed);
                    }
                    if this
                        .live
                        .lock()
                        .map(|live| live.contains_key(&id))
                        .unwrap_or(false)
                    {
                        return Ok(this.task_waiters.add(id, &read_context));
                    }
                    let record = this.storage.task(id, &read_context).await?;
                    match record {
                        None => Err(SessionError::message(format!("Task {id} does not exist"))),
                        Some(record) => {
                            Ok(Box::pin(async move { Ok(settled_task((*record).clone())) })
                                as WaitFuture<SettledTask<JsonValue>>)
                        }
                    }
                })
            })
            .await;
        let found = found?;
        // A waiter settles on the task's terminal publication; a fault
        // recorded by a later, still-unpublished reserve commit is not
        // reported before it is durable.
        let settled = found.await.map_err(Into::into);
        self.report_faulted();
        settled
    }

    async fn wait_for_idle(
        self: &Arc<Self>,
        conversation_id: Option<ConversationId>,
        context: &Context,
    ) -> SessionResult<()> {
        if let Some(cause) = self.failure() {
            return Err(SessionError::Failed { cause });
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err(SessionError::Closed);
        }
        if self.idle(conversation_id) {
            return Ok(());
        }
        self.schedule_reconcile();
        self.idle_waiters
            .add(conversation_id, context)
            .await
            .map_err(Into::into)
    }

    async fn abort_conversation(
        self: &Arc<Self>,
        conversation_id: ConversationId,
        background: bool,
        context: &Context,
    ) -> SessionResult<()> {
        let this = Arc::clone(self);
        let reached = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    Box::pin(async move {
                        this.session.wait_for_all_writers().await?;
                        let queued = this.load_scopes(true).await?;
                        let mut reached: Vec<TaskId> = Vec::new();
                        for reached_task in this.walk_down(
                            Node::Conversation(conversation_id),
                            None,
                            background,
                            None,
                        ) {
                            let Some(live) = &reached_task.live else {
                                continue;
                            };
                            if reached_task.node.background && !background {
                                continue;
                            }
                            reached.push(live.id);
                            if !live.abort_requested || live.abort_reason.is_some() {
                                tx.set_task(with_abort_mark(live, None))?;
                            }
                        }
                        for id in queued {
                            if this.conversation_in_scope(id, conversation_id, background)
                                == Some(true)
                            {
                                crate::harness::inbox::withdraw_aborted_inputs(tx, id).await?;
                            }
                        }
                        Ok(reached)
                    })
                }),
                context,
                None,
            )
            .await?;
        if background {
            for id in reached {
                let _ = self.wait_for_task(id, context).await;
            }
        }
        self.wait_for_idle(Some(conversation_id), context).await
    }

    /// Fail the Session for one of the scheduler's own commits; ignored once
    /// closing. The Session reports the failure once.
    fn fail_session(&self, error: impl std::fmt::Display, context: Option<&Context>) {
        if !self.closing.load(Ordering::SeqCst) {
            self.session.fail_with_context(error.to_string(), context);
        }
    }

    /// Disarm the earliest-sleep timer and the idle-context expiry timer.
    fn disarm_timers(&self) {
        if let Ok(mut slot) = self.wake_timer.lock()
            && let Some((_, disarm)) = slot.take()
        {
            disarm();
        }
        if let Ok(mut slot) = self.expiry_timer.lock()
            && let Some((_, disarm)) = slot.take()
        {
            disarm();
        }
    }

    fn seal(self: &Arc<Self>) {
        self.closing.store(true, Ordering::SeqCst);
        self.closed.cancel();
        self.disarm_timers();
        if let Ok(mut gates) = self.gate_wakes.lock() {
            gates.clear();
        }
        if let Ok(mut slot) = self.unsubscribe_registry.lock()
            && let Some(subscription) = slot.take()
        {
            subscription.unsubscribe();
        }
        // A failed Session rejects its remaining waits with the cause; only a
        // normal close rejects as closed (upstream `closedError(session)`).
        let error = match self.failure() {
            Some(cause) => crate::harness::util::WaitError::Failed(cause),
            None => closed_error(),
        };
        self.task_waiters.reject_all(error.clone());
        self.idle_waiters.reject_all(error);
        if let Ok(mut contexts) = self.contexts.lock() {
            contexts.clear();
        }
        if let Ok(mut order) = self.idle_order.lock() {
            order.clear();
        }
        if let Ok(mut runnable) = self.runnable.lock() {
            runnable.clear();
        }
        if let Ok(mut sleeping) = self.sleeping.lock() {
            sleeping.clear();
        }
        if let Ok(mut checks) = self.finalize_checks.lock() {
            checks.clear();
        }
        if let Ok(mut resumed) = self.resumed.lock() {
            resumed.clear();
        }
        if let Ok(mut below) = self.below.lock() {
            below.clear();
        }
        if let Ok(mut roots) = self.roots.lock() {
            roots.clear();
        }
        if let Ok(mut intent) = self.intent.lock() {
            intent.clear();
        }
        let invocations: Vec<Arc<Invocation>> = self
            .invocations
            .lock()
            .map(|map| map.values().cloned().collect())
            .unwrap_or_default();
        for invocation in invocations {
            invocation.controller.cancel();
        }
    }

    // ─── Observation ────────────────────────────────────────────────────────

    fn advance_contexts(self: &Arc<Self>, publication: &CommitPublication) {
        if self
            .contexts
            .lock()
            .map(|contexts| contexts.is_empty())
            .unwrap_or(true)
        {
            return;
        }
        let mut appended: BTreeMap<ConversationId, Vec<crate::types::EntryRecord>> =
            BTreeMap::new();
        for change in &publication.changes {
            let CommitChange::Table(StorageWrite::Entry { value }) = change else {
                continue;
            };
            if self
                .contexts
                .lock()
                .map(|contexts| contexts.contains_key(&value.conversation_id))
                .unwrap_or(false)
            {
                appended
                    .entry(value.conversation_id)
                    .or_default()
                    .push(value.clone());
            }
        }
        if appended.is_empty() {
            return;
        }
        let now = (self.now)();
        for (id, entries) in appended {
            let expired = self
                .contexts
                .lock()
                .ok()
                .and_then(|contexts| contexts.get(&id).and_then(|kept| kept.expires_at))
                .is_some_and(|expires| expires <= now);
            if expired {
                self.drop_context(id);
                continue;
            }
            let advanced = self
                .contexts
                .lock()
                .ok()
                .and_then(|contexts| contexts.get(&id).map(|kept| kept.range.clone()))
                .and_then(|range| advance_range(range, &entries));
            match advanced {
                Some(range) => {
                    if let Ok(mut contexts) = self.contexts.lock()
                        && let Some(kept) = contexts.get_mut(&id)
                    {
                        kept.range = range;
                    }
                }
                None => self.drop_context(id),
            }
        }
    }

    /// Bring the scheduler's sets in line with a task's committed record
    /// (upstream `#track`). A task that ended may free the nearest live task
    /// above it: one holding its outcome finalizes, an abort-marked one runs
    /// its abort handler; its waiters may run.
    fn track_transition(self: &Arc<Self>, previous: Option<&TaskRecord>, record: &TaskRecord) {
        let id = record.id;
        if let Some(TaskState::Waiting { on, .. }) = previous.map(|previous| &previous.state)
            && let Ok(mut waiters) = self.waiters.lock()
        {
            let mut empty = Vec::new();
            for dependency in on {
                if let Some(parents) = waiters.get_mut(dependency) {
                    parents.remove(&id);
                    if parents.is_empty() {
                        empty.push(*dependency);
                    }
                }
            }
            for dependency in empty {
                waiters.remove(&dependency);
            }
        }
        if matches!(record.state, TaskState::Terminal { .. }) {
            if let Ok(mut live) = self.live.lock() {
                live.remove(&id);
            }
            if let Ok(mut sleeping) = self.sleeping.lock() {
                sleeping.remove(&id);
            }
            if let Ok(mut gates) = self.gate_wakes.lock() {
                gates.remove(&id);
            }
            if let Ok(mut intent) = self.intent.lock() {
                intent.remove(&id);
            }
            if let Ok(mut runnable) = self.runnable.lock() {
                runnable.remove(&id);
            }
            if let Ok(mut checks) = self.finalize_checks.lock() {
                checks.remove(&id);
            }
            let node = node_of(record);
            if let Ok(mut settled) = self.settled.lock() {
                settled.insert(id, node.clone());
            }
            // Before anything is forgotten: the walk up to the task it held
            // passes the ended tasks between them.
            self.release(node, None);
            let waiters = self
                .waiters
                .lock()
                .map(|mut waiters| waiters.remove(&id).unwrap_or_default())
                .unwrap_or_default();
            if let Ok(mut runnable) = self.runnable.lock() {
                runnable.extend(waiters);
            }
            self.relist(Node::Task(id));
            self.drop_if_unneeded(Node::Task(id));
            return;
        }
        if let Ok(mut live) = self.live.lock() {
            live.insert(id, record.clone());
        }
        if previous.is_none() {
            let known = self.known(Self::parent_node_of_record(record));
            if !known && let Ok(mut unloaded) = self.unloaded.lock() {
                unloaded.insert(id);
            }
            self.relist(Node::Task(id));
        }
        if cancellation_intent(record) {
            if let Ok(mut intent) = self.intent.lock() {
                intent.insert(id);
            }
        } else if let Ok(mut intent) = self.intent.lock() {
            intent.remove(&id);
        }
        if let Ok(mut sleeping) = self.sleeping.lock() {
            if matches!(record.state, TaskState::Sleeping { .. }) {
                sleeping.insert(id);
            } else {
                sleeping.remove(&id);
                if let Ok(mut gates) = self.gate_wakes.lock() {
                    gates.remove(&id);
                }
            }
        }
        if let Ok(mut checks) = self.finalize_checks.lock() {
            if matches!(record.state, TaskState::Completing { .. }) {
                checks.insert(id);
            } else {
                checks.remove(&id);
            }
        }
        if let TaskState::Waiting { on, .. } = &record.state
            && let Ok(mut waiters) = self.waiters.lock()
        {
            for dependency in on {
                waiters.entry(*dependency).or_default().insert(id);
            }
        }
        let ready = match &record.state {
            TaskState::Pending { .. } | TaskState::Running { .. } => true,
            TaskState::Waiting { .. } => self.waiting_on(record).is_empty(),
            _ => false,
        };
        if let Ok(mut runnable) = self.runnable.lock() {
            if ready {
                runnable.insert(id);
            } else {
                runnable.remove(&id);
            }
        }
    }

    fn observe(self: &Arc<Self>, publication: &CommitPublication, context: &Context) {
        self.advance_contexts(publication);
        let telemetry = context.telemetry();
        let mut updated: Vec<TaskRecord> = Vec::new();
        let mut failed: Vec<TaskId> = Vec::new();
        let mut changed = false;
        // The conversations whose idleness the commit's task changes can
        // change; `None` when a chain is not known.
        let mut dirty: Option<BTreeSet<ConversationId>> = Some(BTreeSet::new());
        // Edges first, so the tasks a commit creates in a new conversation
        // hang from it.
        for change in &publication.changes {
            if let CommitChange::Table(StorageWrite::Conversation { value }) = change {
                let known = self
                    .edges
                    .lock()
                    .map(|edges| edges.contains_key(&value.id))
                    .unwrap_or(false);
                if !known {
                    self.set_edge(value.id, value.owner.as_ref().map(|owner| owner.task_id));
                }
            }
        }
        for change in &publication.changes {
            match change {
                CommitChange::Table(StorageWrite::Entry { value }) => {
                    telemetry.add_event(
                        "pi.durable.entry",
                        serde_json::json!({
                            "entry.id": value.id.get(),
                            "entry.kind": value.kind,
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    );
                    continue;
                }
                CommitChange::Table(StorageWrite::Submission { value })
                    if crate::harness::submissions::is_settled(value) =>
                {
                    let mut attributes = serde_json::json!({
                        "submission.id": value.id().get(),
                        "status": value.status(),
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                    if let SubmissionRecord::Input {
                        status: crate::types::InputSubmissionStatus::Done { answer, .. },
                        ..
                    } = value
                    {
                        attributes
                            .insert("answer.entry_id".to_string(), JsonValue::from(answer.get()));
                    }
                    telemetry.add_event("pi.durable.submission", attributes);
                    continue;
                }
                _ => {}
            }
            let CommitChange::Table(StorageWrite::Task { value: record }) = change else {
                continue;
            };
            changed = true;
            let previous = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&record.id).cloned());
            let previous_failed = previous.as_ref().map(failed_outcome).unwrap_or(false);
            if failed_outcome(record) && !previous_failed {
                failed.push(record.id);
            }
            // Idleness counts live tasks, so only a task that became live or
            // ended can change it, and the inactivity of kept contexts also a
            // task that parked or woke. Collected before the sweep, which may
            // forget the chain of a task that ended.
            let liveness = previous.is_none()
                || matches!(record.state, TaskState::Terminal { .. })
                || previous
                    .as_ref()
                    .is_some_and(|previous| Self::parked(previous) != Self::parked(record));
            if liveness
                && dirty.is_some()
                && !self.add_scopes_above(record, dirty.as_mut().expect("checked"))
            {
                dirty = None;
            }
            self.track_transition(previous.as_ref(), record);
            if matches!(record.state, TaskState::Terminal { .. }) {
                if previous.is_some() {
                    telemetry.record_metric(
                        "pi.durable.tasks.active",
                        -1.0,
                        serde_json::json!({ "task": record.kind })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
                if let Ok(mut map) = self.failed_migrations.lock() {
                    map.remove(&record.id);
                }
                if let Ok(mut set) = self.fail_fast_checks.lock() {
                    set.remove(&record.id);
                }
                if let Ok(mut resumed) = self.resumed.lock() {
                    resumed.remove(&record.id);
                }
                self.task_waiters
                    .resolve(record.id, settled_task(record.clone()));
                // Its owner may finalize now.
                self.schedule_reconcile();
                continue;
            }
            let was_marked = previous
                .as_ref()
                .map(|previous| previous.abort_requested)
                .unwrap_or(false);
            if record.abort_requested && !was_marked {
                self.cascade_pending.store(true, Ordering::SeqCst);
                if let Some(invocation) = self
                    .invocations
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&record.id).cloned())
                    && invocation.mode == InvocationMode::Run
                {
                    invocation.controller.cancel();
                }
            }
            // A request replacing a `restart` mark upgrades the marks of the work
            // below it (upstream `#apply`).
            let upgraded = previous
                .as_ref()
                .is_some_and(|previous| previous.abort_reason.is_some())
                && record.abort_reason.is_none();
            if upgraded {
                self.cascade_pending.store(true, Ordering::SeqCst);
            }
            let was_completing = previous
                .as_ref()
                .map(|previous| matches!(previous.state, TaskState::Completing { .. }))
                .unwrap_or(false);
            if matches!(record.state, TaskState::Completing { .. }) && !was_completing {
                if cancellation_intent(record) {
                    self.cascade_pending.store(true, Ordering::SeqCst);
                }
                self.schedule_reconcile();
            }
            let was_waiting = previous
                .as_ref()
                .map(|previous| matches!(previous.state, TaskState::Waiting { .. }))
                .unwrap_or(false);
            if let TaskState::Waiting {
                policy: JoinPolicy::FailFast,
                ..
            } = &record.state
                && !was_waiting
            {
                if let Ok(mut set) = self.fail_fast_checks.lock() {
                    set.insert(record.id);
                }
                self.schedule_reconcile();
            }
            if previous.is_none() {
                telemetry.record_metric(
                    "pi.durable.tasks.active",
                    1.0,
                    serde_json::json!({ "task": record.kind })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                );
            }
            // `track_transition` above already brought the sets in line and
            // stored the record in `live` (upstream `#track` runs once).
            updated.push(record.clone());
        }
        for id in failed {
            let records: Vec<TaskRecord> = self
                .live
                .lock()
                .map(|live| live.values().cloned().collect())
                .unwrap_or_default();
            for record in records {
                if let TaskState::Waiting {
                    on,
                    policy: JoinPolicy::FailFast,
                    ..
                } = &record.state
                    && on.contains(&id)
                {
                    if let Ok(mut set) = self.fail_fast_checks.lock() {
                        set.insert(record.id);
                    }
                    self.schedule_reconcile();
                }
            }
        }
        for change in &publication.changes {
            let CommitChange::Table(StorageWrite::Submission { value }) = change else {
                continue;
            };
            if value.status() != "queued" || !matches!(value, SubmissionRecord::Input { .. }) {
                continue;
            }
            // Only an owner with cancellation intent withdraws it; a later
            // intent's mark runs the cascade then.
            if !self.known(Node::Conversation(value.conversation_id()))
                || self.below_cancelled(Up::Conversation(value.conversation_id()))
            {
                self.cascade_pending.store(true, Ordering::SeqCst);
            }
        }
        for record in &updated {
            // Work created below a cancelled owner, even after its cascade,
            // is aborted too.
            let unloaded = self
                .unloaded
                .lock()
                .map(|unloaded| unloaded.contains(&record.id))
                .unwrap_or(true);
            if unloaded {
                self.schedule_reconcile();
            } else if !record.background
                && !record.abort_requested
                && self.below_cancelled(parent_of(record))
            {
                self.cascade_pending.store(true, Ordering::SeqCst);
            }
        }
        // A cascade that a reservation or step found pending runs with the
        // next commit of any kind.
        if self.cascade_pending.load(Ordering::SeqCst) {
            self.schedule_reconcile();
        }
        self.sweep();
        if !changed {
            return;
        }
        self.settle_idle_scopes(dirty);
        self.kick();
    }

    fn settle_idle(self: &Arc<Self>) {
        self.settle_idle_scopes(None);
    }

    fn settle_idle_scopes(self: &Arc<Self>, scopes: Option<BTreeSet<ConversationId>>) {
        if scopes.is_none() {
            self.full_idle_checks.fetch_add(1, Ordering::SeqCst);
        }
        // A chain load that resolved an unknown makes every scope a candidate
        // (upstream `#settleIdle`'s `all`).
        let all = scopes.is_none() || self.unknowns_changed.swap(false, Ordering::SeqCst);
        self.resolve_idle_waiters(scopes.as_ref());
        let now = (self.now)();
        let retention = self.settings().context_retention_ms as f64;
        self.expire_contexts(now, retention);
        let keys: Vec<ConversationId> = self
            .contexts
            .lock()
            .map(|contexts| {
                contexts
                    .keys()
                    .filter(|id| all || scopes.as_ref().is_some_and(|scopes| scopes.contains(*id)))
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        for id in keys {
            if !self.inactive(id) {
                self.mark_context_busy(id);
            } else if retention <= 0.0 {
                self.drop_context(id);
            } else {
                let mark = self
                    .contexts
                    .lock()
                    .ok()
                    .and_then(|mut contexts| {
                        contexts.get_mut(&id).and_then(|kept| {
                            if kept.idle_since.is_some() {
                                None
                            } else {
                                kept.idle_since = Some(now);
                                kept.expires_at = Some(now + retention);
                                Some(())
                            }
                        })
                    })
                    .is_some();
                if mark && let Ok(mut order) = self.idle_order.lock() {
                    order.insert(IdleDeadline(now, id));
                }
            }
        }
        self.schedule_expiry();
    }

    /// Resolve the idle waiters of the conversations in `scopes` (all when
    /// `None`), as upstream `#resolveIdleWaiters`.
    fn resolve_idle_waiters(self: &Arc<Self>, scopes: Option<&BTreeSet<ConversationId>>) {
        for conversation_id in self.idle_waiters.keys() {
            if conversation_id.is_some()
                && scopes
                    .is_some_and(|scopes| !scopes.contains(&conversation_id.expect("conversation")))
            {
                continue;
            }
            if self.idle(conversation_id) {
                self.idle_waiters.resolve(conversation_id, ());
            }
        }
    }

    fn mark_context_busy(&self, id: ConversationId) {
        let since = self.contexts.lock().ok().and_then(|mut contexts| {
            contexts.get_mut(&id).and_then(|kept| {
                let since = kept.idle_since.take();
                kept.expires_at = None;
                since
            })
        });
        if let Some(since) = since
            && let Ok(mut order) = self.idle_order.lock()
        {
            order.remove(&IdleDeadline(since, id));
        }
    }

    fn drop_context(&self, id: ConversationId) {
        let since = self
            .contexts
            .lock()
            .ok()
            .and_then(|mut contexts| contexts.remove(&id).and_then(|kept| kept.idle_since));
        if let Some(since) = since
            && let Ok(mut order) = self.idle_order.lock()
        {
            order.remove(&IdleDeadline(since, id));
        }
    }

    fn expire_contexts(&self, now: f64, retention: f64) {
        loop {
            let next = self
                .idle_order
                .lock()
                .ok()
                .and_then(|order| order.first().copied());
            let Some(next) = next else {
                return;
            };
            if retention > 0.0 && next.0 + retention > now {
                return;
            }
            if let Ok(mut order) = self.idle_order.lock() {
                order.remove(&next);
            }
            let current = self
                .contexts
                .lock()
                .ok()
                .and_then(|contexts| contexts.get(&next.1).and_then(|kept| kept.idle_since));
            if current == Some(next.0)
                && let Ok(mut contexts) = self.contexts.lock()
            {
                contexts.remove(&next.1);
            }
        }
    }

    // ─── Ownership ──────────────────────────────────────────────────────────

    fn schedule_reconcile(self: &Arc<Self>) {
        if self.reconcile_scheduled.load(Ordering::SeqCst)
            || self.closing.load(Ordering::SeqCst)
            || self.session.is_read_only()
        {
            return;
        }
        self.reconcile_scheduled.store(true, Ordering::SeqCst);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.reconcile().await;
        });
    }

    async fn reconcile(self: &Arc<Self>) {
        self.reconciling.store(true, Ordering::SeqCst);
        let _reconciling = ReconcilingGuard(&self.reconciling);
        self.reconcile_scheduled.store(false, Ordering::SeqCst);
        let cascade = self.cascade_pending.swap(false, Ordering::SeqCst);
        let checks: Vec<TaskId> = self
            .fail_fast_checks
            .lock()
            .map(|mut set| std::mem::take(&mut *set).into_iter().collect())
            .unwrap_or_default();
        let this = Arc::clone(self);
        let checks_for_commit = checks.clone();
        let result = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    let checks = checks_for_commit.clone();
                    Box::pin(async move { this.reconcile_in(tx, cascade, checks).await })
                }),
                &self.context,
                None,
            )
            .await;
        if let Err(error) = result {
            // Any pass may have staged marks, so a failed one is retried next commit.
            self.cascade_pending.store(true, Ordering::SeqCst);
            if let Ok(mut set) = self.fail_fast_checks.lock() {
                for id in checks {
                    set.insert(id);
                }
            }
            self.fail_session(error, None);
        }
        // Its commit's task changes were settled at their publication; a waiter
        // that asked for this pass checks again, and what its chain loads
        // resolved can make any scope idle (upstream `#unknownsChanged`).
        if self.unknowns_changed.load(Ordering::SeqCst) {
            self.settle_idle();
            return;
        }
        self.resolve_idle_waiters(None);
        // A pass checks expiry too, for hosts that decline the expiry timer.
        let now = (self.now)();
        let retention = self.settings().context_retention_ms as f64;
        self.expire_contexts(now, retention);
        self.schedule_expiry();
    }

    async fn reconcile_in(
        self: &Arc<Self>,
        tx: &mut Transaction,
        cascade: bool,
        checks: Vec<TaskId>,
    ) -> SessionResult<()> {
        self.session.wait_for_all_writers().await?;
        if self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let queued = self.load_scopes(cascade).await?;
        // A cascade from an abandoned owner passes its `restart` reason on; any
        // other intent marks, or upgrades a `restart` mark, as a request.
        // Staged first, so a request wins over a `restart` mark of the same pass
        // (upstream `#reconcile` `mark()`).
        let mut marks: BTreeMap<TaskId, (TaskRecord, Option<String>)> = BTreeMap::new();
        let records: Vec<TaskRecord> = if cascade {
            self.live
                .lock()
                .map(|live| live.values().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for record in records {
            if record.background {
                continue;
            }
            // The nearest live owner with cancellation intent passes its reason
            // down: only one abandoned after a restart, and nothing else.
            let Some(owner) = self.below_cancelled_owner(parent_of(&record)) else {
                continue;
            };
            let restart =
                owner.abort_reason.as_deref() == Some("restart") && !failed_outcome(&owner);
            stage_mark(&mut marks, &record, restart.then_some("restart"));
        }
        for id in checks {
            let waiter = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&id).cloned());
            let Some(waiter) = waiter else {
                continue;
            };
            let TaskState::Waiting { on, .. } = &waiter.state else {
                continue;
            };
            if !self.any_failed(on).await? {
                continue;
            }
            // Every other live task: the failed one keeps its own outcome.
            let on = on.clone();
            for member in on {
                let member = self
                    .live
                    .lock()
                    .ok()
                    .and_then(|live| live.get(&member).cloned());
                if let Some(record) = member
                    && !failed_outcome(&record)
                {
                    stage_mark(&mut marks, &record, None);
                }
            }
        }
        for (_, (record, reason)) in marks {
            tx.set_task(with_abort_mark(&record, reason.as_deref()))?;
        }
        for id in queued {
            if self.below_cancelled(Up::Conversation(id)) {
                crate::harness::inbox::withdraw_aborted_inputs(tx, id).await?;
            }
        }
        self.finalize(tx).await?;
        Ok(())
    }

    async fn any_failed(self: &Arc<Self>, ids: &[TaskId]) -> SessionResult<bool> {
        for id in ids {
            let record = self.live.lock().ok().and_then(|live| live.get(id).cloned());
            let record = match record {
                Some(record) => Some(record),
                None => self
                    .storage
                    .task(*id, &self.context)
                    .await?
                    .map(|record| (*record).clone()),
            };
            if record
                .map(|record| failed_outcome(&record))
                .unwrap_or(false)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Finalize held outcomes: a `completing` task with no live ordinary
    /// owned work below it becomes `terminal`. In rounds, one decision each:
    /// the holders the tasks of one round free are checked once, in the next,
    /// so a holder of many tasks that end together is walked once, not once
    /// per task (upstream `#finalize`/`#planRound`). The commit's candidates
    /// are kept in step with the terminal records each round stages; tasks
    /// finalized have no live work below them, so walks down skip them.
    async fn finalize(self: &Arc<Self>, tx: &mut Transaction) -> SessionResult<()> {
        let mut overlay = overlay_of(tx);
        // Computed once: the commit's new tasks' links, which the terminal
        // records staged below do not change.
        let links = self.links(&overlay);
        let mut done: BTreeSet<TaskId> = BTreeSet::new();
        let mut round: Vec<TaskId> = self
            .finalize_checks
            .lock()
            .map(|mut checks| std::mem::take(&mut *checks).into_iter().collect())
            .unwrap_or_default();
        loop {
            if round.is_empty() {
                return Ok(());
            }
            let mut ended: Vec<(TaskRecord, TaskRecord)> = Vec::new();
            let mut round_done: BTreeSet<TaskId> = BTreeSet::new();
            let mut next: BTreeSet<TaskId> = BTreeSet::new();
            for id in round {
                if done.contains(&id) || round_done.contains(&id) {
                    continue;
                }
                let record = overlay.tasks.get(&id).cloned().or_else(|| {
                    self.live
                        .lock()
                        .ok()
                        .and_then(|live| live.get(&id).cloned())
                });
                let Some(record) = record else {
                    continue;
                };
                let TaskState::Completing { outcome } = &record.state else {
                    continue;
                };
                if self.has_owned_live_with(id, Some(&overlay), &done, &round_done, Some(&links)) {
                    continue;
                }
                let terminal = with_state(
                    &record,
                    TaskState::Terminal {
                        outcome: outcome.clone(),
                    },
                );
                overlay.tasks.insert(id, terminal.clone());
                round_done.insert(id);
                // The nearest live task above may finalize next round.
                if let Some(above) = self.nearest_live_above(node_of(&record), Some(&overlay))
                    && matches!(above.state, TaskState::Completing { .. })
                {
                    next.insert(above.id);
                }
                ended.push((record, terminal));
            }
            for (record, terminal) in ended {
                tx.set_task(terminal)?;
                done.insert(record.id);
                // REMINDER: only the scheduler writes `faulted` and
                // `orphaned` (spec §5.4); their cleanup waits for this commit.
                if let TaskState::Completing { outcome } = &record.state
                    && let Some(scheduler_outcome) = scheduler_outcome(outcome)
                {
                    settle_scheduler_outcome(tx, &record, &scheduler_outcome).await?;
                }
            }
            round = next.into_iter().collect();
        }
    }

    async fn load_scopes(self: &Arc<Self>, queued: bool) -> SessionResult<Vec<ConversationId>> {
        // A copy: the walk of each chain removes the tasks it passed, and a
        // task this pass's commit adds stays for the next (upstream
        // `#loadScopes`).
        let pending: Vec<TaskId> = self
            .unloaded
            .lock()
            .map(|unloaded| unloaded.iter().copied().collect())
            .unwrap_or_default();
        for id in pending {
            let record = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&id).cloned());
            let Some(record) = record else {
                // Not live: ended, or never created.
                if let Ok(mut unloaded) = self.unloaded.lock() {
                    unloaded.remove(&id);
                }
                continue;
            };
            if !self.known(Self::parent_node_of_record(&record)) {
                // From the task itself, as upstream: its id is passed, so a
                // live task's resolved chain makes the idle scopes candidates.
                self.load_chain(Up::Task(record.id), None).await?;
            }
            if let Ok(mut unloaded) = self.unloaded.lock() {
                unloaded.remove(&id);
            }
            self.relist(Node::Task(record.id));
        }
        if !queued {
            return Ok(Vec::new());
        }
        let mut conversations: BTreeSet<ConversationId> = BTreeSet::new();
        let mut cursor = None;
        loop {
            let page = self
                .storage
                .scan_submissions(
                    SubmissionQuery {
                        status: Some(SubmissionStatusFilter::Queued),
                        ..SubmissionQuery::default()
                    },
                    SCAN_PAGE_SIZE,
                    cursor,
                    &self.context,
                )
                .await?;
            for submission in page.items {
                conversations.insert(submission.conversation_id());
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        for id in &conversations {
            self.load_chain(Up::Conversation(*id), None).await?;
        }
        Ok(conversations.into_iter().collect())
    }

    /// Load the owner edges and task nodes from `start` up to its ownerless
    /// root. A known task outside `unloaded` ends the walk, as its chain is
    /// loaded; the `unloaded` tasks passed have a loaded chain afterwards.
    /// Loading a node can reveal a cancelled owner, so the next reconcile
    /// derives cascade marks (upstream `#loadChain`).
    async fn load_chain(
        self: &Arc<Self>,
        start: Up,
        overlay: Option<&Overlay>,
    ) -> SessionResult<()> {
        let mut at = Some(start);
        let mut passed: Vec<TaskId> = Vec::new();
        let mut installed = false;
        let result: SessionResult<()> = async {
            while let Some(current) = at {
                count_site(6);
                match current {
                    Up::Task(task_id) => {
                        // Created in this commit: the load from its own record
                        // covers what is above it.
                        if self.node(task_id, None).is_none()
                            && overlay.is_some_and(|overlay| overlay.tasks.contains_key(&task_id))
                        {
                            break;
                        }
                        let node = match self.node(task_id, overlay) {
                            Some(node) => {
                                // A known task outside `unloaded` ends the walk,
                                // as its chain is loaded.
                                let unloaded = self
                                    .unloaded
                                    .lock()
                                    .map(|unloaded| unloaded.contains(&task_id))
                                    .unwrap_or(true);
                                if !unloaded {
                                    break;
                                }
                                node
                            }
                            None => {
                                // Through the line's Storage: a task whose
                                // creation or end is not published yet waits for it.
                                let Some(record) =
                                    self.storage.task(task_id, &self.context).await?
                                else {
                                    return Ok(());
                                };
                                let node = node_of(&record);
                                if matches!(record.state, TaskState::Terminal { .. }) {
                                    self.settle_loaded(record.id, node.clone());
                                }
                                installed = true;
                                node
                            }
                        };
                        passed.push(task_id);
                        at = Some(parent_of_node(&node));
                    }
                    Up::Conversation(id) => {
                        let edge = match self.edge(id, overlay) {
                            Some(edge) => edge,
                            None => {
                                // A conversation whose creation is not published
                                // yet waits for it, so a missing record is never
                                // mistaken for an ownerless one.
                                let record = self.storage.conversation(id, &self.context).await?;
                                let owner = record.and_then(|record| {
                                    record.owner.as_ref().map(|owner| owner.task_id)
                                });
                                self.set_edge(id, owner);
                                installed = true;
                                owner
                            }
                        };
                        at = edge.map(Up::Task);
                    }
                }
            }
            Ok(())
        }
        .await;
        // `quiet` counts a live task whose chain is not loaded as inside every
        // scope it may be in: what this load resolved, also when it stopped
        // early, can make such a scope idle without a task change below it.
        let live_passed = self
            .live
            .lock()
            .map(|live| passed.iter().any(|id| live.contains_key(id)))
            .unwrap_or(false);
        if live_passed || (installed && self.live_unloaded()) {
            self.unknowns_changed.store(true, Ordering::SeqCst);
            // A waiter such a task held is checked again at the pass's end.
            if !self.reconciling.load(Ordering::SeqCst) {
                self.schedule_reconcile();
            }
        }
        // The tasks this walk passed have a loaded chain now.
        if let Ok(mut unloaded) = self.unloaded.lock() {
            for passed in passed {
                unloaded.remove(&passed);
            }
        }
        result
    }

    /// Whether a live task's chain is not loaded yet: one `quiet` counts as
    /// inside every scope it may be in (upstream `#liveUnloaded`).
    fn live_unloaded(&self) -> bool {
        let unloaded = self
            .unloaded
            .lock()
            .map(|unloaded| unloaded.iter().copied().collect::<Vec<_>>())
            .unwrap_or_default();
        let Ok(live) = self.live.lock() else {
            return false;
        };
        unloaded.iter().any(|id| live.contains_key(id))
    }

    fn set_edge(self: &Arc<Self>, conversation_id: ConversationId, owner: Option<TaskId>) {
        if let Ok(mut edges) = self.edges.lock() {
            edges.insert(conversation_id, owner);
        }
        // The conversation now hangs from its owner, or is a root; with
        // nothing below it, it waits for the sweep.
        self.relist(Node::Conversation(conversation_id));
        self.drop_if_unneeded(Node::Conversation(conversation_id));
    }

    fn edge(
        self: &Arc<Self>,
        id: ConversationId,
        overlay: Option<&Overlay>,
    ) -> Option<Option<TaskId>> {
        if let Some(overlay) = overlay
            && let Some(edge) = overlay.edges.get(&id)
        {
            return Some(*edge);
        }
        self.edges
            .lock()
            .ok()
            .and_then(|edges| edges.get(&id).copied())
    }

    fn node(self: &Arc<Self>, id: TaskId, overlay: Option<&Overlay>) -> Option<TaskNode> {
        if let Some(overlay) = overlay
            && let Some(record) = overlay.tasks.get(&id)
        {
            return Some(node_of(record));
        }
        if let Some(record) = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.get(&id).cloned())
        {
            return Some(node_of(&record));
        }
        self.settled
            .lock()
            .ok()
            .and_then(|settled| settled.get(&id).cloned())
    }

    fn above(self: &Arc<Self>, start: Up, overlay: Option<&Overlay>) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut at = Some(start);
        while let Some(current) = at {
            count_site(0);
            match current {
                Up::Task(id) => {
                    let Some(node) = self.node(id, overlay) else {
                        steps.push(Step::Unknown);
                        return steps;
                    };
                    let parent = parent_of_node(&node);
                    steps.push(Step::Task(id, node));
                    at = Some(parent);
                }
                Up::Conversation(id) => {
                    steps.push(Step::Conversation);
                    let Some(edge) = self.edge(id, overlay) else {
                        steps.push(Step::Unknown);
                        return steps;
                    };
                    at = edge.map(Up::Task);
                }
            }
        }
        steps
    }

    /// Whether the chain above `node` is loaded, without walking: known
    /// tasks outside `unloaded` have a loaded chain (upstream `#known`).
    fn known(self: &Arc<Self>, start: Node) -> bool {
        let mut node = start;
        loop {
            count_site(1);
            match node {
                // A known task outside `unloaded` has a loaded chain.
                Node::Task(id) => {
                    let known = self
                        .live
                        .lock()
                        .map(|live| live.contains_key(&id))
                        .unwrap_or(false)
                        || self
                            .settled
                            .lock()
                            .map(|settled| settled.contains_key(&id))
                            .unwrap_or(false);
                    let unloaded = self
                        .unloaded
                        .lock()
                        .map(|unloaded| unloaded.contains(&id))
                        .unwrap_or(true);
                    return known && !unloaded;
                }
                Node::Conversation(id) => match self.edge(id, None) {
                    Some(None) => return true,
                    Some(Some(owner)) => node = Node::Task(owner),
                    None => return false,
                },
            }
        }
    }

    /// The parent node of `node`: its owner task or its conversation;
    /// `None` while the node or its edge is not loaded, `Some(None)` for an
    /// ownerless conversation.
    fn parent_node_of(self: &Arc<Self>, node: Node) -> Option<Option<Node>> {
        match node {
            Node::Task(id) => {
                let fields = self.node(id, None)?;
                Some(Some(match fields.owner {
                    Some(owner) => Node::Task(owner),
                    None => Node::Conversation(fields.conversation_id),
                }))
            }
            Node::Conversation(id) => self.edge(id, None).map(|owner| owner.map(Node::Task)),
        }
    }

    /// The parent node of a staged record (upstream `parentNode(record)`).
    fn parent_node_of_record(record: &TaskRecord) -> Node {
        match record.owner {
            Some(owner) => Node::Task(owner),
            None => Node::Conversation(record.conversation_id),
        }
    }

    /// List `start` under its parent node in `below` while it is a live task
    /// or has nodes listed below it, and unlist it otherwise; then its
    /// parent, as far up as that changes (upstream `#relist`). So `below`
    /// holds exactly the tree around live work; a parent that loses its last
    /// listed node is queued for the sweep. A loop, as ownership chains can be
    /// deeper than the call stack. Locks are taken in turn, never nested.
    fn relist(self: &Arc<Self>, start: Node) {
        let mut node = start;
        loop {
            count_site(2);
            let listed_below = self
                .below
                .lock()
                .map(|below| below.contains_key(&node))
                .unwrap_or(false);
            let needed = match node {
                Node::Task(id) => {
                    listed_below
                        || self
                            .live
                            .lock()
                            .map(|live| live.contains_key(&id))
                            .unwrap_or(false)
                }
                Node::Conversation(_) => listed_below,
            };
            let Some(parent) = self.parent_node_of(node) else {
                return;
            };
            let Some(parent) = parent else {
                // An ownerless root conversation.
                if let Node::Conversation(root) = node
                    && let Ok(mut roots) = self.roots.lock()
                {
                    if needed {
                        roots.insert(root);
                    } else {
                        roots.remove(&root);
                    }
                }
                return;
            };
            let listed = self.below.lock().ok().is_some_and(|below| {
                below
                    .get(&parent)
                    .is_some_and(|children| children.contains(&node))
            });
            if listed == needed {
                return;
            }
            let parent_lost_last = if needed {
                let first = self
                    .below
                    .lock()
                    .map(|mut below| {
                        let first = !below.contains_key(&parent);
                        below.entry(parent).or_default().insert(node);
                        first
                    })
                    .unwrap_or(false);
                if !first {
                    return;
                }
                false
            } else {
                let mut below = match self.below.lock() {
                    Ok(below) => below,
                    Err(_) => return,
                };
                let Some(children) = below.get_mut(&parent) else {
                    node = parent;
                    continue;
                };
                children.remove(&node);
                if !children.is_empty() {
                    return;
                }
                below.remove(&parent);
                true
            };
            if parent_lost_last {
                self.drop_if_unneeded(parent);
            }
            node = parent;
        }
    }

    /// Queue an ended task or a conversation for the sweep when nothing is
    /// listed below it (upstream `#dropIfUnneeded`).
    fn drop_if_unneeded(&self, node: Node) {
        if let Node::Task(id) = node
            && self
                .live
                .lock()
                .map(|live| live.contains_key(&id))
                .unwrap_or(true)
        {
            return;
        }
        if self
            .below
            .lock()
            .map(|below| below.contains_key(&node))
            .unwrap_or(true)
        {
            return;
        }
        if let Ok(mut queue) = self.drop_queue.lock() {
            queue.insert(node);
        }
    }

    /// Drop the queued nodes that are still unneeded: not live, nothing
    /// listed below (upstream `#sweep`). Runs once a publication is fully
    /// tracked; a flat loop, as unlisting already queued every node on the
    /// way up that lost its last listed node.
    fn sweep(self: &Arc<Self>) {
        let queued: BTreeSet<Node> = match self.drop_queue.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        let below = match self.below.lock() {
            Ok(below) => below,
            Err(_) => return,
        };
        for node in queued {
            if below.contains_key(&node) {
                continue;
            }
            match node {
                Node::Conversation(conversation) => {
                    if let Ok(mut edges) = self.edges.lock() {
                        edges.remove(&conversation);
                    }
                    if let Ok(mut roots) = self.roots.lock() {
                        roots.remove(&conversation);
                    }
                }
                Node::Task(id) => {
                    let live = self
                        .live
                        .lock()
                        .map(|live| live.contains_key(&id))
                        .unwrap_or(true);
                    if live {
                        continue;
                    }
                    if let Ok(mut settled) = self.settled.lock() {
                        settled.remove(&id);
                    }
                    if let Ok(mut unloaded) = self.unloaded.lock() {
                        unloaded.remove(&id);
                    }
                }
            }
        }
    }

    /// Know a terminal task a chain load read, so walks pass through it; its
    /// own chain is not loaded yet (upstream `#settle`).
    fn settle_loaded(self: &Arc<Self>, id: TaskId, node: TaskNode) {
        if let Ok(mut settled) = self.settled.lock() {
            settled.insert(id, node);
        }
        if let Ok(mut unloaded) = self.unloaded.lock() {
            unloaded.insert(id);
        }
        self.relist(Node::Task(id));
        self.drop_if_unneeded(Node::Task(id));
    }

    /// The nearest live task above ended ordinary work `node`, in the
    /// overlay's view: the one that work held, if any. Work at or below a
    /// background task holds nothing above it (upstream `#nearestLiveAbove`).
    fn nearest_live_above(
        self: &Arc<Self>,
        node: TaskNode,
        overlay: Option<&Overlay>,
    ) -> Option<TaskRecord> {
        let mut current = node;
        while !current.background {
            count_site(3);
            let owner = match current.owner {
                Some(owner) => owner,
                None => match self.edge(current.conversation_id, overlay) {
                    Some(Some(owner)) => owner,
                    _ => return None,
                },
            };
            let staged = overlay.and_then(|overlay| overlay.tasks.get(&owner).cloned());
            let record = staged.clone().or_else(|| {
                self.live
                    .lock()
                    .ok()
                    .and_then(|live| live.get(&owner).cloned())
            });
            if let Some(record) = &record
                && !matches!(record.state, TaskState::Terminal { .. })
            {
                return record.clone().into();
            }
            let above = record.map(|record| node_of(&record)).or_else(|| {
                self.settled
                    .lock()
                    .ok()
                    .and_then(|settled| settled.get(&owner).cloned())
            });
            current = above?;
        }
        None
    }

    /// The nearest live task above ended ordinary work may be free now: one
    /// holding its outcome, or an aborting one (upstream `#release`).
    fn release(self: &Arc<Self>, node: TaskNode, overlay: Option<&Overlay>) {
        let above = self.nearest_live_above(node, overlay);
        if let Some(above) = above {
            if matches!(above.state, TaskState::Completing { .. }) {
                if let Ok(mut checks) = self.finalize_checks.lock() {
                    checks.insert(above.id);
                }
            } else if above.abort_requested
                && let Ok(mut runnable) = self.runnable.lock()
            {
                runnable.insert(above.id);
            }
        }
    }

    /// The links walks down need for the commit's new tasks: each one under
    /// its parent node, then each node above it that `below` does not list
    /// yet, until one it lists, a live task (always listed), or the chain's
    /// end (upstream `#links`).
    fn links(self: &Arc<Self>, overlay: &Overlay) -> BTreeMap<Node, BTreeSet<Node>> {
        let mut links: BTreeMap<Node, BTreeSet<Node>> = BTreeMap::new();
        let known: BTreeSet<TaskId> = self
            .live
            .lock()
            .map(|live| live.keys().copied().collect())
            .unwrap_or_default();
        for record in overlay.tasks.values() {
            if known.contains(&record.id) {
                continue;
            }
            if self
                .settled
                .lock()
                .map(|settled| settled.contains_key(&record.id))
                .unwrap_or(false)
            {
                continue;
            }
            let mut child = Node::Task(record.id);
            let mut parent = Some(Self::parent_node_of_record(record));
            while let Some(node) = parent
                && !links
                    .get(&node)
                    .is_some_and(|children| children.contains(&child))
            {
                links.entry(node).or_default().insert(child);
                let is_task_listed = match node {
                    Node::Task(id) => known.contains(&id) || overlay.tasks.contains_key(&id),
                    Node::Conversation(_) => false,
                };
                if is_task_listed {
                    break;
                }
                let above = match node {
                    Node::Conversation(conversation) => self
                        .edge(conversation, Some(overlay))
                        .map(|owner| owner.map(Node::Task)),
                    Node::Task(id) => self
                        .settled
                        .lock()
                        .ok()
                        .and_then(|settled| settled.get(&id).cloned())
                        .map(|fields| Some(Self::parent_node_of_record_node(&fields))),
                };
                let Some(Some(above)) = above else {
                    break;
                };
                if self.below.lock().ok().is_some_and(|below| {
                    below
                        .get(&above)
                        .is_some_and(|children| children.contains(&node))
                }) {
                    break;
                }
                child = node;
                parent = Some(above);
            }
        }
        links
    }

    fn parent_node_of_record_node(fields: &TaskNode) -> Node {
        match fields.owner {
            Some(owner) => Node::Task(owner),
            None => Node::Conversation(fields.conversation_id),
        }
    }

    /// The tasks below `start` that a walk down reaches: those `below` lists
    /// and, under an overlay, the commit's new tasks, with its candidates in
    /// place of committed records. Background tasks are reached but not
    /// entered, unless `cross_background`, and neither are the tasks `enter`
    /// rejects. A loop, as chains can be deeper than the call stack.
    fn walk_down(
        self: &Arc<Self>,
        start: Node,
        overlay: Option<&Overlay>,
        cross_background: bool,
        enter: Option<&BTreeSet<TaskId>>,
    ) -> Vec<Reached> {
        let links = overlay.map(|overlay| self.links(overlay));
        let enter_fn = enter.map(|enter| move |id: TaskId| enter.contains(&id));
        let enter_dyn: Option<&dyn Fn(TaskId) -> bool> = enter_fn
            .as_ref()
            .map(|enter| enter as &dyn Fn(TaskId) -> bool);
        let mut reached = Vec::new();
        self.walk_down_with(
            start,
            overlay,
            cross_background,
            enter_dyn,
            links.as_ref(),
            &mut |found| {
                reached.push(found.clone());
                false
            },
        );
        reached
    }

    /// [`Self::walk_down`] with the overlay's links computed by the caller
    /// once (`finalize`), `enter` deciding which tasks the walk enters, and a
    /// visitor that receives every node reached and returns `true` to stop.
    fn walk_down_with(
        self: &Arc<Self>,
        start: Node,
        overlay: Option<&Overlay>,
        cross_background: bool,
        enter: Option<&dyn Fn(TaskId) -> bool>,
        links: Option<&BTreeMap<Node, BTreeSet<Node>>>,
        visit: &mut dyn FnMut(Reached) -> bool,
    ) {
        let mut pending = vec![start];
        while let Some(at) = pending.pop() {
            let children: BTreeSet<Node> = {
                let mut children: BTreeSet<Node> = self
                    .below
                    .lock()
                    .ok()
                    .and_then(|below| below.get(&at).cloned())
                    .unwrap_or_default();
                if let Some(extra) = links.and_then(|links| links.get(&at)) {
                    children.extend(extra.iter().copied());
                }
                children
            };
            for child in children {
                count_site(4);
                let Node::Task(id) = child else {
                    pending.push(child);
                    continue;
                };
                let staged = overlay.and_then(|overlay| overlay.tasks.get(&id).cloned());
                let committed = self
                    .live
                    .lock()
                    .ok()
                    .and_then(|live| live.get(&id).cloned());
                let record = staged.clone().or(committed);
                let node = match &record {
                    Some(record) => node_of(record),
                    None => match self
                        .settled
                        .lock()
                        .ok()
                        .and_then(|settled| settled.get(&id).cloned())
                    {
                        Some(fields) => fields,
                        None => continue,
                    },
                };
                let live = record
                    .clone()
                    .filter(|record| !matches!(record.state, TaskState::Terminal { .. }));
                let enter_ok = enter.is_none_or(|enter| enter(id));
                let found = Reached {
                    id,
                    node: node.clone(),
                    live,
                };
                let stop = visit(found);
                if stop {
                    return;
                }
                if (cross_background || !node.background) && enter_ok {
                    pending.push(child);
                }
            }
        }
    }

    /// The live ordinary owned work of `owner` (spec §5.5): the live
    /// non-background tasks below it that a walk down reaches without
    /// entering a background task; with `first`, only the first. Candidates
    /// in `overlay` replace committed records; the walk does not enter tasks
    /// in `done`, which have none. Owner chains must be loaded.
    fn owned_live(
        self: &Arc<Self>,
        owner: TaskId,
        overlay: Option<&Overlay>,
        first: bool,
        done: Option<&BTreeSet<TaskId>>,
    ) -> Vec<TaskId> {
        let mut found = Vec::new();
        let links = overlay.map(|overlay| self.links(overlay));
        let enter_fn = done.map(|done| move |id: TaskId| !done.contains(&id));
        let enter_dyn: Option<&dyn Fn(TaskId) -> bool> = enter_fn
            .as_ref()
            .map(|enter| enter as &dyn Fn(TaskId) -> bool);
        self.walk_down_with(
            Node::Task(owner),
            overlay,
            false,
            enter_dyn,
            links.as_ref(),
            &mut |reached| {
                if reached.live.is_some() && !reached.node.background {
                    found.push(reached.id);
                    first
                } else {
                    false
                }
            },
        );
        found
    }

    fn has_owned_live(
        self: &Arc<Self>,
        owner: TaskId,
        overlay: Option<&Overlay>,
        done: Option<&BTreeSet<TaskId>>,
    ) -> bool {
        !self.owned_live(owner, overlay, true, done).is_empty()
    }

    /// [`Self::has_owned_live`] with the overlay's links computed once.
    fn has_owned_live_with(
        self: &Arc<Self>,
        owner: TaskId,
        overlay: Option<&Overlay>,
        done: &BTreeSet<TaskId>,
        round_done: &BTreeSet<TaskId>,
        links: Option<&BTreeMap<Node, BTreeSet<Node>>>,
    ) -> bool {
        let enter = |id: TaskId| !done.contains(&id) && !round_done.contains(&id);
        let mut found = false;
        self.walk_down_with(
            Node::Task(owner),
            overlay,
            false,
            Some(&enter),
            links,
            &mut |reached| {
                if reached.live.is_some() && !reached.node.background {
                    found = true;
                    true
                } else {
                    false
                }
            },
        );
        found
    }

    /// The nearest live owner above `start` with cancellation intent, if any
    /// (upstream `#belowCancelled`). Its `restart` mark is what a cascade
    /// passes on. Nothing cancels, the common case: no walk.
    fn below_cancelled_owner(self: &Arc<Self>, start: Up) -> Option<TaskRecord> {
        if self
            .intent
            .lock()
            .map(|intent| intent.is_empty())
            .unwrap_or(true)
        {
            return None;
        }
        for step in self.above(start, None) {
            match step {
                Step::Unknown => return None,
                Step::Conversation => continue,
                Step::Task(id, node) => {
                    if !self
                        .intent
                        .lock()
                        .map(|intent| intent.contains(&id))
                        .unwrap_or(false)
                    {
                        if node.background {
                            return None;
                        }
                        continue;
                    }
                    let live = self
                        .live
                        .lock()
                        .ok()
                        .and_then(|live| live.get(&id).cloned());
                    return live;
                }
            }
        }
        None
    }

    fn below_cancelled(self: &Arc<Self>, start: Up) -> bool {
        self.below_cancelled_owner(start).is_some()
    }

    /// No live non-background task in the scope that `counts`; one whose
    /// owner edges are not loaded yet counts as inside (upstream `#quiet`).
    fn quiet(
        self: &Arc<Self>,
        conversation_id: Option<ConversationId>,
        counts: impl Fn(&TaskRecord) -> bool,
    ) -> bool {
        // Tasks whose chain is not loaded are not listed below their scope
        // yet; one counts as inside unless its walk up decides otherwise.
        let unloaded: Vec<TaskId> = self
            .unloaded
            .lock()
            .map(|unloaded| unloaded.iter().copied().collect())
            .unwrap_or_default();
        for id in unloaded {
            count_site(5);
            let record = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&id).cloned());
            let Some(record) = record else {
                continue;
            };
            if record.background || !counts(&record) {
                continue;
            }
            // Walks up from the record's owner, as upstream `#inScope`: work
            // below a background owner is outside every ordinary scope.
            if let Some(owner) = record.owner {
                let background = self
                    .node(owner, None)
                    .map(|fields| fields.background)
                    .unwrap_or(true);
                if background {
                    continue;
                }
            }
            if !self.in_conversation_scope(&record, conversation_id, false) {
                return false;
            }
        }
        let starts: Vec<Node> = match conversation_id {
            None => self
                .roots
                .lock()
                .map(|roots| roots.iter().map(|id| Node::Conversation(*id)).collect())
                .unwrap_or_default(),
            Some(id) => vec![Node::Conversation(id)],
        };
        for start in starts {
            for reached in self.walk_down(start, None, false, None) {
                if let Some(live) = &reached.live
                    && !reached.node.background
                    && counts(live)
                {
                    return false;
                }
            }
        }
        true
    }

    /// Whether the scope of `record`'s own conversation reaches `wanted`:
    /// a child task lives in its owner's conversation, so the first
    /// conversation above a task is its own (durable `628d8ab52`), and the
    /// walk continues through owner conversations only. `None` while an
    /// edge is not loaded; such a task counts as inside every scope.
    fn in_conversation_scope(
        self: &Arc<Self>,
        record: &TaskRecord,
        wanted: Option<ConversationId>,
        cross_background: bool,
    ) -> bool {
        let mut conversation = record.conversation_id;
        loop {
            if wanted == Some(conversation) {
                return true;
            }
            let owner = match self.edge(conversation, None) {
                Some(Some(owner)) => owner,
                Some(None) => return wanted.is_none(),
                None => return false,
            };
            let Some(fields) = self.node(owner, None) else {
                return false;
            };
            if fields.background && !cross_background {
                return false;
            }
            conversation = fields.conversation_id;
        }
    }

    /// Whether ordinary traversal from `scope` reaches conversation `id`:
    /// walking up from `id` reaches the scope's conversation, or an ownerless
    /// one, without crossing a background owner, unless `cross_background`
    /// (upstream `#inScope({ kind: "conversation", conversation: id }, scope)`).
    /// `None` while an edge is not loaded.
    fn conversation_in_scope(
        self: &Arc<Self>,
        id: ConversationId,
        scope: ConversationId,
        cross_background: bool,
    ) -> Option<bool> {
        let mut conversation = id;
        loop {
            if conversation == scope {
                return Some(true);
            }
            let owner = match self.edge(conversation, None) {
                Some(Some(owner)) => owner,
                Some(None) => return Some(false),
                None => return None,
            };
            let fields = self.node(owner, None)?;
            if fields.background && !cross_background {
                return Some(false);
            }
            conversation = fields.conversation_id;
        }
    }

    /// Add the conversations above `record` to `scopes`: those whose
    /// idleness a change of it can change. False when an owner edge or owner
    /// task on the way up is not known. A conversation already in `scopes`
    /// has everything above it there too (upstream `#addScopesAbove`).
    fn add_scopes_above(
        self: &Arc<Self>,
        record: &TaskRecord,
        scopes: &mut BTreeSet<ConversationId>,
    ) -> bool {
        // A child task lives in its owner's conversation, so the first
        // conversation above a task is its own: the walk skips the owner
        // chain between, which made a change deep in a long chain cost its
        // depth.
        let mut conversation = record.conversation_id;
        while !scopes.contains(&conversation) {
            scopes.insert(conversation);
            let owner = match self.edge(conversation, None) {
                Some(Some(owner)) => owner,
                Some(None) => return true,
                None => return false,
            };
            let Some(fields) = self.node(owner, None) else {
                return false;
            };
            conversation = fields.conversation_id;
        }
        true
    }

    fn parked(record: &TaskRecord) -> bool {
        matches!(
            record.state,
            TaskState::Sleeping { .. } | TaskState::Waiting { .. } | TaskState::Completing { .. }
        )
    }

    fn idle(self: &Arc<Self>, conversation_id: Option<ConversationId>) -> bool {
        self.quiet(conversation_id, |_| true)
    }

    /// Whether a kept context's conversation is inactive (spec suspendable
    /// §8): idle, or with all its live work parked, which holds no
    /// invocation however long it waits.
    fn inactive(self: &Arc<Self>, conversation_id: ConversationId) -> bool {
        self.quiet(Some(conversation_id), |record| !Self::parked(record))
    }
    /// Arm a background timer for the earliest idle-context expiry. A host
    /// that declines it leaves expiry to the next task change.
    fn schedule_expiry(self: &Arc<Self>) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let retention = self.settings().context_retention_ms as f64;
        let at = self
            .idle_order
            .lock()
            .ok()
            .and_then(|order| order.first().map(|deadline| deadline.0 + retention));
        let mut slot = match self.expiry_timer.lock() {
            Ok(slot) => slot,
            Err(_) => return,
        };
        if slot
            .as_ref()
            .map(|(current, _)| Some(*current) == at)
            .unwrap_or(at.is_none())
        {
            return;
        }
        if let Some((_, disarm)) = slot.take() {
            disarm();
        }
        let Some(at) = at else {
            return;
        };
        let this = Arc::clone(self);
        let callback = Arc::new(move || {
            if let Ok(mut slot) = this.expiry_timer.lock() {
                slot.take();
            }
            let retention = this.settings().context_retention_ms as f64;
            this.expire_contexts((this.now)(), retention);
            this.schedule_expiry();
        });
        let delay = (at - (self.now)()).max(0.0);
        if let Some(disarm) = self.timers.background(callback, delay) {
            *slot = Some((at, disarm));
        }
    }

    // ─── Scheduling ─────────────────────────────────────────────────────────

    fn kick(self: &Arc<Self>) {
        self.schedule_wake();
        self.dirty.store(true, Ordering::SeqCst);
        if self.draining.load(Ordering::SeqCst)
            || !self.enabled.load(Ordering::SeqCst)
            || self.closing.load(Ordering::SeqCst)
        {
            return;
        }
        self.draining.store(true, Ordering::SeqCst);
        let this = Arc::clone(self);
        // Never commit synchronously from a commit or registry listener.
        tokio::spawn(async move {
            this.drain().await;
        });
    }

    async fn drain(self: &Arc<Self>) {
        let result: SessionResult<()> = async {
            while self.dirty.load(Ordering::SeqCst)
                && self.enabled.load(Ordering::SeqCst)
                && !self.closing.load(Ordering::SeqCst)
            {
                self.dirty.store(false, Ordering::SeqCst);
                let reservations = self.reserve().await?;
                for reservation in reservations {
                    self.start(&reservation);
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            self.fail_session(error, None);
        }
        self.draining.store(false, Ordering::SeqCst);
        // A wakeup that arrived during a failed pass still needs its pass.
        if self.dirty.load(Ordering::SeqCst) {
            self.kick();
        }
    }

    fn report_faulted(&self) {
        let faulted = self
            .faulted
            .lock()
            .ok()
            .map(|mut values| {
                let all = std::mem::take(&mut *values);
                let (ready, pending): (Vec<_>, Vec<_>) =
                    all.into_iter().partition(|fault| fault.durable);
                *values = pending;
                ready
            })
            .unwrap_or_default();
        for FaultedTask {
            record, message, ..
        } in faulted
        {
            self.report_error(
                message,
                crate::harness::types::ReportInfo::new(
                    crate::harness::types::ReportKind::TaskFaulted,
                )
                .with_task(crate::harness::types::ReportTask::new(
                    record.id,
                    record.kind,
                    record.conversation_id,
                ))
                .with_reason("restart_limit"),
                None,
            );
        }
    }

    async fn reserve(self: &Arc<Self>) -> SessionResult<Vec<Reservation>> {
        let out: Arc<Mutex<Vec<Reservation>>> = Arc::new(Mutex::new(Vec::new()));
        let this = Arc::clone(self);
        let out_commit = Arc::clone(&out);
        let reserve_id = self.next_fault_reserve.fetch_add(1, Ordering::SeqCst);
        let cleanup = Arc::clone(self);
        // A restart-limit fault is recorded in the commit callback, before
        // storage. Mark it durable from the publication of the terminal task;
        // the actual report stays after the commit (reserve) or after the
        // waiter's terminal publication, as upstream `#reserve` does.
        let listener = Arc::clone(self);
        let mut subscription = ListenerGuard::new(
            self.session
                .subscribe_commits(Arc::new(move |publication, _| {
                    if let Ok(mut values) = listener.faulted.lock() {
                        for fault in values.iter_mut() {
                            if !fault.durable
                                && publication.changes.iter().any(|change| {
                                    matches!(
                                        change,
                                        CommitChange::Table(StorageWrite::Task { value })
                                            if value.id == fault.record.id
                                                && matches!(
                                                    value.state,
                                                    TaskState::Terminal {
                                                        outcome: TaskOutcome::Faulted { .. }
                                                    } | TaskState::Completing {
                                                        outcome: TaskOutcome::Faulted { .. }
                                                    }
                                                )
                                    )
                                })
                            {
                                fault.durable = true;
                            }
                        }
                    }
                })),
            move || {
                if let Ok(mut values) = cleanup.faulted.lock() {
                    values.retain(|fault| fault.durable || fault.reserve_id != reserve_id);
                }
            },
        );
        let result = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    let out = Arc::clone(&out_commit);
                    Box::pin(async move { this.reserve_in(tx, &out, reserve_id).await })
                }),
                &self.context,
                None,
            )
            .await;
        subscription.unsubscribe();
        let reservations = out
            .lock()
            .map(|mut values| std::mem::take(&mut *values))
            .unwrap_or_default();
        match result {
            Ok(()) => {
                self.report_faulted();
                Ok(reservations)
            }
            Err(error) => {
                if let Ok(mut faulted) = self.faulted.lock() {
                    faulted.clear();
                }
                for reservation in reservations {
                    if let Ok(mut map) = self.invocations.lock() {
                        map.remove(&reservation.invocation.task_id);
                    }
                    self.end(&reservation.invocation);
                }
                Err(error)
            }
        }
    }

    async fn reserve_in(
        self: &Arc<Self>,
        tx: &mut Transaction,
        out: &Arc<Mutex<Vec<Reservation>>>,
        reserve_id: u64,
    ) -> SessionResult<()> {
        self.session.wait_for_all_writers().await?;
        if !self.enabled.load(Ordering::SeqCst) || self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.load_scopes(false).await?;
        self.wake_due();
        let now = (self.now)();
        let candidates: Vec<TaskId> = self
            .runnable
            .lock()
            .map(|mut runnable| std::mem::take(&mut *runnable).into_iter().collect())
            .unwrap_or_default();
        let mut snapshot: Option<Arc<dyn RegistrySnapshot>> = None;
        for id in candidates {
            self.candidate_visits.fetch_add(1, Ordering::SeqCst);
            let Some(record) = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&id).cloned())
            else {
                continue;
            };
            let has_invocation = self
                .invocations
                .lock()
                .map(|map| map.contains_key(&record.id))
                .unwrap_or(false);
            if has_invocation || !self.waiting_on(&record).is_empty() {
                continue;
            }
            if matches!(record.state, TaskState::Completing { .. }) {
                continue;
            }
            if self.asleep(&record, now) {
                continue;
            }
            if !record.abort_requested
                && !record.background
                && self.below_cancelled(parent_of(&record))
            {
                self.cascade_pending.store(true, Ordering::SeqCst);
                self.schedule_reconcile();
                continue;
            }
            let mode = if record.abort_requested {
                InvocationMode::Abort
            } else {
                InvocationMode::Run
            };
            if self.restart_limit().limit().is_some_and(|limit| {
                record.restarts.unwrap_or(0) as u64 >= limit
                    && (mode == InvocationMode::Abort || !Self::limits_restarts(&record.kind))
            }) {
                let message = if mode == InvocationMode::Abort {
                    format!(
                        "Abort handler of task {} ({}) was cut off {} times",
                        record.id,
                        record.kind,
                        record.restarts.unwrap_or(0)
                    )
                } else {
                    format!(
                        "Task {} ({}) was cut off {} times without progress",
                        record.id,
                        record.kind,
                        record.restarts.unwrap_or(0)
                    )
                };
                self.terminate(
                    tx,
                    &record,
                    TaskOutcome::Faulted {
                        error: crate::types::TaskOutcomeError {
                            message: message.clone(),
                            detail: Some(serde_json::json!({ "reason": "restart_limit" })),
                        },
                    },
                )
                .await?;
                if let Ok(mut values) = self.faulted.lock() {
                    values.push(FaultedTask {
                        record,
                        message,
                        durable: false,
                        reserve_id,
                    });
                }
                continue;
            }
            let snap = match &snapshot {
                Some(snapshot) => Arc::clone(snapshot),
                None => {
                    let fresh = self.registry.snapshot();
                    snapshot = Some(Arc::clone(&fresh));
                    fresh
                }
            };
            let resolution = self.resolve(&record, &snap);
            match resolution {
                Resolution::Blocked { reason, .. } => {
                    // An abandoned task waits for its definition, so its abort
                    // handler can clean up; only a plain request orphans it.
                    if mode == InvocationMode::Abort && record.abort_reason.is_none() {
                        self.terminate(
                            tx,
                            &record,
                            TaskOutcome::Orphaned {
                                reason: blocked_reason_str(reason).to_string(),
                            },
                        )
                        .await?;
                    }
                    continue;
                }
                Resolution::Ready {
                    task,
                    record: resolved,
                } => {
                    // How a run-mode reservation ends a wait or a sleep (spec
                    // suspendable §2.4): the wake it records, and the signal
                    // memos it marks consumed or expired.
                    let woke = (mode == InvocationMode::Run)
                        .then(|| self.woke(&record, now))
                        .flatten();
                    if *resolved != record || resolved.status() != TaskStatus::Running {
                        tx.set_task(reserved(&resolved, woke.as_ref()))?;
                    }
                    let invocation = self.create_invocation(&record, mode);
                    if let Ok(mut values) = out.lock() {
                        values.push(Reservation {
                            invocation,
                            task,
                            snapshot: Arc::clone(&snap),
                            publication: self.publications.load(Ordering::SeqCst),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn waiting_on(self: &Arc<Self>, record: &TaskRecord) -> Vec<TaskId> {
        if record.abort_requested {
            return self.owned_live(record.id, None, true, None);
        }
        let TaskState::Waiting { on, policy, .. } = &record.state else {
            return Vec::new();
        };
        let live = |id: &TaskId| {
            self.live
                .lock()
                .map(|live| live.contains_key(id))
                .unwrap_or(false)
        };
        // An `any` wait one of whose tasks ended holds the waiter no longer.
        if *policy == JoinPolicy::Any && !on.iter().all(live) {
            return Vec::new();
        }
        on.iter().filter(|id| live(id)).copied().collect()
    }

    /// How a run-mode reservation ends a record's wait or sleep (spec
    /// suspendable §2.4): a wait's wake names the terminal tasks of its `on`
    /// (all of them unless `any`), read as task records; a sleep's, the key
    /// that woke it, consumed, or its deadline, with the keys that hold nothing
    /// expired. `None` for a record that neither waits nor sleeps.
    fn woke(self: &Arc<Self>, record: &TaskRecord, now: f64) -> Option<Woke> {
        match &record.state {
            TaskState::Waiting { on, policy, .. } => {
                let ended = if *policy == JoinPolicy::Any {
                    on.iter()
                        .filter(|id| {
                            self.live
                                .lock()
                                .map(|live| !live.contains_key(id))
                                .unwrap_or(false)
                        })
                        .copied()
                        .collect()
                } else {
                    on.clone()
                };
                Some(Woke {
                    wake: WakeReason::Tasks { ended },
                    memos: JsonObject::new(),
                })
            }
            TaskState::Sleeping { .. } => {
                crate::signals::sleep_wake(&record.state, record.memos.as_ref(), now)
                    .map(|(wake, memos)| Woke { wake, memos })
            }
            _ => None,
        }
    }

    /// A sleeping record that cannot wake yet (`asleep()`), unless a gate wake
    /// runs it before its time.
    fn asleep(self: &Arc<Self>, record: &TaskRecord, now: f64) -> bool {
        asleep(record, now)
            && !self
                .gate_wakes
                .lock()
                .map(|gates| gates.contains(&record.id))
                .unwrap_or(false)
    }

    /// Wake a call parked at a gate, so its gates are asked again; a sleep
    /// whose deadline passed takes the deadline path when reserved (`woke`).
    /// Other records are left alone.
    fn wake_gate(self: &Arc<Self>, record: &TaskRecord) {
        if !crate::harness::tool::gated_call(record) {
            return;
        }
        if let Ok(mut gates) = self.gate_wakes.lock() {
            gates.insert(record.id);
        }
        if let Ok(mut runnable) = self.runnable.lock() {
            runnable.insert(record.id);
        }
    }

    fn wake_due(self: &Arc<Self>) {
        let now = (self.now)();
        let sleeping: Vec<TaskId> = self
            .sleeping
            .lock()
            .map(|sleeping| sleeping.iter().copied().collect())
            .unwrap_or_default();
        for id in sleeping {
            let due = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&id).cloned())
                .is_some_and(|record| !self.asleep(&record, now));
            if due {
                if let Ok(mut sleeping) = self.sleeping.lock() {
                    sleeping.remove(&id);
                }
                if let Ok(mut runnable) = self.runnable.lock() {
                    runnable.insert(id);
                }
            }
        }
    }

    fn resolve(
        self: &Arc<Self>,
        record: &TaskRecord,
        snapshot: &Arc<dyn RegistrySnapshot>,
    ) -> Resolution {
        let fit = self.fit(record, snapshot.task(&record.kind));
        match fit {
            Fit::Blocked { reason, .. } => Resolution::Blocked { reason },
            Fit::Ready { task, migrates } => {
                if !migrates {
                    return Resolution::Ready {
                        task,
                        record: Box::new(record.clone()),
                    };
                }
                let checkpoint = record_checkpoint(record);
                match task.migrate(record.input.clone(), checkpoint, record.version) {
                    Some(Migration { input, checkpoint }) => {
                        let mut migrated = record.clone();
                        migrated.version = task.version();
                        migrated.input = input;
                        migrated.state = TaskState::Pending {
                            checkpoint,
                            wake: record.state.wake().cloned(),
                        };
                        Resolution::Ready {
                            task,
                            record: Box::new(migrated),
                        }
                    }
                    None => {
                        let message = format!(
                            "Task {} version {} has no migration from {}",
                            record.kind,
                            task.version(),
                            record.version
                        );
                        if let Ok(mut map) = self.failed_migrations.lock() {
                            map.insert(record.id, (Arc::clone(&task), message.clone()));
                        }
                        self.report_error(
                            message.clone(),
                            crate::harness::types::ReportInfo::new(
                                crate::harness::types::ReportKind::MigrationFailed,
                            )
                            .with_task(
                                crate::harness::types::ReportTask::new(
                                    record.id,
                                    record.kind.clone(),
                                    record.conversation_id,
                                ),
                            ),
                            None,
                        );
                        // Blocked now without a commit: the graph and the host's
                        // wake must hear it after this line releases.
                        let notifier = Arc::clone(self);
                        tokio::spawn(async move {
                            notifier.notify_blocked();
                        });
                        Resolution::Blocked {
                            reason: BlockedReason::MigrationFailed,
                        }
                    }
                }
            }
        }
    }

    fn fit(self: &Arc<Self>, record: &TaskRecord, task: Option<AnyTask>) -> Fit {
        self.fit_subject(record.id, record.version, task)
    }

    fn fit_subject(&self, id: TaskId, record_version: u64, task: Option<AnyTask>) -> Fit {
        let Some(task) = task else {
            return Fit::Blocked {
                reason: BlockedReason::MissingTask,
                error: None,
            };
        };
        let version = task.version();
        if version == record_version {
            return Fit::Ready {
                task,
                migrates: false,
            };
        }
        if version < record_version {
            return Fit::Blocked {
                reason: BlockedReason::TaskTooOld,
                error: None,
            };
        }
        let failed = self
            .failed_migrations
            .lock()
            .ok()
            .and_then(|map| map.get(&id).cloned());
        if let Some((failed_task, error)) = failed
            && Arc::ptr_eq(&failed_task, &task)
        {
            return Fit::Blocked {
                reason: BlockedReason::MigrationFailed,
                error: Some(error),
            };
        }
        Fit::Ready {
            task,
            migrates: true,
        }
    }

    fn create_invocation(
        self: &Arc<Self>,
        record: &TaskRecord,
        mode: InvocationMode,
    ) -> Arc<Invocation> {
        let controller = CancellationToken::new();
        let context = crate::chord::context::with_context_value(
            &crate::chord::context::TELEMETRY_CONTEXT_KEY,
            self.telemetry.clone(),
            &with_abort_signal(controller.clone(), &self.context),
        );
        let (done_tx, _done_rx) = tokio::sync::watch::channel(false);
        let links = if record.started_at.is_none() {
            Some(record.links.clone())
        } else {
            None
        };
        let invocation = Arc::new(Invocation {
            task_id: record.id,
            kind: record.kind.clone(),
            conversation_id: record.conversation_id,
            mode,
            trace: record.trace.clone(),
            links,
            terminal_outcome: Mutex::new(None),
            fault: Mutex::new(None),
            controller,
            context,
            watches: Mutex::new(Vec::new()),
            timers: Mutex::new(Vec::new()),
            next_timer_id: AtomicU64::new(1),
            ended: AtomicBool::new(false),
            done_tx,
            notify: Notify::new(),
        });
        if let Ok(mut map) = self.invocations.lock() {
            map.insert(record.id, Arc::clone(&invocation));
        }
        if let Ok(mut runnable) = self.runnable.lock() {
            runnable.remove(&record.id);
        }
        invocation
    }

    fn start(self: &Arc<Self>, reservation: &Reservation) {
        let this = Arc::clone(self);
        let reservation = reservation.clone();
        tokio::spawn(async move {
            let invocation = Arc::clone(&reservation.invocation);
            let outcome = if reservation.invocation.mode == InvocationMode::Run {
                this.run(&reservation).await
            } else {
                this.run_abort(&reservation).await
            };
            if let Err(error) = outcome {
                this.report_error(
                    error.to_string(),
                    crate::harness::types::ReportInfo::new(
                        crate::harness::types::ReportKind::TaskError,
                    ),
                    None,
                );
            }
            this.end(&invocation);
            invocation.finish();
            this.kick();
        });
    }

    async fn run(self: &Arc<Self>, reservation: &Reservation) -> SessionResult<()> {
        let invocation = Arc::clone(&reservation.invocation);
        let task = Arc::clone(&reservation.task);
        let snapshot_cell = Arc::new(Mutex::new(Arc::clone(&reservation.snapshot)));
        let reported: Arc<Mutex<Option<Option<AnyTask>>>> = Arc::new(Mutex::new(None));
        let publication = Arc::new(AtomicU64::new(reservation.publication));
        let initial = Decider::Run {
            previous: None,
            task: Arc::clone(&task),
            snapshot: Arc::clone(&snapshot_cell),
            publication: Arc::clone(&publication),
            reported: Arc::clone(&reported),
        };
        let mut current = self.step(&invocation, initial, &invocation.context).await?;
        while let Some(ready) = current {
            // Close may seal between the decision and dispatch.
            if self.closing.load(Ordering::SeqCst) {
                return Ok(());
            }
            let phase = ready.phase().unwrap_or("").to_string();
            let checkpoint = ready.checkpoint().cloned().unwrap_or(JsonValue::Null);
            let span = self.phase_span(&invocation, &ready);
            let phase_context = crate::chord::context::with_context_value(
                &crate::chord::context::TELEMETRY_CONTEXT_KEY,
                span.context(),
                &invocation.context,
            );
            let runtime = InvocationRuntime {
                inner: Arc::clone(self),
                invocation: Arc::clone(&invocation),
                context: phase_context.clone(),
                snapshot: Arc::clone(&snapshot_cell),
                agent: Arc::new(tokio::sync::OnceCell::new()),
            };
            let started = (self.now)();
            let outcome = task
                .run_phase(&phase, ready.clone(), &runtime, &phase_context)
                .await;
            let previous = PhaseResult {
                checkpoint,
                phase: phase.clone(),
                failure: outcome.as_ref().err().map(|error| error.to_string()),
            };
            let decider = Decider::Run {
                previous: Some(previous.clone()),
                task: Arc::clone(&task),
                snapshot: Arc::clone(&snapshot_cell),
                publication: Arc::clone(&publication),
                reported: Arc::clone(&reported),
            };
            let next = self.step(&invocation, decider, &phase_context).await;
            let terminal = self.phase_outcome(
                &invocation,
                next.as_ref().ok().and_then(|next| next.as_ref()),
            );
            span.context().record_metric(
                "pi.durable.phase.duration",
                ((self.now)() - started).max(0.0),
                serde_json::json!({
                    "task": task.name(),
                    "phase": phase,
                    "outcome": terminal,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            );
            if let Some(failure) = self.phase_status_error(&invocation, Some(&previous)) {
                span.set_status("error", Some(&failure));
            }
            span.end(
                serde_json::json!({ "outcome": terminal })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            // A failed commit or a failed Session also ends the phase: the span
            // and its metric carry the outcome before the error returns.
            current = next?;
        }
        // A gate's sleep committed under a snapshot the registry has since
        // replaced: the phase could not take a fresh one, so it is woken as a
        // publication would have woken it.
        // The guard is released before `kick()`, whose wake snapshot locks `live`.
        let record = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.get(&invocation.task_id).cloned());
        if self.publications.load(Ordering::SeqCst) != publication.load(Ordering::SeqCst)
            && let Some(record) = record
        {
            self.wake_gate(&record);
            self.kick();
        }
        Ok(())
    }

    /// A phase invocation's span, with its stored parent, first-invocation
    /// links, and `resumed` marker.
    fn phase_span(&self, invocation: &Invocation, task: &RunningTask) -> TelemetrySpan {
        let parent = invocation
            .trace
            .as_ref()
            .map(|carrier| self.telemetry.extract(carrier))
            .unwrap_or_else(|| self.telemetry.clone());
        let links = invocation.links.clone().unwrap_or_default();
        let resumed = self
            .resumed
            .lock()
            .map(|mut resumed| resumed.remove(&invocation.task_id))
            .unwrap_or(false);
        let checkpoint = task.checkpoint().cloned().unwrap_or(JsonValue::Null);
        let mut attributes = serde_json::json!({
            "task.id": invocation.task_id.get(),
            "task.name": task.kind(),
            "phase": task.phase().unwrap_or(""),
            "kind": if invocation.mode == InvocationMode::Abort { "abort" } else { "run" },
            "resumed": resumed,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if let Some(attempt) = checkpoint.get("attempt").and_then(JsonValue::as_u64) {
            attributes.insert("attempt".to_string(), JsonValue::from(attempt));
        }
        parent.start_span("pi.durable.phase", attributes, links)
    }

    fn committed_outcome(&self, invocation: &Invocation) -> Option<TaskOutcome> {
        self.live
            .lock()
            .ok()
            .and_then(|live| live.get(&invocation.task_id).cloned())
            .and_then(|record| match record.state {
                TaskState::Completing { outcome } | TaskState::Terminal { outcome } => {
                    Some(outcome)
                }
                _ => None,
            })
    }

    /// The end outcome of a finished phase, from the scheduler's fault or the
    /// committed record, then the next state (upstream `#phase` finally).
    fn phase_outcome(&self, invocation: &Invocation, next: Option<&RunningTask>) -> String {
        if let Some(outcome) = invocation
            .fault
            .lock()
            .ok()
            .and_then(|outcome| outcome.clone())
            .or_else(|| {
                invocation
                    .terminal_outcome
                    .lock()
                    .ok()
                    .and_then(|outcome| outcome.clone())
            })
            .or_else(|| self.committed_outcome(invocation))
        {
            return match outcome {
                TaskOutcome::Completed { .. } => "done".to_string(),
                TaskOutcome::Aborted { .. } => "aborted".to_string(),
                TaskOutcome::Failed { .. }
                | TaskOutcome::Orphaned { .. }
                | TaskOutcome::Faulted { .. } => "faulted".to_string(),
            };
        }
        if let Some(next) = next {
            return format!("next={}", next.phase().unwrap_or(""));
        }
        let record = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.get(&invocation.task_id).cloned());
        match record.as_ref().map(|record| record.status()) {
            Some(TaskStatus::Waiting) => "waiting".to_string(),
            Some(TaskStatus::Sleeping) => "sleeping".to_string(),
            _ if invocation.ended.load(Ordering::SeqCst) || self.closing.load(Ordering::SeqCst) => {
                "aborted".to_string()
            }
            Some(_) => match record
                .as_ref()
                .and_then(|record| record_checkpoint(record).get("phase").cloned())
                .and_then(|phase| phase.as_str().map(str::to_string))
            {
                Some(phase) => format!("next={phase}"),
                None => "done".to_string(),
            },
            None => "done".to_string(),
        }
    }

    /// The phase-span error message for a terminal or thrown outcome.
    fn phase_status_error(
        &self,
        invocation: &Invocation,
        previous: Option<&PhaseResult>,
    ) -> Option<String> {
        if let Some(outcome) = invocation
            .fault
            .lock()
            .ok()
            .and_then(|outcome| outcome.clone())
            .or_else(|| {
                invocation
                    .terminal_outcome
                    .lock()
                    .ok()
                    .and_then(|outcome| outcome.clone())
            })
            .or_else(|| self.committed_outcome(invocation))
        {
            match outcome {
                TaskOutcome::Completed { .. } | TaskOutcome::Aborted { .. } => return None,
                TaskOutcome::Failed { error, .. } | TaskOutcome::Faulted { error } => {
                    return Some(error.message);
                }
                TaskOutcome::Orphaned { reason } => return Some(reason),
            }
        }
        if invocation.ended.load(Ordering::SeqCst) || self.closing.load(Ordering::SeqCst) {
            return None;
        }
        previous.and_then(|previous| previous.failure.clone())
    }

    async fn run_abort(self: &Arc<Self>, reservation: &Reservation) -> SessionResult<()> {
        let invocation = &reservation.invocation;
        if self.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let current = self
            .live
            .lock()
            .ok()
            .and_then(|live| live.get(&invocation.task_id).cloned())
            .filter(|record| record.status() == TaskStatus::Running)
            .map(RunningTask::new);
        let Some(current) = current else {
            return Ok(());
        };
        let span = self.phase_span(invocation, &current);
        let phase_context = crate::chord::context::with_context_value(
            &crate::chord::context::TELEMETRY_CONTEXT_KEY,
            span.context(),
            &invocation.context,
        );
        let runtime = InvocationRuntime {
            inner: Arc::clone(self),
            invocation: Arc::clone(invocation),
            context: phase_context.clone(),
            snapshot: Arc::new(Mutex::new(Arc::clone(&reservation.snapshot))),
            agent: Arc::new(tokio::sync::OnceCell::new()),
        };
        let started = (self.now)();
        let failure = reservation
            .task
            .abort(current.clone(), &runtime, &phase_context)
            .await
            .err()
            .map(|error| error.to_string());
        let next = self
            .step(
                invocation,
                Decider::Abort {
                    failure: failure.clone(),
                },
                &phase_context,
            )
            .await;
        let outcome = self.phase_outcome(
            invocation,
            next.as_ref().ok().and_then(|next| next.as_ref()),
        );
        // An abort phase counts like a run phase: the histogram must not lose
        // cancels and restarts (upstream `#phase` wraps both).
        span.context().record_metric(
            "pi.durable.phase.duration",
            ((self.now)() - started).max(0.0),
            serde_json::json!({
                "task": reservation.task.name(),
                "phase": current.phase().unwrap_or(""),
                "outcome": outcome,
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        if let Some(failure) = self.phase_status_error(invocation, None) {
            span.set_status("error", Some(&failure));
        }
        span.end(
            serde_json::json!({ "outcome": outcome })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
        next?;
        Ok(())
    }

    fn decide(
        self: &Arc<Self>,
        decider: &Decider,
        tx: &mut Transaction,
        current: &RunningTask,
        context: &Context,
    ) -> SessionResult<Decision> {
        match decider {
            Decider::Abort { failure } => {
                let message = failure.clone().unwrap_or_else(|| {
                    format!(
                        "Abort handler of task {} returned without a terminal outcome",
                        current.id()
                    )
                });
                Ok(Decision::Fault(message))
            }
            Decider::Run {
                previous,
                task,
                snapshot,
                publication,
                reported,
            } => {
                if current.record.abort_requested {
                    return Ok(Decision::End);
                }
                let Some(previous) = previous else {
                    return Ok(Decision::Continue);
                };
                if let Some(failure) = &previous.failure {
                    return Ok(Decision::Fault(failure.clone()));
                }
                let checkpoint = current.checkpoint().cloned().unwrap_or(JsonValue::Null);
                if json_equal(&checkpoint, &previous.checkpoint) {
                    return Ok(Decision::Fault(format!(
                        "Task {} phase {} returned without durable progress",
                        current.kind(),
                        previous.phase
                    )));
                }
                let next_snapshot = self.registry.snapshot();
                if let Ok(mut slot) = snapshot.lock() {
                    *slot = Arc::clone(&next_snapshot);
                }
                publication.store(self.publications.load(Ordering::SeqCst), Ordering::SeqCst);
                let next = next_snapshot.task(current.kind());
                let same = next
                    .as_ref()
                    .map(|next| Arc::ptr_eq(next, task))
                    .unwrap_or(false);
                if !same {
                    if let Some(next) = &next
                        && can_reserve(next, &current.record)
                    {
                        let pending = with_state(
                            &current.record,
                            pending_again(&current.record, &current.record.state),
                        );
                        tx.set_task(pending)?;
                        return Ok(Decision::End);
                    }
                    let already = {
                        let reported = reported.lock().map_err(|_| {
                            SessionError::message("scheduler report state poisoned")
                        })?;
                        match &*reported {
                            None => false,
                            Some(Some(previous)) => next
                                .as_ref()
                                .is_some_and(|next| Arc::ptr_eq(previous, next)),
                            Some(None) => next.is_none(),
                        }
                    };
                    if !already {
                        if let Ok(mut reported) = reported.lock() {
                            *reported = Some(next.clone());
                        }
                        let cause = if next.is_none() {
                            "missing_task"
                        } else {
                            "task_too_old"
                        };
                        self.report_error(
                            format!(
                                "Task {} keeps running under its old {} definition ({cause})",
                                current.id(),
                                current.kind()
                            ),
                            crate::harness::types::ReportInfo::new(
                                crate::harness::types::ReportKind::TaskOutdated,
                            )
                            .with_task(crate::harness::types::ReportTask::new(
                                current.id(),
                                current.kind().to_string(),
                                current.record.conversation_id,
                            ))
                            .with_reason(cause),
                            Some(context),
                        );
                    }
                }
                Ok(Decision::Continue)
            }
        }
    }

    async fn step(
        self: &Arc<Self>,
        invocation: &Arc<Invocation>,
        decider: Decider,
        context: &Context,
    ) -> SessionResult<Option<RunningTask>> {
        let this = Arc::clone(self);
        let inv = Arc::clone(invocation);
        let telemetry_context = context.clone();
        let result: SessionResult<Option<RunningTask>> = self
            .session
            .commit_with(
                commit_fn(move |tx| {
                    let this = Arc::clone(&this);
                    let inv = Arc::clone(&inv);
                    let decider = decider.clone();
                    let telemetry_context = telemetry_context.clone();
                    Box::pin(async move {
                        this.session.wait_for_all_writers().await?;
                        let found = this
                            .live
                            .lock()
                            .ok()
                            .and_then(|live| live.get(&inv.task_id).cloned());
                        let current = found
                            .filter(|record| record.status() == TaskStatus::Running)
                            .map(RunningTask::new);
                        let decision = match &current {
                            Some(current) if !this.closing.load(Ordering::SeqCst) => {
                                this.decide(&decider, tx, current, &telemetry_context)?
                            }
                            _ => Decision::End,
                        };
                        if matches!(decision, Decision::Continue) {
                            return Ok(current);
                        }
                        this.end(&inv);
                        if let Decision::Fault(message) = decision
                            && let Some(current) = &current
                        {
                            this.report_error(
                                message.clone(),
                                crate::harness::types::ReportInfo::new(
                                    crate::harness::types::ReportKind::TaskFaulted,
                                )
                                .with_task(crate::harness::types::ReportTask::new(
                                    current.id(),
                                    current.kind().to_string(),
                                    current.record.conversation_id,
                                ))
                                .with_reason("threw"),
                                Some(&telemetry_context),
                            );
                            let outcome = TaskOutcome::Faulted {
                                error: TaskOutcomeError {
                                    message,
                                    detail: None,
                                },
                            };
                            if let Ok(mut slot) = inv.fault.lock() {
                                *slot = Some(outcome.clone());
                            }
                            this.terminate(tx, &current.record, outcome).await?;
                        }
                        Ok(None)
                    })
                }),
                &crate::chord::context::without_abort_signal(context),
                None,
            )
            .await;
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if let Ok(mut slot) = invocation.terminal_outcome.lock() {
                    *slot = None;
                }
                self.end(invocation);
                self.fail_session(error, Some(context));
                Ok(None)
            }
        }
    }

    async fn terminate(
        self: &Arc<Self>,
        tx: &mut Transaction,
        record: &TaskRecord,
        outcome: TaskOutcome,
    ) -> SessionResult<()> {
        self.load_scopes(false).await?;
        let overlay = overlay_of(tx);
        if self.has_owned_live(record.id, Some(&overlay), None) {
            tx.set_task(with_state(
                record,
                TaskState::Completing {
                    outcome: outcome.clone(),
                },
            ))?;
            return Ok(());
        }
        tx.set_task(with_state(
            record,
            TaskState::Terminal {
                outcome: outcome.clone(),
            },
        ))?;
        if let Some(scheduler_outcome) = scheduler_outcome(&outcome) {
            settle_scheduler_outcome(tx, record, &scheduler_outcome).await?;
        }
        Ok(())
    }

    async fn commit_state(
        self: &Arc<Self>,
        tx: &mut Transaction,
        invocation: &Arc<Invocation>,
        current: &RunningTask,
        next: NextTaskState,
    ) -> SessionResult<()> {
        if let NextTaskState::Terminal { outcome } = &next
            && let Ok(mut slot) = invocation.terminal_outcome.lock()
        {
            *slot = Some(outcome.clone());
        }
        if let NextTaskState::Waiting { on, policy, .. } = &next {
            self.validate_wait(tx, invocation, current, on, *policy)
                .await?;
        }
        if let NextTaskState::Sleeping {
            checkpoint,
            until,
            signals,
        } = &next
        {
            validate_sleep(
                invocation,
                &current.record,
                &TaskState::Sleeping {
                    checkpoint: checkpoint.clone(),
                    until: *until,
                    signals: signals.clone(),
                },
            )?;
        }
        if let NextTaskState::Terminal { outcome } = &next {
            let overlay = overlay_of(tx);
            self.load_scopes(false).await?;
            let candidates: Vec<TaskRecord> = overlay.tasks.values().cloned().collect();
            for record in candidates {
                self.load_chain(parent_of(&record), Some(&overlay)).await?;
            }
            if self.has_owned_live(current.id(), Some(&overlay), None) {
                tx.set_task(with_state(
                    &progressed(&current.record),
                    TaskState::Completing {
                        outcome: outcome.clone(),
                    },
                ))?;
                return Ok(());
            }
        }
        let state = match next {
            NextTaskState::Running { checkpoint, .. } => TaskState::Running {
                checkpoint,
                wake: None,
            },
            NextTaskState::Waiting {
                checkpoint,
                on,
                policy,
            } => TaskState::Waiting {
                checkpoint,
                on,
                policy,
            },
            NextTaskState::Sleeping {
                checkpoint,
                until,
                signals,
            } => TaskState::Sleeping {
                checkpoint,
                until,
                signals,
            },
            NextTaskState::Terminal { outcome } => TaskState::Terminal { outcome },
        };
        // A committed state that differs from the current one is progress: the
        // restart count starts over. The same checkpoint committed again, as
        // intent before an effect, is not, and keeps the wake; any other state
        // drops it.
        let same = serde_json::to_value(current.record.state.without_wake()).ok()
            == serde_json::to_value(state.clone()).ok();
        let state = if same {
            current.record.state.clone()
        } else {
            state
        };
        let base = if same {
            current.record.clone()
        } else {
            progressed(&current.record)
        };
        tx.set_task(with_state(&base, state))?;
        Ok(())
    }

    async fn validate_wait(
        self: &Arc<Self>,
        tx: &Transaction,
        invocation: &Arc<Invocation>,
        current: &RunningTask,
        on: &[TaskId],
        policy: JoinPolicy,
    ) -> SessionResult<()> {
        if invocation.mode == InvocationMode::Abort {
            return Err(SessionError::message(format!(
                "Abort handler of task {} cannot wait",
                current.id()
            )));
        }
        let overlay = overlay_of(tx);
        self.load_chain(parent_of(&current.record), Some(&overlay))
            .await?;
        let mut owners: BTreeSet<TaskId> = BTreeSet::new();
        for step in self.above(parent_of(&current.record), Some(&overlay)) {
            if let Step::Task(id, _) = step {
                owners.insert(id);
            }
        }
        for id in on {
            if *id == current.id() || owners.contains(id) {
                return Err(SessionError::message(format!(
                    "Task {} cannot wait on itself or its owner {}",
                    current.id(),
                    id
                )));
            }
            let member = overlay
                .tasks
                .get(id)
                .cloned()
                .or_else(|| self.live.lock().ok().and_then(|live| live.get(id).cloned()));
            let member = match member {
                Some(member) => Some(member),
                None => self
                    .storage
                    .task(*id, &self.context)
                    .await?
                    .map(|record| (*record).clone()),
            };
            let Some(member) = member else {
                return Err(SessionError::message(format!("Task {id} does not exist")));
            };
            if policy == JoinPolicy::FailFast && member.owner != Some(current.id()) {
                return Err(SessionError::message(format!(
                    "Task {} can wait failFast only on tasks it owns; {} is not one",
                    current.id(),
                    id
                )));
            }
        }
        Ok(())
    }

    fn end(self: &Arc<Self>, invocation: &Arc<Invocation>) {
        if invocation.ended.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut map) = self.invocations.lock() {
            let remove = map
                .get(&invocation.task_id)
                .map(|current| Arc::ptr_eq(current, invocation))
                .unwrap_or(false);
            if remove {
                map.remove(&invocation.task_id);
            }
        }
        if let Ok(mut gates) = self.gate_wakes.lock() {
            gates.remove(&invocation.task_id);
        }
        if let Ok(mut watches) = invocation.watches.lock() {
            for watch in watches.drain(..) {
                watch.cancel();
            }
        }
        let timers = invocation
            .timers
            .lock()
            .map(|mut timers| std::mem::take(&mut *timers))
            .unwrap_or_default();
        for (_, disarm) in timers {
            disarm();
        }
        invocation.controller.cancel();
        let ready = self
            .live
            .lock()
            .ok()
            .is_some_and(|live| live.contains_key(&invocation.task_id));
        if ready && let Ok(mut runnable) = self.runnable.lock() {
            runnable.insert(invocation.task_id);
        }
    }

    // ─── Inspection ─────────────────────────────────────────────────────────

    async fn inspect(
        self: &Arc<Self>,
        snapshot: Arc<dyn RegistrySnapshot>,
    ) -> SessionResult<(Scheduling, Vec<TaskInspection>)> {
        self.load_scopes(false).await?;
        let records: Vec<TaskRecord> = self
            .live
            .lock()
            .map(|live| live.values().cloned().collect())
            .unwrap_or_default();
        let mut tasks = Vec::new();
        for record in records {
            let state = self.inspect_task(&record, &snapshot);
            tasks.push(TaskInspection { record, state });
        }
        let scheduling = if self.closing.load(Ordering::SeqCst) {
            Scheduling::Closing
        } else if self.enabled.load(Ordering::SeqCst) {
            Scheduling::Running
        } else {
            Scheduling::Paused
        };
        Ok((scheduling, tasks))
    }

    fn inspect_task(
        self: &Arc<Self>,
        record: &TaskRecord,
        snapshot: &Arc<dyn RegistrySnapshot>,
    ) -> TaskInspectionState {
        let running = self
            .invocations
            .lock()
            .map(|map| map.contains_key(&record.id))
            .unwrap_or(false);
        if running {
            return TaskInspectionState::Running;
        }
        if matches!(record.state, TaskState::Completing { .. }) {
            return TaskInspectionState::Completing;
        }
        let on = self.waiting_on(record);
        if !on.is_empty() {
            return TaskInspectionState::Waiting { on };
        }
        if self.asleep(record, (self.now)()) {
            return TaskInspectionState::Sleeping {
                until: match &record.state {
                    TaskState::Sleeping { until, .. } => *until,
                    _ => None,
                },
            };
        }
        match self.fit(record, snapshot.task(&record.kind)) {
            Fit::Blocked { reason, error } => TaskInspectionState::Blocked { reason, error },
            Fit::Ready { task, migrates } => {
                if migrates && !task.has_migration() {
                    TaskInspectionState::Blocked {
                        reason: BlockedReason::MigrationFailed,
                        error: Some(format!(
                            "Task {} version {} has no migration from {}",
                            record.kind,
                            task.version(),
                            record.version
                        )),
                    }
                } else {
                    TaskInspectionState::Pending { migrates }
                }
            }
        }
    }

    // ─── Task creation ──────────────────────────────────────────────────────

    async fn start_run(
        self: &Arc<Self>,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        live: &DocDraft,
        inputs: Vec<SubmissionId>,
        first: Option<EntryId>,
    ) -> SessionResult<()> {
        let snapshot = self.registry.snapshot();
        let (version, checkpoint) = match snapshot.task(GENERATION_TASK_NAME) {
            Some(definition) => (definition.version(), definition.initial()),
            None => (1, serde_json::json!({ "phase": "prepare", "attempt": 1 })),
        };
        let (trace, links) = tx.task_trace(&inputs).await?;
        let task_id = tx
            .create_task(TaskCreate {
                kind: GENERATION_TASK_NAME.to_string(),
                version,
                input: JsonValue::Object(JsonObject::new()),
                checkpoint,
                ownership: TaskOwnership::Conversation(conversation_id),
                conversation_id: Some(conversation_id),
                background: false,
                abandon_on_restart: false,
                trace,
                links,
            })
            .await?;
        let mut state: LiveState = read_state(live)?;
        state.run = Some(LiveRun {
            task_id,
            inputs,
            first,
            ..Default::default()
        });
        state.run_failure = None;
        write_state(live, &state)
    }

    async fn compact(
        self: &Arc<Self>,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        instructions: Option<String>,
    ) -> SessionResult<TaskId> {
        let snapshot = self.registry.snapshot();
        let (version, checkpoint) = match snapshot.task(COMPACTION_TASK_NAME) {
            Some(definition) => (definition.version(), definition.initial()),
            None => (1, serde_json::json!({ "phase": "prepare" })),
        };
        let input = match instructions {
            Some(instructions) => {
                serde_json::json!({ "reason": "manual", "instructions": instructions })
            }
            None => serde_json::json!({ "reason": "manual" }),
        };
        tx.create_task(TaskCreate {
            kind: COMPACTION_TASK_NAME.to_string(),
            version,
            input,
            checkpoint,
            ownership: TaskOwnership::Conversation(conversation_id),
            conversation_id: Some(conversation_id),
            background: false,
            abandon_on_restart: false,
            trace: Default::default(),
            links: Vec::new(),
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// Runtime façade
// ---------------------------------------------------------------------------

/// Document reader handed to an environment factory.
struct SchedulerDocumentReader {
    session: Arc<SessionImpl>,
}

#[async_trait]
impl DocumentReader for SchedulerDocumentReader {
    async fn snapshot(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> SessionResult<Option<JsonObject>> {
        self.session.snapshot(token, owner, context).await
    }
}

/// Operations of one task invocation (upstream `#runtime`).
#[derive(Clone)]
struct InvocationRuntime {
    inner: Arc<SchedulerInner>,
    invocation: Arc<Invocation>,
    /// Context of the phase this runtime runs: task-level reports and agent
    /// resolution land on its telemetry span (upstream replaces
    /// `invocation.context` for the phase).
    context: Context,
    snapshot: Arc<Mutex<Arc<dyn RegistrySnapshot>>>,
    /// Shared so a clone (the owned handle for spawned progress commits)
    /// resolves the agent once per invocation.
    agent: Arc<tokio::sync::OnceCell<Result<Agent, String>>>,
}

/// The boxed change `gated` commits with.
type GatedFn<T> = dyn for<'a> Fn(
        &'a mut Transaction,
        RunningTask,
    ) -> crate::harness::types::BoxFuture<'a, SessionResult<T>>
    + Send
    + Sync;

impl InvocationRuntime {
    fn ensure_open(&self) -> SessionResult<()> {
        if self.invocation.ended.load(Ordering::SeqCst) {
            Err(ended_error(self.invocation.task_id))
        } else {
            Ok(())
        }
    }

    fn current_snapshot(&self) -> Arc<dyn RegistrySnapshot> {
        self.snapshot
            .lock()
            .map(|slot| Arc::clone(&slot))
            .unwrap_or_else(|_| self.inner.registry.snapshot())
    }

    /// Commit after rereading the task on the line and gating the invocation.
    async fn gated<T: Send + 'static>(
        &self,
        change: Arc<GatedFn<T>>,
        context: &Context,
    ) -> SessionResult<T> {
        self.gated_with_options(change, context, crate::session::CommitOptions::default())
            .await
    }

    async fn gated_with_options<T: Send + 'static>(
        &self,
        change: Arc<GatedFn<T>>,
        context: &Context,
        options: crate::session::CommitOptions,
    ) -> SessionResult<T> {
        self.ensure_open()?;
        let inner = Arc::clone(&self.inner);
        let invocation = Arc::clone(&self.invocation);
        let conversation_id = invocation.conversation_id;
        let task_id = invocation.task_id;
        let session = Arc::clone(&inner.session);
        session
            .commit_with_options(
                commit_fn(move |tx| {
                    let inner = Arc::clone(&inner);
                    let invocation = Arc::clone(&invocation);
                    let change = Arc::clone(&change);
                    Box::pin(async move {
                        inner.session.wait_for_all_writers().await?;
                        if invocation.ended.load(Ordering::SeqCst) {
                            return Err(ended_error(invocation.task_id));
                        }
                        if inner.closing.load(Ordering::SeqCst) {
                            return Err(SessionError::Closed);
                        }
                        let found = inner
                            .live
                            .lock()
                            .ok()
                            .and_then(|live| live.get(&invocation.task_id).cloned());
                        let Some(found) = found else {
                            return Err(SessionError::message(format!(
                                "Task {} is terminal",
                                invocation.task_id
                            )));
                        };
                        if found.status() != TaskStatus::Running {
                            return Err(SessionError::message(format!(
                                "Task {} is {}",
                                invocation.task_id,
                                found.status().as_str()
                            )));
                        }
                        if invocation.mode == InvocationMode::Run && found.abort_requested {
                            return Err(SessionError::message(format!(
                                "Task {} has a durable abort mark",
                                invocation.task_id
                            )));
                        }
                        let current = RunningTask::new(found);
                        change(tx, current).await
                    })
                }),
                context,
                Some(TransactionScope {
                    conversation_id: Some(conversation_id),
                    task_id: Some(task_id),
                }),
                options,
            )
            .await
    }
}

#[async_trait]
impl TaskRuntime for InvocationRuntime {
    fn task_id(&self) -> TaskId {
        self.invocation.task_id
    }

    fn conversation_id(&self) -> ConversationId {
        self.invocation.conversation_id
    }

    fn signal(&self) -> CancellationToken {
        self.invocation.controller.clone()
    }

    fn close_signal(&self) -> CancellationToken {
        self.inner.closed.clone()
    }

    fn registry(&self) -> Arc<dyn RegistrySnapshot> {
        self.current_snapshot()
    }

    fn models(&self) -> Models {
        self.inner.models.current()
    }

    fn settings(&self) -> Settings {
        self.inner.settings()
    }

    async fn agent(&self, context: &Context) -> SessionResult<Agent> {
        self.ensure_open()?;
        let conversation_id = self.invocation.conversation_id;
        let invocation_context = self.context.clone();
        let snapshot = self.current_snapshot();
        let inner = Arc::clone(&self.inner);
        let cell = Arc::clone(&self.agent);
        let future = cell.get_or_init(|| async move {
            inner
                .resolve_agent(conversation_id, snapshot, &invocation_context)
                .await
                .map_err(|error| error.to_string())
        });
        match await_with_context(future, context).await {
            Ok(Ok(agent)) => Ok(agent.clone()),
            Ok(Err(message)) => Err(SessionError::message(message)),
            Err(_) => Err(SessionError::Aborted),
        }
    }

    async fn env(&self, context: &Context) -> SessionResult<Option<Arc<dyn ExecutionEnv>>> {
        self.ensure_open()?;
        self.inner
            .build_env(self.invocation.conversation_id, context)
            .await
    }

    async fn commit(&self, change: TaskCommitFn, context: &Context) -> SessionResult<()> {
        self.commit_with_options(change, context, crate::session::CommitOptions::default())
            .await
    }

    async fn commit_with_options(
        &self,
        change: TaskCommitFn,
        context: &Context,
        options: crate::session::CommitOptions,
    ) -> SessionResult<()> {
        let inner = Arc::clone(&self.inner);
        let invocation = Arc::clone(&self.invocation);
        let telemetry = context.telemetry();
        let changed: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let changed_in_commit = Arc::clone(&changed);
        let wrapper: Arc<GatedFn<()>> = Arc::new(move |tx, current| {
            let change = Arc::clone(&change);
            let inner = Arc::clone(&inner);
            let invocation = Arc::clone(&invocation);
            let changed = Arc::clone(&changed_in_commit);
            Box::pin(async move {
                let next = change(tx, current.clone()).await?;
                let checkpoint = next.as_ref().and_then(next_running_phase);
                let previous_phase = current.phase().map(str::to_string);
                if let Some(next) = next {
                    inner.commit_state(tx, &invocation, &current, next).await?;
                }
                if let Some(checkpoint) = checkpoint
                    && previous_phase.as_deref() != Some(checkpoint.as_str())
                    && let Ok(mut slot) = changed.lock()
                {
                    *slot = Some(checkpoint);
                }
                Ok(())
            })
        });
        let result = self.gated_with_options(wrapper, context, options).await;
        if result.is_ok()
            && let Some(checkpoint) = changed.lock().ok().and_then(|mut slot| slot.take())
        {
            telemetry.add_event(
                "pi.durable.checkpoint",
                serde_json::json!({ "phase": checkpoint })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        result
    }

    async fn memo(&self, name: &str, context: &Context) -> SessionResult<Option<JsonValue>> {
        let _ = context;
        self.ensure_open()?;
        let record = self
            .inner
            .live
            .lock()
            .ok()
            .and_then(|live| live.get(&self.invocation.task_id).cloned());
        Ok(memo_of(record.as_ref(), name))
    }

    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
        _context: &Context,
    ) -> Result<Option<SignalState>, SessionError> {
        self.ensure_open()?;
        let inner = Arc::clone(&self.inner);
        let token = token.clone();
        let key = key.to_string();
        let task_id = self.invocation.task_id;
        let session = Arc::clone(&inner.session);
        session
            .read_on_line(move || {
                let inner = Arc::clone(&inner);
                let token = token.clone();
                let key = key.clone();
                Box::pin(async move {
                    let memos = inner.live.lock().ok().and_then(|live| {
                        live.get(&task_id).and_then(|record| record.memos.clone())
                    });
                    crate::signals::read_signal(memos.as_ref(), &token, &key)
                        .map_err(|error| SessionError::message(error.to_string()))
                })
            })
            .await
    }

    async fn memo_set(
        &self,
        name: &str,
        value: JsonValue,
        context: &Context,
    ) -> SessionResult<JsonValue> {
        let name = name.to_string();
        let candidate = value.clone();
        let wrapper: Arc<GatedFn<JsonValue>> = Arc::new(move |tx, current| {
            let name = name.clone();
            let candidate = candidate.clone();
            Box::pin(async move {
                if let Some(winner) = memo_of(Some(&current.record), &name) {
                    return Ok(winner);
                }
                let mut record = current.record.clone();
                let mut memos = record.memos.take().unwrap_or_default();
                memos.insert(name, candidate.clone());
                record.memos = Some(memos);
                tx.set_task(record)?;
                Ok(candidate)
            })
        });
        self.gated(wrapper, context).await
    }

    async fn create_task(
        &self,
        definition: AnyTask,
        input: JsonValue,
        ownership: TaskOwnership,
        background: bool,
        context: &Context,
    ) -> SessionResult<TaskId> {
        let conversation_id = self.invocation.conversation_id;
        let wrapper: Arc<GatedFn<TaskId>> = Arc::new(move |tx, _current| {
            let definition = Arc::clone(&definition);
            let input = input.clone();
            Box::pin(async move {
                tx.create_task(TaskCreate {
                    kind: definition.name().to_string(),
                    version: definition.version(),
                    input,
                    checkpoint: definition.initial(),
                    ownership,
                    conversation_id: Some(conversation_id),
                    background,
                    abandon_on_restart: false,
                    trace: Default::default(),
                    links: Vec::new(),
                })
                .await
            })
        });
        self.gated(wrapper, context).await
    }

    fn document_reader(&self) -> Arc<dyn DocumentReader> {
        Arc::new(SchedulerDocumentReader {
            session: Arc::clone(&self.inner.session),
        })
    }

    async fn provider_session_id(&self, context: &Context) -> SessionResult<String> {
        self.ensure_open()?;
        let session_id = crate::harness::provider::ensure_provider_session_id(
            &self.inner.session,
            self.invocation.conversation_id,
            context,
        )
        .await?;
        // Recorded for the Harness's close: the provider resources this
        // process holds for the session are released then.
        if let Ok(mut ids) = self.inner.provider_session_ids.lock() {
            ids.insert(session_id.clone());
        }
        Ok(session_id)
    }

    async fn get_task(&self, id: TaskId, context: &Context) -> SessionResult<Option<TaskRecord>> {
        self.ensure_open()?;
        let storage = Arc::clone(&self.inner.storage);
        let read_context = context.clone();
        self.inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    Ok(storage
                        .task(id, &read_context)
                        .await?
                        .map(|record| (*record).clone()))
                })
            })
            .await
    }

    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>> {
        self.ensure_open()?;
        let bound = with_abort_signal(self.invocation.controller.clone(), context);
        self.inner.wait_for_task(id, &bound).await
    }

    async fn owned_tasks(&self, context: &Context) -> SessionResult<Vec<TaskRecord>> {
        self.ensure_open()?;
        if let Some(signal) = context.abort_signal()
            && signal.is_cancelled()
        {
            return Err(SessionError::Aborted);
        }
        let inner = Arc::clone(&self.inner);
        let invocation = Arc::clone(&self.invocation);
        let context = context.clone();
        self.inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    if invocation.ended.load(Ordering::SeqCst) {
                        return Err(ended_error(invocation.task_id));
                    }
                    if let Some(signal) = context.abort_signal()
                        && signal.is_cancelled()
                    {
                        return Err(SessionError::Aborted);
                    }
                    let task_id = invocation.task_id;
                    let mut owned: Vec<TaskRecord> = inner
                        .live
                        .lock()
                        .map(|live| {
                            live.values()
                                .filter(|record| {
                                    record.owner == Some(task_id)
                                        && !matches!(record.state, TaskState::Terminal { .. })
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    owned.sort_by_key(|record| record.id);
                    Ok(owned)
                })
            })
            .await
    }

    async fn abort_owned(&self, id: TaskId, context: &Context) -> SessionResult<()> {
        self.ensure_open()?;
        let bound = with_abort_signal(self.invocation.controller.clone(), context);
        let storage = Arc::clone(&self.inner.storage);
        let read_context = bound.clone();
        let record = self
            .inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    Ok(storage
                        .task(id, &read_context)
                        .await?
                        .map(|record| (*record).clone()))
                })
            })
            .await?;
        let Some(record) = record else {
            return Err(SessionError::message(format!(
                "Task {id} is not owned by task {}",
                self.invocation.task_id
            )));
        };
        if record.owner != Some(self.invocation.task_id) {
            return Err(SessionError::message(format!(
                "Task {id} is not owned by task {}",
                self.invocation.task_id
            )));
        }
        // It may have ended between `ownedTasks()` and this call; then there
        // is nothing to abort, and waiting for it would be wasted.
        if matches!(record.state, TaskState::Terminal { .. }) {
            return Ok(());
        }
        let _ = self.inner.abort(id, &bound, true).await?;
        let _ = self.inner.wait_for_task(id, &bound).await?;
        Ok(())
    }

    async fn outcomes(
        &self,
        ids: Vec<TaskId>,
        context: &Context,
    ) -> SessionResult<Vec<TaskOutcome>> {
        self.ensure_open()?;
        let storage = Arc::clone(&self.inner.storage);
        let read_context = context.clone();
        self.inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    let mut outcomes = Vec::new();
                    for id in ids {
                        let state = storage
                            .task(id, &read_context)
                            .await?
                            .map(|record| record.state.clone());
                        match state {
                            Some(TaskState::Terminal { outcome }) => outcomes.push(outcome),
                            _ => {
                                return Err(SessionError::message(format!(
                                    "Task {id} is not terminal"
                                )));
                            }
                        }
                    }
                    Ok(outcomes)
                })
            })
            .await
    }

    async fn conversation(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> SessionResult<Option<Arc<dyn ConversationHandle>>> {
        self.ensure_open()?;
        let Some(submissions) = self.inner.submissions.get().cloned() else {
            return Ok(None);
        };
        let session = Arc::clone(&self.inner.session);
        let job_session = Arc::clone(&session);
        let read_context = context.clone();
        let record = session
            .read_on_line(move || {
                Box::pin(async move {
                    Ok(job_session
                        .storage()
                        .conversation(id, &read_context)
                        .await?)
                })
            })
            .await?;
        if record.is_none() {
            return Ok(None);
        }
        let tasks: Arc<dyn SchedulerService> = Arc::new(TaskScheduler {
            inner: Arc::clone(&self.inner),
        });
        let invocation = Arc::clone(&self.invocation);
        let task_id = invocation.task_id;
        let binding = InvocationBinding {
            signal: invocation.controller.clone(),
            check: Arc::new(move || {
                if invocation.ended.load(Ordering::SeqCst) {
                    Err(ended_error(task_id))
                } else {
                    Ok(())
                }
            }),
        };
        Ok(Some(bound_conversation(id, binding, submissions, tasks)))
    }

    async fn entry(
        &self,
        id: EntryId,
        context: &Context,
    ) -> SessionResult<Option<crate::types::EntryRecord>> {
        self.ensure_open()?;
        let storage = Arc::clone(&self.inner.storage);
        let conversation_id = self.invocation.conversation_id;
        let read_context = context.clone();
        self.inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    Ok(storage
                        .entry_in_conversation(conversation_id, id, &read_context)
                        .await?
                        .map(|stored| stored.entry))
                })
            })
            .await
    }

    async fn entries(
        &self,
        query: crate::types::EntryQuery,
        limit: usize,
        cursor: Option<crate::types::Cursor>,
        context: &Context,
    ) -> SessionResult<crate::types::Page<crate::types::EntryRecord>> {
        self.ensure_open()?;
        let storage = Arc::clone(&self.inner.storage);
        let conversation_id = self.invocation.conversation_id;
        let read_context = context.clone();
        self.inner
            .session
            .read_on_line(move || {
                Box::pin(async move {
                    storage
                        .scan_entries(
                            crate::types::EntryQuery {
                                conversation_id,
                                ..query
                            },
                            limit,
                            cursor,
                            &read_context,
                        )
                        .await
                        .map_err(Into::into)
                })
            })
            .await
    }

    async fn context(
        &self,
        conversation_id: ConversationId,
        context: &Context,
        at: Option<EntryId>,
    ) -> SessionResult<crate::harness::types::ContextView> {
        self.ensure_open()?;
        let inner = Arc::clone(&self.inner);
        let invocation = Arc::clone(&self.invocation);
        let previous = inner
            .contexts
            .lock()
            .ok()
            .and_then(|contexts| contexts.get(&conversation_id).cloned())
            .map(|kept| kept.range);
        let (view, range) = read_context_from(
            &inner.session,
            &inner.storage,
            conversation_id,
            context,
            at,
            previous,
        )
        .await?;
        if let Some(range) = range
            && !inner.closing.load(Ordering::SeqCst)
            && !invocation.ended.load(Ordering::SeqCst)
        {
            let should_keep = inner
                .contexts
                .lock()
                .ok()
                .map(|contexts| {
                    contexts
                        .get(&conversation_id)
                        .map(|kept| kept.range.bounds.tail <= range.bounds.tail)
                        .unwrap_or(true)
                })
                .unwrap_or(false);
            if should_keep {
                let idle = inner.inactive(conversation_id);
                if !idle {
                    if let Ok(mut contexts) = inner.contexts.lock() {
                        contexts.insert(
                            conversation_id,
                            KeptContext {
                                range,
                                idle_since: None,
                                expires_at: None,
                            },
                        );
                    }
                } else if inner.settings().context_retention_ms > 0 {
                    let now = (inner.now)();
                    if let Ok(mut contexts) = inner.contexts.lock() {
                        contexts.insert(
                            conversation_id,
                            KeptContext {
                                range,
                                idle_since: Some(now),
                                expires_at: Some(
                                    now + inner.settings().context_retention_ms as f64,
                                ),
                            },
                        );
                        if let Ok(mut order) = inner.idle_order.lock() {
                            order.insert(IdleDeadline(now, conversation_id));
                        }
                        inner.schedule_expiry();
                    }
                }
            }
        }
        Ok(view)
    }

    async fn snapshot(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> SessionResult<Option<JsonObject>> {
        self.ensure_open()?;
        self.inner.session.snapshot(token, owner, context).await
    }

    async fn watch_doc(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> SessionResult<Option<CommittedWatch>> {
        self.ensure_open()?;
        let watch = self.inner.session.watch_doc(token, owner, context).await?;
        match watch {
            None => Ok(None),
            Some(watch) => {
                if self.invocation.ended.load(Ordering::SeqCst) {
                    watch.cancel();
                    return Err(ended_error(self.invocation.task_id));
                }
                if let Ok(mut watches) = self.invocation.watches.lock() {
                    watches.push(watch.clone());
                }
                Ok(Some(watch))
            }
        }
    }

    fn handle(&self) -> Arc<dyn TaskRuntime> {
        Arc::new(self.clone())
    }

    fn now(&self) -> SessionResult<f64> {
        self.ensure_open()?;
        Ok((self.inner.now)())
    }

    fn report(&self, message: String) -> SessionResult<()> {
        self.ensure_open()?;
        self.inner.report_error(
            message,
            crate::harness::types::ReportInfo::new(crate::harness::types::ReportKind::TaskError)
                .with_task(crate::harness::types::ReportTask::new(
                    self.invocation.task_id,
                    self.invocation.kind.clone(),
                    self.invocation.conversation_id,
                )),
            Some(&self.context),
        );
        Ok(())
    }

    fn report_info(&self, info: crate::harness::types::ReportInfo) {
        // Task-level reports land on the phase span (upstream replaces
        // `invocation.context` with the phase's telemetry for the phase).
        self.inner.report_fixed_with(info, Some(&self.context));
    }

    fn set_timer(
        &self,
        callback: Arc<dyn Fn() + Send + Sync>,
        delay_ms: u64,
    ) -> SessionResult<TimerDisarm> {
        // An ended invocation's timer never runs (upstream returns a no-op
        // disarm instead of failing the call).
        if self.invocation.ended.load(Ordering::SeqCst) {
            return Ok(Arc::new(|| {}));
        }
        let ended = Arc::clone(&self.invocation);
        let callback = Arc::new(move || {
            // A host timer that ignores its disarm may still fire after the
            // phase ended; that must run nothing.
            if !ended.ended.load(Ordering::SeqCst) {
                callback();
            }
        });
        let native = self.inner.timers.foreground(callback, delay_ms as f64);
        let id = self.invocation.next_timer_id.fetch_add(1, Ordering::SeqCst);
        let invocation = Arc::clone(&self.invocation);
        let disarm: TimerDisarm = Arc::new(move || {
            native();
            if let Ok(mut timers) = invocation.timers.lock() {
                timers.retain(|(timer_id, _)| *timer_id != id);
            }
        });
        if let Ok(mut timers) = self.invocation.timers.lock() {
            timers.push((id, Arc::clone(&disarm)));
        }
        if self.invocation.ended.load(Ordering::SeqCst) {
            disarm();
        }
        Ok(disarm)
    }

    async fn sleep_until(
        &self,
        until: f64,
        checkpoint: JsonValue,
        context: &Context,
    ) -> SessionResult<()> {
        let change: TaskCommitFn = Arc::new(move |_tx, _current| {
            let checkpoint = checkpoint.clone();
            Box::pin(async move {
                Ok(Some(NextTaskState::Sleeping {
                    checkpoint,
                    until: Some(until),
                    signals: None,
                }))
            })
        });
        self.commit(change, context).await
    }
}

// ---------------------------------------------------------------------------
// Concrete scheduler
// ---------------------------------------------------------------------------

/// Durable task scheduler of one Harness (upstream `TaskScheduler`).
pub struct TaskScheduler {
    inner: Arc<SchedulerInner>,
}

impl TaskScheduler {
    /// Build a scheduler from its Harness internals.
    pub fn new(deps: SchedulerDeps) -> Arc<Self> {
        let scheduler = Arc::new(Self {
            inner: Arc::new(SchedulerInner::new(deps)),
        });
        // A weak capture: the Session keeps the hook, and the inner keeps the
        // Session, so a strong hook would keep both alive forever.
        let weak = Arc::downgrade(&scheduler.inner);
        let session = Arc::clone(&scheduler.inner.session);
        session.on_failure(Arc::new(move |cause| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let cause = cause.to_string();
            inner
                .task_waiters
                .reject_all(crate::harness::util::WaitError::Failed(cause.clone()));
            inner
                .idle_waiters
                .reject_all(crate::harness::util::WaitError::Failed(cause));
        }));
        scheduler
    }
}

#[async_trait]
impl SchedulerService for TaskScheduler {
    fn resume(&self) -> SessionResult<()> {
        self.inner.resume()
    }

    fn wake(&self) -> Wake {
        self.inner.wake_snapshot()
    }

    async fn open(&self, context: &Context) -> SessionResult<()> {
        self.inner.open(context).await
    }

    async fn join(&self) -> SessionResult<()> {
        self.inner.join().await
    }

    async fn start_run(
        &self,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        live: &DocDraft,
        inputs: Vec<SubmissionId>,
        first: Option<EntryId>,
    ) -> SessionResult<()> {
        self.inner
            .start_run(tx, conversation_id, live, inputs, first)
            .await
    }

    async fn compact(
        &self,
        tx: &mut Transaction,
        conversation_id: ConversationId,
        instructions: Option<String>,
    ) -> SessionResult<TaskId> {
        self.inner.compact(tx, conversation_id, instructions).await
    }

    async fn abort(&self, id: TaskId, context: &Context) -> SessionResult<TaskAbort> {
        self.inner.abort(id, context, false).await
    }

    async fn abort_conversation(
        &self,
        conversation_id: ConversationId,
        background: bool,
        context: &Context,
    ) -> SessionResult<()> {
        self.inner
            .abort_conversation(conversation_id, background, context)
            .await
    }

    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>> {
        self.inner.wait_for_task(id, context).await
    }

    async fn wait_for_idle(
        &self,
        conversation_id: Option<ConversationId>,
        context: &Context,
    ) -> SessionResult<()> {
        self.inner.wait_for_idle(conversation_id, context).await
    }

    async fn inspect(
        &self,
        snapshot: Arc<dyn RegistrySnapshot>,
    ) -> SessionResult<(Scheduling, Vec<TaskInspection>)> {
        self.inner.inspect(snapshot).await
    }

    fn blocked_reason(&self, subject: &BlockedSubject) -> Option<BlockedReason> {
        self.inner.blocked_reason(subject)
    }

    fn subscribe_blocked(&self, listener: BlockedListener) -> Subscription {
        let id = self
            .inner
            .next_blocked_listener
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut listeners) = self.inner.blocked_listeners.lock() {
            listeners.insert(id, listener);
        }
        let inner = Arc::clone(&self.inner);
        Subscription::new(move || {
            if let Ok(mut listeners) = inner.blocked_listeners.lock() {
                listeners.remove(&id);
            }
        })
    }

    fn install_submissions(&self, submissions: Arc<Submissions>) {
        let _ = self.inner.submissions.set(submissions);
    }

    fn provider_session_ids(&self) -> Vec<String> {
        self.inner
            .provider_session_ids
            .lock()
            .map(|ids| ids.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn clear_provider_session_ids(&self) {
        if let Ok(mut ids) = self.inner.provider_session_ids.lock() {
            ids.clear();
        }
    }

    fn idle_marks(&self) -> Option<Vec<(ConversationId, bool, bool)>> {
        let marks = self.idle_mark_list()?;
        Some(
            marks
                .into_iter()
                .map(|(id, idle)| (id, idle, self.inner.inactive(id)))
                .collect(),
        )
    }

    fn idle_state(&self) -> Option<IdleState> {
        let marks: Vec<(ConversationId, bool)> = self
            .inner
            .contexts
            .lock()
            .ok()?
            .iter()
            .map(|(id, kept)| (*id, kept.idle_since.is_some()))
            .collect();
        let contexts = marks.len();
        let mut idle_contexts = 0;
        let mut idle_mismatches = 0;
        for (id, idle) in marks {
            idle_contexts += usize::from(idle);
            if idle != self.inner.inactive(id) {
                idle_mismatches += 1;
            }
        }
        Some(IdleState {
            contexts,
            idle_contexts,
            idle_mismatches,
            full_idle_checks: self.inner.full_idle_checks.load(Ordering::SeqCst),
        })
    }
}

impl TaskScheduler {
    /// The kept contexts' idle marks (upstream `idleSince`), copied.
    fn idle_mark_list(&self) -> Option<Vec<(ConversationId, bool)>> {
        Some(
            self.inner
                .contexts
                .lock()
                .ok()?
                .iter()
                .map(|(id, kept)| (*id, kept.idle_since.is_some()))
                .collect(),
        )
    }
}

/// Default [`SchedulerService`] used when a caller injects no scheduler. Every
/// scheduler-backed operation rejects with [`UNAVAILABLE_MESSAGE`];
/// `resume`/`join`/`open` are inert so the wait-free harness lifecycle works.
///
/// This is a deliberate V17-14 staging seam, not upstream behaviour: upstream
/// always constructs a live `TaskScheduler`.
pub struct UnavailableScheduler;

impl UnavailableScheduler {
    /// Create the placeholder scheduler.
    pub fn new() -> Self {
        Self
    }
}

impl Default for UnavailableScheduler {
    fn default() -> Self {
        Self
    }
}

#[async_trait]
impl SchedulerService for UnavailableScheduler {
    fn resume(&self) -> SessionResult<()> {
        Ok(())
    }

    fn wake(&self) -> Wake {
        Wake::default()
    }

    async fn open(&self, _context: &Context) -> SessionResult<()> {
        Ok(())
    }

    async fn join(&self) -> SessionResult<()> {
        Ok(())
    }

    async fn start_run(
        &self,
        _tx: &mut Transaction,
        _conversation_id: ConversationId,
        _live: &DocDraft,
        _inputs: Vec<SubmissionId>,
        _first: Option<EntryId>,
    ) -> SessionResult<()> {
        unavailable()
    }

    async fn compact(
        &self,
        _tx: &mut Transaction,
        _conversation_id: ConversationId,
        _instructions: Option<String>,
    ) -> SessionResult<TaskId> {
        unavailable()
    }

    async fn abort(&self, _id: TaskId, _context: &Context) -> SessionResult<TaskAbort> {
        unavailable()
    }

    async fn abort_conversation(
        &self,
        _conversation_id: ConversationId,
        _background: bool,
        _context: &Context,
    ) -> SessionResult<()> {
        unavailable()
    }

    async fn wait_for_task(
        &self,
        _id: TaskId,
        _context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>> {
        unavailable()
    }

    async fn wait_for_idle(
        &self,
        _conversation_id: Option<ConversationId>,
        _context: &Context,
    ) -> SessionResult<()> {
        unavailable()
    }

    async fn inspect(
        &self,
        _snapshot: Arc<dyn RegistrySnapshot>,
    ) -> SessionResult<(Scheduling, Vec<TaskInspection>)> {
        // Inspection is a read; report a paused scheduler with no live tasks
        // rather than failing, so `Harness.inspect` still lists submissions.
        Ok((Scheduling::Paused, Vec::new()))
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// The phase a `NextTaskState::Running` checkpoint moves to, if any.
fn next_running_phase(next: &NextTaskState) -> Option<String> {
    match next {
        NextTaskState::Running { checkpoint, .. } => checkpoint
            .get("phase")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// A live owner's durable cancellation intent (upstream `cancellationIntent`).
fn cancellation_intent(record: &TaskRecord) -> bool {
    record.status() != TaskStatus::Terminal && (record.abort_requested || failed_outcome(record))
}

/// Stage one cascade mark (upstream `#reconcile` `mark()`): a request staged in
/// this pass wins over a `restart` mark, an already requested task is not
/// marked again, and a `restart` mark is upgraded by a request.
fn stage_mark(
    marks: &mut BTreeMap<TaskId, (TaskRecord, Option<String>)>,
    record: &TaskRecord,
    reason: Option<&str>,
) {
    if let Some((_, staged)) = marks.get(&record.id)
        && staged.is_none()
    {
        return;
    }
    if record.abort_requested && (record.abort_reason.is_none() || reason.is_some()) {
        return;
    }
    marks.insert(record.id, (record.clone(), reason.map(str::to_string)));
}

/// A sleeping record that cannot wake yet: no abort mark, no listed key with
/// an unused value, `until` not reached (upstream `asleep()`).
fn asleep(record: &TaskRecord, now: f64) -> bool {
    matches!(record.state, TaskState::Sleeping { .. })
        && !record.abort_requested
        && !crate::signals::sleep_due(&record.state, record.memos.as_ref(), now)
}

/// How a reservation in run mode ends a wait or a sleep: its wake, and the
/// signal memos it marks consumed or expired (upstream `Woke`).
struct Woke {
    wake: WakeReason,
    memos: JsonObject,
}

/// A sleep's `until`, when set, is a time on the Harness clock; it waits for
/// `until` or a non-empty `signals`, none of whose keys served a wait
/// (`check_sleep()`); an abort handler cannot sleep (upstream `validateSleep`).
fn validate_sleep(
    invocation: &Invocation,
    current: &TaskRecord,
    next: &TaskState,
) -> SessionResult<()> {
    let TaskState::Sleeping { until, .. } = next else {
        return Ok(());
    };
    if invocation.mode == InvocationMode::Abort {
        return Err(SessionError::message(format!(
            "Abort handler of task {} cannot sleep",
            current.id
        )));
    }
    if let Some(until) = until
        && (!until.is_finite() || *until < 0.0)
    {
        return Err(SessionError::message(format!(
            "Task {} cannot sleep until {until}: not a time in milliseconds",
            current.id
        )));
    }
    crate::signals::check_sleep(next, current.memos.as_ref(), current.id)
        .map_err(SessionError::message)
}

/// The record a reservation writes: `running` at the checkpoint, with the wake
/// that ends its wait or sleep and the signal memos it marks; a task written
/// back as `pending` keeps the wake it woke with (upstream `reserved()`).
fn reserved(record: &TaskRecord, woke: Option<&Woke>) -> TaskRecord {
    let checkpoint = record_checkpoint(record);
    match woke {
        Some(woke) => {
            let mut memos = record.memos.clone().unwrap_or_default();
            memos.extend(woke.memos.clone());
            let with_memos = TaskRecord {
                memos: Some(memos),
                ..record.clone()
            };
            with_state(
                &with_memos,
                TaskState::Running {
                    checkpoint,
                    wake: Some(woke.wake.clone()),
                },
            )
        }
        None => match &record.state {
            TaskState::Pending { wake, .. } | TaskState::Running { wake, .. } => with_state(
                record,
                TaskState::Running {
                    checkpoint,
                    wake: wake.clone(),
                },
            ),
            _ => with_state(
                record,
                TaskState::Running {
                    checkpoint,
                    wake: None,
                },
            ),
        },
    }
}

/// The record written back as `pending` (open, close, handover): its
/// checkpoint, and the wake it woke with, if any (upstream `pendingAgain()`).
fn pending_again(record: &TaskRecord, running: &TaskState) -> TaskState {
    let wake = running.wake().cloned();
    TaskState::Pending {
        checkpoint: record_checkpoint(record),
        wake,
    }
}

/// Whether the record holds or ends with an outcome other than `completed`.
fn failed_outcome(record: &TaskRecord) -> bool {
    match &record.state {
        TaskState::Completing { outcome } | TaskState::Terminal { outcome } => {
            !matches!(outcome, TaskOutcome::Completed { .. })
        }
        _ => false,
    }
}

/// The result carried by a terminal outcome.
fn outcome_result(record: &TaskRecord) -> JsonValue {
    match &record.state {
        TaskState::Completing { outcome } | TaskState::Terminal { outcome } => match outcome {
            TaskOutcome::Completed { result } => result.clone(),
            TaskOutcome::Failed { result, .. } | TaskOutcome::Aborted { result, .. } => {
                result.clone().unwrap_or(JsonValue::Null)
            }
            TaskOutcome::Orphaned { .. } | TaskOutcome::Faulted { .. } => JsonValue::Null,
        },
        _ => JsonValue::Null,
    }
}

/// A terminal receipt from a record.
fn settled_task(record: TaskRecord) -> SettledTask<JsonValue> {
    let result = outcome_result(&record);
    SettledTask { record, result }
}

/// Convert a scheduler-written outcome into its Harness-cleanup form.
fn scheduler_outcome(outcome: &TaskOutcome) -> Option<SchedulerOutcome> {
    match outcome {
        TaskOutcome::Faulted { error } => Some(SchedulerOutcome::Faulted {
            error: error.clone(),
        }),
        TaskOutcome::Orphaned { reason } => Some(SchedulerOutcome::Orphaned {
            reason: reason.clone(),
        }),
        _ => None,
    }
}

/// The persisted reason string of a blocked task.
fn blocked_reason_str(reason: BlockedReason) -> &'static str {
    match reason {
        BlockedReason::MissingTask => "missing_task",
        BlockedReason::TaskTooOld => "task_too_old",
        BlockedReason::MigrationFailed => "migration_failed",
    }
}

/// The ownership node of a record (upstream `nodeOf`).
fn node_of(record: &TaskRecord) -> TaskNode {
    TaskNode {
        conversation_id: record.conversation_id,
        owner: record.owner,
        background: record.background,
    }
}

/// The parent of a record's node (upstream `parentOf`).
fn parent_of(record: &TaskRecord) -> Up {
    match record.owner {
        Some(owner) => Up::Task(owner),
        None => Up::Conversation(record.conversation_id),
    }
}

/// The parent of a node (upstream `parentOf`).
fn parent_of_node(node: &TaskNode) -> Up {
    match node.owner {
        Some(owner) => Up::Task(owner),
        None => Up::Conversation(node.conversation_id),
    }
}

/// The staged overlay of one commit (upstream `overlayOf`).
fn overlay_of(tx: &Transaction) -> Overlay {
    let tasks = tx
        .staged_tasks()
        .into_iter()
        .map(|record| (record.id, record))
        .collect();
    let edges = tx
        .staged_conversations()
        .into_iter()
        .map(|record| (record.id, record.owner.as_ref().map(|owner| owner.task_id)))
        .collect();
    Overlay { tasks, edges }
}

/// Emit one report's fixed telemetry: the counter always uses the root context,
/// while the event exists only on a caller-supplied context (upstream `safeReport`).
pub(crate) fn emit_report_telemetry(
    telemetry: &crate::chord::telemetry::TelemetryContext,
    info: &crate::harness::types::ReportInfo,
    context: Option<&Context>,
) {
    let mut attributes = JsonObject::new();
    attributes.insert(
        "type".to_string(),
        serde_json::to_value(info.kind).unwrap_or(JsonValue::Null),
    );
    // Fixed attributes per report kind (upstream `safeReport`): `reason` is one
    // of the schema's fixed values and only `task_faulted`/`task_outdated` carry
    // it; `host_error` carries only the task id, and
    // `session_failed`/`listener_error` carry no extra attribute.
    match info.kind {
        crate::harness::types::ReportKind::TaskFaulted
        | crate::harness::types::ReportKind::TaskOutdated => {
            if let Some(reason) = &info.reason {
                attributes.insert("reason".to_string(), JsonValue::from(reason.clone()));
            }
            if let Some(extension) = &info.extension {
                attributes.insert("extension".to_string(), JsonValue::from(extension.clone()));
            }
            if let Some(task) = info.task.as_ref().map(|task| task.id) {
                attributes.insert("task.id".to_string(), JsonValue::from(task.get()));
            }
        }
        crate::harness::types::ReportKind::TaskInterrupted => {
            if let Some(reason) = &info.reason {
                attributes.insert("reason".to_string(), JsonValue::from(reason.clone()));
            }
            if let Some(restarts) = info.restarts {
                attributes.insert("restarts".to_string(), JsonValue::from(restarts));
            }
            if let Some(extension) = &info.extension {
                attributes.insert("extension".to_string(), JsonValue::from(extension.clone()));
            }
            if let Some(task) = info.task.as_ref().map(|task| task.id) {
                attributes.insert("task.id".to_string(), JsonValue::from(task.get()));
            }
        }
        crate::harness::types::ReportKind::MigrationFailed
        | crate::harness::types::ReportKind::TaskError
        | crate::harness::types::ReportKind::ExtensionError => {
            if let Some(extension) = &info.extension {
                attributes.insert("extension".to_string(), JsonValue::from(extension.clone()));
            }
            if let Some(task) = info.task.as_ref().map(|task| task.id) {
                attributes.insert("task.id".to_string(), JsonValue::from(task.get()));
            }
        }
        crate::harness::types::ReportKind::HostError => {
            if let Some(task) = info.task.as_ref().map(|task| task.id) {
                attributes.insert("task.id".to_string(), JsonValue::from(task.get()));
            }
        }
        crate::harness::types::ReportKind::StorageFailed
        | crate::harness::types::ReportKind::ListenerError => {}
    }
    if let Some(context) = context {
        context
            .telemetry()
            .add_event("pi.durable.report", attributes);
    }
    telemetry.record_metric(
        "pi.durable.reports",
        1.0,
        serde_json::json!({ "type": info.kind })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
}

/// The record with an abort mark: `restart` for an abandonment; without a
/// reason, a request, which replaces `restart`. The restart count starts over:
/// it now counts cut-offs of the abort handler (upstream `withAbortMark`).
fn with_abort_mark(record: &TaskRecord, reason: Option<&str>) -> TaskRecord {
    let mut next = record.clone();
    next.abort_requested = true;
    next.abort_reason = reason.map(str::to_string);
    next.restarts = None;
    next
}

fn with_state(record: &TaskRecord, state: TaskState) -> TaskRecord {
    let mut next = record.clone();
    let terminal_like = matches!(
        state,
        TaskState::Terminal { .. } | TaskState::Completing { .. }
    );
    next.state = state;
    if terminal_like {
        next.memos = None;
        next.restarts = None;
    }
    next
}

/// The record without its restart count, as after a state the task committed.
fn progressed(record: &TaskRecord) -> TaskRecord {
    let mut next = record.clone();
    next.restarts = None;
    next
}

/// The checkpoint of a runnable record, or `null`.
fn record_checkpoint(record: &TaskRecord) -> JsonValue {
    match &record.state {
        TaskState::Pending { checkpoint, .. }
        | TaskState::Running { checkpoint, .. }
        | TaskState::Waiting { checkpoint, .. }
        | TaskState::Sleeping { checkpoint, .. } => checkpoint.clone(),
        TaskState::Completing { .. } | TaskState::Terminal { .. } => JsonValue::Null,
    }
}

/// Own memo entry only; memo names such as `toString` must not resolve elsewhere.
fn memo_of(record: Option<&TaskRecord>, name: &str) -> Option<JsonValue> {
    let memos = record?.memos.as_ref()?;
    memos.get(name).cloned()
}

/// Whether a definition can take the task at reservation (upstream `canReserve`).
fn can_reserve(task: &AnyTask, record: &TaskRecord) -> bool {
    let version = task.version();
    version == record.version || (version > record.version && task.has_migration())
}

/// Structural equality of two JSON values (upstream `jsonEqual`).
fn json_equal(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Array(left), JsonValue::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right.iter())
                    .all(|(left, right)| json_equal(left, right))
        }
        (JsonValue::Object(left), JsonValue::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .map(|other| json_equal(value, other))
                        .unwrap_or(false)
                })
        }
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_guard_unsubscribes_on_drop() {
        let called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&called);
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cleanup_flag = Arc::clone(&cleaned);
        let guard = ListenerGuard::new(
            Subscription::new(move || {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
            move || cleanup_flag.store(true, std::sync::atomic::Ordering::SeqCst),
        );
        drop(guard);
        assert!(called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn owned_tasks_rechecks_the_invocation_on_the_mutation_line() {
        let storage: Arc<dyn Storage> = Arc::new(crate::storage::MemoryStorage::new());
        let session = SessionImpl::new(Arc::clone(&storage), None);
        let inner = Arc::new(SchedulerInner::new(SchedulerDeps {
            session: Arc::clone(&session),
            storage,
            models: Models::new(None).into(),
            registry: Arc::new(crate::harness::registry::RegistryImpl::with_builtins(
                Vec::new(),
            )),
            settings: crate::harness::types::SettingsSource::Fixed(
                crate::harness::types::HarnessSettings::default(),
            ),
            env: None,
            report: Arc::new(|_| {}),
            now: Arc::new(|| 0.0),
            set_timer: None,
            on_wake: None,
            telemetry: None,
            context: crate::chord::context::BACKGROUND_CONTEXT.clone(),
        }));
        let task_id: TaskId = crate::ids::id_from_number(2);
        let conversation_id: ConversationId = crate::ids::id_from_number(1);
        let record = TaskRecord {
            id: task_id,
            conversation_id,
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
            state: TaskState::Running {
                checkpoint: serde_json::json!({ "phase": "step" }),
                wake: None,
            },
            memos: None,
        };
        let invocation = inner.create_invocation(&record, InvocationMode::Run);
        let runtime = InvocationRuntime {
            inner: Arc::clone(&inner),
            invocation: Arc::clone(&invocation),
            context: invocation.context.clone(),
            snapshot: Arc::new(Mutex::new(inner.registry.snapshot())),
            agent: Arc::new(tokio::sync::OnceCell::new()),
        };
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let held_session = Arc::clone(&session);
        let held = tokio::spawn(async move {
            held_session
                .read_on_line(move || {
                    Box::pin(async move {
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        Ok(())
                    })
                })
                .await
        });
        started_rx.await.expect("line held");
        let mut owned = Box::pin(runtime.owned_tasks(&crate::chord::context::BACKGROUND_CONTEXT));
        assert!(futures::poll!(&mut owned).is_pending());
        inner.end(&invocation);
        release_tx.send(()).expect("release line");
        let error = owned
            .await
            .expect_err("ended invocation must not return a stale list");
        assert!(
            error.to_string().contains("invocation has ended"),
            "{error}"
        );
        held.await.expect("join").expect("line job");
    }
}
