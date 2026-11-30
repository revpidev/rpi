//! Tools that park (spec suspendable §4; port of
//! `packages/durable/test/harness-tool-parks.test.ts` @ fb0fe823): a sleep on
//! signals or time, a wait on owned tasks, the parked slot, the run after the
//! wake, invalid parks, cleanup through `cancel`, recovery, and wrappers.

mod generation_support;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rpi_ai::types::{Message, Tool as AiTool};
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::{JsonObject, JsonValue};
use rpi_durable::harness::{
    BoxFuture, Extension, Harness, HarnessImpl, HarnessSettings, LIVE_DOC, NestedCallOptions,
    RestartLimit, ToolExecuteError, ToolExecutionApi, ToolPark, ToolRegistration, ToolReplay,
    ToolReturned, wrap_tool,
};
use rpi_durable::ids::{Task, TaskId, id_from_number};
use rpi_durable::session::DocOwner;
use rpi_durable::storage::MemoryStorage;
use rpi_durable::types::{EntryRecord, Storage, TaskOutcome, TaskState};
use rpi_durable::{SignalDefinition, WakeReason, define_signal};

use generation_support::{
    Opened, Script, context, entries, open_with_storage, open_with_storage_and_env,
    open_with_timing, root_ready, submit_input, test_models, text_message, tool_use_message,
};

static DONE_SIGNAL: std::sync::LazyLock<rpi_durable::signals::SignalToken> =
    std::sync::LazyLock::new(|| {
        define_signal(SignalDefinition::new(
            "test.done",
            1,
            serde_json::json!({
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } }
            }),
        ))
        .expect("valid definition")
    });

fn done_key(key: &str) -> rpi_durable::signals::SignalKey {
    DONE_SIGNAL.key(key).expect("key")
}

fn done(text: &str) -> JsonValue {
    serde_json::json!({ "text": text })
}

type ExecuteFn = Arc<
    dyn for<'a> Fn(
            JsonObject,
            &'a dyn ToolExecutionApi,
            &'a Context,
        ) -> BoxFuture<'a, Result<ToolReturned, ToolExecuteError>>
        + Send
        + Sync,
>;
type CancelFn = Arc<
    dyn for<'a> Fn(
            JsonObject,
            &'a dyn ToolExecutionApi,
            &'a Context,
        ) -> BoxFuture<'a, Result<(), ToolExecuteError>>
        + Send
        + Sync,
>;

/// Wrap a closure as an [`ExecuteFn`] (the explicit higher-ranked bound lets
/// the closure return a future borrowing its api and context).
fn execute_fn<F>(f: F) -> ExecuteFn
where
    F: for<'a> Fn(
            JsonObject,
            &'a dyn ToolExecutionApi,
            &'a Context,
        ) -> BoxFuture<'a, Result<ToolReturned, ToolExecuteError>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(f)
}

/// Wrap a closure as a [`CancelFn`].
fn cancel_fn<F>(f: F) -> CancelFn
where
    F: for<'a> Fn(
            JsonObject,
            &'a dyn ToolExecutionApi,
            &'a Context,
        ) -> BoxFuture<'a, Result<(), ToolExecuteError>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(f)
}

/// A tool whose `execute` and `cancel` are closures.
struct ClosureTool {
    execute: ExecuteFn,
    cancel: Option<CancelFn>,
}

#[async_trait::async_trait]
impl rpi_durable::harness::ToolExecute for ClosureTool {
    async fn execute(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<ToolReturned, ToolExecuteError> {
        (self.execute)(args, api, context).await
    }

    async fn cancel(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<(), ToolExecuteError> {
        match &self.cancel {
            Some(cancel) => cancel(args, api, context).await,
            None => Ok(()),
        }
    }
}

/// Build a tool named `name` with the given body, replay policy and cancel.
fn tool(
    name: &str,
    execute: ExecuteFn,
    replay: ToolReplay,
    cancel: Option<CancelFn>,
) -> ToolRegistration {
    ToolRegistration {
        tool: AiTool {
            name: name.to_string(),
            description: name.to_string(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            constrained_sampling: None,
        },
        replay,
        execution_mode: None,
        prepare_arguments: None,
        output_limits: None,
        structured_output_schema: None,
        callers: None,
        deferred: false,
        execute: Arc::new(ClosureTool { execute, cancel }),
    }
}

fn extension(name: &str, tools: Vec<ToolRegistration>) -> Extension {
    Extension {
        name: name.to_string(),
        tools,
        ..Extension::default()
    }
}

fn text_output(text: &str) -> ToolReturned {
    ToolReturned::Result(rpi_durable::harness::ToolExecutionResult {
        output: Some(vec![rpi_ai::types::ToolResultContent::Text(
            rpi_ai::types::TextContent {
                text: text.to_string(),
                text_signature: None,
            },
        )]),
        ..Default::default()
    })
}

fn empty_result() -> ToolReturned {
    ToolReturned::Result(rpi_durable::harness::ToolExecutionResult::default())
}

/// What one run of a parking tool saw.
#[derive(Debug, Clone, PartialEq)]
struct Run {
    wake: Option<WakeReason>,
    checkpoint: Option<JsonValue>,
}

/// A tool that reports, then parks on `DONE_SIGNAL` until `done` holds a value,
/// and answers with it.
fn signal_tool(runs: Arc<Mutex<Vec<Run>>>, cancel: Option<CancelFn>) -> ToolRegistration {
    tool(
        "ci",
        execute_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    let state = api.read_signal(&DONE_SIGNAL, "done", ctx).await?;
                    if let Some(rpi_durable::signals::SignalState::Value { value }) = state {
                        let text = value
                            .get("text")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default()
                            .to_string();
                        return Ok(text_output(&text));
                    }
                    api.output(b"started\n", None).expect("output");
                    api.diagnostic(rpi_durable::harness::ToolDiagnostic {
                        severity: rpi_durable::harness::DiagnosticSeverity::Info,
                        message: format!("run {}", runs.lock().unwrap().len()),
                        code: None,
                    });
                    let build = runs.lock().unwrap().len() as u64;
                    api.details(serde_json::json!({ "build": build }), ctx)
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                    Ok(ToolReturned::Park(ToolPark::Sleep {
                        checkpoint: Some(serde_json::json!({ "build": build })),
                        until: None,
                        signals: Some(vec![done_key("done")]),
                    }))
                })
            },
        ),
        ToolReplay::Unsafe,
        cancel,
    )
}

