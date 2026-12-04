//! Idle checks without per-commit scans (V110-02 FR-F R9; port of
//! `harness-idle-scopes.test.ts` "idle waiters by scope", "kept context
//! ranges" and "incremental idle state" @ fb0fe823): a task change settles
//! only the conversations above it (idle waiters and kept context ranges).
//! Every case checks the incremental idle state against a full recompute
//! (`Harness::idle_state`, upstream `SCHEDULER_IDLE_STATE`).

use super::scheduler_support;
use super::test_support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::JsonValue;
use rpi_durable::harness::{
    AnyTask, HarnessImpl, NextTaskState, RunningTask, TaskDefinition, TaskRuntime,
};
use rpi_durable::ids::{ConversationId, TaskId};
use rpi_durable::session::{
    ConversationOwnership, EntryDraft, SessionResult, TaskCreate, TaskOwnership, commit_fn,
};
use rpi_durable::storage::MemoryStorage;
use rpi_durable::types::{TaskOutcome, TaskStatus};
use rpi_durable::{SignalDefinition, define_signal};

use scheduler_support::{context, open_with_storage, root};
use test_support::{TempDir, cleanup_temp_dirs};

/// A JSONL storage under a temporary directory, for a real reopen.
async fn open_jsonl_storage(dir: &TempDir) -> Arc<dyn rpi_durable::types::Storage> {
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

// ─── fixtures ──────────────────────────────────────────────────────────────

/// Gates of the `Work` tasks, by name: a task holds until its gate opens.
#[derive(Clone, Default)]
struct Gates(Arc<std::sync::Mutex<BTreeMap<String, Gate>>>);

#[derive(Clone, Default)]
struct Gate {
    notify: Arc<tokio::sync::Notify>,
    open: Arc<std::sync::Mutex<bool>>,
}

impl Gates {
    fn get(&self, name: &str) -> Gate {
        self.0
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default()
            .clone()
    }

    fn open(&self, name: &str) {
        let gate = self.get(name);
        *gate.open.lock().unwrap() = true;
        gate.notify.notify_waiters();
    }
}

/// Resolves once the named task's context read returned.
#[derive(Clone, Default)]
struct Reads(Arc<std::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Notify>>>>);

impl Reads {
    fn wait(&self, name: &str) -> Arc<tokio::sync::Notify> {
        Arc::clone(self.0.lock().unwrap().entry(name.to_string()).or_default())
    }

    fn returned(&self, name: &str) {
        self.wait(name).notify_one();
    }
}

/// A task that reads the context of conversation `read` (when given), then
/// holds until its gate opens and completes; its abort handler ends it
/// `aborted`.
struct Work {
    gates: Gates,
    reads: Reads,
}

#[async_trait]
impl TaskDefinition for Work {
    fn name(&self) -> &str {
        "test.idle.work"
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
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        let name = task
            .record
            .input
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(read) = task.record.input.get("read").and_then(JsonValue::as_u64) {
            runtime
                .context(ConversationId::from_number(read), ctx, None)
                .await?;
            self.reads.returned(&name);
        }
        let gate = self.gates.get(&name);
        let signal = runtime.signal();
        let opened = loop {
            if *gate.open.lock().unwrap() {
                break true;
            }
            tokio::select! {
                _ = gate.notify.notified() => {}
                _ = signal.cancelled() => break false,
            }
        };
        let outcome = if opened {
            TaskOutcome::Completed {
                result: JsonValue::Null,
            }
        } else {
            TaskOutcome::Aborted {
                reason: None,
                result: None,
            }
        };
        runtime
            .commit(
                Arc::new(move |_tx, _current| {
                    let outcome = outcome.clone();
                    Box::pin(async move { Ok(Some(NextTaskState::Terminal { outcome })) })
                }),
                ctx,
            )
            .await
    }
    async fn abort(
        &self,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Aborted {
                                reason: None,
                                result: None,
                            },
                        }))
                    })
                }),
                ctx,
            )
            .await
    }
}

