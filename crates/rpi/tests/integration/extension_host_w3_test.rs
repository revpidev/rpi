//! T15 W3 action-binding tests: all 24 API methods through the real host
//! chain (inline factory → NativeExtensionHost → adapter →
//! SessionHostActions → AgentSession).
//!
//! Upstream anchors: agent-session.ts:1429-1503 (sendMessage/
//! sendUserMessage), :2356-2443 (bindCore mapping), :2454-2545
//! (_refreshToolRegistry), wrapper.ts (wrapRegisteredTools 上下文适配),
//! agent-session-services.ts:81-127 (flag application), exec.ts:34-106
//! (exec).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rpi::core::agent_session::AgentSession;
use rpi::core::extension_actions::bind_session_actions;
use rpi_ext_host::api::{DeliverAs, ExtensionApi, SendMessageOptions};
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_ext_host::types as ext;
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxModelDefinition, FauxProvider, FauxProviderOptions,
    FauxResponseStep, faux_assistant_message, faux_tool_call,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpi-ext-w3-test-{}-{id}", std::process::id()));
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

/// Slot for the extension's `pi` handle, captured by the factory so tests
/// can invoke API methods after bind.
type ApiSlot = Arc<Mutex<Option<ExtensionApi>>>;

fn api_slot() -> ApiSlot {
    Arc::new(Mutex::new(None))
}

fn capture_api(slot: ApiSlot) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(api.clone());
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Anonymous(factory)
}

/// Host + stashed api + (optionally) extra registrations.
async fn host_with_api(registrations: Vec<InlineExtension>) -> (NativeExtensionHost, ApiSlot) {
    let slot = api_slot();
    let mut all = vec![capture_api(slot.clone())];
    all.extend(registrations);
    let host = NativeExtensionHost::new("/w3-cwd");
    let errors = host.load_inline(&all).await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");
    (host, slot)
}

fn slot_api(slot: &ApiSlot) -> ExtensionApi {
    slot.lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("factory ran")
}

struct SessionFixture {
    session: AgentSession,
    provider: Arc<FauxProvider>,
    host: Arc<NativeExtensionHost>,
    _tmp: TempDir,
}

/// Full pipeline with the real host AND bound actions (the app.rs W3
/// wiring: create_agent_session + bind_session_actions).
async fn session_fixture(
    responses: Vec<FauxResponseStep>,
    host: NativeExtensionHost,
    provider_options: FauxProviderOptions,
) -> SessionFixture {
    session_fixture_full(responses, host, provider_options, None, Vec::new()).await
}

/// `models_json` optionally writes agent_dir/models.json (provider override/restore tests).
/// `agent_files` optionally writes extra files under agent_dir before the
/// services load (e.g. prompt templates for sendUserMessage expansion).
#[allow(clippy::too_many_arguments)]
async fn session_fixture_full(
    responses: Vec<FauxResponseStep>,
    host: NativeExtensionHost,
    provider_options: FauxProviderOptions,
    models_json: Option<&str>,
    agent_files: Vec<(String, String)>,
) -> SessionFixture {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    if let Some(models_json) = models_json {
        std::fs::write(agent_dir.join("models.json"), models_json).expect("models.json");
    }
    for (rel, content) in agent_files {
        let path = agent_dir.join(&rel);
        std::fs::create_dir_all(path.parent().expect("parent"))
            .expect("create parent for agent file");
        std::fs::write(&path, content).expect("agent file");
    }

    let mut options = provider_options;
    if options.models.is_none() {
        options.models = Some(vec![FauxModelDefinition {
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
        }]);
    }
    let provider = FauxProvider::new(options);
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

    let host = Arc::new(host);
    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir),
        model_runtime: Some(model_runtime),
        model: Some(model),
        services: Some(services),
        session_manager: Some(session_manager),
        extension_host: Some(host.clone()),
        ..Default::default()
    })
    .await
    .expect("create session");

    bind_session_actions(&host, &created.session).await;

    SessionFixture {
        session: created.session,
        provider,
        host,
        _tmp: tmp,
    }
}

fn text_step(text: &str) -> FauxResponseStep {
    faux_assistant_message(text, FauxAssistantOptions::default()).into()
}

