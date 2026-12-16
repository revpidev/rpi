//! Generation task integration tests (port of the generation cases of
//! `packages/durable/test/harness-inbox.test.ts` and `harness-tasks.test.ts`
//! @ `b4afdddf`).
//!
//! Every case drives the real `pi.generation` built-in through a Harness over
//! memory storage with a scripted provider (see `generation_support`).

use super::generation_support;
use super::session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rpi_ai::types::{
    AssistantContent, AssistantMessage, Message, StopReason, Tool as AiTool, ToolResultContent,
};
use rpi_durable::chord::context::Context;
use rpi_durable::harness::compaction::create_compaction;
use rpi_durable::harness::types::{
    CompactionPolicyPatch, ConversationRetryPolicyPatch, DiagnosticSeverity, ToolControl,
    ToolExecuteError,
};
use rpi_durable::harness::{
    CompactionReason, Extension, GenerationHooks, HarnessSettings, HookApi, HookHandlers,
    HookRegistration, HookTasks, LIVE_DOC, LiveState, RequestMessages, ToolDiagnostic, ToolExecute,
    ToolExecutionApi, ToolExecutionResult, ToolRegistration, ToolReplay, YieldDecision,
};
use rpi_durable::ids::{ConversationId, EntryId, TaskId};
use rpi_durable::session::{DocOwner, EntryDraft};
use rpi_durable::types::{EntryRecord, InputSubmissionStatus, StorageExt, SubmissionRecord};

use generation_support::{
    Script, context, entries, error_message, open, open_with_sources, open_with_storage,
    open_with_timing, root_ready, submit_input, test_models, test_models_with_deferred_log,
    test_models_with_model, text_message, tool_use_message,
};

/// Assistant text of every `pi.assistant` entry, in order.
fn assistant_texts(entries: &[EntryRecord]) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in entries {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            if let Message::Assistant(assistant) = message {
                let text = assistant
                    .content
                    .iter()
                    .filter_map(|content| match content {
                        AssistantContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                texts.push(text);
            }
        }
    }
    texts
}

struct ArmedPartial {
    background: bool,
    callback: Arc<dyn Fn() + Send + Sync>,
}

type PartialArmed = std::sync::Mutex<Vec<ArmedPartial>>;

#[derive(Default)]
struct PartialTimer {
    armed: PartialArmed,
    delays: std::sync::Mutex<Vec<(u64, bool)>>,
}

impl PartialTimer {
    fn set_timer(self: &Arc<Self>) -> rpi_durable::harness::SetTimer {
        let timer = Arc::clone(self);
        Arc::new(move |callback, delay, options| {
            timer
                .delays
                .lock()
                .expect("delays")
                .push((delay, options.background));
            timer.armed.lock().expect("armed").push(ArmedPartial {
                background: options.background,
                callback: Arc::clone(&callback),
            });
            let timer = Arc::clone(&timer);
            Some(Arc::new(move || {
                timer
                    .armed
                    .lock()
                    .expect("armed")
                    .retain(|armed| !Arc::ptr_eq(&armed.callback, &callback));
            }))
        })
    }

    fn arms_with_delay(&self, delay: u64) -> usize {
        self.delays
            .lock()
            .expect("delays")
            .iter()
            .filter(|(candidate, background)| *candidate == delay && !background)
            .count()
    }

    fn fire(&self) {
        let mut armed = self.armed.lock().expect("armed");
        let (background, foreground): (Vec<_>, Vec<_>) =
            armed.drain(..).partition(|armed| armed.background);
        *armed = background;
        drop(armed);
        for armed in foreground {
            (armed.callback)();
        }
    }
}

async fn partial_text(
    harness: &rpi_durable::harness::HarnessImpl,
    conversation: ConversationId,
) -> Option<String> {
    let live = harness
        .session()
        .snapshot(&LIVE_DOC, DocOwner::Conversation(conversation), &context())
        .await
        .expect("live")
        .expect("present");
    let state: LiveState =
        serde_json::from_value(serde_json::Value::Object(live)).expect("live state");
    state
        .generation
        .and_then(|generation| generation.message)
        .and_then(|message| serde_json::from_value::<AssistantMessage>(message).ok())
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|content| match content {
                    AssistantContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect()
        })
}