static WAKE: std::sync::LazyLock<rpi_durable::signals::SignalToken> =
    std::sync::LazyLock::new(|| {
        define_signal(SignalDefinition::new(
            "test.idle.wake",
            1,
            serde_json::json!({ "type": "object" }),
        ))
        .expect("valid definition")
    });

/// A task that reads the context of conversation `read`, then parks on `WAKE`
/// under the key `go` until a delivery, and completes.
struct Parker {
    reads: Reads,
}

#[async_trait]
impl TaskDefinition for Parker {
    fn name(&self) -> &str {
        "test.idle.parker"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "run" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        match phase {
            "run" => {
                let read = task
                    .record
                    .input
                    .get("read")
                    .and_then(JsonValue::as_u64)
                    .expect("read");
                runtime
                    .context(ConversationId::from_number(read), ctx, None)
                    .await?;
                self.reads.returned("parker");
                runtime
                    .sleep_on(
                        None,
                        vec![WAKE.key("go").expect("key")],
                        serde_json::json!({ "phase": "woke" }),
                        ctx,
                    )
                    .await
            }
            _ => {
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
                        ctx,
                    )
                    .await
            }
        }
    }
    async fn abort(
        &self,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        runtime
            .commit(
                Arc::new(|_tx, _current| {
                    Box::pin(async move {
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Aborted {
                                reason: None,
                                result: None,
                            },
                        }))
                    })
                }),
                ctx,
            )
            .await
    }
}

fn note() -> EntryDraft {
    EntryDraft {
        kind: "note".to_string(),
        model: None,
        data: Some(serde_json::json!({})),
        head: None,
        edits: None,
    }
}

struct Fixture {
    harness: Arc<HarnessImpl>,
    gates: Gates,
    reads: Reads,
}

/// A resumed Harness running `Work` and `Parker` over a fresh `MemoryStorage`.
async fn open() -> Fixture {
    open_over(Arc::new(MemoryStorage::new())).await
}

async fn open_over(storage: Arc<dyn rpi_durable::types::Storage>) -> Fixture {
    let gates = Gates::default();
    let reads = Reads::default();
    let opened = open_with_storage(
        Arc::clone(&storage),
        vec![
            Arc::new(Work {
                gates: gates.clone(),
                reads: reads.clone(),
            }) as AnyTask,
            Arc::new(Parker {
                reads: reads.clone(),
            }) as AnyTask,
        ],
    )
    .await;
    opened.harness.resume().expect("resume");
    Fixture {
        harness: opened.harness,
        gates,
        reads,
    }
}

/// A new ownerless conversation with `entries` entries.
async fn conversation(
    harness: &Arc<HarnessImpl>,
    entries: usize,
) -> Arc<rpi_durable::harness::ConversationImpl> {
    let created = harness
        .create_conversation(
            rpi_durable::harness::ConversationCreateOptions {
                ownership: ConversationOwnership::Ownerless,
                agent: None,
                init: None,
            },
            &context(),
        )
        .await
        .expect("create conversation");
    for index in 0..entries {
        let id = created.id();
        harness
            .session()
            .commit(
                commit_fn(move |tx| {
                    let draft = note();
                    Box::pin(async move {
                        let mut draft = draft;
                        draft.data = Some(serde_json::json!({ "index": index }));
                        tx.append_entry(id, draft).await?;
                        Ok(())
                    })
                }),
                &context(),
            )
            .await
            .expect("append entry");
    }
    created
}

fn task_create(
    name: &str,
    input: JsonValue,
    ownership: TaskOwnership,
    conversation_id: ConversationId,
    background: bool,
) -> TaskCreate {
    TaskCreate {
        kind: "test.idle.work".to_string(),
        version: 1,
        input: {
            let mut input = input;
            if let Some(object) = input.as_object_mut() {
                object.insert("name".to_string(), JsonValue::String(name.to_string()));
            }
            input
        },
        checkpoint: serde_json::json!({ "phase": "run" }),
        ownership,
        conversation_id: Some(conversation_id),
        background,
        abandon_on_restart: false,
        trace: Default::default(),
        links: Vec::new(),
    }
}