/// Poll `condition` until it holds, for at most about 5 s.
async fn wait_for<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..1_000 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition did not hold in time");
}

async fn open(extensions: Vec<Extension>, models: rpi_ai::models::Models) -> Opened {
    let opened = open_with_storage(Arc::new(MemoryStorage::new()), extensions, None, models).await;
    opened.harness.resume().expect("resume");
    opened
}

async fn open_with_settings(
    extensions: Vec<Extension>,
    settings: HarnessSettings,
    models: rpi_ai::models::Models,
) -> Opened {
    let opened = open_with_storage(
        Arc::new(MemoryStorage::new()),
        extensions,
        Some(settings),
        models,
    )
    .await;
    opened.harness.resume().expect("resume");
    opened
}

/// The first tool slot of the root conversation.
async fn slot_of(
    harness: &Arc<HarnessImpl>,
    root: &rpi_durable::ids::ConversationId,
) -> Option<rpi_durable::harness::ToolSlot> {
    live_state(harness, root)
        .await
        .tools
        .and_then(|slots| slots.into_iter().next())
}

async fn live_state(
    harness: &Arc<HarnessImpl>,
    root: &rpi_durable::ids::ConversationId,
) -> rpi_durable::harness::LiveState {
    let live = harness
        .session()
        .snapshot(&LIVE_DOC, DocOwner::Conversation(*root), &context())
        .await
        .expect("snapshot");
    serde_json::from_value(JsonValue::Object(live.unwrap_or_default())).expect("live")
}

/// The tool task of the first slot, once it is `status`.
async fn parked_task(
    harness: &Arc<HarnessImpl>,
    root: &rpi_durable::ids::ConversationId,
    status: rpi_durable::harness::ToolSlotStatus,
) -> TaskId {
    let id: Arc<Mutex<Option<TaskId>>> = Arc::new(Mutex::new(None));
    wait_for(|| {
        let id = Arc::clone(&id);
        async move {
            let Some(slot) = slot_of(harness, root).await else {
                return false;
            };
            let Some(task_id) = slot.task_id else {
                return false;
            };
            if slot.progress.status != status {
                return false;
            }
            let record = harness
                .get_task(task_id, &context())
                .await
                .expect("task")
                .expect("present");
            let parked = record.status().as_str() == status.as_str();
            *id.lock().unwrap() = Some(task_id);
            parked
        }
    })
    .await;
    id.lock().unwrap().expect("parked task")
}

/// The tool result messages of every `pi.tool-result` entry.
fn results(entries: &[EntryRecord]) -> Vec<rpi_ai::types::ToolResultMessage> {
    let mut found = Vec::new();
    for entry in entries {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            if let Message::ToolResult(result) = message {
                found.push(result.clone());
            }
        }
    }
    found
}

