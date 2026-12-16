//! Gates before a tool runs (spec suspendable §5; port of
//! `packages/durable/test/harness-tool-gates.test.ts` @ fb0fe823):
//! `beforeTool` sleeps, the `call` phase asked again on every wake, registry
//! changes and opens that wake parked calls, and the deadline path of such a
//! wake.

use super::generation_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use rpi_ai::types::Tool as AiTool;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::{JsonObject, JsonValue};
use rpi_durable::harness::{
    BeforeToolResult, Extension, GateSleep, Harness, HookApi, HookHandlers, ToolExecutionApi,
    ToolPark, ToolRegistration, ToolReplay, ToolReturned, ToolTask, hook,
};
use rpi_durable::ids::TaskId;
use rpi_durable::storage::MemoryStorage;
use rpi_durable::types::{Storage, TaskState};
use rpi_durable::{SignalDefinition, SignalState, define_signal};

use generation_support::{
    Script, context, done_only, empty_result, entries, execute_fn, extension, live_state,
    open_parks, open_with_storage, open_with_timing, results, root_ready, submit_input, temp_dir,
    test_models, text, text_message, text_output, tool_use_message, wait_for,
};

static APPROVAL: std::sync::LazyLock<rpi_durable::signals::SignalToken> =
    std::sync::LazyLock::new(|| {
        define_signal(SignalDefinition::new(
            "test.approval",
            1,
            serde_json::json!({
                "type": "object",
                "required": ["allow"],
                "properties": { "allow": { "type": "boolean" } }
            }),
        ))
        .expect("valid definition")
    });
const DAY: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

fn approval_key(key: &str) -> rpi_durable::signals::SignalKey {
    APPROVAL.key(key).expect("key")
}

fn allow(allow: bool) -> JsonValue {
    serde_json::json!({ "allow": allow })
}

/// A scripted `bash` call with `command`, then `done`.
fn call_then_done(command: &str) -> rpi_ai::models::Models {
    test_models(vec![
        Script::Message(tool_use_message(
            "bash",
            "c1",
            serde_json::json!({ "command": command }),
        )),
        Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
    ])
}

/// A `bash` stand-in that counts its runs.
fn bash_tool(runs: Arc<AtomicUsize>) -> ToolRegistration {
    ToolRegistration {
        tool: AiTool {
            name: "bash".to_string(),
            description: "bash".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "command": { "type": "string" } }
            }),
            constrained_sampling: None,
        },
        namespace: None,
        replay: ToolReplay::Unsafe,
        execution_mode: None,
        prepare_arguments: None,
        output_limits: None,
        structured_output_schema: None,
        callers: None,
        deferred: false,
        execute: Arc::new(generation_support::ClosureTool {
            execute: execute_fn(
                move |args: JsonObject, _api: &dyn ToolExecutionApi, _ctx: &Context| {
                    let runs = Arc::clone(&runs);
                    Box::pin(async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        Ok(text_output(&format!(
                            "ran {}",
                            args.get("command")
                                .and_then(JsonValue::as_str)
                                .unwrap_or_default()
                        )))
                    })
                },
            ),
            cancel: None,
        }),
    }
}

/// The approval gate of spec §5.1: sleeps on an approval keyed by the command,
/// with a deadline fixed at its first pass.
struct Approvals {
    passes: Arc<AtomicUsize>,
}