/// Start `Work` named `name` in `into`, reading conversation `read` when
/// given, and wait for its read.
async fn work(
    fixture: &Fixture,
    name: &str,
    into: ConversationId,
    read: Option<ConversationId>,
) -> TaskId {
    let input = match read {
        Some(read) => serde_json::json!({ "read": read.as_number() }),
        None => serde_json::json!({}),
    };
    let name = name.to_string();
    let created_name = name.clone();
    let id = fixture
        .harness
        .session()
        .commit(
            commit_fn(move |tx| {
                let input = input.clone();
                let created_name = created_name.clone();
                Box::pin(async move {
                    tx.create_task(task_create(
                        &created_name,
                        input,
                        TaskOwnership::Conversation(into),
                        into,
                        false,
                    ))
                    .await
                })
            }),
            &context(),
        )
        .await
        .expect("create task");
    if read.is_some() {
        let notify = fixture.reads.wait(&name);
        tokio::time::timeout(Duration::from_secs(30), notify.notified())
            .await
            .expect("context read");
    }
    id
}

/// Open the gate of `name` and wait for its task, `id`, to end.
async fn end(fixture: &Fixture, name: &str, id: TaskId) {
    fixture.gates.open(name);
    fixture
        .harness
        .wait_for_task(id, &context())
        .await
        .expect("task settles");
}

async fn status_of(harness: &Arc<HarnessImpl>, id: TaskId) -> Option<TaskStatus> {
    harness
        .get_task(id, &context())
        .await
        .ok()
        .flatten()
        .map(|record| record.status())
}

async fn eventually<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..15_000 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("condition did not hold in time");
}

async fn idle_state(harness: &Arc<HarnessImpl>) -> rpi_durable::harness::scheduler::IdleState {
    harness.idle_state().expect("real scheduler")
}

/// Let the scheduler passes started by the last changes settle (upstream
/// `quiet()`), then return the idle state.
async fn quiet(harness: &Arc<HarnessImpl>) -> rpi_durable::harness::scheduler::IdleState {
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    idle_state(harness).await
}

// ─── idle waiters by scope ─────────────────────────────────────────────────

/// Upstream: "resolve through owner chains, owned conversations and ended
/// tasks between, ignoring background work".
#[tokio::test]
async fn idle_waiters_resolve_through_owner_chains_owned_conversations_and_ended_tasks_between_ignoring_background_work()
 {
    let fixture = open().await;
    let harness = &fixture.harness;
    let root = root(harness).await;
    let tree = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    let p = tx
                        .create_task(task_create(
                            "p",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(root),
                            root,
                            false,
                        ))
                        .await?;
                    let b = tx
                        .create_task(task_create(
                            "b",
                            serde_json::json!({}),
                            TaskOwnership::Task(p),
                            root,
                            false,
                        ))
                        .await?;
                    let a = tx
                        .create_task(task_create(
                            "a",
                            serde_json::json!({}),
                            TaskOwnership::Task(b),
                            root,
                            false,
                        ))
                        .await?;
                    let c = tx
                        .create_conversation(ConversationOwnership::Task(a))
                        .await?
                        .id;
                    let d = tx
                        .create_task(task_create(
                            "d",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(c),
                            c,
                            false,
                        ))
                        .await?;
                    let g = tx
                        .create_task(task_create(
                            "g",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(c),
                            c,
                            true,
                        ))
                        .await?;
                    Ok((p, b, a, c, d, g))
                })
            }),
            &context(),
        )
        .await
        .expect("tree");
    let (_p, b, a, c, _d, g) = tree;
    // The owners A and B hold for D: live, though their handlers returned.
    fixture.gates.open("a");
    fixture.gates.open("b");
    eventually(|| async { status_of(harness, b).await == Some(TaskStatus::Completing) }).await;
    assert!(!idle_settled(harness, Some(c)).await);
    assert!(!idle_settled(harness, Some(root)).await);
    assert!(!idle_settled(harness, None).await);
    // D ends: C is idle (G is background); A and B finalize; P still holds the
    // root.
    fixture.gates.open("d");
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(c), &context()),
    )
    .await
    .expect("c idle")
    .unwrap();
    harness.wait_for_task(b, &context()).await.unwrap();
    assert_eq!(status_of(harness, a).await, Some(TaskStatus::Terminal));
    assert!(!idle_settled(harness, Some(root)).await);
    assert!(!idle_settled(harness, None).await);
    fixture.gates.open("p");
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(root), &context()),
    )
    .await
    .expect("root idle")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(None, &context()),
    )
    .await
    .expect("all idle")
    .unwrap();
    assert_ne!(status_of(harness, g).await, Some(TaskStatus::Terminal));
    harness.close(&context()).await.unwrap();
}

