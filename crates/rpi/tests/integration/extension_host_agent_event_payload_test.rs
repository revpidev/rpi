//! Agent-event payload forwarding tests (HR-A / HR-B / HR-C,
//! rpi-docs/extensions/rpi-statusline/03-realtime-token-count §1.3):
//! the 8 agent events that upstream `_emitExtensionEvent`
//! (agent-session.ts:727-808) forwards WITH payloads must reach extension
//! handlers in the exact upstream shapes — `message_update` carries
//! `message` + `assistantMessageEvent`, `turn_start` carries `turnIndex` +
//! unix-ms `timestamp`, tool events carry `toolCallId`/`toolName`/… .
//!
//! Full-stack chain per case: faux provider → Agent loop →
//! `AgentSession::handle_agent_event` → `emit_extension_event` →
//! ExtensionHostAdapter → NativeExtensionHost → inline handler.
//!
//! Also covers the `ctx.sessionFile` additive host-call (HR-E / ADR-0022)
//! round trip through the session-bound `ContextActions`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rpi_agent::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use rpi_ext_host::api::ContextActions;
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxModelDefinition, FauxProvider, FauxProviderOptions,
    FauxResponseStep, faux_assistant_message, faux_text, faux_tool_call,
};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rpi-agent-payload-{id}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A custom tool that reports one partial update mid-execution (drives
/// `tool_execution_update`) and then returns a plain result.
struct UpdatingTool;

#[async_trait::async_trait]
impl AgentTool for UpdatingTool {
    fn name(&self) -> &str {
        "updating"
    }

    fn label(&self) -> &str {
        "updating"
    }

    fn description(&self) -> &str {
        "reports a partial update"
    }

    fn parameters(&self) -> &Value {
        static PARAMETERS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| json!({"type": "object"}))
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: tokio_util::sync::CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, rpi_agent::AgentError> {
        if let Some(on_update) = on_update {
            on_update(AgentToolResult {
                content: vec![rpi_ai::types::ToolResultContent::Text(
                    rpi_ai::types::TextContent {
                        text: "partial".to_owned(),
                        text_signature: None,
                    },
                )],
                ..Default::default()
            });
        }
        Ok(AgentToolResult {
            content: vec![rpi_ai::types::ToolResultContent::Text(
                rpi_ai::types::TextContent {
                    text: format!("final {params}"),
                    text_signature: None,
                },
            )],
            ..Default::default()
        })
    }
}

/// Recorded agent-event payloads: `(event, payload)` in arrival order.
type Records = Arc<Mutex<Vec<(String, Value)>>>;

fn recording_ext(records: Records, events: &[&'static str]) -> InlineExtension {
    let events = events.to_vec();
    let factory: ExtensionFactory = Arc::new(move |api| {
        for event in events.iter().copied() {
            let records = records.clone();
            api.on(
                event,
                Arc::new(move |payload, _ctx| {
                    records
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((event.to_string(), payload));
                    Box::pin(async { Ok(Value::Null) })
                }),
            )
            .expect("register handler");
        }
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Anonymous(factory)
}

/// Records `ctx.is_idle()` from inside a `session_compact` handler: the
/// host must emit the event only after the compaction lock is released
/// (V19-03 S45), otherwise the deferred wake can never observe idle.
fn idle_recording_ext(records: Records, event: &'static str) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        let records = records.clone();
        api.on(
            event,
            Arc::new(move |payload, ctx| {
                let idle = ctx.is_idle().unwrap_or(false);
                records.lock().unwrap_or_else(|e| e.into_inner()).push((
                    event.to_string(),
                    json!({ "idle": idle, "payload": payload }),
                ));
                Box::pin(async { Ok(Value::Null) })
            }),
        )
        .expect("register handler");
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Anonymous(factory)
}

const AGENT_EVENTS: [&str; 8] = [
    "agent_end",
    "turn_start",
    "turn_end",
    "message_start",
    "message_update",
    "tool_execution_start",
    "tool_execution_update",
    "tool_execution_end",
];

struct Fixture {
    session: rpi::core::agent_session::AgentSession,
    records: Records,
    provider: Arc<FauxAiProvider>,
    _tmp: TempDir,
}

/// Full-stack session (w2-test shape): faux provider scripted with a
/// tool-call turn followed by a plain text turn; inline extension records
/// the agent-event payloads.
async fn fixture(responses: Vec<FauxResponseStep>, host: NativeExtensionHost) -> Fixture {
    fixture_shared(responses, Arc::new(host)).await
}

/// [`fixture`] for a host shared with the test (binding the session-backed
/// context actions needs the same `Arc` the session's runner slot holds).
async fn fixture_shared(
    responses: Vec<FauxResponseStep>,
    host: Arc<NativeExtensionHost>,
) -> Fixture {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(200_000),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    });
    provider.set_responses(responses);
    let model = provider.get_model(None).expect("faux model");

    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(
        rpi::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: rpi::core::model_runtime::ModelsPathInput::Path(
                agent_dir.join("models.json"),
            ),
            ..Default::default()
        },
    )
    .await;
    let ai_provider = Arc::new(FauxAiProvider::new(provider.clone()));
    model_runtime
        .register_native_provider(ai_provider.clone())
        .await
        .expect("register faux provider");

    let services = rpi::core::agent_session_services::create_agent_session_services(
        rpi::core::agent_session_services::CreateAgentSessionServicesOptions {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir.clone()),
            settings_manager: None,
            model_runtime: Some(model_runtime.clone()),
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        },
    )
    .await
    .expect("services");

    let session_manager = Arc::new(Mutex::new(
        rpi::core::session_manager::SessionManager::in_memory(
            Some(&cwd),
            rpi::core::session_manager::NewSessionOptions::default(),
        )
        .expect("in-memory session"),
    ));

    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir),
        model_runtime: Some(model_runtime),
        model: Some(model),
        tools: Some(vec!["updating".to_owned()]),
        custom_tools: vec![Arc::new(UpdatingTool)],
        services: Some(services),
        session_manager: Some(session_manager),
        extension_host: Some(host),
        ..Default::default()
    })
    .await
    .expect("create session");

    Fixture {
        session: created.session,
        records: Arc::new(Mutex::new(Vec::new())),
        provider: ai_provider,
        _tmp: tmp,
    }
}

