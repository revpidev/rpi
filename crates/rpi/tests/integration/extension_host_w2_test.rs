//! T15 W2 event-gap wiring tests: every case drives the REAL host through
//! the full chain "native inline factory registers handlers →
//! NativeExtensionHost → ExtensionHostAdapter → ExtensionRunner seam"; no
//! traits are mocked.
//!
//! Upstream anchors: `agent-session.ts` (_installAgentToolHooks :459-517,
//! compact :1783-1925, extendResourcesFromExtensions :2254-2277,
//! before_agent_start :1224-1253), `interactive-mode.ts:5931-5940`
//! (user_bash), `resource-loader.ts:327-335,520-571` (two-phase load),
//! `project-trust.ts:54-70` (project_trust resolution).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rpi::core::extension_host_adapter::ExtensionHostAdapter;
use rpi::core::extensions::{
    ExtensionRunner, UserBashDecision, extension_on_response_callback, new_extension_runner_ref,
    read_runner,
};
use rpi_agent::messages::AgentMessage;
use rpi_agent::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_ext_host::types as ext;
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxModelDefinition, FauxProvider, FauxProviderOptions,
    FauxResponseStep, faux_assistant_message, faux_tool_call,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Shared fixture helpers
// ---------------------------------------------------------------------------

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpi-ext-w2-test-{}-{id}", std::process::id()));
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

/// An inline native extension whose factory runs `register` against the API.
fn inline_ext(
    register: impl Fn(&rpi_ext_host::api::ExtensionApi) + Send + Sync + 'static,
) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        register(&api);
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Anonymous(factory)
}

/// JSON event handler shorthand.
fn on_json(
    api: &rpi_ext_host::api::ExtensionApi,
    event: &str,
    f: impl Fn(Value) -> Result<Value, String> + Send + Sync + 'static,
) {
    api.on(
        event,
        Arc::new(move |payload, _ctx| {
            let result = f(payload);
            Box::pin(async move { result })
        }),
    )
    .expect("register handler");
}

async fn host_with(extensions: Vec<InlineExtension>) -> NativeExtensionHost {
    let host = NativeExtensionHost::new("/w2-cwd");
    let errors = host.load_inline(&extensions).await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");
    host
}

async fn runner_with(extensions: Vec<InlineExtension>) -> Arc<dyn ExtensionRunner> {
    let host = host_with(extensions).await;
    Arc::new(ExtensionHostAdapter::new(Arc::new(host)))
}

// ---------------------------------------------------------------------------
// Recording tool + full session fixture (pattern: agent_session_test.rs)
// ---------------------------------------------------------------------------

struct RecorderTool {
    parameters: Value,
    calls: Arc<Mutex<Vec<Value>>>,
}

#[async_trait::async_trait]
impl AgentTool for RecorderTool {
    fn name(&self) -> &str {
        "recorder"
    }
    fn label(&self) -> &str {
        "recorder"
    }
    fn description(&self) -> &str {
        "records call arguments"
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: tokio_util::sync::CancellationToken,
        _on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, rpi_agent::AgentError> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(params.clone());
        Ok(AgentToolResult {
            content: vec![rpi_ai::types::ToolResultContent::Text(
                rpi_ai::types::TextContent {
                    text: format!("executed with {params}"),
                    text_signature: None,
                },
            )],
            ..Default::default()
        })
    }
}

fn recorder_call_step(args: Value) -> FauxResponseStep {
    faux_assistant_message(
        faux_tool_call(
            "recorder",
            args.as_object().cloned().unwrap_or_default(),
            None,
        ),
        FauxAssistantOptions::default(),
    )
    .into()
}

fn text_step(text: &str) -> FauxResponseStep {
    faux_assistant_message(text, FauxAssistantOptions::default()).into()
}

struct SessionFixture {
    session: rpi::core::agent_session::AgentSession,
    services: rpi::core::agent_session_services::AgentSessionServices,
    _tmp: TempDir,
}

/// Full pipeline: `create_agent_session` with the real extension host
/// (the real path where sdk.rs hooks in) + faux provider scripted responses.
async fn session_fixture(
    responses: Vec<FauxResponseStep>,
    host: Arc<NativeExtensionHost>,
    custom_tools: Vec<Arc<dyn AgentTool>>,
) -> SessionFixture {
    // Default shape: the custom tools are the strict allowlist AND the
    // active set.
    let active_tools: Vec<String> = custom_tools
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    session_fixture_with_tools(responses, host, custom_tools, Some(active_tools)).await
}

/// `session_fixture` with an explicit tool config: `tools: None` leaves the
/// allowlist open (every built-in registers) with the default active set
/// (read/bash/edit/write) — registered-but-inactive built-ins (grep, …)
/// stay available for handler injection.
async fn session_fixture_with_tools(
    responses: Vec<FauxResponseStep>,
    host: Arc<NativeExtensionHost>,
    custom_tools: Vec<Arc<dyn AgentTool>>,
    tools: Option<Vec<String>>,
) -> SessionFixture {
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
    model_runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider.clone())))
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
        tools,
        custom_tools,
        services: Some(services.clone()),
        session_manager: Some(session_manager),
        extension_host: Some(host),
        ..Default::default()
    })
    .await
    .expect("create session");

    SessionFixture {
        session: created.session,
        services,
        _tmp: tmp,
    }
}

/// JSON view of the first toolResult in the session messages.
fn tool_result_json(session: &rpi::core::agent_session::AgentSession) -> Value {
    session
        .messages()
        .into_iter()
        .map(|message| serde_json::to_value(&message).expect("message json"))
        .find(|value| value.get("role").and_then(Value::as_str) == Some("toolResult"))
        .expect("toolResult message")
}

