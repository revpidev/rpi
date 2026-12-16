//! `AgentSession` unit tests: prompt lifecycle event ordering,
//! queue_update, auto-retry, and bash-result staging during streaming with
//! the flush before the next prompt.
//!
//! Complements the full-stack contract tests in `rpc_mode_test.rs`: here the
//! `AgentSession` is driven directly (assembled via `create_agent_session` +
//! scripted FauxProvider responses) without the RPC wire protocol.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use rpi::core::agent_session::{AgentSession, AgentSessionEvent, PromptOptions};
use rpi::core::agent_session_services::{
    CreateAgentSessionServicesOptions, create_agent_session_services,
};
use rpi::core::model_runtime::{CreateModelRuntimeOptions, ModelsPathInput};
use rpi::core::session_manager::{NewSessionOptions, SessionManager};
use rpi_agent::messages::AgentMessage;
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxModelDefinition, FauxProvider, FauxProviderOptions,
    FauxResponseStep, faux_assistant_message, faux_text, faux_tool_call,
};

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpi-agent-session-test-{}-{nanos}-{id}",
            std::process::id()
        ));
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

fn assistant(text: &str) -> FauxResponseStep {
    faux_assistant_message(text, FauxAssistantOptions::default()).into()
}

fn error_step(error_message: &str) -> FauxResponseStep {
    faux_assistant_message(
        "",
        FauxAssistantOptions {
            stop_reason: Some(rpi_ai::types::StopReason::Error),
            error_message: Some(error_message.to_owned()),
            ..Default::default()
        },
    )
    .into()
}

struct SessionFixture {
    session: AgentSession,
    provider: Arc<FauxProvider>,
    ai_provider: Arc<FauxAiProvider>,
    events: Arc<Mutex<Vec<AgentSessionEvent>>>,
    agent_dir: std::path::PathBuf,
    services: Option<rpi::core::agent_session_services::AgentSessionServices>,
    _tmp: TempDir,
}

impl SessionFixture {
    fn event_types(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|event| {
                serde_json::to_value(event)
                    .expect("event serializes")
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            })
            .collect()
    }

    fn events_of_type(&self, event_type: &str) -> Vec<AgentSessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|event| {
                serde_json::to_value(event)
                    .expect("event serializes")
                    .get("type")
                    .and_then(Value::as_str)
                    == Some(event_type)
            })
            .cloned()
            .collect()
    }
}

/// Which `CreateAgentSessionOptions.model` a fixture passes.
enum FixtureModel {
    /// The faux provider's default model (most existing fixtures).
    ProviderDefault,
    /// No model: resolve from settings / first available (`sdk.rs:295-328`).
    Resolved,
    /// An exact model instance (for example one carrying a `thinkingLevelMap`).
    Explicit(Box<rpi_ai::types::Model>),
}

struct FixtureConfig<'a> {
    responses: Vec<FauxResponseStep>,
    provider_options: FauxProviderOptions,
    settings_json: Option<&'a str>,
    tools: Option<Vec<String>>,
    no_tools: Option<rpi::sdk::NoTools>,
    model: FixtureModel,
    thinking_level: Option<rpi_agent::types::ThinkingLevel>,
    session_manager: Option<Arc<Mutex<SessionManager>>>,
}

impl<'a> FixtureConfig<'a> {
    fn new(
        responses: Vec<FauxResponseStep>,
        provider_options: FauxProviderOptions,
        settings_json: Option<&'a str>,
    ) -> Self {
        FixtureConfig {
            responses,
            provider_options,
            settings_json,
            tools: None,
            no_tools: None,
            model: FixtureModel::ProviderDefault,
            thinking_level: None,
            session_manager: None,
        }
    }
}

async fn session_fixture(
    responses: Vec<FauxResponseStep>,
    provider_options: FauxProviderOptions,
    settings_json: Option<&str>,
) -> SessionFixture {
    session_fixture_full(FixtureConfig::new(
        responses,
        provider_options,
        settings_json,
    ))
    .await
}

/// [`session_fixture`] plus the `--tools` / `--no-tools` CLI override inputs
/// (V16-13 FR-C R4).
async fn session_fixture_cli(
    responses: Vec<FauxResponseStep>,
    provider_options: FauxProviderOptions,
    settings_json: Option<&str>,
    tools: Option<Vec<String>>,
    no_tools: Option<rpi::sdk::NoTools>,
) -> SessionFixture {
    session_fixture_full(FixtureConfig {
        tools,
        no_tools,
        ..FixtureConfig::new(responses, provider_options, settings_json)
    })
    .await
}

async fn session_fixture_full(config: FixtureConfig<'_>) -> SessionFixture {
    let FixtureConfig {
        responses,
        provider_options,
        settings_json,
        tools,
        no_tools,
        model,
        thinking_level,
        session_manager,
    } = config;
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    if let Some(settings) = settings_json {
        std::fs::write(agent_dir.join("settings.json"), settings).expect("write settings");
    }

    let mut options = provider_options;
    if options.models.is_none() {
        options.models = Some(vec![FauxModelDefinition {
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
        }]);
    }
    let provider = FauxProvider::new(options);
    provider.set_responses(responses);
    let model = match model {
        FixtureModel::ProviderDefault => Some(provider.get_model(None).expect("faux model")),
        FixtureModel::Resolved => None,
        FixtureModel::Explicit(model) => Some(*model),
    };

    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(CreateModelRuntimeOptions {
        credentials: None,
        auth_path: Some(agent_dir.join("auth.json")),
        models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
        ..Default::default()
    })
    .await;
    let ai_provider = Arc::new(FauxAiProvider::new(provider.clone()));
    model_runtime
        .register_native_provider(ai_provider.clone())
        .await
        .expect("register faux provider");

    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: Some(model_runtime.clone()),
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("services");

    let session_manager = session_manager.unwrap_or_else(|| {
        Arc::new(Mutex::new(
            SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
                .expect("in-memory session"),
        ))
    });
    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir.clone()),
        model_runtime: Some(model_runtime),
        model,
        thinking_level,
        services: Some(services),
        session_manager: Some(session_manager),
        tools,
        no_tools,
        ..Default::default()
    })
    .await
    .expect("create session");

    let events: Arc<Mutex<Vec<AgentSessionEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let collector = events.clone();
    let _unsubscribe = created.session.subscribe(Arc::new(move |event| {
        collector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }));
    // The subscription stays alive for the whole test: the unsubscribe handle leaks
    // until the fixture's lifetime ends.
    std::mem::forget(_unsubscribe);

    SessionFixture {
        session: created.session,
        provider,
        ai_provider,
        events,
        agent_dir,
        services: created.services,
        _tmp: tmp,
    }
}

// ---------------------------------------------------------------------------
// thinking level → provider request (sdk.rs stream_simple wiring regression)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thinking_level_reaches_provider_stream_and_lands_in_transcript() {
    // Regression: upstream routes the agent path through `streamSimple`
    // (sdk.ts:36/312) so `reasoning` reaches the adapters' thinking mapping;
    // rpi's pinned `StreamFn` shape (design §4.4) carries plain
    // `StreamOptions`, so sdk.rs converts `StreamOptions.reasoning` →
    // `SimpleStreamOptions.reasoning` at the `stream_simple` boundary. Before
    // the fix the agent path used plain `stream`, whose adapter impls drop
    // `reasoning` (design §3.3 maps it only in `stream_simple`), so sessions
    // recorded no thinking blocks even with a non-off thinking level.
    let thinking_response = || {
        faux_assistant_message(
            vec![
                rpi_ai::types::AssistantContent::Thinking(rpi_ai::types::ThinkingContent {
                    thinking: "hmm".to_owned(),
                    thinking_signature: Some("sig-1".to_owned()),
                    redacted: None,
                }),
                rpi_ai::types::AssistantContent::Text(rpi_ai::types::TextContent {
                    text: "hi there".to_owned(),
                    text_signature: None,
                }),
            ],
            FauxAssistantOptions::default(),
        )
        .into()
    };
    let fixture = session_fixture(
        vec![thinking_response(), thinking_response()],
        FauxProviderOptions::default(),
        None,
    )
    .await;

    // Default level (model_resolver::DEFAULT_THINKING_LEVEL = Medium) → the request
    // carries Some(Medium): before the fix the plain stream dropped reasoning, so this
    // always received
    // None。
    fixture
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    assert_eq!(
        fixture
            .ai_provider
            .reasoning_seen()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied()
            .flatten(),
        Some(rpi_ai::types::ThinkingLevel::Medium)
    );

    // set_thinking_level(High) → the next request carries Some(High), and the thinking
    // block lands in the session messages (visible to the persistence/display pipeline).
    fixture
        .session
        .set_thinking_level(rpi_agent::types::ThinkingLevel::High);
    fixture
        .session
        .prompt("think hard", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    assert_eq!(
        fixture
            .ai_provider
            .reasoning_seen()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied()
            .flatten(),
        Some(rpi_ai::types::ThinkingLevel::High)
    );

    let messages = fixture.session.messages();
    let last_assistant = messages
        .iter()
        .rev()
        .find_map(|m| match m {
            AgentMessage::Assistant(assistant) => Some(assistant),
            _ => None,
        })
        .expect("assistant message");
    assert!(last_assistant.content.iter().any(|block| matches!(
        block,
        rpi_ai::types::AssistantContent::Thinking(thinking) if thinking.thinking == "hmm"
    )));
}

// ---------------------------------------------------------------------------
// prompt lifecycle: event order + messages + session persistence
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_lifecycle_events_and_persistence() {
    let fixture = session_fixture(
        vec![assistant("hi there")],
        FauxProviderOptions::default(),
        None,
    )
    .await;

    fixture
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    // Event order: agent_start first, agent_settled last, with turn/message surface in between.
    let types = fixture.event_types();
    assert_eq!(types.first().map(String::as_str), Some("agent_start"));
    assert_eq!(types.last().map(String::as_str), Some("agent_settled"));
    for expected in [
        "turn_start",
        "message_start",
        "message_update",
        "message_end",
        "turn_end",
        "agent_end",
    ] {
        assert!(
            types.iter().any(|t| t == expected),
            "missing {expected} in {types:?}"
        );
    }

    // agent_end carries willRetry:false (rpc.md §agent_end).
    let agent_end = fixture.events_of_type("agent_end");
    assert_eq!(agent_end.len(), 1);
    let value = serde_json::to_value(&agent_end[0]).expect("serialize");
    assert_eq!(value["willRetry"], false);
    // #9548: the run's messages include the leading system declaration.
    assert_eq!(value["messages"].as_array().expect("messages").len(), 3);

    // Message state: system + user + assistant.
    let messages = fixture.session.messages();
    assert_eq!(messages.len(), 3);
    assert!(matches!(messages[0], AgentMessage::System(_)));
    assert!(matches!(messages[1], AgentMessage::User(_)));
    assert!(matches!(messages[2], AgentMessage::Assistant(_)));
    assert_eq!(
        fixture.session.get_last_assistant_text().as_deref(),
        Some("hi there")
    );

    // Session persistence (message_end writes the session before forwarding to
    // listeners, agent-session.ts:752).
    let entries = {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager.get_entries()
    };
    let message_entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.type_tag() == "message")
        .collect();
    // #9548: +1 — the first request's leading system message (full-sections
    // prompt declaration) persists alongside user + assistant.
    assert_eq!(message_entries.len(), 3);
    assert!(entries.iter().any(|entry| {
        matches!(
            entry.known(),
            Some(rpi_agent::session::SessionEntry::Message(m)) if matches!(m.message, AgentMessage::System(_))
        )
    }));
    assert_eq!(fixture.provider.call_count(), 1);
}

// ---------------------------------------------------------------------------
// #9548 red lines: transcript-carried prompt/tool declarations
// (system-prompt-updates.test.ts port)
// ---------------------------------------------------------------------------

/// `declares the prompt and tools once and reuses them across resume`
/// (system-prompt-updates.test.ts:35-58): the leading system declaration
/// is written exactly once; the second request reuses it (no re-declare,
/// no patch — desired sections equal the replayed ones).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn system_declaration_written_once_and_reused_across_prompts() {
    let fixture = session_fixture(
        vec![assistant("first"), assistant("second")],
        FauxProviderOptions::default(),
        None,
    )
    .await;

    fixture
        .session
        .prompt("one", PromptOptions::default())
        .await
        .expect("first prompt");
    fixture.session.wait_for_idle().await;
    fixture
        .session
        .prompt("two", PromptOptions::default())
        .await
        .expect("second prompt");
    fixture.session.wait_for_idle().await;

    let entries = {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager.get_entries()
    };
    let system_entries: Vec<_> = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.known(),
                Some(rpi_agent::session::SessionEntry::Message(m))
                    if matches!(m.message, AgentMessage::System(_))
            )
        })
        .collect();
    assert_eq!(system_entries.len(), 1, "exactly one system declaration");

    let messages = fixture.session.messages();
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| match message {
            AgentMessage::System(_) => "system",
            AgentMessage::User(_) => "user",
            AgentMessage::Assistant(_) => "assistant",
            AgentMessage::ToolResult(_) => "toolResult",
            _ => "other",
        })
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "user", "assistant"]);

    let AgentMessage::System(head) = &messages[0] else {
        panic!("head is the system declaration");
    };
    // rpi has no bundled docs: preamble, tools, rules, model, cwd.
    let section_names: Vec<&str> = head.iter_sections().map(|(name, _)| name).collect();
    assert_eq!(
        section_names,
        ["preamble", "tools", "rules", "model", "cwd"]
    );
    assert!(matches!(
        &head.content,
        rpi_ai::types::SystemContent::Text(text) if text.is_empty()
    ));
    assert_eq!(
        head.tools_added.as_ref().map(|tools| tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()),
        Some(vec![
            "read".to_owned(),
            "bash".to_owned(),
            "edit".to_owned(),
            "write".to_owned(),
        ])
    );
    // The replayed declaration renders exactly the session's prompt view.
    let rendered = rpi_ai::utils::text::get_system_message_text(head);
    assert_eq!(rendered, fixture.session.system_prompt());
}

