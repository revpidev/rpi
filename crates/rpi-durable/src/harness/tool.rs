//! Built-in tool task (port of `packages/durable/src/harness/tool.ts`
//! @ `b4afdddf`, with the v1.6.0 parks of durable `473515f9c` @ fb0fe823).
//!
//! A tool task resolves the called tool among its phase agent's tools, validates
//! the arguments, records the intent, executes the tool, and appends the result
//! entry, all in one `call` handler so nothing separates resolution from
//! settlement. A call that parks runs again in `parked`, which resolves the
//! tool, records intent, and executes in one handler too. The `execute` phase
//! is reached only by recovery and applies the replay rule.
//!
//! A model-issued call and a nested call (`executeTool()`) share the task: the
//! input is a tagged union, the nested call's result lives in its caller's
//! `NestedCallDoc`, and both publish progress in `pi.live`.
//!
//! Rust shape notes: upstream's `execute(): Promise<ToolExecutionResult | ToolPark>`
//! is [`ToolExecute::execute`] returning [`ToolReturned`]; the base parks a
//! wrapper's api carries (`BASE_PARKS`) live in [`ToolExecutionApi::base_parks`].

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use rpi_ai::models::Models;
use rpi_ai::types::{
    AssistantContent, Message, TextContent, ToolCall, ToolResultContent, ToolResultMessage,
    ToolResultRole,
};
use rpi_ai::utils::validation::validate_tool_arguments;
use serde::{Deserialize, Serialize};

use crate::chord::context::Context;
use crate::chord::json::{JsonObject, JsonValue};
use crate::documents::{DocDefinition, DocScope, DocToken, define_doc_family};
use crate::entries::TOOL_RESULT_ENTRY;
use crate::harness::agent::agent_hooks;
use crate::harness::live::{
    FoundSlot, LIVE_DOC, LiveState, NestedToolSlot, NestedToolSummary, SlotSnapshot,
    ToolSlotStatus, clear_output, clear_progress, find_slot, remove_nested_slots, tool_slot_mut,
};
use crate::harness::namespaces::pending_namespaces;
use crate::harness::parks::{ParkCarrier, is_park, park_error};
use crate::harness::registry::TOOL_TASK_NAME;
use crate::harness::types::{
    Agent, ConversationHandle, DiagnosticSeverity, HookHandlers, NestedToolCall, NextTaskState,
    OutputLimits, OutputRetain, RegistrySnapshot, RunningTask, SettledTask, TaskCommitFn,
    TaskDefinition, TaskRuntime, ToolCommitFn, ToolDiagnostic, ToolExecuteError, ToolExecutionApi,
    ToolExecutionResult, ToolHookCall, ToolPark, ToolRegistration, ToolReplay, ToolReturned,
};
use crate::harness::usage::{UsageBucket, record_usage};
use crate::ids::{ConversationId, EntryId, TaskId};
use crate::session::{
    DocOwner, EntryDraft, SessionError, SessionResult, TaskCreate, TaskOwnership, Transaction,
};
use crate::signals::{SignalState, SignalToken};
use crate::types::{TaskOutcome, TaskOutcomeError, TaskRecord, TaskState, WakeReason};

/// A model-issued call, read from its assistant entry, or a nested call a
/// running tool made through `executeTool()`, whose call the input carries
/// because no entry holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
// The upstream union also carries the whole call in its nested arm.
#[allow(clippy::large_enum_variant)]
pub enum ToolTaskInput {
    /// The assistant entry and the provider call ID.
    Model {
        /// The tool-calling answer.
        assistant: EntryId,
        /// Provider call ID.
        call_id: String,
        /// The request did not offer this tool; never resolve or execute it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unoffered: Option<bool>,
    },
    /// A nested call of a running tool.
    Nested {
        /// Calling tool task.
        parent: TaskId,
        /// Call ID of the calling tool.
        parent_call_id: String,
        /// Key within the calling tool; its call ID is `<parentCallId>/<key>`.
        key: String,
        /// The call, since no entry holds it.
        call: ToolCall,
        /// `false`: commit no running output, details, or diagnostics to the
        /// slot; the result still gets them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<bool>,
        /// The call names a tool of this namespace that may still arrive
        /// (`executeTool()`'s `namespace`): it resolves among the namespace's
        /// tools by `find_tool_named`, and waits while the namespace is pending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
    },
}

impl ToolTaskInput {
    /// Whether this is a nested call.
    pub fn is_nested(&self) -> bool {
        matches!(self, ToolTaskInput::Nested { .. })
    }
}

/// Durable tool checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "phase",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolCheckpoint {
    /// Resolution and validation.
    #[serde(rename = "call")]
    Call,
    /// Durable intent: the final arguments and the replay policy recorded
    /// before execution, and for a run after a park, why it woke and what it
    /// parked with. `execute()` runs in the phase that commits it; this phase
    /// is reached only by recovery.
    #[serde(rename = "execute")]
    Execute {
        /// Final validated arguments.
        arguments: JsonObject,
        /// Replay policy at intent time.
        replay: String,
        /// Why the run after a park started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake: Option<WakeReason>,
        /// What the call last parked with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<JsonValue>,
        /// The tool the call resolved to, when it is not the name the call was
        /// made with (a namespace's tool the call spelled otherwise), so later
        /// phases run that tool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
    /// The call is parked: the `sleeping` or `waiting` state holds this
    /// checkpoint (spec suspendable §4.2).
    #[serde(rename = "parked")]
    Parked {
        /// Final validated arguments.
        arguments: JsonObject,
        /// Replay policy at intent time.
        replay: String,
        /// What the call parked with, for the next run's `api.checkpoint`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<JsonValue>,
        /// The tool the call resolved to, when it is not the call's name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
}

impl ToolCheckpoint {
    /// The final arguments.
    pub fn arguments(&self) -> Option<&JsonObject> {
        match self {
            ToolCheckpoint::Execute { arguments, .. }
            | ToolCheckpoint::Parked { arguments, .. } => Some(arguments),
            ToolCheckpoint::Call => None,
        }
    }
}

/// A model-issued call's result is its transcript entry; a nested call's result
/// is in its caller's `NestedCallDoc`.
///
/// A version 1 task that was already holding its outcome as `completing` when
/// the Harness upgraded finishes with a version 1 result, `{ entryId, control? }`
/// without `kind`; a result without `kind` is a model-issued call's.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ToolTaskResult {
    /// Model-issued call: the appended entry and post-tools controls.
    Model {
        /// Appended result entry.
        entry_id: EntryId,
        /// Post-tools controls, when the tool returned any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        control: Option<crate::harness::types::ToolControl>,
    },
    /// Nested call: the result lives in the caller's `NestedCallDoc`.
    Nested,
}

impl<'de> Deserialize<'de> for ToolTaskResult {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = JsonValue::deserialize(deserializer)?;
        if value.get("kind").is_none() {
            // A version 1 task already `completing` when the Harness upgraded
            // stored `{ entryId, control? }`; treat it as a model call.
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Legacy {
                entry_id: EntryId,
                #[serde(default)]
                control: Option<crate::harness::types::ToolControl>,
            }
            let legacy: Legacy = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
            return Ok(Self::Model {
                entry_id: legacy.entry_id,
                control: legacy.control,
            });
        }
        #[derive(Deserialize)]
        #[serde(
            tag = "kind",
            rename_all = "camelCase",
            rename_all_fields = "camelCase"
        )]
        enum Tagged {
            Model {
                entry_id: EntryId,
                #[serde(default)]
                control: Option<crate::harness::types::ToolControl>,
            },
            Nested,
        }
        let tagged: Tagged = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(match tagged {
            Tagged::Model { entry_id, control } => Self::Model { entry_id, control },
            Tagged::Nested => Self::Nested,
        })
    }
}

/// What a key of a running tool names: a nested call, or a task created under
/// the key (`createTask()` with `key`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NestedCallKind {
    /// A nested call made through `executeTool()`.
    Nested,
    /// A task created through `createTask()` with a key.
    Task,
}

/// One key of a running tool: a nested call, its task and once it ended its
/// result, or a task created under the key. A member without `kind`, written
/// before keyed tasks, is a nested call's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestedCallState {
    /// Which of the two the key names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<NestedCallKind>,
    /// The nested call's tool task; absent only inside the commit that creates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    /// Exactly what `executeTool()` returns; absent while running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<crate::harness::types::NestedToolExecutionResult>,
}

fn nested_call_initial(_seed: Option<&JsonValue>) -> JsonObject {
    JsonObject::new()
}

/// The nested calls of a tool call, a task-scoped family of the calling task
/// keyed by the nested call's key.
pub static NESTED_CALL_DOC: LazyLock<DocToken> = LazyLock::new(|| {
    define_doc_family(DocDefinition {
        kind: "pi.tool.nested-call".to_string(),
        version: 1,
        scope: DocScope::Task,
        history: None,
        fork: None,
        family: true,
        initial: Arc::new(nested_call_initial),
        migrate: None,
        // The document retires with its task.
        checkpoint_when: Arc::new(|_value, _ops, _revision| false),
    })
});

/// Memo of a tool task that made a nested call, in any attempt, committed
/// before the first admission of each attempt.
const MADE_NESTED_CALLS: &str = "pi.tool.madeNestedCalls";

/// Builds the terminal result from the durable slot (or without one) inside
/// the settling commit.
pub type ToolResultBuilder =
    Arc<dyn Fn(Option<&SlotSnapshot>) -> ToolExecutionResult + Send + Sync>;

/// How one tool task ends.
#[derive(Debug, Clone)]
enum Ending {
    Completed,
    Aborted,
    Failed(String),
    FailedWithReason(String, &'static str),
}

/// Built-in tool task (`pi.tool`).
pub struct ToolTask;

#[async_trait]
impl TaskDefinition for ToolTask {
    fn name(&self) -> &str {
        TOOL_TASK_NAME
    }

    fn version(&self) -> u64 {
        5
    }

    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "call" })
    }

    // Version 1 had only model-issued calls, without `kind`; version 3 added
    // `unoffered`, absent in version 2 inputs; version 4 added `parked` and the
    // optional fields of `execute`; version 5 added the nested input's
    // `namespace` and the checkpoints' `tool`, absent in older ones, which are
    // kept as they are.
    fn migrate(
        &self,
        input: JsonValue,
        checkpoint: JsonValue,
        from_version: u64,
    ) -> Option<crate::harness::types::Migration> {
        if from_version >= 5 {
            return None;
        }
        let input = if input.get("kind").is_some() {
            input
        } else {
            let assistant = input.get("assistant").cloned()?;
            let call_id = input.get("callId").cloned()?;
            serde_json::json!({
                "kind": "model",
                "assistant": assistant,
                "callId": call_id,
            })
        };
        Some(crate::harness::types::Migration { input, checkpoint })
    }

    fn has_migration(&self) -> bool {
        true
    }

    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        if runtime.signal().is_cancelled() {
            return Err(SessionError::Aborted);
        }
        if runtime
            .settings()
            .restart_limit
            .limit()
            .is_some_and(|limit| task.record.restarts.unwrap_or(0) as u64 >= limit)
        {
            return end_cut_off(&task, runtime, context).await;
        }
        match phase {
            "call" => call_phase(&task, runtime, context).await,
            "parked" => parked_phase(&task, runtime, context).await,
            "execute" => execute_phase(&task, runtime, context).await,
            _ => Ok(()),
        }
    }

    async fn abort(
        &self,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let input = parse_input(&task)?;
        let checkpoint = parse_checkpoint(task.checkpoint())?;
        let resolved = match &checkpoint {
            ToolCheckpoint::Call => None,
            ToolCheckpoint::Execute { tool, .. } | ToolCheckpoint::Parked { tool, .. } => {
                tool.as_deref()
            }
        };
        let call = resolved_call(
            read_call(runtime, &input, context).await?,
            resolved,
            context,
        );
        // Abandoned after a restart (`TaskOptions.abandonOnRestart`): say
        // whether the call may have run.
        let (code, message) = abort_text(
            task.record.abort_reason.as_deref(),
            Some(&checkpoint),
            &call.call.name,
            is_unoffered(&input),
        );
        let tool = tool_for_limits(runtime, &input, &call.call.name, context).await;
        // External work may be live while no code of the tool runs: parked, or
        // woken and cut off before it parked again. The scheduler ends an abort
        // handler cut off `restartLimit` times itself, so `cancel` cannot keep
        // it from ending.
        let parked = match &checkpoint {
            ToolCheckpoint::Parked {
                arguments,
                checkpoint,
                ..
            } => Some((arguments, checkpoint)),
            ToolCheckpoint::Execute {
                wake: Some(_),
                arguments,
                checkpoint,
                ..
            } => Some((arguments, checkpoint)),
            _ => None,
        };
        if let Some((arguments, checkpoint)) = parked {
            match tool.as_ref() {
                Some(tool) => {
                    cancel(
                        runtime,
                        &input,
                        &call,
                        tool,
                        arguments,
                        checkpoint.clone(),
                        context,
                    )
                    .await?;
                }
                None => {
                    let _ = runtime.report(format!(
                        "Tool {} is not available: its parked call {} was not cancelled",
                        call.call.name, call.call.id
                    ));
                }
            }
        }
        // The scheduler faults the task without a result when its last abort
        // attempt is cut off. That attempt skips the hooks, which may be what
        // cuts it off.
        let allow_hooks = runtime
            .settings()
            .restart_limit
            .limit()
            .is_none_or(|limit| {
                (task.record.restarts.unwrap_or(0) as u64) < limit.saturating_sub(1)
            });
        let hooks = if allow_hooks { Some(tool) } else { None };
        settle_from_slot(
            runtime,
            &input,
            &call,
            hooks,
            Ending::Aborted,
            (code, &message),
            context,
        )
        .await
    }
}