// ---------------------------------------------------------------------------
// tool_call（agent-session.ts:466-485 + runner.ts:919-940）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_tool_call_block_short_circuits_execution() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_TOOL_CALL, |_| {
            Ok(json!({"block": true, "reason": "policy denies recorder"}))
        });
    })])
    .await;
    let ext_errors = Arc::new(Mutex::new(Vec::new()));
    let sink = ext_errors.clone();
    let _unsub = host.on_error(Arc::new(move |e| {
        sink.lock().unwrap_or_else(|e2| e2.into_inner()).push(e);
    }));

    let fixture = session_fixture(
        vec![recorder_call_step(json!({"a": 1})), text_step("done")],
        Arc::new(host),
        vec![Arc::new(RecorderTool {
            parameters: json!({"type": "object"}),
            calls: calls.clone(),
        })],
    )
    .await;

    fixture
        .session
        .prompt("run it", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // block: the tool does not execute; the error tool result carries a reason.
    assert!(calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    let result = tool_result_json(&fixture.session);
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("policy denies recorder"), "content: {text}");
    // No handler error → no extension error.
    assert!(
        ext_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_tool_call_args_mutation_applies_without_revalidation() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let host = host_with(vec![inline_ext(|api| {
        // Upstream mutates event.input in place; rpi threads it through the result's
        // "input" field (see the runner.rs emit_tool_call divergence note).
        on_json(api, ext::EVENT_TOOL_CALL, |event| {
            let mut input = event["input"].clone();
            input["patched"] = json!(true);
            Ok(json!({"input": input}))
        });
    })])
    .await;

    let fixture = session_fixture(
        vec![recorder_call_step(json!({"a": 1})), text_step("done")],
        Arc::new(host),
        vec![Arc::new(RecorderTool {
            parameters: json!({"type": "object"}),
            calls: calls.clone(),
        })],
    )
    .await;

    fixture
        .session
        .prompt("run it", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let calls = calls.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0], json!({"a": 1, "patched": true}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_tool_call_handler_error_fail_safe_blocks() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_TOOL_CALL, |_| {
            Err("handler exploded".to_owned())
        });
    })])
    .await;
    let ext_errors = Arc::new(Mutex::new(Vec::new()));
    let sink = ext_errors.clone();
    let _unsub = host.on_error(Arc::new(move |e| {
        sink.lock().unwrap_or_else(|e2| e2.into_inner()).push(e);
    }));

    let fixture = session_fixture(
        vec![recorder_call_step(json!({"a": 1})), text_step("done")],
        Arc::new(host),
        vec![Arc::new(RecorderTool {
            parameters: json!({"type": "object"}),
            calls: calls.clone(),
        })],
    )
    .await;

    fixture
        .session
        .prompt("run it", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // fail-safe: the tool is blocked; the reason prefix aligns with upstream
    // "Extension failed, blocking execution"（agent-session.ts:482）。
    assert!(calls.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    let result = tool_result_json(&fixture.session);
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("Extension failed, blocking execution: handler exploded"),
        "content: {text}"
    );
    // The error also enters the extension error bus.
    let errors = ext_errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, "tool_call");
    assert_eq!(errors[0].error, "handler exploded");
}

// ---------------------------------------------------------------------------
// tool_result（agent-session.ts:487-517 + runner.ts:864-917）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_tool_result_partial_patches_chain_across_extensions() {
    let observed = Arc::new(Mutex::new(String::new()));
    let seen = observed.clone();
    let host = host_with(vec![
        inline_ext(|api| {
            on_json(api, ext::EVENT_TOOL_RESULT, |_| {
                Ok(json!({"content": [{"type": "text", "text": "patched-by-a"}]}))
            });
        }),
        inline_ext(move |api| {
            let seen = seen.clone();
            on_json(api, ext::EVENT_TOOL_RESULT, move |event| {
                // Chained: sees ext-a's patch (runner.ts:878-893).
                *seen.lock().unwrap_or_else(|e| e.into_inner()) = event["content"][0]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                Ok(json!({"isError": true}))
            });
        }),
    ])
    .await;

    let fixture = session_fixture(
        vec![recorder_call_step(json!({"a": 1})), text_step("done")],
        Arc::new(host),
        vec![Arc::new(RecorderTool {
            parameters: json!({"type": "object"}),
            calls: Arc::new(Mutex::new(Vec::new())),
        })],
    )
    .await;

    fixture
        .session
        .prompt("run it", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    assert_eq!(
        observed.lock().unwrap_or_else(|e| e.into_inner()).as_str(),
        "patched-by-a"
    );
    let result = tool_result_json(&fixture.session);
    assert_eq!(result["content"][0]["text"], "patched-by-a");
    assert_eq!(result["isError"], true);
}

// ---------------------------------------------------------------------------
// session_before_compact / session_compact
// (agent-session.ts:1783-1925 manual; compaction_runner_test.rs fixture pattern)
// ---------------------------------------------------------------------------

struct CompactionFixture {
    agent: Arc<rpi_agent::Agent>,
    runner: rpi::core::compaction_runner::CompactionRunner,
    events: Arc<Mutex<Vec<rpi::core::compaction_runner::CompactionEvent>>>,
}

fn compaction_fixture(
    responses: Vec<FauxResponseStep>,
    runner_ref: Option<rpi::core::extensions::ExtensionRunnerRef>,
) -> CompactionFixture {
    let provider = FauxProvider::new(FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(8192),
            max_tokens: Some(65536),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    });
    provider.set_responses(responses);
    let model = provider.get_model(None).expect("faux-1");

    let mut options = rpi_agent::AgentOptions::new(provider.stream_fn());
    options.initial_state = rpi_agent::InitialAgentState {
        model: Some(model.clone()),
        thinking_level: Some(rpi_agent::types::ThinkingLevel::Off),
        ..Default::default()
    };
    let agent = Arc::new(rpi_agent::Agent::new(options));

    let session = rpi::core::session_manager::SessionManager::in_memory(
        None,
        rpi::core::session_manager::NewSessionOptions::default(),
    )
    .expect("session");
    let events: Arc<Mutex<Vec<rpi::core::compaction_runner::CompactionEvent>>> =
        Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut runner = rpi::core::compaction_runner::CompactionRunner::new(
        agent.clone(),
        Arc::new(Mutex::new(session)),
        Some(model),
        rpi_agent::compaction::CompactionSettings {
            enabled: true,
            reserve_tokens: 4096,
            keep_recent_tokens: 10,
        },
        None,
        provider.stream_fn(),
        rpi_agent::types::ThinkingLevel::Off,
        Arc::new(move |event| sink.lock().expect("events").push(event)),
    );
    if let Some(runner_ref) = runner_ref {
        runner.set_extension_runner(runner_ref);
    }
    CompactionFixture {
        agent,
        runner,
        events,
    }
}