/// `opens a transcript without a system message and declares the prompt on
/// the first request` (system-prompt-updates.test.ts:60-81, V15-06 FR-A R2
/// red line): nothing is synthesized or persisted while idle; the first
/// request backfills the leading system declaration as a later system
/// message and the old prefix stays untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_session_without_system_entries_backfills_on_first_request() {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(FauxProviderOptions::default());
    provider.set_responses(vec![assistant("hello back")]);
    let model = provider.get_model(None).expect("faux model");
    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(CreateModelRuntimeOptions {
        credentials: None,
        auth_path: Some(agent_dir.join("auth.json")),
        models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
        ..Default::default()
    })
    .await;
    model_runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider.clone())))
        .await
        .expect("register faux provider");
    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: Some(model_runtime.clone()),
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("services");

    // A pre-#9548 transcript: only a user message, no system entry.
    let mut session_manager = SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
        .expect("in-memory session");
    session_manager
        .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
            role: rpi_ai::types::UserRole::User,
            content: rpi_ai::types::UserContent::Text("existing".to_owned()),
            timestamp: 1,
        }))
        .expect("append old user message");
    let session_manager = Arc::new(Mutex::new(session_manager));

    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd),
        agent_dir: Some(agent_dir),
        model_runtime: Some(model_runtime),
        model: Some(model),
        services: Some(services),
        session_manager: Some(session_manager),
        ..Default::default()
    })
    .await
    .expect("create session from old transcript");

    // Nothing is synthesized or persisted until a request needs it.
    assert_eq!(created.session.messages().len(), 1);
    assert!(matches!(
        &created.session.messages()[0],
        AgentMessage::User(_)
    ));
    let context_roles: Vec<&str> = created
        .session
        .session_manager()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .build_session_context()
        .messages
        .iter()
        .map(|message| match message {
            AgentMessage::System(_) => "system",
            AgentMessage::User(_) => "user",
            _ => "other",
        })
        .collect();
    assert_eq!(context_roles, ["user"]);
    {
        let manager = created.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let system_count = manager
            .get_entries()
            .iter()
            .filter(|entry| {
                matches!(
                    entry.known(),
                    Some(rpi_agent::session::SessionEntry::Message(m))
                        if matches!(m.message, AgentMessage::System(_))
                )
            })
            .count();
        assert_eq!(system_count, 0, "no synthesized system entry while idle");
    }

    // The first request backfills the leading declaration as a LATER system
    // message (FR-A R2): [user(existing), system, user(hello), assistant].
    created
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    created.session.wait_for_idle().await;

    let messages = created.session.messages();
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| match message {
            AgentMessage::System(_) => "system",
            AgentMessage::User(_) => "user",
            AgentMessage::Assistant(_) => "assistant",
            _ => "other",
        })
        .collect();
    assert_eq!(roles, ["user", "system", "user", "assistant"]);
    // The backfilled declaration carries the full sections + tool set.
    let AgentMessage::System(declaration) = &messages[1] else {
        panic!("backfilled system declaration");
    };
    assert_eq!(
        declaration
            .iter_sections()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        ["preamble", "tools", "rules", "model", "cwd"]
    );
    assert!(
        declaration
            .tools_added
            .as_ref()
            .is_some_and(|tools| tools.len() == 4)
    );
}

/// 6f2f164ab (agent-session.ts:1817-1848): a resumed session using the
/// default tool selection restores the transcript-declared loadout — a
/// previous run's `setActiveTools` state survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn constructor_restores_transcript_declared_tools_for_default_selection() {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(FauxProviderOptions::default());
    provider.set_responses(vec![assistant("hello back")]);
    let model = provider.get_model(None).expect("faux model");
    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(CreateModelRuntimeOptions {
        credentials: None,
        auth_path: Some(agent_dir.join("auth.json")),
        models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
        ..Default::default()
    })
    .await;
    model_runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider.clone())))
        .await
        .expect("register faux provider");
    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: Some(model_runtime.clone()),
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("services");

    // A resumed transcript whose leading declaration activates `grep` on top
    // of the default four.
    let tool = |name: &str| -> rpi_ai::types::Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "description": format!("{name} tool"),
            "parameters": {"type": "object", "properties": {}}
        }))
        .expect("tool")
    };
    let mut session_manager = SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
        .expect("in-memory session");
    session_manager
        .append_message(AgentMessage::System(rpi_ai::types::SystemMessage {
            role: Default::default(),
            content: rpi_ai::types::SystemContent::Text("prompt".to_owned()),
            sections: None,
            tools_added: Some(vec![
                tool("read"),
                tool("bash"),
                tool("edit"),
                tool("write"),
                tool("grep"),
            ]),
            tools_removed: None,
            timestamp: 1,
        }))
        .expect("append declaration");

    let mut agent_options = rpi_agent::AgentOptions::new(provider.stream_fn());
    agent_options.initial_state.model = Some(model);
    let session = AgentSession::new(rpi::core::agent_session::AgentSessionConfig {
        agent: Arc::new(rpi_agent::agent::Agent::new(agent_options)),
        session_manager: Arc::new(Mutex::new(session_manager)),
        cwd: cwd.to_string_lossy().into_owned(),
        scoped_models: Vec::new(),
        resource_loader: services.resource_loader.clone(),
        custom_tools: Vec::new(),
        model_runtime,
        initial_active_tool_names: None,
        uses_default_tools: true,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_runner_ref: rpi::core::extensions::new_extension_runner_ref(Arc::new(
            rpi::core::extensions::NoopExtensionRunner::default(),
        )),
        session_start_event: rpi::core::extensions::SessionStartEvent {
            reason: rpi::core::extensions::SessionStartReason::Resume,
            previous_session_file: None,
        },
        cache_warmer: None,
        http_dispatcher: None,
    });

    let mut active = session.get_active_tool_names();
    active.sort();
    assert_eq!(active, vec!["bash", "edit", "grep", "read", "write"]);
}

// ---------------------------------------------------------------------------
// queue_update: steer/follow_up enqueue, consumption, and counting
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_update_lifecycle() {
    let fixture = session_fixture(
        vec![
            assistant("streaming turn held open by gate"),
            assistant("steered answer"),
            assistant("follow up answer"),
        ],
        FauxProviderOptions::default(),
        None,
    )
    .await;

    // Hold the background prompt open deterministically after its content start;
    // steer + follow_up enqueue mid-stream with zero wall-clock throttling.
    let gate = Arc::new(tokio::sync::Notify::new());
    fixture.provider.hold_after_content_start(gate.clone());
    let session = fixture.session.clone();
    let prompt_task =
        tokio::spawn(async move { session.prompt("start", Default::default()).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !fixture.session.is_streaming() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(fixture.session.is_streaming());

    fixture
        .session
        .steer(
            "steer note",
            None,
            rpi::core::extensions::InputSource::Interactive,
        )
        .await
        .expect("steer");
    fixture
        .session
        .follow_up(
            "later",
            None,
            rpi::core::extensions::InputSource::Interactive,
        )
        .await
        .expect("follow_up");

    assert_eq!(fixture.session.get_steering_messages(), vec!["steer note"]);
    assert_eq!(fixture.session.get_follow_up_messages(), vec!["later"]);
    assert_eq!(fixture.session.pending_message_count(), 2);

    // queue_update event content (enqueued in order).
    let queue_updates: Vec<Value> = fixture
        .events_of_type("queue_update")
        .iter()
        .map(|e| serde_json::to_value(e).expect("serialize"))
        .collect();
    assert!(
        queue_updates
            .iter()
            .any(|q| q["steering"] == serde_json::json!(["steer note"])
                && q["followUp"] == serde_json::json!([])),
        "queue updates: {queue_updates:?}"
    );
    assert!(
        queue_updates
            .iter()
            .any(|q| q["steering"] == serde_json::json!(["steer note"])
                && q["followUp"] == serde_json::json!(["later"])),
        "queue updates: {queue_updates:?}"
    );

    gate.notify_one();
    prompt_task.await.expect("prompt task").expect("prompt");
    fixture.session.wait_for_idle().await;

    // All consumed; messages include the steering and follow-up user messages.
    assert_eq!(fixture.session.pending_message_count(), 0);
    let texts: Vec<String> = fixture
        .session
        .messages()
        .iter()
        .filter_map(|m| match m {
            AgentMessage::User(user) => {
                Some(rpi_ai::utils::text::content_text_user(&user.content, ""))
            }
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["start", "steer note", "later"]);
}

// ---------------------------------------------------------------------------
// auto-retry: transient error → auto_retry_start/end → success
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_retry_recovers_from_transient_error() {
    let fixture = session_fixture(
        vec![error_step("429 too many requests"), assistant("recovered")],
        FauxProviderOptions::default(),
        Some(r#"{"retry": {"baseDelayMs": 10}}"#),
    )
    .await;

    fixture
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let retry_start = fixture.events_of_type("auto_retry_start");
    assert_eq!(retry_start.len(), 1);
    let start = serde_json::to_value(&retry_start[0]).expect("serialize");
    assert_eq!(start["attempt"], 1);
    assert_eq!(start["maxAttempts"], 3);
    assert!(start["delayMs"].as_u64().is_some());
    assert!(
        start["errorMessage"]
            .as_str()
            .expect("errorMessage")
            .contains("429")
    );

    let retry_end = fixture.events_of_type("auto_retry_end");
    assert_eq!(retry_end.len(), 1);
    let end = serde_json::to_value(&retry_end[0]).expect("serialize");
    assert_eq!(end["success"], true);
    assert_eq!(end["attempt"], 1);

    assert_eq!(
        fixture.session.get_last_assistant_text().as_deref(),
        Some("recovered")
    );
    assert_eq!(fixture.provider.call_count(), 2);
}

/// Final failure after auto-retry is exhausted: auto_retry_end success:false + finalError.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_retry_exhausted_reports_final_error() {
    let fixture = session_fixture(
        vec![
            error_step("429 too many requests"),
            error_step("429 too many requests"),
            error_step("429 too many requests"),
            error_step("429 too many requests"),
        ],
        FauxProviderOptions::default(),
        Some(r#"{"retry": {"baseDelayMs": 10}}"#),
    )
    .await;

    fixture
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let retry_end = fixture.events_of_type("auto_retry_end");
    assert_eq!(retry_end.len(), 1);
    let end = serde_json::to_value(&retry_end[0]).expect("serialize");
    assert_eq!(end["success"], false);
    assert_eq!(end["attempt"], 3);
    assert!(
        end["finalError"]
            .as_str()
            .expect("finalError")
            .contains("429")
    );
    assert_eq!(fixture.provider.call_count(), 4);
}

/// #9777 (de2de549b "finalizes retry state when abort is requested after a
/// retry attempt fails"): an abort landing at the second failed attempt
/// must reset the stale retry counter, suppress `willRetry` on `agent_end`,
/// and emit a terminal `auto_retry_end { "Retry cancelled" }`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_after_retry_attempt_finalizes_retry_state_9777() {
    let fixture = session_fixture(
        vec![
            error_step("overloaded_error"),
            error_step("overloaded_error"),
        ],
        FauxProviderOptions::default(),
        Some(r#"{"retry": {"enabled": true, "maxRetries": 3, "baseDelayMs": 0}}"#),
    )
    .await;

    let session = fixture.session.clone();
    let error_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counter = error_count.clone();
    let _unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(agent_event) = &event
            && let rpi_agent::types::AgentEvent::MessageEnd { message } = agent_event.as_ref()
        {
            match message {
                AgentMessage::Assistant(a)
                    if a.stop_reason == rpi_ai::types::StopReason::Error
                        && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 2 =>
                {
                    // Sync prefix of `abort()` so the flag lands before
                    // the next `handle_post_agent_run` decision.
                    session.request_abort();
                }
                _ => {}
            }
        }
    }));

    fixture
        .session
        .prompt("test", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    assert_eq!(
        fixture.session.retry_attempt(),
        0,
        "stale retry state cleared"
    );
    let agent_ends = fixture.events_of_type("agent_end");
    let last_end = serde_json::to_value(agent_ends.last().expect("agent_end")).expect("serialize");
    assert_eq!(last_end["willRetry"], false, "abort suppresses willRetry");

    let retry_end = fixture.events_of_type("auto_retry_end");
    let end = serde_json::to_value(retry_end.last().expect("auto_retry_end")).expect("serialize");
    assert_eq!(end["success"], false);
    assert_eq!(end["attempt"], 1);
    assert_eq!(end["finalError"], "Retry cancelled");
    assert_eq!(fixture.provider.call_count(), 2);
}

/// #9340 (de2de549b "does not start post-run auto-compaction after abort"):
/// an abort requested at the assistant `message_end` must stop the post-run
/// continuation before `_checkCompaction` — no `compaction_start` at all,
/// even though the threshold would otherwise fire.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_prevents_post_run_auto_compaction_9340() {
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 7000, "keepRecentTokens": 16 },
        "retry": { "enabled": false }
    }"#;
    let provider_options = FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(8192),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    };
    let fixture = session_fixture(
        vec![error_step("Synthetic network failure")],
        provider_options,
        Some(settings),
    )
    .await;

    let session = fixture.session.clone();
    let _unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(agent_event) = &event
            && let rpi_agent::types::AgentEvent::MessageEnd { message } = agent_event.as_ref()
        {
            match message {
                AgentMessage::Assistant(a) if a.stop_reason == rpi_ai::types::StopReason::Error => {
                    session.request_abort();
                }
                _ => {}
            }
        }
    }));

    fixture
        .session
        .prompt(&"z".repeat(1000), PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let types = flattened_event_types(&fixture);
    assert!(
        !types.iter().any(|t| t == "compaction:compaction_start"),
        "no compaction may start after an abort-requested run end: {types:?}"
    );
}