fn text(message: &rpi_ai::types::ToolResultMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|item| match item {
            rpi_ai::types::ToolResultContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn status_str(status: rpi_durable::harness::ToolSlotStatus) -> &'static str {
    match status {
        rpi_durable::harness::ToolSlotStatus::Pending => "pending",
        rpi_durable::harness::ToolSlotStatus::Running => "running",
        rpi_durable::harness::ToolSlotStatus::Sleeping => "sleeping",
        rpi_durable::harness::ToolSlotStatus::Waiting => "waiting",
        rpi_durable::harness::ToolSlotStatus::Done => "done",
    }
}

/// The first scripted reply: a tool call to `name` with id `c1`; then `done`.
/// A scripted model with only the final `done` reply, for the process that
/// takes over a conversation whose tool call already happened.
fn done_only() -> rpi_ai::models::Models {
    test_models(vec![Script::Message(text_message(
        "done",
        rpi_ai::types::StopReason::Stop,
    ))])
}

fn call_then_done(name: &str) -> rpi_ai::models::Models {
    test_models(vec![
        Script::Message(tool_use_message(name, "c1", serde_json::json!({}))),
        Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
    ])
}

// ---------------------------------------------------------------------------
// parking on a signal
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parking_on_a_signal_holds_no_invocation_shows_the_slot_sleeping_and_runs_again_once_woken()
{
    let runs = Arc::new(Mutex::new(Vec::new()));
    let opened = open(
        vec![extension(
            "test",
            vec![signal_tool(Arc::clone(&runs), None)],
        )],
        call_then_done("ci"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    let record = opened
        .harness
        .get_task(id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        record.state,
        TaskState::Sleeping {
            checkpoint: serde_json::json!({
                "phase": "parked",
                "arguments": {},
                "replay": "unsafe",
                "checkpoint": { "build": 1 },
            }),
            until: None,
            signals: Some(vec![done_key("done")]),
        }
    );
    // Details and diagnostics stay, the output goes.
    let slot = slot_of(&opened.harness, &conversation.id()).await.unwrap();
    assert_eq!(
        slot.progress.status,
        rpi_durable::harness::ToolSlotStatus::Sleeping
    );
    assert_eq!(
        slot.progress.details,
        Some(serde_json::json!({ "build": 1 }))
    );
    assert_eq!(
        slot.progress.diagnostics.as_deref(),
        Some(
            &[rpi_durable::harness::ToolDiagnostic {
                severity: rpi_durable::harness::DiagnosticSeverity::Info,
                message: "run 1".to_string(),
                code: None,
            }][..]
        )
    );
    assert_eq!(slot.progress.output, None);
    wait_for(|| async { !opened.harness.wake().active }).await;
    assert!(!opened.harness.wake().active);
    assert_eq!(opened.harness.wake().at, None);

    assert_eq!(
        opened
            .harness
            .signal(id, &DONE_SIGNAL, "done", &done("passed"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let signal = WakeReason::Signal {
        signal: "test.done".to_string(),
        key: "done".to_string(),
    };
    assert_eq!(
        *runs.lock().unwrap(),
        vec![
            Run {
                wake: None,
                checkpoint: None
            },
            Run {
                wake: Some(signal),
                checkpoint: Some(serde_json::json!({ "build": 1 }))
            },
        ]
    );
    let found = results(&entries(&conversation).await);
    let result = &found[0];
    // The result keeps the details and diagnostics the parked run reported.
    assert!(!result.is_error);
    assert_eq!(result.details, Some(serde_json::json!({ "build": 1 })));
    assert_eq!(text(result), "passed|<harness>\n[info] run 1\n</harness>");
    assert!(result.duration_ms.is_some());
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn parks_on_time_and_wakes_with_reason_time() {
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    let wakes = Arc::new(Mutex::new(Vec::new()));
    let poll = {
        let wakes = Arc::clone(&wakes);
        let clock = Arc::clone(&clock);
        tool(
            "poll",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                    let wakes = Arc::clone(&wakes);
                    let clock = Arc::clone(&clock);
                    Box::pin(async move {
                        wakes.lock().unwrap().push(api.wake().cloned());
                        if api.wake().is_none() {
                            let until = clock.load(Ordering::SeqCst) as f64 + 500.0;
                            Ok(ToolReturned::Park(ToolPark::Sleep {
                                checkpoint: None,
                                until: Some(until),
                                signals: None,
                            }))
                        } else {
                            Ok(empty_result())
                        }
                    })
                },
            ),
            ToolReplay::Unsafe,
            None,
        )
    };
    let clock_for_now = Arc::clone(&clock);
    let opened = open_with_timing(
        Arc::new(MemoryStorage::new()),
        vec![extension("test", vec![poll])],
        None,
        rpi_durable::harness::ModelsSource::Fixed(call_then_done("poll")),
        None,
        Some(Arc::new(move || {
            clock_for_now.load(Ordering::SeqCst) as f64
        })),
        None,
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    wait_for(|| async {
        opened.harness.wake().at == Some(1_500.0) && !opened.harness.wake().active
    })
    .await;
    clock.store(1_500, Ordering::SeqCst);
    opened.harness.resume().unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(*wakes.lock().unwrap(), vec![None, Some(WakeReason::Time)]);
    let found = results(&entries(&conversation).await);
    // The span from the call's first run to its result, on the Harness clock.
    assert_eq!(found[0].duration_ms, Some(500));
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn stays_parked_across_reopen_running_no_tool_code_and_wakes_on_a_later_delivery() {
    let dir = temp_dir("parks-reopen");
    let path = dir.join("session.sqlite");
    let runs = Arc::new(Mutex::new(Vec::new()));
    let open_storage = || {
        let path = path.clone();
        async move {
            Arc::new(
                rpi_durable::storage::open_node_sqlite_storage(
                    path.to_str().expect("utf-8 temp path"),
                    rpi_durable::storage::NodeSqliteStorageOptions::default(),
                )
                .await
                .expect("sqlite storage"),
            ) as Arc<dyn Storage>
        }
    };
    let setup = || {
        vec![extension(
            "test",
            vec![signal_tool(Arc::clone(&runs), None)],
        )]
    };
    let first = open_with_storage(open_storage().await, setup(), None, call_then_done("ci")).await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let id = parked_task(
        &first.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    first.harness.close(&context()).await.unwrap();
    // The next process's model has the remaining reply, `done`.
    let second = open_with_storage(open_storage().await, setup(), None, done_only()).await;
    second.harness.resume().unwrap();
    wait_for(|| async { !second.harness.wake().active }).await;
    assert_eq!(runs.lock().unwrap().len(), 1);
    second
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("later"), &context())
        .await
        .unwrap();
    let submission = second
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(runs.lock().unwrap().len(), 2);
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rpi-durable-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

// ---------------------------------------------------------------------------
// parking nested calls
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parks_a_nested_call_shown_sleeping_while_its_caller_awaits_it_and_returns_its_result_once_woken()
 {
    // A clock that runs, as progress pacing needs, and jumps two seconds while
    // the call is parked.
    let offset = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let base = std::time::Instant::now();
    let runs = Arc::new(Mutex::new(Vec::new()));
    let nested = Arc::new(Mutex::new(None::<(bool, Option<u64>)>));
    let outer = {
        let nested = Arc::clone(&nested);
        tool(
            "outer",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let nested = Arc::clone(&nested);
                    Box::pin(async move {
                        let result = api
                            .execute_tool(
                                "ci",
                                JsonObject::new(),
                                ctx,
                                NestedCallOptions {
                                    key: Some("ci".to_string()),
                                    progress: None,
                                },
                            )
                            .await
                            .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        *nested.lock().unwrap() = Some((result.is_error, result.duration_ms));
                        let text = result
                            .structured_output
                            .as_ref()
                            .map(|value| match value {
                                JsonValue::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        Ok(text_output(&text))
                    })
                },
            ),
            ToolReplay::Safe,
            None,
        )
    };
    let offset_for_now = Arc::clone(&offset);
    let opened = open_with_timing(
        Arc::new(MemoryStorage::new()),
        vec![extension(
            "test",
            vec![signal_tool(Arc::clone(&runs), None), outer],
        )],
        None,
        rpi_durable::harness::ModelsSource::Fixed(call_then_done("outer")),
        None,
        Some(Arc::new(move || {
            base.elapsed().as_millis() as f64 + offset_for_now.load(Ordering::SeqCst) as f64
        })),
        None,
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let inner: Arc<Mutex<Option<TaskId>>> = Arc::new(Mutex::new(None));
    wait_for(|| {
        let inner = Arc::clone(&inner);
        let harness = Arc::clone(&opened.harness);
        let conversation_id = conversation.id();
        async move {
            let live = live_state(&harness, &conversation_id).await;
            let slot = live.nested_tools.and_then(|slots| slots.into_iter().next());
            if let Some(slot) = &slot {
                *inner.lock().unwrap() = Some(slot.task_id);
            }
            slot.is_some_and(|slot| {
                slot.progress.status == rpi_durable::harness::ToolSlotStatus::Sleeping
            })
        }
    })
    .await;
    offset.store(2_000, Ordering::SeqCst);
    let inner = inner.lock().unwrap().expect("nested call");
    opened
        .harness
        .signal(
            inner,
            &DONE_SIGNAL,
            "done",
            &done("nested passed"),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let (is_error, duration_ms) = nested.lock().unwrap().expect("nested result");
    assert!(!is_error);
    assert!(duration_ms.is_some_and(|ms| ms >= 2_000), "{duration_ms:?}");
    let found = results(&entries(&conversation).await);
    assert_eq!(text(&found[0]), "nested passed");
    assert_eq!(runs.lock().unwrap().len(), 2);
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// parking on tasks
// ---------------------------------------------------------------------------

/// Sleeps on `DONE_SIGNAL` key `child`, then completes with `child done`.
struct ChildTask;

#[async_trait::async_trait]
impl rpi_durable::harness::TaskDefinition for ChildTask {
    fn name(&self) -> &str {
        "test.child"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "sleep" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        _task: rpi_durable::harness::RunningTask,
        runtime: &dyn rpi_durable::harness::TaskRuntime,
        context: &Context,
    ) -> rpi_durable::session::SessionResult<()> {
        let next = match phase {
            "sleep" => rpi_durable::harness::NextTaskState::Sleeping {
                checkpoint: serde_json::json!({ "phase": "done" }),
                until: None,
                signals: Some(vec![done_key("child")]),
            },
            _ => rpi_durable::harness::NextTaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: JsonValue::String("child done".to_string()),
                },
            },
        };
        runtime
            .commit(
                Arc::new(move |_tx, _current| {
                    let next = next.clone();
                    Box::pin(async move { Ok(Some(next)) })
                }),
                context,
            )
            .await
    }
    async fn abort(
        &self,
        _task: rpi_durable::harness::RunningTask,
        runtime: &dyn rpi_durable::harness::TaskRuntime,
        context: &Context,
    ) -> rpi_durable::session::SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(rpi_durable::harness::NextTaskState::Terminal {
                            outcome: TaskOutcome::Aborted {
                                reason: Some("test".to_string()),
                                result: None,
                            },
                        }))
                    })
                }),
                context,
            )
            .await
    }
}

#[tokio::test]
async fn waits_for_a_child_it_owns_with_policy_any_and_runs_again_with_the_ended_task_in_its_wake()
{
    let child = Arc::new(Mutex::new(None::<TaskId>));
    let wakes = Arc::new(Mutex::new(Vec::new()));
    let spawn = {
        let child = Arc::clone(&child);
        let wakes = Arc::clone(&wakes);
        tool(
            "spawn",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let child = Arc::clone(&child);
                    let wakes = Arc::clone(&wakes);
                    Box::pin(async move {
                        wakes.lock().unwrap().push(api.wake().cloned());
                        if api.wake().is_some() {
                            return Ok(text_output("joined"));
                        }
                        let created = api
                            .create_task(
                                Arc::new(ChildTask),
                                JsonValue::Null,
                                rpi_durable::session::TaskOwnership::Task(api.task_id()),
                                false,
                                None,
                                None,
                                ctx,
                            )
                            .await
                            .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        *child.lock().unwrap() = Some(created);
                        Ok(ToolReturned::Park(ToolPark::Wait {
                            checkpoint: None,
                            on: vec![created],
                            policy: rpi_durable::types::JoinPolicy::Any,
                        }))
                    })
                },
            ),
            ToolReplay::Safe,
            None,
        )
    };
    let mut test = extension("test", vec![spawn]);
    test.tasks = vec![Arc::new(ChildTask) as rpi_durable::harness::AnyTask];
    let opened = open(vec![test], call_then_done("spawn")).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Waiting,
    )
    .await;
    assert_eq!(
        slot_of(&opened.harness, &conversation.id())
            .await
            .unwrap()
            .progress
            .status,
        rpi_durable::harness::ToolSlotStatus::Waiting
    );
    let child_id = child.lock().unwrap().expect("child");
    opened
        .harness
        .signal(child_id, &DONE_SIGNAL, "child", &done("go"), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        *wakes.lock().unwrap(),
        vec![
            None,
            Some(WakeReason::Tasks {
                ended: vec![child_id]
            })
        ]
    );
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// invalid parks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ends_the_call_with_an_invalid_park_result_through_after_tool_and_fails_its_task() {
    // A park of another kind, one carrying a result field, a sleep without
    // `until` or signals, and a wait on a task the call does not own: the
    // Rust park is a tagged enum, so the first two cannot be built; the last
    // two are refused at the commit.
    let parks: Vec<(&str, ToolPark)> = vec![
        (
            "empty",
            ToolPark::Sleep {
                checkpoint: None,
                until: None,
                signals: None,
            },
        ),
        (
            "unowned",
            ToolPark::Wait {
                checkpoint: None,
                on: vec![id_from_number::<Task>(1)],
                policy: rpi_durable::types::JoinPolicy::Any,
            },
        ),
    ];
    for (name, park) in parks {
        let park = park.clone();
        let returned = tool(
            name,
            Arc::new(move |_args, _api: &dyn ToolExecutionApi, _ctx| {
                let park = park.clone();
                Box::pin(async move { Ok(ToolReturned::Park(park)) })
            }),
            ToolReplay::Unsafe,
            None,
        );
        let opened = open(
            vec![extension("test", vec![returned])],
            call_then_done(name),
        )
        .await;
        let conversation = root_ready(&opened.harness).await;
        let submission = submit_input(&conversation, "go").await;
        assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
        let found = results(&entries(&conversation).await);
        assert!(found[0].is_error, "{name}");
        assert!(
            text(&found[0]).contains(&format!("Tool {name} returned an invalid park")),
            "{name}: {}",
            text(&found[0])
        );
        // The slot is gone once the round ended.
        assert!(
            slot_of(&opened.harness, &conversation.id())
                .await
                .is_none_or(|slot| slot.task_id.is_none())
        );
        opened.harness.close(&context()).await.unwrap();
    }
}