#[async_trait]
impl rpi_durable::harness::ToolHooks for Approvals {
    async fn before_tool(
        &self,
        call: &rpi_durable::harness::ToolHookCall,
        api: &dyn HookApi,
        ctx: &Context,
    ) -> Option<BeforeToolResult> {
        self.passes.fetch_add(1, Ordering::SeqCst);
        let key = call
            .call
            .arguments
            .get("command")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .replace(' ', "_");
        let state = api.read_signal(&APPROVAL, &key, ctx).await.ok()?;
        let now = api.now().ok()?;
        let until = api
            .memo_set(
                &format!("approvals.until.{key}"),
                JsonValue::from(now + DAY),
                ctx,
            )
            .await
            .ok()?;
        let until = until.as_f64().unwrap_or(now + DAY);
        match state {
            None => Some(BeforeToolResult {
                sleep: Some(GateSleep {
                    until: Some(until),
                    signals: Some(vec![approval_key(&key)]),
                }),
                ..Default::default()
            }),
            Some(SignalState::Expired) => Some(BeforeToolResult {
                block: Some("No approval within a day".to_string()),
                ..Default::default()
            }),
            Some(SignalState::Value { value }) => {
                if value.get("allow").and_then(JsonValue::as_bool) == Some(true) {
                    None
                } else {
                    Some(BeforeToolResult {
                        block: Some("Not approved".to_string()),
                        ..Default::default()
                    })
                }
            }
        }
    }

    async fn after_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        result: rpi_durable::harness::ToolExecutionResult,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::ToolExecutionResult> {
        Some(result)
    }
}

fn approvals_extension(passes: Arc<AtomicUsize>) -> Extension {
    Extension {
        name: "approvals".to_string(),
        hooks: vec![hook(
            &ToolTask,
            HookHandlers::Tool(Arc::new(Approvals { passes })),
        )],
        ..Extension::default()
    }
}

/// The task of the root's first tool slot, once it sleeps at its gates.
async fn gated(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    root: rpi_durable::ids::ConversationId,
) -> TaskId {
    let id: Arc<std::sync::Mutex<Option<TaskId>>> = Arc::new(std::sync::Mutex::new(None));
    wait_for(|| {
        let id = Arc::clone(&id);
        let harness = Arc::clone(harness);
        async move {
            let live = live_state(&harness, &root).await;
            let slot = live.tools.and_then(|slots| slots.into_iter().next());
            match slot {
                Some(slot)
                    if slot.progress.status == rpi_durable::harness::ToolSlotStatus::Sleeping =>
                {
                    let task_id = slot.task_id.expect("started call");
                    *id.lock().unwrap() = Some(task_id);
                    true
                }
                _ => false,
            }
        }
    })
    .await;
    id.lock().unwrap().expect("gated call")
}

