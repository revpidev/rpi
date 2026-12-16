//! End-to-end codemode tests (V16-07 FR-C/E/H), ported from
//! `packages/coding-agent/test/suite/agent-session-codemode.test.ts`
//! @ b4afdddf.

use base64::Engine as _;
use futures::FutureExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rpi::core::agent_session::AgentSession;
use rpi::core::extension_actions::bind_session_actions;
use rpi::extensions::codemode::{CodemodeMode, CodemodeSettings};
use rpi_ext_host::api::ExtensionApi;
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_ext_host::types as ext;
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxContent, FauxModelDefinition, FauxProvider,
    FauxProviderOptions, FauxResponseStep, faux_assistant_message, faux_text, faux_tool_call,
};
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rpi-codemode-test-{}-{id}", std::process::id()));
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

fn result_text(result: &rpi_agent::types::AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            rpi_ai::types::ToolResultContent::Text(text) => Some(text.text.clone()),
            rpi_ai::types::ToolResultContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_result(text: &str) -> rpi_agent::types::AgentToolResult {
    rpi_agent::types::AgentToolResult {
        content: vec![rpi_ai::types::ToolResultContent::Text(
            rpi_ai::types::TextContent {
                text: text.to_owned(),
                text_signature: None,
            },
        )],
        details: json!({}),
        ..Default::default()
    }
}

fn extension_tool(
    name: &str,
    description: &str,
    output_schema: Option<Value>,
    execute: ext::ToolExecuteFn,
) -> ext::ToolDefinition {
    ext::ToolDefinition {
        name: name.to_owned(),
        label: name.to_owned(),
        description: description.to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}, "additionalProperties": false}),
        constrained_sampling: None,
        output_schema,
        exposure: ext::ToolExposure::Direct,
        namespace: None,
        annotations: None,
        default_active: None,
        prepare_loadout: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute,
        render_call: None,
        render_result: None,
        reaches_tools: None,
    }
}

/// `echo` and `stats` (the upstream fixture tools).
fn tools_extension() -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api: ExtensionApi| {
        Box::pin(async move {
            let mut echo = extension_tool(
                "echo",
                "Echo text back.\n\nSecond paragraph.",
                None,
                Arc::new(|request, _ctx| {
                    Box::pin(async move {
                        let text = request
                            .params
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        Ok(text_result(&format!("echo: {text}")))
                    })
                }),
            );
            // #10343: codemode shows each tool's prompt guidelines with its
            // declaration; the system prompt rules only cover declared tools.
            echo.prompt_guidelines = Some(vec!["Echo exactly once.".to_owned()]);
            api.register_tool(echo).map_err(|error| error.to_string())?;
            api.register_tool(extension_tool(
                "stats",
                "Return structured stats",
                Some(json!({
                    "type": "object",
                    "properties": { "files": { "type": "number" }, "names": { "type": "array", "items": { "type": "string" } } },
                    "required": ["files", "names"],
                })),
                Arc::new(|_request, _ctx| {
                    Box::pin(async move {
                        Ok(rpi_agent::types::AgentToolResult {
                            content: vec![rpi_ai::types::ToolResultContent::Text(
                                rpi_ai::types::TextContent {
                                    text: "2 files".to_owned(),
                                    text_signature: None,
                                },
                            )],
                            details: json!({}),
                            structured_content: Some(json!({ "files": 2, "names": ["a", "b"] })),
                            ..Default::default()
                        })
                    })
                }),
            ))
            .map_err(|error| error.to_string())?;
            // Deferred tool, reachable only through `tool_search` (FR-E).
            let mut deferred = extension_tool(
                "mcp__dev__search",
                "Search the dev docs index.",
                None,
                Arc::new(|_request, _ctx| Box::pin(async move { Ok(text_result("found")) })),
            );
            deferred.exposure = ext::ToolExposure::Deferred;
            api.register_tool(deferred)
                .map_err(|error| error.to_string())?;
            Ok(())
        }) as _
    });
    InlineExtension::Anonymous(factory)
}

struct Fixture {
    session: AgentSession,
    provider: Arc<FauxProvider>,
    settings: Arc<Mutex<CodemodeSettings>>,
    _tmp: TempDir,
}

async fn session_fixture(initial_mode: CodemodeMode) -> Fixture {
    session_fixture_with(initial_mode, false).await
}