/// Whether an idle wait of `scope` settled within a moment (upstream
/// `settled(promise)`): a fresh waiter each time, as one poll consumes it.
async fn idle_settled(harness: &Arc<HarnessImpl>, scope: Option<ConversationId>) -> bool {
    tokio::time::timeout(
        Duration::from_millis(250),
        harness.wait_for_idle_paused(scope, &context()),
    )
    .await
    .is_ok()
}

/// Upstream: "count work whose chain is not loaded yet as inside, until the
/// open reconcile loads it".
#[tokio::test]
async fn idle_counts_work_whose_chain_is_not_loaded_yet_as_inside_until_the_open_reconcile_loads_it()
 {
    let dir = TempDir::new("rpi-durable-idle-unloaded");
    let storage = open_jsonl_storage(&dir).await;
    let first = open_over(Arc::clone(&storage)).await;
    let harness = &first.harness;
    let root = root(harness).await;
    let tree = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    let p = tx
                        .create_task(task_create(
                            "p",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(root),
                            root,
                            false,
                        ))
                        .await?;
                    let c = tx
                        .create_conversation(ConversationOwnership::Task(p))
                        .await?
                        .id;
                    let d = tx
                        .create_task(task_create(
                            "d",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(c),
                            c,
                            false,
                        ))
                        .await?;
                    let other = tx
                        .create_conversation(ConversationOwnership::Ownerless)
                        .await?
                        .id;
                    Ok((p, c, d, other))
                })
            }),
            &context(),
        )
        .await
        .expect("tree");
    let (_p, _c, d, other) = tree;
    harness.close(&context()).await.unwrap();
    drop(storage);
    // Reopened paused, without scheduling: no chain is loaded, so P and D count
    // as inside every scope until the reconcile pass loads theirs.
    let storage = open_jsonl_storage(&dir).await;
    let second = open_over(storage).await;
    let harness = &second.harness;
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(other), &context()),
    )
    .await
    .expect("other idle")
    .unwrap();
    assert!(!idle_settled(harness, Some(root)).await);
    harness.resume().unwrap();
    second.gates.open("d");
    harness.wait_for_task(d, &context()).await.unwrap();
    assert!(!idle_settled(harness, Some(root)).await);
    second.gates.open("p");
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(root), &context()),
    )
    .await
    .expect("root idle")
    .unwrap();
    harness.close(&context()).await.unwrap();
    cleanup_temp_dirs("rpi-durable-idle-unloaded");
}