/// Whether a sleeping task is a tool call parked at its gates, before its
/// intent (spec suspendable §5.2): the registry, and every open, wake it, so
/// the gates installed then decide (upstream `gatedCall`).
pub fn gated_call(record: &TaskRecord) -> bool {
    record.kind == TOOL_TASK_NAME
        && matches!(record.state, TaskState::Sleeping { .. })
        && checkpoint_phase(record) == Some("call")
}

/// The `phase` of a tool task's checkpoint; `None` once it holds or has its
/// outcome.
fn checkpoint_phase(record: &TaskRecord) -> Option<&str> {
    match &record.state {
        TaskState::Pending { checkpoint, .. }
        | TaskState::Running { checkpoint, .. }
        | TaskState::Waiting { checkpoint, .. }
        | TaskState::Sleeping { checkpoint, .. } => {
            checkpoint.get("phase").and_then(JsonValue::as_str)
        }
        TaskState::Completing { .. } | TaskState::Terminal { .. } => None,
    }
}

/// Whether a task's `abandonOnRestart` children survive a restart (spec
/// suspendable §2.5): it is a tool call that was not cut off while running,
/// parked or not started yet, whatever its status (upstream `keepsChildren`).
pub fn keeps_children(record: &TaskRecord) -> bool {
    if record.kind != TOOL_TASK_NAME {
        return false;
    }
    // A tool task's checkpoint; absent once it holds or has its outcome.
    matches!(checkpoint_phase(record), Some("call" | "parked"))
}

/// The tool whose output limits bound a hooks' result: the called tool, or
/// `None` when it, or the agent, fails to resolve, and for an unoffered call,
/// which never resolves its name (upstream `toolForLimits`).
async fn tool_for_limits(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    name: &str,
    context: &Context,
) -> Option<ToolRegistration> {
    if is_unoffered(input) {
        return None;
    }
    resolve_tool(runtime, input, name, context)
        .await
        .unwrap_or(None)
}

/// A model-issued call to a tool its request did not offer (spec §8.3).
fn is_unoffered(input: &ToolTaskInput) -> bool {
    matches!(
        input,
        ToolTaskInput::Model {
            unoffered: Some(true),
            ..
        }
    )
}

/// The abort diagnostic: a restart-abandoned call says whether it may have
/// run; an unoffered call could not run in any case, and its result says so.
fn abort_text(
    reason: Option<&str>,
    checkpoint: Option<&ToolCheckpoint>,
    name: &str,
    unoffered: bool,
) -> (&'static str, String) {
    if unoffered {
        return ("tool_unavailable", format!("Tool {name} is not available"));
    }
    if reason != Some("restart") {
        return ("aborted", format!("Tool {name} was aborted"));
    }
    match checkpoint {
        Some(ToolCheckpoint::Execute { .. }) => (
            "interrupted",
            format!("Tool {name} was interrupted by a restart and may have partially run"),
        ),
        Some(ToolCheckpoint::Parked { .. }) => (
            "abandoned",
            format!("Tool {name} was parked: its caller ended with a restart"),
        ),
        _ => (
            "abandoned",
            format!("Tool {name} was not started: its caller ended with a restart"),
        ),
    }
}

fn parse_input(task: &RunningTask) -> SessionResult<ToolTaskInput> {
    serde_json::from_value(task.record.input.clone())
        .map_err(|error| SessionError::message(error.to_string()))
}

fn parse_checkpoint(checkpoint: Option<&JsonValue>) -> SessionResult<ToolCheckpoint> {
    match checkpoint {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| SessionError::message(error.to_string())),
        None => Ok(ToolCheckpoint::Call),
    }
}

async fn end_cut_off(
    task: &RunningTask,
    runtime: &dyn TaskRuntime,
    context: &Context,
) -> SessionResult<()> {
    let input = parse_input(task)?;
    let checkpoint = parse_checkpoint(task.checkpoint())?;
    let resolved = match &checkpoint {
        ToolCheckpoint::Call => None,
        ToolCheckpoint::Execute { tool, .. } | ToolCheckpoint::Parked { tool, .. } => {
            tool.as_deref()
        }
    };
    let call = resolved_call(
        read_call(runtime, &input, context).await?,
        resolved,
        context,
    );
    let message = format!(
        "Tool {} was interrupted {} times; it is not run again",
        call.call.name,
        task.record.restarts.unwrap_or(0)
    );
    let salvage = runtime
        .settings()
        .restart_limit
        .limit()
        .is_none_or(|limit| task.record.restarts.unwrap_or(0) as u64 <= limit);
    let tool = if salvage {
        Some(
            resolve_tool(runtime, &input, &call.call.name, context)
                .await
                .unwrap_or(None),
        )
    } else {
        None
    };
    runtime.report_info(
        crate::harness::types::ReportInfo::new(crate::harness::types::ReportKind::TaskInterrupted)
            .with_task(crate::harness::types::ReportTask::new(
                task.id(),
                TOOL_TASK_NAME,
                task.record.conversation_id,
            ))
            .with_reason("restart_limit")
            .with_restarts(task.record.restarts.unwrap_or(0)),
    );
    settle_from_slot(
        runtime,
        &input,
        &call,
        tool,
        Ending::FailedWithReason(message.clone(), "restart_limit"),
        ("restart_limit", &message),
        context,
    )
    .await
}

async fn call_phase(
    task: &RunningTask,
    runtime: &dyn TaskRuntime,
    context: &Context,
) -> SessionResult<()> {
    let input = parse_input(task)?;
    let made = read_call(runtime, &input, context).await?;
    let Some(tool) = resolve_tool(runtime, &input, &made.call.name, context).await? else {
        match missing_tool(runtime, &input, &made.call.name, context).await? {
            MissingTool::Wait { until } => {
                return park_at_gate(
                    runtime,
                    &input,
                    &made,
                    None,
                    crate::harness::types::GateSleep {
                        until: Some(until),
                        signals: None,
                    },
                    context,
                )
                .await;
            }
            MissingTool::Unavailable { message } => {
                let error = prepare_harness_result(
                    runtime,
                    &input,
                    &made,
                    None,
                    harness_error("tool_unavailable", &message),
                    None,
                    context,
                )
                .await?;
                return settle(
                    runtime,
                    &input,
                    &made,
                    Ending::Completed,
                    {
                        let owned = error.clone();
                        Arc::new(move |_| owned.clone())
                    },
                    context,
                    None,
                )
                .await;
            }
        }
    };
    let call = resolved_call(made, Some(tool.name()), context);
    let prepared = match prepare(&tool, call.call.arguments.clone()) {
        Err(error) => Err(error),
        Ok(args) => validate(&tool, &call.call, args),
    };
    let mut args = match prepared {
        Err(error) => {
            let result = prepare_harness_result(
                runtime,
                &input,
                &call,
                Some(&tool),
                invalid(&error),
                None,
                context,
            )
            .await?;
            return settle(
                runtime,
                &input,
                &call,
                Ending::Completed,
                {
                    let owned = result.clone();
                    Arc::new(move |_| owned.clone())
                },
                context,
                None,
            )
            .await;
        }
        Ok(args) => args,
    };
    let agent = runtime.agent(context).await?;
    let mut block: Option<String> = None;
    let mut sleep: Option<crate::harness::types::GateSleep> = None;
    for handlers in agent_hooks(&agent, TOOL_TASK_NAME) {
        if block.is_some() || sleep.is_some() {
            break;
        }
        if let HookHandlers::Tool(hooks) = handlers {
            let api = crate::harness::types::RuntimeHookApi { runtime };
            let mut call_with_args = call.clone();
            call_with_args.call.arguments = args.clone();
            if let Some(decision) = crate::harness::types::contain_hook(
                hooks.before_tool(&call_with_args, &api, context),
                runtime,
                "beforeTool",
                TOOL_TASK_NAME,
            )
            .await
            .flatten()
            {
                if let Some(reason) = decision.block {
                    block = Some(reason);
                } else if let Some(gate) = decision.sleep {
                    sleep = Some(gate);
                } else if let Some(replacement) = decision.arguments {
                    args = replacement;
                }
            }
        }
    }
    if let Some(reason) = block {
        let result = prepare_harness_result(
            runtime,
            &input,
            &call,
            Some(&tool),
            harness_error("blocked", &format!("Tool call blocked: {reason}")),
            None,
            context,
        )
        .await?;
        return settle(
            runtime,
            &input,
            &call,
            Ending::Completed,
            {
                let owned = result.clone();
                Arc::new(move |_| owned.clone())
            },
            context,
            None,
        )
        .await;
    }
    if let Some(sleep) = sleep {
        return park_at_gate(runtime, &input, &call, Some(&tool), sleep, context).await;
    }
    let final_args = match validate(&tool, &call.call, args) {
        Ok(args) => args,
        Err(error) => {
            let result = prepare_harness_result(
                runtime,
                &input,
                &call,
                Some(&tool),
                invalid(&error),
                None,
                context,
            )
            .await?;
            return settle(
                runtime,
                &input,
                &call,
                Ending::Completed,
                {
                    let owned = result.clone();
                    Arc::new(move |_| owned.clone())
                },
                context,
                None,
            )
            .await;
        }
    };
    let replay = match tool.replay {
        ToolReplay::Safe => "safe",
        ToolReplay::Unsafe => "unsafe",
    }
    .to_string();
    commit_intent(
        runtime,
        &input,
        ToolCheckpoint::Execute {
            arguments: final_args.clone(),
            replay,
            wake: None,
            checkpoint: None,
            tool: renamed(&input, &call),
        },
        context,
    )
    .await?;
    run(
        runtime,
        &input,
        &call,
        &tool,
        final_args,
        Resumed::default(),
        context,
    )
    .await
}

/// Park the call at its gates, before it runs (spec suspendable §5.1): the
/// task sleeps at `call`, its slot `sleeping`, and every wake runs the whole
/// phase again. A sleep the commit refuses (no `until` or signals, a used
/// key, a bad deadline) ends the call `invalid_park`, through `afterTool`.
async fn park_at_gate(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: Option<&ToolRegistration>,
    sleep: crate::harness::types::GateSleep,
    context: &Context,
) -> SessionResult<()> {
    let conversation_id = runtime.conversation_id();
    let task_id = runtime.task_id();
    let change: TaskCommitFn = Arc::new(move |tx, _current| {
        let sleep = sleep.clone();
        Box::pin(async move {
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            if let Some(mut slot) = tool_slot_mut(&mut state, task_id) {
                slot.progress().status = ToolSlotStatus::Sleeping;
            }
            crate::harness::types::write_state(&live, &state)?;
            Ok(Some(NextTaskState::Sleeping {
                checkpoint: serde_json::to_value(ToolCheckpoint::Call).unwrap_or(JsonValue::Null),
                until: sleep.until,
                signals: sleep.signals,
            }))
        })
    });
    match runtime.commit(change, context).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // A close seals the Session before it signals the run; an abort
            // mark does not.
            if runtime.signal().is_cancelled() || runtime.close_signal().is_cancelled() {
                return Err(error);
            }
            let invalid = harness_error(
                "invalid_park",
                &format!(
                    "Tool call {} cannot wait at its gates: {}",
                    call.call.id, error
                ),
            );
            reject(runtime, input, call, tool, invalid, context).await
        }
    }
}

/// Settle a result the Harness decided in the `call` phase, without running
/// the tool (upstream `reject`): the tool did not resolve, the arguments are
/// invalid, `beforeTool` blocked the call, or its sleep was refused.
/// `afterTool` applies as to an executed call's result.
async fn reject(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: Option<&ToolRegistration>,
    result: ToolExecutionResult,
    context: &Context,
) -> SessionResult<()> {
    let settled = prepare_harness_result(runtime, input, call, tool, result, None, context).await?;
    settle(
        runtime,
        input,
        call,
        Ending::Completed,
        {
            let owned = settled.clone();
            Arc::new(move |_| owned.clone())
        },
        context,
        None,
    )
    .await
}

/// What a run of `execute()` starts from after a park: why it woke, and what
/// the call last parked with.
#[derive(Debug, Clone, Default)]
struct Resumed {
    wake: Option<WakeReason>,
    checkpoint: Option<JsonValue>,
}

/// Record intent (upstream `commitIntent`): the slot shows the call `running`
/// (and a nested call the arguments it runs with), then the `execute`
/// checkpoint, durable before the tool runs. The Rust port stores the slot
/// presentation in the same commit as the intent.
async fn commit_intent(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    intent: ToolCheckpoint,
    context: &Context,
) -> SessionResult<()> {
    let conversation_id = runtime.conversation_id();
    let task_id = runtime.task_id();
    let input_for_commit = input.clone();
    let intent_args = intent.arguments().cloned().unwrap_or_default();
    let intent_tool = match &intent {
        ToolCheckpoint::Execute { tool, .. } | ToolCheckpoint::Parked { tool, .. } => tool.clone(),
        ToolCheckpoint::Call => None,
    };
    let change: TaskCommitFn = Arc::new(move |tx, _current| {
        let intent = intent.clone();
        let intent_args = intent_args.clone();
        let intent_tool = intent_tool.clone();
        let input_for_commit = input_for_commit.clone();
        Box::pin(async move {
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            if let Some(mut slot) = tool_slot_mut(&mut state, task_id) {
                slot.progress().status = ToolSlotStatus::Running;
                // A nested slot shows the arguments the call runs with, which
                // repair, hooks, and coercion may have changed. Assigned whole:
                // an equal value records no change, and a rerun corrects what
                // an earlier attempt showed.
                if let ToolTaskInput::Nested { call, .. } = &input_for_commit
                    && let crate::harness::live::LiveSlot::Nested(slot) = slot
                {
                    if let Some(tool) = &intent_tool {
                        slot.progress.name = tool.clone();
                    }
                    if !crate::harness::json_equal(
                        &JsonValue::Object(call.arguments.clone()),
                        &JsonValue::Object(intent_args.clone()),
                    ) {
                        slot.arguments = intent_args.clone();
                    }
                }
            }
            crate::harness::types::write_state(&live, &state)?;
            Ok(Some(NextTaskState::Running {
                checkpoint: serde_json::to_value(intent).unwrap_or(JsonValue::Null),
            }))
        })
    });
    runtime.commit(change, context).await
}