impl CompactionFixture {
    fn seed_turn(&mut self, user_text: &str, assistant_text: &str, total_tokens: u64) {
        let user: AgentMessage = serde_json::from_value(json!({
            "role": "user", "content": user_text, "timestamp": 1,
        }))
        .expect("user");
        let mut assistant = faux_assistant_message(assistant_text, FauxAssistantOptions::default());
        assistant.usage = serde_json::from_value(json!({
            "input": total_tokens, "output": 0, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": total_tokens,
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
        }))
        .expect("usage");
        let mut messages = Vec::new();
        self.runner
            .session_mut()
            .append_message(user.clone())
            .expect("append user");
        self.runner
            .session_mut()
            .append_message(AgentMessage::Assistant(assistant.clone()))
            .expect("append assistant");
        messages.push(user);
        messages.push(AgentMessage::Assistant(assistant));
        self.agent.set_messages(messages);
    }

    fn seed_three_turns(&mut self) {
        self.seed_turn(
            &format!("q1 {}", "x".repeat(80)),
            &format!("a1 {}", "y".repeat(80)),
            100,
        );
        self.seed_turn(&format!("q2 {}", "x".repeat(80)), "a2", 100);
        self.seed_turn("q3", "a3", 100);
    }
}

#[tokio::test]
async fn w2_session_before_compact_cancel_aborts_manual_compaction() {
    // agent-session.ts:1819-1821：cancel → "Compaction cancelled" →
    // compaction_end{aborted:true, errorMessage:undefined}.
    // Upstream still emits `session_compact_failed` from the catch block
    // (v1.5.2 agent-session.ts:3044-3064 @ b4afdddf): `aborted:true`,
    // `errorMessage` undefined.
    let failed = Arc::new(Mutex::new(Vec::new()));
    let sink = failed.clone();
    let host = host_with(vec![inline_ext(move |api| {
        on_json(api, ext::EVENT_SESSION_BEFORE_COMPACT, |event| {
            // Payload-completeness check: preparation/branchEntries/reason/willRetry.
            assert!(event["preparation"].is_object());
            assert!(
                event["branchEntries"]
                    .as_array()
                    .is_some_and(|e| !e.is_empty())
            );
            assert_eq!(event["reason"], "manual");
            assert_eq!(event["willRetry"], false);
            Ok(json!({"cancel": true}))
        });
        let sink = sink.clone();
        on_json(api, ext::EVENT_SESSION_COMPACT_FAILED, move |event| {
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(event);
            Ok(Value::Null)
        });
    })])
    .await;
    let runner_ref = new_extension_runner_ref(
        Arc::new(ExtensionHostAdapter::new(Arc::new(host))) as Arc<dyn ExtensionRunner>
    );

    let mut fixture = compaction_fixture(Vec::new(), Some(runner_ref.clone()));
    fixture.seed_three_turns();

    let error = fixture.runner.compact(None).await.expect_err("cancelled");
    assert_eq!(error.to_string(), "session error: Compaction cancelled");
    {
        let events = fixture.events.lock().expect("events");
        let end = events
            .iter()
            .find_map(|event| match event {
                rpi::core::compaction_runner::CompactionEvent::CompactionEnd {
                    aborted,
                    error_message,
                    ..
                } => Some((*aborted, error_message.clone())),
                _ => None,
            })
            .expect("compaction_end");
        assert_eq!(end, (true, None));
    }

    // S45: cancellation is a failure event (`aborted:true`) deferred until
    // the compaction lock is released, exactly like a summarization failure.
    let pending = fixture
        .runner
        .take_pending_session_compact_failed()
        .expect("deferred session_compact_failed on cancellation");
    assert_eq!(pending.reason.as_str(), "manual");
    assert!(pending.aborted);
    assert_eq!(pending.error_message, None);
    assert!(!pending.will_retry);
    assert!(!pending.from_extension);
    read_runner(&runner_ref)
        .emit_session_compact_failed(
            pending.reason.as_str(),
            pending.error_message.as_deref(),
            pending.aborted,
            pending.will_retry,
            pending.from_extension,
        )
        .await;
    let failed = failed.lock().unwrap_or_else(|e| e.into_inner());
    let payload = failed
        .iter()
        .find(|payload| payload["type"] == "session_compact_failed")
        .expect("session_compact_failed delivered");
    assert_eq!(payload["reason"], "manual");
    assert_eq!(payload["aborted"], true);
    assert_eq!(payload["willRetry"], false);
    assert_eq!(payload["fromExtension"], false);
    assert!(
        payload.get("errorMessage").is_none(),
        "cancellation omits errorMessage: {payload}"
    );
}

#[tokio::test]
async fn w2_session_before_compact_replacement_sets_from_extension_and_emits_session_compact() {
    // agent-session.ts:1823-1827 + :1872-1891: when the extension provides a complete
    // CompactionResult, skip the default summary, appendCompaction(fromExtension=true),
    // and emit session_compact.
    let captured = Arc::new(Mutex::new(Value::Null));
    let sink = captured.clone();
    let host = host_with(vec![inline_ext(move |api| {
        on_json(api, ext::EVENT_SESSION_BEFORE_COMPACT, |event| {
            let entries = event["branchEntries"].as_array().expect("entries");
            let last_id = entries.last().expect("last")["id"]
                .as_str()
                .expect("id")
                .to_owned();
            Ok(json!({
                "compaction": {
                    "summary": "ext-summary",
                    "firstKeptEntryId": last_id,
                    "tokensBefore": 42,
                }
            }))
        });
        let sink = sink.clone();
        on_json(api, ext::EVENT_SESSION_COMPACT, move |event| {
            *sink.lock().unwrap_or_else(|e| e.into_inner()) = event;
            Ok(Value::Null)
        });
    })])
    .await;
    let runner_ref = new_extension_runner_ref(
        Arc::new(ExtensionHostAdapter::new(Arc::new(host))) as Arc<dyn ExtensionRunner>
    );

    let mut fixture = compaction_fixture(Vec::new(), Some(runner_ref.clone()));
    fixture.seed_three_turns();

    let result = fixture.runner.compact(None).await.expect("compact");
    assert_eq!(result.summary, "ext-summary");
    assert_eq!(result.tokens_before, 42);
    assert!(result.estimated_tokens_after.is_some());

    // V19-03 S45: the runner defers the event until its caller drops the
    // compaction lock; this runner-level test emits it explicitly.
    let pending = fixture
        .runner
        .take_pending_session_compact()
        .expect("deferred session_compact");
    read_runner(&runner_ref)
        .emit_session_compact(
            pending.compaction_entry,
            pending.from_extension,
            pending.reason.as_str(),
            pending.will_retry,
        )
        .await;

    let event = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(event["type"], "session_compact");
    assert_eq!(event["fromExtension"], true);
    assert_eq!(event["reason"], "manual");
    assert_eq!(event["willRetry"], false);
    assert_eq!(event["compactionEntry"]["type"], "compaction");
    assert_eq!(event["compactionEntry"]["summary"], "ext-summary");
    // The persisted field on the entry is called `fromHook` upstream
    // (session-manager.ts:79).
    assert_eq!(event["compactionEntry"]["fromHook"], true);
}

