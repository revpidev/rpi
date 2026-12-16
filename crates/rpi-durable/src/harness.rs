//! Durable agent harness core (port of the `packages/durable/src/harness/*`
//! modules @ `b4afdddf`: `types.ts`, `define.ts`, `registry.ts`, `agent.ts`,
//! `live.ts`, `usage.ts`, `provider.ts`, `json.ts`, `util.ts`, `submissions.ts`,
//! `inbox.ts`, `context.ts`, `prompt.ts`, `generation.ts`, `tool.ts`,
//! `compaction.ts`, `task-graph.ts`, and the `harness.ts` composition).
//!
//! The module carries the harness type surface, the extension registry, the
//! per-conversation `pi.*` documents, submission admission/waits, inbox boundary
//! placement, committed context derivation, the built-in generation/tool/
//! compaction task definitions, the live task-graph mount, and the
//! [`HarnessImpl`] composition. [`scheduler::TaskScheduler`] is the durable task
//! scheduler installed by default; [`scheduler::SchedulerService`] stays an
//! injection seam for tests and alternative hosts.
//!
//! Rust shape notes (registered V17-14 §7.3): the upstream behaviour interfaces
//! become seam traits; `Draft<T>` document proxies become `DocCell`-backed
//! [`crate::session::DocDraft`] mutations with typed JSON helpers; `Map`/`Set`
//! iteration becomes `BTreeMap` plus explicit order where observable.

pub mod agent;
pub mod compaction;
pub mod context;
pub mod define;
pub mod generation;
pub mod harness;
pub mod inbox;
pub mod json;
pub mod live;
pub mod namespaces;
pub mod output;
pub mod parks;
pub mod prompt;
pub mod provider;
pub mod registry;
pub mod scheduler;
pub mod submissions;
pub mod task_graph;
pub mod tool;
pub mod transcript;
pub mod types;
pub mod usage;
pub mod util;
pub mod view;