/// Woken from a park (upstream the `parked` phase): resolve the tool again,
/// record intent with the wake, and run `execute()` again. A tool that no
/// longer resolves cannot run or clean up; the call ends `failed`, so what it
/// owns is aborted.
async fn parked_phase(
    task: &RunningTask,
    runtime: &dyn TaskRuntime,
    context: &Context,
) -> SessionResult<()> {
    let checkpoint = parse_checkpoint(task.checkpoint())?;
    let ToolCheckpoint::Parked {
        arguments,
        checkpoint: parked,
        tool: resolved,
        ..
    } = checkpoint
    else {
        return Ok(());
    };
    let resumed = Resumed {
        wake: task.wake().cloned(),
        checkpoint: parked.clone(),
    };
    // Cut off too often is checked before every phase (`run_phase`).
    let input = parse_input(task)?;
    let call = resolved_call(
        read_call(runtime, &input, context).await?,
        resolved.as_deref(),
        context,
    );
    let tool = resolve_tool(runtime, &input, &call.call.name, context).await?;
    let Some(tool) = tool else {
        let message = format!("Tool {} is not available", call.call.name);
        let _ = runtime.report(format!(
            "{}: its parked call {} cannot run again",
            message, call.call.id
        ));
        return settle_from_slot(
            runtime,
            &input,
            &call,
            None,
            Ending::Failed(message.clone()),
            ("tool_unavailable", &message),
            context,
        )
        .await;
    };
    let replay = match tool.replay {
        ToolReplay::Safe => "safe",
        ToolReplay::Unsafe => "unsafe",
    }
    .to_string();
    commit_intent(
        runtime,
        &input,
        ToolCheckpoint::Execute {
            arguments: arguments.clone(),
            replay,
            wake: resumed.wake.clone(),
            checkpoint: resumed.checkpoint.clone(),
            tool: resolved,
        },
        context,
    )
    .await?;
    run(runtime, &input, &call, &tool, arguments, resumed, context).await
}

async fn execute_phase(
    task: &RunningTask,
    runtime: &dyn TaskRuntime,
    context: &Context,
) -> SessionResult<()> {
    let checkpoint = parse_checkpoint(task.checkpoint())?;
    let ToolCheckpoint::Execute {
        arguments,
        replay,
        wake,
        checkpoint: parked,
        tool: resolved,
    } = checkpoint
    else {
        return Ok(());
    };
    let resumed = Resumed {
        wake: wake.clone(),
        checkpoint: parked.clone(),
    };
    let input = parse_input(task)?;
    let call = resolved_call(
        read_call(runtime, &input, context).await?,
        resolved.as_deref(),
        context,
    );
    let tool = resolve_tool(runtime, &input, &call.call.name, context).await?;
    if replay == "safe"
        && let Some(tool) = &tool
        && tool.replay == ToolReplay::Safe
    {
        // The rerun reports from scratch: clear what the interrupted attempt
        // published, and show the slot running with the arguments it runs with
        // again, as the deferred commit that showed them may have been lost
        // with the crash. A woken run keeps the details and diagnostics earlier
        // runs left, as a park does.
        clear_slot(runtime, resumed.wake.is_some(), &arguments, context).await?;
        return run(runtime, &input, &call, tool, arguments, resumed, context).await;
    }
    // A woken run may have restarted external work that nothing will collect now.
    if resumed.wake.is_some()
        && let Some(tool) = &tool
    {
        cancel(
            runtime,
            &input,
            &call,
            tool,
            &arguments,
            parked.clone(),
            context,
        )
        .await?;
    }
    let message = format!(
        "Tool {} was interrupted and may have partially run",
        call.call.name
    );
    settle_from_slot(
        runtime,
        &input,
        &call,
        Some(tool),
        Ending::Failed(message.clone()),
        ("interrupted", &message),
        context,
    )
    .await
}

async fn settle_from_slot(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: Option<Option<ToolRegistration>>,
    ending: Ending,
    failure: (&str, &str),
    context: &Context,
) -> SessionResult<()> {
    let (code, message) = failure;
    let (mut result, truncation) =
        from_slot(read_slot(runtime, context).await?.as_ref(), code, message);
    match tool {
        Some(tool) => {
            result = prepare_harness_result(
                runtime,
                input,
                call,
                tool.as_ref(),
                result,
                truncation,
                context,
            )
            .await?;
        }
        // Without the hooks the retained output stands, so its truncation does.
        None => {
            if let Some(truncation) = truncation {
                result
                    .diagnostics
                    .get_or_insert_with(Vec::new)
                    .push(truncation);
            }
        }
    }
    settle(
        runtime,
        input,
        call,
        ending,
        {
            let owned = result.clone();
            Arc::new(move |_| owned.clone())
        },
        context,
        None,
    )
    .await
}

/// The called tool: among the tools the model is offered for a model-issued
/// call, else among those tools may call, by its exact name; for a call naming
/// a namespace's tool that may still arrive (the input's `namespace`), among
/// that namespace's tools by `find_tool_named`, as code mode matches the
/// members scripts write.
async fn resolve_tool(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    name: &str,
    context: &Context,
) -> SessionResult<Option<ToolRegistration>> {
    if matches!(
        input,
        ToolTaskInput::Model {
            unoffered: Some(true),
            ..
        }
    ) {
        return Ok(None);
    }
    let agent: Agent = runtime.agent(context).await?;
    match input {
        ToolTaskInput::Model { .. } => {
            Ok(agent.tools.iter().find(|tool| tool.name() == name).cloned())
        }
        ToolTaskInput::Nested {
            namespace: None, ..
        } => Ok(agent
            .callable
            .iter()
            .find(|tool| tool.name() == name)
            .cloned()),
        ToolTaskInput::Nested {
            namespace: Some(namespace),
            ..
        } => {
            let tools = tools_under(&agent.callable, namespace);
            Ok(rpi_codemode::names::find_tool_named(&tools, name, |tool| tool.name()).cloned())
        }
    }
}

/// The tools named `<namespace>__<tool>`.
fn tools_under(tools: &[ToolRegistration], namespace: &str) -> Vec<ToolRegistration> {
    let prefix = format!("{namespace}__");
    tools
        .iter()
        .filter(|tool| tool.name().starts_with(&prefix))
        .cloned()
        .collect()
}

/// The call as it runs: named after the tool it resolved to, when that is not
/// the name it was made with.
fn resolved_call(mut call: ToolHookCall, tool: Option<&str>, context: &Context) -> ToolHookCall {
    let Some(tool) = tool else {
        return call;
    };
    if tool == call.call.name {
        return call;
    }
    context.telemetry().set_attributes(
        serde_json::json!({ "tool.name": tool })
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    call.call.name = tool.to_string();
    call
}

/// A checkpoint's `tool`: the name the call runs under, when it is not the one
/// the call was made with.
fn renamed(input: &ToolTaskInput, call: &ToolHookCall) -> Option<String> {
    match input {
        ToolTaskInput::Nested { call: original, .. } if original.name != call.call.name => {
            Some(call.call.name.clone())
        }
        _ => None,
    }
}

enum MissingTool {
    Wait { until: f64 },
    Unavailable { message: String },
}

/// How long a nested call waits for a pending namespace's tool.
const PENDING_TOOL_WAIT_MS: f64 = 60_000.0;

/// The memo of when a nested call stops waiting for its tool.
const PENDING_UNTIL: &str = "pi.tool.pendingUntil";

/// Tools a missing tool's message lists of its namespace.
const MISSING_TOOL_LIST: usize = 10;

/// Why a call's tool did not resolve, or until when the call waits for it: a
/// call naming a tool of a pending namespace (`ToolNamespace.pending`: its
/// tools may still arrive) waits a minute at most from its first wait, waking
/// at every registry change to resolve again. The message tells a namespace
/// still connecting from one without such a tool.
async fn missing_tool(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    name: &str,
    context: &Context,
) -> SessionResult<MissingTool> {
    let unavailable = format!("Tool {name} is not available");
    let ToolTaskInput::Nested {
        namespace: Some(namespace),
        ..
    } = input
    else {
        return Ok(MissingTool::Unavailable {
            message: unavailable,
        });
    };
    let agent = runtime.agent(context).await?;
    if pending_namespaces(&agent.extensions).contains(namespace) {
        let now = runtime.now()?;
        let default_until = now + PENDING_TOOL_WAIT_MS;
        let until = match runtime.memo(PENDING_UNTIL, context).await? {
            Some(value) => value.as_f64().unwrap_or(default_until),
            None => runtime
                .memo_set(PENDING_UNTIL, JsonValue::from(default_until), context)
                .await?
                .as_f64()
                .unwrap_or(default_until),
        };
        if runtime.now()? < until {
            return Ok(MissingTool::Wait { until });
        }
        return Ok(MissingTool::Unavailable {
            message: format!("{unavailable}: {namespace} is still connecting after a minute"),
        });
    }
    let tools: Vec<String> = tools_under(&agent.callable, namespace)
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    if tools.is_empty() {
        return Ok(MissingTool::Unavailable {
            message: format!("{unavailable}: {namespace} has no tools"),
        });
    }
    let mut listed = tools
        .iter()
        .take(MISSING_TOOL_LIST)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if tools.len() > MISSING_TOOL_LIST {
        listed.push_str(", ...");
    }
    Ok(MissingTool::Unavailable {
        message: format!("{unavailable}: {namespace} has no such tool. Its tools: {listed}"),
    })
}

/// Resolved output bounds of one tool call.
#[derive(Debug, Clone, Copy)]
struct OutputLimitsSpec {
    max_bytes: u64,
    max_lines: u64,
    retain: OutputRetain,
}

fn resolve_output_limits(limits: Option<OutputLimits>) -> OutputLimitsSpec {
    OutputLimitsSpec {
        max_bytes: limits
            .and_then(|limits| limits.max_bytes)
            .unwrap_or(crate::truncate::DEFAULT_MAX_BYTES),
        max_lines: limits
            .and_then(|limits| limits.max_lines)
            .unwrap_or(crate::truncate::DEFAULT_MAX_LINES),
        retain: limits
            .and_then(|limits| limits.retain)
            .unwrap_or(OutputRetain::Head),
    }
}

/// What a running tool reported through its api: output, the last details, and
/// diagnostics.
struct Reported {
    output: crate::harness::output::OutputBuffer,
    limits: OutputLimitsSpec,
    diagnostics: Vec<ToolDiagnostic>,
    details: Option<JsonValue>,
}

/// What one progress commit has already written.
struct WrittenReport {
    text: String,
    details: Option<JsonValue>,
    diagnostics: usize,
}

/// Tracks nested-call admissions a tool started but has not finished admitting;
/// cleanup waits for them so it sees every nested call.
struct AdmissionTracker {
    state: Mutex<(bool, usize)>,
    notify: tokio::sync::Notify,
}

impl AdmissionTracker {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, 0)),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn is_ended(&self) -> bool {
        self.state.lock().map(|state| state.0).unwrap_or(true)
    }

    /// Register one admission; fails once the call settled.
    fn begin(self: &Arc<Self>) -> Result<Admission, String> {
        let mut state = self.state.lock().map_err(|_| "tool state".to_string())?;
        if state.0 {
            return Err("tool call has settled".to_string());
        }
        state.1 += 1;
        Ok(Admission {
            tracker: Arc::clone(self),
        })
    }

    /// No admission starts after this; later `begin` calls fail.
    fn end(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.0 = true;
        }
    }

    /// Wait until every registered admission finished.
    async fn drain(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking: `notify_waiters` stores no permit.
            notified.as_mut().enable();
            let active = self.state.lock().map(|state| state.1).unwrap_or(0);
            if active == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct Admission {
    tracker: Arc<AdmissionTracker>,
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Ok(mut state) = self.tracker.state.lock() {
            state.1 = state.1.saturating_sub(1);
        }
        self.tracker.notify.notify_waiters();
    }
}

/// What a settled call executed with: how long the attempt took, and whether
/// the tool declares `structuredOutputSchema`.
#[derive(Debug, Clone, Copy)]
struct Executed {
    measured: Option<u64>,
    structured: bool,
}

