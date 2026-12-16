//! Harness type surface (port of `packages/durable/src/harness/types.ts`
//! @ `fb0fe823`, v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! This module mirrors the upstream harness type surface as Rust data types and
//! seam traits. Upstream expresses most of it as TypeScript interfaces; the Rust
//! port turns the *behavioural* interfaces (registry, submissions, conversations,
//! harness, tool execution, hooks) into traits and keeps the rest as plain
//! structs/enums. Where the overload-heavy upstream shape cannot map 1:1 the port
//! picks the closest Rust shape and flags the difference with a `// FORM:`
//! comment.
//!
//! Reused upstream types: pi-ai `Message`/`Models`/`Tool`/`Usage`/`AssistantMessage`
//! stay the same types (see `crate::types`).

// Several closure-typed fields (prompt renderers, env factories, wrappers) are
// inherently nested; the seam aliases keep their call sites readable.
#![allow(clippy::type_complexity)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use rpi_ai::models::Models;
use rpi_ai::types::{
    AssistantMessage, CacheRetention, Message, ModelThinkingLevel, Tool, ToolCall,
    ToolResultContent, Transport, Usage, UserContent,
};

use crate::chord::context::Context;
use crate::chord::json::{JsonObject, JsonValue};
use crate::documents::DocToken;
use crate::ids::{ConversationId, EntryId, SubmissionId, TaskId};
use crate::session::{
    CommittedWatch, ConversationCreatedHook, ConversationOwnership, DocOwner, EntryDraft,
    SessionError, SessionFuture, SessionResult, TaskOwnership, Transaction,
};
use crate::signals::{SignalKey, SignalState, SignalToken};
use crate::types::{
    Cursor, EntryQuery, EntryRecord, JoinPolicy, Page, SubmissionNotify, SubmissionRecord,
    TaskOutcome, TaskRecord, TaskState, WakeReason,
};

/// A boxed future returned by the harness seam traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Receives one failure and its fixed report information.
pub type ReportFn = Arc<dyn Fn(Report) + Send + Sync>;

/// Options of one host timer (`SetTimer` options).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimerOptions {
    /// A timer that only frees memory or resumes a sleep; it never keeps the
    /// process alive.
    pub background: bool,
}

/// Disarm handle of one host timer.
pub type TimerDisarm = Arc<dyn Fn() + Send + Sync>;

/// A host timer (`HarnessOptions.setTimer`): call `callback` once, about
/// `delay_ms` from now. Returns a disarm handle, or `None` when the host
/// declines the timer.
pub type SetTimer = Arc<
    dyn Fn(Arc<dyn Fn() + Send + Sync>, u64, TimerOptions) -> Option<TimerDisarm> + Send + Sync,
>;

/// Fixed report kinds (`ReportInfo.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    StorageFailed,
    TaskFaulted,
    TaskInterrupted,
    MigrationFailed,
    TaskOutdated,
    TaskError,
    ExtensionError,
    HostError,
    ListenerError,
}

/// The task a report is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportTask {
    pub id: TaskId,
    pub kind: String,
    pub conversation_id: ConversationId,
}

impl ReportTask {
    pub fn new(id: TaskId, kind: impl Into<String>, conversation_id: ConversationId) -> Self {
        Self {
            id,
            kind: kind.into(),
            conversation_id,
        }
    }
}

/// Fixed report information; never prompt, token, or credential content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportInfo {
    pub kind: ReportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<ReportTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<ConversationId>,
}

impl ReportInfo {
    pub fn new(kind: ReportKind) -> Self {
        Self {
            kind,
            reason: None,
            callback: None,
            task: None,
            extension: None,
            restarts: None,
            conversation_id: None,
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn with_callback(mut self, callback: impl Into<String>) -> Self {
        self.callback = Some(callback.into());
        self
    }

    pub fn with_task(mut self, task: ReportTask) -> Self {
        self.task = Some(task);
        self
    }

    pub fn with_restarts(mut self, restarts: u32) -> Self {
        self.restarts = Some(restarts);
        self
    }

    pub fn with_conversation(mut self, conversation_id: ConversationId) -> Self {
        self.conversation_id = Some(conversation_id);
        self
    }

    pub fn with_extension(mut self, extension: impl Into<String>) -> Self {
        self.extension = Some(extension.into());
        self
    }
}

/// One report: its error and fixed information.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    #[serde(flatten)]
    pub info: ReportInfo,
    pub error: String,
}

impl Report {
    pub fn new(info: ReportInfo, error: impl Into<String>) -> Self {
        Self {
            info,
            error: error.into(),
        }
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.error)
    }
}

/// Whose code a task's report is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReportFrom {
    Extension {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extension: Option<String>,
    },
    Host {
        callback: HostCallback,
    },
}

/// Host callbacks a report can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostCallback {
    Now,
    Settings,
    Registry,
    Env,
    Models,
    SetTimer,
    OnWake,
    Telemetry,
}

/// When a Harness next needs a running process (`Harness.wake()`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Wake {
    /// Some task can run now or is running, or a reconcile pass has not landed.
    pub active: bool,
    /// The earliest sleep not yet due, when there is one.
    pub at: Option<f64>,
}

/// Host wake callback (`HarnessOptions.onWake`): the host arms its own alarm.
pub type WakeFn = Arc<dyn Fn(Wake) + Send + Sync>;

// ---------------------------------------------------------------------------
// Provider/model references and submissions
// ---------------------------------------------------------------------------

/// Provider and model ID resolved through pi-ai `Models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    /// Provider ID.
    pub provider: String,
    /// Model ID.
    pub model_id: String,
}

/// Host user input (`UserMessage["content"]`).
pub type UserInput = UserContent;

/// How a submission admitted into a busy conversation is queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WhenBusy {
    /// Insert at the next `postTools` boundary.
    Steer,
    /// Queue for the next run's final boundary.
    FollowUp,
    /// Reject with `ConversationBusy` and write nothing.
    Reject,
}

/// Admission behavior when no run is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WhenIdle {
    Reject,
}

/// What `Conversation.abort()` and abort cascades do with an input while it is
/// queued (upstream `InputSubmissionDraft.onAbort`, durable `e67aa1a4e` @
/// fb0fe823). `Submission::abort()` withdraws the input either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputOnAbort {
    /// Settle it `unanswered` with reason `aborted` (the default).
    Withdraw,
    /// Leave it queued, as a failed run leaves its queue under
    /// `afterFailedRun: "keep"`, so the next input places it and that run
    /// answers it. For input its sender cannot take back, such as another
    /// agent's message.
    Keep,
}

/// The entry an input is placed as, instead of `pi.user`: an application kind,
/// and data the transcript shows, such as its author.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputEntry {
    /// Application entry kind; must not start with `pi.`.
    pub kind: String,
    /// Application-facing payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<JsonValue>,
}

/// Host input submission: user input that may start a run.
#[derive(Debug, Clone)]
pub struct InputSubmissionDraft {
    /// Host deduplication key, scoped to the conversation.
    pub request_id: Option<String>,
    /// When the submission settles, deliver `SubmissionSettled` (the settled
    /// record) to `notify.task_id` under `notify.key`, in the settling commit; a
    /// delivery the task refuses (`closed`, `not_found`) fails nothing. A
    /// submission that settles before the task sleeps on the key wakes the
    /// sleep at once.
    pub notify: Option<SubmissionNotify>,
    /// User input content.
    pub content: UserInput,
    /// Busy-queue behaviour.
    pub when_busy: Option<WhenBusy>,
    /// Idle-admission behaviour.
    pub when_idle: Option<WhenIdle>,
    /// Entry to place the input as; default `pi.user` without data.
    pub entry: Option<InputEntry>,
    /// What a conversation abort does with the input while it is queued;
    /// default [`InputOnAbort::Withdraw`].
    pub on_abort: Option<InputOnAbort>,
}

/// Continue the last failed or completed run without appending an input entry.
#[derive(Debug, Clone)]
pub struct ContinueSubmissionDraft {
    pub request_id: Option<String>,
    /// See [`InputSubmissionDraft::notify`].
    pub notify: Option<SubmissionNotify>,
    pub when_busy: Option<WhenBusy>,
    pub when_idle: Option<WhenIdle>,
}

/// Host write submission: a passive entry write.
#[derive(Debug, Clone)]
pub struct WriteSubmissionDraft {
    /// Host deduplication key, scoped to the conversation.
    pub request_id: Option<String>,
    /// See [`InputSubmissionDraft::notify`].
    pub notify: Option<SubmissionNotify>,
    /// Entry to append.
    pub entry: EntryDraft,
}

/// Host submission (`SubmissionDraft`).
// FORM: upstream intersection type with a `type` discriminant; Rust uses an enum.
#[derive(Debug, Clone)]
pub enum SubmissionDraft {
    /// User input that may start a run.
    Input(InputSubmissionDraft),
    /// Continue the last run without appending an entry.
    Continue(ContinueSubmissionDraft),
    /// Passive entry write.
    Write(WriteSubmissionDraft),
}

/// A terminal submission record (upstream `SettledSubmissionRecord`).
// FORM: upstream restricts `status` to `done|unanswered`; the Rust port aliases
// the record and callers check [`SubmissionRecord::status`].
pub type SettledSubmissionRecord = SubmissionRecord;

/// Outcome of [`Submission::abort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionAbort {
    /// A queued submission was withdrawn.
    Aborted,
    /// The submission was already placed; it keeps running.
    AlreadyPlaced,
    /// The submission was already terminal.
    Settled,
}

/// Outcome of `Harness::abort_submission` (adds the conversation-scoped miss).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionAbortResult {
    /// A queued submission was withdrawn.
    Aborted,
    /// The submission was already placed.
    AlreadyPlaced,
    /// The submission was already terminal.
    Settled,
    /// Unknown submission or one of another conversation.
    NotFound,
}

/// Awaitable host object for one durably admitted submission.
#[async_trait]
pub trait Submission: Send + Sync {
    /// Durable submission identity.
    fn id(&self) -> SubmissionId;
    /// Current committed record.
    async fn status(&self, context: &Context) -> Result<SubmissionRecord, SessionError>;
    /// Resolve when the submission reaches a terminal status.
    async fn wait(&self, context: &Context) -> Result<SettledSubmissionRecord, SessionError>;
    /// Withdraw a queued submission.
    async fn abort(&self, context: &Context) -> Result<SubmissionAbort, SessionError>;
}

/// A terminal task with its typed result (upstream `SettledTask<R>`).
#[derive(Debug, Clone, PartialEq)]
pub struct SettledTask<R> {
    /// Complete terminal record.
    pub record: TaskRecord,
    /// Typed task result.
    pub result: R,
}

/// Live task record reserved by one invocation (upstream `RunningTask`, `types.ts:137`).
#[derive(Debug, Clone)]
pub struct RunningTask {
    /// Complete committed record; its state is `running` while a run invocation holds it.
    pub record: TaskRecord,
}

impl RunningTask {
    /// Wrap a record whose state is `running`.
    pub fn new(record: TaskRecord) -> Self {
        Self { record }
    }

    /// Task identity.
    pub fn id(&self) -> TaskId {
        self.record.id
    }

    /// Registered definition name.
    pub fn kind(&self) -> &str {
        &self.record.kind
    }

    /// Definition version stored with the record.
    pub fn version(&self) -> u64 {
        self.record.version
    }

    /// Conversation the task belongs to.
    pub fn conversation_id(&self) -> ConversationId {
        self.record.conversation_id
    }