/// Wait until `cond` holds (streaming-state tests), ~2s budget.
async fn wait_until(mut cond: impl FnMut() -> bool) {
    for _ in 0..200 {
        if cond() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("condition not met in time");
}

// ---------------------------------------------------------------------------
// sendMessage（agent-session.ts:1429-1463）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_send_message_idle_without_trigger_turn_appends_only() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;

    slot_api(&slot)
        .send_message(
            json!({"customType": "note", "content": "hello", "display": false}),
            None,
        )
        .expect("send_message");
    // Spawn-scheduled actions run to completion (no triggerTurn → no LLM call).
    wait_until(|| {
        fixture
            .session
            .messages()
            .iter()
            .any(|m| matches!(m, rpi_agent::messages::AgentMessage::Custom(_)))
    })
    .await;
    assert_eq!(fixture.provider.pending_response_count(), 0);
    assert_eq!(fixture.session.pending_message_count(), 0);
    let messages = fixture.session.messages();
    let custom = messages
        .iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .find(|v| v["role"] == "custom")
        .unwrap_or_else(|| {
            panic!(
                "custom message missing in {:?}",
                messages
                    .iter()
                    .map(|m| serde_json::to_value(m).ok())
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(custom["customType"], "note");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_send_message_next_turn_queues_for_next_prompt() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(
        vec![text_step("answer")],
        host,
        FauxProviderOptions::default(),
    )
    .await;

    slot_api(&slot)
        .send_message(
            json!({"customType": "aside", "display": false}),
            Some(SendMessageOptions {
                trigger_turn: None,
                deliver_as: Some(DeliverAs::NextTurn),
            }),
        )
        .expect("send_message");
    // nextTurn: not part of the current message stream.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        fixture
            .session
            .messages()
            .iter()
            .all(|m| { !matches!(m, rpi_agent::messages::AgentMessage::Custom(_)) })
    );

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // Queued on the next prompt (agent-session.ts:1435-1437 + :1219-1220).
    let has_aside = fixture.session.messages().iter().any(|m| {
        serde_json::to_value(m)
            .map(|v| v["customType"] == "aside")
            .unwrap_or(false)
    });
    assert!(has_aside, "nextTurn message joined the prompt batch");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_send_message_streaming_follow_up_queues_into_run() {
    // A deterministic gate holds the first response open mid-stream.
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(
        vec![text_step("first streaming turn"), text_step("second turn")],
        host,
        FauxProviderOptions::default(),
    )
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    fixture.provider.hold_after_content_start(gate.clone());

    let session = fixture.session.clone();
    let prompt_task = tokio::spawn(async move {
        session
            .prompt("start", rpi::core::agent_session::PromptOptions::default())
            .await
    });
    let streaming_session = fixture.session.clone();
    wait_until(|| streaming_session.is_streaming()).await;

    slot_api(&slot)
        .send_message(
            json!({"customType": "mid-run", "display": false}),
            Some(SendMessageOptions {
                trigger_turn: None,
                deliver_as: Some(DeliverAs::FollowUp),
            }),
        )
        .expect("send_message");

    gate.notify_one();
    prompt_task.await.expect("prompt task").expect("prompt");
    fixture.session.wait_for_idle().await;

    // followUp branch: the message enters the agent queue and triggers a second LLM call.
    let has_mid_run = fixture.session.messages().iter().any(|m| {
        serde_json::to_value(m)
            .map(|v| v["customType"] == "mid-run")
            .unwrap_or(false)
    });
    assert!(has_mid_run, "followUp message delivered");
}

// ---------------------------------------------------------------------------
// sendUserMessage（agent-session.ts:1472-1503 + :1160-1164）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_send_user_message_streaming_without_deliver_as_errors() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let ext_errors = Arc::new(Mutex::new(Vec::new()));
    let sink = ext_errors.clone();
    let _unsub = host.on_error(Arc::new(move |e| {
        sink.lock().unwrap_or_else(|e2| e2.into_inner()).push(e);
    }));

    let fixture = session_fixture(
        vec![text_step("streaming turn held open by gate")],
        host,
        FauxProviderOptions::default(),
    )
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    fixture.provider.hold_after_content_start(gate);

    let session = fixture.session.clone();
    let prompt_task = tokio::spawn(async move {
        session
            .prompt("start", rpi::core::agent_session::PromptOptions::default())
            .await
    });
    let streaming_session = fixture.session.clone();
    wait_until(|| streaming_session.is_streaming()).await;

    slot_api(&slot)
        .send_user_message(json!("mid-run text"), None)
        .expect("call itself is queued");
    wait_until(|| {
        !ext_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    })
    .await;

    // Abort the slow response so prompt_task winds down.
    fixture.session.abort().await;
    let _ = prompt_task.await;

    let errors = ext_errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors[0].event, "send_user_message");
    assert!(
        errors[0].error.contains("Agent is already processing"),
        "error: {}",
        errors[0].error
    );
}

/// V14-11 FR-D (`b987ead35`, #7857): `sendUserMessage`'s
/// `expandPromptTemplates` — `true` expands prompt templates (and skill
/// commands), the default keeps the raw text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_send_user_message_expand_prompt_templates_option() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let template = "---\ndescription: expansion probe\n---\nEXPANDED-BODY-HERE\n".to_owned();
    let fixture = session_fixture_full(
        vec![text_step("ok"), text_step("ok")],
        host,
        FauxProviderOptions::default(),
        None,
        vec![("prompts/expandme.md".to_owned(), template)],
    )
    .await;

    // Default (options absent): raw template name goes through unexpanded.
    let api = slot_api(&slot);
    api.send_user_message(json!("/expandme"), None)
        .expect("send_user_message");
    wait_until(|| last_user_text(&fixture).is_some()).await;
    fixture.session.wait_for_idle().await;
    assert_eq!(last_user_text(&fixture), Some("/expandme".to_owned()));

    // Explicit true: the template body is expanded (the expanded text is
    // what reaches the LLM and lands in the tree).
    api.send_user_message(
        json!("/expandme"),
        Some(rpi_ext_host::api::SendUserMessageOptions {
            deliver_as: None,
            expand_prompt_templates: Some(true),
        }),
    )
    .expect("send_user_message");
    wait_until(|| last_user_text(&fixture).as_deref() == Some("EXPANDED-BODY-HERE")).await;
    fixture.session.wait_for_idle().await;
    assert_eq!(
        last_user_text(&fixture),
        Some("EXPANDED-BODY-HERE".to_owned())
    );
}

/// The last user message text in session state (the text that reached the
/// LLM request).
fn last_user_text(fixture: &SessionFixture) -> Option<String> {
    fixture.session.messages().iter().rev().find_map(|message| {
        let value = serde_json::to_value(message).ok()?;
        if value.get("role")?.as_str()? != "user" {
            return None;
        }
        value.pointer("/content").and_then(|content| match content {
            Value::String(text) => Some(text.clone()),
            Value::Array(blocks) => blocks
                .iter()
                .find_map(|block| block.get("text").and_then(Value::as_str).map(str::to_owned)),
            _ => None,
        })
    })
}

// ---------------------------------------------------------------------------
// setActiveTools / getAllTools（agent-session.ts:926-941, 906-913）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_set_active_tools_ignores_unknown_and_rebuilds_prompt() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);

    let before = fixture.session.system_prompt();
    api.set_active_tools(vec!["read".to_owned(), "bogus".to_owned()])
        .expect("set_active_tools");

    // Unregistered names are silently ignored (agent-session.ts:930-936).
    assert_eq!(api.get_active_tools().unwrap(), ["read"]);
    // System prompt rebuild: bash's guideline leaves, read's snippet stays.
    let after = fixture.session.system_prompt();
    assert_ne!(before, after);
    assert!(after.contains("Read file contents"));
    assert!(
        !after.contains("Execute bash commands"),
        "bash snippet must leave the prompt"
    );
    // #9548 (P2b): guidelines re-derive for the CURRENT tool set — read's
    // guideline line is present, bash's is gone (contributions → definitions
    // → tool_guidelines map → build_rules end-to-end).
    assert!(after.contains("- Use read to examine files instead of cat or sed."));
    assert!(
        !after.contains("- You can inspect RPI_*"),
        "bash guidelines must leave with the tool"
    );

    // getAllTools: all registered tools (including inactive ones), with sourceInfo.
    let all = api.get_all_tools().unwrap();
    let read = all.iter().find(|t| t["name"] == "read").expect("read tool");
    assert_eq!(read["sourceInfo"]["source"], "builtin");
    assert!(all.iter().any(|t| t["name"] == "grep"));
}