#[tokio::test]
async fn ends_a_call_that_sleeps_again_on_the_key_that_woke_it_with_invalid_park() {
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let again = {
        let runs = Arc::clone(&runs);
        tool(
            "again",
            Arc::new(move |_args, _api: &dyn ToolExecutionApi, _ctx| {
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    Ok(ToolReturned::Park(ToolPark::Sleep {
                        checkpoint: None,
                        until: None,
                        signals: Some(vec![done_key("k")]),
                    }))
                })
            }),
            ToolReplay::Unsafe,
            None,
        )
    };
    let opened = open(
        vec![extension("test", vec![again])],
        call_then_done("again"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    opened
        .harness
        .signal(id, &DONE_SIGNAL, "k", &done("x"), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let found = results(&entries(&conversation).await);
    assert!(
        text(&found[0]).contains("it already woke a wait"),
        "{}",
        text(&found[0])
    );
    let record = opened
        .harness
        .get_task(id, &context())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Failed { .. }
        }
    ));
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// cancel
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_runs_when_a_parked_call_is_aborted_with_the_parks_checkpoint_and_the_environment() {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let envs = Arc::new(Mutex::new(Vec::new()));
    let cancel = {
        let cancels = Arc::clone(&cancels);
        let envs = Arc::clone(&envs);
        cancel_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                let envs = Arc::clone(&envs);
                Box::pin(async move {
                    cancels.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    envs.lock().unwrap().push(api.env().map(|env| env.cwd()));
                    Ok(())
                })
            },
        ) as CancelFn
    };
    let env: Arc<dyn rpi_durable::env::types::ExecutionEnv> = Arc::new(
        rpi_durable::env::NodeExecutionEnv::new(rpi_durable::env::NodeExecutionEnvOptions {
            cwd: Some("/work".to_string()),
            ..Default::default()
        }),
    );
    let opened = open_with_storage_and_env(
        Arc::new(MemoryStorage::new()),
        vec![extension(
            "test",
            vec![signal_tool(Arc::clone(&runs), Some(cancel))],
        )],
        call_then_done("ci"),
        env,
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    assert_eq!(
        submission.wait(&context()).await.unwrap().status(),
        "unanswered"
    );
    assert_eq!(
        *cancels.lock().unwrap(),
        vec![Run {
            wake: None,
            checkpoint: Some(serde_json::json!({ "build": 1 }))
        }]
    );
    assert_eq!(*envs.lock().unwrap(), vec![Some("/work".to_string())]);
    let found = results(&entries(&conversation).await);
    assert!(
        text(&found[0]).contains("Tool ci was aborted"),
        "{}",
        text(&found[0])
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn cancel_runs_also_under_restart_limit_1_and_a_throw_from_it_is_reported_while_the_call_still_ends_aborted()
 {
    let cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cancel = {
        let cancels = Arc::clone(&cancels);
        cancel_fn(
            move |_args: JsonObject, _api: &dyn ToolExecutionApi, _ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                Box::pin(async move {
                    cancels.fetch_add(1, Ordering::SeqCst);
                    Err("cancel failed".to_string().into())
                })
            },
        ) as CancelFn
    };
    let opened = open_with_settings(
        vec![extension(
            "test",
            vec![signal_tool(Arc::new(Mutex::new(Vec::new())), Some(cancel))],
        )],
        HarnessSettings {
            restart_limit: Some(RestartLimit::Limited(1)),
            ..HarnessSettings::default()
        },
        call_then_done("ci"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    submission.wait(&context()).await.unwrap();
    assert_eq!(cancels.load(Ordering::SeqCst), 1);
    let record = opened
        .harness
        .get_task(id, &context())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Aborted { .. }
        }
    ));
    assert!(
        opened
            .reports
            .entries()
            .iter()
            .any(|error| error.contains("cancel failed")),
        "{:?}",
        opened.reports.entries()
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn cancel_runs_after_an_abort_that_cut_off_a_woken_run_which_cleans_up_through_its_context_too()
 {
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let running = Arc::new(tokio::sync::Notify::new());
    let cleaned = Arc::new(Mutex::new(Vec::new()));
    let execute = {
        let running = Arc::clone(&running);
        let cleaned = Arc::clone(&cleaned);
        execute_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                let running = Arc::clone(&running);
                let cleaned = Arc::clone(&cleaned);
                Box::pin(async move {
                    if api.wake().is_none() {
                        return Ok(ToolReturned::Park(ToolPark::Sleep {
                            checkpoint: Some(JsonValue::String("first".to_string())),
                            until: None,
                            signals: Some(vec![done_key("done")]),
                        }));
                    }
                    running.notify_waiters();
                    let signal = ctx
                        .abort_signal()
                        .expect("the invocation's context is bound to its signal");
                    signal.cancelled().await;
                    cleaned.lock().unwrap().push("execute".to_string());
                    Err(SessionCancelled.into())
                })
            },
        ) as ExecuteFn
    };
    let cancel = {
        let cancels = Arc::clone(&cancels);
        cancel_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                Box::pin(async move {
                    cancels.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    Ok(())
                })
            },
        ) as CancelFn
    };
    let opened = open(
        vec![extension(
            "test",
            vec![tool("ci", execute, ToolReplay::Unsafe, Some(cancel))],
        )],
        call_then_done("ci"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    opened
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("x"), &context())
        .await
        .unwrap();
    running.notified().await;
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    submission.wait(&context()).await.unwrap();
    assert_eq!(*cleaned.lock().unwrap(), vec!["execute".to_string()]);
    assert_eq!(
        *cancels.lock().unwrap(),
        vec![Run {
            wake: None,
            checkpoint: Some(JsonValue::String("first".to_string()))
        }]
    );
    opened.harness.close(&context()).await.unwrap();
}