/// #9340 second gate (agent-session.ts:1239-1241): an abort that lands while
/// `_prepareRetry` is sleeping (the default 2 s backoff, 3 s here) must also
/// stop the post-run continuation before `_checkCompaction`. The first gate
/// already ran before the sleep; `_prepareRetry` returning false used to fall
/// through straight into compaction, running a billable summarization after
/// the user aborted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_during_retry_backoff_prevents_post_run_compaction_9340() {
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 50, "keepRecentTokens": 1 },
        "retry": { "enabled": true, "maxRetries": 3, "baseDelayMs": 3000 }
    }"#;
    let provider_options = FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(200),
            max_tokens: Some(50),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    };
    let fixture = session_fixture(
        vec![error_step("overloaded_error")],
        provider_options,
        Some(settings),
    )
    .await;

    // Seed compactable history with real usage (upstream 9340 fixture:
    // user + assistant with usage.input=100): the threshold estimate must
    // actually cross `contextWindow - reserveTokens`, otherwise the assertion
    // below would be vacuous.
    let model = fixture.provider.get_model(None).expect("faux model");
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("x".repeat(500)),
                timestamp: 1,
            }))
            .expect("seed user message");
        let seeded = rpi_ai::types::AssistantMessage {
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            timestamp: 2,
            usage: rpi_ai::types::Usage {
                input: 100,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                cache_write1h: None,
                reasoning: None,
                total_tokens: 100,
                cost: rpi_ai::types::UsageCost::default(),

                image_output: None,
            },
            ..faux_assistant_message("y".repeat(200), FauxAssistantOptions::default())
        };
        manager
            .append_message(AgentMessage::Assistant(seeded))
            .expect("seed assistant message");
        let context = manager.build_session_context();
        fixture.session.agent().set_messages(context.messages);
    }

    let session = fixture.session.clone();
    let aborter = tokio::spawn(async move {
        // Land inside the 3 s backoff sleep, i.e. after the top gate ran.
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.request_abort();
    });

    fixture
        .session
        .prompt(&"z".repeat(1000), PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;
    aborter.await.expect("abort task");

    let types = flattened_event_types(&fixture);
    assert!(
        !types.iter().any(|t| t == "compaction:compaction_start"),
        "no compaction may start when the abort landed during the retry backoff: {types:?}"
    );
    assert_eq!(
        fixture.provider.call_count(),
        1,
        "the retry must not start after the abort"
    );
}

// ---------------------------------------------------------------------------
// bash: staged as pending during streaming, flushed before the next prompt
// (agent-session.ts:2851)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_result_flushes_before_next_prompt() {
    let fixture = session_fixture(
        vec![
            assistant("streaming turn held open by gate"),
            assistant("second answer"),
        ],
        FauxProviderOptions::default(),
        None,
    )
    .await;

    let gate = Arc::new(tokio::sync::Notify::new());
    fixture.provider.hold_after_content_start(gate.clone());
    let session = fixture.session.clone();
    let prompt_task = tokio::spawn(async move { session.prompt("one", Default::default()).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !fixture.session.is_streaming() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(fixture.session.is_streaming());

    // bash executed mid-stream: the result goes into the pending queue, not message state.
    let result = fixture
        .session
        .execute_bash("printf 'bash-out'", Default::default())
        .await
        .expect("execute bash");
    assert_eq!(result.output, "bash-out");
    assert!(fixture.session.has_pending_bash_messages());
    assert!(
        !fixture
            .session
            .messages()
            .iter()
            .any(|m| matches!(m, AgentMessage::BashExecution(_))),
        "bash result must stay pending while streaming"
    );

    gate.notify_one();
    prompt_task.await.expect("prompt task").expect("prompt");
    fixture.session.wait_for_idle().await;

    // The run's finally is the flush point (agent-session.ts:1068-1072): pending is
    // drained and the bashExecution enters message state, before the second user message.
    assert!(!fixture.session.has_pending_bash_messages());

    fixture
        .session
        .prompt("two", PromptOptions::default())
        .await
        .expect("second prompt");
    fixture.session.wait_for_idle().await;

    assert!(!fixture.session.has_pending_bash_messages());
    let roles: Vec<&str> = fixture
        .session
        .messages()
        .iter()
        .map(|m| match m {
            AgentMessage::User(_) => "user",
            AgentMessage::Assistant(_) => "assistant",
            AgentMessage::BashExecution(_) => "bashExecution",
            _ => "other",
        })
        .collect();
    let bash_index = roles
        .iter()
        .position(|r| *r == "bashExecution")
        .expect("bashExecution message");
    let second_user = roles
        .iter()
        .enumerate()
        .filter(|(_, r)| **r == "user")
        .map(|(i, _)| i)
        .nth(1)
        .expect("second user message");
    assert!(bash_index < second_user, "roles: {roles:?}");
}

// ---------------------------------------------------------------------------
// V14-01 FR-D/FR-A integration: threshold compaction on the
// prepareNextTurn hook (#8782 + #6879)
// ---------------------------------------------------------------------------

/// Flattened event stream: agent events keep their `type`, compaction events
/// are prefixed `compaction:*` for ordering assertions.
fn flattened_event_types(fixture: &SessionFixture) -> Vec<String> {
    fixture
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|event| match event {
            AgentSessionEvent::Agent(agent_event) => serde_json::to_value(agent_event)
                .expect("event serializes")
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned),
            AgentSessionEvent::AgentEnd(_) => Some("agent_end".to_owned()),
            AgentSessionEvent::Compaction(compaction_event) => {
                serde_json::to_value(compaction_event)
                    .expect("event serializes")
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|kind| format!("compaction:{kind}"))
            }
            _ => None,
        })
        .collect()
}

/// A tool-carrying faux response for the `ls` tool (empty-args call).
fn ls_tool_step(big_text: &str) -> FauxResponseStep {
    let mut message = faux_assistant_message(
        vec![
            faux_text(big_text),
            faux_tool_call("ls", serde_json::Map::new(), None),
        ],
        FauxAssistantOptions {
            stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
            ..Default::default()
        },
    );
    message.usage = serde_json::from_value(serde_json::json!({
        "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 2,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
    }))
    .expect("usage");
    message.into()
}

/// Threshold compaction fires on the prepare hook between tool results and
/// the next assistant request: the event sequence is
/// `tool_execution_end… → compaction_start → compaction_end → turn_start →
/// message_start(assistant)` (V14-01 §4, agent-session.ts:542-580 @ 9841914).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn threshold_compaction_runs_between_turns_via_prepare_hook() {
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 7000, "keepRecentTokens": 16 }
    }"#;
    let provider_options = FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(8192),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    };
    let big = format!("EVIDENCE {}", "evidence block. ".repeat(600));
    let fixture = session_fixture(
        vec![
            ls_tool_step(&big),
            scripted_summary(),
            // Post-#9548 the split-turn prefix summarization consumes this
            // response; the post-compaction continuation follows.
            faux_assistant_message("post-compaction answer", FauxAssistantOptions::default())
                .into(),
        ],
        provider_options,
        Some(settings),
    )
    .await;

    fixture
        .session
        .prompt("drive one turn", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let types = flattened_event_types(&fixture);
    // The run continued after the tool results (scripted second response),
    // so the prepare hook compacted between turns.
    let compaction_start = types
        .iter()
        .position(|t| t == "compaction:compaction_start")
        .expect("compaction_start between turns");
    let compaction_end = types
        .iter()
        .position(|t| t == "compaction:compaction_end")
        .expect("compaction_end between turns");
    // The LAST tool_execution_end of the batch precedes compaction_start.
    let last_tool_end = types
        .iter()
        .rposition(|t| t == "tool_execution_end")
        .expect("tool executed");
    // The next turn_start (after the first one) follows compaction_end, and
    // the assistant message_start of that turn follows turn_start.
    let next_turn_start = types[compaction_end + 1..]
        .iter()
        .position(|t| t == "turn_start")
        .map(|offset| compaction_end + 1 + offset)
        .expect("turn_start after compaction");
    let assistant_start = types[next_turn_start + 1..]
        .iter()
        .position(|t| t == "message_start")
        .map(|offset| next_turn_start + 1 + offset)
        .expect("assistant message_start after turn_start");
    assert!(last_tool_end < compaction_start);
    assert!(compaction_start < compaction_end);
    assert!(compaction_end < next_turn_start);
    assert!(next_turn_start < assistant_start);

    // The turn-1 assistant response (with the tool call) came before the
    // compaction; the final answer is in the transcript. Post-#9548 the
    // compaction checkpoint replaces the pre-compaction prefix: the final
    // answer (after the cut point) survives, the turn-1 evidence does not.
    // The split-turn prefix text embeds in the summary; the continuation
    // answer is the final assistant message.
    // #9548: system messages are prompt state — excluded from both the
    // history and turn-prefix summarization (compaction.ts:93-99), so the
    // summary body stays the scripted one.
    let summary_text = fixture
        .session
        .messages()
        .iter()
        .find_map(|m| match m {
            AgentMessage::CompactionSummary(summary) => Some(summary.summary.clone()),
            _ => None,
        })
        .expect("compaction summary");
    assert!(summary_text.contains("No prior history."));
}

fn scripted_summary() -> FauxResponseStep {
    let mut message = faux_assistant_message(
        "History summary: the user drove one turn.",
        FauxAssistantOptions::default(),
    );
    message.usage = serde_json::from_value(serde_json::json!({
        "input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0,
        "totalTokens": 15,
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
    }))
    .expect("usage");
    message.into()
}

/// Terminal turn over the threshold (no follow-up turn): the loop never
/// invokes the prepare hook, so NO compaction events appear between the
/// final `turn_end` and `agent_end` (FR-A R2 / V14-01 §4). The post-run
/// check runs after `agent_end`, outside this assertion window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_turn_over_threshold_skips_prepare_compaction() {
    let settings = r#"{
        "compaction": { "enabled": true, "reserveTokens": 7000, "keepRecentTokens": 16 }
    }"#;
    let provider_options = FauxProviderOptions {
        models: Some(vec![FauxModelDefinition {
            id: "faux-1".to_owned(),
            name: None,
            reasoning: None,
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(8192),
            max_tokens: Some(8192),
            rank: None,
            label: None,
        }]),
        ..Default::default()
    };
    let big = format!("FINAL {}", "evidence block. ".repeat(600));
    let fixture = session_fixture(
        vec![faux_assistant_message(big.clone(), FauxAssistantOptions::default()).into()],
        provider_options,
        Some(settings),
    )
    .await;

    fixture
        .session
        .prompt("terminal question", PromptOptions::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let types = flattened_event_types(&fixture);
    let turn_end = types
        .iter()
        .position(|t| t == "turn_end")
        .expect("turn_end");
    let agent_end = types
        .iter()
        .position(|t| t == "agent_end")
        .expect("agent_end");
    let between = &types[turn_end + 1..agent_end];
    assert!(
        !between.iter().any(|t| t.starts_with("compaction:")),
        "no compaction between turn_end and agent_end on a terminal turn: {between:?}"
    );
}

// ---------------------------------------------------------------------------
// V14-02 FR-F: abort chain + isIdle covering compaction/branch summary
// (bea67d90d, #8920)
// ---------------------------------------------------------------------------

/// Cancelling the manual-compaction token mid-flight (the channel
/// `AgentSession::abort` uses) yields `compaction_end { aborted: true }`,
/// and `wait_for_idle` only returns after the compaction settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_cancels_in_flight_manual_compaction() {
    use rpi::core::compaction_runner::CompactionEvent;

    fn user_msg(text: &str) -> AgentMessage {
        AgentMessage::User(rpi_ai::types::UserMessage {
            role: rpi_ai::types::UserRole::User,
            content: rpi_ai::types::UserContent::Text(text.to_owned()),
            timestamp: 1,
        })
    }

    let settings = r#"{"compaction": {"reserveTokens": 100, "keepRecentTokens": 10}}"#;
    let fixture = session_fixture(vec![], FauxProviderOptions::default(), Some(settings)).await;
    // Seed enough entries for a manual compaction.
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_msg(&format!("q {}", "x".repeat(200))))
            .expect("append");
        manager
            .append_message(AgentMessage::Assistant(faux_assistant_message(
                format!("a {}", "y".repeat(200)),
                FauxAssistantOptions::default(),
            )))
            .expect("append");
        manager
            .append_message(user_msg(&format!("q2 {}", "x".repeat(200))))
            .expect("append");
    }
    fixture.provider.set_responses(vec![
        faux_assistant_message("SUMMARY", FauxAssistantOptions::default()).into(),
    ]);

    // Cancel through the exact channel abort() uses, the moment the
    // compaction starts (deterministic: CompactionStart fires inside
    // compact() before the summarization stream completes).
    let session_for_listener = fixture.session.clone();
    let saw_abortable_state = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = saw_abortable_state.clone();
    let unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        if let rpi::core::agent_session::AgentSessionEvent::Compaction(inner) = event
            && matches!(*inner, CompactionEvent::CompactionStart { .. })
        {
            // In flight: not idle (FR-F R3 — compaction included).
            assert!(
                !session_for_listener.is_idle(),
                "is_idle must be false during manual compaction"
            );
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            session_for_listener.abort_compaction();
        }
    }));

    let error = fixture
        .session
        .compact(None)
        .await
        .expect_err("cancelled compaction errors");
    assert!(
        error.to_string().contains("Compaction cancelled"),
        "error: {error}"
    );
    unsubscribe();

    assert!(
        saw_abortable_state.load(std::sync::atomic::Ordering::SeqCst),
        "listener observed the in-flight window"
    );
    let compaction_ends: Vec<CompactionEvent> = fixture
        .events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|event| match event {
            rpi::core::agent_session::AgentSessionEvent::Compaction(inner) => {
                match inner.as_ref() {
                    end @ CompactionEvent::CompactionEnd { .. } => Some(end.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect::<Vec<CompactionEvent>>();
    assert_eq!(compaction_ends.len(), 1);
    match compaction_ends.into_iter().next().expect("one end") {
        CompactionEvent::CompactionEnd { aborted, .. } => assert!(aborted),
        other => panic!("expected compaction_end, got {other:?}"),
    }
    // The compaction settled: idle again, and wait_for_idle returns.
    fixture.session.wait_for_idle().await;
    assert!(fixture.session.is_idle());
}

/// rpi#33: an `abort()` concurrent with an in-flight manual compaction
/// (the RPC `compact` → `abort` sequence — each command runs on its own
/// task) must return once the compaction settles. V14-02 tightened
/// `isIdle` to cover the compaction runner, but only the agent-run settle
/// woke `waitForIdle`, so the aborted-compaction lock release left the
/// waiter asleep forever (upstream resolves in `_clearManualCompactionState`,
/// agent-session.ts:1926-1929).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_concurrent_with_inflight_compaction_returns_after_settle() {
    use rpi::core::compaction_runner::CompactionEvent;

    fn user_msg(text: &str) -> AgentMessage {
        AgentMessage::User(rpi_ai::types::UserMessage {
            role: rpi_ai::types::UserRole::User,
            content: rpi_ai::types::UserContent::Text(text.to_owned()),
            timestamp: 1,
        })
    }

    let settings = r#"{"compaction": {"reserveTokens": 100, "keepRecentTokens": 10}}"#;
    let fixture = session_fixture(vec![], FauxProviderOptions::default(), Some(settings)).await;
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_msg(&format!("q {}", "x".repeat(200))))
            .expect("append");
        manager
            .append_message(AgentMessage::Assistant(faux_assistant_message(
                format!("a {}", "y".repeat(200)),
                FauxAssistantOptions::default(),
            )))
            .expect("append");
        manager
            .append_message(user_msg(&format!("q2 {}", "x".repeat(200))))
            .expect("append");
    }
    fixture.provider.set_responses(vec![
        faux_assistant_message("SUMMARY", FauxAssistantOptions::default()).into(),
    ]);

    // Fire the RPC Abort the instant the compaction is observably in
    // flight: CompactionStart fires inside compact() before the summarization
    // stream completes. KI-04: the window is made deterministic — the
    // provider holds the summary response until the abort has been
    // requested; under parallel load the spawned abort could otherwise run
    // after the summary stream had completed and the compaction succeeded.
    let gate = Arc::new(tokio::sync::Notify::new());
    fixture.provider.hold_next_response(Arc::clone(&gate));
    let abort_requested = Arc::new(tokio::sync::Notify::new());
    let abort_outcome: Arc<Mutex<Option<Result<(), tokio::time::error::Elapsed>>>> =
        Arc::new(Mutex::new(None));
    let abort_session = fixture.session.clone();
    let slot = abort_outcome.clone();
    let requested = Arc::clone(&abort_requested);
    let unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        if let rpi::core::agent_session::AgentSessionEvent::Compaction(inner) = event
            && matches!(*inner, CompactionEvent::CompactionStart { .. })
        {
            let session = abort_session.clone();
            let slot = slot.clone();
            let requested = requested.clone();
            tokio::spawn(async move {
                // `AgentSession::abort()` is exactly `request_abort()` then
                // `wait_for_idle()`; split here so the test can observe the
                // request (the sync prefix) before releasing the summary.
                session.request_abort();
                requested.notify_one();
                let outcome = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    session.wait_for_idle(),
                )
                .await;
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
            });
        }
    }));

    // The RPC Compact command task — not awaited before the abort lands.
    let compact_session = fixture.session.clone();
    let compact_task = tokio::spawn(async move { compact_session.compact(None).await });
    // The abort is requested while the summary is still held; only then may
    // the summary stream run out.
    abort_requested.notified().await;
    gate.notify_one();

    // The compaction must settle on its own (its token is cancelled by the
    // concurrent abort) and release the runner.
    let compact_result = tokio::time::timeout(std::time::Duration::from_secs(10), compact_task)
        .await
        .expect("compact task finished")
        .expect("compact join ok")
        .expect_err("cancelled compaction errors");
    assert!(
        compact_result.to_string().contains("cancelled"),
        "error: {compact_result}"
    );

    // The concurrent abort() must resolve after the compaction settled —
    // pre-fix this slept forever (no wake on runner release).
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(outcome) = abort_outcome
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return outcome;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("abort outcome reported");
    assert!(
        outcome.is_ok(),
        "abort() timed out — wait_for_idle was never woken after the compaction settled"
    );
    assert!(fixture.session.is_idle());
    let _ = unsubscribe;
}