/// What a run of `execute()` starts from after a park: why it woke, and what
/// the call last parked with (kept beside [`Resumed`] for the api).
///
/// Execute with the resolved implementation, then settle its result or park
/// the call.
async fn run(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: &ToolRegistration,
    args: JsonObject,
    resumed: Resumed,
    context: &Context,
) -> SessionResult<()> {
    let attempt = start_attempt(runtime, input, call, tool, &resumed, context).await;
    let mut ending = Ending::Completed;
    // Execution time of this attempt, for a record without `startedAt`.
    let mut measured: Option<u64> = None;
    let returned = match runtime.env(context).await {
        Ok(env) => {
            if let Ok(mut slot) = attempt.env.lock() {
                *slot = env;
            }
            let started = std::time::Instant::now();
            let executed = tool
                .execute
                .execute(args.clone(), attempt.api.as_ref(), context)
                .await;
            measured = Some(started.elapsed().as_millis() as u64);
            executed
        }
        Err(error) => Err(Box::new(error) as ToolExecuteError),
    };
    let returned = match returned {
        Ok(returned) => returned,
        Err(error) => {
            if runtime.signal().is_cancelled() {
                attempt.admissions.end();
                let pending = attempt.progress.stop().await;
                reject_waiters(pending, error.to_string());
                return Err(SessionError::Aborted);
            }
            ending = Ending::Failed(format!("Tool {} threw", call.call.name));
            // A throw, from `execute()` or from building the environment, ends
            // the task `failed`, which cancels what the call owned; it no
            // longer supervises it. The error text is already in the result.
            runtime.report_info(
                crate::harness::types::ReportInfo::new(
                    crate::harness::types::ReportKind::TaskError,
                )
                .with_task(crate::harness::types::ReportTask::new(
                    runtime.task_id(),
                    TOOL_TASK_NAME,
                    runtime.conversation_id(),
                )),
            );
            ToolReturned::Result(error_result(&error.to_string()))
        }
    };
    // Details still waiting for a progress commit settle with the next commit,
    // the park's or the result's.
    let pending = attempt.end().await;
    let mut returned = returned;
    if is_park(&returned) {
        let ToolReturned::Park(parked) = &returned else {
            unreachable!("checked park");
        };
        let invalid = park(runtime, input, call, tool, &args, parked, &attempt, context).await;
        match invalid {
            Ok(None) => {
                resolve_waiters(pending);
                return Ok(());
            }
            Ok(Some(invalid)) => {
                returned = ToolReturned::Result(harness_error(
                    "invalid_park",
                    &format!(
                        "Tool {} returned an invalid park: {invalid}",
                        call.call.name
                    ),
                ));
                ending =
                    Ending::Failed(format!("Tool {} returned an invalid park", call.call.name));
            }
            Err(error) => {
                reject_waiters(pending, error.to_string());
                return Err(error);
            }
        }
    }
    let ToolReturned::Result(result) = returned else {
        unreachable!("a park was settled above");
    };
    let structured = tool.structured_output_schema.is_some();
    let settled = final_result(
        runtime,
        input,
        call,
        Some(tool),
        result,
        &attempt.reported,
        context,
    )
    .await;
    let result = match settled {
        Ok(result) => result,
        Err(error) => {
            reject_waiters(pending, error.to_string());
            return Err(error);
        }
    };
    settle(
        runtime,
        input,
        call,
        ending,
        {
            let result = result.clone();
            Arc::new(move |slot: Option<&SlotSnapshot>| match slot {
                Some(slot) => apply_result_to_slot(slot, &result),
                None => result.clone(),
            })
        },
        context,
        Some(Executed {
            measured,
            structured,
        }),
    )
    .await?;
    resolve_waiters(pending);
    Ok(())
}

/// One run of the tool's code (`execute()` or `cancel`): its api, what it
/// reported, and its progress commits (upstream `Attempt`).
struct Attempt {
    api: Arc<ToolApi>,
    reported: Arc<Mutex<Reported>>,
    progress: crate::harness::output::Progress,
    admissions: Arc<AdmissionTracker>,
    /// Built for this run with `HarnessOptions.env`, so a rerun after recovery
    /// gets the conversation's environment at that time.
    env: Arc<Mutex<Option<Arc<dyn crate::env::types::ExecutionEnv>>>>,
}

impl Attempt {
    /// No admission starts after this; later `begin` calls fail. Let those
    /// underway commit, so settlement aborts and lists their calls; end the
    /// output; stop progress and return its waiters.
    async fn end(&self) -> Vec<crate::harness::output::ProgressWaiter> {
        self.admissions.end();
        self.admissions.drain().await;
        if let Ok(mut reported) = self.reported.lock() {
            reported.output.end();
        }
        // Details still waiting for a progress commit settle with the terminal
        // commit, the final flush.
        self.progress.stop().await
    }
}

/// Start a run of the tool's code. A woken run adds to the details and
/// diagnostics earlier runs left in the slot (spec suspendable §4.2), so it
/// starts from them; a nested call without progress keeps none there.
async fn start_attempt(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: &ToolRegistration,
    resumed: &Resumed,
    context: &Context,
) -> Attempt {
    let limits = resolve_output_limits(tool.output_limits);
    let streams = match input {
        ToolTaskInput::Model { .. } => true,
        ToolTaskInput::Nested { progress, .. } => *progress != Some(false),
    };
    let kept = if resumed.wake.is_some() && streams {
        read_slot(runtime, context).await.ok().flatten()
    } else {
        None
    };
    let reported = Arc::new(Mutex::new(Reported {
        output: crate::harness::output::OutputBuffer::new(crate::harness::output::OutputLimits {
            max_bytes: limits.max_bytes,
            max_lines: limits.max_lines,
            retain: limits.retain,
        }),
        limits,
        diagnostics: kept
            .as_ref()
            .and_then(|kept| kept.diagnostics.clone())
            .unwrap_or_default(),
        details: kept.as_ref().and_then(|kept| kept.details.clone()),
    }));
    let progress = publish_progress(runtime, Arc::clone(&reported), streams, context);
    let resumes = tool.replay == ToolReplay::Safe;
    let sequence = Arc::new(AtomicUsize::new(0));
    let admissions = Arc::new(AdmissionTracker::new());
    let env: Arc<Mutex<Option<Arc<dyn crate::env::types::ExecutionEnv>>>> =
        Arc::new(Mutex::new(None));
    let api = Arc::new(ToolApi {
        runtime: runtime.handle(),
        call_id: call.call.id.clone(),
        resumed: resumed.clone(),
        base_parks: Arc::new(Mutex::new(Vec::new())),
        env: Arc::clone(&env),
        reported: Arc::clone(&reported),
        progress: progress.clone(),
        admissions: Arc::clone(&admissions),
        sequence,
        resumes,
        made_nested: AtomicBool::new(false),
        cleaning: AtomicBool::new(false),
    });
    Attempt {
        api,
        reported,
        progress,
        admissions,
        env,
    }
}

/// Park the call (spec suspendable §4.2). One commit persists the details and
/// diagnostics the attempt reported, shows the slot `sleeping` or `waiting`
/// without output, and stores the `parked` checkpoint with the park's sleep or
/// wait; the call's live nested calls keep running. `Ok(Some(reason))` is why
/// the park is invalid instead. When the commit is refused because the call was
/// abort-marked meanwhile, `cancel` cleans up what the run started before the
/// error ends the run.
#[allow(clippy::too_many_arguments)]
async fn park(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: &ToolRegistration,
    args: &JsonObject,
    returned: &ToolPark,
    attempt: &Attempt,
    context: &Context,
) -> SessionResult<Option<String>> {
    let shape = park_error(tool, returned, attempt.api.as_ref());
    if let Some(shape) = shape {
        return Ok(Some(shape));
    }
    if let ToolPark::Wait { on, .. } = returned {
        for id in on {
            let owner = runtime
                .get_task(*id, context)
                .await?
                .and_then(|record| record.owner);
            if owner != Some(runtime.task_id()) {
                return Ok(Some(format!("task {id} is not owned by the call")));
            }
        }
    }
    let replay = match tool.replay {
        ToolReplay::Safe => "safe",
        ToolReplay::Unsafe => "unsafe",
    }
    .to_string();
    let parked = ToolCheckpoint::Parked {
        arguments: args.clone(),
        replay,
        checkpoint: returned.checkpoint().cloned(),
        tool: renamed(input, call),
    };
    let streams = match input {
        ToolTaskInput::Model { .. } => true,
        ToolTaskInput::Nested { progress, .. } => *progress != Some(false),
    };
    let (details, diagnostics) = {
        let guard = attempt
            .reported
            .lock()
            .map_err(|_| SessionError::message("tool state"))?;
        (guard.details.clone(), guard.diagnostics.clone())
    };
    let status = match returned {
        ToolPark::Sleep { .. } => ToolSlotStatus::Sleeping,
        ToolPark::Wait { .. } => ToolSlotStatus::Waiting,
    };
    let next = match returned {
        ToolPark::Sleep { until, signals, .. } => NextTaskState::Sleeping {
            checkpoint: serde_json::to_value(parked.clone()).unwrap_or(JsonValue::Null),
            until: *until,
            signals: signals.clone(),
        },
        ToolPark::Wait { on, policy, .. } => NextTaskState::Waiting {
            checkpoint: serde_json::to_value(parked.clone()).unwrap_or(JsonValue::Null),
            on: on.clone(),
            policy: *policy,
        },
    };
    let conversation_id = runtime.conversation_id();
    let task_id = runtime.task_id();
    let change: TaskCommitFn = Arc::new(move |tx, _current| {
        let next = next.clone();
        let details = details.clone();
        let diagnostics = diagnostics.clone();
        Box::pin(async move {
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            if let Some(mut slot) = tool_slot_mut(&mut state, task_id) {
                let progress = slot.progress();
                if streams {
                    if details.is_some() {
                        progress.details = details.clone();
                    }
                    if !diagnostics.is_empty() {
                        progress.diagnostics = Some(diagnostics.clone());
                    }
                }
                clear_output(progress);
                progress.status = status;
            }
            crate::harness::types::write_state(&live, &state)?;
            Ok(Some(next))
        })
    });
    match runtime.commit(change, context).await {
        Ok(()) => Ok(None),
        Err(error) => {
            // The sleep or wait broke a rule the commit checks: a deadline, a
            // used key, a missing task, a wait cycle. A close seals the Session
            // before it signals the run; an abort mark does not.
            if !runtime.signal().is_cancelled() && !runtime.close_signal().is_cancelled() {
                return Ok(Some(error.to_string()));
            }
            // Abort-marked meanwhile, unlike a close, which leaves the run to
            // recovery: the park is not stored, so clean up with its checkpoint
            // now, in a context only the Harness's close cancels.
            if !runtime.close_signal().is_cancelled() {
                let cleanup = crate::chord::context::with_abort_signal(
                    runtime.close_signal(),
                    &crate::chord::context::without_abort_signal(context),
                );
                let abort_marked = runtime
                    .get_task(runtime.task_id(), &cleanup)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|record| record.abort_requested);
                if abort_marked {
                    cancel(
                        runtime,
                        input,
                        call,
                        tool,
                        args,
                        returned.checkpoint().cloned(),
                        &cleanup,
                    )
                    .await?;
                }
            }
            Err(error)
        }
    }
}

/// Run the tool's `cancel`, if it has one, to clean up the external work of a
/// call that parked (spec suspendable §4.2): `api.checkpoint` is the last
/// park's, `api.wake` undefined, and the api starts no nested calls or tasks.
/// A throw is reported; the call ends either way.
async fn cancel(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: &ToolRegistration,
    args: &JsonObject,
    checkpoint: Option<JsonValue>,
    context: &Context,
) -> SessionResult<()> {
    if !tool.execute.has_cancel() {
        return Ok(());
    }
    let resumed = Resumed {
        wake: None,
        checkpoint,
    };
    let attempt = start_attempt(runtime, input, call, tool, &resumed, context).await;
    // No nested call or task starts in a cleanup (`ToolApi::cleaning` refuses
    // them); the api still reports, as upstream replaces only `executeTool`
    // and `createTask`.
    attempt.api.cleaning.store(true, Ordering::SeqCst);
    let outcome = match runtime.env(context).await {
        Ok(env) => {
            if let Ok(mut slot) = attempt.env.lock() {
                *slot = env;
            }
            tool.execute
                .cancel(args.clone(), attempt.api.as_ref(), context)
                .await
        }
        Err(error) => Err(Box::new(error) as ToolExecuteError),
    };
    if let Err(error) = outcome
        && !context
            .abort_signal()
            .is_some_and(|signal| signal.is_cancelled())
    {
        // Only the Harness's close cancels a cleanup.
        report_tool_error(runtime, tool, error.to_string(), context).await;
    }
    for waiter in attempt.end().await {
        waiter.resolve();
    }
    Ok(())
}

/// Report a failure of the tool's code as an `extension_error`, naming its
/// extension when the agent resolves (upstream `reportToolError`).
async fn report_tool_error(
    runtime: &dyn TaskRuntime,
    tool: &ToolRegistration,
    message: String,
    context: &Context,
) {
    let extension = runtime
        .agent(context)
        .await
        .map(|agent| crate::harness::agent::tool_extension(&agent, tool.name()).map(str::to_string))
        .unwrap_or(None);
    let mut info =
        crate::harness::types::ReportInfo::new(crate::harness::types::ReportKind::ExtensionError)
            .with_task(crate::harness::types::ReportTask::new(
                runtime.task_id(),
                TOOL_TASK_NAME,
                runtime.conversation_id(),
            ));
    if let Some(extension) = extension {
        info = info.with_extension(extension);
    }
    runtime.report_info(info);
    let _ = runtime.report(message);
}

/// The result with the durable slot's partial output merged in (settling
/// `build` runs inside the terminal commit; the result is already complete, so
/// this only matters for error paths built from the slot).
fn apply_result_to_slot(_slot: &SlotSnapshot, result: &ToolExecutionResult) -> ToolExecutionResult {
    result.clone()
}

fn error_result(message: &str) -> ToolExecutionResult {
    ToolExecutionResult {
        is_error: Some(true),
        diagnostics: Some(vec![tool_diagnostic("tool_error", message)]),
        ..Default::default()
    }
}

fn resolve_waiters(waiters: Vec<crate::harness::output::ProgressWaiter>) {
    for waiter in waiters {
        waiter.resolve();
    }
}

fn reject_waiters(waiters: Vec<crate::harness::output::ProgressWaiter>, error: String) {
    for waiter in waiters {
        waiter.reject(error.clone());
    }
}

/// Throttled commits of what the tool reported into its `pi.live` slot, each
/// writing only what changed since the last one.
fn publish_progress(
    runtime: &dyn TaskRuntime,
    reported: Arc<Mutex<Reported>>,
    enabled: bool,
    context: &Context,
) -> crate::harness::output::Progress {
    let shared = runtime.handle();
    let settings = runtime.settings();
    let written = Arc::new(Mutex::new(WrittenReport {
        text: String::new(),
        details: None,
        diagnostics: 0,
    }));
    let context = context.clone();
    let write_shared = Arc::clone(&shared);
    let write_reported = Arc::clone(&reported);
    let write_written = Arc::clone(&written);
    let error_shared = Arc::clone(&shared);
    let now_runtime = Arc::clone(&shared);
    let timer_runtime = Arc::clone(&shared);
    let clock = crate::harness::output::ProgressClock {
        now: Arc::new(move || now_runtime.now().unwrap_or(0.0)),
        arm: Arc::new(move |callback, delay_ms| {
            let _ = timer_runtime.set_timer(callback, delay_ms.max(0.0).round() as u64);
        }),
    };
    crate::harness::output::Progress::with_clock(
        move || {
            let shared = Arc::clone(&write_shared);
            let reported = Arc::clone(&write_reported);
            let written = Arc::clone(&write_written);
            let context = context.clone();
            Box::pin(async move {
                if !enabled {
                    return Ok(0);
                }
                flush_reported(shared, context, reported, written).await
            })
        },
        move |error| {
            if !error_shared.signal().is_cancelled() {
                let _ = error_shared.report(error);
            }
        },
        settings.progress.output_interval_ms,
        clock,
    )
}