pub use crate::chord::telemetry::{
    TelemetryCarrier, TelemetryContext, TelemetrySink, TelemetrySpan, TelemetrySpanSink,
    durable_telemetry_schema,
};
pub use crate::codemode::{
    CodemodeHost, CodemodeImage, CodemodeJournal, CodemodeJournalEntry, CodemodeNamespaceInfo,
    CodemodeOutcome, CodemodeSandbox, CodemodeStart, CodemodeStoreState, CodemodeTextItem,
    CodemodeToolOptions, create_codemode_extension, create_codemode_tool,
};
pub use agent::{
    AGENT_DOC, DEFAULT_COMPACTION_POLICY, DEFAULT_CONTEXT_RETENTION_MS, DEFAULT_PROGRESS_POLICY,
    DEFAULT_RETRY_POLICY, INSTRUCTIONS_KEY, add_tools, agent_hooks, apply_change, configure,
    create_agent, resolve_agent, resolve_settings, select_extensions,
};
pub use compaction::{CompactionTask, estimate_context, select_cut, serialize_conversation};
pub use context::{
    ContextBounds, ContextRange, MISSING_RESULT_TEXT, active_entries, capture_context_bounds,
    derive_context, is_excluded_stop_reason, order_tool_results, read_context, read_context_from,
};
pub use define::{
    define_extension, define_task, define_tool, hook, section, wrap_section, wrap_tool,
};
pub use generation::{GenerationTask, hand_over, start_run};
pub use harness::{
    BoundConversation, ConversationImpl, HarnessImpl, bound_conversation, open_harness,
    open_harness_with_scheduler,
};
pub use inbox::{
    Boundary, BoundaryAt, BoundaryResult, INBOX_DOC, InboxItem, InboxState, QueueModes,
    apply_boundary, entry_from_json, entry_to_json, is_stale, prepare_boundary, remove_inbox_item,
    withdraw_aborted_inputs, withdraw_queued_inputs,
};
pub use json::{assign_json, assign_json_index, json_equal};
pub use live::{
    COMPACTION_TASK_KIND, LIVE_DOC, LiveGeneration, LiveRun, LiveSlot, LiveState, NestedToolSlot,
    NestedToolSummary, RUN_TASK_KINDS, SchedulerOutcome, SlotProgress, SlotSnapshot,
    TOOL_TASK_KIND, ToolSlot, ToolSlotStatus, add_compaction_status, clear_progress,
    compaction_status, end_run, finish_slot, remove_compaction_status, remove_nested_slots,
    settle_scheduler_outcome, tool_slot, tool_slot_mut, tool_slot_snapshot,
};
pub use namespaces::{declared_namespaces, pending_namespaces};
pub use output::{OutputBuffer, Progress, bound_output, sanitize_output};
pub use parks::{ParkCarrier, is_composite, is_park, park_error, wrap_composite};
pub use prompt::{plan_system_entry, render_sections, replay_sections};
pub use provider::{PROVIDER_DOC, ProviderState, ensure_provider_session_id};
pub use registry::{
    BUILTIN_TASK_NAMES, COMPACTION_TASK_NAME, GENERATION_TASK_NAME, RegistryImpl, RegistryState,
    TOOL_TASK_NAME, builtin_tasks, create_registry, validate_extension,
};
pub use scheduler::{
    InvocationBinding, SchedulerDeps, SchedulerFactory, SchedulerService, TaskScheduler,
    UNAVAILABLE_MESSAGE, UnavailableScheduler,
};
pub use submissions::{SubmissionHandle, Submissions, admit_submission, is_settled};
pub use task_graph::{TaskGraph, TaskGraphNode, TaskGraphState, TaskGraphView, TaskGraphWatch};
pub use tool::{
    NESTED_CALL_DOC, NestedCallKind, NestedCallState, ToolCheckpoint, ToolTask, ToolTaskInput,
    ToolTaskResult, append_tool_result, gated_call, harness_error, keeps_children,
};
pub use transcript::{ConversationTranscript, EntryLoader, TranscriptItem, TranscriptView};
pub use types::{
    AfterFailedRun, AfterToolsDecision, Agent, AgentChange, AgentState, AnyTask, AnyTaskDef,
    BeforeToolResult, BlockedReason, BoxFuture, CompactionPolicy, CompactionReason,
    CompactionResult, ContinueSubmissionDraft, Conversation, ConversationAbortOptions,
    ConversationCreateOptions, ConversationHandle, ConversationInit, DeferredOption,
    DeferredWindow, DiagnosticSeverity, EnvFactory, EnvTarget, ExecutionEnv, Extension,
    ExtensionsChange, ExtensionsEdit, ExtensionsSelection, GateSleep, GenerationHooks, Harness,
    HarnessInspection, HarnessOptions, HarnessSettings, HookApi, HookHandlers, HookRegistration,
    HookTask, HookTasks, InputEntry, InputOnAbort, InputSubmissionDraft, Migration, ModelRef,
    ModelToolsChange, ModelToolsSelection, ModelsSource, NestedCallOptions, NestedCallParent,
    NestedToolCall, NestedToolExecutionResult, NextTaskState, PromptInput, PromptRender,
    PromptSection, ProviderRequest, QueueMode, Registry, RegistryError, RegistryListener,
    RegistryReader, RegistrySnapshot, Report, ReportFn, ReportFrom, ReportInfo, ReportKind,
    ReportTask, RequestMessages, RestartLimit, RetainedOutput, RootOptions, RunEndReason,
    RunSummary, RunningTask, Scheduling, SetTimer, Settings, SettingsSource,
    SettledSubmissionRecord, SettledTask, Submission, SubmissionAbort, SubmissionAbortResult,
    SubmissionDraft, TaskAbort, TaskCommitFn, TaskDefinition, TaskInspection, TaskInspectionState,
    TaskRuntime, TimerDisarm, TimerOptions, ToolCaller, ToolCommitFn, ToolControl, ToolDiagnostic,
    ToolExecute, ToolExecuteError, ToolExecutionApi, ToolExecutionMode, ToolExecutionResult,
    ToolHookCall, ToolHooks, ToolNamespace, ToolPark, ToolRegistration, ToolReplay, ToolReturned,
    ToolsChange, ToolsSelection, UserInput, Wake, WakeFn, WhenBusy, WhenIdle, Wrap,
    WriteSubmissionDraft, YieldDecision,
};
pub use usage::{USAGE_DOC, UsageBucket, UsageState, add_usage, add_usage_state, record_usage};
pub use util::{WaitError, WaitFuture, Waiters, closed_error, scan_all};
pub use view::{
    ConversationView, ConversationViews, ConversationWatch, ConversationWatchListener,
    ConversationWindow,
};
