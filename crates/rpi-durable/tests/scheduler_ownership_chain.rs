//! Deep ownership chains cost time linear in their depth (V110-02 FR-F R9;
//! port of `harness-ownership.test.ts` "tracks ownership chains deeper than
//! the call stack" and "holds an owner for work a commit creates below ended
//! tasks loaded from storage" @ fb0fe823, durable `628d8ab52` "find the
//! conversations above a changed task without walking its owner chain").
//!
//! A child task lives in its owner's conversation, so the first conversation
//! above a task is its own: the scheduler's idleness accounting starts there
//! and walks the owner *conversations* (`#addScopesAbove`), never every owner
//! task; the chain's own tasks are walked only as far as each change reaches
//! (`reindex_owned` stops at the first ancestor already indexed).

mod scheduler_support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::JsonValue;
use rpi_durable::harness::{NextTaskState, RunningTask, TaskDefinition, TaskRuntime};
use rpi_durable::ids::TaskId;
use rpi_durable::session::{SessionResult, TaskCreate, TaskOwnership, commit_fn};
use rpi_durable::storage::MemoryStorage;
use rpi_durable::types::{TaskOutcome, TaskStatus};

use scheduler_support::{context, open_with_storage, root};

/// A task that holds until its gate opens, then completes with the ending
/// its gate names; its abort handler ends it `aborted`.
struct Hold {
    gates: GateRegistry,
}

#[derive(Clone, Default)]
struct GateRegistry(Arc<std::sync::Mutex<std::collections::BTreeMap<String, Gate>>>);

#[derive(Clone, Default)]
struct Gate {
    notify: Arc<tokio::sync::Notify>,
    ending: Arc<std::sync::Mutex<Option<&'static str>>>,
}

impl GateRegistry {
    fn open(&self, name: &str, ending: &'static str) {
        let mut gates = self.0.lock().unwrap();
        let gate = gates.entry(name.to_string()).or_default();
        *gate.ending.lock().unwrap() = Some(ending);
        gate.notify.notify_one();
    }

    fn get(&self, name: &str) -> Gate {
        self.0
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default()
            .clone()
    }
}