/// `AgentSession::abort` walks the full chain (retry → compaction → branch
/// summary → agent.abort → waitForIdle) and returns on an idle session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abort_full_chain_returns_on_idle_session() {
    let fixture = session_fixture(vec![], FauxProviderOptions::default(), None).await;
    fixture.session.abort().await;
    assert!(fixture.session.is_idle());
}

// ---------------------------------------------------------------------------
// V14-02 FR-E: in-memory fork waits for the active turn to settle
// (56c6fb33c, #8724/#8937 — upstream regression 8724, ported)
// ---------------------------------------------------------------------------

/// A tool that blocks until its abort signal fires, resolving with
/// "tool aborted" (the upstream 8724 blocking tool).
struct BlockingTool {
    /// Signals that the tool started. The signal is permit-storing
    /// (`notify_one`): the test creates its `notified()` future only after
    /// the prompt task is spawned, and under parallel load that task can
    /// reach the tool before the test task gets there. A `notify_waiters()`
    /// landing with no registered waiter is dropped, and the test then waits
    /// forever (the load-sensitive hang this used to reproduce).
    started: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl rpi_agent::types::AgentTool for BlockingTool {
    fn name(&self) -> &str {
        "block"
    }
    fn label(&self) -> &str {
        "Block"
    }
    fn description(&self) -> &str {
        "Wait until aborted"
    }
    fn parameters(&self) -> &Value {
        static PARAMETERS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| serde_json::json!({ "type": "object", "properties": {} }))
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: Value,
        signal: tokio_util::sync::CancellationToken,
        _on_update: Option<rpi_agent::types::AgentToolUpdateCallback>,
    ) -> Result<rpi_agent::types::AgentToolResult, rpi_agent::AgentError> {
        self.started.notify_one();
        signal.cancelled().await;
        Ok(rpi_agent::types::AgentToolResult {
            content: vec![rpi_ai::types::ToolResultContent::Text(
                rpi_ai::types::TextContent {
                    text: "tool aborted".to_owned(),
                    text_signature: None,
                },
            )],
            details: serde_json::json!({}),
            ..Default::default()
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_memory_fork_waits_for_active_tool_turn() {
    use rpi::core::agent_session_runtime::{
        AgentSessionRuntime, CreateRuntimeOptions, ForkPosition,
    };

    let started = Arc::new(tokio::sync::Notify::new());
    let blocking_tool = Arc::new(BlockingTool {
        started: started.clone(),
    });

    let tmp_dir = std::env::temp_dir().join(format!(
        "rpi-fork-8724-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let cwd = tmp_dir.join("cwd");
    let agent_dir = tmp_dir.join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let next_turn_roles: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let roles_capture = next_turn_roles.clone();
    let next_response = rpi_test_support::faux::FauxResponseStep::Factory(Box::new(
        move |context: &rpi_ai::types::TranscriptContext, _options, _state, _model| {
            let roles = context
                .messages
                .iter()
                .map(|message| {
                    serde_json::to_value(message)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("role")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_default()
                })
                .collect::<Vec<String>>();
            *roles_capture.lock().unwrap() = roles;
            faux_assistant_message("next response", FauxAssistantOptions::default())
        },
    ));
    let provider = FauxProvider::new(FauxProviderOptions::default());
    provider.set_responses(vec![
        faux_assistant_message("first response", FauxAssistantOptions::default()).into(),
        faux_assistant_message(
            faux_tool_call("block", serde_json::Map::new(), None),
            FauxAssistantOptions {
                stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
                ..Default::default()
            },
        )
        .into(),
        faux_assistant_message("unused after abort", FauxAssistantOptions::default()).into(),
        next_response,
    ]);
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

    let model_for_factory = model.clone();
    let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(agent_dir.clone()),
        model_runtime: Some(model_runtime.clone()),
        model: Some(model),
        tools: Some(vec!["block".to_owned()]),
        custom_tools: vec![blocking_tool as Arc<dyn rpi_agent::types::AgentTool>],
        services: Some(services.clone()),
        session_manager: Some(session_manager.clone()),
        ..Default::default()
    })
    .await
    .expect("create session");

    let factory_services = services.clone();
    let factory_model = model_for_factory;
    let factory_cwd = cwd.clone();
    let factory_agent_dir = agent_dir.clone();
    let factory: rpi::core::agent_session_runtime::CreateAgentSessionRuntimeFactory =
        Arc::new(move |options: CreateRuntimeOptions| {
            let services = factory_services.clone();
            let model = factory_model.clone();
            let cwd = factory_cwd.clone();
            let agent_dir = factory_agent_dir.clone();
            Box::pin(async move {
                let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
                    cwd: Some(cwd),
                    agent_dir: Some(agent_dir),
                    model: Some(model),
                    tools: Some(vec!["block".to_owned()]),
                    services: Some(services.clone()),
                    session_manager: Some(options.session_manager),
                    ..Default::default()
                })
                .await?;
                let _ = options.session_start_event;
                Ok(
                    rpi::core::agent_session_runtime::CreateAgentSessionRuntimeResult {
                        session: created.session,
                        services,
                        diagnostics: Vec::new(),
                        model_fallback_message: None,
                    },
                )
            })
        });
    let mut runtime =
        AgentSessionRuntime::new(created.session.clone(), services, factory, Vec::new(), None);

    // Turn 1 completes normally.
    runtime
        .session()
        .prompt("first prompt", PromptOptions::default())
        .await
        .expect("first prompt");
    runtime.session().wait_for_idle().await;
    let first_user_entry_id = runtime
        .session()
        .get_user_messages_for_forking()
        .first()
        .map(|(id, _)| id.clone())
        .expect("first user entry");

    // Turn 2 blocks inside the tool; fork DURING the active turn.
    let session = runtime.session().clone();
    let outgoing_prompt = tokio::spawn(async move {
        let _ = session
            .prompt("start blocking tool", PromptOptions::default())
            .await;
    });
    started.notified().await;

    let fork_result = runtime
        .fork(&first_user_entry_id, ForkPosition::Before, None)
        .await
        .expect("fork");
    outgoing_prompt.await.expect("prompt settles");
    runtime.session().wait_for_idle().await;

    // Fork "before" the first user message: the replacement session is
    // empty — the aborted turn never entered it (upstream 8724 asserts
    // messages == [] and no message entries).
    assert!(!fork_result.cancelled);
    assert_eq!(fork_result.selected_text.as_deref(), Some("first prompt"));
    // #9548 (upstream 8724 @ 9e05370b2): the forked session keeps the
    // first request's leading system message (the full-sections prompt
    // declaration) — the aborted turn never entered it.
    let roles: Vec<&str> = runtime
        .session()
        .messages()
        .iter()
        .map(|message| match message {
            rpi_agent::messages::AgentMessage::System(_) => "system",
            rpi_agent::messages::AgentMessage::User(_) => "user",
            rpi_agent::messages::AgentMessage::Assistant(_) => "assistant",
            rpi_agent::messages::AgentMessage::ToolResult(_) => "toolResult",
            _ => "other",
        })
        .collect();
    assert_eq!(roles, ["system"]);
    let message_entries = runtime
        .session()
        .session_manager()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_entries()
        .iter()
        .filter(|e| e.type_tag() == "message")
        .count();
    // #9548: exactly the retained leading system message entry.
    assert_eq!(message_entries, 1);

    // #9548 (upstream 8724: capturedRoles ["system","system","user"]):
    // the retained baseline system message, the new turn's prompt/tool
    // declaration, then the user message — no aborted-turn leakage.
    runtime
        .session()
        .prompt("next prompt", PromptOptions::default())
        .await
        .expect("next prompt");
    runtime.session().wait_for_idle().await;
    let recorded = next_turn_roles.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["system".to_owned(), "system".to_owned(), "user".to_owned()]
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

// ---------------------------------------------------------------------------
// Session-scoped model/thinking mutations (2ff8ba622, #8356; V14-12 FR-D R2)
// ---------------------------------------------------------------------------

mod session_scoped_mutations {
    use super::*;
    use rpi_agent::types::ThinkingLevel;
    use rpi_test_support::faux::FauxModelDefinition;

    async fn fixture(responses: Vec<FauxResponseStep>) -> SessionFixture {
        session_fixture(responses, FauxProviderOptions::default(), None).await
    }

    async fn two_model_fixture(settings: Option<&str>) -> SessionFixture {
        let options = FauxProviderOptions {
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
        session_fixture(Vec::new(), options, settings).await
    }

    /// #12119 / #12121 (agent-session.ts `getLastAssistantText` @
    /// fb0fe823): a reply without text from a turn that did not end
    /// normally — aborted by Esc during a tool call, or ended by a provider
    /// error after a tool call — is skipped, so `/copy` and RPC
    /// `get_last_assistant_text` answer with the previous reply. A reply
    /// that ended normally stays the last reply even without text.
    #[tokio::test]
    async fn get_last_assistant_text_skips_non_normal_turns_without_text() {
        let fixture = fixture(vec![
            faux_assistant_message("the answer", FauxAssistantOptions::default()).into(),
        ])
        .await;
        fixture
            .session
            .prompt("q", Default::default())
            .await
            .expect("prompt");
        fixture.session.wait_for_idle().await;
        assert_eq!(
            fixture.session.get_last_assistant_text().as_deref(),
            Some("the answer")
        );
        let agent = fixture.session.agent();
        let mut messages = agent.state().messages.clone();
        // An aborted turn that only called tools: skipped.
        messages.push(AgentMessage::Assistant(rpi_ai::types::AssistantMessage {
            content: vec![rpi_ai::types::AssistantContent::ToolCall(
                rpi_ai::types::ToolCall {
                    id: "call-1".to_owned(),
                    name: "read".to_owned(),
                    arguments: serde_json::json!({ "path": "x" })
                        .as_object()
                        .expect("object")
                        .clone(),
                    ..rpi_ai::types::ToolCall::default()
                },
            )],
            stop_reason: rpi_ai::types::StopReason::Aborted,
            ..faux_assistant_message("", FauxAssistantOptions::default())
        }));
        agent.set_messages(messages);
        assert_eq!(
            fixture.session.get_last_assistant_text().as_deref(),
            Some("the answer"),
            "an aborted tool-only turn is skipped"
        );
        let mut messages = agent.state().messages.clone();
        messages.push(AgentMessage::Assistant(rpi_ai::types::AssistantMessage {
            content: Vec::new(),
            stop_reason: rpi_ai::types::StopReason::Error,
            error_message: Some("boom".to_owned()),
            ..faux_assistant_message("", FauxAssistantOptions::default())
        }));
        agent.set_messages(messages);
        assert_eq!(
            fixture.session.get_last_assistant_text().as_deref(),
            Some("the answer"),
            "a provider error turn is skipped"
        );
        let mut messages = agent.state().messages.clone();
        messages.push(AgentMessage::Assistant(rpi_ai::types::AssistantMessage {
            content: Vec::new(),
            stop_reason: rpi_ai::types::StopReason::Stop,
            ..faux_assistant_message("", FauxAssistantOptions::default())
        }));
        agent.set_messages(messages);
        assert_eq!(
            fixture.session.get_last_assistant_text(),
            None,
            "a normally ended reply without text IS the last reply"
        );
    }

    /// The persisted global settings.json content (raw).
    fn persisted_settings(fixture: &SessionFixture) -> serde_json::Value {
        let raw = std::fs::read_to_string(fixture.agent_dir.join("settings.json"))
            .unwrap_or_else(|_| "{}".to_string());
        serde_json::from_str(&raw).expect("settings parse")
    }

    fn second_model(fixture: &SessionFixture) -> rpi_ai::types::Model {
        fixture
            .provider
            .get_model(Some("faux-2"))
            .or_else(|| fixture.provider.get_model(None))
            .expect("a model to switch to")
    }

    // Plain /model selection: runtime switch + session append, ZERO settings
    // writes (2ff8ba622 — the pre-fix behavior wrote the default on every
    // selection).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_set_model_session_scoped_writes_no_settings() {
        let fixture = two_model_fixture(None).await;
        let target = second_model(&fixture);
        fixture.session.set_model(target).await.expect("set_model");

        assert_eq!(
            fixture.session.model().map(|m| m.id),
            Some("faux-2".to_string()).or(Some("faux-1".to_string()))
        );
        // Settings file untouched: no defaultModel/defaultProvider keys.
        let settings = persisted_settings(&fixture);
        assert!(
            settings.get("defaultModel").is_none(),
            "session-only selection must not persist defaultModel"
        );
        assert!(settings.get("defaultProvider").is_none());
    }

    // Ctrl+S path (`persist: true`): the ONLY persistence route — writes
    // defaultModel + defaultProvider.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_set_model_persist_writes_defaults() {
        let fixture = two_model_fixture(None).await;
        let target = second_model(&fixture);
        fixture
            .session
            .set_model_with_options(
                target,
                rpi::core::agent_session::ModelMutationOptions { persist: true },
            )
            .await
            .expect("set_model persist");

        let settings = persisted_settings(&fixture);
        let model_id = fixture.session.model().expect("model set").id;
        assert_eq!(
            settings.get("defaultModel").and_then(|v| v.as_str()),
            Some(model_id.as_str())
        );
        assert_eq!(
            settings.get("defaultProvider").and_then(|v| v.as_str()),
            Some("faux")
        );
    }

    // setThinkingLevel without persist: no defaultThinkingLevel write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_set_thinking_level_session_scoped_writes_no_settings() {
        let fixture = fixture(Vec::new()).await;
        fixture.session.set_thinking_level(ThinkingLevel::Low);
        let settings = persisted_settings(&fixture);
        assert!(settings.get("defaultThinkingLevel").is_none());
    }

    // setThinkingLevel with persist: writes the REQUESTED level.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_set_thinking_level_persist_writes_requested_level() {
        let fixture = fixture(Vec::new()).await;
        fixture.session.set_thinking_level_with_options(
            ThinkingLevel::High,
            rpi::core::agent_session::ModelMutationOptions { persist: true },
        );
        let settings = persisted_settings(&fixture);
        assert_eq!(
            settings
                .get("defaultThinkingLevel")
                .and_then(|v| v.as_str()),
            Some("high")
        );
    }