    /// Whether this conversation-owned task is excluded from ordinary idle waits.
    pub fn background(&self) -> bool {
        self.record.background
    }

    /// Durable abort mark.
    pub fn abort_requested(&self) -> bool {
        self.record.abort_requested
    }

    /// Durable checkpoint while the task can run (`pending`/`running`/`waiting`).
    pub fn checkpoint(&self) -> Option<&JsonValue> {
        match &self.record.state {
            TaskState::Pending { checkpoint, .. }
            | TaskState::Running { checkpoint, .. }
            | TaskState::Waiting { checkpoint, .. }
            | TaskState::Sleeping { checkpoint, .. } => Some(checkpoint),
            TaskState::Completing { .. } | TaskState::Terminal { .. } => None,
        }
    }

    /// The `phase` discriminator of the checkpoint, when present.
    pub fn phase(&self) -> Option<&str> {
        self.checkpoint()?.get("phase").and_then(JsonValue::as_str)
    }

    /// Why the task woke from its last wait or sleep (`pending`/`running`).
    pub fn wake(&self) -> Option<&WakeReason> {
        self.record.state.wake()
    }
}

/// Next state a task commits for itself (upstream `NextTaskState`, `types.ts:145`).
///
/// A returned [`NextTaskState::Terminal`] is stored as `completing` while the
/// task's ordinary owned work below is live (spec §5.5). A task never writes
/// its own `wake`: a commit of the same checkpoint keeps it, any other state
/// drops it.
#[derive(Debug, Clone, PartialEq)]
pub enum NextTaskState {
    /// Replace the checkpoint and keep running.
    Running {
        /// Complete durable state from which execution resumes.
        checkpoint: JsonValue,
    },
    /// Park without an invocation until every task in `on` is terminal, or —
    /// with `policy: any` — until one of them is.
    Waiting {
        /// Complete durable state from which execution resumes.
        checkpoint: JsonValue,
        /// Tasks this task waits on.
        on: Vec<TaskId>,
        /// How the wait reacts to failures and endings.
        policy: JoinPolicy,
    },
    /// Park without an invocation until the Harness clock reaches `until`, or
    /// one of `signals` holds a value no wake used, whichever comes first.
    /// Needs `until` or a non-empty `signals`.
    Sleeping {
        /// Complete durable state from which execution resumes.
        checkpoint: JsonValue,
        /// Deadline on the Harness clock.
        until: Option<f64>,
        /// Signal keys the sleep wakes on.
        signals: Option<Vec<SignalKey>>,
    },
    /// The task's outcome; stored `terminal`, or `completing` while owned work drains.
    Terminal {
        /// Decided outcome.
        outcome: TaskOutcome,
    },
}

impl NextTaskState {
    /// A replacement running checkpoint.
    pub fn running(checkpoint: JsonValue) -> Self {
        Self::Running { checkpoint }
    }

    /// A terminal outcome.
    pub fn terminal(outcome: TaskOutcome) -> Self {
        Self::Terminal { outcome }
    }

    /// Park until the Harness clock reaches `until`.
    pub fn sleeping(checkpoint: JsonValue, until: f64) -> Self {
        Self::Sleeping {
            checkpoint,
            until: Some(until),
            signals: None,
        }
    }

    /// Park until `until` (when set), or one of `signals` holds a value.
    pub fn sleeping_on(checkpoint: JsonValue, until: Option<f64>, signals: Vec<SignalKey>) -> Self {
        Self::Sleeping {
            checkpoint,
            until,
            signals: (!signals.is_empty()).then_some(signals),
        }
    }
}

/// Result of migrating an older stored record at reservation (upstream
/// `TaskDefinition.migrate`).
#[derive(Debug, Clone)]
pub struct Migration {
    /// Migrated task input.
    pub input: JsonValue,
    /// Migrated checkpoint.
    pub checkpoint: JsonValue,
}

/// One transaction-scoped change a phase handler commits through [`TaskRuntime::commit`].
///
/// The closure rereads the task on the Session line; a returned [`NextTaskState`]
/// replaces the task's state in the same commit.
// FORM: upstream passes an inline closure correlated to `Tx`; Rust boxes it so
// the erased runtime stays object-safe.
pub type TaskCommitFn = Arc<
    dyn for<'a> Fn(
            &'a mut Transaction,
            RunningTask,
        ) -> BoxFuture<'a, SessionResult<Option<NextTaskState>>>
        + Send
        + Sync,
>;

/// One transaction-scoped change a tool execution commits through
/// [`ToolExecutionApi::commit`].
// FORM: upstream `ToolExecutionApi.commit(change)` receives a `Tx`-typed change;
// Rust boxes a `Transaction`-taking closure so the erased API stays object-safe.
pub type ToolCommitFn = Arc<
    dyn for<'a> Fn(&'a mut Transaction) -> BoxFuture<'a, SessionResult<JsonValue>> + Send + Sync,
>;

/// Operations of one task invocation (upstream `TaskRuntime`, `types.ts:170`).
///
/// Every operation rejects after the invocation ends; watches acquired through
/// it stop at invocation end.
#[async_trait]
pub trait TaskRuntime: Send + Sync {
    /// Task identity.
    fn task_id(&self) -> TaskId;
    /// Conversation the task belongs to.
    fn conversation_id(&self) -> ConversationId;
    /// Cancelled when the run is signalled by an abort mark, at close, or when the invocation ends.
    fn signal(&self) -> CancellationToken;
    /// Registry snapshot of the current phase; refreshed at every phase boundary.
    fn registry(&self) -> Arc<dyn RegistrySnapshot>;
    /// pi-ai model catalog.
    fn models(&self) -> Models;
    /// `HarnessOptions.settings`, resolved.
    fn settings(&self) -> Settings;
    /// The task's conversation's agent, resolved at most once per phase.
    async fn agent(&self, context: &Context) -> SessionResult<Agent>;
    /// Build the task's conversation environment with `HarnessOptions.env`.
    async fn env(&self, context: &Context) -> SessionResult<Option<Arc<dyn ExecutionEnv>>>;
    /// Commit on the Session line after rereading the task.
    async fn commit(&self, change: TaskCommitFn, context: &Context) -> SessionResult<()>;
    /// Commit with an explicit persistence policy; default remains immediate.
    async fn commit_with_options(
        &self,
        change: TaskCommitFn,
        context: &Context,
        _options: crate::session::CommitOptions,
    ) -> SessionResult<()> {
        self.commit(change, context).await
    }
    /// Read a durable memo of this task.
    async fn memo(&self, name: &str, context: &Context) -> SessionResult<Option<JsonValue>>;
    /// Store a memo unless one already exists; return the durable winner.
    async fn memo_set(
        &self,
        name: &str,
        value: JsonValue,
        context: &Context,
    ) -> SessionResult<JsonValue>;
    /// A signal key's committed state in this task, the value migrated to the
    /// token's version; `None` while nothing came. Fails when the stored value
    /// cannot be migrated or the migrated value does not match the schema. Read
    /// the value as its type with [`SignalState::value_as`].
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
        context: &Context,
    ) -> Result<Option<SignalState>, SessionError>;
    /// Create a task of `definition` and commit its record on the Session line
    /// (upstream `TaskRuntime.createTask`).
    async fn create_task(
        &self,
        definition: AnyTask,
        input: JsonValue,
        ownership: TaskOwnership,
        background: bool,
        context: &Context,
    ) -> SessionResult<TaskId>;
    /// Committed document reads handed to prompt section rendering
    /// (`PromptInput.read`).
    fn document_reader(&self) -> Arc<dyn DocumentReader>;
    /// Stable provider-facing conversation identity, creating it when absent
    /// (`ensureProviderSessionId`).
    async fn provider_session_id(&self, context: &Context) -> SessionResult<String>;
    /// Committed task record.
    async fn get_task(&self, id: TaskId, context: &Context) -> SessionResult<Option<TaskRecord>>;
    /// Live tasks this task directly owns, as a copy.
    async fn owned_tasks(&self, context: &Context) -> SessionResult<Vec<TaskRecord>>;
    /// Abort `id` and wait until it is terminal.
    async fn abort_owned(&self, id: TaskId, context: &Context) -> SessionResult<()>;
    /// Resolve with a task's terminal receipt; rejects when the invocation ends.
    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> SessionResult<SettledTask<JsonValue>>;
    /// Outcomes of terminal tasks, in order.
    async fn outcomes(
        &self,
        ids: Vec<TaskId>,
        context: &Context,
    ) -> SessionResult<Vec<TaskOutcome>>;
    /// Invocation-bound handle of an existing conversation.
    async fn conversation(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> SessionResult<Option<Arc<dyn ConversationHandle>>>;
    /// Committed entry visible from the task's conversation.
    async fn entry(&self, id: EntryId, context: &Context) -> SessionResult<Option<EntryRecord>>;
    /// Read raw fork-aware history; external runtimes must opt in explicitly.
    async fn entries(
        &self,
        _query: EntryQuery,
        _limit: usize,
        _cursor: Option<Cursor>,
        _context: &Context,
    ) -> SessionResult<Page<EntryRecord>> {
        Err(SessionError::message(
            "Raw entry history is unsupported by this task runtime",
        ))
    }
    /// Committed raw active transcript and model context.
    async fn context(
        &self,
        conversation_id: ConversationId,
        context: &Context,
        at: Option<EntryId>,
    ) -> SessionResult<ContextView>;
    /// Current committed value of one document, or `None` when absent.
    async fn snapshot(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> SessionResult<Option<JsonObject>>;
    /// Attach a document watch; it stops at invocation end.
    async fn watch_doc(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> SessionResult<Option<CommittedWatch>>;
    /// An owned handle to this runtime for spawned work (the tool task's
    /// throttled progress commits).
    fn handle(&self) -> Arc<dyn TaskRuntime>;
    /// The Harness clock; rejects once the invocation ended.
    fn now(&self) -> SessionResult<f64>;
    /// Cancelled once the Harness running the task closes, or its Session
    /// fails, unlike [`TaskRuntime::signal`], which an abort mark aborts too:
    /// for cleanup a run does after its own abort mark, such as a tool's
    /// `cancel`. The default never cancels.
    fn close_signal(&self) -> CancellationToken {
        CancellationToken::new()
    }
    /// Forward a non-fatal failure; rejects once the invocation ended.
    fn report(&self, message: String) -> SessionResult<()>;
    /// Forward a fixed-field report about this task.
    fn report_info(&self, info: ReportInfo);
    /// Call `callback` once after about `delay_ms` on the Harness timer, for
    /// pacing work inside a phase. The invocation's end disarms it.
    fn set_timer(
        &self,
        callback: Arc<dyn Fn() + Send + Sync>,
        delay_ms: u64,
    ) -> SessionResult<TimerDisarm>;
    /// Sleep until the Harness clock reaches `until`, then resume at `checkpoint`.
    async fn sleep_until(
        &self,
        until: f64,
        checkpoint: JsonValue,
        context: &Context,
    ) -> SessionResult<()>;
    /// Sleep until `until` (when set), or until one of `signals` holds a value
    /// no wake used; then resume at `checkpoint`.
    async fn sleep_on(
        &self,
        until: Option<f64>,
        signals: Vec<SignalKey>,
        checkpoint: JsonValue,
        context: &Context,
    ) -> SessionResult<()> {
        let change: TaskCommitFn = Arc::new(move |_tx, _current| {
            let checkpoint = checkpoint.clone();
            let signals = signals.clone();
            Box::pin(
                async move { Ok(Some(NextTaskState::sleeping_on(checkpoint, until, signals))) },
            )
        });
        self.commit(change, context).await
    }
}

/// Erased executable task definition stored in the registry (upstream `AnyTask`).
///
/// Upstream indexes a phase map by `checkpoint.phase`; the Rust port dispatches
/// on the phase name inside [`TaskDefinition::run_phase`] (registered FORM
/// difference, V17-14 §7.3).
#[async_trait]
pub trait TaskDefinition: Send + Sync {
    /// Registered definition name.
    fn name(&self) -> &str;
    /// Definition version.
    fn version(&self) -> u64;
    /// Initial checkpoint for a new task (`definition.initial`).
    fn initial(&self) -> JsonValue;
    /// Run one phase handler; must commit a changed checkpoint or a terminal outcome.
    ///
    /// The default returns `Ok(())` without a durable change, so a definition
    /// that omits its dispatch faults the task (no durable progress).
    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let _ = (phase, task, runtime, context);
        Ok(())
    }
    /// Run after an abort mark in a fresh invocation; must commit a terminal outcome.
    async fn abort(
        &self,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let _ = (task, runtime, context);
        Ok(())
    }
    /// Convert a record stored by an older supported version; runs at reservation.
    fn migrate(
        &self,
        input: JsonValue,
        checkpoint: JsonValue,
        from_version: u64,
    ) -> Option<Migration> {
        let _ = (input, checkpoint, from_version);
        None
    }
    /// Whether this definition implements [`TaskDefinition::migrate`].
    ///
    /// Upstream tests `migrate !== undefined`; Rust records it explicitly so
    /// scheduling can take over a newer definition only when it can migrate.
    fn has_migration(&self) -> bool {
        false
    }
}

/// Dyn-compatible task definition (upstream `AnyTask["definition"]`).
pub type AnyTaskDef = dyn TaskDefinition;

/// Erased executable task definition reference.
pub type AnyTask = Arc<AnyTaskDef>;

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

/// Whether the tools of one round run at once or in call order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolExecutionMode {
    /// Run every offered call at once.
    Parallel,
    /// Run one call at a time in call order.
    Sequential,
}

