//! Signals and the wakes of parked tasks: delivery results, sleeps on signals
//! and deadlines, `any` waits, kept wakes (port of
//! `packages/durable/test/harness-signals.test.ts` @ fb0fe823).

use super::scheduler_support;
use super::test_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::JsonValue;
use rpi_durable::harness::{
    AnyTask, Harness, HarnessImpl, NextTaskState, RunningTask, TaskDefinition, TaskInspectionState,
    TaskRuntime, WakeFn,
};
use rpi_durable::ids::{Conversation, TaskId, id_from_number};
use rpi_durable::session::{SessionError, SessionResult, TaskOwnership, commit_fn, create_session};
use rpi_durable::storage::MemoryStorage;
use rpi_durable::types::{Storage, StorageExt, TaskOutcome, TaskState, WakeReason};
use rpi_durable::{SignalDefinition, SignalState, define_signal};
use scheduler_support::{
    Opened, Spec, add_task, context, open_with_options, open_with_storage, root,
};
use test_support::{TempDir, cleanup_temp_dirs};

/// A JSONL storage under a temporary directory, for a real reopen.
async fn open_jsonl_storage(dir: &TempDir) -> Arc<dyn Storage> {
    let directory = dir.path_str();
    let fs: Arc<dyn rpi_durable::fs::FileSystem> =
        Arc::new(rpi_durable::fs::StdFileSystem::new(dir.path()));
    let storage = rpi_durable::storage::JsonlStorage::open(
        &directory,
        fs,
        rpi_durable::storage::JsonlStorageOptions {
            fsync: false,
            read_only: false,
        },
        &context(),
    )
    .await
    .expect("open jsonl storage");
    Arc::new(storage)
}

/// `test.answer`: `{ text: string }`.
static ANSWER: std::sync::LazyLock<rpi_durable::signals::SignalToken> =
    std::sync::LazyLock::new(|| {
        define_signal(SignalDefinition::new(
            "test.answer",
            1,
            serde_json::json!({
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } }
            }),
        ))
        .expect("valid definition")
    });

fn answer(text: &str) -> JsonValue {
    serde_json::json!({ "text": text })
}

/// Sleeps on `ANSWER` under `keys` (and `until`), then completes with its wake
/// and every key's state (`null`: none).
struct AskTask;