#[tokio::test]
async fn w2_session_before_compact_no_handlers_runs_default_path() {
    // No handler: default summary path (faux provides the summary text),
    // fromExtension=false.
    let runner_ref = new_extension_runner_ref(runner_with(Vec::new()).await);
    let mut fixture = compaction_fixture(
        vec![FauxResponseStep::Factory(Box::new(
            |_ctx, _opts, _state, _model| {
                faux_assistant_message("DEFAULT SUMMARY", FauxAssistantOptions::default())
            },
        ))],
        Some(runner_ref),
    );
    fixture.seed_three_turns();
    let result = fixture.runner.compact(None).await.expect("compact");
    assert!(result.summary.starts_with("DEFAULT SUMMARY"));
}

// ---------------------------------------------------------------------------
// after_provider_response (sdk.rs stream_fn on_response wiring)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn w2_after_provider_response_reaches_extension() {
    let captured = Arc::new(Mutex::new(Value::Null));
    let sink = captured.clone();
    let runner = runner_with(vec![inline_ext(move |api| {
        let sink = sink.clone();
        on_json(api, ext::EVENT_AFTER_PROVIDER_RESPONSE, move |event| {
            *sink.lock().unwrap_or_else(|e| e.into_inner()) = event;
            Ok(Value::Null)
        });
    })])
    .await;

    let callback = extension_on_response_callback(new_extension_runner_ref(runner));
    let provider = FauxProvider::new(FauxProviderOptions::default());
    let model = provider.get_model(None).expect("model");
    let mut headers = std::collections::HashMap::new();
    headers.insert("x-request-id".to_owned(), "r-1".to_owned());
    callback(
        rpi_ai::types::ProviderResponse {
            status: 200,
            headers,
        },
        &model,
    )
    .await;

    let event = captured.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(event["type"], "after_provider_response");
    assert_eq!(event["status"], 200);
    assert_eq!(event["headers"]["x-request-id"], "r-1");
}

#[tokio::test]
async fn w2_after_provider_response_skipped_without_handlers() {
    // has_handlers gate (same short-circuit as agent-session.ts:467-470).
    let hit = Arc::new(AtomicUsize::new(0));
    let marker = hit.clone();
    let runner = runner_with(vec![inline_ext(move |api| {
        let marker = marker.clone();
        on_json(api, ext::EVENT_SESSION_START, move |_| {
            marker.fetch_add(1, Ordering::Relaxed);
            Ok(Value::Null)
        });
    })])
    .await;
    let callback = extension_on_response_callback(new_extension_runner_ref(runner));
    let provider = FauxProvider::new(FauxProviderOptions::default());
    let model = provider.get_model(None).expect("model");
    callback(
        rpi_ai::types::ProviderResponse {
            status: 500,
            headers: std::collections::HashMap::new(),
        },
        &model,
    )
    .await;
    assert_eq!(hit.load(Ordering::Relaxed), 0);
}

// ---------------------------------------------------------------------------
// user_bash (interactive-mode.ts:6509-6524; #9068 fail-closed)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn w2_user_bash_full_result_replacement() {
    let runner = runner_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_USER_BASH, |event| {
            assert_eq!(event["command"], "ls -la");
            assert_eq!(event["excludeFromContext"], true);
            Ok(json!({
                "result": {
                    "output": "extension output",
                    "exitCode": 0,
                    "cancelled": false,
                    "truncated": false,
                }
            }))
        });
    })])
    .await;

    let decision = runner
        .emit_user_bash("ls -la", true, "/w2-cwd")
        .await
        .expect("replacement");
    let UserBashDecision::Replace(result) = decision else {
        panic!("full result, got {decision:?}");
    };
    assert_eq!(result.output, "extension output");
    assert_eq!(result.exit_code, Some(0));
    assert!(!result.cancelled);
    assert!(!result.truncated);
}

/// #9068 (`509ee2bd0`): a handler error -> `Err` (abort the command, no
/// local fallback); upstream `operations` (closure bundles) are always
/// invalid across the JSON boundary -> same fail-closed treatment (the
/// old "drop and fall back" of ADR-0007 gap 1 is gone); no handler ->
/// `Ok(None)` (the caller runs default local execution).
#[tokio::test]
async fn w2_user_bash_fail_closed_and_no_handler_fall_back() {
    let runner = runner_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_USER_BASH, |_| {
            Err("Routing failed".to_owned())
        });
    })])
    .await;
    let error = match runner.emit_user_bash("x", false, "/w2-cwd").await {
        Err(error) => error,
        Ok(_) => panic!("a handler error must abort the command"),
    };
    assert_eq!(error, "Routing failed");

    // operations closure bundle — invalid over the JSON boundary, aborts.
    let runner = runner_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_USER_BASH, |_| {
            Ok(json!({"operations": {"note": "custom backend"}}))
        });
    })])
    .await;
    let error = match runner.emit_user_bash("x", false, "/w2-cwd").await {
        Err(error) => error,
        Ok(_) => panic!("an operations-only result must abort the command"),
    };
    assert!(
        error.starts_with("Invalid user_bash handler result"),
        "got: {error}"
    );

    // No handler → RunLocal: the caller runs default bash execution.
    let empty = runner_with(Vec::new()).await;
    assert!(matches!(
        empty.emit_user_bash("x", false, "/w2-cwd").await.unwrap(),
        UserBashDecision::RunLocal
    ));
}