/// How many queued items of one mode a boundary places.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueMode {
    /// Place every queued item.
    #[serde(rename = "all")]
    All,
    /// Place only the first queued item.
    #[serde(rename = "one-at-a-time")]
    OneAtATime,
}

/// Post-tools controls requested by a tool result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolControl {
    /// Tool names added to the agent after the round.
    pub add_tools: Option<Vec<String>>,
    /// Whether the run terminates after the round.
    pub terminate: Option<bool>,
    /// Handoff text of a terminating run.
    pub handoff: Option<String>,
}

/// Severity of a [`ToolDiagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticSeverity {
    /// Informational remark.
    Info,
    /// Warning.
    Warn,
    /// Error.
    Error,
}

/// Remark about a call for the model and the UI; never part of the tool's data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiagnostic {
    /// Severity.
    pub severity: DiagnosticSeverity,
    /// Human-readable remark.
    pub message: String,
    /// Optional stable code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// Result of one tool execution, on three channels: `output` for the model,
/// `structured_output` for programs that call the tool, and `details` for UIs.
// FORM: upstream is generic over `TDetails` and omits absent fields; Rust fixes
// details to `JsonValue` and represents absent fields as `None`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolExecutionResult {
    /// Omitted: the retained `output()` text becomes the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Vec<ToolResultContent>>,
    /// For programs: required unless `is_error` when the tool declares a
    /// `structuredOutputSchema`, and validated against it; not allowed without
    /// one, where programs receive the output itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<JsonValue>,
    /// Whether the result is an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Omitted: the last `details()` value becomes the details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<JsonValue>,
    /// Added after those recorded through `api.diagnostic()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<ToolDiagnostic>>,
    /// Spend of the execution itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Post-tools controls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ToolControl>,
}

/// What `execute()` returns instead of a result to park the call (spec
/// suspendable §4; upstream `ToolPark<C>`, tagged by `kind`): kind `sleep`
/// until `until`, for `signals`, or both; or kind `wait` for tasks the call's
/// task owns (`on`). The call holds no invocation meanwhile, then runs
/// `execute()` again with the same arguments, `api.wake` saying why, and
/// `api.checkpoint` set to `checkpoint`. A park carries no result field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolPark {
    /// Sleep until `until` (when set), or one of `signals` holds a value.
    Sleep {
        /// What the next run reads as `api.checkpoint`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<JsonValue>,
        /// Deadline on the Harness clock.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<f64>,
        /// Signal keys the sleep wakes on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signals: Option<Vec<SignalKey>>,
    },
    /// Wait for the owned tasks in `on`.
    Wait {
        /// What the next run reads as `api.checkpoint`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<JsonValue>,
        /// Tasks the call's task owns.
        on: Vec<TaskId>,
        /// How the wait reacts to endings (`any` resumes once one is terminal).
        policy: JoinPolicy,
    },
}

impl ToolPark {
    /// The park's tag (`"sleep"` / `"wait"`).
    pub fn kind(&self) -> &'static str {
        match self {
            ToolPark::Sleep { .. } => "sleep",
            ToolPark::Wait { .. } => "wait",
        }
    }

    /// The checkpoint the next run reads as `api.checkpoint`.
    pub fn checkpoint(&self) -> Option<&JsonValue> {
        match self {
            ToolPark::Sleep { checkpoint, .. } | ToolPark::Wait { checkpoint, .. } => {
                checkpoint.as_ref()
            }
        }
    }
}

/// What a tool's `execute()` returns: a result, or a park (upstream
/// `ToolExecutionResult | ToolPark`, told apart by `kind`). Code that calls a
/// tool's `execute()` itself, such as a wrapper or a test, handles parks.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)] // the result is the common case; boxing it would change every tool
pub enum ToolReturned {
    /// The call's result.
    Result(ToolExecutionResult),
    /// The call parks; `execute()` runs again once woken.
    Park(ToolPark),
}

impl From<ToolExecutionResult> for ToolReturned {
    fn from(result: ToolExecutionResult) -> Self {
        ToolReturned::Result(result)
    }
}

impl ToolReturned {
    /// Whether `execute()` returned a park rather than a result.
    pub fn is_park(&self) -> bool {
        matches!(self, ToolReturned::Park(_))
    }
}

/// Result of a nested call, as `executeTool()` returns it. Programs read
/// `structured_output`; the output for the model is not kept, and `control`
/// does not apply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedToolExecutionResult {
    /// The nested call's tool task.
    pub task_id: TaskId,
    /// The tool's value for programs; absent on an error result the Harness
    /// wrote itself (unavailable, invalid, blocked, interrupted, aborted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<JsonValue>,
    /// The tool ran and declares `structuredOutputSchema`: `structured_output`
    /// is its value, not its output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<bool>,
    /// Whether the result is an error.
    pub is_error: bool,
    /// UI details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<JsonValue>,
    /// Diagnostics, including what went wrong for a Harness error.
    #[serde(default)]
    pub diagnostics: Vec<ToolDiagnostic>,
    /// Spend of the execution itself; already counted under the nested tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Execution time of the attempt that produced the result; absent when it
    /// never executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// What an environment dropped before one output chunk; the V17-15 env
/// domain's `ShellOutputSkip` is the canonical shape.
pub use crate::env::types::ShellOutputSkip as OutputSkip;
/// Output bounds handed to an environment; the V17-15 env domain's
/// `ShellOutputWindow` is the canonical shape.
pub use crate::env::types::ShellOutputWindow as OutputWindow;

/// Which end of a bounded output buffer is retained (`ShellOutputWindow.retain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputRetain {
    /// Keep the head.
    Head,
    /// Keep the tail.
    Tail,
}

/// Failure surface of one tool execution.
pub type ToolExecuteError = Box<dyn std::error::Error + Send + Sync>;

/// Executable tool body (upstream `ToolRegistration.execute`/`cancel`). The
/// `Any` bound lets the Harness tell a wrapper's composite from a base tool
/// (see `crate::harness::parks::wrap_composite`).
///
/// FORM: upstream's single `execute(): Promise<ToolExecutionResult | ToolPark>`
/// is split so a tool that never parks implements only
/// [`ToolExecute::execute_result`], the result-only body, and takes the
/// default [`ToolExecute::execute`], which returns the union [`ToolReturned`].
/// A tool that parks overrides `execute` (and may leave `execute_result` at its
/// default, which the Harness never calls for it). A wrapper built on a base
/// overrides `execute` and calls the base's `execute`, so a base's park
/// passes through unchanged.
#[async_trait]
pub trait ToolExecute: Send + Sync + std::any::Any {
    /// Execute one call: a result, or a park the Harness wakes the call for.
    async fn execute(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<ToolReturned, ToolExecuteError> {
        Ok(ToolReturned::Result(
            self.execute_result(args, api, context).await?,
        ))
    }

    /// The result-only body of `execute()`: the default `execute` wraps it. A
    /// tool that parks overrides `execute` and may leave this as its default.
    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Err("ToolExecute: neither execute nor execute_result is implemented".into())
    }

    /// Clean up the external work of a call that parked, when it is aborted
    /// while no code of the tool runs (spec suspendable §4.2): `api.checkpoint`
    /// is the last park's, `api.wake` undefined, and it starts no nested calls
    /// or tasks. May run more than once, so idempotent. A throw is reported
    /// and the call still ends. The default does nothing.
    async fn cancel(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<(), ToolExecuteError> {
        Ok(())
    }

    /// Whether this tool implements [`ToolExecute::cancel`] (upstream
    /// `tool.cancel !== undefined`): the Harness runs nothing for a cleanup a
    /// tool does not have. An implementor that overrides `cancel` must
    /// override this too.
    fn has_cancel(&self) -> bool {
        false
    }
}

/// Exponential/linear bounds retained for a tool's running output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputLimits {
    /// Maximum retained bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Maximum retained lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u64>,
    /// Retained end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain: Option<OutputRetain>,
}

impl Serialize for OutputRetain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            OutputRetain::Head => "head",
            OutputRetain::Tail => "tail",
        })
    }
}

impl<'de> Deserialize<'de> for OutputRetain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "head" => Ok(OutputRetain::Head),
            "tail" => Ok(OutputRetain::Tail),
            other => Err(serde::de::Error::custom(format!(
                "unknown output retain {other}"
            ))),
        }
    }
}

/// Whether an interrupted execution may rerun on recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolReplay {
    /// May rerun on recovery.
    Safe,
    /// Must not rerun (upstream default).
    #[default]
    Unsafe,
}

/// Who may call a tool: the model, other tools through `executeTool()`, or
/// both (default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolCaller {
    /// The model may call the tool.
    Model,
    /// Other tools (nested calls, code mode) may call the tool.
    Tools,
}