// ---------------------------------------------------------------------------
// a beforeTool sleep
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_before_tool_sleep_parks_the_call_before_it_runs_and_runs_it_once_approved() {
    let runs = Arc::new(AtomicUsize::new(0));
    let passes = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            approvals_extension(Arc::clone(&passes)),
        ],
        call_then_done("rm -rf build"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = gated(&opened.harness, conversation.id()).await;
    let record = opened
        .harness
        .get_task(id, &context())
        .await
        .unwrap()
        .unwrap();
    let TaskState::Sleeping {
        checkpoint,
        until,
        signals,
    } = record.state
    else {
        panic!("wanted a sleeping gate, got {record:?}");
    };
    assert_eq!(checkpoint, serde_json::json!({ "phase": "call" }));
    assert!(
        until.is_some_and(|until| until > 0.0),
        "a deadline fixed at the first pass"
    );
    assert_eq!(signals, Some(vec![approval_key("rm_-rf_build")]));
    wait_for(|| async { !opened.harness.wake().active }).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    opened
        .harness
        .signal(id, &APPROVAL, "rm_-rf_build", &allow(true), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(passes.load(Ordering::SeqCst), 2);
    assert_eq!(
        text(&results(&entries(&conversation).await)[0]),
        "ran rm -rf build"
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_before_tool_sleep_blocks_on_a_denial_and_on_the_deadline_after_which_a_late_answer_is_closed()
 {
    for outcome in ["denied", "expired"] {
        let runs = Arc::new(AtomicUsize::new(0));
        let offset = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let base = Instant::now();
        let offset_for_now = Arc::clone(&offset);
        let opened = open_with_timing(
            Arc::new(MemoryStorage::new()),
            vec![
                extension("test", vec![bash_tool(Arc::clone(&runs))]),
                approvals_extension(Arc::new(AtomicUsize::new(0))),
            ],
            None,
            rpi_durable::harness::ModelsSource::Fixed(call_then_done("rm -rf build")),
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
        let id = gated(&opened.harness, conversation.id()).await;
        if outcome == "denied" {
            opened
                .harness
                .signal(id, &APPROVAL, "rm_-rf_build", &allow(false), &context())
                .await
                .unwrap();
        } else {
            offset.store(DAY as u64, Ordering::SeqCst);
            opened.harness.resume().unwrap();
        }
        assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(
            text(&results(&entries(&conversation).await)[0]).contains(if outcome == "denied" {
                "Not approved"
            } else {
                "No approval within a day"
            }),
            "{outcome}"
        );
        if outcome == "expired" {
            assert_eq!(
                opened
                    .harness
                    .signal(id, &APPROVAL, "rm_-rf_build", &allow(true), &context())
                    .await
                    .unwrap(),
                rpi_durable::SignalResult::Closed
            );
        }
        opened.harness.close(&context()).await.unwrap();
    }
}

/// A `beforeTool` hook that counts its passes and decides nothing.
struct Quiet {
    count: Arc<AtomicUsize>,
    decide: Option<Arc<dyn Fn(usize) -> Option<GateSleep> + Send + Sync>>,
}

#[async_trait]
impl rpi_durable::harness::ToolHooks for Quiet {
    async fn before_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<BeforeToolResult> {
        let pass = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        self.decide.as_ref().and_then(|decide| {
            decide(pass).map(|sleep| BeforeToolResult {
                sleep: Some(sleep),
                ..Default::default()
            })
        })
    }

    async fn after_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        result: rpi_durable::harness::ToolExecutionResult,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::ToolExecutionResult> {
        Some(result)
    }
}

fn quiet_extension(
    name: &str,
    count: Arc<AtomicUsize>,
    decide: Option<Arc<dyn Fn(usize) -> Option<GateSleep> + Send + Sync>>,
) -> Extension {
    Extension {
        name: name.to_string(),
        hooks: vec![hook(
            &ToolTask,
            HookHandlers::Tool(Arc::new(Quiet { count, decide })),
        )],
        ..Extension::default()
    }
}

#[tokio::test]
async fn a_wake_asks_every_gate_again_in_extension_order_and_stops_at_the_first_that_sleeps() {
    let runs = Arc::new(AtomicUsize::new(0));
    let passes = Arc::new(AtomicUsize::new(0));
    let quiet = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            approvals_extension(Arc::clone(&passes)),
            quiet_extension("quiet-hours", Arc::clone(&quiet), None),
        ],
        call_then_done("rm -rf build"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let id = gated(&opened.harness, conversation.id()).await;
    assert_eq!(
        (passes.load(Ordering::SeqCst), quiet.load(Ordering::SeqCst)),
        (1, 0)
    );
    opened
        .harness
        .signal(id, &APPROVAL, "rm_-rf_build", &allow(true), &context())
        .await
        .unwrap();
    submission.wait(&context()).await.unwrap();
    assert_eq!(
        (
            passes.load(Ordering::SeqCst),
            quiet.load(Ordering::SeqCst),
            runs.load(Ordering::SeqCst)
        ),
        (2, 1, 1)
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn a_before_tool_sleep_that_waits_for_nothing_ends_the_call_invalid_park() {
    let runs = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            quiet_extension(
                "bad",
                Arc::new(AtomicUsize::new(0)),
                Some(Arc::new(|_pass| Some(GateSleep::default()))),
            ),
        ],
        call_then_done("rm -rf build"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    assert!(
        text(&results(&entries(&conversation).await)[0]).contains("cannot wait at its gates"),
        "{}",
        text(&results(&entries(&conversation).await)[0])
    );
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// registry changes and opens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn registry_changes_wake_a_call_parked_at_its_gates_so_the_gates_installed_then_decide() {
    let runs = Arc::new(AtomicUsize::new(0));
    let passes = Arc::new(AtomicUsize::new(0));
    let gate = approvals_extension(Arc::clone(&passes));
    let opened = open_parks(
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            gate.clone(),
        ],
        call_then_done("rm -rf build"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    gated(&opened.harness, conversation.id()).await;
    // Another extension installed: asked again, and still asleep.
    rpi_durable::harness::Registry::install(
        opened.registry.as_ref(),
        Extension {
            name: "other".to_string(),
            ..Extension::default()
        },
    )
    .unwrap();
    let passes_copy = Arc::clone(&passes);
    wait_for(|| async { passes_copy.load(Ordering::SeqCst) == 2 }).await;
    // The gate uninstalled: the next pass runs the call.
    rpi_durable::harness::Registry::uninstall(opened.registry.as_ref(), &gate);
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        (passes.load(Ordering::SeqCst), runs.load(Ordering::SeqCst)),
        (2, 1)
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn registry_changes_wake_a_sleep_committed_under_a_snapshot_a_publication_replaced_while_the_gate_ran()
 {
    let passes = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let slow = {
        let passes = Arc::clone(&passes);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Extension {
            name: "slow".to_string(),
            hooks: vec![hook(
                &ToolTask,
                HookHandlers::Tool(Arc::new(SlowGate {
                    passes,
                    entered,
                    release,
                })),
            )],
            ..Extension::default()
        }
    };
    let opened = open_parks(
        vec![
            extension("test", vec![bash_tool(Arc::new(AtomicUsize::new(0)))]),
            slow,
        ],
        call_then_done("rm -rf build"),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    entered.notified().await;
    rpi_durable::harness::Registry::install(
        opened.registry.as_ref(),
        Extension {
            name: "other".to_string(),
            ..Extension::default()
        },
    )
    .unwrap();
    release.notify_waiters();
    // The first sleep is woken at once; the second one waits for its key.
    let id = gated(&opened.harness, conversation.id()).await;
    let passes_copy = Arc::clone(&passes);
    wait_for(|| async { passes_copy.load(Ordering::SeqCst) == 2 }).await;
    opened
        .harness
        .signal(id, &APPROVAL, "k2", &allow(true), &context())
        .await
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(passes.load(Ordering::SeqCst), 3);
    opened.harness.close(&context()).await.unwrap();
}

/// A gate that holds its first pass until released, then sleeps on `k<n>`
/// until its third pass.
struct SlowGate {
    passes: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl rpi_durable::harness::ToolHooks for SlowGate {
    async fn before_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<BeforeToolResult> {
        let pass = self.passes.fetch_add(1, Ordering::SeqCst) + 1;
        if pass == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        (pass < 3).then(|| BeforeToolResult {
            sleep: Some(GateSleep {
                until: None,
                signals: Some(vec![approval_key(&format!("k{pass}"))]),
            }),
            ..Default::default()
        })
    }

    async fn after_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        result: rpi_durable::harness::ToolExecutionResult,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::ToolExecutionResult> {
        Some(result)
    }
}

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
async fn opens_wake_a_call_parked_at_its_gates_before_its_deadline_so_a_gate_removed_meanwhile_lets_it_run()
 {
    let dir = temp_dir("gates-open");
    let path = dir.join("session.sqlite");
    let passes = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let with_gate = || {
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            approvals_extension(Arc::clone(&passes)),
        ]
    };
    let first = open_with_storage(
        open_sqlite(&path).await,
        with_gate(),
        None,
        call_then_done("rm -rf build"),
    )
    .await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    gated(&first.harness, conversation.id()).await;
    first.harness.close(&context()).await.unwrap();
    // The next process installs no approvals: the call runs at open, no
    // signal, no deadline.
    let second = open_with_storage(
        open_sqlite(&path).await,
        vec![extension("test", vec![bash_tool(Arc::clone(&runs))])],
        None,
        done_only(),
    )
    .await;
    second.harness.resume().unwrap();
    let submission = second
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        (passes.load(Ordering::SeqCst), runs.load(Ordering::SeqCst)),
        (1, 1)
    );
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn opens_leave_a_call_parked_in_execute_alone() {
    let dir = temp_dir("gates-parked");
    let path = dir.join("session.sqlite");
    let runs = Arc::new(AtomicUsize::new(0));
    let parking = {
        let runs = Arc::clone(&runs);
        ToolRegistration {
            tool: AiTool {
                name: "bash".to_string(),
                description: "bash".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } }
                }),
                constrained_sampling: None,
            },
            namespace: None,
            replay: ToolReplay::Unsafe,
            execution_mode: None,
            prepare_arguments: None,
            output_limits: None,
            structured_output_schema: None,
            callers: None,
            deferred: false,
            execute: Arc::new(generation_support::ClosureTool {
                execute: execute_fn(
                    move |_args: JsonObject, api: &dyn ToolExecutionApi, _ctx: &Context| {
                        let runs = Arc::clone(&runs);
                        Box::pin(async move {
                            runs.fetch_add(1, Ordering::SeqCst);
                            if api.wake().is_none() {
                                Ok(ToolReturned::Park(ToolPark::Sleep {
                                    checkpoint: None,
                                    until: None,
                                    signals: Some(vec![approval_key("done")]),
                                }))
                            } else {
                                Ok(empty_result())
                            }
                        })
                    },
                ),
                cancel: None,
            }),
        }
    };
    let setup = || vec![extension("test", vec![parking.clone()])];
    let first = open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        call_then_done("rm -rf build"),
    )
    .await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    submit_input(&conversation, "go").await;
    let id = gated(&first.harness, conversation.id()).await;
    rpi_durable::harness::Registry::install(
        first.registry.as_ref(),
        Extension {
            name: "other".to_string(),
            ..Extension::default()
        },
    )
    .unwrap();
    first.harness.close(&context()).await.unwrap();
    let second = open_with_storage(open_sqlite(&path).await, setup(), None, done_only()).await;
    second.harness.resume().unwrap();
    wait_for(|| async { !second.harness.wake().active }).await;
    let record = second
        .harness
        .get_task(id, &context())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            &record.state,
            TaskState::Sleeping { checkpoint, .. }
                if checkpoint.get("phase").and_then(JsonValue::as_str) == Some("parked")
        ),
        "{:?}",
        record.state
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn opens_take_the_deadline_path_for_a_gate_whose_deadline_passed_so_its_keys_expire() {
    let dir = temp_dir("gates-deadline");
    let path = dir.join("session.sqlite");
    let offset = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let passes = Arc::new(AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let setup = || {
        vec![
            extension("test", vec![bash_tool(Arc::clone(&runs))]),
            approvals_extension(Arc::clone(&passes)),
        ]
    };
    let clock = || {
        let offset = Arc::clone(&offset);
        let base = Instant::now();
        Arc::new(move || base.elapsed().as_millis() as f64 + offset.load(Ordering::SeqCst) as f64)
    };
    let first = open_with_timing(
        open_sqlite(&path).await,
        setup(),
        None,
        rpi_durable::harness::ModelsSource::Fixed(call_then_done("rm -rf build")),
        None,
        Some(clock()),
        None,
    )
    .await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let id = gated(&first.harness, conversation.id()).await;
    first.harness.close(&context()).await.unwrap();
    // Reopened after the deadline: the open's wake expires the key, and the
    // gate blocks.
    offset.store((2.0 * DAY) as u64, Ordering::SeqCst);
    let second = open_with_timing(
        open_sqlite(&path).await,
        setup(),
        None,
        rpi_durable::harness::ModelsSource::Fixed(done_only()),
        None,
        Some(clock()),
        None,
    )
    .await;
    second.harness.resume().unwrap();
    let submission = second
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(passes.load(Ordering::SeqCst), 2);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    let conversation = root_ready(&second.harness).await;
    assert!(
        text(&results(&entries(&conversation).await)[0]).contains("No approval within a day"),
        "{}",
        text(&results(&entries(&conversation).await)[0])
    );
    assert_eq!(
        second
            .harness
            .signal(id, &APPROVAL, "rm_-rf_build", &allow(true), &context())
            .await
            .unwrap(),
        rpi_durable::SignalResult::Closed
    );
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