    // `_getThinkingLevelForModelSwitch(targetModel)`: a per-model
    // `modelThinkingLevels` override beats the global default and the
    // session-carried level when switching models.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_per_model_thinking_override_wins_on_model_switch() {
        let fixture =
            two_model_fixture(Some(r#"{"modelThinkingLevels": {"faux/faux-2": "low"}}"#)).await;
        // Session level starts at the model default (high from clamp or
        // DEFAULT); switching to faux-2 must pick the per-model "low".
        let target = second_model(&fixture);
        fixture.session.set_model(target).await.expect("set_model");
        match fixture.session.model() {
            Some(model) if model.id == "faux-2" => {
                assert_eq!(fixture.session.thinking_level(), ThinkingLevel::Low);
            }
            _ => {
                // Single-model faux provider: per-model override still
                // verifiable through the same-model path.
                assert_eq!(fixture.session.thinking_level(), ThinkingLevel::Low);
            }
        }
    }

    // `_addPersistedDefaultToNonEmptyScope` (8fa7eebd2): persisting a
    // default while enabledModels pins a scope appends the model to
    // enabledModels.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_persist_appends_to_non_empty_scope() {
        let fixture = two_model_fixture(Some(r#"{"enabledModels": ["faux/faux-1"]}"#)).await;
        // A non-empty session scope (as produced by --models/enabledModels
        // resolution in app.rs): faux-1 only.
        let scoped_model = fixture.provider.get_model(Some("faux-1")).expect("faux-1");
        fixture
            .session
            .set_scoped_models(vec![rpi::core::model_resolver::ScopedModel {
                model: scoped_model,
                thinking_level: None,
            }]);
        let target = second_model(&fixture);
        fixture
            .session
            .set_model_with_options(
                target,
                rpi::core::agent_session::ModelMutationOptions { persist: true },
            )
            .await
            .expect("persist");

        let enabled: Vec<String> = fixture
            .session
            .settings_manager(|s| s.get_enabled_models())
            .unwrap_or_default();
        let model_id = fixture.session.model().expect("model set").id;
        let reference = format!("faux/{model_id}");
        assert!(
            enabled.iter().any(|pattern| pattern == &reference),
            "persisted default must join enabledModels, got {enabled:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// V18-07 / issue #72: per-model thinking override at session startup
// (upstream `sdk.ts:253-278`, `model-resolver.ts:543-610`).
// ---------------------------------------------------------------------------

mod initial_thinking_level {
    use super::*;
    use std::collections::BTreeMap;

    use futures::future::BoxFuture;
    use rpi::core::agent_session_runtime::{
        AgentSessionRuntime, CreateAgentSessionRuntimeResult, CreateRuntimeOptions,
    };
    use rpi_agent::types::ThinkingLevel;
    use rpi_ai::types::Model;

    /// Global `high` plus a `low` per-model override for `faux/faux-1`.
    const PER_MODEL_SETTINGS: &str = r#"{
        "defaultProvider": "faux",
        "defaultModel": "faux-1",
        "defaultThinkingLevel": "high",
        "modelThinkingLevels": {"faux/faux-1": "low"}
    }"#;

    fn seeded_session_manager(thinking_entry: Option<&str>) -> Arc<Mutex<SessionManager>> {
        let mut manager = SessionManager::in_memory(None, NewSessionOptions::default())
            .expect("in-memory session");
        if let Some(level) = thinking_entry {
            manager
                .append_thinking_level_change(level)
                .expect("append thinking level");
        }
        manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("existing".to_owned()),
                timestamp: 1,
            }))
            .expect("append user message");
        Arc::new(Mutex::new(manager))
    }

    fn with_thinking_level_map(model: &Model, entries: &[(ThinkingLevel, Option<&str>)]) -> Model {
        let mut model = model.clone();
        model.thinking_level_map = Some(
            entries
                .iter()
                .map(|(level, value)| (*level, value.map(str::to_owned)))
                .collect::<BTreeMap<_, _>>(),
        );
        model
    }

    // Issue #72 acceptance: via `create_agent_session` (model passed,
    // `thinking_level: None`, empty session) the per-model override must win
    // over the global default. Before the fix this was `high` (global).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_startup_uses_per_model_thinking_override() {
        let fixture = session_fixture_full(FixtureConfig {
            model: FixtureModel::Resolved,
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(PER_MODEL_SETTINGS),
            )
        })
        .await;
        assert_eq!(
            fixture.session.model().map(|model| model.id),
            Some("faux-1".to_owned())
        );
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::Low);
    }

    // The per-model lookup is keyed by the resolved model: an entry for a
    // different model does not apply, so the global default still wins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_startup_global_default_wins_without_matching_override() {
        let fixture = session_fixture_full(FixtureConfig {
            model: FixtureModel::Resolved,
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(
                    r#"{
                        "defaultThinkingLevel": "high",
                        "modelThinkingLevels": {"faux/other": "low"}
                    }"#,
                ),
            )
        })
        .await;
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::High);
    }

    // CLI `--thinking` (here `create_agent_session.thinking_level`) wins over
    // the per-model override.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_cli_thinking_wins_over_per_model() {
        // Global `medium` and per-model `low` both differ from the CLI
        // `high`, so this discriminates CLI-over-per-model and CLI-over-global.
        let fixture = session_fixture_full(FixtureConfig {
            thinking_level: Some(ThinkingLevel::High),
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(
                    r#"{
                        "defaultThinkingLevel": "medium",
                        "modelThinkingLevels": {"faux/faux-1": "low"}
                    }"#,
                ),
            )
        })
        .await;
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::High);
    }

    // A resumed session with a thinking entry keeps it over the per-model
    // override.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_resumed_thinking_entry_wins_over_per_model() {
        let fixture = session_fixture_full(FixtureConfig {
            session_manager: Some(seeded_session_manager(Some("minimal"))),
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(PER_MODEL_SETTINGS),
            )
        })
        .await;
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::Minimal);
    }

    // Upstream special case: a resumed session without a thinking entry goes
    // straight to the global default and must NOT consult the per-model
    // override.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_resumed_without_thinking_entry_goes_global() {
        let fixture = session_fixture_full(FixtureConfig {
            session_manager: Some(seeded_session_manager(None)),
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(PER_MODEL_SETTINGS),
            )
        })
        .await;
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::High);
    }

    // Capability clamp still applies after the per-model decision: `high` is
    // unsupported by this model, so it clamps down to `medium`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_per_model_level_is_clamped_to_model_capabilities() {
        let seed = session_fixture(Vec::new(), FauxProviderOptions::default(), None).await;
        let model = seed.session.model().expect("faux model");
        let clamped_model = with_thinking_level_map(&model, &[(ThinkingLevel::High, None)]);
        let fixture = session_fixture_full(FixtureConfig {
            model: FixtureModel::Explicit(Box::new(clamped_model)),
            ..FixtureConfig::new(
                Vec::new(),
                FauxProviderOptions::default(),
                Some(
                    r#"{
                        "defaultThinkingLevel": "low",
                        "modelThinkingLevels": {"faux/faux-1": "high"}
                    }"#,
                ),
            )
        })
        .await;
        // The per-model `high` reaches the clamp and becomes `medium`; the
        // pre-fix global `low` would have stayed `low`.
        assert_eq!(fixture.session.thinking_level(), ThinkingLevel::Medium);
    }

    // No resolved model still forces `off`, even with an explicit CLI
    // thinking level (upstream `if (!model) thinkingLevel = "off"`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sdk_no_model_forces_off_thinking() {
        let tmp = TempDir::new();
        let cwd = tmp.path().join("cwd");
        let agent_dir = tmp.path().join("agent");
        std::fs::create_dir_all(&cwd).expect("cwd");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let model_runtime =
            rpi::core::model_runtime::ModelRuntime::create(CreateModelRuntimeOptions {
                credentials: None,
                auth_path: Some(agent_dir.join("auth.json")),
                models_path: ModelsPathInput::Disabled,
                ..Default::default()
            })
            .await;
        let services = create_agent_session_services(CreateAgentSessionServicesOptions {
            cwd: cwd.clone(),
            agent_dir: Some(agent_dir.clone()),
            settings_manager: None,
            model_runtime: Some(model_runtime.clone()),
            extension_flag_values: Vec::new(),
            resource_loader_options: None,
        })
        .await
        .expect("services");
        let session_manager = Arc::new(Mutex::new(
            SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
                .expect("in-memory session"),
        ));
        let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
            cwd: Some(cwd),
            agent_dir: Some(agent_dir),
            model_runtime: Some(model_runtime),
            model: None,
            thinking_level: Some(ThinkingLevel::High),
            no_tools: Some(rpi::sdk::NoTools::All),
            services: Some(services),
            session_manager: Some(session_manager),
            ..Default::default()
        })
        .await
        .expect("create session");
        assert!(created.session.model().is_none());
        assert_eq!(created.session.thinking_level(), ThinkingLevel::Off);
    }

    fn runtime_factory(
        services: rpi::core::agent_session_services::AgentSessionServices,
        agent_dir: std::path::PathBuf,
        model: Option<Model>,
    ) -> rpi::core::agent_session_runtime::CreateAgentSessionRuntimeFactory {
        Arc::new(move |options: CreateRuntimeOptions| {
            let services = services.clone();
            let agent_dir = agent_dir.clone();
            let model = model.clone();
            Box::pin(async move {
                let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
                    cwd: Some(options.cwd.clone()),
                    agent_dir: Some(agent_dir),
                    model,
                    thinking_level: None,
                    no_tools: Some(rpi::sdk::NoTools::All),
                    services: Some(services),
                    session_manager: Some(options.session_manager),
                    ..Default::default()
                })
                .await?;
                Ok(CreateAgentSessionRuntimeResult {
                    session: created.session,
                    services: created.services.expect("services round-trip"),
                    diagnostics: Vec::new(),
                    model_fallback_message: created.model_fallback_message,
                })
            })
                as BoxFuture<'static, Result<CreateAgentSessionRuntimeResult, rpi::RpiError>>
        })
    }

    // `/new` starts a fresh (non-resumed) session, so the same per-model
    // fallback applies when the model is resolved from settings.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn new_session_uses_per_model_thinking_override() {
        let fixture = session_fixture(
            Vec::new(),
            FauxProviderOptions::default(),
            Some(PER_MODEL_SETTINGS),
        )
        .await;
        let services = fixture.services.clone().expect("services");
        let factory = runtime_factory(services.clone(), fixture.agent_dir.clone(), None);
        let mut runtime =
            AgentSessionRuntime::new(fixture.session.clone(), services, factory, Vec::new(), None);
        let cancelled = runtime
            .new_session(None, None, None)
            .await
            .expect("new session");
        assert!(!cancelled);
        assert_eq!(
            runtime.session().model().map(|model| model.id),
            Some("faux-1".to_owned())
        );
        assert_eq!(runtime.session().thinking_level(), ThinkingLevel::Low);
    }

    // `/new` with an explicit scoped model (the app passes the scoped model
    // but no thinking level unless the pattern had a suffix) also keeps the
    // per-model fallback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn new_session_scoped_model_uses_per_model_thinking_override() {
        const SETTINGS: &str = r#"{
            "defaultThinkingLevel": "high",
            "enabledModels": ["faux/faux-1"],
            "modelThinkingLevels": {"faux/faux-1": "low"}
        }"#;
        let fixture =
            session_fixture(Vec::new(), FauxProviderOptions::default(), Some(SETTINGS)).await;
        let model = fixture.session.model().expect("faux model");
        let services = fixture.services.clone().expect("services");
        let factory = runtime_factory(services.clone(), fixture.agent_dir.clone(), Some(model));
        let mut runtime =
            AgentSessionRuntime::new(fixture.session.clone(), services, factory, Vec::new(), None);
        runtime
            .new_session(None, None, None)
            .await
            .expect("new session");
        assert_eq!(runtime.session().thinking_level(), ThinkingLevel::Low);
    }
}