/// Executable tool registered in a registry.
///
/// Only the pi-ai [`Tool`] fields enter the transcript; the extra fields drive
/// the harness. Upstream spreads the pi-ai `Tool`; Rust keeps it nested and
/// exposes accessors.
// FORM: upstream `ToolRegistration = Tool & {...}`; Rust nests `tool`.
#[derive(Clone)]
pub struct ToolRegistration {
    /// pi-ai tool declaration entering the transcript.
    pub tool: Tool,
    /// The tool's own code-mode namespace, over its extension's: an extension
    /// whose tools fall into several namespaces (one per MCP server) declares
    /// each with its tools.
    pub namespace: Option<ToolNamespace>,
    /// Whether a rerun on recovery is allowed.
    pub replay: ToolReplay,
    /// Default execution mode for this tool.
    pub execution_mode: Option<ToolExecutionMode>,
    /// Repair arguments models commonly get wrong before validation.
    pub prepare_arguments:
        Option<Arc<dyn Fn(&JsonValue) -> Result<JsonValue, String> + Send + Sync>>,
    /// Bounds retained for this tool's running output.
    pub output_limits: Option<OutputLimits>,
    /// Schema of `structuredOutput`, which programs that call the tool receive.
    /// Omitted: they receive the result's bounded output.
    pub structured_output_schema: Option<JsonValue>,
    /// Who may call the tool; absent: the model and other tools.
    pub callers: Option<Vec<ToolCaller>>,
    /// Not offered to the model until loaded through `modelTools`; other tools
    /// can call it any time.
    pub deferred: bool,
    /// Executable body.
    pub execute: Arc<dyn ToolExecute>,
}

impl ToolRegistration {
    /// A copy whose `execute` is `execute` (the base's park recorder, or the
    /// composite marker).
    pub(crate) fn with_execute(&self, execute: Arc<dyn ToolExecute>) -> Self {
        Self {
            execute,
            ..self.clone()
        }
    }
}

impl std::fmt::Debug for ToolRegistration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistration")
            .field("name", &self.tool.name)
            .field("replay", &self.replay)
            .field("execution_mode", &self.execution_mode)
            .finish_non_exhaustive()
    }
}

impl ToolRegistration {
    /// Tool name.
    pub fn name(&self) -> &str {
        &self.tool.name
    }

    /// Whether `caller` may call this tool (upstream `callers` default both).
    pub fn callable_by(&self, caller: ToolCaller) -> bool {
        match &self.callers {
            None => true,
            Some(callers) => callers.contains(&caller),
        }
    }
}

/// One installed tool with its owning extension (upstream `tools()` element).
#[derive(Clone)]
pub struct ToolRef {
    /// Owning extension.
    pub extension: Arc<Extension>,
    /// Installed tool.
    pub tool: ToolRegistration,
}

/// One installed section with its owning extension (upstream `sections()` element).
#[derive(Clone)]
pub struct SectionRef {
    /// Owning extension.
    pub extension: Arc<Extension>,
    /// Installed section.
    pub section: PromptSection,
}

// ---------------------------------------------------------------------------
// Prompt sections, hooks, extensions, registry
// ---------------------------------------------------------------------------

/// Execution environment of one conversation (`ExecutionEnv`); the V17-15 env
/// domain is the canonical surface ([`crate::env::types::ExecutionEnv`]) and
/// V17-14's marker trait is replaced by it.
pub use crate::env::types::ExecutionEnv;

/// Future returned by [`PromptSection::render`].
pub type PromptRenderFuture = Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>;

/// Render body of a system prompt section.
// FORM: upstream passes borrowed `input`/`context` and may return a promise;
// Rust passes owned clones and always returns a boxed future.
pub type PromptRender = Arc<dyn Fn(PromptInput, Context) -> PromptRenderFuture + Send + Sync>;

/// Reads committed documents without a mutable transaction (`DocumentReader`).
#[async_trait]
pub trait DocumentReader: Send + Sync {
    /// Read the current value of one document, or `None` when absent.
    async fn snapshot(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> Result<Option<JsonObject>, SessionError>;
}

/// Input to system prompt section rendering for one request preparation.
#[derive(Clone)]
pub struct PromptInput {
    /// Conversation being prepared.
    pub conversation_id: ConversationId,
    /// The request's resolution; `agent.tools` are the offered tools.
    pub agent: Agent,
    /// Environment built for this preparation, if any.
    pub env: Option<Arc<dyn ExecutionEnv>>,
    /// Sections already in effect after replaying the active transcript.
    pub shown: BTreeMap<String, String>,
    /// Committed document reads.
    pub read: Arc<dyn DocumentReader>,
}

/// One system prompt section.
#[derive(Clone)]
pub struct PromptSection {
    /// Stable section key.
    pub key: String,
    /// Render body.
    pub render: PromptRender,
    /// Whether the text is wrapped as `<key>\n...\n</key>` (upstream default true).
    pub tag: bool,
}

/// Handlers of one hook registration (upstream `HooksOf<K>`).
// FORM: upstream types handlers by the task's hook generic; Rust erases to the
// known built-in hook interfaces plus a custom box.
#[derive(Clone)]
pub enum HookHandlers {
    /// Built-in generation hooks.
    Generation(Arc<dyn GenerationHooks>),
    /// Built-in tool hooks.
    Tool(Arc<dyn ToolHooks>),
    /// Built-in compaction hooks.
    Compaction(Arc<dyn CompactionHooks>),
    /// Hooks of an extension-defined task.
    Custom(Arc<dyn std::any::Any + Send + Sync>),
}

/// Built by `hook()`; matches tasks by name.
#[derive(Clone)]
pub struct HookRegistration {
    /// Task name the handlers target.
    pub task: String,
    /// Handler bundle.
    pub handlers: HookHandlers,
}

/// Built by `wrapTool()`/`wrapSection()`; targets a tool name or a section key.
#[derive(Clone)]
pub enum Wrap {
    /// Wrap the tool with `tool`'s name.
    Tool {
        /// Target tool name.
        tool: String,
        /// Pure wrapper.
        wrap: Arc<dyn Fn(ToolRegistration) -> ToolRegistration + Send + Sync>,
    },
    /// Wrap the section with `key`.
    Section {
        /// Target section key.
        key: String,
        /// Pure wrapper.
        wrap: Arc<dyn Fn(PromptSection) -> PromptSection + Send + Sync>,
    },
}

/// A named group of tools for code mode: the extension that brings the tools
/// declares it (upstream `ToolNamespace`). `description` is one line, shown
/// in the `codemode` prompt section; `instructions` is the longer how-to,
/// returned only by `describeNamespace()`; `searchTools()` searches both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolNamespace {
    /// Namespace name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Longer instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Its tools may still arrive (an MCP server connecting). A script may call
    /// `<name>__<tool>` before it is registered; the nested call waits for it,
    /// a minute at most, and runs once it is there. Once the namespace is no
    /// longer pending (the first declaration of its name decides), a tool still
    /// missing fails as unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<bool>,
}

/// Named bundle of code installed in a registry and selected by name.
#[derive(Clone, Default)]
pub struct Extension {
    /// Extension name.
    pub name: String,
    /// The code-mode namespace of this extension's tools (a tool named by
    /// several extensions belongs to the first). The `codemode` section lists
    /// it while the extension is selected, also before it has any tools.
    pub namespace: Option<ToolNamespace>,
    /// Namespaces it declares besides its own and its tools', such as those of
    /// MCP servers whose tools are not there yet.
    pub namespaces: Vec<ToolNamespace>,
    /// Offered tools.
    pub tools: Vec<ToolRegistration>,
    /// Offered prompt sections.
    pub sections: Vec<PromptSection>,
    /// Hook registrations.
    pub hooks: Vec<HookRegistration>,
    /// Wrappers applied where this extension is selected.
    pub wraps: Vec<Wrap>,
    /// Task definitions resolved by name for every task.
    pub tasks: Vec<AnyTask>,
}

impl std::fmt::Debug for Extension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Extension")
            .field("name", &self.name)
            .field("namespace", &self.namespace)
            .field("tools", &self.tools)
            .field("sections", &self.sections.len())
            .field("hooks", &self.hooks.len())
            .field("wraps", &self.wraps.len())
            .field("tasks", &self.tasks.len())
            .finish()
    }
}

/// Immutable view of one published registry state.
// FORM: upstream returns readonly arrays; Rust returns owned vectors.
pub trait RegistrySnapshot: Send + Sync {
    /// Installed extensions in install order.
    fn installed(&self) -> Vec<Arc<Extension>>;
    /// The installed extension with `name`.
    fn extension(&self, name: &str) -> Option<Arc<Extension>>;
    /// Every installed tool with its extension, in install order.
    fn tools(&self) -> Vec<ToolRef>;
    /// Every installed section with its extension, in install order.
    fn sections(&self) -> Vec<SectionRef>;
    /// Built-in and installed task definitions.
    fn tasks(&self) -> Vec<AnyTask>;
    /// The task definition with `name`.
    fn task(&self, name: &str) -> Option<AnyTask>;
}

/// Wakes the scheduler after a registry publication.
pub type RegistryListener = Arc<dyn Fn() + Send + Sync>;

/// Read side of a registry consumed by a Harness.
pub trait RegistryReader: Send + Sync {
    /// Immutable view of the whole current registry.
    fn snapshot(&self) -> Arc<dyn RegistrySnapshot>;
    /// Run `listener` synchronously after every publication.
    fn subscribe(&self, listener: RegistryListener) -> crate::session::Subscription;
}

/// Application-owned registry of extensions.
pub trait Registry: RegistryReader {
    /// Install `extension`, replacing the installed one with its name in place.
    fn install(&self, extension: Extension) -> Result<(), RegistryError>;
    /// Remove the installed extension with `extension.name`.
    fn uninstall(&self, extension: &Extension);
}

/// Failure modes of registry installation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    /// Two extensions (or an extension and a built-in) claim one task name.
    #[error("Task {name} of extension {extension} is already installed")]
    DuplicateTaskName {
        /// Claimed task name.
        name: String,
        /// Claiming extension.
        extension: String,
    },
    /// One extension declares two tools with the same name.
    #[error("Extension {extension} has two tools named {name}")]
    DuplicateToolName {
        /// Extension name.
        extension: String,
        /// Duplicated tool name.
        name: String,
    },
    /// A section key does not match the allowed shape.
    #[error("Section key {key:?} must match {pattern}")]
    InvalidSectionKey {
        /// Offending key.
        key: String,
        /// Required pattern.
        pattern: &'static str,
    },
    /// A section uses the reserved `instructions` key.
    #[error("Section key {key} is reserved for the agent's instructions")]
    ReservedSectionKey {
        /// Offending key.
        key: String,
    },
    /// One extension declares two sections with the same key.
    #[error("Extension {extension} has two sections with key {key}")]
    DuplicateSectionKey {
        /// Extension name.
        extension: String,
        /// Duplicated key.
        key: String,
    },
    /// A task definition's kind is not a valid identity.
    #[error("{problem}")]
    InvalidTaskName {
        /// Extension declaring the task (`<builtin>` for built-ins).
        extension: String,
        /// Offending task name.
        name: String,
        /// Why it is invalid.
        problem: String,
    },
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

/// Stored extension selection of one conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtensionsSelection {
    /// Select exactly these extensions, in order.
    List(Vec<String>),
    /// Edit the host default selection.
    Edit {
        /// Names appended to the default selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add: Option<Vec<String>>,
        /// Names removed from the default selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove: Option<Vec<String>>,
    },
}

/// Stored tool filter of one conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolsSelection {
    /// Offer exactly these tools, in order.
    List(Vec<String>),
    /// Remove these tools.
    Remove {
        /// Removed tool names.
        remove: Vec<String>,
    },
}

/// Stored filter of the enabled model-callable tools one conversation offers.
/// Never widens: other tools can still call the ones it leaves out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelToolsSelection {
    /// Offer exactly these tools, in order, deferred ones too.
    List(Vec<String>),
    /// Every non-deferred tool except `remove`, then the deferred tools in
    /// `add`, in add order.
    Edit {
        /// Names removed from the offered set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remove: Option<Vec<String>>,
        /// Deferred tool names loaded into the offered set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        add: Option<Vec<String>>,
    },
}