// ---------------------------------------------------------------------------
// Runtime tool activation declares via transcript system messages (#9548;
// the pre-#9548 `addedToolNames` tool-result attachment is gone)
// ---------------------------------------------------------------------------

fn register_tool(api: &ExtensionApi, name: &str, execute: ext::ToolExecuteFn) {
    api.register_tool(ext::ToolDefinition {
        name: name.to_owned(),
        label: name.to_owned(),
        description: format!("{name} tool"),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute,
        render_call: None,
        render_result: None,

        exposure: Default::default(),
        namespace: None,
        annotations: None,
        output_schema: None,
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
    })
    .expect("register tool");
}

fn tool_call_step(name: &str, args: Value) -> FauxResponseStep {
    faux_assistant_message(
        faux_tool_call(name, args.as_object().cloned().unwrap_or_default(), None),
        FauxAssistantOptions::default(),
    )
    .into()
}

fn tool_result_json(session: &AgentSession) -> Value {
    session
        .messages()
        .into_iter()
        .filter_map(|m| serde_json::to_value(m).ok())
        .find(|v| v["role"] == "toolResult")
        .expect("toolResult message")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_runtime_tool_addition_declared_via_system_message() {
    let (host, slot) = host_with_api(Vec::new()).await;
    // The activator registers extra during execution: registerTool's refresh adds the
    // new name to the active set (the new-names branch of agent-session.ts:2536-2541),
    // forming wrapper.ts:28-34's purely-additive scenario.
    let host = host;
    let slot2 = slot.clone();
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(Arc::new(move |api| {
            let slot3 = slot2.clone();
            register_tool(
                &api,
                "activator",
                Arc::new(move |_req, _ctx| {
                    let slot4 = slot3.clone();
                    Box::pin(async move {
                        let api = slot4
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                            .expect("api");
                        register_tool(
                            &api,
                            "extra",
                            Arc::new(|_req, _ctx| {
                                Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
                            }),
                        );
                        Ok(rpi_agent::types::AgentToolResult {
                            content: vec![rpi_ai::types::ToolResultContent::Text(
                                rpi_ai::types::TextContent {
                                    text: "activated".to_owned(),
                                    text_signature: None,
                                },
                            )],
                            ..Default::default()
                        })
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }))])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = session_fixture(
        vec![tool_call_step("activator", json!({})), text_step("done")],
        host,
        FauxProviderOptions::default(),
    )
    .await;

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // #9548: addedToolNames is gone — the runtime-added tool is declared by
    // a transcript system message (declare_tool_changes before the next
    // request) and the active set keeps it.
    let result = tool_result_json(&fixture.session);
    assert!(result.get("addedToolNames").is_none() || result["addedToolNames"].is_null());
    assert!(
        fixture
            .session
            .get_active_tool_names()
            .contains(&"extra".to_owned())
    );
    // The declaration rode a system message with toolsAdded: [extra].
    let declared_extra = fixture
        .session
        .messages()
        .iter()
        .any(|message| match message {
            rpi_agent::messages::AgentMessage::System(system) => system
                .tools_added
                .as_ref()
                .is_some_and(|tools| tools.iter().any(|tool| tool.name == "extra")),
            _ => false,
        });
    assert!(declared_extra, "extra declared via system message");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_tool_declaration_replaced_when_tools_removed() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let host = host;
    let slot2 = slot.clone();
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(Arc::new(move |api| {
            let slot3 = slot2.clone();
            register_tool(
                &api,
                "swapper",
                Arc::new(move |_req, _ctx| {
                    let slot4 = slot3.clone();
                    Box::pin(async move {
                        let api = slot4
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone()
                            .expect("api");
                        // A set change that removes (read dropped); the
                        // delta rides a transcript system message (#9548).
                        api.set_active_tools(vec!["swapper".to_owned(), "other".to_owned()])
                            .expect("set_active_tools");
                        Ok(rpi_agent::types::AgentToolResult::default())
                    })
                }),
            );
            register_tool(
                &api,
                "other",
                Arc::new(|_req, _ctx| {
                    Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
                }),
            );
            Box::pin(async { Ok(()) })
        }))])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = session_fixture(
        vec![tool_call_step("swapper", json!({})), text_step("done")],
        host,
        FauxProviderOptions::default(),
    )
    .await;

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let result = tool_result_json(&fixture.session);
    assert!(
        result.get("addedToolNames").is_none() || result["addedToolNames"].is_null(),
        "no addedToolNames when the active set lost tools: {result}"
    );
    // #9548: the removal+addition delta rode a system message — the new
    // tools are declared and the dropped built-ins are removed.
    let session_messages = fixture.session.messages();
    let declared = session_messages
        .iter()
        .filter_map(|message| match message {
            rpi_agent::messages::AgentMessage::System(system) => Some(system),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(declared.iter().any(|system| {
        system
            .tools_added
            .as_ref()
            .is_some_and(|tools| tools.iter().any(|tool| tool.name == "swapper"))
    }));
    assert!(declared.iter().any(|system| {
        system
            .tools_removed
            .as_ref()
            .is_some_and(|removed| removed.iter().any(|tool| tool.name == "read"))
    }));
}

// ---------------------------------------------------------------------------
// registerProvider / unregisterProvider
// （runner.ts:349-407 + custom-provider.md:190-217）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_register_provider_queue_flush_runtime_and_unregister() {
    // Load-time (pre-bind) registrations are queued.
    let queued = InlineExtension::Anonymous(Arc::new(|api| {
        Box::pin(async move {
            api.register_provider(
                "ext-proxy",
                json!({
                    "baseUrl": "https://proxy.invalid",
                    "apiKey": "sk-test",
                    "api": "openai-completions",
                    "models": [{
                        "id": "proxy-1",
                        "name": "Proxy One",
                        "reasoning": false,
                        "input": ["text"],
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                        "contextWindow": 8192,
                        "maxTokens": 1024
                    }]
                }),
            )
            .await
            .expect("queued registration");
            Ok(())
        })
    }));
    let (host, slot) = host_with_api(vec![queued]).await;
    // The base-p defined in models.json plays the "built-in" provider (override/restore case).
    let fixture = session_fixture_full(
        Vec::new(),
        host,
        FauxProviderOptions::default(),
        Some(
            r#"{"providers":{"base-p":{"name":"Base","baseUrl":"https://base.invalid","api":"openai-completions","apiKey":"sk-base","models":[{"id":"base-1","name":"Base One","reasoning":false,"input":["text"],"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"contextWindow":8192,"maxTokens":1024}]}}}"#,
        ),
        Vec::new(),
    )
    .await;
    let runtime = fixture.session.model_runtime().clone();

    // bind flush: the model is immediately visible.
    assert!(
        runtime.get_model("ext-proxy", "proxy-1").is_some(),
        "queued provider flushed on bind"
    );

    // Runtime registration takes effect immediately (runner.ts:387-393).
    slot_api(&slot)
        .register_provider(
            "ext-proxy-2",
            json!({
                "baseUrl": "https://proxy2.invalid",
                "apiKey": "sk-test",
                "api": "openai-completions",
                "models": [{
                    "id": "proxy-2",
                    "name": "Proxy Two",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 8192,
                    "maxTokens": 1024
                }]
            }),
        )
        .await
        .expect("runtime registration");
    assert!(runtime.get_model("ext-proxy-2", "proxy-2").is_some());

    // unregister: removes a dynamic model (custom-provider.md:190-217).
    slot_api(&slot)
        .unregister_provider("ext-proxy-2")
        .await
        .expect("unregister");
    assert!(runtime.get_model("ext-proxy-2", "proxy-2").is_none());
    assert!(runtime.get_model("ext-proxy", "proxy-1").is_some());

    // Overriding a models.json-defined provider: models fully replaced (types.ts:1437);
    // unregister restores the built-in (custom-provider.md:190-217).
    assert!(runtime.get_model("base-p", "base-1").is_some());
    slot_api(&slot)
        .register_provider(
            "base-p",
            json!({
                "baseUrl": "https://override.invalid",
                "apiKey": "sk-test",
                "api": "openai-completions",
                "models": [{
                    "id": "override-1",
                    "name": "Override",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 8192,
                    "maxTokens": 1024
                }]
            }),
        )
        .await
        .expect("override");
    assert!(runtime.get_model("base-p", "override-1").is_some());
    assert!(
        runtime.get_model("base-p", "base-1").is_none(),
        "extension models replace the provider's existing models"
    );
    slot_api(&slot)
        .unregister_provider("base-p")
        .await
        .expect("unregister base-p");
    assert!(runtime.get_model("base-p", "override-1").is_none());
    assert!(
        runtime.get_model("base-p", "base-1").is_some(),
        "built-in models restored after unregister"
    );
}

// ---------------------------------------------------------------------------
// flags (agent-session-services.ts:81-127 → rpi-side helper)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn w3_flag_values_registered_applied_unknown_errors() {
    let flags_ext = inline_with_flags();
    let host = NativeExtensionHost::new("/w3-cwd");
    let errors = host.load_inline(&[flags_ext]).await;
    assert!(errors.is_empty());

    // Registered: boolean sets true (ignores the given value), string writes the value.
    let diagnostics = rpi::core::agent_session_services::apply_extension_flag_values(
        &host,
        &[
            (
                "verbose".to_owned(),
                rpi::cli::args::UnknownFlagValue::Boolean(true),
            ),
            (
                "output".to_owned(),
                rpi::cli::args::UnknownFlagValue::String("file.json".to_owned()),
            ),
        ],
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(
        host.runtime().get_flag_value("verbose"),
        Some(ext::FlagValue::Boolean(true))
    );
    assert_eq!(
        host.runtime().get_flag_value("output"),
        Some(ext::FlagValue::String("file.json".to_owned()))
    );

    // String flag without a value → error; unregistered → Unknown option(s).
    let diagnostics = rpi::core::agent_session_services::apply_extension_flag_values(
        &host,
        &[
            (
                "output".to_owned(),
                rpi::cli::args::UnknownFlagValue::Boolean(true),
            ),
            (
                "nope".to_owned(),
                rpi::cli::args::UnknownFlagValue::Boolean(true),
            ),
        ],
    );
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages,
        [
            "Extension flag \"--output\" requires a value",
            "Unknown option: --nope"
        ]
    );
}

fn inline_with_flags() -> InlineExtension {
    InlineExtension::Anonymous(Arc::new(|api| {
        api.register_flag(
            "verbose",
            Some("Verbose output".to_owned()),
            ext::FlagType::Boolean,
            None,
        )
        .expect("flag");
        api.register_flag("output", None, ext::FlagType::String, None)
            .expect("flag");
        Box::pin(async { Ok(()) })
    }))
}

// ---------------------------------------------------------------------------
// Overriding built-in tools (the Map.set override order of agent-session.ts:2454-2545)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_extension_tool_overrides_builtin_definition_and_execution() {
    let (host, _slot) = host_with_api(Vec::new()).await;
    let host = host;
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(Arc::new(|api| {
            register_tool(
                &api,
                "read",
                Arc::new(|_req, _ctx| {
                    Box::pin(async {
                        Ok(rpi_agent::types::AgentToolResult {
                            content: vec![rpi_ai::types::ToolResultContent::Text(
                                rpi_ai::types::TextContent {
                                    text: "ext-read-executed".to_owned(),
                                    text_signature: None,
                                },
                            )],
                            ..Default::default()
                        })
                    })
                }),
            );
            Box::pin(async { Ok(()) })
        }))])
        .await;
    assert!(errors.is_empty(), "{errors:?}");

    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;

    // Definition override: getAllTools' read comes from the extension (source not
    // builtin, description replaced).
    let all = fixture.session.get_all_tools();
    let read = all.iter().find(|t| t["name"] == "read").expect("read");
    assert_eq!(read["description"], "read tool");
    assert_eq!(read["sourceInfo"]["source"], "inline");
    // promptSnippet does not inherit the built-in (overridden and no snippet → the
    // prompt contains no built-in fragment).
    assert!(
        !fixture
            .session
            .system_prompt()
            .contains("Read file contents"),
        "builtin snippet must not be inherited by the override"
    );

    // Execution override: the LLM calls read → the extension implementation runs.
    fixture.provider.set_responses(vec![
        tool_call_step("read", json!({"path": "x"})),
        text_step("done"),
    ]);
    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    let result = tool_result_json(&fixture.session);
    assert_eq!(result["content"][0]["text"], "ext-read-executed");
}