/// Fixture with the built-in `read` tool registered (FR-B: codemode's
/// `tools.read()` resolves image files to image blocks).
async fn session_fixture_with(initial_mode: CodemodeMode, include_read: bool) -> Fixture {
    session_fixture_with_extensions(initial_mode, include_read, Vec::new()).await
}

async fn session_fixture_with_extensions(
    initial_mode: CodemodeMode,
    include_read: bool,
    extra_extensions: Vec<InlineExtension>,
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

    let settings = Arc::new(Mutex::new(CodemodeSettings {
        mode: initial_mode,
        inline_budget: None,
    }));
    let settings_fn = {
        let settings = settings.clone();
        Arc::new(move || settings.lock().unwrap().clone())
    };
    let host = Arc::new(NativeExtensionHost::new(&cwd.to_string_lossy()));
    // V16-13 FR-A: codemode/tool_search are `builtin:<name>` resources.
    let errors = host
        .load_startup_final(
            agent_dir.clone(),
            Vec::new(),
            vec![
                "builtin:codemode".to_owned(),
                "builtin:tool-search".to_owned(),
            ],
            {
                let mut extensions = vec![
                    rpi::extensions::codemode::inline_extension(settings_fn, model_runtime.clone()),
                    rpi::extensions::tool_search::inline_extension(),
                    tools_extension(),
                ];
                extensions.extend(extra_extensions);
                extensions
            },
            false,
            false,
        )
        .await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");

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
        services: Some(services),
        session_manager: Some(session_manager),
        extension_host: Some(host.clone()),
        exclude_tools: if include_read {
            None
        } else {
            Some(vec![
                "read".to_owned(),
                "bash".to_owned(),
                "edit".to_owned(),
                "write".to_owned(),
            ])
        },
        ..Default::default()
    })
    .await
    .expect("create session");
    bind_session_actions(&host, &created.session).await;
    let mut active = vec!["codemode".to_owned(), "echo".to_owned(), "stats".to_owned()];
    if include_read {
        active.push("read".to_owned());
    }
    created.session.set_active_tools_by_name(active);

    Fixture {
        session: created.session,
        provider,
        settings,
        _tmp: tmp,
    }
}

/// Captured request tool declarations: `(name, description)` pairs.
type CapturedTools = Vec<Vec<(String, String)>>;

fn codemode_call(code: &str) -> FauxResponseStep {
    let mut arguments = serde_json::Map::new();
    arguments.insert("code".to_owned(), Value::String(code.to_owned()));
    FauxResponseStep::Message(Box::new(faux_assistant_message(
        FauxContent(vec![faux_tool_call("codemode", arguments, None)]),
        FauxAssistantOptions {
            stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
            ..Default::default()
        },
    )))
}

fn codemode_result(session: &AgentSession) -> rpi_agent::types::AgentToolResult {
    session
        .messages()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            rpi_agent::messages::AgentMessage::ToolResult(result)
                if result.tool_name == "codemode" =>
            {
                Some(rpi_agent::types::AgentToolResult {
                    content: result.content,
                    details: result.details.unwrap_or(Value::Null),
                    structured_content: None,
                    usage: result.usage,
                    is_error: result.is_error.then_some(true),
                    terminate: None,
                })
            }
            _ => None,
        })
        .expect("codemode tool result")
}