/// Stored choices of one conversation; names, not objects.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentState {
    /// Model reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    /// Thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ModelThinkingLevel>,
    /// Extension selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<ExtensionsSelection>,
    /// Tool filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsSelection>,
    /// Filter of the enabled model-callable tools the model is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_tools: Option<ModelToolsSelection>,
    /// Free-form instructions rendered as the section `instructions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Environment working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Maximum tool rounds of one run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u64>,
    /// Conversation-specific compaction settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionSettings>,
}

/// Edit of a stored extension selection.
#[derive(Clone, Default)]
pub struct ExtensionsEdit {
    /// Extensions appended to the stored selection.
    pub add: Option<Vec<Arc<Extension>>>,
    /// Extensions removed from the stored selection.
    pub remove: Option<Vec<Arc<Extension>>>,
}

/// Extension change carried by [`AgentChange`].
#[derive(Clone)]
pub enum ExtensionsChange {
    /// Replace the stored selection with exactly these extensions.
    List(Vec<Arc<Extension>>),
    /// Edit the stored selection.
    Edit(ExtensionsEdit),
}

/// Tool change carried by [`AgentChange`].
#[derive(Clone)]
pub enum ToolsChange {
    /// Replace the stored filter with exactly these tools, in order.
    List(Vec<ToolRegistration>),
    /// Remove these tools.
    Remove(Vec<ToolRegistration>),
}

/// Model-tools change carried by [`AgentChange`].
#[derive(Clone)]
pub enum ModelToolsChange {
    /// Replace the stored filter with exactly these tools, in order.
    List(Vec<ToolRegistration>),
    /// Edit the stored filter: remove and/or add deferred tools.
    Edit {
        /// Removed tools.
        remove: Option<Vec<ToolRegistration>>,
        /// Added (deferred) tools.
        add: Option<Vec<ToolRegistration>>,
    },
}

/// A change to `pi.agent`: a given field replaces the stored one, `null` clears
/// it, `undefined` changes nothing.
// FORM: Rust models upstream `field?: T | null` as `Option<Option<T>>`
// (outer `None` = absent, inner `None` = clear).
#[derive(Clone, Default)]
pub struct AgentChange {
    /// Model change.
    pub model: Option<Option<ModelRef>>,
    /// Thinking-level change.
    pub thinking_level: Option<Option<ModelThinkingLevel>>,
    /// Extension-selection change.
    pub extensions: Option<Option<ExtensionsChange>>,
    /// Tool-filter change.
    pub tools: Option<Option<ToolsChange>>,
    /// Model-tools filter change.
    pub model_tools: Option<Option<ModelToolsChange>>,
    /// Instructions change.
    pub instructions: Option<Option<String>>,
    /// Working-directory change.
    pub cwd: Option<Option<String>>,
    /// Maximum-turn change; inner `None` clears the limit.
    pub max_turns: Option<Option<u64>>,
    /// Whole compaction-settings replacement; inner `None` clears it.
    pub compaction: Option<Option<CompactionSettings>>,
}

/// A conversation's agent resolved against a registry snapshot and the settings.
#[derive(Clone)]
pub struct Agent {
    /// Resolved model.
    pub model: Option<ModelRef>,
    /// Resolved thinking level.
    pub thinking_level: ModelThinkingLevel,
    /// Selected extensions.
    pub extensions: Vec<Arc<Extension>>,
    /// Tools a request offers, in order.
    pub tools: Vec<ToolRegistration>,
    /// Tools nested calls (`executeTool()`) resolve among, in order: enabled
    /// and callable by tools.
    pub callable: Vec<ToolRegistration>,
    /// Enabled deferred tools the model may call and is not offered yet, in
    /// registry order: what `tool_search` loads.
    pub deferred: Vec<ToolRegistration>,
    /// Extension sections, then `instructions` when set.
    pub sections: Vec<PromptSection>,
    /// Free-form instructions.
    pub instructions: Option<String>,
    /// Environment working directory.
    pub cwd: Option<String>,
    /// Maximum tool rounds of one run.
    pub max_turns: Option<u64>,
    /// Conversation-specific compaction settings.
    pub compaction: Option<CompactionSettings>,
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Curated pi-ai request options; absent fields use pi-ai defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationStreamOptions {
    /// Transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    /// Request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Provider/SDK retries inside one request attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// Maximum provider retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<u64>,
    /// Extra request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Prompt cache retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    /// Deferred-response opt-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredOption>,
}

/// Deferred-response opt-in (`deferred?: boolean | { window? }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeferredOption {
    /// Plain enable/disable flag.
    Enabled(bool),
    /// Windowed enable.
    Window {
        /// Requested window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<DeferredWindow>,
    },
}

/// Provider-side deferred retention window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeferredWindow {
    /// Fifteen minutes.
    #[serde(rename = "15m")]
    Min15,
    /// One hour.
    #[serde(rename = "1h")]
    Hour1,
    /// Twenty-four hours.
    #[serde(rename = "24h")]
    Hour24,
}

/// Durable generation attempt retries (JSON shape of pi-ai `RetryPolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationRetryPolicy {
    /// Whether retries are enabled.
    pub enabled: bool,
    /// Maximum attempts after the first.
    pub max_retries: u32,
    /// Base delay in milliseconds.
    pub base_delay_ms: u64,
    /// Maximum delay the agent grows to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_delay_ms: Option<u64>,
}

/// Partial retry policy (upstream `Partial<ConversationRetryPolicy>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConversationRetryPolicyPatch {
    /// Whether retries are enabled.
    pub enabled: Option<bool>,
    /// Maximum attempts after the first.
    pub max_retries: Option<u32>,
    /// Base delay in milliseconds.
    pub base_delay_ms: Option<u64>,
    /// Maximum delay.
    pub max_agent_delay_ms: Option<u64>,
}

/// Automatic compaction thresholds (spec §8.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionPolicy {
    /// Threshold and overflow compaction.
    pub enabled: bool,
    /// Room kept free for the answer.
    pub reserve_tokens: u64,
    /// Approximate recent context kept verbatim.
    pub keep_recent_tokens: u64,
    /// Background compaction threshold offset; `0` disables it.
    pub background_tokens: u64,
}

/// Partial compaction policy (upstream `Partial<CompactionPolicy>`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompactionPolicyPatch {
    /// Whether compaction is enabled.
    pub enabled: Option<bool>,
    /// Reserved answer room.
    pub reserve_tokens: Option<u64>,
    /// Verbatim recent context.
    pub keep_recent_tokens: Option<u64>,
    /// Background threshold offset.
    pub background_tokens: Option<u64>,
    /// Per-model overrides keyed by exact `provider/modelId`.
    pub model_overrides: std::collections::BTreeMap<String, CompactionPolicyPatch>,
}

/// Conversation-specific compaction settings and per-model overrides.
pub type CompactionSettings = CompactionPolicyPatch;

/// How often running progress is committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressPolicy {
    /// Minimum pause between answer commits.
    pub partial_interval_ms: u64,
    /// Minimum pause between running tool-output commits.
    pub output_interval_ms: u64,
    /// Deferred progress persistence deadline; `None` waits for a read/write or close.
    #[serde(default = "default_persist_within_ms")]
    pub persist_within_ms: Option<u64>,
}

fn default_persist_within_ms() -> Option<u64> {
    Some(1000)
}

/// Partial progress policy (upstream `Partial<ProgressPolicy>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProgressPolicyPatch {
    /// Answer commit interval.
    pub partial_interval_ms: Option<u64>,
    /// Tool-output commit interval.
    pub output_interval_ms: Option<u64>,
    /// Outer `None` leaves the default; inner `None` disables the deadline.
    pub persist_within_ms: Option<Option<u64>>,
}

/// Why a compaction runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CompactionReason {
    /// `compact()`.
    Manual,
    /// A threshold in generation preparation.
    Threshold,
    /// A context overflow.
    Overflow,
}

/// Result of a compaction summary placement.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    /// Blocking compaction summary entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<EntryId>,
    /// Conversation-owned compaction summary submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<SubmissionId>,
}

/// How many restarts a task may survive before its terminal failure (`restartLimit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartLimit {
    /// End a task after this many consecutive restarts.
    Limited(u64),
    /// Never park (upstream `Infinity`).
    Infinite,
}

impl RestartLimit {
    /// The numeric limit, or `None` for `Infinite`.
    pub fn limit(self) -> Option<u64> {
        match self {
            RestartLimit::Limited(limit) => Some(limit),
            RestartLimit::Infinite => None,
        }
    }
}

/// What a failed run does with the inputs queued behind it (`afterFailedRun`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AfterFailedRun {
    /// Leave them queued until the next input or queued write.
    #[default]
    Keep,
    /// Start the next run with them, as an answer would.
    Continue,
    /// Settle them `unanswered` with reason `run_failed`.
    Withdraw,
}

/// Harness-wide run policy as supplied by the host.
#[derive(Clone, Default)]
pub struct HarnessSettings {
    /// Default extension selection; absent: every installed extension.
    pub extensions: Option<Vec<Arc<Extension>>>,
    /// Request options.
    pub stream: Option<ConversationStreamOptions>,
    /// Retry policy overrides.
    pub retry: Option<ConversationRetryPolicyPatch>,
    /// Compaction policy overrides.
    pub compaction: Option<CompactionPolicyPatch>,
    /// Progress policy overrides.
    pub progress: Option<ProgressPolicyPatch>,
    /// Default tool execution mode.
    pub tool_execution: Option<ToolExecutionMode>,
    /// Steering queue mode.
    pub steering_mode: Option<QueueMode>,
    /// Follow-up queue mode.
    pub follow_up_mode: Option<QueueMode>,
    /// Idle context retention in milliseconds.
    pub context_retention_ms: Option<u64>,
    /// How long an unobserved document stays cached, in milliseconds;
    /// `f64::INFINITY` keeps documents (upstream `documentRetentionMs`).
    pub document_retention_ms: Option<f64>,
    /// What a failed run does with the inputs queued behind it.
    pub after_failed_run: Option<AfterFailedRun>,
    /// How many consecutive restarts park a task.
    pub restart_limit: Option<RestartLimit>,
}

/// Resolved settings: every field over its built-in default, objects merged.
#[derive(Clone)]
pub struct Settings {
    /// Default extension selection; absent: every installed extension.
    pub extensions: Option<Vec<Arc<Extension>>>,
    /// Request options.
    pub stream: ConversationStreamOptions,
    /// Retry policy.
    pub retry: ConversationRetryPolicy,
    /// Compaction policy.
    pub compaction: CompactionPolicy,
    /// Per-model compaction overrides.
    pub compaction_overrides: std::collections::BTreeMap<String, CompactionPolicyPatch>,
    /// Progress policy.
    pub progress: ProgressPolicy,
    /// Default tool execution mode.
    pub tool_execution: ToolExecutionMode,
    /// Steering queue mode.
    pub steering_mode: QueueMode,
    /// Follow-up queue mode.
    pub follow_up_mode: QueueMode,
    /// Idle context retention in milliseconds.
    pub context_retention_ms: u64,
    /// How long an unobserved document stays cached, in milliseconds.
    pub document_retention_ms: f64,
    /// What a failed run does with the inputs queued behind it.
    pub after_failed_run: AfterFailedRun,
    /// How many consecutive restarts park a task.
    pub restart_limit: RestartLimit,
}

