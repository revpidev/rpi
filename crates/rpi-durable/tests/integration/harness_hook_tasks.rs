//! Hooks that start tasks (spec suspendable §6; port of
//! `packages/durable/test/harness-hook-tasks.test.ts` @ fb0fe823):
//! `afterTools` tasks that end the run or answer it with a steer, and
//! `onYield` tasks that decide whether an answer stands while the run's
//! inputs stay open.

use super::generation_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_ai::types::{Message, Tool as AiTool};
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::JsonValue;
use rpi_durable::harness::{
    AnyTask, Extension, GenerationHooks, GenerationTask, HookApi, HookHandlers, HookTask,
    HookTasks, LIVE_DOC, NextTaskState, RunningTask, SchedulerOutcome, TaskDefinition, TaskRuntime,
    WhenBusy, YieldDecision, hook, settle_scheduler_outcome,
};
use rpi_durable::ids::TaskId;
use rpi_durable::session::{DocOwner, SessionError, SessionResult, Transaction, commit_fn};
use rpi_durable::types::{Storage, StorageExt, StorageWrite, TaskOutcome, TaskRecord, TaskState};
use rpi_durable::{SignalDefinition, define_signal};

use generation_support::{
    Script, context, done_only, empty_result, entries, open_parks, open_with_storage, root_ready,
    submit_input, temp_dir, test_models, text_message, tool_use_message, wait_for,
};

static GO: std::sync::LazyLock<rpi_durable::signals::SignalToken> =
    std::sync::LazyLock::new(|| {
        define_signal(SignalDefinition::new(
            "test.go",
            1,
            serde_json::json!({ "type": "object", "additionalProperties": false }),
        ))
        .expect("valid definition")
    });

/// A scripted `noop` call, then `done`.
fn call_then(responses: Vec<&str>) -> rpi_ai::models::Models {
    let mut scripts = vec![Script::Message(tool_use_message(
        "noop",
        "c1",
        serde_json::json!({}),
    ))];
    for text in responses {
        scripts.push(Script::Message(text_message(
            text,
            rpi_ai::types::StopReason::Stop,
        )));
    }
    test_models(scripts)
}

/// What a hook task completes with, and an optional steer it submits in its
/// terminal commit.
#[derive(Clone)]
struct Plan {
    result: JsonValue,
    steer: Option<String>,
    gate: Option<Arc<tokio::sync::Notify>>,
}

/// A task that waits for its plan's gate, submits its steer, and completes
/// with its plan's result.
struct Decider {
    plan: Plan,
    yields: Arc<Mutex<Vec<Option<JsonValue>>>>,
}