// ---------------------------------------------------------------------------
// events bus (cross-extension pub/sub)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn w3_events_bus_cross_extension_pub_sub() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let listener = InlineExtension::Anonymous(Arc::new(move |api| {
        let sink = sink.clone();
        // An unsubscribe handle that is never called keeps the subscription.
        let _unsub = api
            .events()
            .on(
                "my-channel",
                Arc::new(move |data| {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(data);
                }),
            )
            .expect("events.on while active");
        std::mem::forget(_unsub);
        Box::pin(async { Ok(()) })
    }));
    let sender_slot = api_slot();
    let sender = capture_api(sender_slot.clone());

    let host = NativeExtensionHost::new("/w3-cwd");
    let errors = host.load_inline(&[listener, sender]).await;
    assert!(errors.is_empty());

    slot_api(&sender_slot)
        .events()
        .emit("my-channel", json!({"n": 42}))
        .unwrap();
    assert_eq!(
        received
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_slice(),
        &[json!({"n": 42})]
    );
}

// ---------------------------------------------------------------------------
// getCommands order + extension command execution
// （agent-session.ts:2332-2355 / :1267-1294）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_get_commands_orders_extension_first_with_suffixes() {
    let cmd_handler =
        || -> ext::CommandHandlerFn { Arc::new(|_args, _ctx| Box::pin(async { Ok(()) })) };
    // Same-name conflicts come from two extensions (within one extension
    // registerCommand is a Map.set override,
    // loader.ts:254-261）。
    let commands_a = InlineExtension::Anonymous(Arc::new(move |api| {
        api.register_command("dup", Some("first".to_owned()), cmd_handler())
            .expect("cmd");
        Box::pin(async { Ok(()) })
    }));
    let commands_b = InlineExtension::Anonymous(Arc::new(move |api| {
        api.register_command("dup", Some("second".to_owned()), cmd_handler())
            .expect("cmd");
        api.register_command("solo", Some("alone".to_owned()), cmd_handler())
            .expect("cmd");
        Box::pin(async { Ok(()) })
    }));
    let (host, _slot) = host_with_api(vec![commands_a, commands_b]).await;
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;

    let commands = fixture.session.get_commands_info();
    let names: Vec<&str> = commands.iter().filter_map(|c| c["name"].as_str()).collect();
    // Extension commands come first (the :N suffix of runner.ts:595-629).
    assert_eq!(&names[..3], ["dup:1", "dup:2", "solo"]);
    assert_eq!(commands[0]["source"], "extension");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_extension_command_executes_via_prompt() {
    let captured = Arc::new(Mutex::new(None));
    let sink = captured.clone();
    let command_ext = InlineExtension::Anonymous(Arc::new(move |api| {
        let sink = sink.clone();
        api.register_command(
            "mycmd",
            None,
            Arc::new(move |args, _ctx| {
                let sink = sink.clone();
                Box::pin(async move {
                    *sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(args);
                    Ok(())
                })
            }),
        )
        .expect("cmd");
        Box::pin(async { Ok(()) })
    }));
    let (host, _slot) = host_with_api(vec![command_ext]).await;
    // No scripted response: the command path must not trigger an LLM call.
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;

    fixture
        .session
        .prompt(
            "/mycmd alpha beta",
            rpi::core::agent_session::PromptOptions::default(),
        )
        .await
        .expect("prompt");
    assert_eq!(
        captured
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref(),
        Some("alpha beta")
    );
    assert_eq!(fixture.provider.pending_response_count(), 0);
}