/// pi-ai model access: a fixed catalog, or a function returning the current one,
/// read at each use so a host can replace its model configuration.
#[derive(Clone)]
pub enum ModelsSource {
    /// One catalog.
    Fixed(Models),
    /// The current catalog, read at each use.
    Dynamic(Arc<dyn Fn() -> Models + Send + Sync>),
}

impl ModelsSource {
    /// The catalog to use now.
    pub fn current(&self) -> Models {
        match self {
            ModelsSource::Fixed(models) => models.clone(),
            ModelsSource::Dynamic(current) => current(),
        }
    }
}

impl From<Models> for ModelsSource {
    fn from(models: Models) -> Self {
        ModelsSource::Fixed(models)
    }
}

/// Run settings: fixed values, or a function returning the current ones, read
/// at each use.
#[derive(Clone)]
// The upstream union holds the settings object directly on its fixed arm.
#[allow(clippy::large_enum_variant)]
pub enum SettingsSource {
    /// One set of settings.
    Fixed(HarnessSettings),
    /// The current settings; `None` means the built-in defaults.
    Dynamic(Arc<dyn Fn() -> Option<HarnessSettings> + Send + Sync>),
}

impl SettingsSource {
    /// The settings to use now.
    pub fn current(&self) -> Option<HarnessSettings> {
        match self {
            SettingsSource::Fixed(settings) => Some(settings.clone()),
            SettingsSource::Dynamic(current) => current(),
        }
    }
}

impl From<HarnessSettings> for SettingsSource {
    fn from(settings: HarnessSettings) -> Self {
        SettingsSource::Fixed(settings)
    }
}

/// What `HarnessOptions.env` builds an environment for.
#[derive(Clone)]
pub struct EnvTarget {
    /// Conversation being built.
    pub conversation_id: ConversationId,
    /// The conversation's agent `cwd`.
    pub cwd: Option<String>,
    /// Committed document reads.
    pub read: Arc<dyn DocumentReader>,
}

/// Environment factory (`HarnessOptions.env`).
pub type EnvFactory = Arc<
    dyn Fn(EnvTarget, Context) -> BoxFuture<'static, Option<Arc<dyn ExecutionEnv>>> + Send + Sync,
>;

/// Default request identity for model calls made through a Harness.
pub fn default_harness_identity() -> rpi_ai::utils::identity::ClientIdentity {
    rpi_ai::utils::identity::ClientIdentity {
        attribution: Some(Some(rpi_ai::utils::identity::rpi_attribution())),
        ..Default::default()
    }
}

/// Harness construction options (`HarnessOptions`).
pub struct HarnessOptions {
    /// Host-owned content-free telemetry; phases and tools set attributes and
    /// events carrying durable record IDs, never content.
    pub telemetry: Option<crate::chord::telemetry::TelemetryContext>,
    /// pi-ai model access used by generation.
    pub models: ModelsSource,
    /// Request identity merged over [`default_harness_identity`]. An explicit
    /// `attribution: None` disables provider attribution headers.
    pub identity: Option<rpi_ai::utils::identity::ClientIdentity>,
    /// Application-owned registry reader.
    pub registry: Arc<dyn RegistryReader>,
    /// Host settings overrides, fixed or read at each use.
    pub settings: Option<SettingsSource>,
    /// Environment factory.
    pub env: Option<EnvFactory>,
    /// Runs in every commit that creates or forks a conversation.
    pub conversation_created: Option<ConversationCreatedHook>,
    /// Wall clock.
    pub now: Option<crate::session::NowFn>,
    /// Host timers; default `setTimeout`/tokio.
    pub set_timer: Option<SetTimer>,
    /// Wake the process for sleeping tasks instead of arming a timer.
    pub on_wake: Option<WakeFn>,
    /// Receives extension failures through one report channel.
    pub on_report: Option<ReportFn>,
    /// Load live state without recovery writes or any later commits.
    pub read_only: bool,
}

// ---------------------------------------------------------------------------
// Inspection and context views
// ---------------------------------------------------------------------------

/// Scheduling state of one harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheduling {
    /// Scheduling is not enabled.
    Paused,
    /// Scheduling is enabled.
    Running,
    /// The harness is closing.
    Closing,
}

/// Why a live task is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    /// No registered definition matches the task kind.
    MissingTask,
    /// The record is older than the registered definition and has no migration.
    TaskTooOld,
    /// The registered definition's migration failed.
    MigrationFailed,
}

/// What the scheduler would do with one live task.
#[derive(Debug, Clone)]
pub enum TaskInspectionState {
    /// An invocation is active.
    Running,
    /// The next pass reserves it.
    Pending {
        /// Whether its definition is newer and has a migration.
        migrates: bool,
    },
    /// Waits for these live tasks.
    Waiting {
        /// Waited task IDs.
        on: Vec<TaskId>,
    },
    /// Sleeps until the Harness clock reaches `until`, if set, or a signal it
    /// sleeps on arrives.
    Sleeping {
        /// Deadline on the Harness clock; absent for a sleep on signals only.
        until: Option<f64>,
    },
    /// Outcome held until its ordinary owned work drains.
    Completing,
    /// No registered definition can take it.
    Blocked {
        /// Why.
        reason: BlockedReason,
        /// Migration failure text, when any.
        error: Option<String>,
    },
}

/// Live task and what the scheduler would do with it.
#[derive(Debug, Clone)]
pub struct TaskInspection {
    /// Live task record.
    pub record: TaskRecord,
    /// Inspection state.
    pub state: TaskInspectionState,
}

/// Point-in-time view of live work.
#[derive(Debug, Clone)]
pub struct HarnessInspection {
    /// Scheduling state.
    pub scheduling: Scheduling,
    /// Live tasks.
    pub tasks: Vec<TaskInspection>,
    /// Queued and placed submissions, in ID order.
    pub submissions: Vec<SubmissionRecord>,
}

/// Raw active transcript and derived model context.
#[derive(Debug, Clone)]
pub struct ContextView {
    /// Newest applicable head marker, if any.
    pub head: Option<EntryRecord>,
    /// Raw active entries.
    pub entries: Vec<EntryRecord>,
    /// Per entry of `entries`, its model messages.
    pub contributions: Vec<Vec<Message>>,
    /// Model context for the next provider request.
    pub messages: Vec<Message>,
}

// ---------------------------------------------------------------------------
// Conversations and harness
// ---------------------------------------------------------------------------

/// Inside-creation-commit initializer (upstream `ConversationInit`).
pub type ConversationInit =
    Arc<dyn for<'a> Fn(&'a mut Transaction, ConversationId) -> SessionFuture<'a, ()> + Send + Sync>;

/// Options of `Conversation.abort()`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConversationAbortOptions {
    /// Cross background boundaries.
    pub background: bool,
}

/// Options of `Harness.create_conversation()`.
#[derive(Clone)]
pub struct ConversationCreateOptions {
    /// Ownership of the new conversation.
    pub ownership: ConversationOwnership,
    /// Applied in the creating commit.
    pub agent: Option<AgentChange>,
    /// Runs in the creating commit.
    pub init: Option<ConversationInit>,
}

/// Options of `Harness.root()`.
#[derive(Clone, Default)]
pub struct RootOptions {
    /// Applied when the root conversation is created.
    pub agent: Option<AgentChange>,
    /// Runs when the root conversation is created.
    pub init: Option<ConversationInit>,
}

/// Outcome of `Harness.abort_task()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskAbort {
    /// The abort mark was committed.
    Marked,
    /// The task is already terminal.
    Terminal,
}

/// Invocation-bound conversation operations for tasks and tools. `submit` and
/// `admit` take any submission, as `Conversation::submit()` and
/// `Conversation::admit()`: a subagent's conversation is an ordinary one, so a
/// tool may also continue it, and a task may admit a submission in the same
/// commit as its own writes (`runtime.commit()`); entries the admission
/// appends there carry the task's `byTaskId`. `admit` also rejects once the
/// invocation is aborted.
#[async_trait]
pub trait ConversationHandle: Send + Sync {
    /// Conversation identity.
    fn id(&self) -> ConversationId;
    /// Admit user input.
    async fn submit(
        &self,
        submission: InputSubmissionDraft,
        context: &Context,
    ) -> Result<Arc<dyn Submission>, SessionError>;
    /// Admit any submission in the caller's commit (upstream `admit(tx, draft)`,
    /// renamed from `submit(tx, draft)` in v1.6.1); the caller's commit carries
    /// its own context, so the invocation's abort is checked here.
    async fn admit(
        &self,
        tx: &mut Transaction,
        submission: SubmissionDraft,
    ) -> Result<SubmissionId, SessionError>;
    /// Withdraw queued inputs and abort the ordinary ownership scope.
    async fn abort(
        &self,
        context: &Context,
        options: ConversationAbortOptions,
    ) -> Result<(), SessionError>;
    /// Resolve when the ordinary ownership scope has no live non-background task.
    async fn wait_for_idle(&self, context: &Context) -> Result<(), SessionError>;
}

/// Stateless handle for one conversation, bound to the Harness that returned it.
// The upstream `commit<T>` / `viewState` / `watch` / `taskGraph` methods are the
// scheduler/view workers' surface; this seam carries the core set.
#[async_trait]
pub trait Conversation: Send + Sync {
    /// Conversation identity.
    fn id(&self) -> ConversationId;
    /// Resolve the current agent.
    async fn agent(&self, context: &Context) -> Result<Agent, SessionError>;
    /// Apply one agent change in its own commit.
    async fn configure(&self, change: AgentChange, context: &Context) -> Result<(), SessionError>;
    /// Admit user input or a passive entry write.
    async fn submit(
        &self,
        submission: SubmissionDraft,
        context: &Context,
    ) -> Result<Arc<dyn Submission>, SessionError>;
    /// `submit(tx, draft)` in the caller's commit (upstream `admit(tx, draft)`,
    /// renamed from `submit(tx, draft)` in v1.6.1). The Rust port keeps the
    /// transaction form on [`admit_submission`] and names the method
    /// `admit_transaction` to keep it apart from `submit`'s draft form.
    async fn admit_transaction(
        &self,
        tx: &mut Transaction,
        submission: SubmissionDraft,
    ) -> Result<SubmissionId, SessionError>;
    /// Admit a `pi.reset` write that starts a new context.
    async fn reset(&self, handoff: Option<String>, context: &Context) -> Result<(), SessionError>;
    /// Committed raw transcript and model context.
    async fn context(
        &self,
        context: &Context,
        at: Option<EntryId>,
    ) -> Result<ContextView, SessionError>;
    /// Fork-aware history of this conversation.
    async fn entries(
        &self,
        query: EntryQuery,
        limit: usize,
        cursor: Option<Cursor>,
        context: &Context,
    ) -> Result<Page<EntryRecord>, SessionError>;
    /// Fork this conversation at `at`.
    async fn fork(
        &self,
        at: EntryId,
        options: ConversationCreateOptions,
        context: &Context,
    ) -> Result<Arc<dyn Conversation>, SessionError>;
    /// Withdraw queued inputs, mark live tasks, and wait for idle.
    async fn abort(
        &self,
        context: &Context,
        options: ConversationAbortOptions,
    ) -> Result<(), SessionError>;
    /// Resolve when the ordinary ownership scope is idle.
    async fn wait_for_idle(&self, context: &Context) -> Result<(), SessionError>;
    /// Start a manual compaction and return its task (upstream `compact`).
    async fn compact(
        &self,
        instructions: Option<String>,
        context: &Context,
    ) -> Result<TaskId, SessionError>;
}