fn tool_call_step() -> FauxResponseStep {
    faux_assistant_message(
        faux_tool_call(
            "updating",
            json!({"n": 1}).as_object().cloned().unwrap(),
            None,
        ),
        FauxAssistantOptions::default(),
    )
    .into()
}

fn text_step(text: &str) -> FauxResponseStep {
    faux_assistant_message(text, FauxAssistantOptions::default()).into()
}

fn records_of(records: &Records, event: &str) -> Vec<Value> {
    records
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(name, _)| name == event)
        .map(|(_, payload)| payload.clone())
        .collect()
}

/// Records the session counts observed INSIDE each assistant `message_end`
/// handler: the counts-only probe, the full snapshot's counts and the
/// session file identity (V19-07 R5.2.8 regression fixture).
fn watermark_recording_ext(records: Records) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        let records = records.clone();
        api.on(
            "message_end",
            Arc::new(move |payload, ctx| {
                let probe = ctx.session_counts().map_err(|error| error.to_string());
                let full = ctx.session_stats().map_err(|error| error.to_string());
                let role = payload
                    .pointer("/message/role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                records.lock().unwrap_or_else(|e| e.into_inner()).push((
                    "message_end".to_owned(),
                    json!({
                        "role": role,
                        "probe": probe,
                        "full": full,
                    }),
                ));
                Box::pin(async { Ok(Value::Null) })
            }),
        )
        .expect("register handler");
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Anonymous(factory)
}

/// V19-07 (R5.2.8 / ADR-0049 decision 8) — host ORDER contract: the host
/// awaits the assistant `message_end` extension handlers BEFORE persisting
/// that message. The statusline reads the counts-only watermark inside that
/// handler; if the order ever flipped, the watermark would already include
/// the finished message and the pending exact total would be double counted.
/// This fixture goes red the moment persistence moves ahead of the handlers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn message_end_handlers_run_before_the_message_is_persisted() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[watermark_recording_ext(records.clone())])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let host = Arc::new(host);
    let fixture = fixture_shared(vec![text_step("done")], host.clone()).await;
    // The real app binds the session-backed context actions at boot; the
    // SDK fixture does not, so bind them here (the probe needs the
    // session-bound `SessionContextActions`).
    rpi::core::extension_actions::bind_session_actions(&host, &fixture.session).await;
    run_prompt(&fixture).await;

    let ends = records_of(&records, "message_end");
    let observed = ends
        .iter()
        .find(|payload| payload["role"] == "assistant")
        .expect("one assistant message_end");
    let probe = &observed["probe"]["Ok"];
    let full = &observed["full"]["Ok"];
    assert!(probe.is_object(), "{observed}");
    // Inside the handler the finished message is NOT yet persisted: both
    // the O(1) probe and the full snapshot agree and do not count it.
    assert_eq!(probe["assistantMessages"], 0, "{probe}");
    assert_eq!(full["assistantMessages"], 0, "{full}");
    assert_eq!(
        probe["entryCount"], full["entryCount"],
        "probe == snapshot entryCount"
    );
    assert_eq!(probe["sessionId"], full["sessionId"]);
    assert!(probe.get("tokens").is_none(), "the probe carries no usage");
    // After the run the message IS persisted: the manager counts it, so the
    // statusline's `pre_persist_assistant_messages + 1` watermark is the
    // snapshot value that will cover the pending exact total.
    let persisted = {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        (manager.message_counts().assistant, manager.entry_total())
    };
    assert_eq!(persisted.0, 1);
    assert_eq!(
        probe["entryCount"].as_u64().expect("entryCount") + 1,
        persisted.1,
        "exactly one entry (the assistant message) landed after the handler"
    );
}

async fn run_prompt(fixture: &Fixture) {
    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    // Extension dispatch is awaited inside agent-event handling; give the
    // recording mutex a beat to settle for the tail events.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
}