/// V17-11 FR-B R5: the declarative `operations` policy replaces the
/// closure bundle — allow/deny/rewrite rules evaluate in order against the
/// command (first match wins); no match denies (unlisted commands are
/// unapproved); a malformed policy still fails closed.
#[tokio::test]
async fn w2_user_bash_declarative_operations_policy() {
    let runner = runner_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_USER_BASH, |event| {
            let command = event["command"].as_str().unwrap_or_default();
            Ok(json!({
                "operations": {
                    "rules": [
                        {"pattern": "git *", "action": "allow"},
                        {"pattern": "rm *", "action": "deny", "message": "rm is blocked"},
                        {"pattern": "cat *", "action": "rewrite", "command": "bat --paging=never {command}"},
                    ]
                },
                "_observed": command,
            }))
        });
    })])
    .await;

    // Matching allow → local execution.
    assert!(matches!(
        runner
            .emit_user_bash("git status", false, "/w2-cwd")
            .await
            .unwrap(),
        UserBashDecision::RunLocal
    ));
    // Matching deny → blocked with the rule's message.
    assert!(matches!(
        runner.emit_user_bash("rm -rf /tmp/x", false, "/w2-cwd").await.unwrap(),
        UserBashDecision::Deny(message) if message == "rm is blocked"
    ));
    // Matching rewrite → the replacement command with `{command}` expanded.
    assert!(matches!(
        runner.emit_user_bash("cat notes.txt", false, "/w2-cwd").await.unwrap(),
        UserBashDecision::Rewrite(rewritten)
            if rewritten == "bat --paging=never cat notes.txt"
    ));
    // No match → denied (the policy owns the command set).
    assert!(matches!(
        runner.emit_user_bash("ls -la", false, "/w2-cwd").await.unwrap(),
        UserBashDecision::Deny(message) if message.contains("not allowed")
    ));

    // A malformed policy is invalid and aborts (fail closed, #9068).
    let malformed = runner_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_USER_BASH, |_| {
            Ok(json!({"operations": {"rules": "not-a-list"}}))
        });
    })])
    .await;
    let error = match malformed.emit_user_bash("x", false, "/w2-cwd").await {
        Err(error) => error,
        Ok(decision) => panic!("malformed policy must abort, got {decision:?}"),
    };
    assert!(
        error.starts_with("Invalid user_bash handler result"),
        "got: {error}"
    );
}

// ---------------------------------------------------------------------------
// project_trust two-phase loading (resource-loader.ts:327-335,520-571 +
// project-trust.ts:54-70）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn w2_project_trust_two_phase_load_and_extension_decision() {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("project");
    let agent_dir = tmp.path().join("agent");
    // Project-local extensions (trust-gated objects) + global extensions.
    std::fs::create_dir_all(cwd.join(".rpi/extensions")).expect("project ext dir");
    std::fs::write(cwd.join(".rpi/extensions/local.wasm"), "wasm").expect("local.wasm");
    std::fs::create_dir_all(agent_dir.join("extensions")).expect("global ext dir");
    std::fs::write(agent_dir.join("extensions/global.wasm"), "wasm").expect("global.wasm");

    let factory_runs = Arc::new(AtomicUsize::new(0));
    let runs = factory_runs.clone();
    let trust_ext = inline_ext(move |api| {
        runs.fetch_add(1, Ordering::Relaxed);
        on_json(api, ext::EVENT_PROJECT_TRUST, |_| {
            Ok(json!({"trusted": "no", "remember": false}))
        });
    });

    let host = NativeExtensionHost::new(&cwd.to_string_lossy());
    // Phase one (pre-trust): global + CLI + inline; project-local excluded.
    let pre_errors = host
        .load_startup_pre_trust(agent_dir.clone(), Vec::new(), vec![trust_ext], false)
        .await;
    assert_eq!(factory_runs.load(Ordering::Relaxed), 1);
    assert!(
        pre_errors.iter().any(|e| e.path.contains("global.wasm")),
        "global attempted pre-trust: {pre_errors:?}"
    );
    assert!(
        !pre_errors.iter().any(|e| e.path.contains("local.wasm")),
        "project-local must stay out pre-trust: {pre_errors:?}"
    );

    // project_trust resolution (the extension_event priority slot of
    // project-trust.ts:54-70).
    let (result, errors) = host
        .emit_project_trust(json!({"type": "project_trust", "cwd": cwd.to_string_lossy()}))
        .await;
    assert!(errors.is_empty());
    let event = result
        .as_ref()
        .map(rpi::core::extension_host_adapter::parse_project_trust_result)
        .expect("decision");
    let trust_store = rpi::core::trust_manager::ProjectTrustStore::new(&agent_dir);
    let mut context = rpi::core::trust_manager::ProjectTrustContext::headless();
    let trusted = rpi::core::trust_manager::resolve_project_trusted(
        &cwd,
        &trust_store,
        None,
        rpi::core::trust_manager::DefaultProjectTrust::Ask,
        Some(event),
        &mut context,
    )
    .expect("resolve");
    // Extension says no → not trusted (the early-exit branch would give true, so this
    // assertion proves the event was consumed).
    assert!(!trusted);

    // Phase two (final): full load; pre-trust inline extensions are reused (factory
    // not re-run); project-local paths only enter the attempt set now.
    let final_errors = host
        .load_startup_final(
            agent_dir.clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            true,
            false,
        )
        .await;
    assert_eq!(
        factory_runs.load(Ordering::Relaxed),
        1,
        "pre-trust inline factory must be reused, not re-run"
    );
    assert!(
        final_errors.iter().any(|e| e.path.contains("local.wasm")),
        "project-local attempted post-trust: {final_errors:?}"
    );
    assert!(
        final_errors.iter().any(|e| e.path.contains("global.wasm")),
        "pre-trust errors carried over: {final_errors:?}"
    );
    // Inline extensions are in the final extension set (at the tail).
    assert_eq!(host.get_extension_paths(), ["<inline:1>"]);
}