async fn run(fixture: &Fixture, code: &str) -> rpi_agent::types::AgentToolResult {
    fixture.provider.set_responses(vec![
        codemode_call(code),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("go", Default::default())
        .await
        .expect("prompt");
    codemode_result(&fixture.session)
}

#[tokio::test]
async fn runs_nested_calls_in_parallel_and_returns_only_the_script_result() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let result = run(
        &fixture,
        r#"
			const [a, b, stats] = await Promise.all([
				tools.echo({ text: "one" }),
				tools.echo({ text: "two" }),
				tools.stats({}),
			]);
			console.log("files", stats.files);
			text(ALL_TOOLS.map((tool) => tool.name).join(","));
			return { a, b, names: stats.names };
		"#,
    )
    .await;

    assert_eq!(result.is_error, None);
    let text = result_text(&result);
    let (header, rest) = text.split_once("Output:\n").expect("header");
    assert!(
        header.starts_with("Script completed\nWall time "),
        "{header}"
    );
    assert_eq!(
        rest.trim_start_matches('\n'),
        // Output item separation (`eb326d265`): with several text items
        // each gets a `==> text N/M <==` header, and `console.*` lines
        // follow the other output in one `<console_output>` block.
        "==> text 1/2 <==\necho,stats,mcp__dev__search\n==> text 2/2 <==\n{\"a\":\"echo: one\",\"b\":\"echo: two\",\"names\":[\"a\",\"b\"]}\n<console_output>\nfiles 2\n</console_output>"
    );
    let calls = result.details["calls"].as_array().expect("calls");
    let statuses: Vec<(&str, &str)> = calls
        .iter()
        .map(|call| {
            (
                call["name"].as_str().unwrap_or_default(),
                call["status"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        vec![("echo", "ok"), ("echo", "ok"), ("stats", "ok")]
    );
    // Nested calls never become transcript tool results.
    let tool_results = fixture
        .session
        .messages()
        .into_iter()
        .filter(|message| matches!(message, rpi_agent::messages::AgentMessage::ToolResult(_)))
        .count();
    assert_eq!(tool_results, 1);
}

#[tokio::test]
async fn presents_callable_tools_per_codemode_mode() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let requests: Arc<Mutex<CapturedTools>> = Arc::new(Mutex::new(Vec::new()));
    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let requests_for_first = requests.clone();
    let prompts_for_first = prompts.clone();
    fixture.provider.set_responses(vec![
        FauxResponseStep::Factory(Box::new(move |context, _options, _state, _model| {
            let tools = rpi_ai::utils::transcript::get_current_tools(&context.messages);
            prompts_for_first.lock().unwrap().push(
                rpi_ai::utils::transcript::get_current_system_prompt(&context.messages),
            );
            requests_for_first.lock().unwrap().push(
                tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.description.clone()))
                    .collect(),
            );
            faux_assistant_message(faux_text("ok"), FauxAssistantOptions::default())
        })),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("on", Default::default())
        .await
        .expect("prompt on");
    let on_tools = requests.lock().unwrap()[0].clone();
    let description = |name: &str| {
        on_tools
            .iter()
            .find(|(tool, _)| tool == name)
            .map(|(_, description)| description.clone())
            .unwrap_or_default()
    };
    // on: declared tools that resolve to a value say how scripts call them,
    // those that resolve to their text say nothing.
    let echo = description("echo");
    assert_eq!(echo, "Echo text back.\n\nSecond paragraph.");
    let stats = description("stats");
    assert!(
        stats.contains("Codemode: `tools.stats(args)` resolves to `{ files, names }`."),
        "{stats}"
    );
    let codemode = description("codemode");
    assert!(
        codemode.starts_with("Run JavaScript in a sandbox:"),
        "{codemode}"
    );
    assert!(!codemode.contains("### `echo`"), "{codemode}");

    // only: codemode lists echo, which stays active but is left out of requests.
    fixture.settings.lock().unwrap().mode = CodemodeMode::Only;
    fixture.session.set_active_tools_by_name(vec![
        "codemode".to_owned(),
        "echo".to_owned(),
        "stats".to_owned(),
    ]);
    let requests_for_second = requests.clone();
    let prompts_for_second = prompts.clone();
    fixture.provider.set_responses(vec![
        FauxResponseStep::Factory(Box::new(move |context, _options, _state, _model| {
            let tools = rpi_ai::utils::transcript::get_current_tools(&context.messages);
            prompts_for_second.lock().unwrap().push(
                rpi_ai::utils::transcript::get_current_system_prompt(&context.messages),
            );
            requests_for_second.lock().unwrap().push(
                tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.description.clone()))
                    .collect(),
            );
            faux_assistant_message(faux_text("ok"), FauxAssistantOptions::default())
        })),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("only", Default::default())
        .await
        .expect("prompt only");
    let only_tools = requests.lock().unwrap()[1].clone();
    let names: Vec<&str> = only_tools.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"codemode"), "{names:?}");
    assert!(!names.contains(&"echo"), "hidden declarations: {names:?}");
    let codemode = only_tools
        .iter()
        .find(|(name, _)| name == "codemode")
        .map(|(_, description)| description.clone())
        .expect("codemode description");
    assert!(
        codemode.starts_with("Run JavaScript in a sandbox:"),
        "{codemode}"
    );
    let only_prompt = prompts.lock().unwrap()[1].clone();
    assert!(only_prompt.contains("<codemode>"), "{only_prompt}");
    assert!(only_prompt.contains("### `echo`"), "{only_prompt}");
    assert!(only_prompt.contains("### `stats`"), "{only_prompt}");
}

#[tokio::test]
async fn keeps_store_values_across_calls() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let first = run(
        &fixture,
        "const next = (load(\"count\") ?? 0) + 1;\nstore(\"count\", next);\nreturn next;",
    )
    .await;
    assert!(
        result_text(&first).trim_end().ends_with('1'),
        "{}",
        result_text(&first)
    );
    let second = run(
        &fixture,
        "const next = (load(\"count\") ?? 0) + 1;\nstore(\"count\", next);\nreturn next;",
    )
    .await;
    assert!(
        result_text(&second).trim_end().ends_with('2'),
        "{}",
        result_text(&second)
    );

    let entries = fixture
        .session
        .session_manager()
        .lock()
        .unwrap()
        .get_branch(None);
    assert!(
        entries
            .iter()
            .any(|entry| entry.raw_value().to_string().contains("codemode-store")),
        "expected codemode-store entries"
    );
}