/// The text of every `pi.tool-result` entry's message.
fn tool_result_texts(entries: &[EntryRecord]) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in entries {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            if let Message::ToolResult(result) = message {
                texts.push(
                    result
                        .content
                        .iter()
                        .filter_map(|content| match content {
                            ToolResultContent::Text(text) => Some(text.text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
    }
    texts
}

/// The task ID currently owning `pi.live.run`, if any.
async fn run_task_id(
    opened: &generation_support::Opened,
    conversation_id: ConversationId,
) -> Option<TaskId> {
    let live = opened
        .harness
        .session()
        .snapshot(
            &LIVE_DOC,
            DocOwner::Conversation(conversation_id),
            &context(),
        )
        .await
        .ok()??;
    let state: LiveState =
        serde_json::from_value(serde_json::Value::Object(live)).expect("live state");
    state.run.map(|run| run.task_id)
}

fn input_status(record: &SubmissionRecord) -> Option<&InputSubmissionStatus> {
    match record {
        SubmissionRecord::Input { status, .. } => Some(status),
        SubmissionRecord::Continue { .. } | SubmissionRecord::Write { .. } => None,
    }
}

/// upstream: "answers with a committed assistant entry and ends the run done".
#[tokio::test]
async fn answer_appends_assistant_entry_and_ends_run_done() {
    let opened = open(
        Vec::new(),
        None,
        test_models(vec![Script::Message(text_message(
            "hello",
            StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(
        matches!(
            input_status(&settled),
            Some(InputSubmissionStatus::Done { .. })
        ),
        "expected Done, got {settled:?}"
    );
    assert_eq!(
        assistant_texts(&entries(&conversation).await),
        vec!["hello"]
    );
    assert!(run_task_id(&opened, conversation.id()).await.is_none());
}

/// durable/harness/types.ts:616-623 and harness.ts:187-198: the Harness
/// applies its identity over the Models defaults for every model request.
#[tokio::test]
async fn harness_model_requests_apply_identity_overrides() {
    let custom = rpi_ai::utils::identity::ClientAttribution {
        name: "custom-harness".to_owned(),
        url: "https://example.test".to_owned(),
        categories: None,
    };
    for (identity, expected_attribution) in [
        (None, Some(rpi_ai::utils::identity::rpi_attribution())),
        (
            Some(rpi_ai::utils::identity::ClientIdentity {
                attribution: Some(Some(custom.clone())),
                ..Default::default()
            }),
            Some(custom),
        ),
        (
            Some(rpi_ai::utils::identity::ClientIdentity {
                attribution: Some(None),
                ..Default::default()
            }),
            None,
        ),
    ] {
        let (models, identity_log) =
            generation_support::test_models_with_identity_log(vec![Script::Message(text_message(
                "hello",
                StopReason::Stop,
            ))]);
        let opened =
            generation_support::open_with_identity(Vec::new(), None, models, identity).await;
        let conversation = root_ready(&opened.harness).await;
        let submission = submit_input(&conversation, "hi").await;
        let settled = submission.wait(&context()).await.expect("wait");
        assert!(
            matches!(
                input_status(&settled),
                Some(InputSubmissionStatus::Done { .. })
            ),
            "expected Done, got {settled:?}"
        );
        let identities = identity_log.lock().expect("identity log").clone();
        assert_eq!(identities.len(), 1);
        let actual = identities[0]
            .as_ref()
            .and_then(|identity| identity.attribution.as_ref())
            .and_then(|attribution| attribution.as_ref());
        assert_eq!(actual, expected_attribution.as_ref());
    }
}

/// Deferred polling preserves the Harness identity on the initial request and
/// every later fetch.
#[tokio::test]
async fn deferred_requests_apply_identity_overrides() {
    let custom = rpi_ai::utils::identity::ClientAttribution {
        name: "deferred-harness".to_owned(),
        url: "https://example.test".to_owned(),
        categories: None,
    };
    let (models, identity_log) = generation_support::test_models_with_identity_log(vec![
        Script::Message(deferred_message("d1", Some(0))),
        Script::Message(text_message("done", StopReason::Stop)),
    ]);
    let opened = generation_support::open_with_identity(
        Vec::new(),
        None,
        models,
        Some(rpi_ai::utils::identity::ClientIdentity {
            attribution: Some(Some(custom.clone())),
            ..Default::default()
        }),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let identities = identity_log.lock().expect("identity log").clone();
    assert_eq!(identities.len(), 2);
    for identity in identities {
        let actual = identity
            .as_ref()
            .and_then(|identity| identity.attribution.as_ref())
            .and_then(|attribution| attribution.as_ref());
        assert_eq!(actual, Some(&custom));
    }
}

/// upstream: "retries a retryable assistant error, then succeeds".
#[tokio::test]
async fn retryable_error_retries_then_succeeds() {
    let settings = HarnessSettings {
        retry: Some(ConversationRetryPolicyPatch {
            base_delay_ms: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        Vec::new(),
        Some(settings),
        test_models(vec![
            Script::Message(error_message("transient", "Please retry your request")),
            Script::Message(text_message("ok", StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(
        matches!(
            input_status(&settled),
            Some(InputSubmissionStatus::Done { .. })
        ),
        "expected Done, got {settled:?}"
    );
    // The failed attempt's assistant entry is committed too.
    assert_eq!(
        assistant_texts(&entries(&conversation).await),
        vec!["", "ok"]
    );
}

/// V111-06 R2-D03: a retry backoff stores both when it was scheduled (`from`)
/// and when it is due (`at`), with `from <= at`.
#[tokio::test]
async fn retry_backoff_records_from_and_at() {
    use std::sync::Mutex;

    #[derive(Default)]
    struct Timer {
        armed: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    }
    impl Timer {
        fn set_timer(self: &Arc<Self>) -> rpi_durable::harness::SetTimer {
            let timer = Arc::clone(self);
            Arc::new(
                move |callback, _delay_ms, _options: rpi_durable::harness::TimerOptions| {
                    timer.armed.lock().expect("armed").push(callback);
                    Some(Arc::new(|| {}))
                },
            )
        }
        fn fire(&self) {
            let callbacks = std::mem::take(&mut *self.armed.lock().expect("armed"));
            for callback in callbacks {
                callback();
            }
        }
    }

    let clock = Arc::new(AtomicU64::new(5_000));
    let now_clock = Arc::clone(&clock);
    let timer = Arc::new(Timer::default());
    let settings = HarnessSettings {
        retry: Some(ConversationRetryPolicyPatch {
            base_delay_ms: Some(1_000),
            max_retries: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        Some(settings.into()),
        test_models(vec![
            Script::Message(error_message("transient", "Please retry your request")),
            Script::Message(text_message("ok", StopReason::Stop)),
        ])
        .into(),
        None,
        Some(Arc::new(move || now_clock.load(Ordering::SeqCst) as f64)),
        Some(timer.set_timer()),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let conversation_id = conversation.id();
    let mut retry = None;
    for _ in 0..200 {
        let live = generation_support::live_state(&opened.harness, &conversation_id).await;
        retry = live.generation.and_then(|generation| generation.retry);
        if retry.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let retry = retry.expect("retry backoff");
    assert_eq!(retry.from, 5_000.0);
    assert_eq!(retry.at, 6_000.0);
    assert!(retry.from <= retry.at);
    clock.store(6_000, Ordering::SeqCst);
    timer.fire();
    let settled = tokio::time::timeout(Duration::from_secs(5), submission.wait(&context()))
        .await
        .expect("settles after backoff")
        .expect("wait");
    assert_eq!(settled.status(), "done");
    opened.harness.close(&context()).await.expect("close");
}

/// upstream: "fails model_error on a context overflow without compaction".
#[tokio::test]
async fn overflow_without_compaction_fails_model_error() {
    let settings = HarnessSettings {
        compaction: Some(CompactionPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        Vec::new(),
        Some(settings),
        test_models(vec![Script::Message(error_message(
            "overflow",
            "This model's maximum context length is 200000 tokens, but 208432 were requested",
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    match input_status(&settled) {
        Some(InputSubmissionStatus::Unanswered { reason, .. }) => {
            assert_eq!(reason, "model_error");
        }
        other => panic!("expected Unanswered(model_error), got {other:?}"),
    }
}

fn deferred_message(id: &str, poll_after_ms: Option<u64>) -> AssistantMessage {
    let mut message = text_message("", StopReason::Deferred);
    message.deferred = Some(Box::new(rpi_ai::types::DeferredHandle {
        provider: "test".to_string(),
        model_id: "test-model".to_string(),
        api: "openai".to_string(),
        id: id.to_string(),
        expires_at: None,
        poll_after_ms,
        data: None,
    }));
    message
}

async fn wait_for_sleeping(opened: &generation_support::Opened, id: TaskId) {
    for _ in 0..200 {
        let record = opened
            .harness
            .get_task(id, &context())
            .await
            .expect("task")
            .expect("record");
        if matches!(record.state, rpi_durable::types::TaskState::Sleeping { .. }) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("task did not enter sleeping");
}

fn poll_at(record: &rpi_durable::types::TaskRecord) -> f64 {
    match &record.state {
        rpi_durable::types::TaskState::Pending { checkpoint, .. }
        | rpi_durable::types::TaskState::Running { checkpoint, .. }
        | rpi_durable::types::TaskState::Sleeping { checkpoint, .. } => {
            checkpoint["pollAt"].as_f64().expect("persisted pollAt")
        }
        other => panic!("expected poll checkpoint, got {other:?}"),
    }
}

/// A deferred response sleeps, fetches through Models, and then completes.
#[tokio::test]
async fn deferred_response_polls_and_completes() {
    let (models, deferred) = test_models_with_deferred_log(vec![
        Script::Message(deferred_message("d1", Some(0))),
        Script::Message(text_message("done", StopReason::Stop)),
    ]);
    let opened = open(Vec::new(), None, models).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Done { .. })
    ));
    assert_eq!(deferred.lock().expect("deferred").as_slice(), &["fetch:d1"]);
}

/// A second deferred result polls strictly later than the previous `pollAt`.
#[tokio::test]
async fn consecutive_deferred_responses_poll_until_the_final_answer() {
    type TimerList = Arc<std::sync::Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>>;

    let timer: TimerList = Arc::new(std::sync::Mutex::new(
        Vec::<Arc<dyn Fn() + Send + Sync>>::new(),
    ));
    let set_timer: rpi_durable::harness::SetTimer = {
        let timer = Arc::clone(&timer);
        Arc::new(
            move |callback: Arc<dyn Fn() + Send + Sync>, _delay, _options| {
                timer.lock().expect("timers").push(callback);
                Some(Arc::new(|| {}) as rpi_durable::harness::TimerDisarm)
            },
        )
    };
    let fire = |timer: &TimerList| {
        let callbacks: Vec<_> = timer.lock().expect("timers").drain(..).collect();
        for callback in callbacks {
            callback();
        }
    };
    let clock = Arc::new(AtomicU64::new(1_000));
    let now = Arc::clone(&clock);
    let (models, deferred) = test_models_with_deferred_log(vec![
        Script::Message(deferred_message("d1", Some(50))),
        Script::Message(deferred_message("d2", Some(0))),
        Script::Message(text_message("done", StopReason::Stop)),
    ]);
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        None,
        models.into(),
        None,
        Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
        Some(set_timer),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_sleeping(&opened, task).await;
    let record = opened
        .harness
        .get_task(task, &context())
        .await
        .expect("task")
        .expect("record");
    assert_eq!(poll_at(&record), 1_050.0);

    clock.store(1_050, Ordering::SeqCst);
    fire(&timer);
    for _ in 0..200 {
        if deferred.lock().expect("deferred").len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let record = opened
        .harness
        .get_task(task, &context())
        .await
        .expect("task")
        .expect("record");
    assert_eq!(poll_at(&record), 1_051.0);

    clock.store(1_051, Ordering::SeqCst);
    fire(&timer);
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Done { .. })
    ));
    assert_eq!(
        deferred.lock().expect("deferred").as_slice(),
        &["fetch:d1", "fetch:d2"]
    );
}

/// Aborting a sleeping poll cancels the provider handle without rerunning it.
#[tokio::test]
async fn aborting_a_sleeping_deferred_run_cancels_the_handle() {
    let (models, deferred) =
        test_models_with_deferred_log(vec![Script::Message(deferred_message("d1", Some(60_000)))]);
    let opened = open(Vec::new(), None, models).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_sleeping(&opened, task).await;
    assert!(deferred.lock().expect("deferred").is_empty());
    let _ = opened
        .harness
        .abort_task(task, &context())
        .await
        .expect("abort");
    let settled = opened
        .harness
        .wait_for_task(task, &context())
        .await
        .expect("settled");
    assert!(matches!(
        settled.record.state,
        rpi_durable::types::TaskState::Terminal {
            outcome: rpi_durable::types::TaskOutcome::Aborted { .. }
        }
    ));
    assert_eq!(
        deferred.lock().expect("deferred").as_slice(),
        &["cancel:d1"]
    );
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Unanswered { reason, .. }) if reason == "aborted"
    ));
}

/// A reopened Harness resumes the persisted poll checkpoint and handle.
#[tokio::test]
async fn a_reopened_harness_resumes_deferred_polling() {
    let dir = std::env::temp_dir().join(format!(
        "rpi-durable-deferred-reopen-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let database = dir.join("durable.db");
    let open_storage = || {
        let database = database.clone();
        async move {
            Arc::new(
                rpi_durable::storage::open_node_sqlite_storage(
                    database.to_string_lossy().as_ref(),
                    rpi_durable::storage::NodeSqliteStorageOptions::default(),
                )
                .await
                .expect("open SQLite"),
            ) as Arc<dyn rpi_durable::types::Storage>
        }
    };
    let (models, deferred) = test_models_with_deferred_log(vec![
        Script::Message(deferred_message("d1", Some(50))),
        Script::Message(text_message("done", StopReason::Stop)),
    ]);
    let opened = open_with_storage(open_storage().await, Vec::new(), None, models.clone()).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_sleeping(&opened, task).await;
    opened.harness.close(&context()).await.expect("close");

    let reopened = open_with_storage(open_storage().await, Vec::new(), None, models).await;
    let recovered = reopened
        .harness
        .submission(submission.id(), &context())
        .await
        .expect("submission")
        .expect("present");
    let settled = recovered.wait(&context()).await.expect("wait");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Done { .. })
    ));
    assert_eq!(deferred.lock().expect("deferred").as_slice(), &["fetch:d1"]);
    reopened.harness.close(&context()).await.expect("close");
    let _ = std::fs::remove_dir_all(dir);
}

async fn wait_for_phase(opened: &generation_support::Opened, id: TaskId, phase: &str) {
    for _ in 0..200 {
        let record = opened
            .harness
            .get_task(id, &context())
            .await
            .expect("task")
            .expect("record");
        let current = match &record.state {
            rpi_durable::types::TaskState::Pending { checkpoint, .. }
            | rpi_durable::types::TaskState::Running { checkpoint, .. }
            | rpi_durable::types::TaskState::Waiting { checkpoint, .. }
            | rpi_durable::types::TaskState::Sleeping { checkpoint, .. } => {
                checkpoint.get("phase").and_then(|value| value.as_str())
            }
            _ => None,
        };
        if current == Some(phase) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("task did not reach phase {phase}");
}

async fn simulate_crash(opened: &generation_support::Opened, id: TaskId, restarts: Option<u32>) {
    let mut record = opened
        .harness
        .get_task(id, &context())
        .await
        .expect("task")
        .expect("record");
    let checkpoint = match &record.state {
        rpi_durable::types::TaskState::Pending { checkpoint, .. }
        | rpi_durable::types::TaskState::Running { checkpoint, .. }
        | rpi_durable::types::TaskState::Waiting { checkpoint, .. }
        | rpi_durable::types::TaskState::Sleeping { checkpoint, .. } => checkpoint.clone(),
        _ => panic!("crash fixture needs a live task"),
    };
    record.state = rpi_durable::types::TaskState::Running {
        checkpoint,
        wake: None,
    };
    record.restarts = restarts;
    opened
        .storage
        .commit_one(
            &[rpi_durable::types::StorageWrite::Task { value: record }],
            &context(),
        )
        .await
        .expect("simulate crash record");
}

#[tokio::test]
async fn a_crashed_request_ends_interrupted_without_retry() {
    let settings = HarnessSettings {
        retry: Some(ConversationRetryPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        Vec::new(),
        Some(settings.clone()),
        test_models(vec![Script::Pending("partial".to_string())]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_phase(&opened, task, "request").await;
    simulate_crash(&opened, task, None).await;

    let reopened = open_with_storage(
        Arc::clone(&opened.storage),
        Vec::new(),
        Some(settings),
        test_models(Vec::new()),
    )
    .await;
    let settled = reopened
        .harness
        .wait_for_task(task, &context())
        .await
        .expect("settled");
    let rpi_durable::types::TaskState::Terminal {
        outcome: rpi_durable::types::TaskOutcome::Failed { error, .. },
    } = settled.record.state
    else {
        panic!("expected interrupted failure")
    };
    assert_eq!(
        error
            .detail
            .as_ref()
            .and_then(|detail| detail.get("reason")),
        Some(&serde_json::json!("interrupted"))
    );
    let recovered = reopened
        .harness
        .submission(submission.id(), &context())
        .await
        .expect("submission")
        .expect("present");
    let settled = recovered.wait(&context()).await.expect("wait");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Unanswered { reason, .. }) if reason == "interrupted"
    ));
    reopened.harness.close(&context()).await.expect("close");
}

#[tokio::test]
async fn a_crashed_generation_uses_its_terminal_restart_limit() {
    let opened = open(
        Vec::new(),
        None,
        test_models(vec![Script::Pending("partial".to_string())]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let _submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_phase(&opened, task, "request").await;
    simulate_crash(&opened, task, Some(4)).await;

    let reopened = open_with_storage(
        Arc::clone(&opened.storage),
        Vec::new(),
        None,
        test_models(Vec::new()),
    )
    .await;
    let settled = reopened
        .harness
        .wait_for_task(task, &context())
        .await
        .expect("settled");
    assert!(matches!(
        settled.record.state,
        rpi_durable::types::TaskState::Terminal {
            outcome: rpi_durable::types::TaskOutcome::Failed { ref error, .. }
        } if error.detail.as_ref().and_then(|detail| detail.get("reason")) == Some(&serde_json::json!("restart_limit"))
    ));
    reopened.harness.close(&context()).await.expect("close");
}

#[tokio::test]
async fn a_crashed_deferred_fetch_retries_the_same_response_after_clock_rollback() {
    let clock = Arc::new(AtomicU64::new(0));
    let now = Arc::clone(&clock);
    let settings = HarnessSettings {
        retry: Some(ConversationRetryPolicyPatch {
            base_delay_ms: Some(1),
            max_retries: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (models, deferred, requests) = generation_support::test_models_with_recovery_log(vec![
        Script::Message(deferred_message("same-response", Some(60_000))),
        Script::Pending("interrupted fetch".to_string()),
        Script::Message(text_message("recovered", StopReason::Stop)),
    ]);
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        Some(settings.clone().into()),
        models.clone().into(),
        None,
        Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
        None,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let task = run_task_id(&opened, conversation.id()).await.expect("run");
    wait_for_sleeping(&opened, task).await;
    clock.store(60_000, Ordering::SeqCst);
    opened.harness.resume().expect("resume original poll");
    for _ in 0..200 {
        if deferred.lock().expect("deferred").len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(deferred.lock().expect("deferred").len(), 1);
    simulate_crash(&opened, task, None).await;

    clock.store(0, Ordering::SeqCst);
    let now = Arc::clone(&clock);
    let reopened = open_with_timing(
        Arc::clone(&opened.storage),
        Vec::new(),
        Some(settings.into()),
        models.into(),
        None,
        Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
        None,
    )
    .await;
    let recovered = reopened
        .harness
        .submission(submission.id(), &context())
        .await
        .expect("submission")
        .expect("present");
    let waiting = {
        let recovered = Arc::clone(&recovered);
        tokio::spawn(async move { recovered.wait(&context()).await })
    };
    for _ in 0..200 {
        let record = reopened
            .harness
            .get_task(task, &context())
            .await
            .expect("task")
            .expect("record");
        if matches!(record.state, rpi_durable::types::TaskState::Sleeping { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    clock.store(1, Ordering::SeqCst);
    reopened.harness.resume().expect("resume recovered poll");
    let settled = match tokio::time::timeout(Duration::from_secs(5), waiting).await {
        Ok(settled) => settled.expect("join").expect("wait"),
        Err(_) => {
            let record = reopened.harness.get_task(task, &context()).await;
            panic!(
                "deferred recovery timed out: {record:?}; requests={requests:?}; deferred={deferred:?}"
            )
        }
    };
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Done { .. })
    ));
    assert_eq!(
        deferred.lock().expect("deferred").as_slice(),
        &["fetch:same-response", "fetch:same-response"]
    );
    assert_eq!(requests.lock().expect("requests").as_slice(), &["request"]);
    reopened.harness.close(&context()).await.expect("close");
}

struct CountToolHooks(Arc<AtomicUsize>);

#[async_trait]
impl rpi_durable::harness::ToolHooks for CountToolHooks {
    async fn before_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<rpi_durable::harness::BeforeToolResult> {
        None
    }

    async fn after_tool(
        &self,
        _call: &rpi_durable::harness::ToolHookCall,
        _result: ToolExecutionResult,
        _api: &dyn HookApi,
        _context: &Context,
    ) -> Option<ToolExecutionResult> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn count_tool_hooks(calls: Arc<AtomicUsize>) -> Extension {
    Extension {
        name: "count-hooks".to_string(),
        hooks: vec![HookRegistration {
            task: "pi.tool".to_string(),
            handlers: HookHandlers::Tool(Arc::new(CountToolHooks(calls))),
        }],
        ..Extension::default()
    }
}

#[tokio::test]
async fn tool_restart_limit_controls_the_last_after_tool_opportunity() {
    for (previous_restarts, expected_hooks) in [(4, 1), (5, 0)] {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hooks = Arc::new(AtomicUsize::new(0));
        let opened = open(
            vec![
                blocking_extension(Arc::clone(&started), Arc::clone(&release)),
                count_tool_hooks(Arc::clone(&hooks)),
            ],
            None,
            test_models(vec![
                Script::Message(tool_use_message("block", "c1", serde_json::json!({}))),
                Script::Pending("not requested".to_string()),
            ]),
        )
        .await;
        let conversation = root_ready(&opened.harness).await;
        let _submission = submit_input(&conversation, "hi").await;
        started.notified().await;
        let task = opened
            .harness
            .inspect(&context())
            .await
            .expect("inspect")
            .tasks
            .into_iter()
            .find(|task| task.record.kind == "pi.tool")
            .expect("tool task")
            .record
            .id;
        simulate_crash(&opened, task, Some(previous_restarts)).await;
        let reopened = open_with_storage(
            Arc::clone(&opened.storage),
            vec![
                blocking_extension(
                    Arc::new(tokio::sync::Notify::new()),
                    Arc::new(tokio::sync::Notify::new()),
                ),
                count_tool_hooks(Arc::clone(&hooks)),
            ],
            None,
            test_models(Vec::new()),
        )
        .await;
        let settled = reopened
            .harness
            .wait_for_task(task, &context())
            .await
            .expect("tool settles");
        assert!(matches!(
            settled.record.state,
            rpi_durable::types::TaskState::Terminal {
                outcome: rpi_durable::types::TaskOutcome::Failed { ref error, .. }
            } if error.detail.as_ref().and_then(|detail| detail.get("reason"))
                == Some(&serde_json::json!("restart_limit"))
        ));
        assert_eq!(hooks.load(Ordering::SeqCst), expected_hooks);
        reopened.harness.close(&context()).await.expect("close");
    }
}

#[tokio::test]
async fn compaction_restart_limit_writes_compaction_failure() {
    let (models, _, requests) =
        generation_support::test_models_with_recovery_log(vec![Script::Pending(
            "summarizing".to_string(),
        )]);
    let settings = HarnessSettings {
        compaction: Some(CompactionPolicyPatch {
            keep_recent_tokens: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(Vec::new(), Some(settings), models).await;
    let conversation = root_ready(&opened.harness).await;
    let conversation_id = conversation.id();
    for index in 0..4 {
        opened
            .harness
            .session()
            .commit(
                rpi_durable::session::commit_fn(move |tx| {
                    Box::pin(async move {
                        let mut draft = EntryDraft::new(rpi_durable::entries::USER_ENTRY);
                        draft.model = Some(vec![Message::User(rpi_ai::types::UserMessage {
                            role: rpi_ai::types::UserRole::User,
                            content: rpi_ai::types::UserContent::Text(format!("message {index}")),
                            timestamp: index,
                        })]);
                        tx.append_entry(conversation_id, draft).await?;
                        Ok(())
                    })
                }),
                &context(),
            )
            .await
            .expect("compaction input");
    }
    let task = opened
        .harness
        .session()
        .commit(
            rpi_durable::session::commit_fn(move |tx| {
                Box::pin(async move {
                    create_compaction(tx, conversation_id, CompactionReason::Manual, None, None)
                        .await
                })
            }),
            &context(),
        )
        .await
        .expect("compaction");
    opened.harness.resume().expect("resume compaction");
    for _ in 0..200 {
        if requests.lock().expect("requests").len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(requests.lock().expect("requests").len(), 1);
    simulate_crash(&opened, task, Some(4)).await;
    let reopened = open_with_storage(
        Arc::clone(&opened.storage),
        Vec::new(),
        None,
        test_models(Vec::new()),
    )
    .await;
    let settled = reopened
        .harness
        .wait_for_task(task, &context())
        .await
        .expect("compaction settles");
    assert!(matches!(
        settled.record.state,
        rpi_durable::types::TaskState::Terminal {
            outcome: rpi_durable::types::TaskOutcome::Failed { ref error, .. }
        } if error.detail.as_ref().and_then(|detail| detail.get("reason"))
            == Some(&serde_json::json!("restart_limit"))
    ));
    assert_eq!(requests.lock().expect("requests").len(), 1);
    reopened.harness.close(&context()).await.expect("close");
}

/// Generation partials are committed only when the host timer fires.
#[tokio::test]
async fn partial_progress_uses_the_harness_timer() {
    let timer = Arc::new(PartialTimer::default());
    let clock = Arc::new(AtomicU64::new(1_000));
    let now = Arc::clone(&clock);
    let settings = HarnessSettings {
        progress: Some(rpi_durable::harness::types::ProgressPolicyPatch {
            partial_interval_ms: Some(500),
            output_interval_ms: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        Some(settings.into()),
        test_models(vec![Script::Pending("partial".to_string())]).into(),
        None,
        Some(Arc::new(move || now.load(Ordering::SeqCst) as f64)),
        Some(timer.set_timer()),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let _submission = submit_input(&conversation, "partial").await;
    for _ in 0..200 {
        if timer.arms_with_delay(500) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(timer.arms_with_delay(500), 1);
    let live = opened
        .harness
        .session()
        .snapshot(
            &LIVE_DOC,
            DocOwner::Conversation(conversation.id()),
            &context(),
        )
        .await
        .expect("live")
        .expect("present");
    let state: LiveState =
        serde_json::from_value(serde_json::Value::Object(live)).expect("live state");
    assert!(
        state
            .generation
            .and_then(|generation| generation.message)
            .is_none()
    );

    timer.fire();
    for _ in 0..200 {
        let live = opened
            .harness
            .session()
            .snapshot(
                &LIVE_DOC,
                DocOwner::Conversation(conversation.id()),
                &context(),
            )
            .await
            .expect("live")
            .expect("present");
        let state: LiveState =
            serde_json::from_value(serde_json::Value::Object(live)).expect("live state");
        if state
            .generation
            .and_then(|generation| generation.message)
            .is_some()
        {
            assert_eq!(timer.arms_with_delay(500), 1);
            opened.harness.close(&context()).await.expect("close");
            assert!(
                timer.armed.lock().expect("armed").is_empty(),
                "every timer is released after close"
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("host timer did not commit the partial");
}

#[tokio::test]
async fn continuous_partials_commit_latest_live_state_without_rearming() {
    const INTERVAL: u64 = 123_457;
    let timer = Arc::new(PartialTimer::default());
    let emitted = Arc::new(AtomicUsize::new(0));
    let gates: Vec<Arc<tokio::sync::Notify>> = (0..3)
        .map(|_| Arc::new(tokio::sync::Notify::new()))
        .collect();
    let settings = HarnessSettings {
        progress: Some(rpi_durable::harness::types::ProgressPolicyPatch {
            partial_interval_ms: Some(INTERVAL),
            output_interval_ms: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        Some(settings.into()),
        test_models(vec![Script::ControlledDeltas {
            deltas: ["one", "two", "three"].map(str::to_string).to_vec(),
            gates: gates.clone(),
            emitted: Arc::clone(&emitted),
        }])
        .into(),
        None,
        None,
        Some(timer.set_timer()),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let _submission = submit_input(&conversation, "partial").await;

    gates[0].notify_one();
    for _ in 0..200 {
        if emitted.load(Ordering::SeqCst) == 1 && timer.arms_with_delay(INTERVAL) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(timer.arms_with_delay(INTERVAL), 1);
    timer.fire();
    for _ in 0..200 {
        if partial_text(&opened.harness, conversation.id())
            .await
            .as_deref()
            == Some("one")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        partial_text(&opened.harness, conversation.id())
            .await
            .as_deref(),
        Some("one")
    );

    gates[1].notify_one();
    for _ in 0..200 {
        if emitted.load(Ordering::SeqCst) == 2 && timer.arms_with_delay(INTERVAL) == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(timer.arms_with_delay(INTERVAL), 2);
    gates[2].notify_one();
    for _ in 0..200 {
        if emitted.load(Ordering::SeqCst) == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(emitted.load(Ordering::SeqCst), 3);
    assert_eq!(
        timer.arms_with_delay(INTERVAL),
        2,
        "the third delta must not replace the pending timer; its live handle
        // must nevertheless supply the latest text to that timer"
    );
    timer.fire();
    for _ in 0..200 {
        if partial_text(&opened.harness, conversation.id())
            .await
            .as_deref()
            == Some("onetwothree")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        partial_text(&opened.harness, conversation.id())
            .await
            .as_deref(),
        Some("onetwothree")
    );
    opened.harness.close(&context()).await.expect("close");
    assert!(
        timer.armed.lock().expect("armed").is_empty(),
        "every timer is released after close"
    );
}

#[tokio::test]
async fn zero_partial_interval_does_not_arm_without_pending_output() {
    let timer = Arc::new(PartialTimer::default());
    let emitted = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Notify::new());
    let settings = HarnessSettings {
        progress: Some(rpi_durable::harness::types::ProgressPolicyPatch {
            partial_interval_ms: Some(0),
            output_interval_ms: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open_with_timing(
        Arc::new(rpi_durable::storage::MemoryStorage::new()),
        Vec::new(),
        Some(settings.into()),
        test_models(vec![Script::ControlledDeltas {
            deltas: vec!["zero".to_string()],
            gates: vec![Arc::clone(&gate)],
            emitted: Arc::clone(&emitted),
        }])
        .into(),
        None,
        None,
        Some(timer.set_timer()),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let _submission = submit_input(&conversation, "partial").await;
    let baseline = timer.arms_with_delay(0);
    gate.notify_one();
    for _ in 0..200 {
        if emitted.load(Ordering::SeqCst) == 1 && timer.arms_with_delay(0) > baseline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let armed_after_partial = timer.arms_with_delay(0);
    assert!(armed_after_partial > baseline);
    timer.fire();
    for _ in 0..200 {
        if partial_text(&opened.harness, conversation.id())
            .await
            .as_deref()
            == Some("zero")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        partial_text(&opened.harness, conversation.id())
            .await
            .as_deref(),
        Some("zero")
    );
    assert_eq!(timer.arms_with_delay(0), armed_after_partial);
    opened.harness.close(&context()).await.expect("close");
    assert!(
        timer.armed.lock().expect("armed").is_empty(),
        "every timer is released after close"
    );
}

/// upstream: "fails no_model when the agent has no model".
#[tokio::test]
async fn no_model_fails_no_model() {
    let opened = open(
        Vec::new(),
        None,
        test_models(vec![Script::Message(text_message(
            "unused",
            StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = generation_support::root_only(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    match input_status(&settled) {
        Some(InputSubmissionStatus::Unanswered { reason, .. }) => assert_eq!(reason, "no_model"),
        other => panic!("expected Unanswered(no_model), got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Tool round
// ---------------------------------------------------------------------------

struct EchoTool;

#[async_trait]
impl ToolExecute for EchoTool {
    async fn execute_result(
        &self,
        _args: rpi_durable::chord::json::JsonObject,
        api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        api.output(b"hello output", None).expect("output");
        api.diagnostic(ToolDiagnostic {
            severity: DiagnosticSeverity::Warn,
            message: "note".to_string(),
            code: Some("note".to_string()),
        });
        Ok(ToolExecutionResult::default())
    }
}

fn echo_extension() -> Extension {
    Extension {
        name: "test".to_string(),
        tools: vec![ToolRegistration {
            tool: AiTool {
                name: "echo".to_string(),
                description: "echo".to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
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
            execute: Arc::new(EchoTool),
        }],
        ..Extension::default()
    }
}

/// upstream: "dispatches a tool task, appends its result, and issues a follow-up".
#[tokio::test]
async fn tool_round_dispatches_result_and_follow_up() {
    let opened = open(
        vec![echo_extension()],
        None,
        test_models(vec![
            Script::Message(tool_use_message("echo", "c1", serde_json::json!({}))),
            Script::Message(text_message("done", StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(
        matches!(
            input_status(&settled),
            Some(InputSubmissionStatus::Done { .. })
        ),
        "expected Done, got {settled:?}"
    );
    let entries = entries(&conversation).await;
    assert_eq!(assistant_texts(&entries), vec!["", "done"]);
    let results = tool_result_texts(&entries);
    assert_eq!(results.len(), 1);
    assert!(results[0].contains("hello output"), "got {}", results[0]);
    assert!(results[0].contains("[warn] note"), "got {}", results[0]);
}

// ---------------------------------------------------------------------------
// Abort
// ---------------------------------------------------------------------------

/// upstream: "the first onYield continuation appends a user message and hands over".
#[tokio::test]
async fn on_yield_continuation_hands_over() {
    struct ContinueOnce(AtomicBool);

    #[async_trait]
    impl GenerationHooks for ContinueOnce {
        async fn before_request(
            &self,
            _request: RequestMessages,
            _api: &dyn HookApi,
            _context: &Context,
        ) -> Option<RequestMessages> {
            None
        }

        async fn after_response(
            &self,
            _message: &AssistantMessage,
            _api: &dyn HookApi,
            _context: &Context,
        ) {
        }

        async fn on_yield(
            &self,
            _answer: &AssistantMessage,
            _api: &dyn HookApi,
            _context: &Context,
        ) -> Option<YieldDecision> {
            if self.0.swap(true, Ordering::SeqCst) {
                return None;
            }
            Some(YieldDecision::Continue(rpi_ai::types::UserContent::Text(
                "again".to_string(),
            )))
        }

        async fn after_tools(
            &self,
            _assistant: EntryId,
            _results: &[EntryId],
            _api: &dyn HookApi,
            _context: &Context,
        ) -> Option<HookTasks> {
            None
        }
    }

    let hooks = Extension {
        name: "continue".to_string(),
        hooks: vec![HookRegistration {
            task: "pi.generation".to_string(),
            handlers: HookHandlers::Generation(Arc::new(ContinueOnce(AtomicBool::new(false)))),
        }],
        ..Extension::default()
    };
    let opened = open(
        vec![hooks, echo_extension()],
        None,
        test_models(vec![
            Script::Message(tool_use_message("echo", "c1", serde_json::json!({}))),
            Script::Message(text_message("first", StopReason::Stop)),
            Script::Message(tool_use_message("echo", "c2", serde_json::json!({}))),
            Script::Message(text_message("second", StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    conversation
        .configure(
            rpi_durable::harness::AgentChange {
                max_turns: Some(Some(2)),
                ..Default::default()
            },
            &context(),
        )
        .await
        .expect("maxTurns");
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    assert!(
        matches!(
            input_status(&settled),
            Some(InputSubmissionStatus::Done { .. })
        ),
        "expected Done, got {settled:?}"
    );
    let entries = entries(&conversation).await;
    assert_eq!(assistant_texts(&entries), vec!["", "first", "", "second"]);
    let users: Vec<String> = entries
        .iter()
        .flat_map(|entry| entry.model.iter().flatten())
        .filter_map(|message| match message {
            Message::User(user) => Some(serde_json::to_string(&user.content).unwrap_or_default()),
            _ => None,
        })
        .collect();
    assert!(
        users.iter().any(|user| user.contains("again")),
        "got {users:?}"
    );
}

/// upstream: "an aborted run appends an aborted assistant entry and settles aborted".
#[tokio::test]
async fn abort_mid_stream_appends_aborted_result() {
    let opened = open(
        Vec::new(),
        None,
        test_models(vec![Script::Pending("thinking".to_string())]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let mut task_id = None;
    for _ in 0..200 {
        task_id = run_task_id(&opened, conversation.id()).await;
        if task_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let task_id = task_id.expect("run started");
    // Let the throttled partial flush land before aborting.
    tokio::time::sleep(Duration::from_millis(200)).await;
    opened
        .harness
        .abort_task(task_id, &context())
        .await
        .expect("abort");
    let settled = submission.wait(&context()).await.expect("wait");
    match input_status(&settled) {
        Some(InputSubmissionStatus::Unanswered { reason, .. }) => assert_eq!(reason, "aborted"),
        other => panic!("expected Unanswered(aborted), got {other:?}"),
    }
    let aborted = entries(&conversation).await.into_iter().any(|entry| {
        entry.model.iter().flatten().any(|message| {
            matches!(message, Message::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted)
        })
    });
    assert!(aborted, "expected an aborted assistant entry");
}

// ---------------------------------------------------------------------------
// Compaction basics
// ---------------------------------------------------------------------------

/// upstream: "a manual compaction places a summary entry with the first kept head".
#[tokio::test]
async fn manual_compaction_places_summary() {
    let settings = HarnessSettings {
        compaction: Some(CompactionPolicyPatch {
            keep_recent_tokens: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        Vec::new(),
        Some(settings),
        test_models(vec![Script::Message(text_message(
            "the summary",
            StopReason::Stop,
        ))]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let conversation_id = conversation.id();
    for index in 0..4 {
        let change = rpi_durable::session::commit_fn(move |tx| {
            Box::pin(async move {
                let mut draft = EntryDraft::new(rpi_durable::entries::USER_ENTRY);
                draft.model = Some(vec![Message::User(rpi_ai::types::UserMessage {
                    role: rpi_ai::types::UserRole::User,
                    content: rpi_ai::types::UserContent::Text(format!("message number {index}")),
                    timestamp: index as i64,
                })]);
                tx.append_entry(conversation_id, draft).await?;
                Ok(())
            })
        });
        opened
            .harness
            .session()
            .commit(change, &context())
            .await
            .expect("append");
    }
    let create = rpi_durable::session::commit_fn(move |tx| {
        Box::pin(async move {
            create_compaction(tx, conversation_id, CompactionReason::Manual, None, None).await
        })
    });
    let task_id = opened
        .harness
        .session()
        .commit(create, &context())
        .await
        .expect("create compaction");
    let settled = opened
        .harness
        .wait_for_task(task_id, &context())
        .await
        .expect("wait compaction");
    assert!(matches!(
        settled.record.state,
        rpi_durable::types::TaskState::Terminal { .. }
    ));
    let entries = entries(&conversation).await;
    let compaction = entries
        .iter()
        .find(|entry| entry.kind == rpi_durable::entries::COMPACTION_ENTRY)
        .expect("compaction entry");
    assert!(compaction.head.is_some());
    assert_eq!(
        compaction.data.as_ref().and_then(|data| data.get("reason")),
        Some(&serde_json::json!("manual"))
    );
    let text = compaction
        .model
        .iter()
        .flatten()
        .find_map(|message| match message {
            Message::User(user) => Some(serde_json::to_string(&user.content).unwrap_or_default()),
            _ => None,
        })
        .unwrap_or_default();
    assert!(text.contains("the summary"), "got {text}");
}

#[tokio::test]
async fn blocking_compaction_failure_is_visible_and_cleared_by_a_summary() {
    let settings = HarnessSettings {
        retry: Some(ConversationRetryPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        compaction: Some(CompactionPolicyPatch {
            reserve_tokens: Some(0),
            keep_recent_tokens: Some(1),
            background_tokens: Some(0),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut model = generation_support::model();
    model.context_window = 1;
    let opened = open(
        Vec::new(),
        Some(settings),
        test_models_with_model(
            vec![
                Script::Message(error_message("compaction exploded", "compaction exploded")),
                Script::Message(text_message("the next summary", StopReason::Stop)),
            ],
            model,
        ),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let conversation_id = conversation.id();
    for index in 0..4 {
        let change = rpi_durable::session::commit_fn(move |tx| {
            Box::pin(async move {
                let mut draft = EntryDraft::new(rpi_durable::entries::USER_ENTRY);
                draft.model = Some(vec![Message::User(rpi_ai::types::UserMessage {
                    role: rpi_ai::types::UserRole::User,
                    content: rpi_ai::types::UserContent::Text(format!("history {index}")),
                    timestamp: index as i64,
                })]);
                tx.append_entry(conversation_id, draft).await?;
                Ok(())
            })
        });
        opened
            .harness
            .session()
            .commit(change, &context())
            .await
            .expect("append history");
    }
    let submission = submit_input(&conversation, "hi").await;
    let settled = submission.wait(&context()).await.expect("wait");
    match input_status(&settled) {
        Some(InputSubmissionStatus::Unanswered { reason, detail, .. }) => {
            assert_eq!(reason, "model_error");
            assert!(
                detail
                    .as_ref()
                    .is_some_and(|detail| detail.to_string().contains("Compaction failed")),
                "unexpected detail: {detail:?}"
            );
        }
        other => panic!("expected a compaction failure, got {other:?}"),
    }

    let compaction_failure = || async {
        let live = opened
            .harness
            .session()
            .snapshot(
                &LIVE_DOC,
                DocOwner::Conversation(conversation_id),
                &context(),
            )
            .await
            .expect("live")
            .expect("present");
        let state: LiveState =
            serde_json::from_value(serde_json::Value::Object(live)).expect("live state");
        state.compaction_failure
    };
    let failure = compaction_failure().await.expect("compaction failure");
    assert!(failure.error.contains("compaction exploded"), "{failure:?}");

    let create = rpi_durable::session::commit_fn(move |tx| {
        Box::pin(async move {
            create_compaction(tx, conversation_id, CompactionReason::Manual, None, None).await
        })
    });
    let task_id = opened
        .harness
        .session()
        .commit(create, &context())
        .await
        .expect("create compaction");
    opened
        .harness
        .wait_for_task(task_id, &context())
        .await
        .expect("wait compaction");
    assert!(
        compaction_failure().await.is_none(),
        "a summary clears the old failure"
    );
}

/// V18-06 FR-F: a dynamic model source is read at each use, not cached at open.
#[tokio::test]
async fn dynamic_models_source_is_read_for_each_request() {
    use rpi_durable::harness::ModelsSource;
    use rpi_durable::storage::MemoryStorage;

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let base = test_models(vec![Script::Message(text_message("ok", StopReason::Stop))]);
    let counter = Arc::clone(&calls);
    let source = ModelsSource::Dynamic(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        base.clone()
    }));
    let opened = open_with_sources(
        Arc::new(MemoryStorage::new()),
        Vec::new(),
        None,
        source,
        None,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    assert!(calls.load(Ordering::SeqCst) >= 1);
}

/// V18-06 FR-F: a dynamic settings source is read at each scheduling use.
#[tokio::test]
async fn dynamic_settings_source_is_read_for_each_use() {
    use rpi_durable::harness::{HarnessSettings, ModelsSource, SettingsSource};
    use rpi_durable::storage::MemoryStorage;

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let source = SettingsSource::Dynamic(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Some(HarnessSettings::default())
    }));
    let opened = open_with_sources(
        Arc::new(MemoryStorage::new()),
        Vec::new(),
        Some(source),
        ModelsSource::Fixed(test_models(vec![Script::Message(text_message(
            "ok",
            StopReason::Stop,
        ))])),
        None,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    assert!(calls.load(Ordering::SeqCst) >= 1);
}

struct ControlledTool {
    name: String,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    control: ToolControl,
}

#[async_trait]
impl ToolExecute for ControlledTool {
    async fn execute_result(
        &self,
        _args: rpi_durable::chord::json::JsonObject,
        api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        self.started.notify_one();
        self.release.notified().await;
        api.output(self.name.as_bytes(), None).expect("output");
        Ok(ToolExecutionResult {
            control: Some(self.control.clone()),
            ..Default::default()
        })
    }
}

fn controlled_extension(
    name: &str,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    control: ToolControl,
) -> Extension {
    Extension {
        name: "controlled".to_string(),
        tools: vec![ToolRegistration {
            tool: AiTool {
                name: name.to_string(),
                description: name.to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                constrained_sampling: None,
            },
            namespace: None,
            replay: ToolReplay::Safe,
            execution_mode: None,
            prepare_arguments: None,
            output_limits: None,
            structured_output_schema: None,
            callers: None,
            deferred: false,
            execute: Arc::new(ControlledTool {
                name: name.to_string(),
                started,
                release,
                control,
            }),
        }],
        ..Extension::default()
    }
}

async fn queue_steering(
    conversation: &Arc<dyn rpi_durable::harness::Conversation>,
    content: &str,
) -> Arc<dyn rpi_durable::harness::Submission> {
    conversation
        .submit(
            rpi_durable::harness::SubmissionDraft::Input(
                rpi_durable::harness::InputSubmissionDraft {
                    request_id: None,
                    notify: None,
                    content: rpi_ai::types::UserContent::Text(content.to_string()),
                    when_busy: Some(rpi_durable::harness::WhenBusy::Steer),
                    when_idle: None,
                    entry: None,
                    on_abort: None,
                },
            ),
            &context(),
        )
        .await
        .expect("queue steering")
}

async fn queue_entry_write(
    conversation: &Arc<dyn rpi_durable::harness::Conversation>,
    entry: EntryDraft,
) -> Arc<dyn rpi_durable::harness::Submission> {
    conversation
        .submit(
            rpi_durable::harness::SubmissionDraft::Write(
                rpi_durable::harness::WriteSubmissionDraft {
                    request_id: None,
                    notify: None,
                    entry,
                },
            ),
            &context(),
        )
        .await
        .expect("queue write")
}

#[tokio::test]
async fn handoff_resets_before_selected_items_and_preserves_the_run() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release_tool = Arc::new(tokio::sync::Notify::new());
    let release_answer = Arc::new(tokio::sync::Notify::new());
    let (models, _, requests) = generation_support::test_models_with_recovery_log(vec![
        Script::Message(tool_use_message("handoff", "c1", serde_json::json!({}))),
        Script::GatedMessage {
            message: text_message("after handoff", StopReason::Stop),
            gate: Arc::clone(&release_answer),
        },
        Script::Message(text_message("after follow-up", StopReason::Stop)),
    ]);
    let opened = open(
        vec![controlled_extension(
            "handoff",
            Arc::clone(&started),
            Arc::clone(&release_tool),
            ToolControl {
                handoff: Some("new context".to_string()),
                ..Default::default()
            },
        )],
        None,
        models,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    let initial_task = run_task_id(&opened, conversation.id()).await.expect("run");
    let steering = queue_steering(&conversation, "steer").await;
    let mut passive = EntryDraft::new("test.write");
    passive.model = Some(vec![Message::User(rpi_ai::types::UserMessage {
        role: rpi_ai::types::UserRole::User,
        content: rpi_ai::types::UserContent::Text("passive".to_string()),
        timestamp: 0,
    })]);
    let write = queue_entry_write(&conversation, passive).await;
    let follow_up = queue_follow_up(&conversation, "follow up").await;
    release_tool.notify_one();
    for _ in 0..200 {
        if requests.lock().expect("requests").len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(requests.lock().expect("requests").len(), 2);
    let successor = run_task_id(&opened, conversation.id())
        .await
        .expect("handed run");
    assert_ne!(
        successor, initial_task,
        "the generation is replaced, not the run's history"
    );
    release_answer.notify_one();
    for submission in [&running, &steering, &follow_up] {
        let settled = submission.wait(&context()).await.expect("settled input");
        assert_eq!(settled.status(), "done");
    }
    write.wait(&context()).await.expect("write");
    let entries = entries(&conversation).await;
    let position = |kind: &str, text: &str| {
        entries
            .iter()
            .position(|entry| {
                entry.kind == kind
                    && (text.is_empty()
                        || entry.model.iter().flatten().any(|message| {
                            serde_json::to_string(message)
                                .unwrap_or_default()
                                .contains(text)
                        }))
            })
            .unwrap_or_else(|| panic!("missing {kind} containing {text}"))
    };
    let reset = position(rpi_durable::entries::RESET_ENTRY, "new context");
    let passive = position("test.write", "");
    let steer = position(rpi_durable::entries::USER_ENTRY, "steer");
    let follow = position(rpi_durable::entries::USER_ENTRY, "follow up");
    assert!(
        reset < passive && passive < steer && steer < follow,
        "reset={reset} passive={passive} steer={steer} follow={follow}: {entries:#?}"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.kind == "test.write")
            .count(),
        1
    );
    assert_eq!(requests.lock().expect("requests").len(), 3);
    opened.harness.close(&context()).await.expect("close");
}

#[tokio::test]
async fn a_selected_reset_settles_the_old_run_unanswered() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release_tool = Arc::new(tokio::sync::Notify::new());
    let (models, _, requests) = generation_support::test_models_with_recovery_log(vec![
        Script::Message(tool_use_message("plain", "c1", serde_json::json!({}))),
        Script::Message(text_message("after reset", StopReason::Stop)),
    ]);
    let opened = open(
        vec![controlled_extension(
            "plain",
            Arc::clone(&started),
            Arc::clone(&release_tool),
            ToolControl::default(),
        )],
        None,
        models,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    let steering = queue_steering(&conversation, "new start").await;
    let mut reset = EntryDraft::new(rpi_durable::entries::RESET_ENTRY);
    reset.head = Some(rpi_durable::session::EntryHead::This);
    queue_entry_write(&conversation, reset).await;
    release_tool.notify_one();
    let settled = running.wait(&context()).await.expect("old run");
    assert!(matches!(
        input_status(&settled),
        Some(InputSubmissionStatus::Unanswered { reason, .. }) if reason == "reset"
    ));
    assert_eq!(
        steering.wait(&context()).await.expect("new run").status(),
        "done"
    );
    assert!(
        entries(&conversation)
            .await
            .iter()
            .any(|entry| entry.kind == rpi_durable::entries::RESET_ENTRY)
    );
    assert_eq!(requests.lock().expect("requests").len(), 2);
    opened.harness.close(&context()).await.expect("close");
}

#[tokio::test]
async fn only_terminate_ends_the_tool_run_done() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release_tool = Arc::new(tokio::sync::Notify::new());
    let (models, _, requests) =
        generation_support::test_models_with_recovery_log(vec![Script::Message(tool_use_message(
            "stop",
            "c1",
            serde_json::json!({}),
        ))]);
    let opened = open(
        vec![controlled_extension(
            "stop",
            Arc::clone(&started),
            Arc::clone(&release_tool),
            ToolControl {
                terminate: Some(true),
                handoff: Some("last reset".to_string()),
                ..Default::default()
            },
        )],
        None,
        models,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    release_tool.notify_one();
    assert_eq!(
        running.wait(&context()).await.expect("done").status(),
        "done"
    );
    assert_eq!(requests.lock().expect("requests").len(), 1);
    assert!(run_task_id(&opened, conversation.id()).await.is_none());
    assert!(
        entries(&conversation)
            .await
            .iter()
            .any(|entry| entry.kind == rpi_durable::entries::RESET_ENTRY)
    );
    opened.harness.close(&context()).await.expect("close");
}

// ---------------------------------------------------------------------------
// afterFailedRun (V18-06 FR-H R4)
// ---------------------------------------------------------------------------

struct BlockingTool {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolExecute for BlockingTool {
    async fn execute_result(
        &self,
        _args: rpi_durable::chord::json::JsonObject,
        api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        self.started.notify_one();
        self.release.notified().await;
        api.output(b"released", None).expect("output");
        Ok(ToolExecutionResult::default())
    }
}

fn blocking_extension(
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
) -> Extension {
    Extension {
        name: "blocking".to_string(),
        tools: vec![ToolRegistration {
            tool: AiTool {
                name: "block".to_string(),
                description: "block".to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                constrained_sampling: None,
            },
            namespace: None,
            replay: ToolReplay::Safe,
            execution_mode: None,
            prepare_arguments: None,
            output_limits: None,
            structured_output_schema: None,
            callers: None,
            deferred: false,
            execute: Arc::new(BlockingTool { started, release }),
        }],
        ..Extension::default()
    }
}

async fn queue_follow_up(
    conversation: &Arc<dyn rpi_durable::harness::Conversation>,
    content: &str,
) -> Arc<dyn rpi_durable::harness::Submission> {
    use rpi_durable::harness::{InputSubmissionDraft, SubmissionDraft, WhenBusy};
    conversation
        .submit(
            SubmissionDraft::Input(InputSubmissionDraft {
                request_id: None,
                notify: None,
                content: rpi_ai::types::UserContent::Text(content.to_string()),
                when_busy: Some(WhenBusy::FollowUp),
                when_idle: None,
                entry: None,
                on_abort: None,
            }),
            &context(),
        )
        .await
        .expect("queue follow-up")
}

/// `withdraw` settles the queued input `unanswered` with reason `run_failed`.
#[tokio::test]
async fn after_failed_run_withdraw_settles_queued_inputs() {
    use rpi_durable::harness::{AfterFailedRun, HarnessSettings};
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let settings = HarnessSettings {
        after_failed_run: Some(AfterFailedRun::Withdraw),
        retry: Some(ConversationRetryPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        vec![blocking_extension(
            Arc::clone(&started),
            Arc::clone(&release),
        )],
        Some(settings),
        test_models(vec![
            Script::Message(tool_use_message("block", "c1", serde_json::json!({}))),
            Script::Message(error_message("fatal", "bad request")),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    let queued = queue_follow_up(&conversation, "later").await;
    release.notify_one();
    let _first = running.wait(&context()).await.expect("first run");
    let record = queued.status(&context()).await.expect("queued status");
    assert_eq!(record.status(), "unanswered");
    match record {
        SubmissionRecord::Input {
            status: InputSubmissionStatus::Unanswered { reason, .. },
            ..
        } => assert_eq!(reason, "run_failed"),
        other => panic!("unexpected record {other:?}"),
    }
}

/// `continue` starts the next run with the queued input.
#[tokio::test]
async fn after_failed_run_continue_starts_the_next_run() {
    use rpi_durable::harness::{AfterFailedRun, HarnessSettings};
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let settings = HarnessSettings {
        after_failed_run: Some(AfterFailedRun::Continue),
        retry: Some(ConversationRetryPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        vec![blocking_extension(
            Arc::clone(&started),
            Arc::clone(&release),
        )],
        Some(settings),
        test_models(vec![
            Script::Message(tool_use_message("block", "c1", serde_json::json!({}))),
            Script::Message(error_message("fatal", "bad request")),
            Script::Message(text_message("recovered", StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    let queued = queue_follow_up(&conversation, "later").await;
    release.notify_one();
    running.wait(&context()).await.expect("first run");
    let record = queued.wait(&context()).await.expect("second run");
    assert_eq!(record.status(), "done");
}

/// `keep` leaves queued inputs queued after the failed run.
#[tokio::test]
async fn after_failed_run_keep_leaves_the_queue() {
    use rpi_durable::harness::{AfterFailedRun, HarnessSettings};
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let settings = HarnessSettings {
        after_failed_run: Some(AfterFailedRun::Keep),
        retry: Some(ConversationRetryPolicyPatch {
            enabled: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let opened = open(
        vec![blocking_extension(
            Arc::clone(&started),
            Arc::clone(&release),
        )],
        Some(settings),
        test_models(vec![
            Script::Message(tool_use_message("block", "c1", serde_json::json!({}))),
            Script::Message(error_message("fatal", "bad request")),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let running = submit_input(&conversation, "hi").await;
    started.notified().await;
    let queued = queue_follow_up(&conversation, "later").await;
    release.notify_one();
    running.wait(&context()).await.expect("first run");
    assert_eq!(
        queued.status(&context()).await.expect("status").status(),
        "queued"
    );
}

// ---------------------------------------------------------------------------
// onAbort: "keep" (durable `e67aa1a4e` @ fb0fe823)
// ---------------------------------------------------------------------------

/// Text of every `pi.user` entry, in order.
fn user_texts(entries: &[EntryRecord]) -> Vec<String> {
    let mut texts = Vec::new();
    for entry in entries {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            if let rpi_ai::types::Message::User(user) = message
                && let rpi_ai::types::UserContent::Text(text) = &user.content
            {
                texts.push(text.clone());
            }
        }
    }
    texts
}

async fn inbox_items(
    harness: &Arc<rpi_durable::harness::HarnessImpl>,
    conversation_id: ConversationId,
) -> Vec<rpi_durable::harness::InboxItem> {
    let value = harness
        .session()
        .snapshot(
            &rpi_durable::harness::INBOX_DOC,
            DocOwner::Conversation(conversation_id),
            &context(),
        )
        .await
        .expect("inbox")
        .expect("present");
    let state: rpi_durable::harness::InboxState =
        serde_json::from_value(serde_json::Value::Object(value)).expect("inbox state");
    state.items
}

async fn submit_with(
    conversation: &Arc<dyn rpi_durable::harness::Conversation>,
    content: &str,
    when_busy: Option<rpi_durable::harness::WhenBusy>,
    on_abort: Option<rpi_durable::harness::InputOnAbort>,
) -> Arc<dyn rpi_durable::harness::Submission> {
    conversation
        .submit(
            rpi_durable::harness::SubmissionDraft::Input(
                rpi_durable::harness::InputSubmissionDraft {
                    request_id: None,
                    notify: None,
                    content: rpi_ai::types::UserContent::Text(content.to_string()),
                    when_busy,
                    when_idle: None,
                    entry: None,
                    on_abort,
                },
            ),
            &context(),
        )
        .await
        .expect("submit")
}

async fn wait_for_run(
    opened: &generation_support::Opened,
    conversation_id: ConversationId,
) -> TaskId {
    for _ in 0..400 {
        if let Some(task_id) = run_task_id(opened, conversation_id).await {
            return task_id;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("run did not start");
}

/// upstream: "keeps onAbort: keep inputs queued through a conversation abort; the next input places them".
#[tokio::test]
async fn on_abort_keep_survives_a_conversation_abort_and_the_next_input_places_it() {
    let first_gate = Arc::new(tokio::sync::Notify::new());
    let fourth_gate = Arc::new(tokio::sync::Notify::new());
    let (models, _, _) = generation_support::test_models_with_recovery_log(vec![
        Script::GatedMessage {
            message: text_message("first", StopReason::Stop),
            gate: Arc::clone(&first_gate),
        },
        Script::Message(text_message("second", StopReason::Stop)),
        Script::Message(text_message("third", StopReason::Stop)),
        Script::GatedMessage {
            message: text_message("fourth", StopReason::Stop),
            gate: Arc::clone(&fourth_gate),
        },
    ]);
    let opened = open(Vec::new(), None, models).await;
    let conversation = root_ready(&opened.harness).await;
    let input = submit_input(&conversation, "a").await;
    let _first = wait_for_run(&opened, conversation.id()).await;
    let withdrawn = submit_with(&conversation, "w", None, None).await;
    let kept = submit_with(
        &conversation,
        "k",
        Some(rpi_durable::harness::WhenBusy::FollowUp),
        Some(rpi_durable::harness::InputOnAbort::Keep),
    )
    .await;
    conversation
        .abort(
            &context(),
            rpi_durable::harness::types::ConversationAbortOptions { background: false },
        )
        .await
        .expect("abort");
    // The scripted provider does not cancel its stream: end it so the
    // aborted run finishes, as an aborted fetch would.
    first_gate.notify_one();
    for settled in [
        withdrawn.wait(&context()).await,
        input.wait(&context()).await,
    ] {
        match input_status(&settled.expect("wait")) {
            Some(InputSubmissionStatus::Unanswered { reason, .. }) => assert_eq!(reason, "aborted"),
            other => panic!("expected Unanswered(aborted), got {other:?}"),
        }
    }
    // Kept as a failed run keeps its queue: still queued, no run started for it.
    let items = inbox_items(&opened.harness, conversation.id()).await;
    assert_eq!(items.len(), 1, "only the kept input stays: {items:?}");
    assert_eq!(items[0].mode(), "followUp");
    assert_eq!(
        items[0].on_abort(),
        Some(rpi_durable::harness::InputOnAbort::Keep)
    );
    assert!(
        matches!(
            kept.status(&context()).await.expect("status"),
            SubmissionRecord::Input {
                status: InputSubmissionStatus::Queued,
                ..
            }
        ),
        "the kept input is still queued"
    );
    // The next input queues behind it and places it first (one follow-up at a time: a run each).
    let next = submit_input(&conversation, "n").await;
    assert!(
        matches!(
            kept.wait(&context()).await.expect("wait"),
            SubmissionRecord::Input {
                status: InputSubmissionStatus::Done { .. },
                ..
            }
        ),
        "the kept input is answered"
    );
    assert!(
        matches!(
            next.wait(&context()).await.expect("wait"),
            SubmissionRecord::Input {
                status: InputSubmissionStatus::Done { .. },
                ..
            }
        ),
        "the next input is answered"
    );
    // "a" was placed before its run aborted; "w" was withdrawn and never placed.
    let texts = user_texts(&entries(&conversation).await);
    assert_eq!(
        texts,
        ["a", "k", "n"],
        "the kept input is placed before the next one"
    );
    // The explicit withdrawal still withdraws a kept input.
    let _running = submit_input(&conversation, "b").await;
    let _busy = wait_for_run(&opened, conversation.id()).await;
    let explicit = submit_with(
        &conversation,
        "e",
        None,
        Some(rpi_durable::harness::InputOnAbort::Keep),
    )
    .await;
    assert_eq!(
        opened
            .harness
            .abort_submission(explicit.id(), &context(), Some(conversation.id()))
            .await
            .expect("explicit abort"),
        rpi_durable::harness::types::SubmissionAbortResult::Aborted
    );
    assert!(matches!(
        explicit.wait(&context()).await.expect("wait"),
        SubmissionRecord::Input {
            status: InputSubmissionStatus::Unanswered { .. },
            ..
        }
    ));
    fourth_gate.notify_one();
    conversation
        .abort(
            &context(),
            rpi_durable::harness::types::ConversationAbortOptions { background: false },
        )
        .await
        .expect("final abort");
    opened.harness.close(&context()).await.expect("close");
}

// ---------------------------------------------------------------------------
// images/fit: the fit-images extension (durable `76c79d8bb` @ fb0fe823)
// ---------------------------------------------------------------------------

/// A PNG of `width` x `height`, as the model takes it.
fn picture(width: u32, height: u32) -> rpi_ai::types::ImageContent {
    let image = image::DynamicImage::new_rgb8(width, height);
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode png");
    rpi_ai::types::ImageContent {
        data: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes.get_ref()),
        mime_type: "image/png".to_string(),
    }
}

fn decoded_picture(data: &str) -> (u32, u32) {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .expect("base64");
    let image = image::load_from_memory(&bytes).expect("decode");
    (image.width(), image.height())
}

struct PictureTool;

#[async_trait]
impl ToolExecute for PictureTool {
    async fn execute_result(
        &self,
        _args: rpi_durable::chord::json::JsonObject,
        api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        if api.call_id() == "small" {
            return Ok(ToolExecutionResult {
                output: Some(vec![rpi_ai::types::ToolResultContent::Image(picture(8, 6))]),
                ..ToolExecutionResult::default()
            });
        }
        Ok(ToolExecutionResult {
            output: Some(vec![
                rpi_ai::types::ToolResultContent::Text(rpi_ai::types::TextContent {
                    text: "here".to_string(),
                    text_signature: None,
                }),
                rpi_ai::types::ToolResultContent::Image(picture(400, 100)),
            ]),
            diagnostics: Some(vec![ToolDiagnostic {
                severity: DiagnosticSeverity::Info,
                message: "the tool's own".to_string(),
                code: None,
            }]),
            ..ToolExecutionResult::default()
        })
    }
}

fn picture_extension() -> Extension {
    Extension {
        name: "picture".to_string(),
        tools: vec![ToolRegistration {
            tool: AiTool {
                name: "picture".to_string(),
                description: "A picture".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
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
            execute: Arc::new(PictureTool),
        }],
        ..Extension::default()
    }
}

/// upstream: "fits a tool result's images to the conversation model's limits before it is committed".
#[tokio::test]
async fn fit_images_extension_fits_tool_result_images_to_the_model_limits() {
    let mut model = generation_support::model();
    model.input = vec![
        rpi_ai::types::InputModality::Text,
        rpi_ai::types::InputModality::Image,
    ];
    model.input_limits = Some(rpi_ai::types::ModelInputLimits {
        max_request_bytes: None,
        images: Some(rpi_ai::types::ModelImageInputLimits {
            resize: Some(rpi_ai::types::ModelImageResizeOptions {
                max_width: Some(100),
                max_height: None,
                max_bytes: None,
                jpeg_quality: None,
            }),
            max_per_message: None,
            max_per_request: None,
        }),
    });
    let calls = {
        let mut value =
            serde_json::to_value(text_message("", StopReason::ToolUse)).expect("message");
        value["content"] = serde_json::json!([
            { "type": "toolCall", "id": "wide", "name": "picture", "arguments": {} },
            { "type": "toolCall", "id": "small", "name": "picture", "arguments": {} }
        ]);
        serde_json::from_value(value).expect("assistant message")
    };
    let models = generation_support::test_models_with_model(
        vec![
            Script::Message(calls),
            Script::Message(text_message("done", StopReason::Stop)),
        ],
        model,
    );
    let opened = open(
        vec![
            picture_extension(),
            rpi_durable::tools::create_fit_images_extension(Arc::new(
                rpi_durable::tools::BuiltinImageProcessor,
            )),
        ],
        None,
        models,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "show").await;
    assert!(matches!(
        input_status(&submission.wait(&context()).await.expect("wait")),
        Some(InputSubmissionStatus::Done { .. })
    ));
    let stored_entries = entries(&conversation).await;
    let mut stored: std::collections::BTreeMap<&str, &Vec<rpi_ai::types::ToolResultContent>> =
        std::collections::BTreeMap::new();
    for entry in &stored_entries {
        for message in entry.model.iter().flatten() {
            if let Message::ToolResult(result) = message {
                stored.insert(result.tool_call_id.as_str(), &result.content);
            }
        }
    }
    let wide = stored.get("wide").expect("wide stored");
    assert!(matches!(
        &wide[0],
        rpi_ai::types::ToolResultContent::Text(text) if text.text == "here"
    ));
    let rpi_ai::types::ToolResultContent::Image(image) = &wide[1] else {
        panic!("the fitted item is an image: {wide:?}");
    };
    assert_eq!(decoded_picture(&image.data), (100, 25));
    let texts = tool_result_texts(&stored_entries);
    let harness_note = texts
        .iter()
        .find(|text| text.contains("Resized from 400x100"))
        .expect("the resize note is in the stored result");
    assert!(
        harness_note.contains("[info] the tool's own")
            && harness_note.contains(
                "[info] Resized from 400x100 to 100x25. Multiply coordinates by 4.00 to map them to the original."
            ),
        "{harness_note}"
    );
    // An image that fits is stored as the tool made it, without a note.
    let small = stored.get("small").expect("small stored");
    assert_eq!(small.len(), 1, "{small:?}");
    let rpi_ai::types::ToolResultContent::Image(small_image) = &small[0] else {
        panic!("{small:?}");
    };
    assert_eq!(decoded_picture(&small_image.data), (8, 6));
    assert!(
        !texts.join("\n").contains("8x6"),
        "no note for a fitting image"
    );
    opened.harness.close(&context()).await.expect("close");
}

/// The provider session IDs released so far, through the process-global
/// cleanup every Harness of this test binary shares: the tests read only what
/// came after a mark, and look for their own session IDs.
static RELEASED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record(session: Option<&str>) {
    RELEASED
        .lock()
        .unwrap()
        .push(session.unwrap_or_default().to_string());
}

/// Whether `session_id` was released after `mark`.
fn released_after(mark: usize, session_id: &str) -> bool {
    RELEASED
        .lock()
        .unwrap()
        .iter()
        .skip(mark)
        .any(|released| released == session_id)
}

async fn provider_session_id(
    harness: &rpi_durable::harness::HarnessImpl,
    conversation: ConversationId,
) -> String {
    let value = harness
        .session()
        .snapshot(
            &rpi_durable::harness::PROVIDER_DOC,
            DocOwner::Conversation(conversation),
            &context(),
        )
        .await
        .expect("provider doc")
        .expect("present");
    let provider: rpi_durable::harness::ProviderState =
        serde_json::from_value(serde_json::Value::Object(value)).expect("state");
    provider.session_id
}

/// Upstream "cleans up provider session resources after running tasks join"
/// (the join ordering) and the basic release at close.
#[tokio::test]
async fn closing_a_harness_releases_the_provider_resources_its_tasks_used() {
    rpi_ai::session_resources::register_session_resource_cleanup(record);
    let (models, _, _) = generation_support::test_models_with_recovery_log(vec![
        Script::Message(text_message("first", StopReason::Stop)),
        Script::Message(text_message("second", StopReason::Stop)),
    ]);
    let opened = open(Vec::new(), None, models).await;
    let mark = RELEASED.lock().unwrap().len();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    submission.wait(&context()).await.expect("wait");
    let session_id = provider_session_id(&opened.harness, conversation.id()).await;
    assert!(
        !released_after(mark, &session_id),
        "nothing is released before close"
    );
    opened.harness.close(&context()).await.expect("close");
    assert!(
        released_after(mark, &session_id),
        "the Harness's provider session is released at close"
    );
    // Releasing again at a second close would be a no-op: the ids are cleared.
    let before = RELEASED.lock().unwrap().len();
    let _ = opened.harness.close(&context()).await;
    assert_eq!(RELEASED.lock().unwrap().len(), before);
}

/// Upstream "cleans up provider session resources when the Harness fails": a
/// failed Session never runs `close()`, and still releases them.
#[tokio::test]
async fn a_failed_harness_releases_the_provider_resources_its_tasks_used() {
    rpi_ai::session_resources::register_session_resource_cleanup(record);
    let (models, _, _) = generation_support::test_models_with_recovery_log(vec![Script::Message(
        text_message("ok", StopReason::Stop),
    )]);
    let storage = Arc::new(session_support::ControlledStorage::new());
    let opened = open_with_storage(
        Arc::clone(&storage) as Arc<dyn rpi_durable::types::Storage>,
        Vec::new(),
        None,
        models,
    )
    .await;
    let mark = RELEASED.lock().unwrap().len();
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "go").await;
    submission.wait(&context()).await.expect("wait");
    let session_id = provider_session_id(&opened.harness, conversation.id()).await;
    storage.fail_next_commit(rpi_durable::errors::StorageError::message("disk gone"));
    let id = conversation.id();
    let failed = opened
        .harness
        .session()
        .commit(
            rpi_durable::session::commit_fn(move |tx| {
                Box::pin(async move {
                    tx.append_entry(
                        id,
                        EntryDraft {
                            kind: "note".to_string(),
                            model: None,
                            data: None,
                            head: None,
                            edits: None,
                        },
                    )
                    .await?;
                    Ok(())
                })
            }),
            &context(),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    let closed = opened.harness.session().closed().await;
    assert!(
        matches!(closed, rpi_durable::session::SessionEnd::Failed { .. }),
        "{closed:?}"
    );
    // The close listeners join the invocations and release the resources; no
    // `close()` is called.
    for _ in 0..2000 {
        if released_after(mark, &session_id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        released_after(mark, &session_id),
        "the failed Harness's provider session is released"
    );
}

/// Upstream "does not clean up provider session resources owned by another
/// Harness": a Harness releases the IDs its own task runtimes used only.
#[tokio::test]
async fn closing_a_harness_leaves_the_provider_resources_of_another_harness_alone() {
    rpi_ai::session_resources::register_session_resource_cleanup(record);
    let (first_models, _, _) = generation_support::test_models_with_recovery_log(vec![
        Script::Message(text_message("first root", StopReason::Stop)),
        Script::Message(text_message("first child", StopReason::Stop)),
    ]);
    let (second_models, _, _) =
        generation_support::test_models_with_recovery_log(vec![Script::Message(text_message(
            "second",
            StopReason::Stop,
        ))]);
    let first = open(Vec::new(), None, first_models).await;
    let first_child = first
        .harness
        .create_conversation(
            rpi_durable::harness::ConversationCreateOptions {
                ownership: rpi_durable::session::ConversationOwnership::Ownerless,
                agent: Some(rpi_durable::harness::AgentChange {
                    model: Some(Some(rpi_durable::harness::ModelRef {
                        provider: "test".to_string(),
                        model_id: "test-model".to_string(),
                    })),
                    ..Default::default()
                }),
                init: None,
            },
            &context(),
        )
        .await
        .expect("child conversation");
    let second = open(Vec::new(), None, second_models).await;
    let first_child: Arc<dyn rpi_durable::harness::Conversation> = first_child;
    let mark = RELEASED.lock().unwrap().len();
    let first_root = root_ready(&first.harness).await;
    submit_input(&first_root, "allocate first root")
        .await
        .wait(&context())
        .await
        .expect("wait");
    submit_input(&first_child, "allocate first child")
        .await
        .wait(&context())
        .await
        .expect("wait");
    let second_root = root_ready(&second.harness).await;
    submit_input(&second_root, "allocate second")
        .await
        .wait(&context())
        .await
        .expect("wait");
    let first_id = provider_session_id(&first.harness, first_root.id()).await;
    let first_child_id = provider_session_id(&first.harness, first_child.id()).await;
    let second_id = provider_session_id(&second.harness, second_root.id()).await;
    assert_ne!(first_id, second_id);
    assert_ne!(first_child_id, second_id);
    first.harness.close(&context()).await.expect("close");
    assert!(released_after(mark, &first_id));
    assert!(released_after(mark, &first_child_id));
    assert!(
        !released_after(mark, &second_id),
        "another Harness's session is not released"
    );
    second.harness.close(&context()).await.expect("close");
    assert!(released_after(mark, &second_id));
}