/// A1: all 8 payloads anchor 1:1 against the §1.3 table
/// (upstream agent-session.ts:727-808 shapes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_event_payloads_match_upstream_shapes() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &AGENT_EVENTS)])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let mut fixture_holder = fixture(vec![tool_call_step(), text_step("all done")], host).await;
    // Rebind the fixture's records slot: the fixture's own field is unused
    // for this scenario; the extension's records are authoritative.
    let _ = std::mem::take(&mut fixture_holder.records);
    run_prompt(&fixture_holder).await;

    // agent_end: {type, messages}; the last message is the final assistant.
    let agent_ends = records_of(&records, "agent_end");
    assert_eq!(agent_ends.len(), 1, "one agent_end per prompt");
    let agent_end = &agent_ends[0];
    assert_eq!(agent_end["type"], "agent_end");
    let messages = agent_end["messages"].as_array().expect("messages array");
    let last = messages.last().expect("at least one message");
    assert_eq!(last["role"], "assistant");

    // turn_start: {type, turnIndex, timestamp(unix ms)} — HR-B sequence
    // 0, 1 (tool turn, then final turn).
    let turn_starts = records_of(&records, "turn_start");
    assert_eq!(turn_starts.len(), 2, "two turns");
    let now_ms = rpi_ai::models::now_millis();
    for (index, payload) in turn_starts.iter().enumerate() {
        assert_eq!(payload["type"], "turn_start");
        assert_eq!(payload["turnIndex"], index as u64);
        let timestamp = payload["timestamp"].as_i64().expect("timestamp");
        assert!(
            (now_ms - timestamp).abs() < 60_000,
            "unix-ms timestamp near now: {timestamp}"
        );
    }

    // turn_end: {type, turnIndex, message, toolResults} — turn 0 carries
    // the tool result, turn 1 has none.
    let turn_ends = records_of(&records, "turn_end");
    assert_eq!(turn_ends.len(), 2);
    assert_eq!(turn_ends[0]["type"], "turn_end");
    assert_eq!(turn_ends[0]["turnIndex"], 0);
    assert_eq!(turn_ends[0]["message"]["role"], "assistant");
    assert_eq!(
        turn_ends[0]["toolResults"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(turn_ends[1]["turnIndex"], 1);
    assert_eq!(
        turn_ends[1]["toolResults"].as_array().map(Vec::len),
        Some(0)
    );

    // message_start: {type, message} — assistant role for stream turns.
    let message_starts = records_of(&records, "message_start");
    assert!(message_starts.len() >= 3, "user + two assistant starts");
    assert_eq!(message_starts[0]["type"], "message_start");
    // #9548: the first start is the leading system declaration; user and
    // assistant follows.
    assert_eq!(message_starts[0]["message"]["role"], "system");
    assert_eq!(message_starts[1]["message"]["role"], "user");
    assert_eq!(message_starts[2]["message"]["role"], "assistant");

    // message_update: {type, message, assistantMessageEvent} — the faux
    // stream emits text deltas for the plain-text turn.
    let updates = records_of(&records, "message_update");
    assert!(!updates.is_empty(), "streaming deltas forwarded");
    for payload in &updates {
        assert_eq!(payload["type"], "message_update");
        assert_eq!(payload["message"]["role"], "assistant");
        assert!(
            payload["assistantMessageEvent"].is_object(),
            "assistantMessageEvent object"
        );
        assert_eq!(
            payload["message"], payload["assistantMessageEvent"]["partial"],
            "legacy cumulative fields must use one coherent snapshot"
        );
    }
    assert!(
        updates.iter().any(|payload| payload
            .pointer("/assistantMessageEvent/type")
            .and_then(Value::as_str)
            == Some("text_delta")),
        "text_delta events present: {updates:#?}"
    );
    let sample = updates
        .iter()
        .find(|payload| {
            payload
                .pointer("/assistantMessageEvent/type")
                .and_then(Value::as_str)
                == Some("text_delta")
        })
        .expect("a text_delta update");
    assert!(
        sample["assistantMessageEvent"]["delta"].is_string(),
        "delta string present"
    );

    // tool_execution_start: {type, toolCallId, toolName, args}.
    let tool_starts = records_of(&records, "tool_execution_start");
    assert_eq!(tool_starts.len(), 1);
    assert_eq!(tool_starts[0]["type"], "tool_execution_start");
    assert_eq!(tool_starts[0]["toolName"], "updating");
    assert!(
        !tool_starts[0]["toolCallId"]
            .as_str()
            .is_some_and(str::is_empty)
    );
    assert_eq!(tool_starts[0]["args"], json!({"n": 1}));

    // tool_execution_update: {type, toolCallId, toolName, args, partialResult}.
    let tool_updates = records_of(&records, "tool_execution_update");
    assert_eq!(tool_updates.len(), 1, "one partial from UpdatingTool");
    assert_eq!(tool_updates[0]["type"], "tool_execution_update");
    assert_eq!(tool_updates[0]["toolName"], "updating");
    assert_eq!(
        tool_updates[0]["partialResult"]["content"][0]["text"], "partial",
        "partialResult carries the AgentToolResult JSON"
    );

    // tool_execution_end: {type, toolCallId, toolName, result, isError,
    // durationMs} — the tool ran, so the V17-06 duration is present
    // (types.ts:1085-1094 @ b4afdddf, #10549).
    let tool_ends = records_of(&records, "tool_execution_end");
    assert_eq!(tool_ends.len(), 1);
    assert_eq!(tool_ends[0]["type"], "tool_execution_end");
    assert_eq!(tool_ends[0]["toolName"], "updating");
    assert_eq!(tool_ends[0]["isError"], false);
    assert!(tool_ends[0]["result"].is_object(), "result object");
    assert!(
        tool_ends[0]["durationMs"].is_u64(),
        "executed tool carries durationMs: {}",
        tool_ends[0]
    );
    // The tool-result message records the same monotonic duration
    // (R2.7.2 — one clock for event and message).
    let result_messages: Vec<_> = fixture_holder
        .session
        .agent()
        .state()
        .messages
        .iter()
        .filter_map(|message| match message {
            rpi_agent::messages::AgentMessage::ToolResult(result) => Some(result.duration_ms),
            _ => None,
        })
        .collect();
    assert_eq!(result_messages.len(), 1, "one tool-result message");
    assert_eq!(
        result_messages[0],
        tool_ends[0]["durationMs"].as_u64(),
        "event payload and tool-result message share the recorded duration"
    );
}

/// V17-06 FR-B R3 (types.ts:1092-1094 @ b4afdddf): `durationMs` is absent
/// (not zero) when the tool did not run — here an unknown tool name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tool_execution_end_omits_duration_when_the_tool_did_not_run() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["tool_execution_end"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let fixture = fixture(
        vec![
            faux_assistant_message(
                faux_tool_call("missing_tool", serde_json::Map::new(), None),
                FauxAssistantOptions {
                    stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
                    ..Default::default()
                },
            )
            .into(),
            text_step("after"),
        ],
        host,
    )
    .await;
    run_prompt(&fixture).await;

    let tool_ends = records_of(&records, "tool_execution_end");
    assert_eq!(tool_ends.len(), 1);
    assert_eq!(tool_ends[0]["toolName"], "missing_tool");
    assert_eq!(tool_ends[0]["isError"], true);
    assert!(
        tool_ends[0].get("durationMs").is_none(),
        "did-not-run payload omits the key: {}",
        tool_ends[0]
    );
}

