//! Work a parked tool owns (spec suspendable §2.5, §4.4, §4.5; port of
//! `packages/durable/test/harness-park-children.test.ts` @ fb0fe823): nested
//! calls started without waiting, tasks created under keys, which children a
//! restart keeps, and submissions that signal a task when they settle.

use super::generation_support;

use super::session_support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::{JsonObject, JsonValue};
use rpi_durable::harness::{
    AnyTask, Extension, Harness, HookHandlers, NextTaskState, RunningTask, TaskDefinition,
    TaskRuntime, ToolExecuteError, ToolExecutionApi, ToolHookCall, ToolHooks, ToolPark,
    ToolRegistration, ToolReplay, ToolReturned, ToolTask, hook,
};
use rpi_durable::ids::{Task, TaskId};
use rpi_durable::session::SessionResult;
use rpi_durable::signals::SUBMISSION_SETTLED as SubmissionSettled;
use rpi_durable::types::{Storage, TaskOutcome, TaskState};

use generation_support::{
    DONE_SIGNAL, SessionCancelled, WakeReason, context, done, done_key, done_only, empty_result,
    entries, execute_fn, extension, live_state, results, root_ready, submit_input, temp_dir,
    test_models, text, text_message, text_output, tool, wait_for,
};
use session_support::ControlledStorage;

/// A nested tool that parks on `DONE_SIGNAL` under the key `done` until it
/// holds a value, and answers with `<topic>: <text>`.
fn research() -> ToolRegistration {
    tool(
        "research",
        execute_fn(
            move |args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                Box::pin(async move {
                    let state = api.read_signal(&DONE_SIGNAL, "done", ctx).await?;
                    if let Some(rpi_durable::SignalState::Value { value }) = state {
                        let topic = args
                            .get("topic")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let text = value
                            .get("text")
                            .and_then(JsonValue::as_str)
                            .unwrap_or_default()
                            .to_string();
                        return Ok(text_output(&format!("{topic}: {text}")));
                    }
                    Ok(ToolReturned::Park(ToolPark::Sleep {
                        checkpoint: None,
                        until: None,
                        signals: Some(vec![done_key("done")]),
                    }))
                })
            },
        ),
        ToolReplay::Safe,
        None,
    )
}

/// The nested calls of the root conversation that are parked, by call ID.
async fn parked_nested(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    root: rpi_durable::ids::ConversationId,
    count: usize,
) -> BTreeMap<String, TaskId> {
    let parked: Arc<Mutex<BTreeMap<String, TaskId>>> = Arc::new(Mutex::new(BTreeMap::new()));
    wait_for(|| {
        let parked = Arc::clone(&parked);
        let harness = Arc::clone(harness);
        async move {
            let live = live_state(&harness, &root).await;
            let found: BTreeMap<String, TaskId> = live
                .nested_tools
                .unwrap_or_default()
                .into_iter()
                .filter(|slot| {
                    slot.progress.status == rpi_durable::harness::ToolSlotStatus::Sleeping
                })
                .map(|slot| (slot.progress.call_id, slot.task_id))
                .collect();
            let size = found.len();
            *parked.lock().unwrap() = found;
            size == count
        }
    })
    .await;
    parked.lock().unwrap().clone()
}

/// A scripted tool call to `name` with `topic`, then `done`.
fn call_with_topic(name: &str, topic: &str) -> rpi_ai::models::Models {
    test_models(vec![
        generation_support::Script::Message(tool_call_message(name, topic)),
        generation_support::Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
    ])
}