#[async_trait]
impl TaskDefinition for Decider {
    fn name(&self) -> &str {
        "test.decider"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "decide" })
    }
    async fn run_phase(
        &self,
        _phase: &str,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        if let Some(gate) = &self.plan.gate {
            let signal = runtime.signal();
            tokio::select! {
                _ = gate.notified() => {}
                _ = signal.cancelled() => return Err(SessionError::Aborted),
            }
        }
        // The answer a yield task decides about is in `run.yield`.
        let live = runtime
            .snapshot(
                &LIVE_DOC,
                DocOwner::Conversation(runtime.conversation_id()),
                ctx,
            )
            .await?;
        let answer = live.and_then(|live| {
            live.get("run")
                .and_then(|run| run.get("yield"))
                .and_then(|y| y.get("answer"))
                .cloned()
        });
        self.yields.lock().unwrap().push(answer);
        let handle = runtime
            .conversation(runtime.conversation_id(), ctx)
            .await?
            .expect("conversation handle");
        let plan = self.plan.clone();
        runtime
            .commit(
                Arc::new(move |tx: &mut Transaction, _current| {
                    let handle = Arc::clone(&handle);
                    let plan = plan.clone();
                    Box::pin(async move {
                        if let Some(steer) = &plan.steer {
                            handle
                                .admit(
                                    tx,
                                    rpi_durable::harness::SubmissionDraft::Input(
                                        rpi_durable::harness::InputSubmissionDraft {
                                            request_id: None,
                                            notify: None,
                                            content: rpi_ai::types::UserContent::Text(
                                                steer.clone(),
                                            ),
                                            when_busy: Some(WhenBusy::Steer),
                                            when_idle: None,
                                            entry: None,
                                            on_abort: None,
                                        },
                                    ),
                                )
                                .await?;
                        }
                        Ok(Some(NextTaskState::Terminal {
                            outcome: TaskOutcome::Completed {
                                result: plan.result.clone(),
                            },
                        }))
                    })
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

/// A generation hook that asks for `task` on its first pass only.
struct AskOnce {
    hook_name: &'static str,
    task: AnyTask,
    asked: Arc<AtomicUsize>,
    /// Asks on every pass (the recovery test); otherwise on the first only.
    always: bool,
    /// Holds the first pass until released (recovery tests).
    hold: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl GenerationHooks for AskOnce {
    async fn before_request(
        &self,
        request: rpi_durable::harness::RequestMessages,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::RequestMessages> {
        Some(request)
    }
    async fn after_response(
        &self,
        _message: &rpi_ai::types::AssistantMessage,
        _api: &dyn HookApi,
        _context: &Context,
    ) {
    }
    async fn on_yield(
        &self,
        _answer: &rpi_ai::types::AssistantMessage,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<YieldDecision> {
        if self.hook_name != "onYield" {
            return None;
        }
        self.ask()
            .await
            .map(|tasks| YieldDecision::Tasks(tasks.tasks))
    }
    async fn after_tools(
        &self,
        _assistant: rpi_durable::ids::EntryId,
        _results: &[rpi_durable::ids::EntryId],
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<HookTasks> {
        if self.hook_name != "afterTools" {
            return None;
        }
        self.ask().await
    }
}

impl AskOnce {
    async fn ask(&self) -> Option<HookTasks> {
        let asked = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        if asked == 1
            && let Some(hold) = &self.hold
        {
            hold.notified().await;
        }
        (asked == 1 || self.always).then(|| HookTasks {
            tasks: vec![HookTask {
                task: Arc::clone(&self.task),
                input: JsonValue::Null,
            }],
        })
    }
}

fn noop_tool() -> rpi_durable::harness::ToolRegistration {
    rpi_durable::harness::ToolRegistration {
        tool: AiTool {
            name: "noop".to_string(),
            description: "noop".to_string(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            constrained_sampling: None,
        },
        namespace: None,
        replay: rpi_durable::harness::ToolReplay::Unsafe,
        execution_mode: None,
        prepare_arguments: None,
        output_limits: None,
        structured_output_schema: None,
        callers: None,
        deferred: false,
        execute: Arc::new(generation_support::ClosureTool {
            execute: generation_support::execute_fn(|_args, _api, _ctx| {
                Box::pin(async move { Ok(empty_result()) })
            }),
            cancel: None,
        }),
    }
}

/// An extension with the noop tool, the decider task and a hook named
/// `hook` that asks for the decider once.
fn deciders_extension(
    hook_name: &'static str,
    decider: AnyTask,
    asked: Arc<AtomicUsize>,
    hold: Option<Arc<tokio::sync::Notify>>,
) -> Extension {
    deciders_extension_with(hook_name, decider, asked, false, hold)
}

/// As [`deciders_extension`], with the hook asking on every pass when
/// `always`.
fn deciders_extension_with(
    hook_name: &'static str,
    decider: AnyTask,
    asked: Arc<AtomicUsize>,
    always: bool,
    hold: Option<Arc<tokio::sync::Notify>>,
) -> Extension {
    Extension {
        name: "deciders".to_string(),
        tools: vec![noop_tool()],
        tasks: vec![Arc::clone(&decider)],
        hooks: vec![hook(
            &GenerationTask,
            HookHandlers::Generation(Arc::new(AskOnce {
                hook_name,
                task: decider,
                asked,
                always,
                hold,
            })),
        )],
        ..Extension::default()
    }
}

fn decider(plan: Plan, yields: Arc<Mutex<Vec<Option<JsonValue>>>>) -> AnyTask {
    Arc::new(Decider { plan, yields })
}

async fn texts(conversation: &Arc<dyn rpi_durable::harness::Conversation>) -> Vec<String> {
    entries(conversation)
        .await
        .into_iter()
        .filter_map(|entry| {
            let message = entry.model?.into_iter().next()?;
            match message {
                Message::User(user) => match user.content {
                    rpi_ai::types::UserContent::Text(text) => Some(text),
                    rpi_ai::types::UserContent::Blocks(_) => None,
                },
                Message::Assistant(assistant) => {
                    assistant
                        .content
                        .into_iter()
                        .find_map(|content| match content {
                            rpi_ai::types::AssistantContent::Text(text) => Some(text.text),
                            _ => None,
                        })
                }
                _ => None,
            }
        })
        .collect()
}

async fn run_yield_answer(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    root: rpi_durable::ids::ConversationId,
) -> Option<JsonValue> {
    generation_support::live_state(harness, &root)
        .await
        .run
        .and_then(|run| run.yield_)
        .map(|y| JsonValue::from(y.answer.get()))
}

async fn wait_yielding(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    root: rpi_durable::ids::ConversationId,
) {
    let harness = Arc::clone(harness);
    wait_for(move || {
        let harness = Arc::clone(&harness);
        async move { run_yield_answer(&harness, root).await.is_some() }
    })
    .await;
}

// ---------------------------------------------------------------------------
// afterTools tasks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn after_tools_tasks_end_the_run_with_terminate_as_a_round_whose_calls_all_asked_to_terminate()
 {
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "afterTools",
            decider(
                Plan {
                    result: serde_json::json!({ "terminate": true }),
                    steer: None,
                    gate: None,
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        call_then(vec![]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let settled = submission.wait(&context()).await.unwrap();
    assert_eq!(settled.status(), "done");
    // Answered with the tool-calling answer; no further request.
    let records = entries(&conversation).await;
    let assistant = records
        .iter()
        .find(|entry| entry.kind == "pi.assistant")
        .expect("assistant");
    let answer = match &settled {
        rpi_durable::types::SubmissionRecord::Input {
            status: rpi_durable::types::InputSubmissionStatus::Done { answer, .. },
            ..
        } => *answer,
        other => panic!("{other:?}"),
    };
    assert_eq!(answer, assistant.id);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn after_tools_tasks_answer_the_run_with_a_steer_the_next_request_sees() {
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "afterTools",
            decider(
                Plan {
                    result: JsonValue::Null,
                    steer: Some("also check the tests".to_string()),
                    gate: None,
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        call_then(vec!["checked"]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        texts(&conversation).await,
        vec!["go", "also check the tests", "checked"]
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn after_tools_tasks_report_a_result_that_is_no_after_tools_decision_and_go_on() {
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "afterTools",
            decider(
                Plan {
                    result: serde_json::json!({ "continue": "x" }),
                    steer: None,
                    gate: None,
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        call_then(vec!["done"]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert!(
        opened
            .reports
            .entries()
            .iter()
            .any(|error| error.contains("completed with no AfterToolsDecision")),
        "{:?}",
        opened.reports.entries()
    );
    assert_eq!(texts(&conversation).await, vec!["go", "done"]);
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// onYield tasks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn on_yield_tasks_keep_the_inputs_open_while_they_decide_and_continue_the_run_with_continue()
{
    let gate = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicUsize::new(0));
    let yields = Arc::new(Mutex::new(Vec::new()));
    let opened = open_parks(
        vec![deciders_extension(
            "onYield",
            decider(
                Plan {
                    result: serde_json::json!({ "continue": "review: add a test" }),
                    steer: None,
                    gate: Some(Arc::clone(&gate)),
                },
                Arc::clone(&yields),
            ),
            Arc::clone(&asked),
            None,
        )],
        test_models(vec![
            Script::Message(text_message("first", rpi_ai::types::StopReason::Stop)),
            Script::Message(text_message("second", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    wait_yielding(&opened.harness, conversation.id()).await;
    // The answer is appended, the input not yet answered.
    assert_eq!(
        submission.status(&context()).await.unwrap().status(),
        "placed"
    );
    gate.notify_one();
    let settled = submission.wait(&context()).await.unwrap();
    assert_eq!(
        texts(&conversation).await,
        vec!["go", "first", "review: add a test", "second"]
    );
    let records = entries(&conversation).await;
    let second = records.last().unwrap().id;
    let answer = match &settled {
        rpi_durable::types::SubmissionRecord::Input {
            status: rpi_durable::types::InputSubmissionStatus::Done { answer, .. },
            ..
        } => *answer,
        other => panic!("{other:?}"),
    };
    assert_eq!(answer, second);
    let first = records
        .iter()
        .find(|entry| {
            entry.model.as_ref().and_then(|messages| messages.first()).is_some_and(|message| {
                matches!(
                    message,
                    Message::Assistant(assistant)
                        if assistant.content.iter().any(|content| matches!(content, rpi_ai::types::AssistantContent::Text(text) if text.text == "first"))
                )
            })
        })
        .unwrap()
        .id;
    assert_eq!(
        *yields.lock().unwrap(),
        vec![Some(JsonValue::from(first.get()))]
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn on_yield_tasks_ignore_a_continuation_that_holds_no_valid_user_input() {
    for input in [
        serde_json::json!(5),
        serde_json::json!([]),
        serde_json::json!([{ "type": "text" }]),
        serde_json::json!([{ "type": "image", "data": "x" }]),
    ] {
        let asked = Arc::new(AtomicUsize::new(0));
        let opened = open_parks(
            vec![deciders_extension(
                "onYield",
                decider(
                    Plan {
                        result: serde_json::json!({ "continue": input }),
                        steer: None,
                        gate: None,
                    },
                    Arc::new(Mutex::new(Vec::new())),
                ),
                Arc::clone(&asked),
                None,
            )],
            test_models(vec![Script::Message(text_message(
                "first",
                rpi_ai::types::StopReason::Stop,
            ))]),
        )
        .await;
        let conversation = root_ready(&opened.harness).await;
        let submission = submit_input(&conversation, "go").await;
        assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
        assert_eq!(texts(&conversation).await, vec!["go", "first"]);
        opened.harness.close(&context()).await.unwrap();
    }
}

/// An `afterRun` hook recording `run.yield` at the time it is asked.
struct AfterRunRecorder {
    asked: Arc<Mutex<Vec<Option<JsonValue>>>>,
}

#[async_trait]
impl GenerationHooks for AfterRunRecorder {
    async fn before_request(
        &self,
        request: rpi_durable::harness::RequestMessages,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::RequestMessages> {
        Some(request)
    }
    async fn after_response(
        &self,
        _message: &rpi_ai::types::AssistantMessage,
        _api: &dyn HookApi,
        _context: &Context,
    ) {
    }
    async fn on_yield(
        &self,
        _answer: &rpi_ai::types::AssistantMessage,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<YieldDecision> {
        None
    }

    async fn after_tools(
        &self,
        _assistant: rpi_durable::ids::EntryId,
        _results: &[rpi_durable::ids::EntryId],
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<HookTasks> {
        None
    }

    fn has_after_run(&self) -> bool {
        true
    }

    async fn after_run(
        &self,
        _run: rpi_durable::harness::RunSummary,
        api: &dyn HookApi,
        ctx: &Context,
    ) -> Option<HookTasks> {
        let live = api
            .snapshot(
                &LIVE_DOC,
                DocOwner::Conversation(api.conversation_id()),
                ctx,
            )
            .await
            .ok()
            .flatten();
        self.asked.lock().unwrap().push(live.and_then(|live| {
            live.get("run")
                .and_then(|run| run.get("yield"))
                .and_then(|y| y.get("answer"))
                .cloned()
        }));
        None
    }
}

#[tokio::test]
async fn on_yield_tasks_let_an_answer_that_stands_run_its_after_run_tasks_next_without_run_yield() {
    let asked = Arc::new(AtomicUsize::new(0));
    let after_run = Arc::new(Mutex::new(Vec::new()));
    let opened = open_parks(
        vec![
            deciders_extension(
                "onYield",
                decider(
                    Plan {
                        result: JsonValue::Null,
                        steer: None,
                        gate: None,
                    },
                    Arc::new(Mutex::new(Vec::new())),
                ),
                Arc::clone(&asked),
                None,
            ),
            Extension {
                name: "after-run".to_string(),
                hooks: vec![hook(
                    &GenerationTask,
                    HookHandlers::Generation(Arc::new(AfterRunRecorder {
                        asked: Arc::clone(&after_run),
                    })),
                )],
                ..Extension::default()
            },
        ],
        test_models(vec![Script::Message(text_message(
            "first",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    conversation.wait_for_idle(&context()).await.unwrap();
    assert_eq!(*after_run.lock().unwrap(), vec![None]);
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn on_yield_tasks_let_the_answer_stand_without_a_continuation() {
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "onYield",
            decider(
                Plan {
                    result: JsonValue::Null,
                    steer: None,
                    gate: None,
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        test_models(vec![Script::Message(text_message(
            "first",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let settled = submission.wait(&context()).await.unwrap();
    assert_eq!(settled.status(), "done");
    assert_eq!(texts(&conversation).await, vec!["go", "first"]);
    assert!(
        generation_support::live_state(&opened.harness, &conversation.id())
            .await
            .run
            .is_none()
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn on_yield_tasks_lose_their_continuation_to_a_user_message_queued_meanwhile() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "onYield",
            decider(
                Plan {
                    result: serde_json::json!({ "continue": "review: add a test" }),
                    steer: None,
                    gate: Some(Arc::clone(&gate)),
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        test_models(vec![
            Script::Message(text_message("first", rpi_ai::types::StopReason::Stop)),
            Script::Message(text_message("to you", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    wait_yielding(&opened.harness, conversation.id()).await;
    let queued = conversation
        .submit(
            rpi_durable::harness::SubmissionDraft::Input(
                rpi_durable::harness::InputSubmissionDraft {
                    request_id: None,
                    notify: None,
                    content: rpi_ai::types::UserContent::Text("a question".to_string()),
                    when_busy: Some(WhenBusy::FollowUp),
                    when_idle: None,
                    entry: None,
                    on_abort: None,
                },
            ),
            &context(),
        )
        .await
        .unwrap();
    gate.notify_one();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(queued.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(
        texts(&conversation).await,
        vec!["go", "first", "a question", "to you"]
    );
    opened.harness.close(&context()).await.unwrap();
}

#[tokio::test]
async fn on_yield_tasks_settle_the_inputs_done_with_the_answer_when_the_run_is_aborted_while_they_decide()
 {
    let gate = Arc::new(tokio::sync::Notify::new());
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "onYield",
            decider(
                Plan {
                    result: serde_json::json!({ "continue": "never" }),
                    steer: None,
                    gate: Some(Arc::clone(&gate)),
                },
                Arc::new(Mutex::new(Vec::new())),
            ),
            Arc::clone(&asked),
            None,
        )],
        test_models(vec![Script::Message(text_message(
            "first",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    wait_yielding(&opened.harness, conversation.id()).await;
    let generation = opened
        .harness
        .inspect(&context())
        .await
        .unwrap()
        .tasks
        .into_iter()
        .find(|task| {
            task.record.kind == "pi.generation" && task.record.conversation_id == conversation.id()
        })
        .map(|task| task.record.id)
        .expect("the yielding generation is live");
    conversation
        .abort(&context(), generation_support::abort_options())
        .await
        .unwrap();
    let settled = submission.wait(&context()).await.unwrap();
    assert_eq!(settled.status(), "done");
    // The generation ends `aborted`, without the final boundary of a completed
    // answer (upstream's abort handler for `yield`).
    let record = opened
        .harness
        .get_task(generation, &context())
        .await
        .unwrap()
        .expect("the generation record is kept");
    assert!(
        matches!(
            record.state,
            rpi_durable::types::TaskState::Terminal {
                outcome: TaskOutcome::Aborted { .. }
            }
        ),
        "{:?}",
        record.state
    );
    let live = generation_support::live_state(&opened.harness, &conversation.id()).await;
    assert!(live.run.is_none());
    assert!(live.run_failure.is_none());
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// recovery
// ---------------------------------------------------------------------------

/// A decider that parks on `GO` until a delivery, then completes with `result`.
struct ParkingDecider {
    result: JsonValue,
}

#[async_trait]
impl TaskDefinition for ParkingDecider {
    fn name(&self) -> &str {
        "test.parking-decider"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "park" })
    }
    async fn run_phase(
        &self,
        phase: &str,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
    ) -> SessionResult<()> {
        let next = match phase {
            "park" => NextTaskState::Sleeping {
                checkpoint: serde_json::json!({ "phase": "done" }),
                until: None,
                signals: Some(vec![GO.key("go").unwrap()]),
            },
            _ => NextTaskState::Terminal {
                outcome: TaskOutcome::Completed {
                    result: self.result.clone(),
                },
            },
        };
        runtime
            .commit(
                Arc::new(move |_tx, _current| {
                    let next = next.clone();
                    Box::pin(async move { Ok(Some(next)) })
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
async fn recovery_asks_the_after_tools_hooks_again_after_a_crash_before_their_tasks_exist_not_after()
 {
    let dir = temp_dir("hook-tasks-crash");
    let path = dir.join("session.sqlite");
    let asked = Arc::new(AtomicUsize::new(0));
    let hold = Arc::new(tokio::sync::Notify::new());
    let decider_task: AnyTask = Arc::new(ParkingDecider {
        result: JsonValue::Null,
    });
    let setup = || {
        vec![deciders_extension_with(
            "afterTools",
            Arc::clone(&decider_task),
            Arc::clone(&asked),
            true,
            Some(Arc::clone(&hold)),
        )]
    };
    let crashed = open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        call_then(vec!["done"]),
    )
    .await;
    crashed.harness.resume().unwrap();
    let conversation = root_ready(&crashed.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    let asked_copy = Arc::clone(&asked);
    wait_for(|| {
        let asked = Arc::clone(&asked_copy);
        async move { asked.load(Ordering::SeqCst) == 1 }
    })
    .await;
    let next = open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        call_then(vec!["done"]),
    )
    .await;
    next.harness.resume().unwrap();
    // Asked again: nothing was created before the crash.
    let asked_copy = Arc::clone(&asked);
    wait_for(|| {
        let asked = Arc::clone(&asked_copy);
        async move { asked.load(Ordering::SeqCst) == 2 }
    })
    .await;
    let decider_id: Arc<Mutex<Option<TaskId>>> = Arc::new(Mutex::new(None));
    let next_harness = Arc::clone(&next.harness);
    wait_for(|| {
        let next_harness = Arc::clone(&next_harness);
        let decider_id = Arc::clone(&decider_id);
        async move {
            let inspection = next_harness.inspect(&context()).await.unwrap();
            let found = inspection
                .tasks
                .iter()
                .find(|task| task.record.kind == "test.parking-decider")
                .map(|task| task.record.id);
            match found {
                Some(id) => {
                    let record = next_harness
                        .get_task(id, &context())
                        .await
                        .unwrap()
                        .unwrap();
                    if record.status() == rpi_durable::types::TaskStatus::Sleeping {
                        *decider_id.lock().unwrap() = Some(id);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        }
    })
    .await;
    let decider_id = decider_id.lock().unwrap().expect("sleeping decider");
    // With the task waiting, the next process resumes the wait without asking.
    next.harness.close(&context()).await.unwrap();
    // The next process's model has the remaining reply, `done`.
    let third = open_with_storage(open_sqlite(&path).await, setup(), None, done_only()).await;
    third.harness.resume().unwrap();
    third
        .harness
        .signal(decider_id, &GO, "go", &serde_json::json!({}), &context())
        .await
        .unwrap();
    let submission = third
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    third.harness.close(&context()).await.unwrap();
    hold.notify_one();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn recovery_settles_a_yields_inputs_done_with_its_answer_at_the_restart_limit_without_a_run_failure()
 {
    let dir = temp_dir("hook-tasks-limit");
    let path = dir.join("session.sqlite");
    let asked = Arc::new(AtomicUsize::new(0));
    let decider_task: AnyTask = Arc::new(ParkingDecider {
        result: serde_json::json!({ "continue": "never" }),
    });
    let setup = || {
        vec![deciders_extension(
            "onYield",
            Arc::clone(&decider_task),
            Arc::clone(&asked),
            None,
        )]
    };
    let first = open_with_storage(
        open_sqlite(&path).await,
        setup(),
        None,
        test_models(vec![Script::Message(text_message(
            "first",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    first.harness.resume().unwrap();
    let conversation = root_ready(&first.harness).await;
    let submission = submit_input(&conversation, "go").await;
    let submission_id = submission.id();
    wait_yielding(&first.harness, conversation.id()).await;
    let live = generation_support::live_state(&first.harness, &conversation.id()).await;
    let answer = live.run.as_ref().unwrap().yield_.as_ref().unwrap().answer;
    let generation = live.run.as_ref().unwrap().task_id;
    first.harness.close(&context()).await.unwrap();
    // Cut off in `yield` as often as the limit allows: as a dead process
    // leaves it, `running` with its count.
    let storage = open_sqlite(&path).await;
    let record = storage.task(generation, &context()).await.unwrap().unwrap();
    let mut record: TaskRecord = (*record).clone();
    record.state = TaskState::Running {
        checkpoint: match &record.state {
            TaskState::Waiting { checkpoint, .. } => checkpoint.clone(),
            other => panic!("wanted the yield wait, got {other:?}"),
        },
        wake: None,
    };
    record.restarts = Some(5);
    storage
        .commit_one(&[StorageWrite::Task { value: record }], &context())
        .await
        .unwrap();
    let second = open_with_storage(storage, setup(), None, test_models(Vec::new())).await;
    second.harness.resume().unwrap();
    let submission = second
        .harness
        .submission(submission_id, &context())
        .await
        .unwrap()
        .unwrap();
    let settled = submission.wait(&context()).await.unwrap();
    let settled_answer = match &settled {
        rpi_durable::types::SubmissionRecord::Input {
            status: rpi_durable::types::InputSubmissionStatus::Done { answer, .. },
            ..
        } => *answer,
        other => panic!("{other:?}"),
    };
    assert_eq!(settled_answer, answer);
    let live = generation_support::live_state(&second.harness, &conversation.id()).await;
    assert!(live.run.is_none() && live.run_failure.is_none());
    second.harness.close(&context()).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn recovery_settles_a_yields_inputs_done_with_its_answer_when_the_scheduler_ends_the_generation()
 {
    let asked = Arc::new(AtomicUsize::new(0));
    let decider_task: AnyTask = Arc::new(ParkingDecider {
        result: serde_json::json!({ "continue": "never" }),
    });
    let opened = open_parks(
        vec![deciders_extension(
            "onYield",
            Arc::clone(&decider_task),
            Arc::clone(&asked),
            None,
        )],
        test_models(vec![Script::Message(text_message(
            "first",
            rpi_ai::types::StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    wait_yielding(&opened.harness, conversation.id()).await;
    let live = generation_support::live_state(&opened.harness, &conversation.id()).await;
    let answer = live.run.as_ref().unwrap().yield_.as_ref().unwrap().answer;
    let generation = live.run.as_ref().unwrap().task_id;
    let record = opened
        .harness
        .get_task(generation, &context())
        .await
        .unwrap()
        .unwrap();
    // The Harness cleanup the scheduler stages with a `faulted` outcome it
    // writes.
    let change = commit_fn(move |tx: &mut Transaction| {
        let record = record.clone();
        Box::pin(async move {
            settle_scheduler_outcome(
                tx,
                &record,
                &SchedulerOutcome::Faulted {
                    error: rpi_durable::types::TaskOutcomeError {
                        message: "broken".to_string(),
                        detail: None,
                    },
                },
            )
            .await
        })
    });
    opened
        .harness
        .session()
        .commit_with(change, &context(), None)
        .await
        .unwrap();
    let settled = submission.wait(&context()).await.unwrap();
    let settled_answer = match &settled {
        rpi_durable::types::SubmissionRecord::Input {
            status: rpi_durable::types::InputSubmissionStatus::Done { answer, .. },
            ..
        } => *answer,
        other => panic!("{other:?}"),
    };
    assert_eq!(settled_answer, answer);
    assert!(
        generation_support::live_state(&opened.harness, &conversation.id())
            .await
            .run_failure
            .is_none()
    );
    opened.harness.close(&context()).await.unwrap();
}

// ---------------------------------------------------------------------------
// V111-06 R2-D06: pi. hook tasks are allowed except the three built-ins
// ---------------------------------------------------------------------------

struct PiCustomTask;

#[async_trait]
impl TaskDefinition for PiCustomTask {
    fn name(&self) -> &str {
        "pi.custom"
    }
    fn version(&self) -> u64 {
        1
    }
    fn initial(&self) -> JsonValue {
        serde_json::json!({ "phase": "done" })
    }
    async fn run_phase(
        &self,
        _phase: &str,
        _task: RunningTask,
        runtime: &dyn TaskRuntime,
        ctx: &Context,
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
                ctx,
            )
            .await
    }
}

#[tokio::test]
async fn hook_tasks_allow_pi_prefixed_custom_tasks_but_refuse_the_three_builtins() {
    let asked = Arc::new(AtomicUsize::new(0));
    let opened = open_parks(
        vec![deciders_extension(
            "afterTools",
            Arc::new(PiCustomTask),
            Arc::clone(&asked),
            None,
        )],
        call_then(vec!["checked"]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
    assert!(
        !opened
            .reports
            .entries()
            .iter()
            .any(|report| report.contains("cannot start the built-in task")),
        "pi.custom must not be treated as a built-in: {:?}",
        opened.reports.entries()
    );
    assert!(texts(&conversation).await.contains(&"checked".to_string()));
    opened.harness.close(&context()).await.unwrap();

    for builtin in [
        Arc::new(GenerationTask) as AnyTask,
        Arc::new(rpi_durable::harness::ToolTask) as AnyTask,
        Arc::new(rpi_durable::harness::CompactionTask) as AnyTask,
    ] {
        let asked = Arc::new(AtomicUsize::new(0));
        let extension = Extension {
            name: "deciders".to_string(),
            tools: vec![noop_tool()],
            hooks: vec![hook(
                &GenerationTask,
                HookHandlers::Generation(Arc::new(AskOnce {
                    hook_name: "afterTools",
                    task: Arc::clone(&builtin),
                    asked: Arc::clone(&asked),
                    always: false,
                    hold: None,
                })),
            )],
            ..Extension::default()
        };
        let opened = open_parks(vec![extension], call_then(vec!["checked"])).await;
        let conversation = root_ready(&opened.harness).await;
        let submission = submit_input(&conversation, "go").await;
        assert_eq!(submission.wait(&context()).await.unwrap().status(), "done");
        assert!(
            opened
                .reports
                .entries()
                .iter()
                .any(|report| report.contains("A hook cannot start the built-in task")),
            "built-in task must be refused: {:?}",
            opened.reports.entries()
        );
        opened.harness.close(&context()).await.unwrap();
    }
}