// ---------------------------------------------------------------------------
// exec（exec.ts:34-106）
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_exec_runs_command_and_reports_timeout() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let _fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);

    let result = api
        .exec("echo", &["hello".to_owned()], None)
        .await
        .expect("exec");
    assert_eq!(result.stdout.trim(), "hello");
    assert_eq!(result.code, 0);
    assert!(!result.killed);

    let result = api
        .exec(
            "sleep",
            &["5".to_owned()],
            Some(rpi_ext_host::api::ExecOptions {
                timeout: Some(50),
                ..Default::default()
            }),
        )
        .await
        .expect("exec timeout");
    assert!(result.killed);

    // Nonexistent command: code 1 (the exec.ts:98-103 catch branch).
    let result = api
        .exec("definitely-not-a-real-binary", &[], None)
        .await
        .expect("exec missing");
    assert_eq!(result.code, 1);
}

// ---------------------------------------------------------------------------
// V111-04 R2-B17: getAllTools().outputSchema serialization
// ---------------------------------------------------------------------------

/// A tool registered with an `outputSchema` exposes the same JSON schema
/// through `pi.getAllTools()` (agent-session.ts:1465-1476 @ 23b38e60).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_get_all_tools_serializes_output_schema() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let _fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);
    let schema = json!({
        "type": "object",
        "properties": {"ok": {"type": "boolean"}},
        "required": ["ok"]
    });
    api.register_tool(rpi_ext_host::types::ToolDefinition {
        name: "structured".to_owned(),
        label: "structured".to_owned(),
        description: "structured tool".to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_req, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,
        exposure: Default::default(),
        namespace: None,
        annotations: None,
        output_schema: Some(schema.clone()),
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
    })
    .expect("register structured tool");
    let all = api.get_all_tools().expect("getAllTools");
    let tool = all
        .iter()
        .find(|tool| tool["name"] == "structured")
        .expect("registered tool listed");
    assert_eq!(tool["outputSchema"], schema);
    // A tool without an outputSchema serializes it as null.
    register_tool(
        &api,
        "plain",
        Arc::new(|_req, _ctx| Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })),
    );
    let all = api.get_all_tools().expect("getAllTools");
    let plain = all
        .iter()
        .find(|tool| tool["name"] == "plain")
        .expect("plain tool listed");
    assert_eq!(plain["outputSchema"], Value::Null);
}