/// V17-06 FR-C (types.ts:1005-1009 @ b4afdddf, #10607): the extension
/// `agent_settled` payload carries `aborted` for both a cancelled run and a
/// normal completion (the session/JSON faces assert the same value in
/// `agent_session_test.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_settled_payload_carries_aborted() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["agent_settled"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let normal_fixture = fixture(vec![text_step("done")], host).await;
    run_prompt(&normal_fixture).await;
    let settled = records_of(&records, "agent_settled");
    assert_eq!(
        settled.last().expect("agent_settled dispatched"),
        &json!({"type": "agent_settled", "aborted": false})
    );

    // An abort requested mid-run settles with `aborted: true`.
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["agent_settled"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let aborted_fixture = fixture(vec![text_step("done")], host).await;
    let session = aborted_fixture.session.clone();
    let _unsubscribe = aborted_fixture.session.subscribe(Arc::new(move |event| {
        if let rpi::core::agent_session::AgentSessionEvent::Agent(agent_event) = &event
            && matches!(
                agent_event.as_ref(),
                rpi_agent::types::AgentEvent::MessageEnd { .. }
            )
        {
            session.request_abort();
        }
    }));
    run_prompt(&aborted_fixture).await;
    let settled = records_of(&records, "agent_settled");
    assert_eq!(
        settled.last().expect("agent_settled dispatched"),
        &json!({"type": "agent_settled", "aborted": true})
    );
}

/// HR-B: `turnIndex` resets to 0 on every `agent_start` — a second prompt
/// restarts the sequence (agent-session.ts:727/748).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_index_resets_per_agent_start() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["turn_start", "turn_end"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture_holder = fixture(vec![text_step("first"), text_step("second")], host).await;
    run_prompt(&fixture_holder).await;
    run_prompt(&fixture_holder).await;

    let turn_starts = records_of(&records, "turn_start");
    assert_eq!(turn_starts.len(), 2);
    assert_eq!(turn_starts[0]["turnIndex"], 0);
    assert_eq!(turn_starts[1]["turnIndex"], 0, "reset per agent_start");
    let turn_ends = records_of(&records, "turn_end");
    assert_eq!(turn_ends[0]["turnIndex"], 0);
    assert_eq!(turn_ends[1]["turnIndex"], 0);
}

/// A2 / HR-C: with no extension subscribed to the agent events, the
/// forwarding short-circuits before payload construction — nothing is
/// dispatched and the run itself is unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsubscribed_agent_events_short_circuit() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/payload-cwd");
    // Subscribe ONLY to an event the agent loop never emits here.
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["model_select"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture_holder = fixture(vec![tool_call_step(), text_step("done")], host).await;
    run_prompt(&fixture_holder).await;

    let all = records.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        all.is_empty(),
        "no agent-event payload may reach a non-subscriber: {all:#?}"
    );
    // And the run itself completed normally.
    let last_text = fixture_holder
        .session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            rpi_agent::messages::AgentMessage::Assistant(assistant) => {
                let text = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        rpi_ai::types::AssistantContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<String>();
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .next_back()
        .expect("assistant text");
    assert_eq!(last_text, "done");
}

/// HR-E / ADR-0022: `ctx.sessionFile` is the authoritative session identity
/// — file-backed sessions answer `{path, id}`, in-memory sessions answer
/// `{path: null, id}`. Both flow through the session-bound
/// `ContextActions` used by the host-call dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ctx_session_file_round_trip() {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(200_000),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    });
    let model = provider.get_model(None).expect("faux model");
    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(
        rpi::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: rpi::core::model_runtime::ModelsPathInput::Path(
                agent_dir.join("models.json"),
            ),
            ..Default::default()
        },
    )
    .await;
    let ai_provider = Arc::new(FauxAiProvider::new(provider.clone()));
    model_runtime
        .register_native_provider(ai_provider.clone())
        .await
        .expect("register faux provider");
    let services = rpi::core::agent_session_services::create_agent_session_services(
        rpi::core::agent_session_services::CreateAgentSessionServicesOptions {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir),
            settings_manager: None,
            model_runtime: Some(model_runtime.clone()),
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        },
    )
    .await
    .expect("services");

    // File-backed session: create writes the header file eagerly.
    let session_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let file_session_manager = Arc::new(Mutex::new(
        rpi::core::session_manager::SessionManager::create(
            &cwd,
            Some(&session_dir),
            rpi::core::session_manager::NewSessionOptions::default(),
        )
        .expect("file-backed session"),
    ));
    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(tmp.path().join("agent")),
        model_runtime: Some(model_runtime.clone()),
        model: Some(model.clone()),
        services: Some(services),
        session_manager: Some(file_session_manager),
        ..Default::default()
    })
    .await
    .expect("create session");

    let actions = rpi::core::extension_context::SessionContextActions::new(&created.session);
    let info = actions
        .get_session_file()
        .expect("bound actions answer with the authoritative identity");
    let path = info.path.expect("file-backed session has a path");
    let recorded = created
        .session
        .session_file()
        .expect("session file recorded")
        .display()
        .to_string();
    assert_eq!(Path::new(&path), Path::new(&recorded));
    assert_eq!(info.id, created.session.session_id());
    assert!(path.ends_with(".jsonl"));

    // In-memory session: path is null, id still present.
    let memory_session_manager = Arc::new(Mutex::new(
        rpi::core::session_manager::SessionManager::in_memory(
            Some(&cwd),
            rpi::core::session_manager::NewSessionOptions::default(),
        )
        .expect("in-memory session"),
    ));
    let memory_created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(tmp.path().join("agent-2")),
        model_runtime: Some(model_runtime),
        model: Some(model),
        services: None,
        session_manager: Some(memory_session_manager),
        ..Default::default()
    })
    .await
    .expect("create in-memory session");
    let actions = rpi::core::extension_context::SessionContextActions::new(&memory_created.session);
    let info = actions
        .get_session_file()
        .expect("bound in-memory actions answer");
    assert_eq!(info.path, None);
    assert_eq!(info.id, memory_created.session.session_id());
    assert!(!info.id.is_empty());
}