/// Upstream: "resolve a waiter on an unrelated conversation without settling
/// the busy one".
#[tokio::test]
async fn idle_waiters_resolve_a_waiter_on_an_unrelated_conversation_without_settling_the_busy_one()
{
    let fixture = open().await;
    let harness = &fixture.harness;
    let busy = conversation(harness, 0).await;
    let other = conversation(harness, 0).await;
    let held = work(&fixture, "held", busy.id(), None).await;
    let quick = work(&fixture, "quick", other.id(), None).await;
    assert!(!idle_settled(harness, Some(other.id())).await);
    end(&fixture, "quick", quick).await;
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(other.id()), &context()),
    )
    .await
    .expect("other idle")
    .unwrap();
    assert!(!idle_settled(harness, Some(busy.id())).await);
    end(&fixture, "held", held).await;
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(busy.id()), &context()),
    )
    .await
    .expect("busy idle")
    .unwrap();
    harness.close(&context()).await.unwrap();
}

/// A task below a background owner is outside its own conversation's scope,
/// also while its chain is not loaded (the quiet check walks up from the
/// owner, as upstream `#inScope(parentOf(record))`).
#[tokio::test]
async fn idle_scopes_ignore_work_below_a_background_owner_whose_chain_is_not_loaded() {
    let dir = TempDir::new("rpi-durable-idle-background");
    let storage = open_jsonl_storage(&dir).await;
    let first = open_over(storage).await;
    let harness = &first.harness;
    let root = root(harness).await;
    let (_background, child) = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    let background = tx
                        .create_task(task_create(
                            "background",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(root),
                            root,
                            true,
                        ))
                        .await?;
                    let child = tx
                        .create_task(task_create(
                            "child",
                            serde_json::json!({}),
                            TaskOwnership::Task(background),
                            root,
                            false,
                        ))
                        .await?;
                    Ok((background, child))
                })
            }),
            &context(),
        )
        .await
        .expect("tree");
    harness.close(&context()).await.unwrap();
    // Reopened paused: the chain of the child is not loaded, and the child
    // counts as inside nothing, as its owner is background.
    let storage = open_jsonl_storage(&dir).await;
    let second = open_over(storage).await;
    let harness = &second.harness;
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(Some(root), &context()),
    )
    .await
    .expect("root idle: the work below the background owner is outside the scope")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(30),
        harness.wait_for_idle_paused(None, &context()),
    )
    .await
    .expect("all idle")
    .unwrap();
    assert_eq!(status_of(harness, child).await, Some(TaskStatus::Pending));
    harness.close(&context()).await.unwrap();
    cleanup_temp_dirs("rpi-durable-idle-background");
}

// ─── kept context ranges ───────────────────────────────────────────────────

/// Upstream: "count a conversation whose live work is all parked as inactive,
/// and as busy once it runs again".
#[tokio::test]
async fn kept_contexts_count_a_conversation_whose_live_work_is_all_parked_as_inactive_and_as_busy_once_it_runs_again()
 {
    let fixture = open().await;
    let harness = &fixture.harness;
    let x = conversation(harness, 2).await;
    let x_id = x.id();
    let parker = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    tx.create_task(TaskCreate {
                        kind: "test.idle.parker".to_string(),
                        version: 1,
                        input: serde_json::json!({ "read": x_id.as_number() }),
                        checkpoint: serde_json::json!({ "phase": "run" }),
                        ownership: TaskOwnership::Conversation(x_id),
                        conversation_id: Some(x_id),
                        background: false,
                        abandon_on_restart: false,
                        trace: Default::default(),
                        links: Vec::new(),
                    })
                    .await
                })
            }),
            &context(),
        )
        .await
        .expect("parker");
    eventually(|| async { status_of(harness, parker).await == Some(TaskStatus::Sleeping) }).await;
    let state = quiet(harness).await;
    // Not idle, as a wait for idleness says, but inactive: its context ages
    // like an idle one's.
    assert!(!idle_settled(harness, Some(x.id())).await);
    assert_eq!(state.idle_mismatches, 0);
    assert_eq!(state.contexts, 1);
    assert_eq!(state.idle_contexts, 1);
    let running = work(&fixture, "running", x.id(), None).await;
    eventually(|| async { idle_state(harness).await.idle_contexts == 0 }).await;
    let state = quiet(harness).await;
    assert_eq!(
        (state.contexts, state.idle_contexts, state.idle_mismatches),
        (1, 0, 0)
    );
    end(&fixture, "running", running).await;
    harness
        .signal(parker, &WAKE, "go", &serde_json::json!({}), &context())
        .await
        .unwrap();
    harness.wait_for_task(parker, &context()).await.unwrap();
    harness.close(&context()).await.unwrap();
}