fn tool_call_message(name: &str, topic: &str) -> rpi_ai::types::AssistantMessage {
    let mut value = serde_json::json!({
        "role": "assistant",
        "content": [],
        "api": "openai",
        "provider": "test",
        "model": "test-model",
        "usage": {
            "input": 3, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 5,
            "cost": { "input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0 }
        },
        "stopReason": "toolUse",
        "timestamp": 1
    });
    value["content"] = serde_json::json!([
        { "type": "toolCall", "id": "c1", "name": name, "arguments": { "topic": topic } }
    ]);
    serde_json::from_value(value).expect("assistant message")
}

// ---------------------------------------------------------------------------
// nested calls without waiting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn nested_calls_without_waiting_park_on_their_handles_with_policy_any_and_collect_the_results_by_key_across_wakes()
 {
    let wakes = Arc::new(Mutex::new(Vec::new()));
    let both = {
        let wakes = Arc::clone(&wakes);
        tool(
            "both",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let wakes = Arc::clone(&wakes);
                    Box::pin(async move {
                        wakes.lock().unwrap().push(api.wake().cloned());
                        let a = api
                            .start_tool(
                                "research",
                                serde_json::json!({ "topic": "x" })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                ctx,
                                rpi_durable::harness::NestedCallOptions {
                                    key: Some("a".to_string()),
                                    progress: None,
                                    namespace: None,
                                },
                            )
                            .await
                            .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        let b = api
                            .start_tool(
                                "research",
                                serde_json::json!({ "topic": "y" })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                ctx,
                                rpi_durable::harness::NestedCallOptions {
                                    key: Some("b".to_string()),
                                    progress: None,
                                    namespace: None,
                                },
                            )
                            .await
                            .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        let mut done: Vec<TaskId> = api
                            .checkpoint()
                            .and_then(|checkpoint| checkpoint.get("done"))
                            .and_then(JsonValue::as_array)
                            .map(|done| {
                                done.iter()
                                    .filter_map(|id| {
                                        id.as_u64().map(rpi_durable::ids::id_from_number)
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(WakeReason::Tasks { ended }) = api.wake() {
                            done.extend(ended.iter().copied());
                        }
                        let open: Vec<TaskId> = [a.task_id, b.task_id]
                            .into_iter()
                            .filter(|id| !done.contains(id))
                            .collect();
                        if !open.is_empty() {
                            return Ok(ToolReturned::Park(ToolPark::Wait {
                                checkpoint: Some(serde_json::json!({
                                    "done": done.iter().map(|id| id.get()).collect::<Vec<_>>()
                                })),
                                on: open,
                                policy: rpi_durable::types::JoinPolicy::Any,
                            }));
                        }
                        let (ra, rb) = tokio::join!(a.result(ctx), b.result(ctx));
                        let ra = ra.map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        let rb = rb.map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        let text = format!(
                            "{} + {}",
                            ra.structured_output
                                .as_ref()
                                .map(|value| match value {
                                    JsonValue::String(text) => text.clone(),
                                    other => other.to_string(),
                                })
                                .unwrap_or_default(),
                            rb.structured_output
                                .as_ref()
                                .map(|value| match value {
                                    JsonValue::String(text) => text.clone(),
                                    other => other.to_string(),
                                })
                                .unwrap_or_default()
                        );
                        Ok(text_output(&text))
                    })
                },
            ),
            ToolReplay::Safe,
            None,
        )
    };
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        vec![extension("test", vec![research(), both])],
        None,
        call_with_topic("both", ""),
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let parked = parked_nested(&opened.harness, conversation.id(), 2).await;
    wait_for(|| async { !opened.harness.wake().active }).await;
    opened
        .harness
        .signal(
            parked["c1/b"],
            &DONE_SIGNAL,
            "done",
            &done("bee"),
            &context(),
        )
        .await
        .unwrap();
    wait_for(|| async {
        slot_status(&opened.harness, conversation.id()).await
            == Some(rpi_durable::harness::ToolSlotStatus::Waiting)
    })
    .await;
    opened
        .harness
        .signal(
            parked["c1/a"],
            &DONE_SIGNAL,
            "done",
            &done("ay"),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        text(&results(&entries(&conversation).await)[0]),
        "x: ay + y: bee"
    );
    assert_eq!(
        *wakes.lock().unwrap(),
        vec![
            None,
            Some(WakeReason::Tasks {
                ended: vec![parked["c1/b"]]
            }),
            Some(WakeReason::Tasks {
                ended: vec![parked["c1/a"]]
            }),
        ]
    );
    opened.harness.close(&context()).await.unwrap();
}

async fn slot_status(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    root: rpi_durable::ids::ConversationId,
) -> Option<rpi_durable::harness::ToolSlotStatus> {
    live_state(harness, &root)
        .await
        .tools
        .and_then(|slots| slots.into_iter().next())
        .map(|slot| slot.progress.status)
}

/// Completes at once.
struct IdleTask;

#[async_trait]
impl TaskDefinition for IdleTask {
    fn name(&self) -> &str {
        "test.idle"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "run" })
    }
    async fn run_phase(
        &self,
        _phase: &str,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Completed {
                                result: JsonValue::Null,
                            },
                        }))
                    })
                }),
                context,
            )
            .await
    }
    async fn abort(
        &self,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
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
async fn nested_calls_and_tasks_need_explicit_keys_after_a_wake() {
    let errors = Arc::new(Mutex::new(Vec::new()));
    let woken = {
        let errors = Arc::clone(&errors);
        tool(
            "woken",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let errors = Arc::clone(&errors);
                    Box::pin(async move {
                        if api.wake().is_none() {
                            return Ok(ToolReturned::Park(ToolPark::Sleep {
                                checkpoint: None,
                                until: Some(0.0),
                                signals: None,
                            }));
                        }
                        if let Err(error) = api
                            .start_tool(
                                "research",
                                JsonObject::new(),
                                ctx,
                                rpi_durable::harness::NestedCallOptions::default(),
                            )
                            .await
                        {
                            errors.lock().unwrap().push(error.to_string());
                        }
                        if let Err(error) = api
                            .create_task(
                                Arc::new(IdleTask),
                                JsonValue::Null,
                                rpi_durable::session::TaskOwnership::Task(api.task_id()),
                                false,
                                None,
                                None,
                                ctx,
                            )
                            .await
                        {
                            errors.lock().unwrap().push(error.to_string());
                        }
                        Ok(empty_result())
                    })
                },
            ),
            ToolReplay::Unsafe,
            None,
        )
    };
    let mut test = extension("test", vec![research(), woken]);
    test.tasks = vec![Arc::new(IdleTask) as AnyTask];
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        vec![test],
        None,
        call_with_topic("woken", ""),
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    submit_input(&conversation, "go")
        .await
        .wait(&context())
        .await
        .unwrap();
    assert_eq!(
        *errors.lock().unwrap(),
        vec![
            "Tool call c1 needs explicit keys after a wake".to_string(),
            "Tool call c1 needs explicit keys after a wake".to_string(),
        ]
    );
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// tasks created under a key
// ---------------------------------------------------------------------------