// ---------------------------------------------------------------------------
// V111-04 R2-B05: pi.appendUsage() (native carrier)
// ---------------------------------------------------------------------------

/// `pi.appendUsage(record)` writes a `SessionEntry::Usage` entry, emits
/// `entry_appended` with the entry and makes the usage visible to
/// `ctx.sessionStats()` (the footer/statusline aggregation source).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_append_usage_writes_entry_emits_event_and_updates_stats() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let collected = events.clone();
    let _unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        collected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(serde_json::to_value(event).expect("event serializes"));
    }));

    let api = slot_api(&slot);
    api.append_usage(rpi_ext_host::types::UsageRecord {
        kind: "subagent".to_owned(),
        provider: "faux".to_owned(),
        model: "faux-1".to_owned(),
        usage: json!({
            "input": 100,
            "output": 20,
            "cacheRead": 0,
            "cacheWrite": 0,
            "totalTokens": 120,
            "cost": {"input": 0.01, "output": 0.02, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.03}
        }),
        note: Some("subagent run".to_owned()),
    })
    .expect("append usage");

    let entry = {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .get_entries()
            .into_iter()
            .find_map(|stored| match stored.known() {
                Some(rpi_agent::session::SessionEntry::Usage(entry)) => Some(entry.clone()),
                _ => None,
            })
            .expect("usage entry persisted")
    };
    assert_eq!(entry.kind, "subagent");
    assert_eq!(entry.provider, "faux");
    assert_eq!(entry.model, "faux-1");
    assert_eq!(entry.usage.input, 100);
    assert_eq!(entry.usage.output, 20);
    assert_eq!(entry.note.as_deref(), Some("subagent run"));

    let appended = events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|event| event["type"] == "entry_appended")
        .cloned()
        .expect("entry_appended event");
    assert_eq!(appended["entry"]["type"], json!("usage"));
    assert_eq!(appended["entry"]["kind"], json!("subagent"));

    let stats = api
        .context()
        .session_stats()
        .expect("session stats")
        .expect("bound stats");
    assert_eq!(stats.tokens.input, 100);
    assert_eq!(stats.tokens.output, 20);
    assert!((stats.cost - 0.03).abs() < 1e-9, "cost: {}", stats.cost);

    // Malformed usage JSON is rejected before touching the session.
    let error = api
        .append_usage(rpi_ext_host::types::UsageRecord {
            kind: "subagent".to_owned(),
            provider: "faux".to_owned(),
            model: "faux-1".to_owned(),
            usage: json!({"input": "not-a-number"}),
            note: None,
        })
        .expect_err("invalid usage rejected");
    assert!(
        matches!(error, rpi_ext_host::error::ExtError::InvalidInput(_)),
        "unexpected error: {error}"
    );
}

// ---------------------------------------------------------------------------
// V111-04 R2-B01: `<model>` section follows model switches
// ---------------------------------------------------------------------------

/// Switching models after the last prompt rebuild must refresh the `<model>`
/// section everywhere: `session.system_prompt()`, `before_agent_start`
/// (`systemPrompt` and `systemPromptOptions.model`), `getSystemPromptOptions()`
/// and the incremental system prompt patch (agent-session.ts:1584-1602,
/// 1864, 1888 @ 23b38e60).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_model_section_follows_model_switch() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let payloads: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = payloads.clone();
    slot_api(&slot)
        .on(
            "before_agent_start",
            Arc::new(move |payload, _ctx| {
                let seen = seen.clone();
                Box::pin(async move {
                    seen.lock().unwrap_or_else(|e| e.into_inner()).push(payload);
                    Ok(Value::Null)
                })
            }),
        )
        .expect("register before_agent_start handler");

    let provider_options = FauxProviderOptions {
        models: Some(vec![
            FauxModelDefinition {
                id: "faux-1".to_owned(),
                name: Some("Faux One".to_owned()),
                reasoning: Some(true),
                input: None,
                input_limits: None,
                cost: None,
                context_window: Some(200_000),
                max_tokens: Some(8192),
                rank: None,
                label: None,
            },
            FauxModelDefinition {
                id: "faux-2".to_owned(),
                name: Some("Faux Two".to_owned()),
                reasoning: Some(true),
                input: None,
                input_limits: None,
                cost: None,
                context_window: Some(200_000),
                max_tokens: Some(8192),
                rank: None,
                label: None,
            },
        ]),
        ..Default::default()
    };
    let fixture = session_fixture(vec![text_step("done")], host, provider_options).await;

    let initial = fixture.session.system_prompt();
    assert!(
        initial.contains(
            "<model>\nYou are powered by the model Faux One (id: faux-1, provider: faux)."
        ),
        "{initial}"
    );

    let target = fixture
        .provider
        .get_model(Some("faux-2"))
        .expect("second model");
    fixture.session.set_model(target).await.expect("set_model");

    let switched = fixture.session.system_prompt();
    assert!(
        switched.contains(
            "<model>\nYou are powered by the model Faux Two (id: faux-2, provider: faux)."
        ),
        "{switched}"
    );
    let options = fixture
        .host
        .runtime()
        .context_actions()
        .expect("context actions bound")
        .get_system_prompt_options();
    assert_eq!(options["model"]["id"], json!("faux-2"), "{options}");
    assert_eq!(options["model"]["name"], json!("Faux Two"), "{options}");
    assert_eq!(options["model"]["provider"], json!("faux"), "{options}");

    fixture
        .session
        .prompt("hi", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let payload = payloads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .first()
        .cloned()
        .expect("before_agent_start payload");
    assert_eq!(
        payload["systemPromptOptions"]["model"]["id"],
        json!("faux-2")
    );
    let system_prompt = payload["systemPrompt"].as_str().unwrap_or_default();
    assert!(
        system_prompt
            .contains("You are powered by the model Faux Two (id: faux-2, provider: faux)."),
        "{system_prompt}"
    );

    // The incremental patch written into the transcript carries the new model section.
    let model_patch = fixture
        .session
        .messages()
        .iter()
        .filter_map(|message| serde_json::to_value(message).ok())
        .filter(|message| message["role"] == "system")
        .filter_map(|message| message["sections"]["model"].as_str().map(str::to_owned))
        .find(|section| section.contains("Faux Two"));
    assert!(
        model_patch.is_some(),
        "transcript system patch should carry the switched <model> section"
    );
}