// ---------------------------------------------------------------------------
// V14-01 FR-H: `session_compact_failed` payload shape (a6b1dbceb, #8241)
// ---------------------------------------------------------------------------

/// Small-window fixture with compaction settings, mirroring `fixture` but
/// parameterized (window + settings.json).
async fn fixture_with_settings(
    responses: Vec<FauxResponseStep>,
    host: NativeExtensionHost,
    context_window: u32,
    settings: &str,
) -> Fixture {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(agent_dir.join("settings.json"), settings).expect("write settings");

    let provider = FauxProvider::new(FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(context_window),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    });
    provider.set_responses(responses);
    let model = provider.get_model(None).expect("faux model");

    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(
        rpi::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: rpi::core::model_runtime::ModelsPathInput::Path(
                agent_dir.join("models.json"),
            ),
            ..Default::default()
        },
    )
    .await;
    let ai_provider = Arc::new(FauxAiProvider::new(provider.clone()));
    model_runtime
        .register_native_provider(ai_provider.clone())
        .await
        .expect("register faux provider");

    let services = rpi::core::agent_session_services::create_agent_session_services(
        rpi::core::agent_session_services::CreateAgentSessionServicesOptions {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir.clone()),
            settings_manager: None,
            model_runtime: Some(model_runtime.clone()),
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        },
    )
    .await
    .expect("services");

    let session_manager = Arc::new(Mutex::new(
        rpi::core::session_manager::SessionManager::in_memory(
            Some(&cwd),
            rpi::core::session_manager::NewSessionOptions::default(),
        )
        .expect("in-memory session"),
    ));

    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir),
        model_runtime: Some(model_runtime),
        model: Some(model),
        tools: Some(vec!["updating".to_owned()]),
        custom_tools: vec![Arc::new(UpdatingTool)],
        services: Some(services),
        session_manager: Some(session_manager),
        extension_host: Some(Arc::new(host)),
        ..Default::default()
    })
    .await
    .expect("create session");

    Fixture {
        session: created.session,
        records: Arc::new(Mutex::new(Vec::new())),
        provider: ai_provider,
        _tmp: tmp,
    }
}

/// A threshold compaction between turns whose summarization fails emits
/// `session_compact_failed` with the upstream payload shape — camelCase
/// fields, `errorMessage` present on failure (extensions/types.ts:617-627).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_compact_failed_payload_shape_on_threshold_failure() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/compact-failed-cwd");
    let idle_records: Records = Arc::new(Mutex::new(Vec::new()));
    let errors = host
        .load_inline(&[
            recording_ext(records.clone(), &["session_compact_failed"]),
            idle_recording_ext(idle_records.clone(), "session_compact_failed"),
        ])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    // A large text block plus the tool call so the post-tool-result
    // estimate crosses the (small) threshold.
    let big = format!("EVIDENCE {}", "evidence block. ".repeat(600));
    let tool_big = faux_assistant_message(
        vec![
            faux_text(big),
            faux_tool_call(
                "updating",
                json!({"n": 1}).as_object().cloned().unwrap(),
                None,
            ),
        ],
        FauxAssistantOptions {
            stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into();
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 7000, "keepRecentTokens": 16 }
    }"#;
    let fixture = fixture_with_settings(
        vec![
            tool_big,
            faux_assistant_message(
                "",
                FauxAssistantOptions {
                    stop_reason: Some(rpi_ai::types::StopReason::Error),
                    error_message: Some("summarizer exploded".to_owned()),
                    ..Default::default()
                },
            )
            .into(),
            text_step("final answer"),
        ],
        host,
        8192,
        settings,
    )
    .await;

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let failures = records_of(&records, "session_compact_failed");
    assert!(
        !failures.is_empty(),
        "at least one session_compact_failed: {failures:?}"
    );
    // Every failure carries the full upstream shape (split-turn retries
    // each emit their own event).
    for payload in &failures {
        assert_eq!(payload["type"], "session_compact_failed");
        assert_eq!(payload["reason"], "threshold");
        assert_eq!(payload["aborted"], false);
        assert_eq!(payload["willRetry"], false);
        assert_eq!(payload["fromExtension"], false);
        assert!(payload["errorMessage"].is_string());
    }
    let error_message = failures[0]["errorMessage"].as_str().expect("errorMessage");
    assert!(
        error_message.starts_with("Auto-compaction failed: ")
            && error_message.contains("summarizer exploded"),
        "errorMessage: {error_message}"
    );
    // V19-03 S45 failure path: the handler also observes the post-lock idle
    // state, so the deferred wake can flush at compaction end.
    let idle_records = idle_records.lock().unwrap_or_else(|e| e.into_inner());
    let failed_idle = idle_records
        .iter()
        .find(|(event, _)| event == "session_compact_failed")
        .expect("idle recorder saw session_compact_failed");
    assert_eq!(failed_idle.1["idle"], json!(true), "{:?}", failed_idle.1);
}