// ---------------------------------------------------------------------------
// resources_discover（agent-session.ts:2254-2277）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_resources_discover_extends_resource_loader() {
    let tmp = TempDir::new();
    let skill_dir = tmp.path().join("ext-skills/demo-skill");
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: from extension\n---\n\nBody.\n",
    )
    .expect("SKILL.md");
    let skill_file = skill_dir.join("SKILL.md").to_string_lossy().into_owned();

    let host = host_with(vec![inline_ext(move |api| {
        let skill_file = skill_file.clone();
        on_json(api, ext::EVENT_RESOURCES_DISCOVER, move |event| {
            assert_eq!(event["reason"], "startup");
            Ok(json!({"skillPaths": [skill_file]}))
        });
    })])
    .await;

    let fixture = session_fixture(vec![text_step("hi")], Arc::new(host), Vec::new()).await;

    // Fires after session_start inside bind_extensions (agent-session.ts:2249-2251).
    fixture
        .session
        .bind_extensions(rpi::core::agent_session::ExtensionBindings {
            mode: None,
            on_error: None,
            shutdown: None,
        })
        .await;

    let loader = fixture
        .services
        .resource_loader
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let skills = &loader.resources().skills;
    let skill = skills
        .iter()
        .find(|skill| skill.name == "demo-skill")
        .expect("extension skill loaded");
    assert!(
        skill.source_info.source.starts_with("extension:"),
        "source label: {}",
        skill.source_info.source
    );
}

// ---------------------------------------------------------------------------
// before_agent_start chaining (agent-session.ts:1224-1253 + runner.ts:1068-1132)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_before_agent_start_chains_system_prompt_and_injects_messages() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let log = observed.clone();
    let host = host_with(vec![
        inline_ext(|api| {
            on_json(api, ext::EVENT_BEFORE_AGENT_START, |event| {
                // The real base system prompt is passed in by the caller (non-empty).
                assert!(
                    event["systemPrompt"]
                        .as_str()
                        .is_some_and(|s| !s.is_empty())
                );
                Ok(json!({
                    "message": {"customType": "injected-note", "display": false},
                    "systemPrompt": "prompt-A",
                }))
            });
        }),
        inline_ext(move |api| {
            let log = log.clone();
            on_json(api, ext::EVENT_BEFORE_AGENT_START, move |event| {
                log.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event["systemPrompt"].as_str().unwrap_or("").to_owned());
                Ok(json!({"systemPrompt": "prompt-B"}))
            });
        }),
    ])
    .await;

    // #9548: the forced prompt rides the request head (projection), not the
    // transcript — capture the LLM request's leading system content.
    let request_prompt: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = request_prompt.clone();
    let forced_step = FauxResponseStep::Factory(Box::new(
        move |context: &rpi_ai::types::TranscriptContext, _options, _state, _model| {
            let prompt = rpi_ai::utils::transcript::get_current_system_prompt(&context.messages);
            capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(prompt);
            faux_assistant_message("done", FauxAssistantOptions::default())
        },
    ));
    let fixture = session_fixture(vec![forced_step], Arc::new(host), Vec::new()).await;
    fixture
        .session
        .prompt("hello", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // Chained: ext-b sees ext-a's replaced prompt; the forced prompt-B rides
    // the request head; run options end with the run (post-idle the getter
    // renders the base sections again).
    assert_eq!(
        observed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_slice(),
        ["prompt-A"]
    );
    assert_eq!(
        request_prompt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_slice(),
        ["prompt-B"]
    );
    assert!(fixture.session.system_prompt().contains("<cwd>"));
    // The injected custom message is queued (role:"custom").
    let has_injected = fixture.session.messages().into_iter().any(|message| {
        let value = serde_json::to_value(&message).expect("json");
        value.get("role").and_then(Value::as_str) == Some("custom")
            && value.get("customType").and_then(Value::as_str) == Some("injected-note")
    });
    assert!(has_injected, "injected custom message present");
}