/// v0.1.6 review P1-3: a successful script without a return value (a body
/// with no `return`, or an `exit()` call) must persist store writes and
/// must not append a bogus "Script error:" block to a completed result.
#[tokio::test]
async fn store_writes_survive_a_value_less_completion() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let no_return = run(&fixture, "store(\"count\", 1);").await;
    assert_eq!(no_return.is_error, None);
    let text = result_text(&no_return);
    assert!(text.starts_with("Script completed\n"), "{text}");
    assert!(!text.contains("Script error:"), "{text}");

    let exited = run(&fixture, "store(\"count\", 2); exit();").await;
    assert_eq!(exited.is_error, None, "{}", result_text(&exited));
    assert!(
        !result_text(&exited).contains("Script error:"),
        "{}",
        result_text(&exited)
    );

    // Both writes landed as codemode-store entries and are visible to the
    // next run.
    let next = run(&fixture, "return load(\"count\");").await;
    assert!(
        result_text(&next).trim_end().ends_with('2'),
        "{}",
        result_text(&next)
    );
}

#[tokio::test]
async fn applies_the_timeout_option_and_rejects_invalid_options() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let timed_out = run(
        &fixture,
        "// @options: {\"timeout_ms\": 200}\nwhile (true) {}",
    )
    .await;
    assert_eq!(timed_out.is_error, Some(true));
    assert!(
        result_text(&timed_out).contains("Script error:\nScript timed out"),
        "{}",
        result_text(&timed_out)
    );

    let invalid = run(&fixture, "// @options: {\"yield\": 1}\ntext(1)").await;
    assert_eq!(invalid.is_error, Some(true));
    assert_eq!(
        result_text(&invalid),
        "@options only supports `max_output_tokens` and `timeout_ms`; got `yield`"
    );
}

#[tokio::test]
async fn reports_script_failures_with_partial_output_and_calls() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let result = run(
        &fixture,
        "text(\"partial\");\nawait tools.echo({ text: \"x\" });\nthrow new Error(\"boom\");",
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let text = result_text(&result);
    assert!(text.starts_with("Script failed\n"), "{text}");
    assert!(
        text.contains("partial\nScript error:\nError: boom"),
        "{text}"
    );
    assert!(text.contains("codemode.js:3"), "{text}");
    assert!(
        text.contains("Tool calls made before the failure (they are not undone): echo (ok)"),
        "{text}"
    );
}
#[tokio::test]
async fn tool_search_loads_deferred_tools_and_keeps_codemode_description_stable() {
    let fixture = session_fixture(CodemodeMode::On).await;
    fixture.session.set_active_tools_by_name(vec![
        "codemode".to_owned(),
        "echo".to_owned(),
        "stats".to_owned(),
        "tool_search".to_owned(),
    ]);
    let codemode_description_before = fixture
        .session
        .agent()
        .state()
        .tools
        .iter()
        .find(|tool| tool.name() == "codemode")
        .map(|tool| tool.description().to_owned())
        .expect("codemode tool");

    let arguments = json!({ "query": "dev docs search" })
        .as_object()
        .cloned()
        .expect("arguments");
    fixture.provider.set_responses(vec![
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            FauxContent(vec![faux_tool_call("tool_search", arguments, None)]),
            FauxAssistantOptions {
                stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
                ..Default::default()
            },
        ))),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("go", Default::default())
        .await
        .expect("prompt");

    let result = fixture
        .session
        .messages()
        .into_iter()
        .rev()
        .find_map(|message| match message {
            rpi_agent::messages::AgentMessage::ToolResult(result)
                if result.tool_name == "tool_search" =>
            {
                Some(result)
            }
            _ => None,
        })
        .expect("tool_search result");
    assert!(!result.is_error);
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            rpi_ai::types::ToolResultContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        text,
        "Loaded 1 tool. They are available from your next call:\n- mcp__dev__search: Search the dev docs index."
    );
    assert_eq!(
        result.details.unwrap_or(Value::Null)["loaded"],
        json!(["mcp__dev__search"])
    );

    // Activation: the deferred tool joins the active set (declared next call).
    assert!(
        fixture
            .session
            .get_active_tool_names()
            .contains(&"mcp__dev__search".to_owned()),
        "{:?}",
        fixture.session.get_active_tool_names()
    );
    // #10212: loading a tool must not change the codemode description.
    let codemode_description_after = fixture
        .session
        .agent()
        .state()
        .tools
        .iter()
        .find(|tool| tool.name() == "codemode")
        .map(|tool| tool.description().to_owned())
        .expect("codemode tool");
    assert_eq!(codemode_description_before, codemode_description_after);
}