/// Completes at once; its input is `{ n }`.
struct KeyedTask;

#[async_trait]
impl TaskDefinition for KeyedTask {
    fn name(&self) -> &str {
        "test.keyed"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "run" })
    }
    async fn run_phase(
        &self,
        _phase: &str,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Completed {
                                result: JsonValue::Null,
                            },
                        }))
                    })
                }),
                context,
            )
            .await
    }
    async fn abort(
        &self,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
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
async fn tasks_created_under_a_key_return_the_task_the_key_names_and_refuse_another_kind_other_input_or_a_nested_calls_key()
 {
    let seen: Arc<Mutex<Vec<Result<TaskId, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let keyed = {
        let seen = Arc::clone(&seen);
        tool(
            "keyed",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let seen = Arc::clone(&seen);
                    Box::pin(async move {
                        let own = rpi_durable::session::TaskOwnership::Task(api.task_id());
                        let attempt =
                            |result: Result<TaskId, rpi_durable::session::SessionError>| {
                                seen.lock()
                                    .unwrap()
                                    .push(result.map_err(|error| error.to_string()));
                            };
                        attempt(
                            api.create_task(
                                Arc::new(KeyedTask),
                                serde_json::json!({ "n": 1 }),
                                own,
                                false,
                                None,
                                Some("k".to_string()),
                                ctx,
                            )
                            .await,
                        );
                        attempt(
                            api.create_task(
                                Arc::new(KeyedTask),
                                serde_json::json!({ "n": 1 }),
                                own,
                                false,
                                None,
                                Some("k".to_string()),
                                ctx,
                            )
                            .await,
                        );
                        attempt(
                            api.create_task(
                                Arc::new(KeyedTask),
                                serde_json::json!({ "n": 2 }),
                                own,
                                false,
                                None,
                                Some("k".to_string()),
                                ctx,
                            )
                            .await,
                        );
                        api.start_tool(
                            "research",
                            serde_json::json!({ "topic": "x" })
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            ctx,
                            rpi_durable::harness::NestedCallOptions {
                                key: Some("n".to_string()),
                                progress: None,
                                namespace: None,
                            },
                        )
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        attempt(
                            api.create_task(
                                Arc::new(KeyedTask),
                                serde_json::json!({ "n": 1 }),
                                own,
                                false,
                                None,
                                Some("n".to_string()),
                                ctx,
                            )
                            .await,
                        );
                        if let Err(error) = api
                            .start_tool(
                                "research",
                                serde_json::json!({ "topic": "x" })
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                ctx,
                                rpi_durable::harness::NestedCallOptions {
                                    key: Some("k".to_string()),
                                    progress: None,
                                    namespace: None,
                                },
                            )
                            .await
                        {
                            seen.lock().unwrap().push(Err(error.to_string()));
                        }
                        Ok(empty_result())
                    })
                },
            ),
            ToolReplay::Unsafe,
            None,
        )
    };
    let mut test = extension("test", vec![research(), keyed]);
    test.tasks = vec![Arc::new(KeyedTask) as AnyTask];
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        vec![test],
        None,
        call_with_topic("keyed", ""),
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    submit_input(&conversation, "go")
        .await
        .wait(&context())
        .await
        .unwrap();
    let seen = seen.lock().unwrap().clone();
    let (first, again, refused) = (&seen[0], &seen[1], &seen[2..]);
    let first = first.as_ref().expect("created").get();
    assert_eq!(again.as_ref().expect("returned the same task").get(), first);
    assert_eq!(
        refused
            .iter()
            .map(|entry| entry.as_ref().expect_err("refused").clone())
            .collect::<Vec<_>>(),
        vec![
            "Key k of tool call c1 was already used for another call or task".to_string(),
            "Key n of tool call c1 was already used for another call or task".to_string(),
            "Nested call c1/k was already made with another tool or other arguments".to_string(),
        ]
    );
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// children after a restart
// ---------------------------------------------------------------------------