/// Without a registered handler the failure path is silent (upstream
/// `hasHandlers` short circuit) — the payload never dispatches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_compact_failed_emits_only_with_handlers() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    // Register a handler for a DIFFERENT event: session_compact_failed has
    // no handlers on this host.
    let host = NativeExtensionHost::new("/compact-failed-silent");
    let errors = host
        .load_inline(&[recording_ext(records.clone(), &["turn_start"])])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let big = format!("EVIDENCE {}", "evidence block. ".repeat(600));
    let tool_big = faux_assistant_message(
        vec![
            faux_text(big),
            faux_tool_call(
                "updating",
                json!({"n": 1}).as_object().cloned().unwrap(),
                None,
            ),
        ],
        FauxAssistantOptions {
            stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
            ..Default::default()
        },
    )
    .into();
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 7000, "keepRecentTokens": 16 }
    }"#;
    let fixture = fixture_with_settings(
        vec![
            tool_big,
            faux_assistant_message(
                "",
                FauxAssistantOptions {
                    stop_reason: Some(rpi_ai::types::StopReason::Error),
                    error_message: Some("summarizer exploded".to_owned()),
                    ..Default::default()
                },
            )
            .into(),
            text_step("final answer"),
        ],
        host,
        8192,
        settings,
    )
    .await;

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    assert!(
        records_of(&records, "session_compact_failed").is_empty(),
        "no dispatch without handlers"
    );
}

// ---------------------------------------------------------------------------
// V16-03 FR-B/FR-C: context pipeline and system messages
// (9789-context-handler-system-messages.test.ts intents @ b4afdddf)
// ---------------------------------------------------------------------------

/// #9789/#9822: a `context` handler that slices the conversation must not
/// drop the prompt/tool checkpoint — the restored system message leads the
/// request and the tool declarations survive
/// (runner.ts:1187-1317 @ b4afdddf).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_handler_slice_keeps_prompt_and_tools() {
    let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_factory = seen.clone();
    let factory: ExtensionFactory = Arc::new(move |api| {
        let seen = seen_for_factory.clone();
        api.on(
            "context",
            Arc::new(move |payload: Value, _ctx| {
                let seen = seen.clone();
                Box::pin(async move {
                    let messages = payload["messages"].as_array().cloned().unwrap_or_default();
                    for message in &messages {
                        assert_ne!(message["role"], "system", "handlers see no system messages");
                    }
                    seen.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(messages.clone());
                    // Slice from the compaction summary / last visible
                    // message, exactly like the reported regression.
                    let last = messages.last().cloned().unwrap_or(Value::Null);
                    Ok(json!({"messages": [last]}))
                })
            }),
        )
        .expect("register context handler");
        Box::pin(async { Ok(()) })
    });
    let host = NativeExtensionHost::new("/context-cwd");
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture(vec![text_step("done")], host).await;
    run_prompt(&fixture).await;

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(!seen.is_empty(), "context handler ran");
    assert!(
        !seen
            .last()
            .expect("last observation")
            .iter()
            .any(|message| message["role"] == "system")
    );

    let contexts = fixture
        .provider
        .contexts_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let context = contexts.last().expect("provider request");
    assert_eq!(context.messages[0].role(), rpi_ai::types::Role::System);
    let tools = rpi_ai::utils::transcript::get_current_tools(&context.messages);
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["updating"],
        "active tool declarations survive the slice"
    );
}

/// `context_with_system` runs after `context` on the restored transcript and
/// its output is sent verbatim — stripping a tool from `toolsAdded` removes
/// it from the provider request (runner.ts:1320-1354 @ b4afdddf).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_with_system_output_is_sent_verbatim() {
    let seen: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_factory = seen.clone();
    let factory: ExtensionFactory = Arc::new(move |api| {
        let seen = seen_for_factory.clone();
        api.on(
            "context_with_system",
            Arc::new(move |payload: Value, _ctx| {
                let seen = seen.clone();
                Box::pin(async move {
                    let mut messages = payload["messages"].as_array().cloned().unwrap_or_default();
                    seen.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(messages.clone());
                    if let Some(first) = messages.first_mut()
                        && let Some(tools) =
                            first.get_mut("toolsAdded").and_then(Value::as_array_mut)
                    {
                        tools.retain(|tool| tool["name"] != "updating");
                    }
                    Ok(json!({"messages": messages}))
                })
            }),
        )
        .expect("register context_with_system handler");
        Box::pin(async { Ok(()) })
    });
    let host = NativeExtensionHost::new("/context-system-cwd");
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture(vec![text_step("done")], host).await;
    run_prompt(&fixture).await;

    let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let input = seen.last().expect("context_with_system ran");
    assert_eq!(
        input[0]["role"], "system",
        "full transcript including system"
    );

    let contexts = fixture
        .provider
        .contexts_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let context = contexts.last().expect("provider request");
    let tools = rpi_ai::utils::transcript::get_current_tools(&context.messages);
    assert!(
        tools.is_empty(),
        "verbatim output drops the stripped tool: {tools:?}"
    );
    // The session's executable loadout is untouched.
    assert!(
        fixture
            .session
            .get_active_tool_names()
            .iter()
            .any(|name| name == "updating")
    );
}