/// A 1×1 PNG; the sandbox's `image()` requires a complete PNG signature.
const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// #10310: `image()` output is written to a temp file and the result names
/// the path with the image's type and size right before the image block
/// (execute.ts:266-300).
#[tokio::test]
async fn image_output_is_saved_to_a_named_private_temp_file() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let result = run(
        &fixture,
        &format!("image(\"data:image/png;base64,{TINY_PNG_BASE64}\");"),
    )
    .await;
    assert_eq!(result.is_error, None, "{}", result_text(&result));

    let label = result
        .content
        .iter()
        .find_map(|block| match block {
            rpi_ai::types::ToolResultContent::Text(text)
                if text.text.starts_with("[Image saved to ") =>
            {
                Some(text.text.clone())
            }
            _ => None,
        })
        .expect("image label");
    let expected_bytes = base64::engine::general_purpose::STANDARD
        .decode(TINY_PNG_BASE64)
        .expect("fixture png decodes");
    assert!(
        label.ends_with(&format!("(image/png, {}B)]", expected_bytes.len())),
        "label: {label}"
    );
    let path = PathBuf::from(
        label
            .strip_prefix("[Image saved to ")
            .and_then(|rest| rest.split_once(" ("))
            .map(|(path, _)| path)
            .expect("label path"),
    );
    // The label item sits right before its image block.
    let label_index = result
        .content
        .iter()
        .position(|block| {
            matches!(block, rpi_ai::types::ToolResultContent::Text(text) if text.text == label)
        })
        .expect("label position");
    assert!(matches!(
        result.content.get(label_index + 1),
        Some(rpi_ai::types::ToolResultContent::Image(image)) if image.mime_type == "image/png"
    ));

    // The file holds the image bytes and only the user can read it.
    assert_eq!(std::fs::read(&path).expect("image file"), expected_bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("image metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "output files are user-only");
    }
    let _ = std::fs::remove_file(&path);
}