/// Durable agent harness over one Session.
#[async_trait]
pub trait Harness: Send + Sync {
    /// Enable task scheduling (idempotent; errors after close).
    fn resume(&self) -> Result<(), SessionError>;
    /// When this Session next needs a running process.
    fn wake(&self) -> Wake;
    /// Run a task parked by the restart limit again.
    /// Return the reserved root conversation, creating it when absent.
    async fn root(
        &self,
        context: &Context,
        options: RootOptions,
    ) -> Result<Arc<dyn Conversation>, SessionError>;
    /// Reacquire a conversation.
    async fn conversation(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> Result<Option<Arc<dyn Conversation>>, SessionError>;
    /// Create a conversation.
    async fn create_conversation(
        &self,
        options: ConversationCreateOptions,
        context: &Context,
    ) -> Result<Arc<dyn Conversation>, SessionError>;
    /// Read one task record.
    async fn get_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<Option<TaskRecord>, SessionError>;
    /// Live tasks and unsettled submissions.
    async fn inspect(&self, context: &Context) -> Result<HarnessInspection, SessionError>;
    /// Reacquire a submission.
    async fn submission(
        &self,
        id: SubmissionId,
        context: &Context,
    ) -> Result<Option<Arc<dyn Submission>>, SessionError>;
    /// Abort one submission scoped to a conversation.
    async fn abort_submission(
        &self,
        id: SubmissionId,
        context: &Context,
        conversation_id: Option<ConversationId>,
    ) -> Result<SubmissionAbortResult, SessionError>;
    /// Commit the abort mark, signal, and join an active run invocation.
    async fn abort_task(&self, id: TaskId, context: &Context) -> Result<TaskAbort, SessionError>;
    /// `tx.signal()` in a commit of its own: deliver `value` to task `task_id`
    /// under `key`. Enables scheduling, so a host arms its recovery wakeup
    /// first, as before `submit()`. Checks nothing about the caller.
    async fn signal(
        &self,
        task_id: TaskId,
        token: &SignalToken,
        key: &str,
        value: &JsonValue,
        context: &Context,
    ) -> Result<crate::signals::SignalResult, SessionError>;
    /// Resolve with the terminal receipt.
    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<SettledTask<JsonValue>, SessionError>;
    /// Resolve when the ordinary ownership scope of every ownerless conversation is idle.
    async fn wait_for_idle(&self, context: &Context) -> Result<(), SessionError>;
    /// Session total usage.
    async fn usage(
        &self,
        context: &Context,
    ) -> Result<crate::harness::usage::UsageState, SessionError>;
    /// Close the harness.
    async fn close(&self, context: &Context) -> Result<(), SessionError>;
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

/// What a hook may use: committed reads and the asking task's memos.
// FORM: upstream overloads `memo(name[, candidate])`; Rust splits them.
#[async_trait]
pub trait HookApi: Send + Sync {
    /// Asking task.
    fn task_id(&self) -> TaskId;
    /// Asking conversation.
    fn conversation_id(&self) -> ConversationId;
    /// pi-ai model catalog.
    fn models(&self) -> Models;
    /// The asking conversation's agent, resolved as `TaskRuntime::agent`.
    async fn agent(&self, context: &Context) -> Result<Agent, SessionError>;
    /// Read one memo.
    async fn memo(&self, name: &str, context: &Context) -> Result<Option<JsonValue>, SessionError>;
    /// Write one memo when absent, returning the retained value.
    async fn memo_set(
        &self,
        name: &str,
        value: JsonValue,
        context: &Context,
    ) -> Result<JsonValue, SessionError>;
    /// A signal key's committed state in the asking task, as `TaskRuntime::read_signal()`.
    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
        context: &Context,
    ) -> Result<Option<SignalState>, SessionError>;
    /// The Harness clock.
    fn now(&self) -> Result<f64, SessionError>;
    /// Current committed value of one document, or `None` when absent.
    async fn snapshot(
        &self,
        _token: &DocToken,
        _owner: DocOwner<'_>,
        _context: &Context,
    ) -> Result<Option<JsonObject>, SessionError> {
        Err(SessionError::message(
            "Document reads are unsupported by this hook API",
        ))
    }
    /// Read one entry visible in the asking conversation.
    async fn entry(
        &self,
        _id: EntryId,
        _context: &Context,
    ) -> Result<Option<EntryRecord>, SessionError> {
        Err(SessionError::message(
            "Raw entry history is unsupported by this hook API",
        ))
    }
    /// Read raw fork-aware history shared with the task runtime.
    async fn entries(
        &self,
        _query: EntryQuery,
        _limit: usize,
        _cursor: Option<Cursor>,
        _context: &Context,
    ) -> Result<Page<EntryRecord>, SessionError> {
        Err(SessionError::message(
            "Raw entry history is unsupported by this hook API",
        ))
    }
}

/// [`HookApi`] backed by one task invocation.
#[derive(Clone, Copy)]
pub(crate) struct RuntimeHookApi<'a> {
    /// Runtime of the invocation running the hook.
    pub runtime: &'a dyn TaskRuntime,
}

#[async_trait]
impl HookApi for RuntimeHookApi<'_> {
    fn task_id(&self) -> TaskId {
        self.runtime.task_id()
    }

    fn conversation_id(&self) -> ConversationId {
        self.runtime.conversation_id()
    }

    fn models(&self) -> Models {
        self.runtime.models()
    }

    async fn agent(&self, context: &Context) -> Result<Agent, SessionError> {
        self.runtime.agent(context).await
    }

    async fn memo(&self, name: &str, context: &Context) -> Result<Option<JsonValue>, SessionError> {
        self.runtime.memo(name, context).await
    }

    async fn memo_set(
        &self,
        name: &str,
        value: JsonValue,
        context: &Context,
    ) -> Result<JsonValue, SessionError> {
        self.runtime.memo_set(name, value, context).await
    }

    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
        context: &Context,
    ) -> Result<Option<SignalState>, SessionError> {
        self.runtime.read_signal(token, key, context).await
    }

    fn now(&self) -> Result<f64, SessionError> {
        self.runtime.now()
    }

    async fn snapshot(
        &self,
        token: &DocToken,
        owner: DocOwner<'_>,
        context: &Context,
    ) -> Result<Option<JsonObject>, SessionError> {
        self.runtime.snapshot(token, owner, context).await
    }

    async fn entry(
        &self,
        id: EntryId,
        context: &Context,
    ) -> Result<Option<EntryRecord>, SessionError> {
        self.runtime.entry(id, context).await
    }

    async fn entries(
        &self,
        query: EntryQuery,
        limit: usize,
        cursor: Option<Cursor>,
        context: &Context,
    ) -> Result<Page<EntryRecord>, SessionError> {
        self.runtime.entries(query, limit, cursor, context).await
    }
}

pub(crate) async fn contain_hook<T, F>(
    future: F,
    runtime: &dyn TaskRuntime,
    hook: &'static str,
    task_kind: &'static str,
) -> Option<T>
where
    F: Future<Output = T> + Send,
{
    match futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(future)).await {
        Ok(value) => Some(value),
        Err(payload) => {
            let message = crate::session::session::panic_message(payload);
            let _ = runtime.report(message);
            runtime.report_info(
                ReportInfo::new(ReportKind::ExtensionError)
                    .with_task(ReportTask::new(
                        runtime.task_id(),
                        task_kind,
                        runtime.conversation_id(),
                    ))
                    .with_callback(hook),
            );
            None
        }
    }
}

/// `beforeRequest` replacement payload.
#[derive(Debug, Clone)]
pub struct RequestMessages {
    /// Messages used for that request only.
    pub messages: Vec<Message>,
}

/// What an `onYield` hook or task decides (upstream `YieldDecision`, tagged
/// `continue` / `tasks`): a continuation appends a user message and continues
/// the run; tasks decide whether the answer stands while the run's inputs
/// stay open (`pi.live.run.yield`), and the first in creation order that
/// completes with a valid `continue` provides the continuation.
#[derive(Clone)]
pub enum YieldDecision {
    /// User input continuing the run.
    Continue(UserInput),
    /// Tasks the generation runs as its children before the answer stands.
    Tasks(Vec<HookTask>),
}

/// What an `afterTools` task completes with to end the run after this round
/// (upstream `AfterToolsDecision`): `null` is the empty decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AfterToolsDecision {
    /// End the run as a round whose calls all asked to terminate.
    pub terminate: Option<bool>,
}

/// What a `beforeTool` hook sleeps for (upstream `GateSleep`): a deadline,
/// signals, or both.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GateSleep {
    /// Deadline on the Harness clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<f64>,
    /// Signal keys the sleep wakes on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signals: Option<Vec<SignalKey>>,
}

/// `beforeTool` decision.
#[derive(Debug, Clone, Default)]
pub struct BeforeToolResult {
    /// Replacement arguments.
    pub arguments: Option<JsonObject>,
    /// Block reason.
    pub block: Option<String>,
    /// Park the call before it runs (spec suspendable §5): every wake, and
    /// every registry change, runs the whole `call` phase again, so a gate
    /// reads the key it waited on with `api.read_signal()` and passes, blocks,
    /// or sleeps on a new key. A sleep that breaks a rule ends the call
    /// `invalid_park`.
    pub sleep: Option<GateSleep>,
}

/// How a completed run is presented to after-run hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEndReason {
    Answer,
    Terminate,
}

/// The entry range and outcome of one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    pub reason: RunEndReason,
    pub first: Option<EntryId>,
    pub answer: EntryId,
    pub last: EntryId,
}

/// A task a hook (`afterTools`, `onYield`, `afterRun`) asks for, built by
/// `hookTask()` (upstream `HookTask`, renamed from `RunEndTask` in v1.6.0).
#[derive(Clone)]
pub struct HookTask {
    pub task: AnyTask,
    pub input: JsonValue,
}

/// Tasks requested by one hook (`afterTools`, `onYield`, `afterRun`).
#[derive(Clone, Default)]
pub struct HookTasks {
    pub tasks: Vec<HookTask>,
}

/// Provider-specific payload before one generation request is sent.
#[derive(Clone)]
pub struct ProviderRequest {
    pub model: rpi_ai::types::Model,
    pub payload: JsonValue,
}