/// Upstream: "settles a run end whose sweep drops the chain without a check of
/// every scope".
#[tokio::test]
async fn kept_contexts_settle_a_run_end_whose_sweep_drops_the_chain_without_a_check_of_every_scope()
{
    let fixture = open().await;
    let harness = &fixture.harness;
    let root = root(harness).await;
    let tree = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    let p = tx
                        .create_task(task_create(
                            "p",
                            serde_json::json!({}),
                            TaskOwnership::Conversation(root),
                            root,
                            false,
                        ))
                        .await?;
                    let t = tx
                        .create_task(task_create(
                            "t",
                            serde_json::json!({}),
                            TaskOwnership::Task(p),
                            root,
                            false,
                        ))
                        .await?;
                    let c = tx
                        .create_conversation(ConversationOwnership::Task(t))
                        .await?
                        .id;
                    // A context range keeps entries: an empty conversation has
                    // none to keep.
                    tx.append_entry(c, note()).await?;
                    Ok((p, t, c))
                })
            }),
            &context(),
        )
        .await
        .expect("tree");
    let (p, t, c) = tree;
    let d = work(&fixture, "d", c, Some(c)).await;
    fixture.gates.open("t");
    eventually(|| async { status_of(harness, t).await == Some(TaskStatus::Completing) }).await;
    let before = quiet(harness).await;
    assert_eq!(
        (
            before.contexts,
            before.idle_contexts,
            before.idle_mismatches
        ),
        (1, 0, 0)
    );
    // D's end makes C idle, T finalizes, and the sweep forgets C's chain: none
    // of it checks every scope.
    fixture.gates.open("d");
    harness.wait_for_task(d, &context()).await.unwrap();
    harness.wait_for_task(t, &context()).await.unwrap();
    let after = quiet(harness).await;
    assert_eq!(
        (after.contexts, after.idle_contexts, after.idle_mismatches),
        (before.contexts, before.idle_contexts + 1, 0)
    );
    fixture.gates.open("p");
    harness.wait_for_task(p, &context()).await.unwrap();
    harness.close(&context()).await.unwrap();
}

// ─── incremental idle state ────────────────────────────────────────────────

/// A small deterministic generator (upstream `seeded(42)`).
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64) / ((1u64 << 53) as f64)
    }
}