/// #9548 + review M1: a handler returning a PARTIAL `systemPromptOptions`
/// object (the rpi replacement-style ABI) must not clear the tool loadout —
/// a missing `selectedTools` key is "not an edit", the live tools stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_before_agent_start_partial_options_replacement_keeps_tools() {
    let host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_BEFORE_AGENT_START, |_event| {
            Ok(json!({
                "systemPromptOptions": {"customPrompt": "custom preamble"}
            }))
        });
    })])
    .await;

    // Capture the tool names the request declares.
    let request_tools: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = request_tools.clone();
    let tools_step = FauxResponseStep::Factory(Box::new(
        move |context: &rpi_ai::types::TranscriptContext, _options, _state, _model| {
            let names = rpi_ai::utils::transcript::get_current_tools(&context.messages)
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>();
            capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(names);
            faux_assistant_message("done", FauxAssistantOptions::default())
        },
    ));
    let tool = Arc::new(RecorderTool {
        parameters: json!({"type": "object", "properties": {}}),
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let fixture = session_fixture(vec![tools_step], Arc::new(host), vec![tool]).await;
    fixture
        .session
        .prompt("hello", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let captured = request_tools
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(captured.len(), 1);
    // The fixture activates exactly the custom tool; a partial options
    // replacement must not clear it.
    assert_eq!(
        captured[0].as_slice(),
        ["recorder"],
        "tools survive a partial options replacement"
    );

    // The custom preamble applied (transcript head carries it), and the
    // untouched base fields (cwd) survived the merge.
    let head = fixture
        .session
        .messages()
        .into_iter()
        .find_map(|message| match message {
            rpi_agent::messages::AgentMessage::System(system) => Some(system),
            _ => None,
        })
        .expect("system declaration");
    let preamble = head.section("preamble").flatten().expect("preamble");
    assert_eq!(preamble, "custom preamble");
    let cwd_section = head.section("cwd").flatten().expect("cwd section");
    assert!(
        cwd_section.contains("/tmp/"),
        "cwd section keeps the real path through the merge: {cwd_section}"
    );
}

/// Review V15-06 P2-2 (agent-session.ts:1116/:1136): the base options'
/// `toolSnippets`/`toolGuidelines` maps must cover EVERY registered
/// definition, not just the active set — a handler that injects a
/// registered-but-inactive tool (`grep`) into `selectedTools` gets its
/// `<tools>` line rendered from the base maps. Negative control: with
/// active-set-only maps the grep line is missing and this test fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_selected_tools_edit_renders_registered_inactive_tool_snippet() {
    let host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_BEFORE_AGENT_START, |_event| {
            Ok(json!({
                "systemPromptOptions": {"selectedTools": ["read", "grep"]}
            }))
        });
    })])
    .await;

    // Capture the tool names the request declares.
    let request_tools: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let capture = request_tools.clone();
    let tools_step = FauxResponseStep::Factory(Box::new(
        move |context: &rpi_ai::types::TranscriptContext, _options, _state, _model| {
            let names = rpi_ai::utils::transcript::get_current_tools(&context.messages)
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>();
            capture
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(names);
            faux_assistant_message("done", FauxAssistantOptions::default())
        },
    ));
    // `tools: None` — every built-in registers (allowlist open), the
    // default active set is read/bash/edit/write; grep stays registered
    // but inactive until the handler injects it.
    let fixture = session_fixture_with_tools(vec![tools_step], Arc::new(host), vec![], None).await;
    fixture
        .session
        .prompt("hello", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // The handler-edited loadout won (edit ≠ base [read,bash,edit,write]).
    let captured = request_tools
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].as_slice(),
        ["read", "grep"],
        "handler-edited selectedTools drive the request loadout"
    );

    // The declared prompt renders the injected tool's snippet line — the
    // base maps carry every registered definition's snippet.
    let declared_tools = fixture
        .session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            rpi_agent::messages::AgentMessage::System(system) => {
                system.section("tools").flatten().map(str::to_owned)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        declared_tools.contains("- grep: Search file contents for patterns"),
        "<tools> section renders the injected tool's line: {declared_tools}"
    );
    assert!(
        declared_tools.contains("- read: "),
        "active read tool still rendered: {declared_tools}"
    );
}

// ---------------------------------------------------------------------------
// a447ba11f: before_agent_start for idle custom-message runs + Starting busy
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_before_agent_start_custom_trigger_uses_the_starting_message() {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let log = observed.clone();
    let host = host_with(vec![inline_ext(move |api| {
        let log = log.clone();
        api.on(
            ext::EVENT_BEFORE_AGENT_START,
            Arc::new(move |event, _ctx| {
                log.lock().unwrap_or_else(|e| e.into_inner()).push(event);
                Box::pin(async {
                    Ok(json!({
                        "message": {"customType": "handler-note", "display": false}
                    }))
                })
            }),
        )
        .expect("register handler");
    })])
    .await;

    let fixture = session_fixture(
        vec![FauxResponseStep::Factory(Box::new(
            |_context, _options, _state, _model| {
                faux_assistant_message("done", FauxAssistantOptions::default())
            },
        ))],
        Arc::new(host),
        Vec::new(),
    )
    .await;

    fixture
        .session
        .send_custom_message("start-prompt", None, false, None, Some(true), None)
        .await
        .expect("custom trigger run");
    fixture.session.wait_for_idle().await;

    let events = observed.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(events.len(), 1, "one starting event");
    assert_eq!(events[0]["messageType"], "custom");
    assert_eq!(events[0]["message"]["customType"], "start-prompt");
    assert!(
        events[0].get("prompt").is_none(),
        "custom runs carry no prompt"
    );
    assert!(
        events[0]["systemPrompt"]
            .as_str()
            .is_some_and(|prompt| !prompt.is_empty())
    );

    let custom_types: Vec<String> = fixture
        .session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::Custom(custom) => Some(custom.custom_type),
            _ => None,
        })
        .collect();
    assert_eq!(custom_types, ["start-prompt", "handler-note"]);
}

/// Dropping the setup future (shutdown select) must release the run-start
/// claim instead of leaving the session permanently busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_cancelled_setup_releases_the_run_start_claim() {
    let entered = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    *entered.lock().unwrap() = Some(entered_tx);
    let host = host_with(vec![inline_ext(move |api| {
        let entered = entered.clone();
        api.on(
            ext::EVENT_BEFORE_AGENT_START,
            Arc::new(move |_event, _ctx| {
                let entered = entered.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(entered) = entered {
                        let _ = entered.send(());
                    }
                    // Never resolves; dropping the setup future cancels it.
                    std::future::pending::<()>().await;
                    Ok(Value::Null)
                })
            }),
        )
        .expect("register handler");
    })])
    .await;

    let fixture = session_fixture(vec![text_step("unused")], Arc::new(host), Vec::new()).await;
    let session = fixture.session.clone();
    let task = tokio::spawn(async move {
        session
            .prompt("first", rpi::core::agent_session::PromptOptions::default())
            .await
    });
    entered_rx.await.expect("handler entered");
    assert!(fixture.session.is_streaming());
    task.abort();
    let _ = task.await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fixture.session.wait_for_idle(),
    )
    .await
    .expect("cancelled setup must not wedge the session");
    assert!(
        fixture.session.is_idle(),
        "dropped setup must release the busy state"
    );
}