async fn open_sqlite(path: &std::path::Path) -> Arc<dyn Storage> {
    Arc::new(
        rpi_durable::storage::open_node_sqlite_storage(
            path.to_str().expect("utf-8 temp path"),
            rpi_durable::storage::NodeSqliteStorageOptions::default(),
        )
        .await
        .expect("sqlite storage"),
    )
}

#[tokio::test]
async fn a_restart_keeps_the_children_of_a_parked_replay_unsafe_call() {
    let dir = temp_dir("children-keep");
    let path = dir.join("session.sqlite");
    let unsafe_tool = tool(
        "unsafe",
        execute_fn(
            move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                Box::pin(async move {
                    let nested = api
                        .start_tool(
                            "research",
                            serde_json::json!({ "topic": "x" })
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            ctx,
                            rpi_durable::harness::NestedCallOptions {
                                key: Some("a".to_string()),
                                progress: None,
                                namespace: None,
                            },
                        )
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                    if api.wake().is_none() {
                        return Ok(ToolReturned::Park(ToolPark::Wait {
                            checkpoint: None,
                            on: vec![nested.task_id],
                            policy: rpi_durable::types::JoinPolicy::AllSettled,
                        }));
                    }
                    let result = nested
                        .result(ctx)
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                    Ok(text_output(
                        &result
                            .structured_output
                            .as_ref()
                            .map(|value| match value {
                                JsonValue::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default(),
                    ))
                })
            },
        ),
        ToolReplay::Unsafe,
        None,
    );
    let setup = || vec![extension("test", vec![research(), unsafe_tool.clone()])];
    let first = generation_support::open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        call_with_topic("unsafe", ""),
    )
    .await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let parked = parked_nested(&first.harness, conversation.id(), 1).await;
    first.harness.close(&context()).await.unwrap();
    let second =
        generation_support::open_with_storage(open_sqlite(&path).await, setup(), None, done_only())
            .await;
    second.harness.resume().unwrap();
    let child = parked["c1/a"];
    wait_for(|| async { !second.harness.wake().active }).await;
    // Not abandoned: its owner was parked, not cut off while running.
    let record = second
        .harness
        .get_task(child, &context())
        .await
        .unwrap()
        .expect("child");
    assert!(!record.abort_requested);
    second
        .harness
        .signal(child, &DONE_SIGNAL, "done", &done("kept"), &context())
        .await
        .unwrap();
    let submission = second
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let conversation: Arc<dyn rpi_durable::harness::Conversation> = second
        .harness
        .conversation(conversation.id(), &context())
        .await
        .unwrap()
        .expect("conversation");
    assert_eq!(text(&results(&entries(&conversation).await)[0]), "x: kept");
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Records the diagnostics of every nested call's result.
struct NestedDiagnostics(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl ToolHooks for NestedDiagnostics {
    async fn before_tool(
        &self,
        _call: &ToolHookCall,
        _api: &dyn rpi_durable::harness::HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::BeforeToolResult> {
        None
    }

    async fn after_tool(
        &self,
        call: &ToolHookCall,
        result: rpi_durable::harness::ToolExecutionResult,
        _api: &dyn rpi_durable::harness::HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::ToolExecutionResult> {
        if call.parent.is_some() {
            self.0.lock().unwrap().extend(
                result
                    .diagnostics
                    .iter()
                    .flatten()
                    .map(|diagnostic| diagnostic.message.clone()),
            );
        }
        None
    }
}

#[tokio::test]
async fn a_restart_abandons_the_parked_children_of_a_replay_unsafe_call_cut_off_while_it_ran() {
    let dir = temp_dir("children-abandon");
    let path = dir.join("session.sqlite");
    let nested_results = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let unsafe_tool = {
        let started = Arc::clone(&started);
        tool(
            "unsafe",
            execute_fn(
                move |_args: JsonObject, api: &dyn ToolExecutionApi, ctx: &Context| {
                    let started = Arc::clone(&started);
                    Box::pin(async move {
                        api.start_tool(
                            "research",
                            serde_json::json!({ "topic": "x" })
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            ctx,
                            rpi_durable::harness::NestedCallOptions {
                                key: Some("a".to_string()),
                                progress: None,
                                namespace: None,
                            },
                        )
                        .await
                        .map_err(|error| -> ToolExecuteError { Box::new(error) })?;
                        started.notify_one();
                        let signal = ctx.abort_signal().expect("bound signal");
                        signal.cancelled().await;
                        Err(SessionCancelled.into())
                    })
                },
            ),
            ToolReplay::Unsafe,
            None,
        )
    };
    let setup = || {
        vec![
            extension("test", vec![research(), unsafe_tool.clone()]),
            Extension {
                name: "hooks".to_string(),
                hooks: vec![hook(
                    &ToolTask,
                    HookHandlers::Tool(Arc::new(NestedDiagnostics(Arc::clone(&nested_results)))),
                )],
                ..Extension::default()
            },
        ]
    };
    let crashed = generation_support::open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        call_with_topic("unsafe", ""),
    )
    .await;
    crashed.harness.resume().unwrap();
    let conversation = root_ready(&crashed.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    started.notified().await;
    let parked = parked_nested(&crashed.harness, conversation.id(), 1).await;
    // The process dies here: another one opens the same database.
    let next =
        generation_support::open_with_storage(open_sqlite(&path).await, setup(), None, done_only())
            .await;
    next.harness.resume().unwrap();
    let submission = next
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let child = next
        .harness
        .wait_for_task(parked["c1/a"], &context())
        .await
        .unwrap();
    assert_eq!(child.record.abort_reason.as_deref(), Some("restart"));
    assert!(matches!(
        child.record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Aborted { .. }
        }
    ));
    assert_eq!(
        *nested_results.lock().unwrap(),
        vec!["Tool research was parked: its caller ended with a restart".to_string()]
    );
    let live = live_state(&next.harness, &conversation.id()).await;
    assert!(live.nested_tools.is_none());
    next.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// submissions that notify a task
// ---------------------------------------------------------------------------

/// Sleeps on `SubmissionSettled` under `settled`, then completes with the
/// settled record's status.
struct WaiterTask;

#[async_trait]
impl TaskDefinition for WaiterTask {
    fn name(&self) -> &str {
        "test.waiter"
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
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        match phase {
            "sleep" => {
                runtime
                    .commit(
                        Arc::new(|_tx, _current| {
                            Box::pin(async move {
                                Ok(Some(NextTaskState::Sleeping {
                                    checkpoint: serde_json::json!({ "phase": "woke" }),
                                    until: None,
                                    signals: Some(vec![SubmissionSettled.key("settled").unwrap()]),
                                }))
                            })
                        }),
                        context,
                    )
                    .await
            }
            _ => {
                let state = runtime
                    .read_signal(&SubmissionSettled, "settled", context)
                    .await?;
                let status = match state {
                    Some(rpi_durable::SignalState::Value { value }) => {
                        value.get("status").cloned().unwrap_or(JsonValue::Null)
                    }
                    _ => JsonValue::Null,
                };
                runtime
                    .commit(
                        Arc::new(move |_tx, _current| {
                            let status = status.clone();
                            Box::pin(async move {
                                Ok(Some(NextTaskState::Terminal {
                                    outcome: TaskOutcome::Completed { result: status },
                                }))
                            })
                        }),
                        context,
                    )
                    .await
            }
        }
    }
    async fn abort(
        &self,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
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

async fn create_waiter(harness: &Arc<rpi_durable::harness::HarnessImpl>) -> TaskId {
    let conversation = root_ready(harness).await;
    let conversation_id = conversation.id();
    let kind = WaiterTask.name().to_string();
    let checkpoint = WaiterTask.initial();
    let change = rpi_durable::session::commit_fn(move |tx| {
        let kind = kind.clone();
        let checkpoint = checkpoint.clone();
        Box::pin(async move {
            tx.create_task(rpi_durable::session::TaskCreate {
                kind,
                version: 1,
                input: JsonValue::Null,
                checkpoint,
                ownership: rpi_durable::session::TaskOwnership::Conversation(conversation_id),
                conversation_id: Some(conversation_id),
                background: false,
                abandon_on_restart: false,
                trace: Default::default(),
                links: Vec::new(),
            })
            .await
        })
    });
    harness
        .session()
        .commit_with(change, &context(), None)
        .await
        .expect("create waiter")
}

fn input_notifying(waiter: TaskId, key: &str) -> rpi_durable::harness::SubmissionDraft {
    rpi_durable::harness::SubmissionDraft::Input(rpi_durable::harness::InputSubmissionDraft {
        request_id: None,
        notify: Some(rpi_durable::types::SubmissionNotify {
            task_id: waiter,
            key: key.to_string(),
        }),
        content: rpi_ai::types::UserContent::Text("go".to_string()),
        when_busy: None,
        when_idle: None,
        entry: None,
        on_abort: None,
    })
}

#[tokio::test]
async fn a_submission_delivers_submission_settled_in_the_commit_that_settles_it() {
    let mut test = extension("test", Vec::new());
    test.tasks = vec![Arc::new(WaiterTask) as AnyTask];
    let gate = Arc::new(tokio::sync::Notify::new());
    let models = test_models(vec![generation_support::Script::GatedMessage {
        message: text_message("answer", rpi_ai::types::StopReason::Stop),
        gate: Arc::clone(&gate),
    }]);
    let storage = Arc::new(ControlledStorage::new());
    let opened = generation_support::open_with_storage(
        Arc::clone(&storage) as Arc<dyn Storage>,
        vec![test],
        None,
        models,
    )
    .await;
    opened.harness.resume().unwrap();
    let waiter = create_waiter(&opened.harness).await;
    wait_for(|| async {
        opened
            .harness
            .get_task(waiter, &context())
            .await
            .unwrap()
            .is_some_and(|record| record.status() == rpi_durable::types::TaskStatus::Sleeping)
    })
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = conversation
        .submit(input_notifying(waiter, "settled"), &context())
        .await
        .unwrap();
    let submission_id = submission.id();
    gate.notify_one();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    let settled = opened
        .harness
        .wait_for_task(waiter, &context())
        .await
        .unwrap();
    assert_eq!(
        settled.result,
        JsonValue::String("done".to_string()),
        "{:?}",
        settled.record.state
    );
    // One batch settles the submission and stores the signal in the waiter.
    let settling = {
        let commits = storage.commits.lock().unwrap();
        commits
            .iter()
            .find(|batch| {
                batch.iter().any(|write| {
                    matches!(
                        write,
                        rpi_durable::types::StorageWrite::Submission { value }
                            if value.id() == submission_id && value.status() == "done"
                    )
                })
            })
            .expect("settling batch")
            .clone()
    };
    let signalled = settling.iter().find_map(|write| match write {
        rpi_durable::types::StorageWrite::Task { value } if value.id == waiter => {
            value.memos.clone()
        }
        _ => None,
    });
    let memo = signalled
        .as_ref()
        .and_then(|memos| memos.get("pi.signal.pi.submission-settled/settled"))
        .cloned()
        .expect("the waiter's memo");
    assert_eq!(memo["version"], serde_json::json!(1));
    assert_eq!(memo["value"]["type"], serde_json::json!("input"));
    assert_eq!(memo["value"]["status"], serde_json::json!("done"));
    assert_eq!(memo["value"]["id"], serde_json::json!(submission_id.get()));
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_submission_created_settled_before_the_task_ran_delivers_and_the_task_wakes_at_once() {
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        None,
        test_models(Vec::new()),
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    // Blocked until its definition is installed, so it has not run when the
    // write settles at its admission.
    let waiter = create_waiter(&opened.harness).await;
    let write = conversation
        .submit(
            rpi_durable::harness::SubmissionDraft::Write(
                rpi_durable::harness::WriteSubmissionDraft {
                    request_id: None,
                    notify: Some(rpi_durable::types::SubmissionNotify {
                        task_id: waiter,
                        key: "settled".to_string(),
                    }),
                    entry: {
                        let mut draft = rpi_durable::session::EntryDraft::new("test.note");
                        draft.data = Some(serde_json::json!("hi"));
                        draft
                    },
                },
            ),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(write.status(&context()).await.unwrap().status(), "done");
    assert!(
        opened
            .harness
            .get_task(waiter, &context())
            .await
            .unwrap()
            .unwrap()
            .started_at
            .is_none()
    );
    let mut test = extension("test", Vec::new());
    test.tasks = vec![Arc::new(WaiterTask) as AnyTask];
    rpi_durable::harness::Registry::install(opened.registry.as_ref(), test).unwrap();
    let settled = opened
        .harness
        .wait_for_task(waiter, &context())
        .await
        .unwrap();
    assert_eq!(settled.result, JsonValue::String("done".to_string()));
    opened.harness.close(&context()).await.unwrap();
}

/// Sleeps on `SubmissionSettled` under `one` and `two`, then completes.
struct TwoKeysTask;

#[async_trait]
impl TaskDefinition for TwoKeysTask {
    fn name(&self) -> &str {
        "test.two-keys"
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
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let next = match phase {
            "sleep" => NextTaskState::Sleeping {
                checkpoint: serde_json::json!({ "phase": "woke" }),
                until: None,
                signals: Some(vec![
                    SubmissionSettled.key("one").unwrap(),
                    SubmissionSettled.key("two").unwrap(),
                ]),
            },
            _ => NextTaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: JsonValue::Null,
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
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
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

async fn create_task_of(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    definition: &dyn TaskDefinition,
) -> TaskId {
    let conversation = root_ready(harness).await;
    let conversation_id = conversation.id();
    let kind = definition.name().to_string();
    let checkpoint = definition.initial();
    let change = rpi_durable::session::commit_fn(move |tx| {
        let kind = kind.clone();
        let checkpoint = checkpoint.clone();
        Box::pin(async move {
            tx.create_task(rpi_durable::session::TaskCreate {
                kind,
                version: 1,
                input: JsonValue::Null,
                checkpoint,
                ownership: rpi_durable::session::TaskOwnership::Conversation(conversation_id),
                conversation_id: Some(conversation_id),
                background: false,
                abandon_on_restart: false,
                trace: Default::default(),
                links: Vec::new(),
            })
            .await
        })
    });
    harness
        .session()
        .commit_with(change, &context(), None)
        .await
        .expect("create task")
}

#[tokio::test]
async fn two_queued_writes_placed_together_signal_one_task_under_two_keys_in_one_commit() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let models = test_models(vec![generation_support::Script::GatedMessage {
        message: text_message("answer", rpi_ai::types::StopReason::Stop),
        gate: Arc::clone(&gate),
    }]);
    let storage = Arc::new(ControlledStorage::new());
    let mut test = extension("test", Vec::new());
    test.tasks = vec![Arc::new(TwoKeysTask) as AnyTask];
    let opened = generation_support::open_with_storage(
        Arc::clone(&storage) as Arc<dyn Storage>,
        vec![test],
        None,
        models,
    )
    .await;
    opened.harness.resume().unwrap();
    let waiter = create_task_of(&opened.harness, &TwoKeysTask).await;
    wait_for(|| async {
        opened
            .harness
            .get_task(waiter, &context())
            .await
            .unwrap()
            .is_some_and(|record| record.status() == rpi_durable::types::TaskStatus::Sleeping)
    })
    .await;
    let conversation = root_ready(&opened.harness).await;
    // Busy: the writes, which the model sees, queue until the run's final
    // boundary places both.
    let run = submit_input(&conversation, "go").await;
    let note = |key: &'static str| {
        rpi_durable::harness::SubmissionDraft::Write(rpi_durable::harness::WriteSubmissionDraft {
            request_id: None,
            notify: Some(rpi_durable::types::SubmissionNotify {
                task_id: waiter,
                key: key.to_string(),
            }),
            entry: {
                let mut draft = rpi_durable::session::EntryDraft::new("test.note");
                draft.model = Some(vec![rpi_ai::types::Message::User(
                    rpi_ai::types::UserMessage {
                        role: rpi_ai::types::UserRole::User,
                        content: rpi_ai::types::UserContent::Text(key.to_string()),
                        timestamp: 0,
                    },
                )]);
                draft
            },
        })
    };
    let one = conversation.submit(note("one"), &context()).await.unwrap();
    let two = conversation.submit(note("two"), &context()).await.unwrap();
    gate.notify_one();
    run.wait(&context()).await.unwrap();
    assert_eq!(
        [
            one.wait(&context()).await.unwrap().status(),
            two.wait(&context()).await.unwrap().status()
        ],
        ["done", "done"]
    );
    let two_id = two.id();
    let one_id = one.id();
    let placing = {
        let commits = storage.commits.lock().unwrap();
        commits
            .iter()
            .find(|batch| {
                batch.iter().any(|write| {
                    matches!(
                        write,
                        rpi_durable::types::StorageWrite::Submission { value }
                            if value.id() == two_id && value.status() == "done"
                    )
                })
            })
            .expect("placing batch")
            .clone()
    };
    // Both placed in this batch, and the waiter written once: one transaction
    // composed both deliveries.
    assert!(placing.iter().any(|write| {
        matches!(
            write,
            rpi_durable::types::StorageWrite::Submission { value }
                if value.id() == one_id && value.status() == "done"
        )
    }));
    let writes: Vec<&rpi_durable::types::TaskRecord> = placing
        .iter()
        .filter_map(|write| match write {
            rpi_durable::types::StorageWrite::Task { value } if value.id == waiter => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(writes.len(), 1);
    let mut memos: Vec<&String> = writes[0].memos.as_ref().expect("memos").keys().collect();
    memos.sort();
    assert_eq!(
        memos.iter().map(|key| key.as_str()).collect::<Vec<_>>(),
        vec![
            "pi.signal.pi.submission-settled/one",
            "pi.signal.pi.submission-settled/two"
        ]
    );
    opened
        .harness
        .wait_for_task(waiter, &context())
        .await
        .unwrap();
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_delivery_of_submission_settled_that_is_no_settled_record_is_refused() {
    let mut test = extension("test", Vec::new());
    test.tasks = vec![Arc::new(WaiterTask) as AnyTask];
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        vec![test],
        None,
        test_models(Vec::new()),
    )
    .await;
    opened.harness.resume().unwrap();
    let waiter = create_waiter(&opened.harness).await;
    let token = &*SubmissionSettled;
    assert_eq!(
        opened
            .harness
            .signal(waiter, token, "settled", &serde_json::json!(17), &context())
            .await
            .unwrap(),
        rpi_durable::SignalResult::Invalid
    );
    // A done input without its entry and answer is no settled record either.
    let partial =
        serde_json::json!({ "id": 2, "conversationId": 1, "type": "input", "status": "done" });
    assert_eq!(
        opened
            .harness
            .signal(waiter, token, "settled", &partial, &context())
            .await
            .unwrap(),
        rpi_durable::SignalResult::Invalid
    );
    let bad_entry = serde_json::json!({ "id": 2, "conversationId": 1, "type": "input", "status": "unanswered", "reason": "x", "entry": "e1" });
    assert_eq!(
        opened
            .harness
            .signal(waiter, token, "settled", &bad_entry, &context())
            .await
            .unwrap(),
        rpi_durable::SignalResult::Invalid
    );
    opened.harness.abort_task(waiter, &context()).await.unwrap();
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_submission_settles_without_failing_when_the_task_to_notify_is_gone() {
    let opened = generation_support::open_with_storage(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        None,
        test_models(vec![generation_support::Script::Message(text_message(
            "answer",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    opened.harness.resume().unwrap();
    let conversation = root_ready(&opened.harness).await;
    let submission = conversation
        .submit(
            input_notifying(rpi_durable::ids::id_from_number::<Task>(999_999), "settled"),
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    opened.harness.close(&context()).await.unwrap();
}

#[test]
fn keeps_children_reads_the_tool_checkpoint_phase() {
    use rpi_durable::harness::{ToolCheckpoint, ToolTask, keeps_children};
    let record = |checkpoint: Option<ToolCheckpoint>| rpi_durable::types::TaskRecord {
        id: rpi_durable::ids::id_from_number::<Task>(1),
        conversation_id: rpi_durable::ids::id_from_number(1),
        kind: ToolTask.name().to_string(),
        version: 4,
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
        state: match checkpoint {
            Some(checkpoint) => TaskState::Waiting {
                checkpoint: serde_json::to_value(checkpoint).unwrap(),
                on: Vec::new(),
                policy: rpi_durable::types::JoinPolicy::AllSettled,
            },
            None => TaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: JsonValue::Null,
                },
            },
        },
        memos: None,
    };
    assert!(keeps_children(&record(Some(ToolCheckpoint::Call))));
    assert!(keeps_children(&record(Some(ToolCheckpoint::Parked {
        arguments: JsonObject::new(),
        replay: "unsafe".to_string(),
        checkpoint: None,
        tool: None,
    }))));
    assert!(!keeps_children(&record(Some(ToolCheckpoint::Execute {
        arguments: JsonObject::new(),
        replay: "unsafe".to_string(),
        wake: None,
        checkpoint: None,
        tool: None,
    }))));
    assert!(!keeps_children(&record(None)));
    let mut other = record(Some(ToolCheckpoint::Call));
    other.kind = "test.other".to_string();
    assert!(!keeps_children(&other));
}