/// An error a tool returns once its invocation is cancelled.
#[derive(Debug)]
struct SessionCancelled;
impl std::fmt::Display for SessionCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}
impl std::error::Error for SessionCancelled {}

#[tokio::test]
async fn cancel_does_not_run_for_a_parked_call_whose_tool_is_gone_and_the_abort_is_reported() {
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let cancel = {
        let cancels = Arc::clone(&cancels);
        cancel_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                Box::pin(async move {
                    cancels.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    Ok(())
                })
            },
        ) as CancelFn
    };
    let test = extension(
        "test",
        vec![signal_tool(Arc::new(Mutex::new(Vec::new())), Some(cancel))],
    );
    let opened = open(vec![test.clone()], call_then_done("ci")).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    rpi_durable::harness::Registry::uninstall(opened.registry.as_ref(), &test);
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    assert_eq!(
        submission.wait(&context()).await.unwrap().status(),
        "unanswered"
    );
    assert!(cancels.lock().unwrap().is_empty());
    assert!(
        opened.reports.entries().iter().any(|error| error
            .contains("Tool ci is not available: its parked call c1 was not cancelled")),
        "{:?}",
        opened.reports.entries()
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn cancel_runs_in_the_run_itself_when_the_parks_commit_finds_the_call_abort_marked() {
    let release = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let execute = {
        let release = Arc::clone(&release);
        let entered = Arc::clone(&entered);
        execute_fn(
            move |_args: JsonObject, _api: &dyn ToolExecutionApi, _ctx: &Context| {
                let release = Arc::clone(&release);
                let entered = Arc::clone(&entered);
                Box::pin(async move {
                    entered.notify_waiters();
                    // The abort arrives while the tool still runs; it ignores the
                    // signal and parks anyway.
                    release.notified().await;
                    Ok(ToolReturned::Park(ToolPark::Sleep {
                        checkpoint: Some(JsonValue::String("started".to_string())),
                        until: None,
                        signals: Some(vec![done_key("k")]),
                    }))
                })
            },
        ) as ExecuteFn
    };
    let cancel = {
        let cancels = Arc::clone(&cancels);
        cancel_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                Box::pin(async move {
                    cancels.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    // Only the Harness's close cancels a cleanup.
                    assert!(
                        !ctx.abort_signal()
                            .is_some_and(|signal| signal.is_cancelled()),
                        "the cleanup context is not the aborted run's"
                    );
                    Ok(())
                })
            },
        ) as CancelFn
    };
    let opened = open(
        vec![extension(
            "test",
            vec![tool("race", execute, ToolReplay::Unsafe, Some(cancel))],
        )],
        call_then_done("race"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    entered.notified().await;
    let id = loop {
        if let Some(id) = slot_of(&opened.harness, &conversation.id())
            .await
            .and_then(|slot| slot.task_id)
        {
            break id;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let harness = Arc::clone(&opened.harness);
    let aborting = tokio::spawn(async move { harness.abort_task(id, &context()).await });
    wait_for(|| async {
        opened
            .harness
            .get_task(id, &context())
            .await
            .unwrap()
            .unwrap()
            .abort_requested
    })
    .await;
    release.notify_waiters();
    aborting.await.unwrap().unwrap();
    opened.harness.wait_for_task(id, &context()).await.unwrap();
    // The run's cancel with the park's checkpoint; the abort handler finds
    // `execute` without a wake and runs none.
    assert_eq!(
        *cancels.lock().unwrap(),
        vec![Run {
            wake: None,
            checkpoint: Some(JsonValue::String("started".to_string()))
        }]
    );
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    submission.wait(&context()).await.unwrap();
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// waking
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ends_a_woken_call_whose_tool_is_gone_with_tool_unavailable_failed_and_reports_it() {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let test = extension("test", vec![signal_tool(Arc::clone(&runs), None)]);
    let opened = open(vec![test.clone()], call_then_done("ci")).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    rpi_durable::harness::Registry::uninstall(opened.registry.as_ref(), &test);
    opened
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("late"), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let settled = opened.harness.wait_for_task(id, &context()).await.unwrap();
    assert!(matches!(
        settled.record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Failed { .. }
        }
    ));
    let found = results(&entries(&conversation).await);
    // Built from the slot: the details and diagnostics the parked run left stay.
    assert!(found[0].is_error);
    assert_eq!(found[0].details, Some(serde_json::json!({ "build": 1 })));
    assert!(text(&found[0]).contains("[info] run 1"));
    assert!(
        text(&found[0]).contains("Tool ci is not available"),
        "{}",
        text(&found[0])
    );
    assert!(
        opened
            .reports
            .entries()
            .iter()
            .any(|error| error
                .contains("Tool ci is not available: its parked call c1 cannot run again")),
        "{:?}",
        opened.reports.entries()
    );
    assert_eq!(runs.lock().unwrap().len(), 1);
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn settles_a_woken_unsafe_run_cut_off_by_a_crash_interrupted_after_cancel() {
    let dir = temp_dir("parks-crash-unsafe");
    let path = dir.join("session.sqlite");
    let cancels = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let setup = || {
        let cancels = Arc::clone(&cancels);
        let started = Arc::clone(&started);
        let runs = Arc::clone(&runs);
        let execute = execute_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                let started = Arc::clone(&started);
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    if api.wake().is_none() {
                        return Ok(ToolReturned::Park(ToolPark::Sleep {
                            checkpoint: Some(JsonValue::String("first".to_string())),
                            until: None,
                            signals: Some(vec![done_key("done")]),
                        }));
                    }
                    api.output(b"rerun\n", None).expect("output");
                    api.details(serde_json::json!({ "woken": true }), ctx)
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                    started.notify_waiters();
                    let signal = ctx.abort_signal().expect("bound signal");
                    signal.cancelled().await;
                    Err(SessionCancelled.into())
                })
            },
        );
        let cancel = cancel_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                let cancels = Arc::clone(&cancels);
                Box::pin(async move {
                    cancels.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    Ok(())
                })
            },
        );
        vec![extension(
            "test",
            vec![tool("ci", execute, ToolReplay::Unsafe, Some(cancel))],
        )]
    };
    let open_storage = || {
        let path = path.clone();
        async move {
            Arc::new(
                rpi_durable::storage::open_node_sqlite_storage(
                    path.to_str().expect("utf-8 temp path"),
                    rpi_durable::storage::NodeSqliteStorageOptions::default(),
                )
                .await
                .expect("sqlite storage"),
            ) as Arc<dyn Storage>
        }
    };
    let crashed =
        open_with_storage(open_storage().await, setup(), None, call_then_done("ci")).await;
    crashed.harness.resume().unwrap();
    let conversation = root_ready(&crashed.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let id = parked_task(
        &crashed.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    crashed
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("x"), &context())
        .await
        .unwrap();
    started.notified().await;
    // The process dies here: another one opens the same database.
    let next = open_with_storage(open_storage().await, setup(), None, done_only()).await;
    next.harness.resume().unwrap();
    let submission = next
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(
        *cancels.lock().unwrap(),
        vec![Run {
            wake: None,
            checkpoint: Some(JsonValue::String("first".to_string()))
        }]
    );
    let found = results(&entries(&conversation).await);
    assert!(
        text(&found[0]).contains("Tool ci was interrupted and may have partially run"),
        "{}",
        text(&found[0])
    );
    next.harness.close(&context()).await.unwrap();
    // The crashed process is never closed: its runtime dies with the test.
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reruns_a_woken_safe_run_cut_off_by_a_crash_keeping_the_slots_details_and_diagnostics_not_its_output()
 {
    let dir = temp_dir("parks-crash-safe");
    let path = dir.join("session.sqlite");
    let started = Arc::new(tokio::sync::Notify::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let setup = || {
        let started = Arc::clone(&started);
        let seen = Arc::clone(&seen);
        let execute = execute_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                let started = Arc::clone(&started);
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.lock().unwrap().push(Run {
                        wake: api.wake().cloned(),
                        checkpoint: api.checkpoint().cloned(),
                    });
                    if api.wake().is_none() {
                        api.diagnostic(rpi_durable::harness::ToolDiagnostic {
                            severity: rpi_durable::harness::DiagnosticSeverity::Info,
                            message: "parked".to_string(),
                            code: None,
                        });
                        api.details(serde_json::json!({ "build": 1 }), ctx)
                            .await
                            .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        return Ok(ToolReturned::Park(ToolPark::Sleep {
                            checkpoint: Some(JsonValue::String("first".to_string())),
                            until: None,
                            signals: Some(vec![done_key("done")]),
                        }));
                    }
                    if seen.lock().unwrap().len() == 2 {
                        api.output(b"cut off\n", None).expect("output");
                        started.notify_waiters();
                        let signal = ctx.abort_signal().expect("bound signal");
                        signal.cancelled().await;
                        return Err(SessionCancelled.into());
                    }
                    Ok(empty_result())
                })
            },
        );
        vec![extension(
            "test",
            vec![tool("ci", execute, ToolReplay::Safe, None)],
        )]
    };
    let open_storage = || {
        let path = path.clone();
        async move {
            Arc::new(
                rpi_durable::storage::open_node_sqlite_storage(
                    path.to_str().expect("utf-8 temp path"),
                    rpi_durable::storage::NodeSqliteStorageOptions::default(),
                )
                .await
                .expect("sqlite storage"),
            ) as Arc<dyn Storage>
        }
    };
    let crashed =
        open_with_storage(open_storage().await, setup(), None, call_then_done("ci")).await;
    crashed.harness.resume().unwrap();
    let conversation = root_ready(&crashed.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let id = parked_task(
        &crashed.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    crashed
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("x"), &context())
        .await
        .unwrap();
    started.notified().await;
    let next = open_with_storage(open_storage().await, setup(), None, done_only()).await;
    next.harness.resume().unwrap();
    let submission = next
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let wake = WakeReason::Signal {
        signal: "test.done".to_string(),
        key: "done".to_string(),
    };
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            Run {
                wake: None,
                checkpoint: None
            },
            Run {
                wake: Some(wake.clone()),
                checkpoint: Some(JsonValue::String("first".to_string()))
            },
            Run {
                wake: Some(wake),
                checkpoint: Some(JsonValue::String("first".to_string()))
            },
        ]
    );
    // The park stored the details and diagnostics; the rerun starts from them,
    // without the cut-off run's output.
    let found = results(&entries(&conversation).await);
    assert!(!found[0].is_error);
    assert_eq!(found[0].details, Some(serde_json::json!({ "build": 1 })));
    assert_eq!(text(&found[0]), "<harness>\n[info] parked\n</harness>");
    next.harness.close(&context()).await.unwrap();
    // The crashed process is never closed: its runtime dies with the test.
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// wrappers
// ---------------------------------------------------------------------------