/// Upstream: "equals a full recompute after every step of random nested work".
#[tokio::test]
async fn incremental_idle_state_equals_a_full_recompute_after_every_step_of_random_nested_work() {
    let mut random = Seeded(42);
    let fixture = open().await;
    let harness = &fixture.harness;
    let root = root(harness).await;
    // A context range keeps entries: every conversation gets one.
    harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    tx.append_entry(root, note()).await?;
                    Ok(())
                })
            }),
            &context(),
        )
        .await
        .unwrap();
    let mut conversations: Vec<ConversationId> = vec![root];
    let mut live: BTreeMap<String, (TaskId, ConversationId)> = BTreeMap::new();
    let mut count = 0;
    let mut full_checks = idle_state(harness).await.full_idle_checks;
    for step in 0..120 {
        let action = random.next();
        let name = format!("t{count}");
        count += 1;
        if action < 0.1 {
            let created = conversation(harness, 1).await;
            conversations.push(created.id());
        } else if action < 0.45 || live.is_empty() {
            // A task in any conversation, also one whose owner chain ended and
            // was swept; it may read a context.
            let into = conversations[(random.next() * conversations.len() as f64) as usize];
            let read = if random.next() < 0.6 {
                Some(conversations[(random.next() * conversations.len() as f64) as usize])
            } else {
                None
            };
            let background = random.next() < 0.15;
            let input = match read {
                Some(read) => serde_json::json!({ "read": read.as_number() }),
                None => serde_json::json!({}),
            };
            let created_name = name.clone();
            let id = harness
                .session()
                .commit(
                    commit_fn(move |tx| {
                        let input = input.clone();
                        let created_name = created_name.clone();
                        Box::pin(async move {
                            tx.create_task(task_create(
                                &created_name,
                                input,
                                TaskOwnership::Conversation(into),
                                into,
                                background,
                            ))
                            .await
                        })
                    }),
                    &context(),
                )
                .await
                .expect("create task");
            if read.is_some() {
                let notify = fixture.reads.wait(&name);
                tokio::time::timeout(Duration::from_secs(30), notify.notified())
                    .await
                    .expect("context read");
            }
            live.insert(name, (id, into));
        } else if action < 0.6 {
            // Work a live task owns: a child task, or an owned conversation with
            // a task that reads it.
            let owners: Vec<(String, (TaskId, ConversationId))> =
                live.iter().map(|(k, v)| (k.clone(), *v)).collect();
            let (owner_name, (owner, owner_conversation)) =
                owners[(random.next() * owners.len() as f64) as usize].clone();
            let state = status_of(harness, owner).await;
            if matches!(
                state,
                None | Some(TaskStatus::Terminal | TaskStatus::Completing)
            ) {
                live.remove(&owner_name);
                continue;
            }
            let as_conversation = random.next() < 0.5;
            let owned_name = name.clone();
            let created = harness
                .session()
                .commit(
                    commit_fn(move |tx| {
                        let owned_name = owned_name.clone();
                        Box::pin(async move {
                            if !as_conversation {
                                let id = tx
                                    .create_task(task_create(
                                        &owned_name,
                                        serde_json::json!({}),
                                        TaskOwnership::Task(owner),
                                        owner_conversation,
                                        false,
                                    ))
                                    .await?;
                                return Ok((id, owner_conversation, false));
                            }
                            let child = tx
                                .create_conversation(ConversationOwnership::Task(owner))
                                .await?
                                .id;
                            tx.append_entry(child, note()).await?;
                            let id = tx
                                .create_task(task_create(
                                    &owned_name,
                                    serde_json::json!({ "read": child.as_number() }),
                                    TaskOwnership::Conversation(child),
                                    child,
                                    false,
                                ))
                                .await?;
                            Ok((id, child, true))
                        })
                    }),
                    &context(),
                )
                .await
                .expect("create owned work");
            let (id, into, reads) = created;
            if reads {
                conversations.push(into);
            }
            live.insert(name, (id, into));
            if reads {
                let notify = fixture.reads.wait(&format!("t{}", count - 1));
                tokio::time::timeout(Duration::from_secs(30), notify.notified())
                    .await
                    .expect("context read");
            }
        } else {
            let owners: Vec<String> = live.keys().cloned().collect();
            let ended = owners[(random.next() * owners.len() as f64) as usize].clone();
            live.remove(&ended);
            fixture.gates.open(&ended);
        }
        let state = quiet(harness).await;
        if state.idle_mismatches != 0 {
            for (id, marked, inactive) in harness.idle_marks().unwrap() {
                if marked != inactive {
                    eprintln!(
                        "step {step}: conversation {id} marked idle {marked}, inactive {inactive}"
                    );
                }
            }
        }
        assert_eq!(state.idle_mismatches, 0, "step {step}");
        full_checks = state.full_idle_checks;
    }
    let state = idle_state(harness).await;
    eprintln!("idle state {state:?}, full checks {full_checks}");
    assert!(state.contexts > 5, "{state:?}");
    assert!(state.idle_contexts > 0, "{state:?}");
    assert!(state.idle_contexts < state.contexts, "{state:?}");
    assert_eq!(state.idle_mismatches, 0);
    for name in live.keys() {
        fixture.gates.open(name);
    }
    harness.close(&context()).await.unwrap();
}