/// Images shown more than once are saved once and share one label
/// (execute.ts:273-279).
#[tokio::test]
async fn duplicate_images_share_one_saved_file() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let result = run(
        &fixture,
        &format!(
            "image(\"data:image/png;base64,{TINY_PNG_BASE64}\");\nimage(\"data:image/png;base64,{TINY_PNG_BASE64}\");"
        ),
    )
    .await;
    assert_eq!(result.is_error, None, "{}", result_text(&result));
    let labels: Vec<&str> = result
        .content
        .iter()
        .filter_map(|block| match block {
            rpi_ai::types::ToolResultContent::Text(text)
                if text.text.starts_with("[Image saved to ") =>
            {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(labels.len(), 2, "one label per image");
    assert_eq!(labels[0], labels[1], "identical images share one file");
    let path = PathBuf::from(
        labels[0]
            .strip_prefix("[Image saved to ")
            .and_then(|rest| rest.split_once(" ("))
            .map(|(path, _)| path)
            .expect("label path"),
    );
    let _ = std::fs::remove_file(&path);
}

/// #10251: `tools.read()` on an image resolves to an image block (with its
/// note) that `image()` accepts (read.ts `readOutputSchema` + `toReadOutput`).
#[tokio::test]
async fn codemode_read_resolves_images_to_image_blocks() {
    let fixture = session_fixture_with(CodemodeMode::On, true).await;
    let image_path = fixture._tmp.path().join("cwd").join("tiny.png");
    std::fs::write(
        &image_path,
        base64::engine::general_purpose::STANDARD
            .decode(TINY_PNG_BASE64)
            .expect("fixture png decodes"),
    )
    .expect("write fixture png");

    let result = run(
        &fixture,
        "const block = await tools.read({ path: \"tiny.png\" });\nimage(block);\ntext(block.type + \":\" + block.mimeType);",
    )
    .await;
    assert_eq!(result.is_error, None, "{}", result_text(&result));
    assert!(
        result_text(&result).contains("image:image/png"),
        "the script sees the image block: {}",
        result_text(&result)
    );
    assert!(
        result
            .content
            .iter()
            .any(|block| matches!(block, rpi_ai::types::ToolResultContent::Image(image) if image.mime_type == "image/png")),
        "the result carries the image"
    );
    // The read tool's note rides the block and becomes the saved-image label.
    let label = result
        .content
        .iter()
        .find_map(|block| match block {
            rpi_ai::types::ToolResultContent::Text(text)
                if text.text.starts_with("[Image saved to ") =>
            {
                Some(text.text.clone())
            }
            _ => None,
        })
        .expect("image label");
    let path = PathBuf::from(
        label
            .strip_prefix("[Image saved to ")
            .and_then(|rest| rest.split_once(" ("))
            .map(|(path, _)| path)
            .expect("label path"),
    );
    let _ = std::fs::remove_file(&path);
}

/// #10343: hidden tools' snippets and guidelines leave the system prompt
/// rules, and the codemode description carries their guidelines with the
/// declaration instead (`getPromptGuidelines`).
#[tokio::test]
async fn hidden_tool_guidelines_move_into_the_codemode_description() {
    let fixture = session_fixture_with(CodemodeMode::Only, true).await;
    type Captured = (Vec<(String, String)>, String);
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_for_factory = captured.clone();
    fixture.provider.set_responses(vec![
        FauxResponseStep::Factory(Box::new(move |context, _options, _state, _model| {
            let tools = rpi_ai::utils::transcript::get_current_tools(&context.messages);
            let prompt = rpi_ai::utils::transcript::get_current_system_prompt(&context.messages);
            captured_for_factory.lock().unwrap().push((
                tools
                    .iter()
                    .map(|tool| (tool.name.clone(), tool.description.clone()))
                    .collect(),
                prompt,
            ));
            faux_assistant_message(faux_text("ok"), FauxAssistantOptions::default())
        })),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("go", Default::default())
        .await
        .expect("prompt");

    let captured = captured.lock().unwrap();
    let (tools, prompt) = captured.first().expect("captured request");
    // `read` stays active and callable, but its declaration is hidden.
    assert!(
        fixture
            .session
            .get_active_tool_names()
            .contains(&"read".to_owned()),
        "{:?}",
        fixture.session.get_active_tool_names()
    );
    assert!(
        !tools.iter().any(|(name, _)| name == "read"),
        "hidden declaration left out: {tools:?}"
    );
    // The snippet and guideline leave the tools list and the rules; the
    // `codemode` system prompt section carries the guideline with the
    // declaration instead.
    assert!(!prompt.contains("\n- read: "), "{prompt}");
    assert!(prompt.contains("<codemode>"), "{prompt}");
    assert!(prompt.contains("### `read`"), "{prompt}");
    assert!(
        prompt.contains("- Use read to examine files instead of cat or sed."),
        "{prompt}"
    );
    let codemode = tools
        .iter()
        .find(|(name, _)| name == "codemode")
        .map(|(_, description)| description)
        .expect("codemode declaration");
    assert!(
        codemode.starts_with("Run JavaScript in a sandbox:"),
        "{codemode}"
    );
    assert!(!codemode.contains("### `read`"), "{codemode}");
}

/// #10343: `describeTool()` (and `ALL_TOOLS`) show each tool's prompt
/// guidelines, which the system prompt only has for declared tools.
#[tokio::test]
async fn describe_tool_shows_prompt_guidelines() {
    let fixture = session_fixture(CodemodeMode::On).await;
    let result = run(&fixture, "text(await describeTool(\"echo\"));").await;
    assert_eq!(result.is_error, None, "{}", result_text(&result));
    assert!(
        result_text(&result).contains("- Echo exactly once."),
        "{}",
        result_text(&result)
    );
}

/// A pending namespace whose `ready` settles when the `release_lab` tool runs,
/// so tests can gate the wait deterministically.
fn gated_pending_extension(
    namespace: ext::ToolNamespace,
    outcome: Result<(), String>,
    tools: Vec<ext::ToolDefinition>,
) -> InlineExtension {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let rx = Arc::new(Mutex::new(Some(rx)));
    let outcome = Arc::new(outcome);
    InlineExtension::Anonymous(Arc::new(move |api: ExtensionApi| {
        let namespace = namespace.clone();
        let tx = tx.clone();
        let rx = rx.clone();
        let outcome = outcome.clone();
        let tools = tools.clone();
        Box::pin(async move {
            let ready = async move {
                let receiver = rx.lock().unwrap().take();
                if let Some(rx) = receiver {
                    let _ = rx.await;
                }
                (*outcome).clone()
            }
            .boxed()
            .shared();
            api.register_pending_namespace(namespace, ready)
                .map_err(|error| error.to_string())?;
            for tool in tools {
                api.register_tool(tool).map_err(|error| error.to_string())?;
            }
            let mut release = extension_tool(
                "release_lab",
                "Settle the pending namespace.",
                None,
                Arc::new(move |_request, _ctx| {
                    let tx = tx.clone();
                    Box::pin(async move {
                        if let Some(tx) = tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                        Ok(text_result("released"))
                    })
                }),
            );
            release.exposure = ext::ToolExposure::Codemode;
            api.register_tool(release)
                .map_err(|error| error.to_string())?;
            Ok(())
        }) as _
    }))
}

fn lab_namespace() -> ext::ToolNamespace {
    ext::ToolNamespace {
        name: "lab".to_owned(),
        aliases: None,
        description: Some("Lab tools".to_owned()),
        instructions: None,
    }
}

/// R2-K03 / R3-E02: a pending namespace lists as connecting in the `codemode`
/// section, and a script call to its tool waits for it (`executePending`).
#[tokio::test]
async fn lists_a_pending_namespace_as_connecting_and_waits_for_its_tool() {
    let (open_tx, open_rx) = tokio::sync::oneshot::channel::<()>();
    let open_tx = Arc::new(Mutex::new(Some(open_tx)));
    let open_rx = Arc::new(Mutex::new(Some(open_rx)));
    let extension: InlineExtension =
        InlineExtension::Anonymous(Arc::new(move |api: ExtensionApi| {
            let lab = lab_namespace();
            let open_tx = open_tx.clone();
            let open_rx = open_rx.clone();
            Box::pin(async move {
                let ready = async move {
                    let receiver = open_rx.lock().unwrap().take();
                    if let Some(rx) = receiver {
                        let _ = rx.await;
                    }
                    Ok(())
                }
                .boxed()
                .shared();
                api.register_pending_namespace(lab.clone(), ready)
                    .map_err(|error| error.to_string())?;
                let api_for_open = api.clone();
                let lab_for_open = lab.clone();
                let mut open_lab = extension_tool(
                    "open_lab",
                    "Register the lab's tools.",
                    None,
                    Arc::new(move |_request, _ctx| {
                        let api = api_for_open.clone();
                        let lab = lab_for_open.clone();
                        let open_tx = open_tx.clone();
                        Box::pin(async move {
                            let mut echo = extension_tool(
                                "lab__echo",
                                "Echo from the lab.",
                                None,
                                Arc::new(|request, _ctx| {
                                    Box::pin(async move {
                                        let text = request
                                            .params
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        Ok(text_result(&format!("echo: {text}")))
                                    })
                                }),
                            );
                            echo.exposure = ext::ToolExposure::Codemode;
                            echo.namespace = Some(lab);
                            api.register_tool(echo).map_err(|error| error.to_string())?;
                            if let Some(tx) = open_tx.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            Ok(text_result("opened"))
                        })
                    }),
                );
                open_lab.exposure = ext::ToolExposure::Codemode;
                api.register_tool(open_lab)
                    .map_err(|error| error.to_string())?;
                Ok(())
            }) as _
        }));
    let fixture = session_fixture_with_extensions(CodemodeMode::On, false, vec![extension]).await;
    let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let prompts_for_factory = prompts.clone();
    fixture.provider.set_responses(vec![
        FauxResponseStep::Factory(Box::new(move |context, _options, _state, _model| {
            prompts_for_factory
                .lock()
                .unwrap()
                .push(rpi_ai::utils::transcript::get_current_system_prompt(
                    &context.messages,
                ));
            let mut arguments = serde_json::Map::new();
            arguments.insert(
                "code".to_owned(),
                Value::String(
                    "const echoed = tools.lab.echo({ text: \"hi\" }); await tools.open_lab({}); return await echoed;"
                        .to_owned(),
                ),
            );
            faux_assistant_message(
                FauxContent(vec![faux_tool_call("codemode", arguments, None)]),
                FauxAssistantOptions {
                    stop_reason: Some(rpi_ai::types::StopReason::ToolUse),
                    ..Default::default()
                },
            )
        })),
        FauxResponseStep::Message(Box::new(faux_assistant_message(
            faux_text("done"),
            FauxAssistantOptions::default(),
        ))),
    ]);
    fixture
        .session
        .prompt("go", Default::default())
        .await
        .expect("prompt");
    let prompt = prompts.lock().unwrap()[0].clone();
    assert!(prompt.contains("<codemode>"), "{prompt}");
    assert!(
        prompt.contains(
            "- lab (connecting: its tools are not listed yet; a call to one by name waits for it): Lab tools"
        ),
        "{prompt}"
    );
    let result = codemode_result(&fixture.session);
    assert_eq!(result.is_error, None, "{}", result_text(&result));
    assert_eq!(
        result_text(&result)
            .split_once("Output:\n")
            .expect("header")
            .1
            .trim_start_matches('\n'),
        "echo: hi"
    );
    let calls = result.details["calls"].as_array().expect("calls");
    let statuses: Vec<(&str, &str)> = calls
        .iter()
        .map(|call| {
            (
                call["name"].as_str().unwrap_or_default(),
                call["status"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(statuses, vec![("lab__echo", "ok"), ("open_lab", "ok")]);
}

#[tokio::test]
async fn a_pending_namespaces_failed_connection_is_reported_by_the_call() {
    let fixture = session_fixture_with_extensions(
        CodemodeMode::On,
        false,
        vec![gated_pending_extension(
            lab_namespace(),
            Err("boom".to_owned()),
            Vec::new(),
        )],
    )
    .await;
    let result = run(
        &fixture,
        "const pending = tools.lab.echo({}); await tools.release_lab({}); return await pending;",
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        result_text(&result)
            .contains("Tool \"lab__echo\" is not available: lab failed to connect: boom"),
        "{}",
        result_text(&result)
    );
}

#[tokio::test]
async fn a_pending_namespace_without_tools_says_so() {
    let fixture = session_fixture_with_extensions(
        CodemodeMode::On,
        false,
        vec![gated_pending_extension(lab_namespace(), Ok(()), Vec::new())],
    )
    .await;
    let result = run(
        &fixture,
        "const pending = tools.lab.echo({}); await tools.release_lab({}); return await pending;",
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        result_text(&result).contains("Tool \"lab__echo\" is not available: lab has no tools"),
        "{}",
        result_text(&result)
    );
}

#[tokio::test]
async fn a_pending_call_does_not_resolve_a_lookalike_tool_outside_the_namespace() {
    let mut lookalike = extension_tool(
        "lab-search",
        "A lookalike outside the lab namespace.",
        None,
        Arc::new(|_request, _ctx| Box::pin(async move { Ok(text_result("lookalike")) })),
    );
    lookalike.exposure = ext::ToolExposure::Codemode;
    let fixture = session_fixture_with_extensions(
        CodemodeMode::On,
        false,
        vec![gated_pending_extension(
            lab_namespace(),
            Ok(()),
            vec![lookalike],
        )],
    )
    .await;
    let result = run(
        &fixture,
        "const pending = tools.lab.search({}); await tools.release_lab({}); return await pending;",
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        result_text(&result).contains("Tool \"lab__search\" is not available: lab has no tools"),
        "{}",
        result_text(&result)
    );
    assert!(
        !result_text(&result).contains("lookalike"),
        "{}",
        result_text(&result)
    );
}

#[tokio::test]
async fn a_pending_namespace_lists_its_tools_when_the_name_is_missing() {
    let mut other = extension_tool(
        "lab__other",
        "Another lab tool.",
        None,
        Arc::new(|_request, _ctx| Box::pin(async move { Ok(text_result("other")) })),
    );
    other.exposure = ext::ToolExposure::Codemode;
    other.namespace = Some(lab_namespace());
    let fixture = session_fixture_with_extensions(
        CodemodeMode::On,
        false,
        vec![gated_pending_extension(
            lab_namespace(),
            Ok(()),
            vec![other],
        )],
    )
    .await;
    let result = run(
        &fixture,
        "const pending = tools.lab.missing({}); await tools.release_lab({}); return await pending;",
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        result_text(&result).contains(
            "Tool \"lab__missing\" is not available: lab has no such tool. Its tools: lab__other"
        ),
        "{}",
        result_text(&result)
    );
}