// ---------------------------------------------------------------------------
// V15-04 FR-D (e687434a6 / #9179): tree navigation is rejected while a
// compaction or a prior navigation holds the runner. Upstream:
// test/suite/regressions/9178-tree-during-compaction.test.ts.
// ---------------------------------------------------------------------------

/// Seed helper: a four-entry conversation returning (target assistant id,
/// original leaf id).
fn seed_navigation_conversation(fixture: &SessionFixture) -> (String, String) {
    fn user_msg(text: &str) -> AgentMessage {
        AgentMessage::User(rpi_ai::types::UserMessage {
            role: rpi_ai::types::UserRole::User,
            content: rpi_ai::types::UserContent::Text(text.to_owned()),
            timestamp: 1,
        })
    }
    let manager = fixture.session.session_manager();
    let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    manager
        .append_message(user_msg("first user"))
        .expect("append");
    let target = manager
        .append_message(AgentMessage::Assistant(faux_assistant_message(
            "first assistant",
            FauxAssistantOptions::default(),
        )))
        .expect("append");
    manager
        .append_message(user_msg("second user"))
        .expect("append");
    let original_leaf = manager
        .append_message(AgentMessage::Assistant(faux_assistant_message(
            "second assistant",
            FauxAssistantOptions::default(),
        )))
        .expect("append");
    (target, original_leaf)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn navigate_tree_during_manual_compaction_is_rejected_9179() {
    use rpi::core::compaction_runner::CompactionEvent;

    // A slow summary stream holds the compaction runner open after
    // CompactionStart (the same window the upstream deferred compaction
    // creates — deterministic race). The seeded conversation can also need
    // a turn-prefix summarization before the main summary, so the queue
    // carries several slow responses.
    let slow_summary = || {
        faux_assistant_message(
            format!("SUMMARY {}", "detail ".repeat(40)).as_str(),
            FauxAssistantOptions::default(),
        )
        .into()
    };
    let settings = r#"{"compaction": {"reserveTokens": 100, "keepRecentTokens": 10}}"#;
    let fixture = session_fixture(
        vec![slow_summary(), slow_summary(), slow_summary()],
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        Some(settings),
    )
    .await;
    {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        for text in ["q one", "a one", "q two"] {
            let message = if text.starts_with('q') {
                AgentMessage::User(rpi_ai::types::UserMessage {
                    role: rpi_ai::types::UserRole::User,
                    content: rpi_ai::types::UserContent::Text("x".repeat(200)),
                    timestamp: 1,
                })
            } else {
                AgentMessage::Assistant(faux_assistant_message(
                    "y".repeat(200),
                    FauxAssistantOptions::default(),
                ))
            };
            manager.append_message(message).expect("append");
        }
    }
    let (target, original_leaf) = seed_navigation_conversation(&fixture);

    // Navigate the moment the compaction is observably in flight. The
    // leaf observation happens inside the spawn — still during the
    // compaction drip (the compact() await below settles it).
    type NavOutcome = Option<(
        Result<rpi::core::agent_session::NavigateTreeResult, rpi::RpiError>,
        Option<String>,
    )>;
    let navigation_outcome: Arc<Mutex<NavOutcome>> = Arc::new(Mutex::new(None));
    let nav_session = fixture.session.clone();
    let nav_target = target.clone();
    let outcome_slot = navigation_outcome.clone();
    let unsubscribe = fixture.session.subscribe(Arc::new(move |event| {
        if let rpi::core::agent_session::AgentSessionEvent::Compaction(inner) = event
            && matches!(*inner, CompactionEvent::CompactionStart { .. })
        {
            assert!(
                !nav_session.is_idle(),
                "compaction must be in flight at CompactionStart"
            );
            let session = nav_session.clone();
            let target = nav_target.clone();
            let slot = outcome_slot.clone();
            tokio::spawn(async move {
                let outcome = session
                    .navigate_tree(
                        &target,
                        rpi::core::agent_session::NavigateTreeOptions {
                            summarize: false,
                            custom_instructions: None,
                            replace_instructions: false,
                            label: None,
                        },
                    )
                    .await;
                let leaf_after_reject = {
                    let manager = session.session_manager();
                    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
                    manager.get_leaf_id().map(str::to_owned)
                };
                *slot.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((outcome, leaf_after_reject));
            });
        }
    }));

    fixture.session.compact(None).await.expect("compact ok");

    // The navigation was rejected with the upstream message and never moved
    // the leaf (observed inside the compaction window, above).
    let (outcome, leaf_after_reject) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(outcome) = navigation_outcome
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                return outcome;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("navigation outcome reported");
    let error = outcome.expect_err("navigation during compaction must be rejected");
    assert_eq!(
        error.raw_message(),
        "Wait for the current compaction or tree navigation to finish before navigating the session tree."
    );
    assert_eq!(leaf_after_reject.as_deref(), Some(original_leaf.as_str()));
    // The compaction appended to the original leaf (#9178 assertions).
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let entries = manager.get_entries();
        let last = entries.last().expect("entries");
        match last.known() {
            Some(rpi_agent::session::SessionEntry::Compaction(compaction)) => {
                assert_eq!(
                    compaction.parent_id.as_deref(),
                    Some(original_leaf.as_str())
                );
            }
            other => panic!("expected trailing compaction entry, got {other:?}"),
        }
    }
    let messages: Vec<String> = fixture
        .session
        .messages()
        .into_iter()
        .map(|m| match m {
            AgentMessage::Assistant(assistant) => {
                rpi_ai::utils::text::content_text_assistant(&assistant.content, "")
            }
            _ => String::new(),
        })
        .collect();
    assert!(
        messages
            .iter()
            .any(|text| text.contains("second assistant")),
        "compacted context still contains the latest assistant message"
    );
    let _ = unsubscribe;
}

/// V111-04 R2-B17 (#12186): two prompts racing for an idle session claim
/// the run once; the loser queues through `streamingBehavior` instead of
/// starting a second run, and both turns land in the transcript.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_prompts_on_idle_session_claim_once_and_queue_the_loser() {
    use rpi::core::extensions::StreamingBehavior;

    let gate = Arc::new(tokio::sync::Notify::new());
    let fixture = session_fixture(
        vec![assistant("first"), assistant("second")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    fixture.provider.hold_next_response(gate.clone());
    let releaser_session = fixture.session.clone();
    let releaser_gate = gate.clone();
    let releaser = tokio::spawn(async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !releaser_session.is_streaming() {
            assert!(
                std::time::Instant::now() < deadline,
                "first prompt never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        releaser_gate.notify_one();
    });

    let session = fixture.session.clone();
    let second = async move {
        session
            .prompt(
                "two",
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    ..Default::default()
                },
            )
            .await
    };
    let (first_result, second_result) = tokio::join!(
        fixture.session.prompt("one", PromptOptions::default()),
        second,
    );
    releaser.await.expect("releaser");
    first_result.expect("first prompt");
    second_result.expect("second prompt queued");
    fixture.session.wait_for_idle().await;

    let user_texts: Vec<String> = fixture
        .session
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::User(user) => {
                Some(rpi_ai::utils::text::content_text_user(&user.content, ""))
            }
            _ => None,
        })
        .collect();
    assert_eq!(user_texts, vec!["one".to_owned(), "two".to_owned()]);
}

/// V111-04 R2-B17: the same race without `streamingBehavior` rejects the
/// loser with the actionable busy error instead of starting a second run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_prompt_without_streaming_behavior_is_rejected() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let fixture = session_fixture(
        vec![assistant("first")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    fixture.provider.hold_next_response(gate.clone());
    let first_session = fixture.session.clone();
    let first =
        tokio::spawn(async move { first_session.prompt("one", PromptOptions::default()).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !fixture.session.is_streaming() {
        assert!(
            std::time::Instant::now() < deadline,
            "first prompt never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let error = fixture
        .session
        .prompt("two", PromptOptions::default())
        .await
        .expect_err("busy prompt rejected");
    assert!(
        error
            .raw_message()
            .contains("Agent is already processing. Specify streamingBehavior"),
        "{}",
        error.raw_message()
    );
    gate.notify_one();
    first.await.expect("join").expect("first prompt");
    fixture.session.wait_for_idle().await;
}

/// V111-04 R2-B17: an authentication failure during prompt preflight
/// releases the busy claim, so a retry reports the auth error rather than
/// being treated as a streaming prompt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_auth_failure_releases_the_busy_claim() {
    let model = rpi_ai::types::Model {
        id: "m1".to_owned(),
        name: "Missing Provider Model".to_owned(),
        api: rpi_ai::types::ApiKind::from(rpi_ai::types::ApiKind::OPENAI_COMPLETIONS),
        provider: "missing-provider".to_owned(),
        base_url: "https://example.com/v1".to_owned(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![rpi_ai::types::InputModality::Text],
        input_limits: None,
        cost: Default::default(),
        prompt_cache: None,
        context_window: 128_000,
        max_tokens: 8_192,
        headers: None,
        compat: None,
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        rank: None,
        label: None,
    };
    let fixture = session_fixture_full(FixtureConfig {
        model: FixtureModel::Explicit(Box::new(model)),
        ..FixtureConfig::new(Vec::new(), FauxProviderOptions::default(), None)
    })
    .await;
    let first = fixture
        .session
        .prompt("hello", PromptOptions::default())
        .await
        .expect_err("auth failure");
    assert!(
        first.raw_message().contains("No API key found"),
        "{}",
        first.raw_message()
    );
    assert!(!fixture.session.is_streaming(), "busy claim released");
    let second = fixture
        .session
        .prompt("again", PromptOptions::default())
        .await
        .expect_err("still auth failure, not busy");
    assert!(
        second.raw_message().contains("No API key found"),
        "retry reports auth failure rather than busy: {}",
        second.raw_message()
    );
}

/// V111-04 R2-B04 (`resolveTreeNavigationTarget`, agent-session.ts:402-412
/// @ 23b38e60): selecting the leaf user or custom message moves the leaf to
/// its parent and returns the text for the editor instead of being a no-op.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn navigate_tree_leaf_user_message_moves_to_parent_and_returns_text() {
    let fixture = session_fixture(Vec::new(), FauxProviderOptions::default(), None).await;
    let (root_user, parent_assistant, leaf_user) = {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        // Drop the startup model/thinking entries so the user message is the root.
        manager
            .new_session(rpi::core::session_manager::NewSessionOptions::default())
            .expect("reset session");
        let root = manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("root question".to_owned()),
                timestamp: 1,
            }))
            .expect("root user");
        let parent = manager
            .append_message(AgentMessage::Assistant(faux_assistant_message(
                "first answer",
                FauxAssistantOptions::default(),
            )))
            .expect("assistant");
        let leaf = manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("leaf question".to_owned()),
                timestamp: 2,
            }))
            .expect("leaf user");
        (root, parent, leaf)
    };
    assert_eq!(
        fixture
            .session
            .session_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_leaf_id(),
        Some(leaf_user.as_str())
    );

    // Selecting the current leaf (a user message) is not a no-op: the leaf
    // moves to its parent and the text goes back to the editor.
    let result = fixture
        .session
        .navigate_tree(
            &leaf_user,
            rpi::core::agent_session::NavigateTreeOptions::default(),
        )
        .await
        .expect("navigate");
    assert!(!result.cancelled);
    assert_eq!(result.editor_text.as_deref(), Some("leaf question"));
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(manager.get_leaf_id(), Some(parent_assistant.as_str()));
    }

    // Navigating to the root user message resets the leaf to `None`.
    let result = fixture
        .session
        .navigate_tree(
            &root_user,
            rpi::core::agent_session::NavigateTreeOptions::default(),
        )
        .await
        .expect("navigate root");
    assert_eq!(result.editor_text.as_deref(), Some("root question"));
    assert_eq!(
        fixture
            .session
            .session_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_leaf_id(),
        None,
        "root navigation clears the leaf"
    );
}