async fn flush_reported(
    runtime: Arc<dyn TaskRuntime>,
    context: Context,
    reported: Arc<Mutex<Reported>>,
    written: Arc<Mutex<WrittenReport>>,
) -> Result<u64, String> {
    // Capture everything synchronously: the tool keeps reporting while the
    // commit is in flight.
    let (text, dropped_bytes, dropped_lines, diagnostics, details) = {
        let mut guard = reported.lock().map_err(|_| "tool state".to_string())?;
        let snapshot = guard.output.snapshot();
        (
            snapshot.text,
            snapshot.dropped_bytes,
            snapshot.dropped_lines,
            guard.diagnostics.clone(),
            guard.details.clone(),
        )
    };
    let (previous_text, previous_details, previous_count) = {
        let guard = written.lock().map_err(|_| "progress state".to_string())?;
        (guard.text.clone(), guard.details.clone(), guard.diagnostics)
    };
    let added: Vec<ToolDiagnostic> = diagnostics[previous_count.min(diagnostics.len())..].to_vec();
    let details_changed = details != previous_details;
    // What the commit writes as a Chord diff of the string: an append, or the
    // whole window when the retained tail slid.
    let mut bytes: u64 = 0;
    if text != previous_text {
        let shared = if text.starts_with(&previous_text) {
            previous_text.len()
        } else {
            0
        };
        bytes += (text.len() - shared) as u64;
    }
    if details_changed {
        bytes += serde_json::to_string(&details.clone().unwrap_or(JsonValue::Null))
            .map(|text| text.len() as u64)
            .unwrap_or(0);
    }
    if !added.is_empty() {
        bytes += serde_json::to_string(&added)
            .map(|text| text.len() as u64)
            .unwrap_or(0);
    }
    let task_id = runtime.task_id();
    let conversation_id = runtime.conversation_id();
    let commit_text = text.clone();
    let commit_details = details.clone();
    let commit_added = added;
    let commit: TaskCommitFn = Arc::new(move |tx, _current| {
        let text = commit_text.clone();
        let details = commit_details.clone();
        let added = commit_added.clone();
        Box::pin(async move {
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            if let Some(mut slot) = tool_slot_mut(&mut state, task_id) {
                let progress = slot.progress();
                if progress.output.as_deref() != Some(text.as_str()) {
                    progress.output = Some(text);
                }
                if dropped_bytes > 0 {
                    progress.dropped_bytes = Some(dropped_bytes);
                }
                if dropped_lines > 0 {
                    progress.dropped_lines = Some(dropped_lines);
                }
                if details_changed && details.is_some() {
                    progress.details = details;
                }
                if !added.is_empty() {
                    let list = progress.diagnostics.get_or_insert_with(Vec::new);
                    list.extend(added);
                }
            }
            crate::harness::types::write_state(&live, &state)?;
            Ok(None)
        })
    });
    runtime
        .commit_with_options(
            commit,
            &context,
            crate::session::CommitOptions {
                persistence: Some(crate::session::CommitPersistence::Deferred { within_ms: None }),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    {
        let mut guard = written.lock().map_err(|_| "progress state".to_string())?;
        guard.text = text;
        guard.details = details;
        guard.diagnostics = diagnostics.len();
    }
    Ok(bytes)
}

/// The settled result: the tool's result with the retained output and last
/// details as fallbacks, its diagnostics after those reported through the api,
/// `afterTool` applied, explicit text bounded, and `structuredOutput` checked
/// against the tool's schema.
async fn final_result(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: Option<&ToolRegistration>,
    result: ToolExecutionResult,
    reported: &Arc<Mutex<Reported>>,
    context: &Context,
) -> SessionResult<ToolExecutionResult> {
    let limits = reported
        .lock()
        .map(|guard| guard.limits)
        .unwrap_or(OutputLimitsSpec {
            max_bytes: crate::truncate::DEFAULT_MAX_BYTES,
            max_lines: crate::truncate::DEFAULT_MAX_LINES,
            retain: OutputRetain::Head,
        });
    let (retained, diagnostics, details) = {
        let mut guard = reported
            .lock()
            .map_err(|_| SessionError::message("tool state"))?;
        let retained = if result.output.is_none() {
            Some(guard.output.snapshot())
        } else {
            None
        };
        (retained, guard.diagnostics.clone(), guard.details.clone())
    };
    let output: Vec<ToolResultContent> = match &retained {
        Some(retained) => {
            if retained.text.is_empty() {
                Vec::new()
            } else {
                vec![ToolResultContent::Text(TextContent {
                    text: retained.text.clone(),
                    text_signature: None,
                })]
            }
        }
        None => result.output.clone().unwrap_or_default(),
    };
    let mut harness: Vec<ToolDiagnostic> = Vec::new();
    let mut final_result = ToolExecutionResult {
        output: Some(output.clone()),
        structured_output: result.structured_output.clone(),
        is_error: result.is_error,
        details: result.details.clone().or(details),
        diagnostics: Some(
            diagnostics
                .into_iter()
                .chain(result.diagnostics.clone().unwrap_or_default())
                .collect(),
        ),
        usage: result.usage.clone(),
        control: result.control.clone(),
    };
    let agent = runtime.agent(context).await?;
    for handlers in agent_hooks(&agent, TOOL_TASK_NAME) {
        if let HookHandlers::Tool(hooks) = handlers {
            let api = crate::harness::types::RuntimeHookApi { runtime };
            if let Some(replaced) = crate::harness::types::contain_hook(
                hooks.after_tool(call, final_result.clone(), &api, context),
                runtime,
                "afterTool",
                TOOL_TASK_NAME,
            )
            .await
            .flatten()
            {
                final_result = replaced;
            }
        }
    }
    // The retained output's truncation applies only while afterTool kept that
    // output.
    if let Some(retained) = &retained
        && retained.dropped_bytes > 0
        && final_result.output.as_ref() == Some(&output)
    {
        harness.push(truncated(
            &crate::harness::output::BoundedOutput {
                text: String::new(),
                dropped_bytes: retained.dropped_bytes,
                dropped_lines: retained.dropped_lines,
            },
            Some(limits.retain),
        ));
    }
    let (bounded, dropped_bytes, dropped_lines) =
        bound_content(final_result.output.clone().unwrap_or_default(), limits);
    if dropped_bytes > 0 {
        harness.push(truncated(
            &crate::harness::output::BoundedOutput {
                text: String::new(),
                dropped_bytes,
                dropped_lines,
            },
            Some(limits.retain),
        ));
    }
    final_result.output = Some(bounded.clone());
    if let Some(tool) = tool
        && let Some(broken) = structured_output_error(tool, &final_result)
    {
        final_result.structured_output = None;
        if input.is_nested() {
            final_result.is_error = Some(true);
            harness.push(tool_diagnostic("invalid_structured_output", &broken));
        } else {
            // The model never sees structured output, so its call stands; the
            // host learns of the broken tool (upstream reports an extension
            // error for the tool's own contract).
            let _ = runtime.report(broken);
            runtime.report_info(
                crate::harness::types::ReportInfo::new(
                    crate::harness::types::ReportKind::ExtensionError,
                )
                .with_task(crate::harness::types::ReportTask::new(
                    runtime.task_id(),
                    TOOL_TASK_NAME,
                    runtime.conversation_id(),
                )),
            );
        }
    }
    // Programs get the tool's own value: without a schema, its output.
    if input.is_nested() && tool.is_none_or(|tool| tool.structured_output_schema.is_none()) {
        final_result.structured_output = Some(output_value(&bounded));
    }
    // A schema tool's error result without structured output has its text only
    // in the output, which programs never get: it becomes an error diagnostic.
    if input.is_nested()
        && tool.is_some_and(|tool| tool.structured_output_schema.is_some())
        && final_result.is_error == Some(true)
        && final_result.structured_output.is_none()
        && !final_result
            .diagnostics
            .iter()
            .flatten()
            .chain(harness.iter())
            .any(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
    {
        let text = bounded
            .iter()
            .filter_map(|item| match item {
                ToolResultContent::Text(text) => Some(text.text.as_str()),
                ToolResultContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            harness.push(tool_diagnostic("tool_error", &text));
        }
    }
    let mut all_diagnostics = final_result.diagnostics.take().unwrap_or_default();
    all_diagnostics.extend(harness);
    final_result.diagnostics = Some(all_diagnostics);
    Ok(final_result)
}

/// Compiled `structuredOutputSchema` validators, keyed by the schema text: a
/// script settles many results against the same tool schema (upstream caches
/// them in a WeakMap, `tool.ts` `structuredValidators`).
static SCHEMA_VALIDATORS: LazyLock<
    Mutex<std::collections::HashMap<String, Arc<jsonschema::Validator>>>,
> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

fn schema_validator(schema: &JsonValue) -> Result<Arc<jsonschema::Validator>, String> {
    let key = serde_json::to_string(schema).unwrap_or_default();
    if let Ok(cache) = SCHEMA_VALIDATORS.lock()
        && let Some(validator) = cache.get(&key)
    {
        return Ok(Arc::clone(validator));
    }
    let validator = Arc::new(jsonschema::draft7::new(schema).map_err(|error| error.to_string())?);
    if let Ok(mut cache) = SCHEMA_VALIDATORS.lock() {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&validator));
    }
    Ok(validator)
}

/// Why a result's `structured_output` breaks the tool's contract, or `None`
/// when it keeps it.
fn structured_output_error(
    tool: &ToolRegistration,
    result: &ToolExecutionResult,
) -> Option<String> {
    let schema = tool.structured_output_schema.as_ref();
    let value = result.structured_output.as_ref();
    match (schema, value) {
        (None, None) => None,
        (None, Some(_)) => Some(format!(
            "Tool {} returned structuredOutput but declares no structuredOutputSchema",
            tool.name()
        )),
        (Some(_), None) => {
            if result.is_error == Some(true) {
                None
            } else {
                Some(format!("Tool {} returned no structuredOutput", tool.name()))
            }
        }
        (Some(schema), Some(value)) => {
            let validator = match schema_validator(schema) {
                Ok(validator) => validator,
                Err(error) => {
                    return Some(format!(
                        "Tool {} has an invalid structuredOutputSchema: {error}",
                        tool.name()
                    ));
                }
            };
            if validator.is_valid(value) {
                return None;
            }
            let (path, message) = validator
                .iter_errors(value)
                .next()
                .map(|error| {
                    let path = error.instance_path().to_string();
                    let path = path.trim_start_matches('/').replace('/', ".");
                    let path = if path.is_empty() {
                        "root".to_string()
                    } else {
                        path
                    };
                    (path, error.to_string())
                })
                .unwrap_or_else(|| ("root".to_string(), "invalid".to_string()));
            Some(format!(
                "Tool {} returned structuredOutput that does not match its schema: {path}: {message}",
                tool.name()
            ))
        }
    }
}

/// What programs get of a tool's output when it declares no schema: one text
/// item as its string, one image as itself, nothing as `""`, and anything else
/// as the content list.
fn output_value(output: &[ToolResultContent]) -> JsonValue {
    if output.is_empty() {
        return JsonValue::String(String::new());
    }
    if output.len() > 1 {
        return JsonValue::Array(output.iter().map(content_json).collect());
    }
    match &output[0] {
        ToolResultContent::Text(text) => JsonValue::String(text.text.clone()),
        ToolResultContent::Image(_) => content_json(&output[0]),
    }
}

/// One content block as programs see it: upstream's tagged blocks
/// (`{type:"text",text}` / `{type:"image",data,mimeType}`). `rpi-ai`'s image
/// struct carries no tag of its own, so the envelope adds it.
fn content_json(content: &ToolResultContent) -> JsonValue {
    match content {
        ToolResultContent::Text(text) => serde_json::json!({
            "type": "text",
            "text": text.text,
        }),
        ToolResultContent::Image(image) => serde_json::json!({
            "type": "image",
            "data": image.data,
            "mimeType": image.mime_type,
        }),
    }
}

/// Commit the tool's terminal state and mark its slot done.
async fn settle(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    ending: Ending,
    build: ToolResultBuilder,
    context: &Context,
    executed: Option<Executed>,
) -> SessionResult<()> {
    // A crash in between leaves the call in `execute`: a safe rerun reattaches
    // to the calls, an interruption ends here. Every live nested call the task
    // owns, also those an earlier attempt made and this one never called again.
    let nested_ids: Vec<TaskId> = runtime
        .owned_tasks(context)
        .await?
        .into_iter()
        .filter(|record| {
            record.kind == TOOL_TASK_NAME
                && serde_json::from_value::<ToolTaskInput>(record.input.clone())
                    .map(|input| input.is_nested())
                    .unwrap_or(false)
        })
        .map(|record| record.id)
        .collect();
    // Read before the settling commit: no admission starts after `ended`, and
    // those underway were awaited.
    let made_nested = runtime
        .memo(MADE_NESTED_CALLS, context)
        .await?
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    // Mark every nested call before waiting for any: one may run until a
    // sibling is cancelled, so aborting them serially could deadlock.
    let aborts = nested_ids
        .into_iter()
        .map(|id| runtime.abort_owned(id, context));
    for result in futures::future::join_all(aborts).await {
        result?;
    }
    let conversation_id = runtime.conversation_id();
    let task_id = runtime.task_id();
    let input = input.clone();
    let call = call.clone();
    let ending = ending.clone();
    let runtime_now = runtime.now()?;
    let now = runtime_now as i64;
    let build_result = Arc::clone(&build);
    let change: TaskCommitFn = Arc::new(move |tx, current| {
        let input = input.clone();
        let call = call.clone();
        let ending = ending.clone();
        let build_result = Arc::clone(&build_result);
        let now = now;
        let runtime_now = runtime_now;
        Box::pin(async move {
            // The call's whole span, parks, reruns, and downtime included
            // (spec suspendable §4.2); a record from before lifecycle times
            // keeps the last attempt's execution time.
            let duration_ms = match current.record.started_at {
                Some(started_at) => Some(((runtime_now - started_at).max(0.0)).round() as u64),
                None => executed.and_then(|executed| executed.measured),
            };
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            let snapshot: Option<SlotSnapshot> = find_slot(&mut state, task_id)
                .as_mut()
                .map(|found| SlotSnapshot::from(&*found.progress()));
            let result = build_result(snapshot.as_ref());
            let settled = match &input {
                ToolTaskInput::Nested { parent, key, .. } => {
                    let nested = nested_result(
                        task_id,
                        &result,
                        duration_ms,
                        executed.is_some_and(|executed| executed.structured),
                    );
                    if let Some(usage) = &nested.usage {
                        record_usage(
                            tx,
                            conversation_id,
                            UsageBucket::Tools,
                            &call.call.name,
                            usage,
                        )
                        .await?;
                    }
                    let draft = tx
                        .doc(
                            &NESTED_CALL_DOC,
                            DocOwner::TaskFamily(*parent, key.as_str()),
                            None,
                        )
                        .await?;
                    let mut nested_state: NestedCallState =
                        crate::harness::types::read_state(&draft)?;
                    if nested_state.task_id != Some(task_id) {
                        return Err(SessionError::message(format!(
                            "Nested call {} is not in its caller's index",
                            call.call.id
                        )));
                    }
                    nested_state.result = Some(nested.clone());
                    crate::harness::types::write_state(&draft, &nested_state)?;
                    if let Some(FoundSlot::Nested(slot)) = find_slot(&mut state, task_id) {
                        slot.progress.status = ToolSlotStatus::Done;
                        clear_progress(&mut slot.progress);
                        slot.summary = Some(summary_of(
                            &nested,
                            &result.output.clone().unwrap_or_default(),
                        ));
                    }
                    serde_json::json!({ "kind": "nested" })
                }
                ToolTaskInput::Model { .. } => {
                    let entry = append_tool_result(
                        tx,
                        conversation_id,
                        &call.call,
                        &result,
                        now,
                        duration_ms,
                    )
                    .await?;
                    if let Some(FoundSlot::Model(slot)) = find_slot(&mut state, task_id) {
                        slot.progress.status = ToolSlotStatus::Done;
                        clear_progress(&mut slot.progress);
                        slot.entry = Some(entry.id);
                    }
                    let control = match (&result.control, &ending) {
                        (Some(control), Ending::Completed) => {
                            serde_json::to_value(control).unwrap_or(JsonValue::Null)
                        }
                        _ => JsonValue::Null,
                    };
                    if control.is_null() {
                        serde_json::json!({ "kind": "model", "entryId": entry.id })
                    } else {
                        serde_json::json!({
                            "kind": "model",
                            "entryId": entry.id,
                            "control": control,
                        })
                    }
                }
            };
            // A call that made no nested calls, in any attempt, has no slots
            // below it; skipping the scan keeps many leaves linear.
            if made_nested {
                remove_nested_slots(&mut state, task_id);
            }
            crate::harness::types::write_state(&live, &state)?;
            let outcome = match ending {
                Ending::Completed => TaskOutcome::Completed { result: settled },
                Ending::Aborted => TaskOutcome::Aborted {
                    reason: Some("aborted".to_string()),
                    result: Some(settled),
                },
                Ending::Failed(message) => TaskOutcome::Failed {
                    error: TaskOutcomeError {
                        message,
                        detail: None,
                    },
                    result: Some(settled),
                },
                Ending::FailedWithReason(message, reason) => TaskOutcome::Failed {
                    error: TaskOutcomeError {
                        message,
                        detail: Some(serde_json::json!({ "reason": reason })),
                    },
                    result: Some(settled),
                },
            };
            Ok(Some(NextTaskState::Terminal { outcome }))
        })
    });
    runtime.commit(change, context).await
}

/// A nested call's result, as stored and returned: strict JSON, without
/// `output`, which only the model reads, and without `control`.
fn nested_result(
    task_id: TaskId,
    result: &ToolExecutionResult,
    duration_ms: Option<u64>,
    structured: bool,
) -> crate::harness::types::NestedToolExecutionResult {
    crate::harness::types::NestedToolExecutionResult {
        task_id,
        structured_output: result.structured_output.clone(),
        structured: structured.then_some(true),
        is_error: result.is_error.unwrap_or(false),
        details: result.details.clone(),
        diagnostics: result.diagnostics.clone().unwrap_or_default(),
        usage: result.usage.clone(),
        duration_ms,
    }
}

/// Create nested call `key` of the call `parent_call_id` in one commit: its tool
/// task, owned by the calling task, its slot, and its `NestedCallDoc`. A key
/// already made returns that call's task when it names the same tool and
/// arguments.
#[allow(clippy::too_many_arguments)]
async fn start_nested_call(
    runtime: &dyn TaskRuntime,
    parent_call_id: &str,
    name: &str,
    args: &JsonObject,
    key: &str,
    progress: Option<bool>,
    namespace: Option<String>,
    abandon_on_restart: bool,
    context: &Context,
) -> SessionResult<TaskId> {
    let call = ToolCall {
        id: format!("{parent_call_id}/{key}"),
        name: name.to_string(),
        arguments: args.clone(),
        arguments_error: None,
        namespace: None,
        thought_signature: None,
    };
    let conversation_id = runtime.conversation_id();
    let parent_task = runtime.task_id();
    let key = key.to_string();
    let call_for_commit = call.clone();
    let parent_call_id = parent_call_id.to_string();
    let created: Arc<Mutex<Option<TaskId>>> = Arc::new(Mutex::new(None));
    let replayed: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let created_commit = Arc::clone(&created);
    let replayed_commit = Arc::clone(&replayed);
    let namespace_for_commit = namespace.clone();
    let change: TaskCommitFn = Arc::new(move |tx, _current| {
        let call = call_for_commit.clone();
        let key = key.clone();
        let parent_call_id = parent_call_id.clone();
        let namespace = namespace_for_commit.clone();
        let created = Arc::clone(&created_commit);
        let replayed = Arc::clone(&replayed_commit);
        Box::pin(async move {
            let draft = tx
                .doc(
                    &NESTED_CALL_DOC,
                    DocOwner::TaskFamily(parent_task, key.as_str()),
                    None,
                )
                .await?;
            let mut state: NestedCallState = crate::harness::types::read_state(&draft)?;
            if let Some(existing) = state.task_id {
                let input = if state.kind == Some(NestedCallKind::Task) {
                    None
                } else {
                    tx.task(existing).await?.and_then(|record| {
                        serde_json::from_value::<ToolTaskInput>(record.input).ok()
                    })
                };
                let same = match &input {
                    Some(ToolTaskInput::Nested { call: prior, .. }) => {
                        prior.name == call.name
                            && crate::harness::json_equal(
                                &JsonValue::Object(prior.arguments.clone()),
                                &JsonValue::Object(call.arguments.clone()),
                            )
                    }
                    _ => false,
                };
                if !same {
                    return Err(SessionError::message(format!(
                        "Nested call {} was already made with another tool or other arguments",
                        call.id
                    )));
                }
                if let Ok(mut flag) = replayed.lock() {
                    *flag = state.result.is_some();
                }
                if let Ok(mut slot) = created.lock() {
                    *slot = Some(existing);
                }
                return Ok(None);
            }
            let input = ToolTaskInput::Nested {
                parent: parent_task,
                parent_call_id: parent_call_id.clone(),
                key: key.clone(),
                call: call.clone(),
                progress,
                namespace: namespace.clone(),
            };
            let task = tx
                .create_task(TaskCreate {
                    kind: TOOL_TASK_NAME.to_string(),
                    version: 5,
                    input: serde_json::to_value(&input).unwrap_or(JsonValue::Null),
                    checkpoint: serde_json::json!({ "phase": "call" }),
                    ownership: TaskOwnership::Task(parent_task),
                    conversation_id: Some(conversation_id),
                    background: false,
                    abandon_on_restart,
                    trace: Default::default(),
                    links: Vec::new(),
                })
                .await?;
            state.kind = Some(NestedCallKind::Nested);
            state.task_id = Some(task);
            crate::harness::types::write_state(&draft, &state)?;
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut live_state: LiveState = crate::harness::types::read_state(&live)?;
            let mut nested = live_state.nested_tools.take().unwrap_or_default();
            nested.push(NestedToolSlot {
                progress: crate::harness::live::SlotProgress {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    status: ToolSlotStatus::Pending,
                    ..Default::default()
                },
                parent_call_id: parent_call_id.clone(),
                parent_task_id: parent_task,
                task_id: task,
                arguments: call.arguments.clone(),
                summary: None,
            });
            live_state.nested_tools = Some(nested);
            crate::harness::types::write_state(&live, &live_state)?;
            if let Ok(mut slot) = created.lock() {
                *slot = Some(task);
            }
            Ok(None)
        })
    });
    runtime.commit(change, context).await?;
    let replayed = replayed.lock().map(|flag| *flag).unwrap_or(false);
    if replayed {
        context.telemetry().add_event(
            "pi.durable.replay",
            serde_json::json!({ "tool.name": name })
                .as_object()
                .cloned()
                .unwrap_or_default(),
        );
    }
    let id = created.lock().ok().and_then(|slot| *slot);
    id.ok_or_else(|| SessionError::message("Nested call was not created"))
}

/// What the caller gets for a nested call without a stored result: one the
/// scheduler faulted or orphaned.
fn fallback_result(
    task_id: TaskId,
    name: &str,
    state: &TaskState,
) -> crate::harness::types::NestedToolExecutionResult {
    let outcome = match state {
        TaskState::Terminal { outcome } | TaskState::Completing { outcome } => outcome.clone(),
        _ => {
            return crate::harness::types::NestedToolExecutionResult {
                task_id,
                structured_output: None,
                structured: None,
                is_error: true,
                diagnostics: vec![tool_diagnostic(
                    "pending",
                    &format!("Tool {name} ended without a result"),
                )],
                details: None,
                usage: None,
                duration_ms: None,
            };
        }
    };
    let (code, message) = match outcome {
        TaskOutcome::Faulted { error } => {
            ("faulted", format!("Tool {name} failed: {}", error.message))
        }
        TaskOutcome::Orphaned { reason } => (
            "orphaned",
            format!("Tool {name} could not resume: {reason}"),
        ),
        _ => ("ended", format!("Tool {name} ended without a result")),
    };
    let error = harness_error(code, &message);
    crate::harness::types::NestedToolExecutionResult {
        task_id,
        structured_output: None,
        structured: None,
        is_error: true,
        details: None,
        diagnostics: error.diagnostics.unwrap_or_default(),
        usage: None,
        duration_ms: None,
    }
}

/// An error result from the slot's durable partial output, details, and
/// diagnostics.
/// The result of a call the Harness decided, from its slot's retained output,
/// and the truncation of that output (upstream `fromSlot`), kept apart so the
/// hooks' decision can drop it.
fn from_slot(
    slot: Option<&SlotSnapshot>,
    code: &str,
    message: &str,
) -> (ToolExecutionResult, Truncation) {
    let mut diagnostics = slot
        .and_then(|slot| slot.diagnostics.clone())
        .unwrap_or_default();
    let dropped_bytes = slot.and_then(|slot| slot.dropped_bytes).unwrap_or(0);
    let truncation = (dropped_bytes > 0).then(|| {
        truncated(
            &crate::harness::output::BoundedOutput {
                text: String::new(),
                dropped_bytes,
                dropped_lines: slot.and_then(|slot| slot.dropped_lines).unwrap_or(0),
            },
            None,
        )
    });
    diagnostics.push(tool_diagnostic(code, message));
    let output = slot
        .and_then(|slot| slot.output.clone())
        .filter(|output| !output.is_empty())
        .map(|output| {
            vec![ToolResultContent::Text(TextContent {
                text: output,
                text_signature: None,
            })]
        })
        .unwrap_or_default();
    let result = ToolExecutionResult {
        output: Some(output),
        is_error: Some(true),
        details: slot.and_then(|slot| slot.details.clone()),
        diagnostics: Some(diagnostics),
        ..Default::default()
    };
    (result, truncation)
}

/// Error text a nested call's summary keeps.
const MAX_SUMMARY_ERROR_CHARS: usize = 500;

/// How a nested call ended, for its slot: error text, from its diagnostics or
/// else its `output`, bounded.
fn summary_of(
    result: &crate::harness::types::NestedToolExecutionResult,
    output: &[ToolResultContent],
) -> NestedToolSummary {
    let error = if result.is_error {
        let text = error_text_of(result, output);
        text.chars().take(MAX_SUMMARY_ERROR_CHARS).collect()
    } else {
        String::new()
    };
    NestedToolSummary {
        is_error: result.is_error,
        duration_ms: result.duration_ms,
        usage: result.usage.clone(),
        error: if error.is_empty() { None } else { Some(error) },
    }
}

/// The error messages of a nested result, else the text items of its output,
/// joined with newlines.
fn error_text_of(
    result: &crate::harness::types::NestedToolExecutionResult,
    output: &[ToolResultContent],
) -> String {
    let errors: Vec<&str> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
        .map(|diagnostic| diagnostic.message.as_str())
        .collect();
    if errors.is_empty() {
        output
            .iter()
            .filter_map(|item| match item {
                ToolResultContent::Text(text) => Some(text.text.as_str()),
                ToolResultContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        errors.join("\n")
    }
}

/// Append a `pi.tool-result` entry. The content ends with the rendered
/// diagnostics, so the stored message is exactly what the model sees; `data`
/// keeps the structured list. A result's usage is added to `pi.usage` in the
/// same commit.
pub async fn append_tool_result(
    tx: &mut Transaction,
    conversation_id: ConversationId,
    call: &ToolCall,
    result: &ToolExecutionResult,
    timestamp: i64,
    duration_ms: Option<u64>,
) -> SessionResult<crate::types::EntryRecord> {
    let diagnostics = result.diagnostics.clone().unwrap_or_default();
    let mut content = result.output.clone().unwrap_or_default();
    if !diagnostics.is_empty() {
        content.push(ToolResultContent::Text(TextContent {
            text: render_diagnostics(&diagnostics),
            text_signature: None,
        }));
    }
    let message = ToolResultMessage {
        role: ToolResultRole::ToolResult,
        tool_call_id: call.id.clone(),
        tool_name: call.name.clone(),
        content,
        details: result.details.clone(),
        usage: result.usage.clone(),
        nested_calls: None,
        is_error: result.is_error.unwrap_or(false),
        timestamp,
        duration_ms,
    };
    if let Some(usage) = &result.usage {
        record_usage(tx, conversation_id, UsageBucket::Tools, &call.name, usage).await?;
    }
    let data = serde_json::json!({ "diagnostics": diagnostics });
    let mut draft = EntryDraft::new(TOOL_RESULT_ENTRY);
    draft.model = Some(vec![Message::ToolResult(message)]);
    draft.data = Some(data);
    tx.append_entry(conversation_id, draft).await
}

fn render_diagnostics(diagnostics: &[ToolDiagnostic]) -> String {
    let body = diagnostics
        .iter()
        .map(|diagnostic| {
            let severity = match diagnostic.severity {
                DiagnosticSeverity::Info => "info",
                DiagnosticSeverity::Warn => "warn",
                DiagnosticSeverity::Error => "error",
            };
            format!("[{severity}] {}", diagnostic.message)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("<harness>\n{body}\n</harness>")
}

/// The Harness's truncation diagnostic; `retain` is unknown when rebuilt from a
/// slot after recovery.
fn truncated(
    dropped: &crate::harness::output::BoundedOutput,
    retain: Option<OutputRetain>,
) -> ToolDiagnostic {
    let kept = match retain {
        Some(OutputRetain::Head) => " to its beginning",
        Some(OutputRetain::Tail) => " to its end",
        None => "",
    };
    ToolDiagnostic {
        severity: DiagnosticSeverity::Warn,
        code: Some("truncated".to_string()),
        message: format!(
            "Output truncated{kept}: {} lines, {} bytes dropped",
            dropped.dropped_lines, dropped.dropped_bytes
        ),
    }
}

/// Bound the text of result content. When the joined text exceeds the limits,
/// the text items are replaced by one bounded item at the position of the first
/// (head) or last (tail) text item; other content is kept.
fn bound_content(
    content: Vec<ToolResultContent>,
    limits: OutputLimitsSpec,
) -> (Vec<ToolResultContent>, u64, u64) {
    let joined: String = content
        .iter()
        .filter_map(|item| match item {
            ToolResultContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    let bounded = crate::harness::output::bound_output(
        &joined,
        crate::harness::output::OutputLimits {
            max_bytes: limits.max_bytes,
            max_lines: limits.max_lines,
            retain: limits.retain,
        },
    );
    if bounded.dropped_bytes == 0 {
        return (content, 0, 0);
    }
    let keep_index = match limits.retain {
        OutputRetain::Head => content
            .iter()
            .position(|item| matches!(item, ToolResultContent::Text(_))),
        OutputRetain::Tail => content
            .iter()
            .rposition(|item| matches!(item, ToolResultContent::Text(_))),
    };
    let mut result = Vec::with_capacity(content.len());
    for (index, item) in content.into_iter().enumerate() {
        match item {
            ToolResultContent::Text(text) if Some(index) == keep_index => {
                result.push(ToolResultContent::Text(TextContent {
                    text: bounded.text.clone(),
                    text_signature: text.text_signature,
                }));
            }
            ToolResultContent::Text(_) => {}
            other => result.push(other),
        }
    }
    (result, bounded.dropped_bytes, bounded.dropped_lines)
}

/// Append a failed tool result entry for a tool the model was not offered.
/// What a slot's retained output lost before (upstream `truncation`): added
/// to the diagnostics only while `afterTool` kept that output.
type Truncation = Option<ToolDiagnostic>;

async fn prepare_harness_result(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    call: &ToolHookCall,
    tool: Option<&ToolRegistration>,
    result: ToolExecutionResult,
    truncation: Truncation,
    context: &Context,
) -> SessionResult<ToolExecutionResult> {
    let limits = resolve_output_limits(tool.and_then(|tool| tool.output_limits));
    let kept_output = bound_content(result.output.clone().unwrap_or_default(), limits).0;
    let reported = Arc::new(Mutex::new(Reported {
        output: crate::harness::output::OutputBuffer::new(crate::harness::output::OutputLimits {
            max_bytes: limits.max_bytes,
            max_lines: limits.max_lines,
            retain: limits.retain,
        }),
        limits,
        diagnostics: Vec::new(),
        details: None,
    }));
    let mut result = final_result(runtime, input, call, tool, result, &reported, context).await?;
    // The retained output's truncation applies only while afterTool kept that
    // output (upstream `afterHarnessResult`).
    if let Some(truncation) = truncation
        && result.output.as_deref() == Some(kept_output.as_slice())
    {
        result
            .diagnostics
            .get_or_insert_with(Vec::new)
            .push(truncation);
    }
    // A hook's `structuredOutput` is dropped; a nested call's success without a
    // schema gets its bounded output; `control` applies when the task
    // completes.
    result.structured_output = if input.is_nested()
        && result.is_error != Some(true)
        && tool.is_none_or(|tool| tool.structured_output_schema.is_none())
    {
        Some(output_value(result.output.as_deref().unwrap_or_default()))
    } else {
        None
    };
    Ok(result)
}

pub fn harness_error(code: &str, message: &str) -> ToolExecutionResult {
    ToolExecutionResult {
        output: Some(Vec::new()),
        is_error: Some(true),
        diagnostics: Some(vec![tool_diagnostic(code, message)]),
        ..Default::default()
    }
}

fn tool_diagnostic(code: &str, message: &str) -> ToolDiagnostic {
    ToolDiagnostic {
        severity: DiagnosticSeverity::Error,
        message: message.to_string(),
        code: Some(code.to_string()),
    }
}

/// The called tool: the call as hooks see it, including a nested call's parent.
async fn read_call(
    runtime: &dyn TaskRuntime,
    input: &ToolTaskInput,
    context: &Context,
) -> SessionResult<ToolHookCall> {
    let call: ToolHookCall = match input {
        ToolTaskInput::Nested {
            parent,
            parent_call_id,
            call,
            ..
        } => Ok::<ToolHookCall, SessionError>(ToolHookCall {
            call: call.clone(),
            parent: Some(crate::harness::types::NestedCallParent {
                task_id: *parent,
                call_id: parent_call_id.clone(),
            }),
        }),
        ToolTaskInput::Model {
            assistant, call_id, ..
        } => {
            let entry = runtime.entry(*assistant, context).await?.ok_or_else(|| {
                SessionError::message(format!("Entry {assistant} has no tool call {call_id}"))
            })?;
            let call = entry
                .model
                .and_then(|messages| {
                    messages.into_iter().find_map(|message| match message {
                        Message::Assistant(assistant) => Some(assistant),
                        _ => None,
                    })
                })
                .and_then(|assistant| {
                    assistant
                        .content
                        .into_iter()
                        .find_map(|content| match content {
                            AssistantContent::ToolCall(call) if &call.id == call_id => Some(call),
                            _ => None,
                        })
                });
            let call = call.ok_or_else(|| {
                SessionError::message(format!("Entry {assistant} has no tool call {call_id}"))
            })?;
            Ok::<ToolHookCall, SessionError>(ToolHookCall::model(call))
        }
    }?;
    context.telemetry().set_attributes(
        serde_json::json!({
            "tool.name": call.call.name,
            "tool.call_id": call.call.id,
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    );
    Ok(call)
}

async fn read_slot(
    runtime: &dyn TaskRuntime,
    context: &Context,
) -> SessionResult<Option<SlotSnapshot>> {
    let live = runtime
        .snapshot(
            &LIVE_DOC,
            DocOwner::Conversation(runtime.conversation_id()),
            context,
        )
        .await?;
    let task_id = runtime.task_id();
    let state =
        live.and_then(|value| serde_json::from_value::<LiveState>(JsonValue::Object(value)).ok());
    let Some(state) = state else {
        return Ok(None);
    };
    if let Some(slot) = state
        .tools
        .as_ref()
        .and_then(|tools| tools.iter().find(|slot| slot.task_id == Some(task_id)))
    {
        return Ok(Some(SlotSnapshot::from(&slot.progress)));
    }
    Ok(state
        .nested_tools
        .as_ref()
        .and_then(|nested| nested.iter().find(|slot| slot.task_id == task_id))
        .map(|slot| SlotSnapshot::from(&slot.progress)))
}

async fn clear_slot(
    runtime: &dyn TaskRuntime,
    woken: bool,
    args: &JsonObject,
    context: &Context,
) -> SessionResult<()> {
    let conversation_id = runtime.conversation_id();
    let task_id = runtime.task_id();
    let args = args.clone();
    let change: TaskCommitFn = Arc::new(move |tx, _current| {
        let args = args.clone();
        Box::pin(async move {
            let live = tx
                .doc(&LIVE_DOC, DocOwner::Conversation(conversation_id), None)
                .await?;
            let mut state: LiveState = crate::harness::types::read_state(&live)?;
            if let Some(mut slot) = find_slot(&mut state, task_id) {
                // A woken run keeps the details and diagnostics earlier runs
                // left, as a park does.
                if woken {
                    clear_output(slot.progress());
                } else {
                    clear_progress(slot.progress());
                }
                slot.progress().status = ToolSlotStatus::Running;
                if let FoundSlot::Nested(nested) = slot {
                    nested.arguments = args.clone();
                }
            }
            crate::harness::types::write_state(&live, &state)?;
            Ok(None)
        })
    });
    runtime.commit(change, context).await
}

/// Arguments, or why they are invalid.
fn prepare(tool: &ToolRegistration, args: JsonObject) -> Result<JsonObject, String> {
    let Some(prepare) = &tool.prepare_arguments else {
        return Ok(args);
    };
    let repaired = prepare(&JsonValue::Object(args))?;
    match repaired {
        JsonValue::Object(object) => Ok(object),
        _ => Err("prepareArguments must return an object".to_string()),
    }
}

/// Arguments validated and coerced against the implementation's schema.
fn validate(
    tool: &ToolRegistration,
    call: &ToolCall,
    args: JsonObject,
) -> Result<JsonObject, String> {
    let mut candidate = call.clone();
    candidate.arguments = args;
    match validate_tool_arguments(&tool.tool, &candidate)? {
        JsonValue::Object(object) => Ok(object),
        _ => Err("Validated arguments must be an object".to_string()),
    }
}

fn invalid(message: &str) -> ToolExecutionResult {
    harness_error("invalid_arguments", message)
}

/// Explicit nested call keys are path segments of the call ID, so IDs of
/// different nested calls never collide, and are never plain positive integers,
/// which default keys use.
fn check_key(key: &str) -> Result<(), String> {
    let positive_integer = !key.is_empty()
        && !key.starts_with('0')
        && key.chars().all(|character| character.is_ascii_digit());
    if key.is_empty() || key.contains('/') || key == "__proto__" || positive_integer {
        return Err(format!(
            "Nested call key {key:?} must be non-empty, without \"/\", not \"__proto__\", and not a positive integer"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tool execution API
// ---------------------------------------------------------------------------

/// [`ToolExecutionApi`] backed by the tool task's invocation.
struct ToolApi {
    runtime: Arc<dyn TaskRuntime>,
    call_id: String,
    /// What this run started from after a park.
    resumed: Resumed,
    /// The parks the wrapped base returned in this run (`BASE_PARKS`).
    base_parks: ParkCarrier,
    /// Built for this call, so a rerun after recovery gets the conversation's
    /// environment at that time.
    env: Arc<Mutex<Option<Arc<dyn crate::env::types::ExecutionEnv>>>>,
    reported: Arc<Mutex<Reported>>,
    progress: crate::harness::output::Progress,
    admissions: Arc<AdmissionTracker>,
    sequence: Arc<AtomicUsize>,
    resumes: bool,
    /// `MADE_NESTED_CALLS` is committed once per attempt.
    made_nested: AtomicBool,
    /// Set for a `cancel` cleanup: `execute_tool`/`start_tool`/`create_task`
    /// refuse, as upstream replaces them with `refused`.
    cleaning: AtomicBool,
}

impl ToolApi {
    fn assert_live(&self) -> Result<(), String> {
        if self.admissions.is_ended() {
            Err(format!("Tool call {} has settled", self.call_id))
        } else {
            Ok(())
        }
    }

    /// A cleanup starts no nested call or task.
    fn refuse_if_cleaning(&self) -> Result<(), SessionError> {
        if self.cleaning.load(Ordering::SeqCst) {
            return Err(SessionError::message(format!(
                "Tool call {} cannot start nested calls or tasks in cancel",
                self.call_id
            )));
        }
        Ok(())
    }

    /// The next position, for a nested call made without a key; after a wake
    /// a position may mean another call, so a key is required.
    fn default_key(&self) -> Result<String, SessionError> {
        if self.resumed.wake.is_some() {
            return Err(SessionError::message(format!(
                "Tool call {} needs explicit keys after a wake",
                self.call_id
            )));
        }
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(sequence.to_string())
    }
}

#[async_trait]
impl ToolExecutionApi for ToolApi {
    fn task_id(&self) -> TaskId {
        self.runtime.task_id()
    }

    fn conversation_id(&self) -> ConversationId {
        self.runtime.conversation_id()
    }

    fn call_id(&self) -> &str {
        &self.call_id
    }

    fn wake(&self) -> Option<&WakeReason> {
        self.resumed.wake.as_ref()
    }

    fn checkpoint(&self) -> Option<&JsonValue> {
        self.resumed.checkpoint.as_ref()
    }

    fn base_parks(&self) -> Option<Arc<Mutex<Vec<ToolPark>>>> {
        Some(Arc::clone(&self.base_parks))
    }

    fn registry(&self) -> Arc<dyn RegistrySnapshot> {
        self.runtime.registry()
    }

    async fn agent(&self, context: &Context) -> Result<Agent, SessionError> {
        self.runtime.agent(context).await
    }

    fn models(&self) -> Models {
        self.runtime.models()
    }

    fn env(&self) -> Option<Arc<dyn crate::env::types::ExecutionEnv>> {
        self.env.lock().ok().and_then(|env| env.clone())
    }

    async fn read_signal(
        &self,
        token: &SignalToken,
        key: &str,
        context: &Context,
    ) -> Result<Option<SignalState>, SessionError> {
        self.assert_live().map_err(SessionError::message)?;
        self.runtime.read_signal(token, key, context).await
    }

    fn now(&self) -> Result<f64, SessionError> {
        self.runtime.now()
    }

    fn output(
        &self,
        chunk: &[u8],
        skipped: Option<crate::harness::types::OutputSkip>,
    ) -> Result<(), String> {
        self.assert_live()?;
        let accepted = {
            let mut reported = self.reported.lock().map_err(|_| "tool state".to_string())?;
            reported
                .output
                .push(crate::harness::output::OutputChunk::Bytes(chunk), skipped)
                .map_err(|error| error.to_string())?
        };
        if accepted {
            self.progress().mark();
        }
        Ok(())
    }

    fn output_window(&self) -> Option<crate::harness::types::OutputWindow> {
        let reported = self.reported.lock().ok()?;
        if reported.limits.retain != OutputRetain::Tail {
            return None;
        }
        Some(crate::harness::types::OutputWindow {
            max_bytes: reported.limits.max_bytes,
            max_lines: reported.limits.max_lines,
            min_interval_ms: self.runtime.settings().progress.output_interval_ms,
            bytes_per_second: crate::harness::output::PROGRESS_BYTES_PER_SECOND,
        })
    }

    fn retained_output(&self) -> Result<crate::harness::types::RetainedOutput, String> {
        self.assert_live()?;
        let mut reported = self.reported.lock().map_err(|_| "tool state".to_string())?;
        let retained = reported.output.snapshot();
        Ok(crate::harness::types::RetainedOutput {
            text: retained.text,
            truncated: retained.dropped_bytes > 0,
        })
    }

    fn diagnostic(&self, diagnostic: ToolDiagnostic) {
        if self.assert_live().is_err() {
            return;
        }
        if let Ok(mut reported) = self.reported.lock() {
            reported.diagnostics.push(diagnostic);
        }
        self.progress().mark();
    }

    async fn details(&self, value: JsonValue, context: &Context) -> Result<(), SessionError> {
        self.assert_live().map_err(SessionError::message)?;
        if context
            .abort_signal()
            .map(|signal| signal.is_cancelled())
            .unwrap_or(false)
        {
            return Err(SessionError::Aborted);
        }
        if let Ok(mut reported) = self.reported.lock() {
            reported.details = Some(value);
        }
        let receiver = self.progress().mark_and_wait();
        // Cancelling the wait leaves the update in place; the commit's own
        // outcome stays observed.
        match crate::chord::context::await_with_context(
            async { receiver.await.map_err(|_| SessionError::Aborted) },
            context,
        )
        .await
        {
            Ok(result) => result?.map_err(SessionError::message),
            Err(_) => Err(SessionError::Aborted),
        }
    }

    async fn commit(
        &self,
        change: ToolCommitFn,
        context: &Context,
    ) -> Result<JsonValue, SessionError> {
        let holder: Arc<Mutex<Option<JsonValue>>> = Arc::new(Mutex::new(None));
        let target = Arc::clone(&holder);
        let wrapper: TaskCommitFn = Arc::new(move |tx, _current| {
            let change = Arc::clone(&change);
            let target = Arc::clone(&target);
            Box::pin(async move {
                let value = change(tx).await?;
                if let Ok(mut slot) = target.lock() {
                    *slot = Some(value);
                }
                Ok(None)
            })
        });
        self.runtime.commit(wrapper, context).await?;
        match holder.lock() {
            Ok(mut slot) => Ok(slot.take().unwrap_or(JsonValue::Null)),
            Err(_) => Err(SessionError::message("Tool commit result unavailable")),
        }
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

    async fn create_task(
        &self,
        definition: crate::harness::types::AnyTask,
        input: JsonValue,
        ownership: TaskOwnership,
        background: bool,
        abandon_on_restart: Option<bool>,
        key: Option<String>,
        context: &Context,
    ) -> Result<TaskId, SessionError> {
        self.assert_live().map_err(SessionError::message)?;
        self.refuse_if_cleaning()?;
        if let Some(key) = &key {
            check_key(key).map_err(SessionError::message)?;
        } else if self.resumed.wake.is_some() {
            return Err(SessionError::message(format!(
                "Tool call {} needs explicit keys after a wake",
                self.call_id
            )));
        }
        let child_abandon = abandon_on_restart
            .unwrap_or(matches!(ownership, TaskOwnership::Task(_)) && !self.resumes);
        let conversation_id = self.runtime.conversation_id();
        let kind = definition.name().to_string();
        let version = definition.version();
        let checkpoint = definition.initial();
        let task_id = self.runtime.task_id();
        let call_id = self.call_id.clone();
        let change: ToolCommitFn = Arc::new(move |tx| {
            let kind = kind.clone();
            let input = input.clone();
            let checkpoint = checkpoint.clone();
            let key = key.clone();
            let call_id = call_id.clone();
            Box::pin(async move {
                let create = || TaskCreate {
                    kind: kind.clone(),
                    version,
                    input: input.clone(),
                    checkpoint: checkpoint.clone(),
                    ownership,
                    conversation_id: Some(conversation_id),
                    background,
                    abandon_on_restart: child_abandon,
                    trace: Default::default(),
                    links: Vec::new(),
                };
                let Some(key) = key else {
                    let task = tx.create_task(create()).await?;
                    return Ok(JsonValue::from(task.get()));
                };
                // Opened, or created empty for a key not used yet.
                let draft = tx
                    .doc(
                        &NESTED_CALL_DOC,
                        DocOwner::TaskFamily(task_id, key.as_str()),
                        None,
                    )
                    .await?;
                let mut member: NestedCallState = crate::harness::types::read_state(&draft)?;
                if let Some(existing) = member.task_id {
                    let record = if member.kind == Some(NestedCallKind::Task) {
                        tx.task(existing).await?
                    } else {
                        None
                    };
                    let same = record.as_ref().is_some_and(|record| {
                        record.kind == kind && crate::harness::json_equal(&record.input, &input)
                    });
                    if !same {
                        return Err(SessionError::message(format!(
                            "Key {key} of tool call {call_id} was already used for another call or task"
                        )));
                    }
                    return Ok(JsonValue::from(existing.get()));
                }
                let task = tx.create_task(create()).await?;
                member.kind = Some(NestedCallKind::Task);
                member.task_id = Some(task);
                crate::harness::types::write_state(&draft, &member)?;
                Ok(JsonValue::from(task.get()))
            })
        });
        let created = self.commit(change, context).await?;
        created
            .as_u64()
            .map(TaskId::from_number)
            .ok_or_else(|| SessionError::message("Created task ID is unavailable"))
    }

    async fn get_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<Option<TaskRecord>, SessionError> {
        self.runtime.get_task(id, context).await
    }

    async fn wait_for_task(
        &self,
        id: TaskId,
        context: &Context,
    ) -> Result<SettledTask<JsonValue>, SessionError> {
        self.runtime.wait_for_task(id, context).await
    }

    async fn conversation(
        &self,
        id: ConversationId,
        context: &Context,
    ) -> Result<Option<Arc<dyn ConversationHandle>>, SessionError> {
        self.runtime.conversation(id, context).await
    }

    async fn execute_tool(
        &self,
        name: &str,
        args: JsonObject,
        context: &Context,
        options: crate::harness::types::NestedCallOptions,
    ) -> Result<crate::harness::types::NestedToolExecutionResult, SessionError> {
        let nested = self.start_tool(name, args, context, options).await?;
        nested.result(context).await
    }

    async fn start_tool(
        &self,
        name: &str,
        args: JsonObject,
        context: &Context,
        options: crate::harness::types::NestedCallOptions,
    ) -> Result<NestedToolCall, SessionError> {
        self.assert_live().map_err(SessionError::message)?;
        self.refuse_if_cleaning()?;
        let key = match &options.key {
            Some(key) => {
                check_key(key).map_err(SessionError::message)?;
                key.clone()
            }
            None => self.default_key()?,
        };
        context.telemetry().add_link(serde_json::json!({
            "task.id": self.runtime.task_id().get(),
            "tool.call_id": self.call_id,
        }));
        // The memo first, once per attempt, before any admission: settlement
        // scans the slots only when this is durable.
        if !self.made_nested.load(Ordering::SeqCst) {
            self.runtime
                .memo_set(MADE_NESTED_CALLS, JsonValue::Bool(true), context)
                .await?;
            self.made_nested.store(true, Ordering::SeqCst);
        }
        // Registered after the memo, so cleanup waits for the admission.
        let admission = self.admissions.begin().map_err(SessionError::message)?;
        let started = start_nested_call(
            self.runtime.as_ref(),
            &self.call_id,
            name,
            &args,
            &key,
            options.progress,
            options.namespace.clone(),
            !self.resumes,
            context,
        )
        .await;
        drop(admission);
        let id = started?;
        let runtime = Arc::clone(&self.runtime);
        let task_id = self.runtime.task_id();
        let name = name.to_string();
        Ok(NestedToolCall {
            task_id: id,
            result: Arc::new(move |context: &Context| {
                let runtime = Arc::clone(&runtime);
                let key = key.clone();
                let name = name.clone();
                let context = context.clone();
                Box::pin(async move {
                    let settled = runtime.wait_for_task(id, &context).await?;
                    let stored = runtime
                        .snapshot(
                            &NESTED_CALL_DOC,
                            DocOwner::TaskFamily(task_id, key.as_str()),
                            &context,
                        )
                        .await?
                        .and_then(|value| value.get("result").cloned())
                        .and_then(|value| {
                            serde_json::from_value::<
                                crate::harness::types::NestedToolExecutionResult,
                            >(value)
                            .ok()
                        });
                    // A copy the tool may change; a nested call the scheduler
                    // faulted or orphaned stored none.
                    Ok(stored.unwrap_or_else(|| fallback_result(id, &name, &settled.record.state)))
                })
            }),
        })
    }
}

impl ToolApi {
    /// The progress pump shared with the run loop.
    fn progress(&self) -> &crate::harness::output::Progress {
        &self.progress
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_abort_says_whether_the_tool_may_have_run() {
        assert_eq!(
            abort_text(
                Some("restart"),
                Some(&ToolCheckpoint::Execute {
                    arguments: JsonObject::new(),
                    replay: "unsafe".to_string(),
                    wake: None,
                    checkpoint: None,
                    tool: None,
                }),
                "bash",
                false
            ),
            (
                "interrupted",
                "Tool bash was interrupted by a restart and may have partially run".to_string()
            )
        );
        assert_eq!(
            abort_text(Some("restart"), Some(&ToolCheckpoint::Call), "bash", false),
            (
                "abandoned",
                "Tool bash was not started: its caller ended with a restart".to_string()
            )
        );
        assert_eq!(
            abort_text(
                Some("restart"),
                Some(&ToolCheckpoint::Parked {
                    arguments: JsonObject::new(),
                    replay: "unsafe".to_string(),
                    checkpoint: None,
                    tool: None,
                }),
                "bash",
                false
            ),
            (
                "abandoned",
                "Tool bash was parked: its caller ended with a restart".to_string()
            )
        );
        assert_eq!(
            abort_text(
                None,
                Some(&ToolCheckpoint::Execute {
                    arguments: JsonObject::new(),
                    replay: "unsafe".to_string(),
                    wake: None,
                    checkpoint: None,
                    tool: None,
                }),
                "bash",
                false
            ),
            ("aborted", "Tool bash was aborted".to_string())
        );
        // An unoffered call could not run in any case, and its result says so.
        assert_eq!(
            abort_text(
                Some("restart"),
                Some(&ToolCheckpoint::Execute {
                    arguments: JsonObject::new(),
                    replay: "unsafe".to_string(),
                    wake: None,
                    checkpoint: None,
                    tool: None,
                }),
                "bash",
                true
            ),
            ("tool_unavailable", "Tool bash is not available".to_string())
        );
    }

    #[test]
    fn harness_error_has_one_diagnostic_and_error_flag() {
        let result = harness_error("tool_unavailable", "nope");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.output.as_ref().map(Vec::len), Some(0));
        assert_eq!(result.diagnostics.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            result.diagnostics.as_ref().and_then(|d| d[0].code.clone()),
            Some("tool_unavailable".to_string())
        );
    }

    #[test]
    fn render_diagnostics_wraps_in_harness() {
        let rendered = render_diagnostics(&[tool_diagnostic("blocked", "no")]);
        assert!(rendered.starts_with("<harness>\n"));
        assert!(rendered.contains("[error] no"));
    }

    #[test]
    fn nested_keys_reject_path_segments_and_default_keys() {
        assert!(check_key("my-key").is_ok());
        assert!(check_key("").is_err());
        assert!(check_key("a/b").is_err());
        assert!(check_key("1").is_err());
        assert!(check_key("0").is_ok());
        assert!(check_key("__proto__").is_err());
    }
}