#[async_trait]
impl TaskDefinition for AskTask {
    fn name(&self) -> &str {
        "test.ask"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "ask" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let keys: Vec<String> = task
            .record
            .input
            .get("keys")
            .and_then(JsonValue::as_array)
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let until = task.record.input.get("until").and_then(JsonValue::as_f64);
        match phase {
            "ask" => {
                let signals: Vec<rpi_durable::signals::SignalKey> = keys
                    .iter()
                    .map(|key| ANSWER.key(key).expect("key"))
                    .collect();
                runtime
                    .commit(
                        Arc::new(move |_tx, _current| {
                            let signals = signals.clone();
                            Box::pin(async move {
                                Ok(Some(NextTaskState::Sleeping {
                                    checkpoint: serde_json::json!({ "phase": "answered" }),
                                    until,
                                    signals: Some(signals),
                                }))
                            })
                        }),
                        context,
                    )
                    .await
            }
            "answered" => {
                let mut states: Vec<JsonValue> = Vec::new();
                for key in &keys {
                    let state = runtime.read_signal(&ANSWER, key, context).await?;
                    states.push(match state {
                        Some(state) => serde_json::to_value(state).unwrap_or(JsonValue::Null),
                        None => JsonValue::Null,
                    });
                }
                let wake = task.wake().cloned();
                runtime
                    .commit(
                        Arc::new(move |_tx, _current| {
                            let states = states.clone();
                            let wake = wake.clone();
                            Box::pin(async move {
                                Ok(Some(completed(serde_json::json!({
                                    "wake": wake,
                                    "states": states,
                                }))))
                            })
                        }),
                        context,
                    )
                    .await
            }
            _ => Ok(()),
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

fn completed(result: JsonValue) -> NextTaskState {
    NextTaskState::Terminal {
        outcome: TaskOutcome::Completed { result },
    }
}

async fn start(harness: &Arc<HarnessImpl>, keys: &[&str], until: Option<f64>) -> TaskId {
    let conversation = root(harness).await;
    add_task(
        harness,
        conversation,
        spec(
            "test.ask",
            serde_json::json!({
                "keys": keys,
                "until": until,
            }),
            "ask",
        ),
    )
    .await
}

/// A conversation-owned task of `kind` with `input`, starting at `phase`.
fn spec(kind: &'static str, input: JsonValue, phase: &str) -> Spec {
    let mut spec = Spec::owned(kind, input);
    spec.checkpoint = serde_json::json!({ "phase": phase });
    spec
}

async fn status_of(harness: &Arc<HarnessImpl>, id: TaskId) -> String {
    harness
        .get_task(id, &context())
        .await
        .expect("task")
        .expect("present")
        .status()
        .as_str()
        .to_string()
}

async fn record_of(harness: &Arc<HarnessImpl>, id: TaskId) -> rpi_durable::types::TaskRecord {
    harness
        .get_task(id, &context())
        .await
        .expect("task")
        .expect("present")
}

/// Poll `condition` until it holds, for at most about 2.5 s.
async fn eventually<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..500 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition did not hold in time");
}

async fn settled(harness: &Arc<HarnessImpl>, id: TaskId) -> rpi_durable::types::TaskRecord {
    let settled = harness
        .wait_for_task(id, &context())
        .await
        .expect("settled");
    settled.record
}

fn outcome_result(record: &rpi_durable::types::TaskRecord) -> JsonValue {
    match &record.state {
        TaskState::Terminal {
            outcome: TaskOutcome::Completed { result },
        }
        | TaskState::Completing {
            outcome: TaskOutcome::Completed { result },
        } => result.clone(),
        _ => panic!("not completed: {:?}", record.state),
    }
}

async fn open(tasks: Vec<AnyTask>, now: Option<Arc<AtomicU64>>, on_wake: bool) -> Opened {
    open_with_storage_and_clock(Arc::new(MemoryStorage::new()), tasks, now, on_wake).await
}

async fn open_with_storage_and_clock(
    storage: Arc<dyn Storage>,
    tasks: Vec<AnyTask>,
    now: Option<Arc<AtomicU64>>,
    on_wake: bool,
) -> Opened {
    open_with_options(storage, tasks, move |options| {
        if let Some(clock) = now {
            options.now = Some(Arc::new(move || clock.load(Ordering::SeqCst) as f64));
        }
        if on_wake {
            options.on_wake = Some(Arc::new(|_| {}) as WakeFn);
        }
        options.on_report = Some(Arc::new(|report| eprintln!("report: {report}")));
    })
    .await
}

// ---------------------------------------------------------------------------
// delivery
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delivery_answers_not_found_invalid_delivered_duplicate_and_closed() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], None).await;
    let missing: TaskId = id_from_number(999_999);
    assert_eq!(
        harness
            .signal(missing, &ANSWER, "a", &answer("x"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::NotFound
    );
    assert_eq!(
        harness
            .signal(
                id,
                &ANSWER,
                "a",
                &serde_json::json!({ "text": 1 }),
                &context()
            )
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Invalid
    );
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("yes"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("again"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Duplicate
    );
    let record = settled(harness, id).await;
    assert_eq!(record.status().as_str(), "terminal");
    assert_eq!(
        harness
            .signal(id, &ANSWER, "b", &answer("late"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Closed
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn delivery_answers_closed_for_an_abort_marked_task() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], None).await;
    harness.abort_task(id, &context()).await.unwrap();
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("yes"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Closed
    );
    harness.close(&context()).await.unwrap();
}

/// Upstream "reads the task, so it throws ReadAfterWrite after a table write":
/// the second delivery in one commit reads the task after the first one's
/// write.
#[tokio::test]
async fn a_signal_reads_the_task_so_it_throws_read_after_write_after_a_table_write() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], None).await;
    let second = harness
        .session()
        .commit_with(
            commit_fn(move |tx| {
                Box::pin(async move {
                    tx.signal(id, &ANSWER, "a", &answer("one"), tx.now())
                        .await?;
                    tx.signal(id, &ANSWER, "b", &answer("two"), tx.now())
                        .await?;
                    Ok(())
                })
            }),
            &context(),
            None,
        )
        .await;
    assert!(
        matches!(
            second,
            Err(SessionError::Storage(
                rpi_durable::StorageError::ReadAfterWrite("signal")
            ))
        ),
        "{second:?}"
    );
    // The commit stored nothing: the task still waits for its value.
    assert_eq!(status_of(harness, id).await, "pending");
    harness
        .signal(id, &ANSWER, "a", &answer("one"), &context())
        .await
        .unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record)["states"],
        serde_json::json!([{ "kind": "value", "value": { "text": "one" } }])
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn deliveries_of_one_task_decide_against_each_other() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a", "b"], None).await;
    // Upstream starts three deliveries together in one commit (`Promise.all`),
    // where the second to `a` finds the first staged and answers `duplicate`.
    // A `Transaction` is exclusive (`&mut`), so two deliveries cannot run
    // side by side in one commit here [N/A-lang]; the port delivers in
    // sequence, and a delivery awaited after another reads the task after a
    // write and is refused (`ReadAfterWrite`, the next test).
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("first"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("second"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Duplicate
    );
    assert_eq!(
        harness
            .signal(id, &ANSWER, "b", &answer("bee"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record),
        serde_json::json!({
            "wake": { "reason": "signal", "signal": "test.answer", "key": "a" },
            "states": [
                { "kind": "value", "value": { "text": "first" } },
                { "kind": "value", "value": { "text": "bee" } },
            ],
        })
    );
    harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// sleeping on signals
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_value_delivered_before_the_sleep_is_kept_and_wakes_it_at_once() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], None).await;
    // Not running yet: the value waits in the task.
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("early"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    let record = settled(harness, id).await;
    assert_eq!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed {
                result: serde_json::json!({
                    "wake": { "reason": "signal", "signal": "test.answer", "key": "a" },
                    "states": [{ "kind": "value", "value": { "text": "early" } }],
                }),
            },
        }
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_sleep_on_signals_holds_no_invocation_and_wakes_on_the_first_listed_key_holding_a_value()
{
    let opened = open(vec![Arc::new(AskTask)], None, true).await;
    let harness = &opened.harness;
    let id = start(harness, &["a", "b"], None).await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    eventually(|| async { !harness.wake().active }).await;
    // Without `until` there is no deadline to wake for.
    assert!(!harness.wake().active);
    assert_eq!(harness.wake().at, None);
    let inspection = harness.inspect(&context()).await.unwrap();
    assert!(matches!(
        inspection
            .tasks
            .iter()
            .find(|task| task.record.id == id)
            .map(|task| &task.state),
        Some(TaskInspectionState::Sleeping { until: None })
    ));
    assert_eq!(
        harness
            .signal(id, &ANSWER, "b", &answer("bee"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record),
        serde_json::json!({
            "wake": { "reason": "signal", "signal": "test.answer", "key": "b" },
            "states": [null, { "kind": "value", "value": { "text": "bee" } }],
        })
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_sleep_on_signals_expires_its_keys_at_the_deadline_so_a_late_delivery_is_closed() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let opened = open(vec![Arc::new(AskTask)], Some(Arc::clone(&clock)), true).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], Some(2_000.0)).await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    eventually(|| async { !harness.wake().active }).await;
    assert!(!harness.wake().active);
    assert_eq!(harness.wake().at, Some(2_000.0));
    clock.store(2_000, Ordering::SeqCst);
    harness.resume().unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record),
        serde_json::json!({
            "wake": { "reason": "expired" },
            "states": [{ "kind": "expired" }],
        })
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_delivery_after_the_deadline_closes_and_expires_the_key_before_the_sleep_is_reserved() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let opened = open(vec![Arc::new(AskTask)], Some(Arc::clone(&clock)), true).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], Some(2_000.0)).await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    // Due, but no pass ran since: the delivery itself finds the deadline passed.
    clock.store(2_500, Ordering::SeqCst);
    assert_eq!(
        harness
            .signal(id, &ANSWER, "a", &answer("late"), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Closed
    );
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record),
        serde_json::json!({
            "wake": { "reason": "expired" },
            "states": [{ "kind": "expired" }],
        })
    );
    harness.close(&context()).await.unwrap();
}