/// V111-04 R2-B04: a selected leaf user message leaves the context too, so
/// it is included in `entriesToSummarize` and the summary attaches to its
/// parent (`commonAncestorId`); navigating to the root uses an empty target
/// path and attaches the summary at the root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn navigate_tree_leaf_user_summary_covers_the_selected_message() {
    let fixture = session_fixture(
        vec![assistant("leaf summary")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    let (root_user, parent_assistant, leaf_user) = {
        let manager = fixture.session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        // Drop the startup model/thinking entries so the user message is the root.
        manager
            .new_session(rpi::core::session_manager::NewSessionOptions::default())
            .expect("reset session");
        let root = manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("root question".to_owned()),
                timestamp: 1,
            }))
            .expect("root user");
        let parent = manager
            .append_message(AgentMessage::Assistant(faux_assistant_message(
                "first answer",
                FauxAssistantOptions::default(),
            )))
            .expect("assistant");
        let leaf = manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("leaf question".to_owned()),
                timestamp: 2,
            }))
            .expect("leaf user");
        (root, parent, leaf)
    };

    let result = fixture
        .session
        .navigate_tree(
            &leaf_user,
            rpi::core::agent_session::NavigateTreeOptions {
                summarize: true,
                ..Default::default()
            },
        )
        .await
        .expect("navigate with summary");
    let summary_id = result.summary_entry_id.expect("summary entry written");
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let summary = manager
            .get_entry(&summary_id)
            .and_then(|entry| entry.known().cloned())
            .expect("summary entry");
        match summary {
            rpi_agent::session::SessionEntry::BranchSummary(summary) => {
                assert_eq!(
                    summary.parent_id.as_deref(),
                    Some(parent_assistant.as_str()),
                    "summary attaches at the selected message's parent"
                );
            }
            other => panic!("expected branch summary, got {other:?}"),
        }
    }
    let summarized = fixture
        .ai_provider
        .contexts_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last()
        .map(|context| serde_json::to_string(&context.messages).expect("serialize"))
        .expect("summary request");
    assert!(
        summarized.contains("leaf question"),
        "the selected leaf user message is summarized: {summarized}"
    );
    assert!(
        !summarized.contains("first answer"),
        "the retained branch is not summarized: {summarized}"
    );

    // Root navigation: the target path is empty, so the whole old branch
    // (including the root user message) is summarized and the summary
    // attaches at the root.
    fixture
        .provider
        .append_responses(vec![assistant("root summary")]);
    let result = fixture
        .session
        .navigate_tree(
            &root_user,
            rpi::core::agent_session::NavigateTreeOptions {
                summarize: true,
                ..Default::default()
            },
        )
        .await
        .expect("navigate to root with summary");
    let summary_id = result.summary_entry_id.expect("root summary entry");
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let summary = manager
            .get_entry(&summary_id)
            .and_then(|entry| entry.known().cloned())
            .expect("root summary entry");
        match summary {
            rpi_agent::session::SessionEntry::BranchSummary(summary) => {
                assert_eq!(summary.parent_id, None, "root summary has no parent");
            }
            other => panic!("expected branch summary, got {other:?}"),
        }
    }
    let summarized = fixture
        .ai_provider
        .contexts_seen()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last()
        .map(|context| serde_json::to_string(&context.messages).expect("serialize"))
        .expect("root summary request");
    assert!(
        summarized.contains("root question"),
        "root navigation summarizes the full old branch: {summarized}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_navigation_while_first_pending_is_rejected_9179() {
    // Upstream "rejects a second navigation while the first is waiting":
    // the first navigation's branch summarization holds
    // `branch_summary_abort` (isCompacting), so a concurrent navigation is
    // rejected. The faux provider's first call IS the branch summary —
    // call_count >= 1 proves the abort cell was set.
    let fixture = session_fixture(
        vec![
            faux_assistant_message(
                format!("BRANCH SUMMARY {}", "detail ".repeat(40)).as_str(),
                FauxAssistantOptions::default(),
            )
            .into(),
        ],
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        None,
    )
    .await;
    let (target, original_leaf) = seed_navigation_conversation(&fixture);

    let first_session = fixture.session.clone();
    let first_target = target.clone();
    let first_navigation = tokio::spawn(async move {
        first_session
            .navigate_tree(
                &first_target,
                rpi::core::agent_session::NavigateTreeOptions {
                    summarize: true,
                    custom_instructions: None,
                    replace_instructions: false,
                    label: None,
                },
            )
            .await
    });

    // Wait until the first navigation reached its model stream.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fixture.provider.call_count() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "summary never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        fixture.session.is_compacting(),
        "branch summary in flight must hold isCompacting"
    );

    let second = fixture
        .session
        .navigate_tree(
            &target,
            rpi::core::agent_session::NavigateTreeOptions {
                summarize: false,
                custom_instructions: None,
                replace_instructions: false,
                label: None,
            },
        )
        .await;
    let error = second.expect_err("second navigation must be rejected");
    assert_eq!(
        error.raw_message(),
        "Wait for the current compaction or tree navigation to finish before navigating the session tree."
    );
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(manager.get_leaf_id(), Some(original_leaf.as_str()));
    }

    // The first navigation completes: the abandoned branch was summarized
    // (`summarize: true`), so the new leaf is the branch-summary entry
    // attached to the navigation target — off the original leaf either way.
    let first = tokio::time::timeout(Duration::from_secs(30), first_navigation)
        .await
        .expect("first navigation finished")
        .expect("join ok")
        .expect("first navigation ok");
    assert!(!first.cancelled);
    {
        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let leaf_id = manager.get_leaf_id().expect("leaf").to_owned();
        assert_ne!(leaf_id, original_leaf);
        match manager.get_entry(&leaf_id).as_ref().and_then(|e| e.known()) {
            Some(rpi_agent::session::SessionEntry::BranchSummary(summary)) => {
                assert_eq!(summary.parent_id.as_deref(), Some(target.as_str()));
            }
            other => panic!("expected branch-summary leaf, got {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aborted_navigation_cannot_install_its_late_summary() {
    let fixture = session_fixture(
        vec![assistant(&"summary ".repeat(400))],
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        None,
    )
    .await;
    let (target, original_leaf) = seed_navigation_conversation(&fixture);
    let session = fixture.session.clone();
    let navigation = tokio::spawn(async move {
        session
            .navigate_tree(
                &target,
                rpi::core::agent_session::NavigateTreeOptions {
                    summarize: true,
                    ..Default::default()
                },
            )
            .await
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fixture.provider.call_count() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "summary never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fixture.session.abort_branch_summary();
    let result = tokio::time::timeout(Duration::from_secs(10), navigation)
        .await
        .expect("navigation settles")
        .expect("join")
        .expect("navigation result");
    assert!(result.cancelled && result.aborted);
    let manager = fixture.session.session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(manager.get_leaf_id(), Some(original_leaf.as_str()));
    assert!(!manager.get_entries().iter().any(|entry| {
        matches!(
            entry.known(),
            Some(rpi_agent::session::SessionEntry::BranchSummary(_))
        )
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn next_prompt_records_live_thinking_on_the_navigated_branch() {
    use rpi_agent::types::ThinkingLevel;

    let fixture = session_fixture(
        vec![assistant("after navigation")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    let (target, _) = seed_navigation_conversation(&fixture);
    fixture.session.set_thinking_level(ThinkingLevel::Medium);
    fixture
        .session
        .navigate_tree(
            &target,
            rpi::core::agent_session::NavigateTreeOptions::default(),
        )
        .await
        .expect("navigate");
    fixture
        .session
        .prompt("after navigation", Default::default())
        .await
        .expect("prompt");
    fixture.session.wait_for_idle().await;

    let manager = fixture.session.session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    let thinking = manager
        .get_branch(None)
        .into_iter()
        .find_map(|entry| match entry.known() {
            Some(rpi_agent::session::SessionEntry::ThinkingLevelChange(change)) => {
                Some(change.clone())
            }
            _ => None,
        })
        .expect("live thinking recorded on the new branch");
    assert_eq!(thinking.thinking_level, "medium");
    assert!(
        manager
            .get_branch(None)
            .iter()
            .any(|entry| entry.id() == thinking.id)
    );
}

/// V16-03 FR-A R3 (canonical projection authority): once
/// `_installAgentRequestProjection` is in place, a direct
/// `agent.setState(messages)` assignment no longer reaches the provider
/// request — the SessionManager projection is rebuilt at request time.
/// Upstream basis: agent-session.ts:760-806 @ b4afdddf.
#[tokio::test]
async fn prepare_request_projection_overrides_direct_state_messages() {
    let fixture =
        session_fixture(vec![assistant("ok")], FauxProviderOptions::default(), None).await;
    let session = &fixture.session;

    // Canonical session state: one persisted user message.
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(AgentMessage::User(rpi_ai::types::UserMessage {
                role: rpi_ai::types::UserRole::User,
                content: rpi_ai::types::UserContent::Text("canonical".to_owned()),
                timestamp: 1,
            }))
            .expect("append canonical");
    }

    // Direct assignment that must NOT become the request context.
    session.agent().set_messages(vec![AgentMessage::Assistant(
        rpi_ai::types::AssistantMessage {
            role: rpi_ai::types::AssistantRole::Assistant,
            content: vec![rpi_ai::types::AssistantContent::Text(
                rpi_ai::types::TextContent {
                    text: "bogus direct assignment".to_owned(),
                    text_signature: None,
                },
            )],
            api: "faux".into(),
            provider: "faux".to_owned(),
            model: "faux-1".to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: rpi_ai::types::Usage::default(),
            stop_reason: rpi_ai::types::StopReason::Stop,
            error_message: None,
            timestamp: 2,
            deferred: None,
            end_turn: None,
            raw_stop_reason: None,
            duration_ms: None,
        },
    )]);

    let hook = session
        .agent()
        .prepare_request()
        .expect("canonical request projection installed");
    let state = session.agent().state();
    let update = hook(
        rpi_agent::PrepareRequestContext {
            context: rpi_agent::AgentContext {
                messages: state.messages.clone(),
                tools: None,
            },
            model: state.model.clone(),
            thinking_level: state.thinking_level,
        },
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("prepare request update");

    let messages = update.context.expect("replaced context").messages;
    assert_eq!(messages.len(), 1, "projection only: {messages:?}");
    match &messages[0] {
        AgentMessage::User(user) => match &user.content {
            rpi_ai::types::UserContent::Text(text) => assert_eq!(text, "canonical"),
            other => panic!("expected text content, got {other:?}"),
        },
        other => panic!("expected canonical user message, got {other:?}"),
    }

    // Agent state itself keeps the direct assignment until `refreshContext`.
    assert!(matches!(
        session.agent().state().messages[0],
        AgentMessage::Assistant(_)
    ));
    session.refresh_context();
    assert!(matches!(
        session.agent().state().messages[0],
        AgentMessage::User(_)
    ));
}

/// V16-03 FR-D R3 (R3.4.3): work requested while `agent_settled` handlers
/// are running waits until every handler finished; the requested run must
/// not re-enter the agent inside the same settlement notification.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_settled_handlers_defer_requested_runs() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::sync::{mpsc, oneshot};

    struct SettledGate {
        entered: mpsc::UnboundedSender<()>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
        settled_dispatches: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl rpi::core::extensions::ExtensionRunner for SettledGate {
        fn has_handlers(&self, event_type: &str) -> bool {
            event_type == "agent_settled"
        }

        async fn emit(&self, event_type: &str) {
            if event_type != "agent_settled" {
                return;
            }
            self.settled_dispatches.fetch_add(1, AtomicOrdering::SeqCst);
            let _ = self.entered.send(());
            let release = self
                .release
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(release) = release {
                let _ = release.await;
            }
        }
    }

    // Fixture: faux provider with two scripted assistant turns.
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
    provider.set_responses(vec![assistant("one"), assistant("two")]);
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
    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: Some(model_runtime.clone()),
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("services");

    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let settled_dispatches = Arc::new(AtomicUsize::new(0));
    let runner_ref = rpi::core::extensions::new_extension_runner_ref(Arc::new(SettledGate {
        entered: entered_tx,
        release: Mutex::new(Some(release_rx)),
        settled_dispatches: settled_dispatches.clone(),
    }));

    let session_manager = Arc::new(Mutex::new(
        SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
            .expect("in-memory session"),
    ));
    let mut agent_options = rpi_agent::AgentOptions::new(provider.stream_fn());
    agent_options.initial_state.model = Some(model);
    let session = AgentSession::new(rpi::core::agent_session::AgentSessionConfig {
        agent: Arc::new(rpi_agent::agent::Agent::new(agent_options)),
        session_manager,
        cwd: cwd.to_string_lossy().into_owned(),
        scoped_models: Vec::new(),
        resource_loader: services.resource_loader.clone(),
        custom_tools: Vec::new(),
        model_runtime,
        initial_active_tool_names: None,
        uses_default_tools: false,
        default_tool_modifiers: Vec::new(),
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_runner_ref: runner_ref,
        session_start_event: rpi::core::extensions::SessionStartEvent {
            reason: rpi::core::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        },
        cache_warmer: None,
        http_dispatcher: None,
    });

    let run_session = session.clone();
    let prompt_task = tokio::spawn(async move {
        run_session
            .prompt("go", PromptOptions::default())
            .await
            .expect("prompt");
    });

    entered_rx.recv().await.expect("agent_settled dispatched");
    // The settled handler is running now: no re-entrant run yet, and the
    // session observes idle (upstream contract).
    assert_eq!(ai_provider.faux().call_count(), 1, "no re-entrant request");
    assert!(session.is_idle(), "handler observes is_idle() == true");

    // A request made from the settled handler is deferred until every
    // settled handler finished.
    session
        .prompt("deferred", PromptOptions::default())
        .await
        .expect("deferred prompt accepted");
    assert_eq!(
        ai_provider.faux().call_count(),
        1,
        "deferred request did not start inside settlement"
    );

    release_tx.send(()).expect("release settled handler");
    prompt_task.await.expect("prompt task");
    session.wait_for_idle().await;

    assert_eq!(
        ai_provider.faux().call_count(),
        2,
        "deferred request ran after settlement"
    );
    assert!(settled_dispatches.load(AtomicOrdering::SeqCst) >= 2);
}

/// V17-06 FR-C (R3.6.3, #10607): `agent_settled` carries `aborted` on the
/// session event and the JSON wire — a mid-run abort request reports
/// `true`, a normal completion `false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_settled_aborted_matrix_on_session_and_json_faces() {
    // Normal completion.
    let normal = session_fixture(
        vec![assistant("done")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    normal
        .session
        .prompt("hi", PromptOptions::default())
        .await
        .expect("prompt");
    normal.session.wait_for_idle().await;
    let settled = serde_json::to_value(
        normal
            .events_of_type("agent_settled")
            .last()
            .expect("agent_settled emitted"),
    )
    .expect("serialize");
    assert_eq!(
        settled,
        serde_json::json!({"type": "agent_settled", "aborted": false})
    );

    // Mid-run abort request (the `_agentRunAbortRequested` source read at
    // emission, agent-session.ts:1083).
    let aborted = session_fixture(
        vec![assistant("done")],
        FauxProviderOptions::default(),
        None,
    )
    .await;
    let session = aborted.session.clone();
    let _unsubscribe = aborted.session.subscribe(Arc::new(move |event| {
        if let AgentSessionEvent::Agent(agent_event) = &event
            && matches!(
                agent_event.as_ref(),
                rpi_agent::types::AgentEvent::MessageEnd { .. }
            )
        {
            session.request_abort();
        }
    }));
    aborted
        .session
        .prompt("hi", PromptOptions::default())
        .await
        .expect("prompt");
    aborted.session.wait_for_idle().await;
    let settled = serde_json::to_value(
        aborted
            .events_of_type("agent_settled")
            .last()
            .expect("agent_settled emitted"),
    )
    .expect("serialize");
    assert_eq!(
        settled,
        serde_json::json!({"type": "agent_settled", "aborted": true})
    );
}

// ---------------------------------------------------------------------------
// V16-13 FR-C: defaultTools merge/reload differential + CLI override
// ---------------------------------------------------------------------------

fn sorted_active(session: &rpi::core::agent_session::AgentSession) -> Vec<String> {
    let mut names = session.get_active_tool_names();
    names.sort();
    names
}

fn write_default_tools(fixture: &SessionFixture, tools: &[&str]) {
    let json = serde_json::json!({ "defaultTools": tools });
    std::fs::write(
        fixture.agent_dir.join("settings.json"),
        serde_json::to_string(&json).expect("settings json"),
    )
    .expect("write settings");
}

/// `defaultTools` is resolved at session creation; `/reload` activates tools
/// newly added to the setting, keeps removed ones active, and keeps
/// session-disabled tools disabled unless the setting newly adds them
/// (agent-session.ts:3616-3634 @ db6cc71dc).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reload_activates_tools_newly_added_to_default_tools() {
    let fixture = session_fixture(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["read", "bash"]}"#),
    )
    .await;
    assert_eq!(
        sorted_active(&fixture.session),
        vec!["bash".to_string(), "read".to_string()]
    );

    // Added tool → activated.
    write_default_tools(&fixture, &["read", "bash", "edit"]);
    fixture.session.reload().await;
    assert_eq!(
        sorted_active(&fixture.session),
        vec!["bash".to_string(), "edit".to_string(), "read".to_string()]
    );

    // Removed tool → stays active.
    write_default_tools(&fixture, &["read", "bash"]);
    fixture.session.reload().await;
    assert!(
        sorted_active(&fixture.session).contains(&"edit".to_string()),
        "removed defaultTools stay active"
    );

    // Disabled during the session → stays disabled on an unchanged setting.
    fixture
        .session
        .set_active_tools_by_name(vec!["read".to_string()]);
    fixture.session.reload().await;
    assert_eq!(sorted_active(&fixture.session), vec!["read".to_string()]);

    // A setting cycle that newly adds the tool re-activates it.
    write_default_tools(&fixture, &["read", "write"]);
    fixture.session.reload().await;
    assert_eq!(
        sorted_active(&fixture.session),
        vec!["read".to_string(), "write".to_string()]
    );
    write_default_tools(&fixture, &["read", "write", "bash"]);
    fixture.session.reload().await;
    assert!(
        sorted_active(&fixture.session).contains(&"bash".to_string()),
        "a newly added setting re-activates a session-disabled tool"
    );
}

/// `--tools` `+name`/`-name` entries adjust the `defaultTools` selection
/// instead of replacing it (v1.1.0 `04b97ef00`; sdk.ts:281-294). A plain
/// list stays a literal allowlist and overrides `defaultTools` including
/// across reload; `--no-tools`/`--no-builtin-tools` still win.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_cli_modifiers_adjust_default_tools_selection() {
    // A list of only modifiers changes the setting's selection. The resolved
    // `defaultTools` list keeps its order; `+read` appends the new tool.
    let fixture = session_fixture_cli(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["bash", "edit"]}"#),
        Some(vec!["+read".to_string()]),
        None,
    )
    .await;
    assert_eq!(
        sorted_active(&fixture.session),
        vec!["bash".to_string(), "edit".to_string(), "read".to_string()]
    );

    // `-name` removes a tool from the setting's selection.
    let fixture = session_fixture_cli(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["bash", "edit"]}"#),
        Some(vec!["-edit".to_string()]),
        None,
    )
    .await;
    assert_eq!(sorted_active(&fixture.session), vec!["bash".to_string()]);

    // A plain list replaces the setting (and cannot be overridden by a later
    // reload of the setting).
    let fixture = session_fixture_cli(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["bash", "edit"]}"#),
        Some(vec!["read".to_string()]),
        None,
    )
    .await;
    assert_eq!(sorted_active(&fixture.session), vec!["read".to_string()]);
    write_default_tools(&fixture, &["read", "bash"]);
    fixture.session.reload().await;
    assert_eq!(
        sorted_active(&fixture.session),
        vec!["read".to_string()],
        "a plain allowlist stays in charge across reload"
    );

    // `--no-tools` wins over the setting too.
    let fixture = session_fixture_cli(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["bash", "edit"]}"#),
        None,
        Some(rpi::sdk::NoTools::All),
    )
    .await;
    assert!(sorted_active(&fixture.session).is_empty());

    // `--no-builtin-tools` also suppresses the setting's selection.
    let fixture = session_fixture_cli(
        Vec::new(),
        FauxProviderOptions::default(),
        Some(r#"{"defaultTools": ["bash", "edit"]}"#),
        None,
        Some(rpi::sdk::NoTools::Builtin),
    )
    .await;
    assert!(sorted_active(&fixture.session).is_empty());
}

// ---------------------------------------------------------------------------
// 6f2f164ab / bd3c9b823: resume loadout restore
// ---------------------------------------------------------------------------

/// A custom SDK tool with `name` (active by default).
struct NamedTool(&'static str);

#[async_trait::async_trait]
impl rpi_agent::types::AgentTool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn label(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "named test tool"
    }
    fn parameters(&self) -> &Value {
        static PARAMETERS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        PARAMETERS.get_or_init(|| serde_json::json!({ "type": "object", "properties": {} }))
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: Value,
        _signal: tokio_util::sync::CancellationToken,
        _on_update: Option<rpi_agent::types::AgentToolUpdateCallback>,
    ) -> Result<rpi_agent::types::AgentToolResult, rpi_agent::AgentError> {
        Ok(rpi_agent::types::AgentToolResult::default())
    }
}

async fn resume_session_with_loadout(
    declarations: &[(Vec<&str>, Vec<&str>)],
    initial_active: Option<Vec<String>>,
    uses_default_tools: bool,
    modifiers: Vec<String>,
    custom_tools: Vec<Arc<dyn rpi_agent::types::AgentTool>>,
) -> AgentSession {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(FauxProviderOptions::default());
    let model = provider.get_model(None).expect("faux model");
    let model_runtime = rpi::core::model_runtime::ModelRuntime::create(CreateModelRuntimeOptions {
        credentials: None,
        auth_path: Some(agent_dir.join("auth.json")),
        models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
        ..Default::default()
    })
    .await;
    model_runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider.clone())))
        .await
        .expect("register faux provider");
    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: Some(model_runtime.clone()),
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("services");

    let tool = |name: &str| -> rpi_ai::types::Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "description": format!("{name} tool"),
            "parameters": {"type": "object", "properties": {}}
        }))
        .expect("tool")
    };
    let mut session_manager = SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
        .expect("in-memory session");
    for (added, removed) in declarations {
        session_manager
            .append_message(AgentMessage::System(rpi_ai::types::SystemMessage {
                role: Default::default(),
                content: rpi_ai::types::SystemContent::Text("prompt".to_owned()),
                sections: None,
                tools_added: Some(added.iter().map(|name| tool(name)).collect()),
                tools_removed: if removed.is_empty() {
                    None
                } else {
                    Some(
                        removed
                            .iter()
                            .map(|name| rpi_ai::types::ToolReference {
                                name: (*name).to_owned(),
                            })
                            .collect(),
                    )
                },
                timestamp: 1,
            }))
            .expect("append declaration");
    }

    let mut agent_options = rpi_agent::AgentOptions::new(provider.stream_fn());
    agent_options.initial_state.model = Some(model);
    AgentSession::new(rpi::core::agent_session::AgentSessionConfig {
        agent: Arc::new(rpi_agent::agent::Agent::new(agent_options)),
        session_manager: Arc::new(Mutex::new(session_manager)),
        cwd: cwd.to_string_lossy().into_owned(),
        scoped_models: Vec::new(),
        resource_loader: services.resource_loader.clone(),
        custom_tools,
        model_runtime,
        initial_active_tool_names: initial_active,
        uses_default_tools,
        default_tool_modifiers: modifiers,
        allowed_tool_names: None,
        excluded_tool_names: None,
        extension_runner_ref: rpi::core::extensions::new_extension_runner_ref(Arc::new(
            rpi::core::extensions::NoopExtensionRunner::default(),
        )),
        session_start_event: rpi::core::extensions::SessionStartEvent {
            reason: rpi::core::extensions::SessionStartReason::Resume,
            previous_session_file: None,
        },
        cache_warmer: None,
        http_dispatcher: None,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_tool_selection_wins_over_the_recorded_loadout() {
    let session = resume_session_with_loadout(
        &[(vec!["read", "grep"], vec![])],
        Some(vec!["read".to_owned(), "write".to_owned()]),
        false,
        Vec::new(),
        Vec::new(),
    )
    .await;
    let mut active = session.get_active_tool_names();
    active.sort();
    assert_eq!(active, vec!["read", "write"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_applies_tool_modifiers_to_the_recorded_loadout() {
    let session = resume_session_with_loadout(
        &[(vec!["read", "bash"], vec![])],
        None,
        true,
        vec!["+grep".to_owned(), "-bash".to_owned()],
        Vec::new(),
    )
    .await;
    let mut active = session.get_active_tool_names();
    active.sort();
    assert_eq!(active, vec!["grep", "read"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_tool_reconcile_keeps_existing_order_and_appends_new_tools() {
    let session = resume_session_with_loadout(
        &[],
        Some(vec!["read".to_owned(), "grep".to_owned()]),
        false,
        Vec::new(),
        Vec::new(),
    )
    .await;
    assert_eq!(session.get_active_tool_names(), ["read", "grep"]);
    let original_prompt = session.system_prompt();

    session.set_active_tools_by_name(vec![
        "grep".to_owned(),
        "read".to_owned(),
        "grep".to_owned(),
    ]);
    assert_eq!(session.get_active_tool_names(), ["read", "grep"]);
    assert_eq!(session.system_prompt(), original_prompt);

    session.set_active_tools_by_name(vec![
        "bash".to_owned(),
        "grep".to_owned(),
        "read".to_owned(),
    ]);
    assert_eq!(session.get_active_tool_names(), ["read", "grep", "bash"]);
    session.set_active_tools_by_name(vec!["read".to_owned()]);
    assert_eq!(session.get_active_tool_names(), ["read"]);
}

/// #11996 (agent-session.ts:1612-1617 @ fb0fe823): MCP tools `tool_search`
/// loaded before a resume stay pending across an extension that deactivates
/// only its own loader tool at `session_start` (pi-web-access / pi-subagents
/// in `toolActivation: "auto"`); a loadout that deactivates a tool OF the
/// restored loadout still drops them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deactivating_only_new_tools_keeps_restored_pending_tools() {
    let custom: Vec<Arc<dyn rpi_agent::types::AgentTool>> = vec![Arc::new(NamedTool("late-tool"))];
    // `mcp__docs__search` is recorded but not registered yet: pending.
    let session = resume_session_with_loadout(
        &[(vec!["read", "mcp__docs__search"], vec![])],
        None,
        true,
        Vec::new(),
        custom.clone(),
    )
    .await;
    assert_eq!(session.pending_tool_names(), vec!["mcp__docs__search"]);
    let mut active = session.get_active_tool_names();
    active.sort();
    assert_eq!(active, vec!["late-tool", "read"]);
    // The extension hides only its own loader (activated as newly
    // registered, outside the restored loadout).
    session.set_active_tools_by_name(vec!["read".to_owned()]);
    assert_eq!(session.get_active_tool_names(), vec!["read"]);
    assert_eq!(
        session.pending_tool_names(),
        vec!["mcp__docs__search"],
        "pending MCP tools survive the hidden loader"
    );
    // A loadout that deactivates a restored tool replaces the loadout:
    // the pending tools are dropped.
    let session = resume_session_with_loadout(
        &[(vec!["read", "mcp__docs__search"], vec![])],
        None,
        true,
        Vec::new(),
        custom,
    )
    .await;
    session.set_active_tools_by_name(vec!["late-tool".to_owned()]);
    assert_eq!(session.get_active_tool_names(), vec!["late-tool"]);
    assert!(
        session.pending_tool_names().is_empty(),
        "deactivating `read` drops the restored pending tools"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_activates_unmentioned_tools_but_keeps_removed_ones_inactive() {
    let custom: Vec<Arc<dyn rpi_agent::types::AgentTool>> = vec![Arc::new(NamedTool("late-tool"))];
    let session = resume_session_with_loadout(
        &[(vec!["read", "grep"], vec![]), (vec![], vec!["grep"])],
        None,
        true,
        Vec::new(),
        custom,
    )
    .await;
    let mut active = session.get_active_tool_names();
    active.sort();
    assert_eq!(active, vec!["late-tool", "read"], "grep stays removed");
}

fn queued_test_image(width: u32, height: u32) -> rpi_ai::types::ImageContent {
    use base64::Engine;
    let image = image::DynamicImage::ImageRgba8(image::RgbaImage::new(width, height));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode test image");
    rpi_ai::types::ImageContent {
        data: base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()),
        mime_type: "image/png".to_owned(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_image_only_message_is_resized_at_delivery_and_dequeued() {
    let fixture = session_fixture(
        vec![assistant(&"word ".repeat(400)), assistant("second answer")],
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        None,
    )
    .await;
    let session = fixture.session.clone();
    let prompt_task =
        tokio::spawn(async move { session.prompt("start", Default::default()).await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(fixture.session.is_streaming());
    fixture
        .session
        .steer(
            "",
            Some(vec![queued_test_image(2100, 2100)]),
            rpi::core::extensions::InputSource::Interactive,
        )
        .await
        .expect("image-only steer");
    assert_eq!(fixture.session.pending_message_count(), 1);

    prompt_task.await.expect("prompt task").expect("prompt");
    fixture.session.wait_for_idle().await;
    let message_texts: Vec<String> = fixture
        .session
        .messages()
        .iter()
        .map(|message| match message {
            AgentMessage::User(user) => format!(
                "user:{}",
                rpi_ai::utils::text::content_text_user(&user.content, "")
            ),
            other => format!("{other:?}").chars().take(30).collect(),
        })
        .collect();
    assert_eq!(
        fixture.session.pending_message_count(),
        0,
        "steering={:?}, follow_up={:?}, messages={message_texts:?}",
        fixture.session.get_steering_messages(),
        fixture.session.get_follow_up_messages(),
    );
    let messages = fixture.session.messages();
    let image_message = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::User(user)
                if matches!(
                    &user.content,
                    rpi_ai::types::UserContent::Blocks(blocks)
                        if blocks.iter().any(|block| matches!(block, rpi_ai::types::UserContentBlock::Image(_)))
                ) =>
            {
                Some(user)
            }
            _ => None,
        })
        .expect("queued user message");
    let text = rpi_ai::utils::text::content_text_user(&image_message.content, "");
    assert!(
        text.contains("original 2100x2100, displayed at 2000x2000"),
        "{text}"
    );
}