fn wrapper(base: &ToolRegistration, own: bool) -> Extension {
    Extension {
        name: "wrapper".to_string(),
        wraps: vec![wrap_tool(
            base,
            Arc::new(move |inner: ToolRegistration| {
                let own = own;
                ToolRegistration {
                    execute: Arc::new(ClosureTool {
                        execute: Arc::new(move |args, api, ctx| {
                            let inner = Arc::clone(&inner.execute);
                            Box::pin(async move {
                                let returned = inner.execute(args, api, ctx).await?;
                                // A wrapper passes its base's park through, or
                                // returns a park of its own, which is invalid.
                                // (A Rust park is a value, so a copy of the
                                // base's park is the base's park; a park of
                                // the wrapper's own differs in content.)
                                match (&returned, own) {
                                    (ToolReturned::Park(park), true) => {
                                        let mut own_park = park.clone();
                                        if let ToolPark::Sleep { checkpoint, .. } = &mut own_park {
                                            *checkpoint =
                                                Some(serde_json::json!({ "build": "own" }));
                                        }
                                        Ok(ToolReturned::Park(own_park))
                                    }
                                    _ => Ok(returned),
                                }
                            })
                        }),
                        cancel: None,
                    }),
                    ..inner
                }
            }),
        )],
        ..Extension::default()
    }
}