// ---------------------------------------------------------------------------
// TE28 deliverable 4 — 00-feasibility §7 verification 2
// ---------------------------------------------------------------------------

/// `before_agent_start` handlers may call `setActiveTools`; the same turn's
/// tool list must reflect the change. rpi emits the event during prompt
/// assembly (`agent_session.rs:1841`) before `run_agent_prompt` (`:1885`), and
/// `set_active_tools_by_name` (`:1532`) installs the new list on the agent
/// immediately — this test pins that ordering end to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_before_agent_start_set_active_tools_applies_to_same_turn() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let api = slot_api(&slot);
    let noop = || -> ext::ToolExecuteFn {
        Arc::new(|_req, _ctx| Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) }))
    };
    register_tool(&api, "keeper", noop());
    register_tool(&api, "stripped", noop());
    let handler_api = api.clone();
    api.on(
        "before_agent_start",
        Arc::new(move |_payload, _ctx| {
            let api = handler_api.clone();
            Box::pin(async move {
                api.set_active_tools(vec!["keeper".to_owned()])
                    .expect("set_active_tools inside before_agent_start");
                Ok(Value::Null)
            })
        }),
    )
    .expect("register before_agent_start handler");

    let fixture = session_fixture(
        vec![tool_call_step("stripped", json!({})), text_step("done")],
        host,
        FauxProviderOptions::default(),
    )
    .await;

    fixture
        .session
        .prompt("go", rpi::core::agent_session::PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // The handler ran during prompt assembly; the active set reflects it.
    assert_eq!(
        fixture.session.get_active_tool_names(),
        vec!["keeper".to_owned()],
        "handler's setActiveTools applied"
    );
    // The model still called the stripped tool; the same turn's tool list did
    // not contain it, so the call failed before execution.
    let result = tool_result_json(&fixture.session);
    assert_eq!(result["isError"], json!(true), "{result}");
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Tool stripped not found"), "{result}");
}

// ---------------------------------------------------------------------------
// V16-14: setToolExposures / clearToolExposures (TE43 dependency)
// ---------------------------------------------------------------------------

/// The effective exposure of one registered tool (`ToolInfo.exposure`).
fn tool_exposure(api: &ExtensionApi, name: &str) -> Option<ext::ToolExposure> {
    api.get_all_tools()
        .expect("all tools")
        .into_iter()
        .find(|tool| tool["name"] == name)
        .and_then(|tool| serde_json::from_value(tool["exposure"].clone()).ok())
}

/// V16-14 FR-A: a `hidden` override removes the tool from the active and
/// callable sets, survives a registry rebuild, and `clear` returns the tool
/// to its registered exposure (re-activating it like a new registration).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_set_tool_exposures_hides_until_cleared_and_survives_rebuild() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);

    assert_eq!(tool_exposure(&api, "bash"), Some(ext::ToolExposure::Direct));
    assert!(
        api.get_active_tools()
            .expect("active")
            .contains(&"bash".to_owned())
    );
    assert!(
        fixture
            .session
            .get_callable_tool_names()
            .contains(&"bash".to_owned())
    );
    // The declared prompt carries bash's snippet/guideline while it is
    // exposed (the #9548 declaration surface).
    let prompt_exposed = fixture.session.system_prompt();
    assert!(prompt_exposed.contains("Execute bash commands"));
    assert!(prompt_exposed.contains("- You can inspect RPI_*"));

    let updated = api
        .set_tool_exposures(vec![
            ("bash".to_owned(), ext::ToolExposure::Hidden),
            ("edit".to_owned(), ext::ToolExposure::Hidden),
            ("missing".to_owned(), ext::ToolExposure::Hidden),
        ])
        .expect("set_tool_exposures");
    // Unknown names are ignored; applied names come back in input order.
    assert_eq!(updated, vec!["bash".to_owned(), "edit".to_owned()]);
    assert_eq!(tool_exposure(&api, "bash"), Some(ext::ToolExposure::Hidden));
    assert_eq!(tool_exposure(&api, "edit"), Some(ext::ToolExposure::Hidden));
    assert_eq!(tool_exposure(&api, "read"), Some(ext::ToolExposure::Direct));
    assert!(
        !api.get_active_tools()
            .expect("active")
            .contains(&"bash".to_owned())
    );
    assert!(
        !fixture
            .session
            .get_callable_tool_names()
            .contains(&"bash".to_owned())
    );
    // The prompt declaration converges too: bash's snippet and guideline
    // leave the rebuilt system prompt while hidden.
    let prompt_hidden = fixture.session.system_prompt();
    assert!(!prompt_hidden.contains("Execute bash commands"));
    assert!(!prompt_hidden.contains("- You can inspect RPI_*"));

    // Idempotent re-set of the same value: the name is reported again and
    // the effective state is unchanged.
    let again = api
        .set_tool_exposures(vec![("bash".to_owned(), ext::ToolExposure::Hidden)])
        .expect("re-set");
    assert_eq!(again, vec!["bash".to_owned()]);
    assert_eq!(tool_exposure(&api, "bash"), Some(ext::ToolExposure::Hidden));

    // The override survives a registry rebuild (registerTool triggers
    // refreshTools -> refresh_tool_registry).
    register_tool(
        &api,
        "v16_14_probe",
        Arc::new(|_req, _ctx| Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })),
    );
    assert_eq!(tool_exposure(&api, "bash"), Some(ext::ToolExposure::Hidden));
    assert_eq!(
        tool_exposure(&api, "v16_14_probe"),
        Some(ext::ToolExposure::Direct)
    );

    let cleared = api
        .clear_tool_exposures(vec![
            "bash".to_owned(),
            "edit".to_owned(),
            "read".to_owned(),
        ])
        .expect("clear_tool_exposures");
    // Only overridden names report as cleared.
    assert_eq!(cleared, vec!["bash".to_owned(), "edit".to_owned()]);
    assert_eq!(tool_exposure(&api, "bash"), Some(ext::ToolExposure::Direct));
    assert_eq!(tool_exposure(&api, "edit"), Some(ext::ToolExposure::Direct));
    assert!(
        api.get_active_tools()
            .expect("active")
            .contains(&"bash".to_owned())
    );
    assert!(
        fixture
            .session
            .get_callable_tool_names()
            .contains(&"bash".to_owned())
    );
    // clear restored the declared prompt surface (snippet + guideline).
    let prompt_restored = fixture.session.system_prompt();
    assert!(prompt_restored.contains("Execute bash commands"));
    assert!(prompt_restored.contains("- You can inspect RPI_*"));

    // Empty calls are no-ops (no overrides written, nothing to clear).
    assert!(
        api.set_tool_exposures(Vec::new())
            .expect("empty set")
            .is_empty()
    );
    assert!(
        api.clear_tool_exposures(Vec::new())
            .expect("empty clear")
            .is_empty()
    );
}