// ---------------------------------------------------------------------------
// V16-03 FR-D: boundary cluster (turn_end / agent_before_settle drafts)
// ---------------------------------------------------------------------------

/// FR-D R3/R4: a `turn_end` handler returning `{entries, continue: true}`
/// persists the structural entry and forces one next provider request
/// (agent-session.ts:840-856, runner.ts:1020-1078 @ b4afdddf).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turn_end_boundary_persists_entries_and_continues() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_factory = calls.clone();
    let factory: ExtensionFactory = Arc::new(move |api| {
        let calls = calls_for_factory.clone();
        api.on(
            "turn_end",
            Arc::new(move |_payload: Value, _ctx| {
                let calls = calls.clone();
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(json!({
                            "entries": [
                                {
                                    "type": "custom",
                                    "customType": "boundary-note",
                                    "data": {"source": "turn-end"}
                                },
                                {
                                    "type": "custom_message",
                                    "customType": "boundary-context",
                                    "content": "runnable context",
                                    "display": false
                                }
                            ],
                            "continue": true
                        }))
                    } else {
                        Ok(Value::Null)
                    }
                })
            }),
        )
        .expect("register turn_end handler");
        Box::pin(async { Ok(()) })
    });
    let host = NativeExtensionHost::new("/boundary-cwd");
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture(vec![text_step("one"), text_step("two")], host).await;
    run_prompt(&fixture).await;

    let calls = fixture.provider.faux().call_count();
    assert_eq!(
        calls, 2,
        "boundary continue forced one context-only request"
    );

    let branch = fixture
        .session
        .session_manager()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_branch(None);
    let note = branch.iter().find(|entry| {
        entry.raw_value().get("customType").and_then(Value::as_str) == Some("boundary-note")
    });
    let note = note.expect("boundary custom entry persisted");
    assert_eq!(note.raw_value()["data"]["source"], "turn-end");
}

/// FR-D R4: an `agent_before_settle` handler appends a draft and the entry
/// lands in the session before settlement
/// (agent-session.ts:1846-1869 @ b4afdddf).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_before_settle_boundary_persists_entries() {
    let factory: ExtensionFactory = Arc::new(|api| {
        api.on(
            "agent_before_settle",
            Arc::new(move |payload: Value, _ctx| {
                Box::pin(async move {
                    // Boundary state rides the payload.
                    assert!(payload.get("entries").is_some());
                    assert!(payload.get("context").is_some());
                    assert_eq!(payload["outcome"], "completed");
                    Ok(json!({
                        "entries": [{
                            "type": "custom_message",
                            "customType": "settle-note",
                            "content": "settled",
                            "display": false
                        }]
                    }))
                })
            }),
        )
        .expect("register agent_before_settle handler");
        Box::pin(async { Ok(()) })
    });
    let host = NativeExtensionHost::new("/before-settle-cwd");
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture(vec![text_step("done")], host).await;
    run_prompt(&fixture).await;

    let branch = fixture
        .session
        .session_manager()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_branch(None);
    let note = branch.iter().find(|entry| {
        entry.raw_value().get("customType").and_then(Value::as_str) == Some("settle-note")
    });
    assert!(note.is_some(), "agent_before_settle draft persisted");
}

/// rpi#78 A1: the additive `message_update_delta` event reaches an inline
/// extension with the delta-only shape `{type, usage, assistantMessageEvent}` —
/// no cumulative `message`, and a payload whose size tracks the DELTA rather
/// than the accumulated response. A consumer can rebuild the text from the
/// deltas alone, which is exactly what the statusline needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn message_update_delta_forwards_a_delta_only_payload() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/test-cwd");
    let errors = host
        .load_inline(&[
            recording_ext(Arc::clone(&records), &["message_start"]),
            recording_ext(
                Arc::clone(&records),
                &["message_update_delta", "message_end"],
            ),
        ])
        .await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");

    // A long response: the deltas are small, the accumulated text is not.
    let text = "y".repeat(20_000);
    let fixture = fixture(vec![text_step(&text)], host).await;
    fixture
        .session
        .prompt("respond", Default::default())
        .await
        .expect("prompt");

    let updates = records_of(&records, "message_update_delta");
    assert!(!updates.is_empty(), "expected delta events");
    let mut assembled = String::new();
    for payload in &updates {
        assert_eq!(
            payload.get("type").and_then(Value::as_str),
            Some("message_update_delta")
        );
        assert!(
            payload.get("message").is_none(),
            "the delta payload must not carry the cumulative message: {payload}"
        );
        assert!(
            payload.get("usage").is_some(),
            "the delta payload carries the cumulative usage: {payload}"
        );
        assert!(
            payload["assistantMessageEvent"].get("partial").is_none(),
            "the delta payload must not carry the partial snapshot"
        );
        // O(delta): the payload is the delta plus a fixed-size envelope
        // (`type` + cumulative `usage`), never the accumulated message.
        // `*_delta` events carry `delta`, `*_end` events carry `content`; both
        // are the event's own payload, never the accumulated message.
        let delta_len = payload
            .pointer("/assistantMessageEvent/delta")
            .or_else(|| payload.pointer("/assistantMessageEvent/content"))
            .and_then(Value::as_str)
            .map_or(0, str::len);
        let payload_len = serde_json::to_vec(payload).expect("serialize").len();
        assert!(
            payload_len < delta_len + 1_024,
            "payload {payload_len} bytes must be the delta ({delta_len}) plus a small envelope"
        );
        if let Some(delta) = payload
            .pointer("/assistantMessageEvent/delta")
            .and_then(Value::as_str)
            && payload
                .pointer("/assistantMessageEvent/type")
                .and_then(Value::as_str)
                == Some("text_delta")
        {
            assembled.push_str(delta);
        }
    }
    assert_eq!(assembled, text, "the deltas rebuild the response");

    // The cumulative event is NOT delivered — nobody subscribed to it, which is
    // what lets the host skip the O(message) materialization.
    assert!(records_of(&records, "message_update").is_empty());
    assert!(
        fixture
            .session
            .has_extension_handlers("message_update_delta")
    );
    assert!(!fixture.session.has_extension_handlers("message_update"));
    // `message_end` still carries the authoritative final message.
    let ends = records_of(&records, "message_end");
    assert!(!ends.is_empty(), "expected message_end");
}