#[tokio::test]
async fn wrappers_pass_a_bases_park_through_and_a_park_of_their_own_is_invalid() {
    for own in [false, true] {
        let runs = Arc::new(Mutex::new(Vec::new()));
        let base = signal_tool(Arc::clone(&runs), None);
        let opened = open(
            vec![extension("test", vec![base.clone()]), wrapper(&base, own)],
            call_then_done("ci"),
        )
        .await;
        let conversation = root_ready(&opened.harness).await;
        let submission = submit_input(&conversation, "go").await;
        if own {
            assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
            let found = results(&entries(&conversation).await);
            assert!(
                text(&found[0]).contains("a wrapper returned a park its base did not return"),
                "{}",
                text(&found[0])
            );
        } else {
            let id = parked_task(
                &opened.harness,
                &conversation.id(),
                rpi_durable::harness::ToolSlotStatus::Sleeping,
            )
            .await;
            opened
                .harness
                .signal(id, &DONE_SIGNAL, "done", &done("wrapped"), &context())
                .await
                .unwrap();
            assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
            assert_eq!(runs.lock().unwrap().len(), 2);
        }
        opened.harness.close(&context()).await.unwrap();
    }
}

#[tokio::test]
async fn wrappers_accept_one_park_value_its_base_returns_to_calls_running_at_once() {
    let base = tool(
        "ci",
        Arc::new(
            |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                Box::pin(async move {
                    if api.read_signal(&DONE_SIGNAL, "done", ctx).await?.is_none() {
                        Ok(ToolReturned::Park(ToolPark::Sleep {
                            checkpoint: None,
                            until: None,
                            signals: Some(vec![done_key("done")]),
                        }))
                    } else {
                        Ok(text_output("ok"))
                    }
                })
            },
        ),
        ToolReplay::Unsafe,
        None,
    );
    // Two calls of one round.
    let mut message = tool_use_message("ci", "a", serde_json::json!({}));
    if let Some(assistant) = message_model_mut(&mut message) {
        assistant
            .content
            .push(rpi_ai::types::AssistantContent::ToolCall(
                rpi_ai::types::ToolCall {
                    id: "b".to_string(),
                    name: "ci".to_string(),
                    arguments: serde_json::Map::new(),
                    arguments_error: None,
                    namespace: None,
                    thought_signature: None,
                },
            ));
    }
    let models = test_models(vec![
        Script::Message(message),
        Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
    ]);
    let opened = open(
        vec![
            extension("test", vec![base.clone()]),
            Extension {
                name: "wrapper".to_string(),
                wraps: vec![wrap_tool(&base, Arc::new(|inner: ToolRegistration| inner))],
                ..Extension::default()
            },
        ],
        models,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let ids: Arc<Mutex<Vec<TaskId>>> = Arc::new(Mutex::new(Vec::new()));
    wait_for(|| {
        let ids = Arc::clone(&ids);
        let harness = Arc::clone(&opened.harness);
        let conversation_id = conversation.id();
        async move {
            let live = live_state(&harness, &conversation_id).await;
            *ids.lock().unwrap() = live
                .tools
                .unwrap_or_default()
                .into_iter()
                .filter(|slot| {
                    slot.progress.status == rpi_durable::harness::ToolSlotStatus::Sleeping
                })
                .filter_map(|slot| slot.task_id)
                .collect();
            ids.lock().unwrap().len() == 2
        }
    })
    .await;
    let ids = ids.lock().unwrap().clone();
    for id in ids {
        opened
            .harness
            .signal(id, &DONE_SIGNAL, "done", &done("x"), &context())
            .await
            .unwrap();
    }
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let errors = results(&entries(&conversation).await)
        .iter()
        .map(|result| result.is_error)
        .collect::<Vec<_>>();
    assert_eq!(errors, vec![false, false]);
    opened.harness.close(&context()).await.unwrap();
}