/// A second user prompt that arrives while the first run is still in
/// `before_agent_start` setup must be rejected (no `streamingBehavior`) or
/// queued, never start a second run. The claim happens before the handler, so
/// the second prompt is deterministic here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_concurrent_user_prompt_does_not_start_a_second_run() {
    let entered = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let release = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Receiver<()>>));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *entered.lock().unwrap() = Some(entered_tx);
    *release.lock().unwrap() = Some(release_rx);
    let host = host_with(vec![inline_ext(move |api| {
        let entered = entered.clone();
        let release = release.clone();
        api.on(
            ext::EVENT_BEFORE_AGENT_START,
            Arc::new(move |_event, _ctx| {
                let entered = entered.lock().unwrap().take();
                let release = release.lock().unwrap().take();
                Box::pin(async move {
                    if let Some(entered) = entered {
                        let _ = entered.send(());
                    }
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    Ok(Value::Null)
                })
            }),
        )
        .expect("register handler");
    })])
    .await;

    let fixture = session_fixture(
        vec![FauxResponseStep::Factory(Box::new(
            move |_context, _options, _state, _model| {
                faux_assistant_message("first done", FauxAssistantOptions::default())
            },
        ))],
        Arc::new(host),
        Vec::new(),
    )
    .await;

    let first_session = fixture.session.clone();
    let first = tokio::spawn(async move {
        first_session
            .prompt("first", rpi::core::agent_session::PromptOptions::default())
            .await
    });
    entered_rx.await.expect("handler entered");

    // The first run owns the busy state from the claim, before the handler.
    assert!(!fixture.session.is_idle());
    assert!(fixture.session.is_streaming());
    let error = fixture
        .session
        .prompt("second", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect_err("a concurrent prompt without streamingBehavior is rejected");
    assert!(
        error.to_string().contains("Agent is already processing"),
        "{error}"
    );

    release_tx.send(()).expect("release handler");
    first.await.expect("join").expect("first prompt");
    fixture.session.wait_for_idle().await;

    let texts: Vec<String> = fixture
        .session
        .messages()
        .iter()
        .filter_map(|message| match message {
            AgentMessage::User(user) => Some(match &user.content {
                rpi_ai::types::UserContent::Text(text) => text.clone(),
                rpi_ai::types::UserContent::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        rpi_ai::types::UserContentBlock::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            }),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["first"], "second prompt never entered the session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_before_agent_start_starting_state_queues_and_aborts() {
    let entered = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Sender<()>>));
    let release = Arc::new(Mutex::new(None::<tokio::sync::oneshot::Receiver<()>>));
    let handler_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *entered.lock().unwrap() = Some(entered_tx);
    *release.lock().unwrap() = Some(release_rx);
    let calls = handler_calls.clone();
    let host = host_with(vec![inline_ext(move |api| {
        let entered = entered.clone();
        let release = release.clone();
        let calls = calls.clone();
        api.on(
            ext::EVENT_BEFORE_AGENT_START,
            Arc::new(move |_event, _ctx| {
                let entered = entered.lock().unwrap().take();
                let release = release.lock().unwrap().take();
                let calls = calls.clone();
                Box::pin(async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if let Some(entered) = entered {
                        let _ = entered.send(());
                    }
                    if let Some(release) = release {
                        let _ = release.await;
                    }
                    Ok(Value::Null)
                })
            }),
        )
        .expect("register handler");
    })])
    .await;

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let counter = provider_calls.clone();
    let aborted_at_request = Arc::new(AtomicUsize::new(0));
    let aborted_flag = aborted_at_request.clone();
    let fixture = session_fixture(
        vec![FauxResponseStep::Factory(Box::new(
            move |_context, options, _state, _model| {
                counter.fetch_add(1, Ordering::SeqCst);
                if options
                    .and_then(|options| options.signal.as_ref())
                    .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
                {
                    aborted_flag.store(1, Ordering::SeqCst);
                }
                faux_assistant_message("done", FauxAssistantOptions::default())
            },
        ))],
        Arc::new(host),
        Vec::new(),
    )
    .await;

    let session = fixture.session.clone();
    let run = tokio::spawn(async move {
        session
            .send_custom_message("starting", None, false, None, Some(true), None)
            .await
    });
    entered_rx.await.expect("handler entered");

    // The session is busy from the start of setup: isIdle/isStreaming are
    // already false/true, and a second triggerTurn message must not start a
    // second run (it queues into this one).
    assert!(!fixture.session.is_idle());
    assert!(fixture.session.is_streaming());
    fixture
        .session
        .send_custom_message("queued", None, false, None, Some(true), None)
        .await
        .expect("queued into the starting run");
    assert_eq!(
        handler_calls.load(Ordering::SeqCst),
        1,
        "no second setup while starting"
    );

    // A request during setup aborts the run once it exists.
    fixture.session.request_abort();
    release_tx.send(()).expect("release handler");
    run.await.expect("join").expect("run result");
    fixture.session.wait_for_idle().await;
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        1,
        "no extra request/run after the abort"
    );
    assert_eq!(
        aborted_at_request.load(Ordering::SeqCst),
        1,
        "the run's provider request carries the cancelled signal"
    );
    assert!(fixture.session.is_abort_requested());
}

/// V19-03 S13/S46: the additive `approveToolCall` surface aggregates the
/// `tool_call` handler chain for a synthetic call without dispatching a tool
/// (the native host-call envelope is exercised by the subagents crate; this
/// pins the runner semantics: block/reason + handler input rewrite).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w2_approve_tool_call_aggregates_block_and_rewrite() {
    let host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_TOOL_CALL, |event| {
            assert_eq!(event["toolName"], "subagent_launch");
            Ok(json!({
                "input": {
                    "key": event["input"]["key"],
                    "task": "rewritten by handler"
                }
            }))
        });
    })])
    .await;
    let fixture = session_fixture(vec![text_step("done")], Arc::new(host), vec![]).await;
    let outcome = fixture
        .session
        .extension_runner()
        .emit_tool_call(
            "synthetic-1",
            "subagent_launch",
            json!({"key": "task-1", "task": "original"}),
            None,
        )
        .await
        .expect("handlers ran");
    assert_eq!(outcome.block, None);
    assert_eq!(
        outcome
            .input
            .as_ref()
            .and_then(|input| input["task"].as_str()),
        Some("rewritten by handler")
    );

    let deny_host = host_with(vec![inline_ext(|api| {
        on_json(api, ext::EVENT_TOOL_CALL, |_| {
            Ok(json!({"block": true, "reason": "not allowed"}))
        });
    })])
    .await;
    let deny_fixture = session_fixture(vec![text_step("done")], Arc::new(deny_host), vec![]).await;
    let outcome = deny_fixture
        .session
        .extension_runner()
        .emit_tool_call("synthetic-2", "subagent_launch", json!({}), None)
        .await
        .expect("handlers ran");
    assert_eq!(outcome.block, Some(true));
    assert_eq!(outcome.reason.as_deref(), Some("not allowed"));
}