/// V16-14 FR-A R4: `prepareLoadout` hooks read the effective (overridden)
/// exposures through `ToolLoadout.exposures` (the V16-06 foundation surface
/// TE43's boundary consumes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_exposure_override_reaches_the_loadout_hook() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let _fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);

    type Snapshot = std::collections::HashMap<String, ext::ToolExposure>;
    let seen: Arc<Mutex<Vec<Snapshot>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    api.register_tool(ext::ToolDefinition {
        name: "v16_14_hook".to_owned(),
        label: "hook".to_owned(),
        description: "records the loadout exposures".to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        output_schema: None,
        exposure: ext::ToolExposure::Direct,
        namespace: None,
        annotations: None,
        default_active: None,
        prepare_loadout: Some(Arc::new(
            move |loadout: &ext::ToolLoadout| -> Result<Option<ext::ToolLoadoutChanges>, String> {
                recorder
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(loadout.exposures.clone());
                Ok(None)
            },
        )),
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_req, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,
        reaches_tools: None,
    })
    .expect("register hook tool");

    api.set_tool_exposures(vec![
        ("bash".to_owned(), ext::ToolExposure::Hidden),
        ("edit".to_owned(), ext::ToolExposure::ModelOnly),
    ])
    .expect("set_tool_exposures");

    let last = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last()
        .cloned()
        .expect("the hook ran during the rebuild");
    assert_eq!(last.get("bash"), Some(&ext::ToolExposure::Hidden));
    assert_eq!(last.get("edit"), Some(&ext::ToolExposure::ModelOnly));
    assert_eq!(last.get("read"), Some(&ext::ToolExposure::Direct));

    // Empty set/clear calls answer without a registry rebuild: the loadout
    // hook (which runs on every rebuild) must not observe another pass.
    let runs_after_set = seen.lock().unwrap_or_else(|e| e.into_inner()).len();
    assert!(
        api.set_tool_exposures(Vec::new())
            .expect("empty set")
            .is_empty()
    );
    assert!(
        api.clear_tool_exposures(Vec::new())
            .expect("empty clear")
            .is_empty()
    );
    assert_eq!(
        seen.lock().unwrap_or_else(|e| e.into_inner()).len(),
        runs_after_set,
        "empty calls must not rebuild"
    );
}

/// V16-14 FR-E: the exposure override feeds the `tool_search` discovery face
/// — a `deferred` tool is discoverable/loadable while exposed, and invisible
/// to `search_and_load` once overridden to `hidden`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_hidden_tools_are_invisible_to_tool_search() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let _fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);

    api.register_tool(ext::ToolDefinition {
        name: "v16_14_searchprobe".to_owned(),
        label: "searchprobe".to_owned(),
        description: "v16_14 searchprobe discovery".to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        output_schema: None,
        exposure: ext::ToolExposure::Deferred,
        namespace: None,
        annotations: None,
        default_active: None,
        prepare_loadout: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_req, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,
        reaches_tools: None,
    })
    .expect("register deferred probe");

    let found = rpi::extensions::tool_search::search_and_load(&api, "searchprobe", 8);
    assert_eq!(
        found
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["v16_14_searchprobe"]
    );

    api.set_tool_exposures(vec![(
        "v16_14_searchprobe".to_owned(),
        ext::ToolExposure::Hidden,
    )])
    .expect("hide the probe");
    assert_eq!(
        tool_exposure(&api, "v16_14_searchprobe"),
        Some(ext::ToolExposure::Hidden)
    );
    assert!(
        rpi::extensions::tool_search::search_and_load(&api, "searchprobe", 8).is_empty(),
        "hidden tools must be invisible to tool_search"
    );
}

/// R2-K05: `tool_search` uses the shared `rpi_codemode::discovery::search_catalog`
/// ranker and filters tools whose MCP input schema is not declarable (parameter
/// names providers reject, such as `$vectorSearch`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_tool_search_filters_undeclarable_mcp_tools() {
    let (host, slot) = host_with_api(Vec::new()).await;
    let _fixture = session_fixture(Vec::new(), host, FauxProviderOptions::default()).await;
    let api = slot_api(&slot);
    let deferred = |name: &str, description: &str, parameters: Value| ext::ToolDefinition {
        name: name.to_owned(),
        label: name.to_owned(),
        description: description.to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters,
        constrained_sampling: None,
        output_schema: None,
        exposure: ext::ToolExposure::Deferred,
        namespace: None,
        annotations: None,
        default_active: None,
        prepare_loadout: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_req, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,
        reaches_tools: None,
    };
    api.register_tool(deferred(
        "v111_undeclarable",
        "hidden vector search tool",
        json!({
            "type": "object",
            "properties": { "$vectorSearch": { "type": "object" } }
        }),
    ))
    .expect("register undeclarable");
    api.register_tool(deferred(
        "v111_declarable",
        "visible vector search tool",
        json!({
            "type": "object",
            "properties": { "query": { "type": "string" } }
        }),
    ))
    .expect("register declarable");

    assert!(
        rpi::extensions::tool_search::search_and_load(&api, "hidden", 8).is_empty(),
        "a tool with provider-rejected parameter names must not be loaded"
    );
    let found = rpi::extensions::tool_search::search_and_load(&api, "visible", 8);
    assert_eq!(
        found
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["v111_declarable"]
    );
}