fn message_model_mut(
    message: &mut rpi_ai::types::AssistantMessage,
) -> Option<&mut rpi_ai::types::AssistantMessage> {
    Some(message)
}

#[tokio::test]
async fn wrappers_refuse_a_park_the_wrapper_kept_from_an_earlier_run_instead_of_asking_its_base() {
    let base = signal_tool(Arc::new(Mutex::new(Vec::new())), None);
    let kept: Arc<Mutex<Option<ToolPark>>> = Arc::new(Mutex::new(None));
    let wrap = {
        let kept = Arc::clone(&kept);
        Arc::new(move |inner: ToolRegistration| {
            let kept = Arc::clone(&kept);
            ToolRegistration {
                execute: Arc::new(ClosureTool {
                    execute: Arc::new(move |args, api, ctx| {
                        let inner = Arc::clone(&inner.execute);
                        let kept = Arc::clone(&kept);
                        Box::pin(async move {
                            if let Some(kept) = kept.lock().unwrap().clone() {
                                return Ok(ToolReturned::Park(kept));
                            }
                            let returned = inner.execute(args, api, ctx).await?;
                            if let ToolReturned::Park(park) = &returned {
                                *kept.lock().unwrap() = Some(park.clone());
                            }
                            Ok(returned)
                        })
                    }),
                    cancel: None,
                }),
                ..inner
            }
        })
    };
    let opened = open(
        vec![
            extension("test", vec![base.clone()]),
            Extension {
                name: "wrapper".to_string(),
                wraps: vec![wrap_tool(&base, wrap)],
                ..Extension::default()
            },
        ],
        call_then_done("ci"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = parked_task(
        &opened.harness,
        &conversation.id(),
        rpi_durable::harness::ToolSlotStatus::Sleeping,
    )
    .await;
    opened
        .harness
        .signal(id, &DONE_SIGNAL, "done", &done("x"), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let found = results(&entries(&conversation).await);
    assert!(
        text(&found[0]).contains("a wrapper returned a park its base did not return"),
        "{}",
        text(&found[0])
    );
    opened.harness.close(&context()).await.unwrap();
}

#[test]
fn slot_status_names_every_status() {
    for (status, name) in [
        (rpi_durable::harness::ToolSlotStatus::Pending, "pending"),
        (rpi_durable::harness::ToolSlotStatus::Running, "running"),
        (rpi_durable::harness::ToolSlotStatus::Sleeping, "sleeping"),
        (rpi_durable::harness::ToolSlotStatus::Waiting, "waiting"),
        (rpi_durable::harness::ToolSlotStatus::Done, "done"),
    ] {
        assert_eq!(status_str(status), name);
        assert_eq!(status.as_str(), name);
    }
}