/// Sleeps on `ANSWER` key `a` once (`signals: true`) or without signals
/// (`signals: false`), then tries to sleep on the key again.
struct TwiceTask {
    outcomes: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl TaskDefinition for TwiceTask {
    fn name(&self) -> &str {
        "test.twice"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "first" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        match phase {
            "first" => {
                let signals = task
                    .record
                    .input
                    .get("signals")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false);
                let next = if signals {
                    NextTaskState::Sleeping {
                        checkpoint: serde_json::json!({ "phase": "second" }),
                        until: None,
                        signals: Some(vec![ANSWER.key("a").unwrap()]),
                    }
                } else {
                    NextTaskState::Sleeping {
                        checkpoint: serde_json::json!({ "phase": "second" }),
                        until: None,
                        signals: None,
                    }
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
            "second" => {
                let next = NextTaskState::Sleeping {
                    checkpoint: serde_json::json!({ "phase": "first" }),
                    until: None,
                    signals: Some(vec![ANSWER.key("a").unwrap()]),
                };
                let outcome = runtime
                    .commit(
                        Arc::new(move |_tx, _current| {
                            let next = next.clone();
                            Box::pin(async move { Ok(Some(next)) })
                        }),
                        context,
                    )
                    .await;
                if let Err(error) = outcome {
                    self.outcomes.lock().unwrap().push(error.to_string());
                }
                runtime
                    .commit(
                        Arc::new(|_tx, _current| {
                            Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
                        }),
                        context,
                    )
                    .await
            }
            _ => Ok(()),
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

#[tokio::test]
async fn a_sleep_on_a_key_that_already_woke_a_wait_or_without_until_or_signals_is_rejected() {
    let outcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let opened = open(
        vec![Arc::new(TwiceTask {
            outcomes: Arc::clone(&outcomes),
        })],
        None,
        false,
    )
    .await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let consumed = add_task(
        harness,
        conversation,
        spec(
            "test.twice",
            serde_json::json!({ "signals": true }),
            "first",
        ),
    )
    .await;
    harness
        .signal(consumed, &ANSWER, "a", &answer("once"), &context())
        .await
        .unwrap();
    harness.wait_for_task(consumed, &context()).await.unwrap();
    assert_eq!(
        *outcomes.lock().unwrap(),
        vec![format!(
            "Task {consumed} cannot sleep on signal test.answer key a: it already woke a wait"
        )]
    );
    let empty = add_task(
        harness,
        conversation,
        spec(
            "test.twice",
            serde_json::json!({ "signals": false }),
            "first",
        ),
    )
    .await;
    let record = settled(harness, empty).await;
    match &record.state {
        TaskState::Terminal {
            outcome: TaskOutcome::Faulted { error },
        } => {
            assert_eq!(
                error.message,
                format!("Task {empty} cannot sleep without until or signals")
            );
        }
        other => panic!("wanted faulted, got {other:?}"),
    }
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn wakes_on_the_first_listed_key_in_order_and_keeps_the_other_keys_value_for_a_later_sleep() {
    /// Sleeps on `a` and `b`, then on `b` alone, completing with both wakes.
    struct TwoTask;
    #[async_trait]
    impl TaskDefinition for TwoTask {
        fn name(&self) -> &str {
            "test.two"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "first" })
        }
        async fn run_phase(
            &self,
            phase: &str,
            task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            let wake = task.wake().cloned();
            let next = match phase {
                "first" => NextTaskState::Sleeping {
                    checkpoint: serde_json::json!({ "phase": "second", "wakes": [] }),
                    until: None,
                    signals: Some(vec![ANSWER.key("a").unwrap(), ANSWER.key("b").unwrap()]),
                },
                "second" => {
                    let mut wakes: Vec<JsonValue> = task
                        .checkpoint()
                        .and_then(|checkpoint| checkpoint.get("wakes"))
                        .and_then(JsonValue::as_array)
                        .cloned()
                        .unwrap_or_default();
                    wakes.push(serde_json::to_value(wake).unwrap_or(JsonValue::Null));
                    NextTaskState::Sleeping {
                        checkpoint: serde_json::json!({ "phase": "done", "wakes": wakes }),
                        until: None,
                        signals: Some(vec![ANSWER.key("b").unwrap()]),
                    }
                }
                _ => {
                    let mut wakes: Vec<JsonValue> = task
                        .checkpoint()
                        .and_then(|checkpoint| checkpoint.get("wakes"))
                        .and_then(JsonValue::as_array)
                        .cloned()
                        .unwrap_or_default();
                    wakes.push(serde_json::to_value(wake).unwrap_or(JsonValue::Null));
                    return runtime
                        .commit(
                            Arc::new(move |_tx, _current| {
                                let wakes = wakes.clone();
                                Box::pin(
                                    async move { Ok(Some(completed(JsonValue::Array(wakes)))) },
                                )
                            }),
                            context,
                        )
                        .await;
                }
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
    let opened = open(vec![Arc::new(TwoTask)], None, false).await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.two", JsonValue::Null, "first"),
    )
    .await;
    // Both before the first sleep; `b` is delivered first, but `a` is listed first.
    harness
        .session()
        .commit_with(
            commit_fn(move |tx| {
                Box::pin(async move {
                    tx.signal(id, &ANSWER, "b", &answer("bee"), tx.now())
                        .await?;
                    Ok(())
                })
            }),
            &context(),
            None,
        )
        .await
        .unwrap();
    harness
        .signal(id, &ANSWER, "a", &answer("ay"), &context())
        .await
        .unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record),
        serde_json::json!([
            { "reason": "signal", "signal": "test.answer", "key": "a" },
            { "reason": "signal", "signal": "test.answer", "key": "b" },
        ])
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_sleep_on_a_key_that_expired_is_rejected() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    /// Sleeps on `a` until 2_000, then tries the same sleep again.
    struct AgainTask {
        errors: Arc<std::sync::Mutex<Vec<String>>>,
        clock: Arc<AtomicU64>,
    }
    #[async_trait]
    impl TaskDefinition for AgainTask {
        fn name(&self) -> &str {
            "test.again"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "first" })
        }
        async fn run_phase(
            &self,
            phase: &str,
            _task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            let until = Some(self.clock.load(Ordering::SeqCst) as f64 + 1_000.0);
            let next = match phase {
                "first" => NextTaskState::Sleeping {
                    checkpoint: serde_json::json!({ "phase": "second" }),
                    until,
                    signals: Some(vec![ANSWER.key("a").unwrap()]),
                },
                _ => NextTaskState::Sleeping {
                    checkpoint: serde_json::json!({ "phase": "first" }),
                    until: None,
                    signals: Some(vec![ANSWER.key("a").unwrap()]),
                },
            };
            let outcome = runtime
                .commit(
                    Arc::new(move |_tx, _current| {
                        let next = next.clone();
                        Box::pin(async move { Ok(Some(next)) })
                    }),
                    context,
                )
                .await;
            if phase != "first" {
                if let Err(error) = outcome {
                    self.errors.lock().unwrap().push(error.to_string());
                }
                return runtime
                    .commit(
                        Arc::new(|_tx, _current| {
                            Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
                        }),
                        context,
                    )
                    .await;
            }
            Ok(())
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
    let opened = open(
        vec![Arc::new(AgainTask {
            errors: Arc::clone(&errors),
            clock: Arc::clone(&clock),
        })],
        Some(Arc::clone(&clock)),
        true,
    )
    .await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.again", JsonValue::Null, "first"),
    )
    .await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    clock.store(2_000, Ordering::SeqCst);
    harness.resume().unwrap();
    harness.wait_for_task(id, &context()).await.unwrap();
    assert_eq!(
        *errors.lock().unwrap(),
        vec![format!(
            "Task {id} cannot sleep on signal test.answer key a: it expired"
        )]
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_sleep_on_signals_ends_at_once_when_aborted() {
    let opened = open(vec![Arc::new(AskTask)], None, false).await;
    let harness = &opened.harness;
    let id = start(harness, &["a"], None).await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    harness.abort_task(id, &context()).await.unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Aborted {
                reason: Some("test".to_string()),
                result: None,
            },
        }
    );
    harness.close(&context()).await.unwrap();
}

/// Reads `task.input.token`'s signal under `k`, recording the error text.
struct ReadVersionsTask {
    errors: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl TaskDefinition for ReadVersionsTask {
    fn name(&self) -> &str {
        "test.read-versions"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "read" })
    }
    async fn run_phase(
        &self,
        _phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        let token = match task.record.input.get("token").and_then(JsonValue::as_u64) {
            Some(1) => versioned(1),
            _ => versioned(2),
        };
        if let Err(error) = runtime.read_signal(&token, "k", context).await {
            self.errors.lock().unwrap().push(error.to_string());
        }
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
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

fn versioned(version: u64) -> rpi_durable::signals::SignalToken {
    define_signal(SignalDefinition::new(
        "test.versioned",
        version,
        serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } }),
    ))
    .unwrap()
}

#[tokio::test]
async fn reading_a_value_of_a_newer_version_or_an_older_one_without_migrate_fails() {
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let opened = open(
        vec![Arc::new(ReadVersionsTask {
            errors: Arc::clone(&errors),
        })],
        None,
        false,
    )
    .await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let newer = add_task(
        harness,
        conversation,
        spec(
            "test.read-versions",
            serde_json::json!({ "token": 1 }),
            "read",
        ),
    )
    .await;
    harness
        .signal(
            newer,
            &versioned(2),
            "k",
            &serde_json::json!({ "n": 2 }),
            &context(),
        )
        .await
        .unwrap();
    let older = add_task(
        harness,
        conversation,
        spec(
            "test.read-versions",
            serde_json::json!({ "token": 2 }),
            "read",
        ),
    )
    .await;
    harness
        .signal(
            older,
            &versioned(1),
            "k",
            &serde_json::json!({ "n": 1 }),
            &context(),
        )
        .await
        .unwrap();
    harness.wait_for_task(newer, &context()).await.unwrap();
    harness.wait_for_task(older, &context()).await.unwrap();
    assert_eq!(
        *errors.lock().unwrap(),
        vec![
            "Signal test.versioned value has version 2, newer than 1".to_string(),
            "Signal test.versioned has no migration from version 1".to_string(),
        ]
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_value_stored_by_an_older_version_is_migrated_when_read() {
    let old = define_signal(SignalDefinition::new(
        "test.count",
        1,
        serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "string" } } }),
    ))
    .unwrap();
    let new = define_signal(
        SignalDefinition::new(
            "test.count",
            2,
            serde_json::json!({ "type": "object", "required": ["n"], "properties": { "n": { "type": "integer" } } }),
        )
        .with_migrate(Arc::new(|value, _version| {
            let n = value
                .get("n")
                .and_then(JsonValue::as_str)
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or_else(|| "not a number".to_string())?;
            Ok(serde_json::json!({ "n": n }))
        })),
    )
    .unwrap();
    let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct ReadTask {
        token: rpi_durable::signals::SignalToken,
        reads: Arc<std::sync::Mutex<Vec<JsonValue>>>,
    }
    #[async_trait]
    impl TaskDefinition for ReadTask {
        fn name(&self) -> &str {
            "test.read"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "read" })
        }
        async fn run_phase(
            &self,
            _phase: &str,
            _task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            let state = runtime.read_signal(&self.token, "k", context).await?;
            self.reads
                .lock()
                .unwrap()
                .push(serde_json::to_value(&state).unwrap_or(JsonValue::Null));
            runtime
                .commit(
                    Arc::new(|_tx, _current| {
                        Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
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
    let opened = open(
        vec![Arc::new(ReadTask {
            token: new.clone(),
            reads: Arc::clone(&reads),
        })],
        None,
        false,
    )
    .await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.read", JsonValue::Null, "read"),
    )
    .await;
    assert_eq!(
        harness
            .signal(id, &old, "k", &serde_json::json!({ "n": "42" }), &context())
            .await
            .unwrap(),
        rpi_durable::signals::SignalResult::Delivered
    );
    harness.wait_for_task(id, &context()).await.unwrap();
    assert_eq!(
        *reads.lock().unwrap(),
        vec![serde_json::json!({ "kind": "value", "value": { "n": 42 } })]
    );
    let typed: serde_json::Value = SignalState::Value {
        value: serde_json::json!({ "n": 42 }),
    }
    .value_as()
    .unwrap()
    .unwrap();
    assert_eq!(typed, serde_json::json!({ "n": 42 }));
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_signal_composes_with_the_tasks_own_state_change_in_one_commit() {
    struct SelfTask;
    #[async_trait]
    impl TaskDefinition for SelfTask {
        fn name(&self) -> &str {
            "test.self"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "start" })
        }
        async fn run_phase(
            &self,
            phase: &str,
            task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            match phase {
                "start" => {
                    let task_id = runtime.task_id();
                    runtime
                        .commit(
                            Arc::new(move |tx, _current| {
                                Box::pin(async move {
                                    let result = tx
                                        .signal(task_id, &ANSWER, "self", &answer("me"), tx.now())
                                        .await?;
                                    assert_eq!(
                                        result,
                                        rpi_durable::signals::SignalResult::Delivered
                                    );
                                    Ok(Some(NextTaskState::Sleeping {
                                        checkpoint: serde_json::json!({ "phase": "woke" }),
                                        until: None,
                                        signals: Some(vec![ANSWER.key("self").unwrap()]),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await
                }
                _ => {
                    let wake = task.wake().cloned();
                    runtime
                        .commit(
                            Arc::new(move |_tx, _current| {
                                let wake = wake.clone();
                                Box::pin(async move {
                                    Ok(Some(completed(
                                        serde_json::to_value(wake).unwrap_or(JsonValue::Null),
                                    )))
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
    let opened = open(vec![Arc::new(SelfTask)], None, false).await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.self", JsonValue::Null, "start"),
    )
    .await;
    let record = settled(harness, id).await;
    assert_eq!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed {
                result: serde_json::json!({
                    "reason": "signal",
                    "signal": "test.answer",
                    "key": "self",
                }),
            },
        }
    );
    harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// waits with policy any
// ---------------------------------------------------------------------------

/// Waits `any` on two `AskTask` children; once woken, aborts the one still
/// live and completes with its wake.
struct ParentTask;

#[async_trait]
impl TaskDefinition for ParentTask {
    fn name(&self) -> &str {
        "test.any"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "spawn" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        context: &Context,
    ) -> SessionResult<()> {
        match phase {
            "spawn" => {
                let task_id = runtime.task_id();
                let conversation_id = runtime.conversation_id();
                runtime
                    .commit(
                        Arc::new(move |tx, _current| {
                            Box::pin(async move {
                                let input = serde_json::json!({ "keys": ["a"] });
                                let on = vec![
                                    tx.create_task(rpi_durable::session::TaskCreate {
                                        kind: "test.ask".to_string(),
                                        version: 1,
                                        input: input.clone(),
                                        checkpoint: serde_json::json!({ "phase": "ask" }),
                                        ownership: TaskOwnership::Task(task_id),
                                        conversation_id: Some(conversation_id),
                                        background: false,
                                        abandon_on_restart: false,
                                        trace: Default::default(),
                                        links: Vec::new(),
                                    })
                                    .await?,
                                    tx.create_task(rpi_durable::session::TaskCreate {
                                        kind: "test.ask".to_string(),
                                        version: 1,
                                        input,
                                        checkpoint: serde_json::json!({ "phase": "ask" }),
                                        ownership: TaskOwnership::Task(task_id),
                                        conversation_id: Some(conversation_id),
                                        background: false,
                                        abandon_on_restart: false,
                                        trace: Default::default(),
                                        links: Vec::new(),
                                    })
                                    .await?,
                                ];
                                Ok(Some(NextTaskState::Waiting {
                                    checkpoint: serde_json::json!({ "phase": "joined", "on": on }),
                                    on,
                                    policy: rpi_durable::types::JoinPolicy::Any,
                                }))
                            })
                        }),
                        context,
                    )
                    .await
            }
            _ => {
                let wake = task.wake().cloned();
                let on: Vec<TaskId> = task
                    .checkpoint()
                    .and_then(|checkpoint| checkpoint.get("on"))
                    .and_then(JsonValue::as_array)
                    .map(|on| {
                        on.iter()
                            .filter_map(|id| id.as_u64().map(rpi_durable::ids::id_from_number))
                            .collect()
                    })
                    .unwrap_or_default();
                for id in on {
                    let _ = runtime.abort_owned(id, context).await;
                }
                runtime
                    .commit(
                        Arc::new(move |_tx, _current| {
                            let wake = wake.clone();
                            Box::pin(async move {
                                Ok(Some(completed(
                                    serde_json::to_value(wake).unwrap_or(JsonValue::Null),
                                )))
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

/// Start `ParentTask` and wait until it waits on its two children, both
/// asleep; returns its ID and theirs.
async fn start_parent(harness: &Arc<HarnessImpl>) -> (TaskId, TaskId, TaskId) {
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.any", JsonValue::Null, "spawn"),
    )
    .await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "waiting" }).await;
    let record = record_of(harness, id).await;
    let on = match &record.state {
        TaskState::Waiting { on, .. } => on.clone(),
        other => panic!("wanted waiting, got {other:?}"),
    };
    let (first, second) = (on[0], on[1]);
    eventually(|| async {
        status_of(harness, first).await == "sleeping"
            && status_of(harness, second).await == "sleeping"
    })
    .await;
    (id, first, second)
}

#[tokio::test]
async fn an_any_wait_resumes_once_one_task_in_on_is_terminal_with_the_ended_ones_as_its_wake() {
    let opened = open(vec![Arc::new(AskTask), Arc::new(ParentTask)], None, false).await;
    let harness = &opened.harness;
    let (id, first, second) = start_parent(harness).await;
    harness
        .signal(second, &ANSWER, "a", &answer("done"), &context())
        .await
        .unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed {
                result: serde_json::json!({ "reason": "tasks", "ended": [second] }),
            },
        }
    );
    let first_record = settled(harness, first).await;
    assert!(
        matches!(
            &first_record.state,
            TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "{:?}",
        first_record.state
    );
    harness.close(&context()).await.unwrap();
}

/// Upstream "is active in wake() once a task in on is terminal, not while all
/// are live": after a reopen without `Ask`, the children are blocked and only
/// the waiter can become active.
#[tokio::test]
async fn an_any_wait_is_active_in_wake_once_a_task_in_on_is_terminal_not_while_all_are_live() {
    let dir = TempDir::new("rpi-durable-signals-any-reopen");
    let storage = open_jsonl_storage(&dir).await;
    let first = open_with_storage_and_clock(
        Arc::clone(&storage),
        vec![Arc::new(AskTask), Arc::new(ParentTask)],
        None,
        true,
    )
    .await;
    let harness = &first.harness;
    let (id, first_child, _) = start_parent(harness).await;
    harness.close(&context()).await.unwrap();
    drop(storage);
    // Reopened paused, without `Ask`: the children are blocked, and only the
    // waiter can become active.
    let storage = open_jsonl_storage(&dir).await;
    let second = open_with_storage_and_clock(storage, vec![Arc::new(ParentTask)], None, true).await;
    let harness = &second.harness;
    eventually(|| async { !harness.wake().active }).await;
    assert!(!harness.wake().active);
    // Aborting a blocked child settles it `orphaned` at once, without
    // scheduling.
    harness.abort_task(first_child, &context()).await.unwrap();
    assert_eq!(status_of(harness, first_child).await, "terminal");
    eventually(|| async { harness.wake().active }).await;
    harness.resume().unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        record.state,
        TaskState::Terminal {
            outcome: TaskOutcome::Completed {
                result: serde_json::json!({ "reason": "tasks", "ended": [first_child] }),
            },
        }
    );
    harness.close(&context()).await.unwrap();
    cleanup_temp_dirs("rpi-durable-signals-any-reopen");
}

// ---------------------------------------------------------------------------
// wakes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_sleep_on_signals_stays_asleep_across_reopen_and_becomes_active_once_a_value_is_delivered()
 {
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let first =
        open_with_storage_and_clock(Arc::clone(&storage), vec![Arc::new(AskTask)], None, true)
            .await;
    let harness = &first.harness;
    let id = start(harness, &["a"], None).await;
    harness.resume().unwrap();
    eventually(|| async { status_of(harness, id).await == "sleeping" }).await;
    // A crash: the storage stays open for the next process.
    let second =
        open_with_storage_and_clock(Arc::clone(&storage), vec![Arc::new(AskTask)], None, true)
            .await;
    let harness = &second.harness;
    // Scheduling is paused: once open's recovery pass landed, the sleep needs
    // no process.
    eventually(|| async { !harness.wake().active }).await;
    assert!(!harness.wake().active);
    // A commit of its own delivers without enabling scheduling: the task can
    // run now.
    harness
        .session()
        .commit_with(
            commit_fn(move |tx| {
                Box::pin(async move {
                    tx.signal(id, &ANSWER, "a", &answer("later"), tx.now())
                        .await?;
                    Ok(())
                })
            }),
            &context(),
            None,
        )
        .await
        .unwrap();
    eventually(|| async { harness.wake().active }).await;
    harness.resume().unwrap();
    let record = settled(harness, id).await;
    assert_eq!(
        outcome_result(&record)["states"],
        serde_json::json!([{ "kind": "value", "value": { "text": "later" } }])
    );
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_woken_task_that_commits_its_checkpoint_again_counts_no_progress() {
    let restarts = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct RecommitTask {
        restarts: Arc<std::sync::Mutex<Vec<Option<u32>>>>,
    }
    #[async_trait]
    impl TaskDefinition for RecommitTask {
        fn name(&self) -> &str {
            "test.recommit"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "woke" })
        }
        async fn run_phase(
            &self,
            phase: &str,
            task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            match phase {
                "woke" => {
                    assert_eq!(task.wake(), Some(&WakeReason::Time));
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move {
                                    Ok(Some(NextTaskState::Running {
                                        checkpoint: serde_json::json!({ "phase": "woke" }),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await?;
                    let record = runtime
                        .get_task(runtime.task_id(), context)
                        .await?
                        .expect("record");
                    self.restarts.lock().unwrap().push(record.restarts);
                    assert_eq!(record.state.wake(), Some(&WakeReason::Time));
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move {
                                    Ok(Some(NextTaskState::Running {
                                        checkpoint: serde_json::json!({ "phase": "next" }),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await
                }
                _ => {
                    let record = runtime
                        .get_task(runtime.task_id(), context)
                        .await?
                        .expect("record");
                    self.restarts.lock().unwrap().push(record.restarts);
                    assert_eq!(record.state.wake(), None);
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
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
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let session = create_session(Arc::clone(&storage), None);
    // A woken task cut off by a crash: `running` with its wake, as a dead
    // process left it.
    let id: TaskId = session
        .storage()
        .mint_id()
        .await
        .map(rpi_durable::ids::id_from_number)
        .unwrap();
    let record = rpi_durable::types::TaskRecord {
        id,
        conversation_id: rpi_durable::ids::ROOT_CONVERSATION_ID,
        kind: "test.recommit".to_string(),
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
            checkpoint: serde_json::json!({ "phase": "woke" }),
            wake: Some(WakeReason::Time),
        },
        memos: None,
    };
    let write = rpi_durable::types::StorageWrite::Task { value: record };
    storage.commit_one(&[write], &context()).await.unwrap();
    let opened = open_with_storage(
        Arc::clone(&storage),
        vec![Arc::new(RecommitTask {
            restarts: Arc::clone(&restarts),
        })],
    )
    .await;
    let harness = &opened.harness;
    harness.root(&context(), Default::default()).await.unwrap();
    assert_eq!(
        record_of(harness, id).await.state,
        TaskState::Pending {
            checkpoint: serde_json::json!({ "phase": "woke" }),
            wake: Some(WakeReason::Time),
        }
    );
    harness.wait_for_task(id, &context()).await.unwrap();
    // The same checkpoint again keeps the count; the next one starts it over.
    assert_eq!(*restarts.lock().unwrap(), vec![Some(1), None]);
    harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn the_wake_is_kept_through_a_commit_of_the_same_checkpoint_and_a_reopen_and_dropped_with_the_next_checkpoint()
 {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let runs = Arc::new(AtomicU64::new(0));
    struct KeepTask {
        seen: Arc<std::sync::Mutex<Vec<Option<WakeReason>>>>,
        runs: Arc<AtomicU64>,
    }
    #[async_trait]
    impl TaskDefinition for KeepTask {
        fn name(&self) -> &str {
            "test.keep"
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
            task: RunningTask,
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
                                        signals: Some(vec![ANSWER.key("k").unwrap()]),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await
                }
                "woke" => {
                    self.seen.lock().unwrap().push(task.wake().cloned());
                    // Intent: the same checkpoint again keeps the wake.
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move {
                                    Ok(Some(NextTaskState::Running {
                                        checkpoint: serde_json::json!({ "phase": "woke" }),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await?;
                    let record = runtime
                        .get_task(runtime.task_id(), context)
                        .await?
                        .expect("record");
                    self.seen.lock().unwrap().push(record.state.wake().cloned());
                    // The first run is stopped by the close.
                    if self.runs.fetch_add(1, Ordering::SeqCst) == 0 {
                        runtime.signal().cancelled().await;
                        return Err(SessionError::Aborted);
                    }
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move {
                                    Ok(Some(NextTaskState::Running {
                                        checkpoint: serde_json::json!({ "phase": "after" }),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await
                }
                _ => {
                    let record = runtime
                        .get_task(runtime.task_id(), context)
                        .await?
                        .expect("record");
                    self.seen.lock().unwrap().push(record.state.wake().cloned());
                    runtime
                        .commit(
                            Arc::new(|_tx, _current| {
                                Box::pin(async move { Ok(Some(completed(JsonValue::Null))) })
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
    let dir = std::env::temp_dir().join(format!(
        "rpi-durable-signals-{}-{}",
        std::process::id(),
        rpi_durable::ids::id_from_number::<Conversation>(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as u64
        )
        .get()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("session.sqlite");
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
    let wake = WakeReason::Signal {
        signal: "test.answer".to_string(),
        key: "k".to_string(),
    };
    let storage = open_storage().await;
    let first = open_with_storage(
        Arc::clone(&storage),
        vec![Arc::new(KeepTask {
            seen: Arc::clone(&seen),
            runs: Arc::clone(&runs),
        })],
    )
    .await;
    let harness = &first.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.keep", JsonValue::Null, "sleep"),
    )
    .await;
    harness
        .signal(id, &ANSWER, "k", &answer("go"), &context())
        .await
        .unwrap();
    eventually(|| async { seen.lock().unwrap().len() == 2 }).await;
    assert_eq!(
        record_of(harness, id).await.state,
        TaskState::Running {
            checkpoint: serde_json::json!({ "phase": "woke" }),
            wake: Some(wake.clone()),
        }
    );
    // Close stops the phase and writes the task back as pending, with its wake.
    harness.close(&context()).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some(wake.clone()), Some(wake.clone())]
    );
    let storage = open_storage().await;
    let second = open_with_storage(
        Arc::clone(&storage),
        vec![Arc::new(KeepTask {
            seen: Arc::clone(&seen),
            runs: Arc::clone(&runs),
        })],
    )
    .await;
    let harness = &second.harness;
    assert_eq!(
        record_of(harness, id).await.state,
        TaskState::Pending {
            checkpoint: serde_json::json!({ "phase": "woke" }),
            wake: Some(wake.clone()),
        }
    );
    harness.resume().unwrap();
    harness.wait_for_task(id, &context()).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            Some(wake.clone()),
            Some(wake.clone()),
            Some(wake.clone()),
            Some(wake.clone()),
            None
        ]
    );
    harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_task_settling_submission_delivers_submission_settled_in_the_settling_commit() {
    /// Parks on `SubmissionSettled` under `settled`, then completes with the
    /// settled record's status and type.
    struct SubagentTask;
    #[async_trait]
    impl TaskDefinition for SubagentTask {
        fn name(&self) -> &str {
            "test.subagent"
        }
        fn version(&self) -> u64 {
            1
        }
        fn initial(&self) -> JsonValue {
            serde_json::json!({ "phase": "spawn" })
        }
        async fn run_phase(
            &self,
            phase: &str,
            _task: RunningTask,
            runtime: &dyn TaskRuntime,
            context: &Context,
        ) -> SessionResult<()> {
            match phase {
                "spawn" => {
                    let conversation = runtime
                        .conversation(runtime.conversation_id(), context)
                        .await?
                        .expect("conversation");
                    let submission = conversation
                        .submit(
                            rpi_durable::harness::InputSubmissionDraft {
                                request_id: None,
                                notify: Some(rpi_durable::types::SubmissionNotify {
                                    task_id: runtime.task_id(),
                                    key: "settled".to_string(),
                                }),
                                content: rpi_ai::types::UserContent::Text("hi".to_string()),
                                when_busy: None,
                                when_idle: None,
                                entry: None,
                                on_abort: None,
                            },
                            context,
                        )
                        .await?;
                    let submission_id = submission.id();
                    let token = rpi_durable::signals::SUBMISSION_SETTLED.clone();
                    runtime
                        .commit(
                            Arc::new(move |_tx, _current| {
                                let token = token.clone();
                                Box::pin(async move {
                                    Ok(Some(NextTaskState::Sleeping {
                                        checkpoint: serde_json::json!({
                                            "phase": "settled",
                                            "submission": submission_id,
                                        }),
                                        until: None,
                                        signals: Some(vec![token.key("settled").unwrap()]),
                                    }))
                                })
                            }),
                            context,
                        )
                        .await
                }
                _ => {
                    let state = runtime
                        .read_signal(
                            &rpi_durable::signals::SUBMISSION_SETTLED,
                            "settled",
                            context,
                        )
                        .await?
                        .expect("settled record");
                    let JsonValue::Object(record) =
                        serde_json::to_value(&state).unwrap_or(JsonValue::Null)
                    else {
                        panic!("object");
                    };
                    runtime
                        .commit(
                            Arc::new(move |_tx, _current| {
                                let record = record.clone();
                                Box::pin(async move {
                                    Ok(Some(completed(serde_json::json!({
                                        "type": record.get("value").and_then(|v| v.get("type")).cloned(),
                                        "status": record.get("value").and_then(|v| v.get("status")).cloned(),
                                    }))))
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
    let opened = open(vec![Arc::new(SubagentTask)], None, false).await;
    let harness = &opened.harness;
    let conversation = root(harness).await;
    let id = add_task(
        harness,
        conversation,
        spec("test.subagent", JsonValue::Null, "spawn"),
    )
    .await;
    // The submission settles `unanswered` (`nothing_to_answer`... the fake
    // generation task never answers) or is placed; the settling commit
    // delivers the signal, which wakes the sleep.
    let record = settled(harness, id).await;
    let result = outcome_result(&record);
    assert_eq!(
        result.get("type"),
        Some(&JsonValue::String("input".to_string()))
    );
    assert!(
        matches!(
            result.get("status").and_then(JsonValue::as_str),
            Some("done" | "unanswered")
        ),
        "{result}"
    );
    harness.close(&context()).await.unwrap();
}