/// Hooks of the built-in generation task.
#[async_trait]
pub trait GenerationHooks: Send + Sync {
    /// Replace only this generation request's provider payload.
    async fn before_provider_request(
        &self,
        _request: ProviderRequest,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<ProviderRequest> {
        None
    }

    /// Whether this hook implements [`GenerationHooks::after_run`]
    /// (upstream `typeof handlers.afterRun === "function"`): a run that
    /// answers waits for its tasks only when some hook does. An implementor
    /// that overrides `after_run` must override this too.
    fn has_after_run(&self) -> bool {
        false
    }

    /// Create children after the answer is durable and before the run settles.
    async fn after_run(
        &self,
        _run: RunSummary,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<HookTasks> {
        None
    }

    /// Before every request attempt.
    async fn before_request(
        &self,
        request: RequestMessages,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<RequestMessages>;
    /// Every terminal provider message, before classification.
    async fn after_response(
        &self,
        message: &AssistantMessage,
        api: &dyn HookApi,
        context: &Context,
    );
    /// A final answer; the first result wins. `Continue` appends a user
    /// message and continues the run. `Tasks` decide whether the answer
    /// stands (spec suspendable §6): the answer is appended, the run's
    /// inputs stay open (`LiveRun::yield`), the tasks run as the
    /// generation's children, and the first in creation order that completes
    /// with a `Continue` provides the continuation; without one the run ends
    /// with the answer.
    async fn on_yield(
        &self,
        answer: &AssistantMessage,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<YieldDecision>;
    /// After every tool of the round is terminal; `results` are the round's
    /// result entries in call order. Requested tasks of every hook,
    /// concatenated in extension order, run as the generation's children
    /// before the round ends; one that completes with `terminate: true`
    /// ends the run as a round whose calls all asked to terminate. A task
    /// answers the run otherwise by submitting a steer in its terminal commit.
    async fn after_tools(
        &self,
        assistant: EntryId,
        results: &[EntryId],
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<HookTasks>;
}

/// Hooks of the built-in tool task.
#[async_trait]
pub trait ToolHooks: Send + Sync {
    /// Before intent; `arguments` replace the call's arguments, and the first
    /// `block` or `sleep` stops the chain. A `sleep` parks the call before it
    /// runs (upstream gates, spec suspendable §5).
    ///
    /// A hook that returns `Err` is reported and decides nothing, so the call
    /// proceeds, where upstream's "a throw blocks" refuses it: a Rust hook
    /// that wants the call blocked returns a `block` [PARITY-shape].
    async fn before_tool(
        &self,
        call: &ToolHookCall,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<BeforeToolResult>;
    /// After execution, before the result entry; replaces the result.
    async fn after_tool(
        &self,
        call: &ToolHookCall,
        result: ToolExecutionResult,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<ToolExecutionResult>;
}

/// `beforeTool`/`afterTool` call: the call, and for a nested call its parent.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolHookCall {
    /// The tool call as the model issued it, or as `executeTool()` made it.
    pub call: ToolCall,
    /// Parent of a nested call: the calling tool task and its call ID.
    pub parent: Option<NestedCallParent>,
}

impl ToolHookCall {
    /// A model-issued call without a parent.
    pub fn model(call: ToolCall) -> Self {
        Self { call, parent: None }
    }

    /// The call as hooks see it (upstream `{...call, parent}`).
    pub fn as_call(&self) -> ToolCall {
        self.call.clone()
    }
}

/// Parent edge of a nested call: the calling tool task and its call ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedCallParent {
    /// Calling tool task.
    pub task_id: TaskId,
    /// Call ID of the calling tool.
    pub call_id: String,
}

/// Options of one `executeTool()` nested call.
#[derive(Debug, Clone, Default)]
pub struct NestedCallOptions {
    /// Explicit key; by default the call's position among this invocation's
    /// nested calls (`1`, `2`, ...). After a wake (`api.wake` set) the same
    /// position may mean another call, so a key is required.
    pub key: Option<String>,
    /// `false`: commit no running output, details, or diagnostics to the
    /// nested call's slot, only its status.
    pub progress: Option<bool>,
    /// The call names a tool of this namespace (`<namespace>__<tool>`) that
    /// may still arrive, as code mode calls a pending namespace's tools. The
    /// name resolves among the namespace's tools; the call runs, and hooks see
    /// it, under the tool's name.
    pub namespace: Option<String>,
}

/// A nested call started without waiting for it ([`ToolExecutionApi::start_tool`],
/// upstream `executeTool()` with `wait: false`).
#[derive(Clone)]
pub struct NestedToolCall {
    /// The nested call's tool task, for a park's `wait.on`.
    pub task_id: TaskId,
    /// Waits for the stored result once the nested call is terminal.
    pub result: Arc<
        dyn Fn(&Context) -> BoxFuture<'static, SessionResult<NestedToolExecutionResult>>
            + Send
            + Sync,
    >,
}

impl NestedToolCall {
    /// The stored result once the nested call is terminal; otherwise waits for it.
    pub async fn result(
        &self,
        context: &Context,
    ) -> Result<NestedToolExecutionResult, SessionError> {
        (self.result)(context).await
    }
}

impl std::fmt::Debug for NestedToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NestedToolCall")
            .field("task_id", &self.task_id)
            .finish()
    }
}

/// Output retained so far by a running tool, as the model will see it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetainedOutput {
    /// Retained text.
    pub text: String,
    /// Whether earlier output was dropped.
    pub truncated: bool,
}

/// `beforeCompact` input.
#[derive(Debug, Clone)]
pub struct BeforeCompact {
    /// Why the compaction runs.
    pub reason: CompactionReason,
    /// Active entries the summary replaces.
    pub entries: Vec<EntryRecord>,
    /// Their model context.
    pub messages: Vec<Message>,
    /// First entry kept verbatim.
    pub first_kept: EntryId,
    /// Manual instructions.
    pub instructions: Option<String>,
}

/// `beforeCompact` decision.
#[derive(Debug, Clone)]
pub enum BeforeCompactResult {
    /// Decline compaction.
    Decline,
    /// Supply the summary.
    Summary(String),
}

/// Hooks of the built-in compaction task.
#[async_trait]
pub trait CompactionHooks: Send + Sync {
    /// After range selection, before summarizing; the first decision wins.
    async fn before_compact(
        &self,
        compaction: BeforeCompact,
        api: &dyn HookApi,
        context: &Context,
    ) -> Option<BeforeCompactResult>;
}

// ---------------------------------------------------------------------------
// Typed document helpers
// ---------------------------------------------------------------------------

/// Deserialize a document value into a typed state.
pub(crate) fn read_state<T: serde::de::DeserializeOwned>(
    draft: &crate::session::DocDraft,
) -> Result<T, SessionError> {
    serde_json::from_value(draft.read()?).map_err(|error| SessionError::message(error.to_string()))
}

/// Serialize a typed state and store it into an open document draft.
pub(crate) fn write_state<T: Serialize>(
    draft: &crate::session::DocDraft,
    state: &T,
) -> Result<(), SessionError> {
    let value =
        serde_json::to_value(state).map_err(|error| SessionError::message(error.to_string()))?;
    let mut guard = draft.write()?;
    *guard = value;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tool execution API seam
// ---------------------------------------------------------------------------

/// Operations available to one tool invocation.
// FORM: upstream `ToolExecutionApi` carries generic `commit`/`createTask`/
/// `memo`; the Rust seam exposes the concrete-typed subset. The tool worker
/// extends this trait with its task/commit surface.
#[async_trait]
pub trait ToolExecutionApi: Send + Sync {
    /// Tool task.
    fn task_id(&self) -> TaskId;
    /// Calling conversation.
    fn conversation_id(&self) -> ConversationId;
    /// Provider call ID.
    fn call_id(&self) -> &str;
    /// Why this run started after a park; `None` on a fresh call, and in
    /// `cancel`.
    fn wake(&self) -> Option<&WakeReason> {
        None
    }
    /// What the call last parked with; `None` on a fresh call or after a park
    /// without one.
    fn checkpoint(&self) -> Option<&JsonValue> {
        None
    }
    /// The parks the wrapped base returned in this run, for the Harness's
    /// wrapper check (`crate::harness::parks`); `None` for an api that
    /// carries none.
    fn base_parks(&self) -> Option<Arc<Mutex<Vec<ToolPark>>>> {
        None
    }
    /// The tool task's phase snapshot.
    fn registry(&self) -> Arc<dyn RegistrySnapshot>;
    /// The calling conversation's agent.
    async fn agent(&self, context: &Context) -> Result<Agent, SessionError>;
    /// pi-ai model catalog.
    fn models(&self) -> Models;
    /// A signal key's committed state in this call's task, as `TaskRuntime::read_signal()`.
    async fn read_signal(
        &self,
        _token: &SignalToken,
        _key: &str,
        _context: &Context,
    ) -> Result<Option<SignalState>, SessionError> {
        Err(SessionError::message(
            "read_signal is unsupported by this tool api",
        ))
    }
    /// Environment built for this call, if any.
    fn env(&self) -> Option<Arc<dyn ExecutionEnv>>;
    /// The Harness clock (`HarnessOptions.now`), for times a rerun after a
    /// restart compares against; rejects once the invocation ended.
    fn now(&self) -> Result<f64, SessionError>;
    /// Append running output; fails when the retained window cannot accept it.
    fn output(&self, chunk: &[u8], skipped: Option<OutputSkip>) -> Result<(), String>;
    /// Retained output window, if any.
    fn output_window(&self) -> Option<OutputWindow>;
    /// The output retained so far, as the model will see it when the result
    /// omits `output`, and whether earlier output was dropped.
    fn retained_output(&self) -> Result<RetainedOutput, String>;
    /// Record a model-visible remark.
    fn diagnostic(&self, diagnostic: ToolDiagnostic);
    /// Replace running details.
    async fn details(&self, value: JsonValue, context: &Context) -> Result<(), SessionError>;
    /// Commit one change attributed to the tool task.
    async fn commit(
        &self,
        change: ToolCommitFn,
        context: &Context,
    ) -> Result<JsonValue, SessionError>;
    /// Read one memo.
    async fn memo(&self, name: &str, context: &Context) -> Result<Option<JsonValue>, SessionError>;
    /// Write one memo when absent.
    async fn memo_set(
        &self,
        name: &str,
        value: JsonValue,
        context: &Context,
    ) -> Result<JsonValue, SessionError>;
    /// Create a task in one commit. A task-owned child of a tool that is not
    /// replay-safe defaults to `abandonOnRestart`; an explicit value wins.
    /// With a `key`, validated like a nested call's, the task is recorded
    /// under it in the same commit, and a later call with the key, in this
    /// run, a rerun, or a run after a wake, returns that task; another task
    /// kind, other input, or a key a nested call uses fails. After a wake
    /// (`wake` set) a key is required.
    #[allow(clippy::too_many_arguments)]
    async fn create_task(
        &self,
        definition: AnyTask,
        input: JsonValue,
        ownership: TaskOwnership,
        background: bool,
        abandon_on_restart: Option<bool>,
        key: Option<String>,
        context: &Context,
    ) -> Result<TaskId, SessionError>;
    /// Read a committed task record (upstream `api.getTask`).
    async fn get_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<Option<TaskRecord>, SessionError>;
    /// Resolve with a task's terminal receipt (upstream `api.waitForTask`).
    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<SettledTask<JsonValue>, SessionError>;
    /// Invocation-bound handle of an existing conversation (upstream `api.conversation`).
    async fn conversation(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> Result<Option<Arc<dyn ConversationHandle>>, SessionError>;
    /// Run tool `name` as a nested call of this one and wait for its result.
    /// Awaiting a nested call holds this call's invocation for as long as it
    /// takes, also while it is parked; a tool that starts calls with
    /// [`ToolExecutionApi::start_tool`] and parks on their tasks
    /// (`ToolPark::Wait { on }`) lets the Session go idle instead.
    async fn execute_tool(
        &self,
        name: &str,
        args: JsonObject,
        context: &Context,
        options: NestedCallOptions,
    ) -> Result<NestedToolExecutionResult, SessionError>;
    /// As `execute_tool`, but returns once the nested call is started or
    /// found, with a handle to its result (upstream `wait: false`). Rejects
    /// once `execute()` has returned, when this call is aborted, or when the
    /// Harness closes.
    async fn start_tool(
        &self,
        _name: &str,
        _args: JsonObject,
        _context: &Context,
        _options: NestedCallOptions,
    ) -> Result<NestedToolCall, SessionError> {
        Err(SessionError::message(
            "start_tool is unsupported by this tool api",
        ))
    }
}