/// V19-03 S45 regression: `AgentSession::compact` emits `session_compact`
/// after dropping the compaction lock, so the handler observes idle and the
/// plugin's deferred wake can flush without polling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_compact_handler_observes_idle_after_lock_release() {
    let records: Records = Arc::new(Mutex::new(Vec::new()));
    let host = NativeExtensionHost::new("/compact-idle");
    let errors = host
        .load_inline(&[idle_recording_ext(records.clone(), "session_compact")])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture_with_settings(
        vec![faux_assistant_message("SUMMARY", FauxAssistantOptions::default()).into()],
        host,
        8192,
        r#"{"compaction":{"reserveTokens":1,"keepRecentTokens":1}}"#,
    )
    .await;
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        for (text, role) in [
            (format!("q1 {}", "x".repeat(2000)), "user"),
            (format!("a1 {}", "y".repeat(2000)), "assistant"),
            (format!("q2 {}", "x".repeat(2000)), "user"),
        ] {
            let message = if role == "user" {
                serde_json::from_value(json!({
                    "role": "user",
                    "content": text,
                    "timestamp": 1,
                }))
                .expect("user message")
            } else {
                rpi_agent::messages::AgentMessage::Assistant(faux_assistant_message(
                    text,
                    FauxAssistantOptions::default(),
                ))
            };
            manager.append_message(message).expect("append message");
        }
    }
    fixture.session.compact(None).await.expect("compact");
    let records = records.lock().unwrap_or_else(|e| e.into_inner());
    let compact = records
        .iter()
        .find(|(event, _)| event == "session_compact")
        .expect("session_compact recorded");
    assert_eq!(compact.1["idle"], json!(true), "{:?}", compact.1);
}

/// V19-03 S45 cancellation: `session_before_compact` returning
/// `{cancel:true}` is an aborted compaction, but upstream still emits
/// `session_compact_failed` from the catch block (`aborted:true`, no
/// `errorMessage`). The deferred event must observe the post-lock idle state.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_compact_failed_observes_idle_on_cancellation() {
    let failed: Records = Arc::new(Mutex::new(Vec::new()));
    let cancel: ExtensionFactory = Arc::new(|api| {
        api.on(
            "session_before_compact",
            Arc::new(move |_payload, _ctx| Box::pin(async { Ok(json!({"cancel": true})) })),
        )
        .expect("register cancel handler");
        Box::pin(async { Ok(()) })
    });
    let host = NativeExtensionHost::new("/compact-cancel-idle");
    let errors = host
        .load_inline(&[
            InlineExtension::Anonymous(cancel),
            idle_recording_ext(failed.clone(), "session_compact_failed"),
        ])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = fixture_with_settings(
        Vec::new(),
        host,
        8192,
        r#"{"compaction":{"reserveTokens":1,"keepRecentTokens":1}}"#,
    )
    .await;
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        for (text, role) in [
            (format!("q1 {}", "x".repeat(2000)), "user"),
            (format!("a1 {}", "y".repeat(2000)), "assistant"),
            (format!("q2 {}", "x".repeat(2000)), "user"),
        ] {
            let message = if role == "user" {
                serde_json::from_value(json!({
                    "role": "user",
                    "content": text,
                    "timestamp": 1,
                }))
                .expect("user message")
            } else {
                rpi_agent::messages::AgentMessage::Assistant(faux_assistant_message(
                    text,
                    FauxAssistantOptions::default(),
                ))
            };
            manager.append_message(message).expect("append message");
        }
    }
    let error = fixture.session.compact(None).await.expect_err("cancelled");
    assert!(
        error.to_string().contains("Compaction cancelled"),
        "{error}"
    );
    let records = failed.lock().unwrap_or_else(|e| e.into_inner());
    let failed_event = records
        .iter()
        .find(|(event, _)| event == "session_compact_failed")
        .expect("session_compact_failed recorded");
    assert_eq!(failed_event.1["idle"], json!(true), "{:?}", failed_event.1);
    assert_eq!(failed_event.1["payload"]["reason"], json!("manual"));
    assert_eq!(failed_event.1["payload"]["aborted"], json!(true));
    assert_eq!(failed_event.1["payload"]["willRetry"], json!(false));
    assert_eq!(failed_event.1["payload"]["fromExtension"], json!(false));
    assert!(
        failed_event.1["payload"].get("errorMessage").is_none(),
        "cancellation omits errorMessage: {:?}",
        failed_event.1
    );
}