#[async_trait]
impl TaskDefinition for Hold {
    fn name(&self) -> &str {
        "test.hold"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "hold" })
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
        let gate = self.gates.get(&name);
        let signal = runtime.signal();
        let ending = loop {
            if let Some(ending) = *gate.ending.lock().unwrap() {
                break ending;
            }
            tokio::select! {
                _ = gate.notify.notified() => {}
                _ = signal.cancelled() => break "aborted",
            }
        };
        let outcome = match ending {
            "completed" => TaskOutcome::Completed {
                result: JsonValue::Null,
            },
            "aborted" => TaskOutcome::Aborted {
                reason: None,
                result: None,
            },
            _ => TaskOutcome::Failed {
                error: rpi_durable::types::TaskOutcomeError {
                    message: "gate failed".to_string(),
                    detail: None,
                },
                result: None,
            },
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

/// `depth` tasks, each owning the next, created in one commit above a live
/// leaf; they end top-down and hold (`completing`), then the leaf completes
/// and the chain finalizes. Returns the wall time and the ownership-walk
/// steps the scheduler took.
async fn chain(depth: usize) -> (Duration, u64, rpi_durable::harness::SettledTask<JsonValue>) {
    let gates = GateRegistry::default();
    let opened = open_with_storage(
        Arc::new(MemoryStorage::new()),
        vec![Arc::new(Hold {
            gates: gates.clone(),
        }) as rpi_durable::harness::AnyTask],
    )
    .await;
    let harness = Arc::clone(&opened.harness);
    let conversation = root(&harness).await;
    let ids: Vec<TaskId> = harness
        .session()
        .commit(
            commit_fn(move |tx| {
                Box::pin(async move {
                    let mut ids = Vec::with_capacity(depth + 2);
                    let mut owner: Option<TaskId> = None;
                    for index in 0..=depth {
                        let name = if index == 0 {
                            "top".to_string()
                        } else {
                            format!("link{}", index - 1)
                        };
                        let id = tx
                            .create_task(TaskCreate {
                                kind: "test.hold".to_string(),
                                version: 1,
                                input: serde_json::json!({ "name": name }),
                                checkpoint: serde_json::json!({ "phase": "hold" }),
                                ownership: match owner {
                                    Some(owner) => TaskOwnership::Task(owner),
                                    None => TaskOwnership::Conversation(conversation),
                                },
                                conversation_id: Some(conversation),
                                background: false,
                                abandon_on_restart: false,
                                trace: Default::default(),
                                links: Vec::new(),
                            })
                            .await?;
                        ids.push(id);
                        owner = Some(id);
                    }
                    let leaf = tx
                        .create_task(TaskCreate {
                            kind: "test.hold".to_string(),
                            version: 1,
                            input: serde_json::json!({ "name": "leaf" }),
                            checkpoint: serde_json::json!({ "phase": "hold" }),
                            ownership: TaskOwnership::Task(owner.expect("depth >= 1")),
                            conversation_id: Some(conversation),
                            background: false,
                            abandon_on_restart: false,
                            trace: Default::default(),
                            links: Vec::new(),
                        })
                        .await?;
                    ids.push(leaf);
                    Ok(ids)
                })
            }),
            &context(),
        )
        .await
        .expect("create chain");
    rpi_durable::harness::scheduler::reset_ownership_steps();
    let started = Instant::now();
    harness.resume().expect("resume");
    // Every task of the chain runs its hold phase: the leaf, the deepest, is
    // reserved last.
    let leaf = ids[depth + 1];
    let harness2 = Arc::clone(&harness);
    wait_until(move || {
        let harness = Arc::clone(&harness2);
        async move {
            matches!(
                harness
                    .get_task(leaf, &context())
                    .await
                    .ok()
                    .flatten()
                    .map(|r| r.status()),
                Some(TaskStatus::Running)
            )
        }
    })
    .await;
    // They end top-down and hold; each waits for the one below to hold
    // before ending the next, as the upstream test opens the gates in order.
    for index in 0..depth {
        gates.open(&format!("link{index}"), "completed");
        let id = ids[index + 1];
        let harness3 = Arc::clone(&harness);
        wait_until(move || {
            let harness = Arc::clone(&harness3);
            async move {
                matches!(
                    harness
                        .get_task(id, &context())
                        .await
                        .ok()
                        .flatten()
                        .map(|r| r.status()),
                    Some(TaskStatus::Completing)
                )
            }
        })
        .await;
    }
    gates.open("top", "completed");
    gates.open("leaf", "completed");
    let top = ids[0];
    let settled = harness
        .wait_for_task(top, &context())
        .await
        .expect("top settles");
    eprintln!(
        "steps {} (above {}, known {}, relist {}, nearest {}, walk {}, quiet {}, load {})",
        rpi_durable::harness::scheduler::ownership_steps(),
        rpi_durable::harness::scheduler::ownership_step_sites()[0],
        rpi_durable::harness::scheduler::ownership_step_sites()[1],
        rpi_durable::harness::scheduler::ownership_step_sites()[2],
        rpi_durable::harness::scheduler::ownership_step_sites()[3],
        rpi_durable::harness::scheduler::ownership_step_sites()[4],
        rpi_durable::harness::scheduler::ownership_step_sites()[5],
        rpi_durable::harness::scheduler::ownership_step_sites()[6]
    );
    (
        started.elapsed(),
        rpi_durable::harness::scheduler::ownership_steps(),
        settled,
    )
}

async fn wait_until<F, Fut>(mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..60_000 {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("condition did not hold in time");
}

/// Upstream: "tracks ownership chains deeper than the call stack" (20,000
/// deep in 2-3 s there). The port measures the scaling instead of the wall
/// clock: doubling the depth doubles the ownership-walk steps the scheduler
/// takes, where the owner-chain walk made every change cost its depth
/// (quadratically: 4x per doubling). Red, before the fix (release mode): the
/// steps grew 3.94x per doubling (walks down 40801 → 161601, the chain
/// nearest-live lookups 20503 → 101506), and the phases measured reserving
/// the chain 10 → 35 → 143 → 623 ms and finalizing it 7.6 → 27 → 109 →
/// 472 ms for depths 100 → 800.
#[test]
fn tracks_ownership_chains_deeper_than_the_call_stack() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (small_time, small_steps, settled) = runtime.block_on(chain(200));
    assert_eq!(settled.record.status(), TaskStatus::Terminal);
    let (large_time, large_steps, settled) = runtime.block_on(chain(400));
    assert_eq!(settled.record.status(), TaskStatus::Terminal);
    eprintln!(
        "depth 200: {small_time:?}, {small_steps} steps; depth 400: {large_time:?}, {large_steps} steps (step ratio {:.2}, time ratio {:.2})",
        large_steps as f64 / small_steps as f64,
        large_time.as_secs_f64() / small_time.as_secs_f64()
    );
    // Linear: 2x the depth is about 2x the steps; the owner-chain walk was 4x.
    assert!(
        large_steps < small_steps.saturating_mul(3),
        "ownership steps grow faster than linearly: {small_steps} → {large_steps}"
    );
    assert!(
        large_time < small_time.mul_f64(3.5),
        "wall time grows faster than linearly: {small_time:?} → {large_time:?}"
    );
}
