//! Tests for `ExtensionApi` / `ExtensionRuntime` — throwing stubs, flag
//! semantics, provider queue, event bus, and the typed handler wrapper,
//! anchored to `external/pi/packages/coding-agent/src/core/extensions/
//! loader.ts` @ 2efa728.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::FutureExt as _;
use rpi_ext_host::ExtError;
use rpi_ext_host::api::{
    EventBus, ExecOptions, ExecResult, ExtensionApi, ExtensionRuntime, HostActions, InsertionMap,
    SendMessageOptions, SendUserMessageOptions,
};
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_ext_host::types::{self as ext, EVENT_SESSION_START, FlagType, FlagValue};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Mock HostActions
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockActions {
    sent_messages: Mutex<Vec<(Value, Option<SendMessageOptions>)>>,
    session_name: Mutex<Option<String>>,
    active_tools: Mutex<Vec<String>>,
    tool_exposures: Mutex<Vec<(String, ext::ToolExposure)>>,
    cleared_exposures: Mutex<Vec<String>>,
    thinking_level: Mutex<String>,
    refresh_count: Mutex<usize>,
    registered_providers: Mutex<Vec<(String, Value)>>,
    appended_entries: Mutex<Vec<(String, Option<Value>)>>,
    appended_usage: Mutex<Vec<ext::UsageRecord>>,
    labels: Mutex<Vec<(String, Option<String>)>>,
    fail_provider_registration: bool,
}

#[async_trait]
impl HostActions for MockActions {
    fn send_message(&self, message: Value, options: Option<SendMessageOptions>) {
        self.sent_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((message, options));
    }

    fn send_user_message(&self, _content: Value, _options: Option<SendUserMessageOptions>) {}

    fn append_entry(&self, custom_type: &str, data: Option<Value>) {
        self.appended_entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((custom_type.to_owned(), data));
    }

    fn append_usage(&self, record: ext::UsageRecord) -> Result<(), ExtError> {
        self.appended_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(record);
        Ok(())
    }

    fn set_session_name(&self, name: &str) {
        *self.session_name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.to_owned());
    }

    fn get_session_name(&self) -> Option<String> {
        self.session_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_label(&self, entry_id: &str, label: Option<&str>) {
        self.labels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((entry_id.to_owned(), label.map(str::to_owned)));
    }

    async fn exec(
        &self,
        _command: &str,
        _args: &[String],
        _options: Option<ExecOptions>,
    ) -> Result<ExecResult, ExtError> {
        Ok(ExecResult {
            stdout: "out".to_owned(),
            stderr: String::new(),
            code: 0,
            killed: false,
            truncated: false,
        })
    }

    fn get_active_tools(&self) -> Vec<String> {
        self.active_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn get_all_tools(&self) -> Vec<Value> {
        Vec::new()
    }

    fn set_active_tools(&self, tool_names: Vec<String>) {
        *self.active_tools.lock().unwrap_or_else(|e| e.into_inner()) = tool_names;
    }

    fn set_tool_exposures(&self, exposures: Vec<(String, ext::ToolExposure)>) -> Vec<String> {
        let applied: Vec<String> = exposures.iter().map(|(name, _)| name.clone()).collect();
        self.tool_exposures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(exposures);
        applied
    }

    fn clear_tool_exposures(&self, names: Vec<String>) -> Vec<String> {
        self.cleared_exposures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(names.clone());
        names
    }

    fn refresh_tools(&self) {
        *self.refresh_count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    }

    fn get_commands(&self) -> Vec<Value> {
        Vec::new()
    }

    async fn set_model(&self, _model: Value) -> bool {
        true
    }

    fn get_thinking_level(&self) -> String {
        self.thinking_level
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_thinking_level(&self, level: &str) {
        *self
            .thinking_level
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = level.to_owned();
    }

    async fn register_provider(&self, name: &str, config: Value) -> Result<(), String> {
        if self.fail_provider_registration {
            return Err("provider rejected".to_owned());
        }
        self.registered_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((name.to_owned(), config));
        Ok(())
    }

    async fn register_native_provider(
        &self,
        _provider: Arc<dyn rpi_ai::models::Provider>,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn unregister_provider(&self, _name: &str) {}

    async fn register_virtual_model(
        &self,
        definition: Value,
        _route: rpi_ext_host::types::VirtualModelRouteFn,
    ) -> Result<(), String> {
        if self.fail_provider_registration {
            return Err("virtual model rejected".to_owned());
        }
        self.registered_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(("virtual".to_owned(), definition));
        Ok(())
    }

    async fn unregister_virtual_model(&self, _provider: &str, _id: &str) {}

    async fn model_registry_complete(
        &self,
        _model: Value,
        _context: Value,
        _options: Option<Value>,
    ) -> Option<Value> {
        None
    }

    fn model_registry_find(&self, _provider: &str, _model_id: &str) -> Option<Value> {
        None
    }

    fn model_registry_find_of_type(
        &self,
        _model_type: &str,
        _provider: &str,
        _model_id: &str,
    ) -> Option<Value> {
        None
    }

    async fn model_registry_classify(
        &self,
        _model: Value,
        _context: Value,
        _options: Option<Value>,
    ) -> Option<Value> {
        None
    }

    fn model_registry_stream(
        &self,
        _model: rpi_ai::types::Model,
        _context: rpi_ai::types::Context,
        _options: Option<rpi_ai::models::ModelsStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        rpi_ai::utils::event_stream::AssistantMessageEventStream::new()
    }

    fn model_registry_stream_simple(
        &self,
        _model: rpi_ai::types::Model,
        _context: rpi_ai::types::Context,
        _options: Option<rpi_ai::models::ModelsSimpleStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        rpi_ai::utils::event_stream::AssistantMessageEventStream::new()
    }

    fn model_registry_has_configured_auth(&self, _provider_id: &str) -> bool {
        false
    }

    async fn get_api_key_and_headers(&self, _model: Value) -> Value {
        serde_json::json!({"ok": false, "error": "not configured"})
    }

    async fn set_runtime_api_key(
        &self,
        _provider_id: &str,
        _api_key: &str,
        _options: Option<rpi_ext_host::types::AuthOperationOptions>,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn remove_runtime_api_key(&self, _provider_id: &str) -> Result<(), String> {
        Ok(())
    }
}

fn inline_ext(
    name: &str,
    register: impl Fn(&ExtensionApi) + Send + Sync + 'static,
) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        register(&api);
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Named {
        name: name.to_owned(),
        factory,
        hidden: false,
        replaceable: false,
        builtin: false,
    }
}

async fn host_with(extensions: Vec<InlineExtension>) -> NativeExtensionHost {
    let host = NativeExtensionHost::new("/test-cwd");
    let errors = host.load_inline(&extensions).await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");
    host
}

/// Inline extension with an async factory (provider registration etc.).
fn inline_ext_async(
    name: &str,
    register: impl Fn(
        rpi_ext_host::api::ExtensionApi,
    ) -> rpi_ext_host::api::BoxFuture<'static, Result<(), String>>
    + Send
    + Sync
    + 'static,
) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| register(api));
    InlineExtension::Named {
        name: name.to_owned(),
        factory,
        hidden: false,
        replaceable: false,
        builtin: false,
    }
}

/// Capture the API of a loaded inline extension for post-load calls.
fn api_of(host: &NativeExtensionHost) -> ExtensionApi {
    ExtensionApi::for_extension(
        host.core().extensions()[0].clone(),
        host.runtime(),
        "/test-cwd",
    )
}

// ---------------------------------------------------------------------------
// Throwing stubs (loader.ts:166-223)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_actions_throw_unbound_before_host_binds() {
    // loader.ts:170-196 — every action method fails until bindCore.
    let host = host_with(vec![inline_ext("ext-a", |_api| {})]).await;
    let api = api_of(&host);

    match api.send_message(json!({"customType": "x", "display": false}), None) {
        Err(ExtError::Unbound(message)) => {
            assert!(message.contains("Extension runtime not initialized"));
        }
        other => panic!("expected Unbound, got {other:?}"),
    }
    assert!(matches!(api.get_session_name(), Err(ExtError::Unbound(_))));
    assert!(matches!(api.get_active_tools(), Err(ExtError::Unbound(_))));
    assert!(matches!(
        api.set_tool_exposures(vec![("bash".to_owned(), ext::ToolExposure::Hidden)]),
        Err(ExtError::Unbound(_))
    ));
    assert!(matches!(
        api.clear_tool_exposures(vec!["bash".to_owned()]),
        Err(ExtError::Unbound(_))
    ));
    assert!(matches!(
        api.set_model(json!({})).await,
        Err(ExtError::Unbound(_))
    ));
    // UI falls back to the null bridge (W4: noOpUIContext parity,
    // runner.ts:269) rather than erroring; hasUI stays false.
    let ctx = host.core().create_context();
    assert!(ctx.ui().unwrap().is_noop());
    assert!(!ctx.has_ui().unwrap());
    assert_eq!(ctx.mode().unwrap(), ext::ExtensionMode::Print);
}

#[tokio::test]
async fn api_actions_forward_after_bind() {
    let host = host_with(vec![inline_ext("ext-a", |_api| {})]).await;
    let api = api_of(&host);
    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;

    api.send_message(
        json!({"customType": "note", "display": true}),
        Some(SendMessageOptions {
            trigger_turn: Some(true),
            deliver_as: Some(rpi_ext_host::api::DeliverAs::NextTurn),
        }),
    )
    .unwrap();
    api.set_session_name("session-1").unwrap();
    api.set_active_tools(vec!["bash".to_owned()]).unwrap();
    assert_eq!(
        api.set_tool_exposures(vec![("bash".to_owned(), ext::ToolExposure::Hidden)])
            .unwrap(),
        ["bash"]
    );
    assert_eq!(
        api.clear_tool_exposures(vec!["bash".to_owned()]).unwrap(),
        ["bash"]
    );
    api.set_thinking_level("high").unwrap();
    assert!(api.set_model(json!({"id": "m"})).await.unwrap());
    assert_eq!(api.exec("ls", &[], None).await.unwrap().stdout, "out");
    api.append_entry("note", Some(json!({"n": 1}))).unwrap();
    api.append_usage(ext::UsageRecord {
        kind: "subagent".to_owned(),
        provider: "acme".to_owned(),
        model: "m1".to_owned(),
        usage: json!({"input": 1}),
        note: Some("note".to_owned()),
    })
    .unwrap();
    api.set_label("entry-1", Some("pinned")).unwrap();

    assert_eq!(
        actions
            .sent_messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())[0]
            .0["customType"],
        "note"
    );
    assert_eq!(
        api.get_session_name().unwrap().as_deref(),
        Some("session-1")
    );
    {
        let records = actions
            .appended_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "subagent");
        assert_eq!(records[0].provider, "acme");
        assert_eq!(records[0].model, "m1");
        assert_eq!(records[0].note.as_deref(), Some("note"));
    }
    assert_eq!(api.get_active_tools().unwrap(), ["bash"]);
    assert_eq!(api.get_thinking_level().unwrap(), "high");
    assert_eq!(
        actions
            .tool_exposures
            .lock()
            .unwrap_or_else(|e| e.into_inner())[0],
        ("bash".to_owned(), ext::ToolExposure::Hidden)
    );
    assert_eq!(
        actions
            .cleared_exposures
            .lock()
            .unwrap_or_else(|e| e.into_inner())[0],
        "bash"
    );
    assert_eq!(
        actions
            .appended_entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())[0]
            .0,
        "note"
    );
    assert_eq!(
        actions.labels.lock().unwrap_or_else(|e| e.into_inner())[0],
        ("entry-1".to_owned(), Some("pinned".to_owned()))
    );
}

#[tokio::test]
async fn api_register_tool_refreshes_only_when_bound() {
    // registerTool during load is valid; refreshTools is a no-op pre-bind
    // (loader.ts:191-192, 245-252).
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.register_tool(minimal_tool("t1")).unwrap();
    })])
    .await;
    assert_eq!(host.get_all_registered_tools().len(), 1);

    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    api_of(&host).register_tool(minimal_tool("t2")).unwrap();
    assert_eq!(
        *actions
            .refresh_count
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        1
    );
}

/// #9300 (`acaa253cc`, loader.ts:273-281 @ pin): tools whose `parameters` is not
/// a JSON object are rejected at registration with the upstream message,
/// instead of breaking provider request serialization later. Arrays and
/// scalars are objects in JS `typeof` terms but explicitly rejected
/// upstream (`Array.isArray` / `null` checks); here `Value::is_object`
/// covers all three.
#[tokio::test]
async fn api_register_tool_rejects_non_object_parameter_schemas() {
    let host = host_with(vec![inline_ext("ext-a", |_api| {})]).await;
    let api = api_of(&host);
    let bad_parameters = [
        ("missing (null)", serde_json::Value::Null),
        ("array", serde_json::json!([{"type": "object"}])),
        ("string", serde_json::json!("object")),
        ("number", serde_json::json!(0)),
    ];
    for (description, parameters) in bad_parameters {
        let mut tool = minimal_tool("bad_tool");
        tool.parameters = parameters;
        let error = api.register_tool(tool).unwrap_err();
        assert_eq!(
            error.to_string(),
            "extension call failed: Tool \"bad_tool\" registered by extension \"<inline:ext-a>\" must define an object parameter schema.",
            "case: {description}"
        );
    }
    // An object schema (the TypeBox-normal `type: "object"` and even an
    // empty object) is accepted.
    api.register_tool(minimal_tool("good_tool")).unwrap();
    let mut empty = minimal_tool("empty_object");
    empty.parameters = serde_json::json!({});
    api.register_tool(empty).unwrap();
    assert_eq!(host.get_all_registered_tools().len(), 2);
}

/// #9300: a factory failing `registerTool` surfaces as a load error — the
/// extension is not loaded (upstream: `Failed to load extension: Tool …
/// must define an object parameter schema.`).
#[tokio::test]
async fn api_register_tool_schema_error_fails_extension_load() {
    let host = NativeExtensionHost::new("/test-cwd");
    let factory: ExtensionFactory = Arc::new(|api| {
        let mut tool = minimal_tool("noop");
        tool.parameters = serde_json::Value::Null;
        let result = api.register_tool(tool);
        Box::pin(async move { result.map_err(|error| error.to_string()) })
    });
    let errors = host
        .load_inline(&[InlineExtension::Named {
            name: "schemaless".to_owned(),
            factory,
            hidden: false,
            replaceable: false,
            builtin: false,
        }])
        .await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0]
            .error
            .contains("Tool \"noop\" registered by extension \"<inline:schemaless>\" must define an object parameter schema."),
        "got: {:?}",
        errors[0].error
    );
    assert!(host.get_all_registered_tools().is_empty());
}

/// #10054 (`dc83372f8`): a factory failing `registerCommand` with an empty
/// name surfaces as a load error instead of crashing the editor when typing
/// `/` (the handler check is type-enforced in Rust).
#[tokio::test]
async fn api_register_command_empty_name_fails_extension_load() {
    let host = NativeExtensionHost::new("/test-cwd");
    let handler: ext::CommandHandlerFn = Arc::new(|_args, _ctx| Box::pin(async { Ok(()) }));
    let factory: ExtensionFactory = Arc::new(move |api| {
        let handler = handler.clone();
        let result = api.register_command("", None, handler);
        Box::pin(async move { result.map_err(|error| error.to_string()) })
    });
    let errors = host
        .load_inline(&[InlineExtension::Named {
            name: "badcmd".to_owned(),
            factory,
            hidden: false,
            replaceable: false,
            builtin: false,
        }])
        .await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].error.contains(
            "Command registered by extension \"<inline:badcmd>\" must have a non-empty string name."
        ),
        "got: {:?}",
        errors[0].error
    );
    assert!(host.get_command("").is_none());
}

/// #10174 (`9d1a65035`): a replaceable built-in whose command a
/// non-replaceable extension also registers reports the replacement
/// guidance (the built-in MCP extension additionally self-disables in its
/// own `session_start` handler, V16-08 FR-H).
#[tokio::test]
async fn builtin_replacement_warning_names_registration_and_config_guidance() {
    let command_factory = |api: ExtensionApi| {
        let handler: ext::CommandHandlerFn = Arc::new(|_args, _ctx| Box::pin(async { Ok(()) }));
        api.register_command("demo", None, handler)
            .expect("register command");
    };
    let host = NativeExtensionHost::new("/cwd");
    let errors = host
        .load_startup_final(
            PathBuf::from("/agent"),
            Vec::new(),
            vec!["builtin:demo".to_owned()],
            vec![
                InlineExtension::Named {
                    name: "demo".to_owned(),
                    factory: Arc::new(move |api| {
                        command_factory(api);
                        Box::pin(async { Ok(()) })
                    }),
                    hidden: true,
                    replaceable: true,
                    builtin: true,
                },
                InlineExtension::Named {
                    name: "third-party".to_owned(),
                    factory: Arc::new(move |api| {
                        command_factory(api);
                        Box::pin(async { Ok(()) })
                    }),
                    hidden: false,
                    replaceable: false,
                    builtin: false,
                },
            ],
            false,
            false,
        )
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    let warnings = host.take_warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].path, "builtin:demo");
    assert!(
        warnings[0].warning.contains(
            "Extension <inline:third-party> registers command `/demo`, so built-in extension `demo` was replaced."
        ),
        "got: {}",
        warnings[0].warning
    );
    assert!(warnings[0].warning.contains("`rpi config`"));
    assert!(warnings[0].warning.contains("Built-in extensions"));
    // Nothing else replaced: the load above is idempotent.
    assert!(host.take_warnings().is_empty());
}

/// A non-replaceable built-in never reports the replacement warning.
#[tokio::test]
async fn non_replaceable_builtin_does_not_warn() {
    let host = NativeExtensionHost::new("/cwd");
    let handler: ext::CommandHandlerFn = Arc::new(|_args, _ctx| Box::pin(async { Ok(()) }));
    let errors = host
        .load_startup_final(
            PathBuf::from("/agent"),
            Vec::new(),
            vec!["builtin:demo".to_owned()],
            vec![InlineExtension::Named {
                name: "demo".to_owned(),
                factory: Arc::new(move |api| {
                    let handler = handler.clone();
                    api.register_command("demo", None, handler)
                        .expect("command");
                    Box::pin(async { Ok(()) })
                }),
                hidden: true,
                replaceable: false,
                builtin: true,
            }],
            false,
            false,
        )
        .await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(host.take_warnings().is_empty());
}

fn minimal_tool(name: &str) -> ext::ToolDefinition {
    ext::ToolDefinition {
        name: name.to_owned(),
        label: name.to_owned(),
        description: String::new(),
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
        output_schema: None,
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
    }
}

// ---------------------------------------------------------------------------
// Flags (loader.ts:274-301)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_flag_defaults_and_per_extension_visibility() {
    // A flag default is only seeded when no value exists
    // (loader.ts:280-282); getFlag only sees the extension's own flags
    // (loader.ts:297-301).
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_flag(
                "mine",
                None,
                FlagType::String,
                Some(FlagValue::String("d".into())),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_flag(
                "mine",
                None,
                FlagType::String,
                Some(FlagValue::String("e".into())),
            )
            .unwrap();
        }),
    ])
    .await;

    // First default wins.
    assert_eq!(
        host.runtime().get_flag_value("mine"),
        Some(FlagValue::String("d".into()))
    );
    // ext-b's API sees "mine" (it registered it) but not "other".
    let api_b = ExtensionApi::for_extension(
        host.core().extensions()[1].clone(),
        host.runtime(),
        "/test-cwd",
    );
    assert_eq!(
        api_b.get_flag("mine").unwrap(),
        Some(FlagValue::String("d".into()))
    );
    assert_eq!(api_b.get_flag("other").unwrap(), None);
    // CLI-provided values override (runtime.setFlagValue, runner.ts:482-484).
    host.runtime()
        .set_flag_value("mine", FlagValue::String("cli".into()));
    assert_eq!(
        api_b.get_flag("mine").unwrap(),
        Some(FlagValue::String("cli".into()))
    );
}

// ---------------------------------------------------------------------------
// #8423: getFlag reads the pending buffer while the factory runs
// (loader.ts:353-357 @ 9841914)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_get_flag_sees_pending_default_inside_factory() {
    // `pi.getFlag` inside the factory reads the just-registered default
    // through the pending buffer — the runtime has no value yet, and the
    // load has not committed.
    let seen = Arc::new(std::sync::Mutex::new(None));
    let recorder = seen.clone();
    let host = host_with(vec![inline_ext("ext-a", move |api| {
        api.register_flag(
            "failed-flag",
            None,
            FlagType::Boolean,
            Some(FlagValue::Boolean(true)),
        )
        .unwrap();
        *recorder.lock().unwrap() = api.get_flag("failed-flag").unwrap();
    })])
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        Some(FlagValue::Boolean(true)),
        "getFlag inside the factory must see the pending default"
    );
    // After commit the default is materialized into the runtime as well.
    assert_eq!(
        host.runtime().get_flag_value("failed-flag"),
        Some(FlagValue::Boolean(true))
    );
}

#[tokio::test]
async fn api_get_flag_pending_default_respects_cli_override() {
    // The pending fallback only applies where the runtime has no value:
    // a CLI-set value (runtime.setFlagValue) stays visible inside the
    // factory (same "only where the runtime has no value yet" guard as
    // the commit path, loader.ts:280-282).
    let host = NativeExtensionHost::new("/test-cwd");
    host.runtime()
        .set_flag_value("mine", FlagValue::Boolean(false));
    let seen = Arc::new(std::sync::Mutex::new(None));
    let recorder = seen.clone();
    let errors = host
        .load_inline(&[inline_ext("ext-a", move |api| {
            api.register_flag(
                "mine",
                None,
                FlagType::Boolean,
                Some(FlagValue::Boolean(true)),
            )
            .unwrap();
            *recorder.lock().unwrap() = api.get_flag("mine").unwrap();
        })])
        .await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");

    assert_eq!(
        *seen.lock().unwrap(),
        Some(FlagValue::Boolean(false)),
        "CLI-set runtime value wins over the pending default inside the factory"
    );
    assert_eq!(
        host.runtime().get_flag_value("mine"),
        Some(FlagValue::Boolean(false))
    );
}

// ---------------------------------------------------------------------------
// V14-11 FR-E: registerFlag default/type validation (f47faf459,
// loader.ts:316-322)
// ---------------------------------------------------------------------------

#[test]
fn api_register_flag_rejects_type_mismatched_defaults() {
    let runtime = ExtensionRuntime::new();
    let extension = Arc::new(rpi_ext_host::api::LoadedExtension::new(
        "<inline:mismatch>",
        "<inline:mismatch>",
    ));
    let api = ExtensionApi::for_extension(extension, runtime, "/test-cwd");

    // bool↔string cross matrix → exact upstream error text
    // (`Invalid default for flag "…": expected <type>, got <typeof>`).
    let err = api
        .register_flag(
            "mixed-up",
            None,
            FlagType::String,
            Some(FlagValue::Boolean(true)),
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "extension call failed: Invalid default for flag \"mixed-up\": expected string, got boolean"
    );
    let err = api
        .register_flag(
            "mixed-up",
            None,
            FlagType::Boolean,
            Some(FlagValue::String("yes".into())),
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "extension call failed: Invalid default for flag \"mixed-up\": expected boolean, got string"
    );
    // Matching variants register fine; no default is fine too.
    api.register_flag(
        "ok-bool",
        None,
        FlagType::Boolean,
        Some(FlagValue::Boolean(false)),
    )
    .unwrap();
    api.register_flag(
        "ok-string",
        None,
        FlagType::String,
        Some(FlagValue::String("d".into())),
    )
    .unwrap();
    api.register_flag("ok-none", None, FlagType::Boolean, None)
        .unwrap();
    assert_eq!(
        api.get_flag("ok-bool").unwrap(),
        Some(FlagValue::Boolean(false))
    );
}

/// The validation error fails the factory (upstream throw) and the load
/// surfaces it as an isolated error (loader.ts:316-322 + :541-560).
#[tokio::test]
async fn api_register_flag_type_mismatch_fails_the_factory() {
    let host = NativeExtensionHost::new("/test-cwd");
    let failing = inline_ext_async("bad-flag", |api| {
        Box::pin(async move {
            api.register_flag(
                "wrong-type",
                None,
                FlagType::String,
                Some(FlagValue::Boolean(true)),
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
    });
    let errors = host.load_inline(&[failing]).await;
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(
        errors[0].error,
        "extension call failed: Invalid default for flag \"wrong-type\": expected string, got boolean"
    );
    // The flag never became visible.
    assert_eq!(host.runtime().get_flag_value("wrong-type"), None);
}

// ---------------------------------------------------------------------------
// V14-11 FR-F: factory failure rollback (a69bef789, loader.ts:252-277,
// 461-476, 541-560)
// ---------------------------------------------------------------------------

/// A factory that registers (flag default, bus subscription, provider)
/// and THEN fails leaves zero residue: no flag value, no live bus
/// handler, no provider registration — and sibling extensions load fine.
#[tokio::test]
async fn api_factory_failure_rolls_back_registrations() {
    let bus_hits: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let hits = Arc::new(bus_hits);
    let seen = hits.clone();
    let inner_seen = hits.clone();
    let doomed = inline_ext_async("doomed", move |api| {
        let seen = inner_seen.clone();
        Box::pin(async move {
            // Registration writes during the factory…
            api.register_flag(
                "doomed-flag",
                None,
                FlagType::String,
                Some(FlagValue::String("poof".into())),
            )
            .map_err(|e| e.to_string())?;
            let handler_seen = seen.clone();
            let _unsubscribe = api
                .events()
                .on(
                    "doomed-channel",
                    Arc::new(move |_payload| {
                        handler_seen
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push("doomed");
                    }),
                )
                .map_err(|e| e.to_string())?;
            api.register_provider("doomed-provider", json!({"baseUrl": "https://x"}))
                .await
                .map_err(|e| e.to_string())?;
            // …then the factory fails.
            Err("doomed factory failed".to_owned())
        })
    });
    let survivor = inline_ext("survivor", |api| {
        api.register_flag(
            "survivor-flag",
            None,
            FlagType::Boolean,
            Some(FlagValue::Boolean(true)),
        )
        .unwrap();
    });

    let host = NativeExtensionHost::new("/test-cwd");
    let errors = host.load_inline(&[doomed, survivor]).await;
    // Failure isolated; the survivor loaded.
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].path, "<inline:doomed>");
    assert_eq!(host.get_extension_paths(), vec!["<inline:survivor>"]);

    // Flag default discarded.
    assert_eq!(host.runtime().get_flag_value("doomed-flag"), None);
    assert_eq!(
        host.runtime().get_flag_value("survivor-flag"),
        Some(FlagValue::Boolean(true))
    );

    // Bus subscription rolled back: emitting reaches nobody.
    host.event_bus().emit("doomed-channel", json!({}));
    assert!(seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

    // Provider registration discarded: nothing flushes on bind.
    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    assert!(
        actions
            .registered_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

/// Commit on success: the pending flag default and provider registration
/// land exactly once.
#[tokio::test]
async fn api_factory_success_commits_pending_registrations() {
    let host = host_with(vec![inline_ext_async("ok", |api| {
        Box::pin(async move {
            api.register_flag(
                "pending-flag",
                None,
                FlagType::String,
                Some(FlagValue::String("committed".into())),
            )
            .map_err(|e| e.to_string())?;
            api.register_provider("pending-provider", json!({"baseUrl": "https://y"}))
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    })])
    .await;

    assert_eq!(
        host.runtime().get_flag_value("pending-flag"),
        Some(FlagValue::String("committed".into()))
    );
    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    assert_eq!(
        actions
            .registered_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        [(
            "pending-provider".to_owned(),
            json!({"baseUrl": "https://y"})
        )]
    );
}

// ---------------------------------------------------------------------------
// Provider registration queue (loader.ts:206-219, runner.ts:349-407)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_provider_registration_queues_pre_bind_and_flushes_on_bind() {
    let host = host_with(vec![inline_ext_async("ext-a", |api| {
        Box::pin(async move {
            api.register_provider("queued-1", json!({"baseUrl": "https://1"}))
                .await
                .unwrap();
            api.register_provider("queued-2", json!({"baseUrl": "https://2"}))
                .await
                .unwrap();
            // Pre-bind unregister filters the queue (loader.ts:214-219).
            api.unregister_provider("queued-1").await.unwrap();
            Ok(())
        })
    })])
    .await;

    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    let registered = actions
        .registered_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(
        registered,
        [("queued-2".to_owned(), json!({"baseUrl": "https://2"}))]
    );

    // Post-bind registration takes effect immediately (runner.ts:387-393).
    api_of(&host)
        .register_provider("direct", json!({}))
        .await
        .unwrap();
    assert_eq!(
        actions
            .registered_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
        2
    );
}

#[tokio::test]
async fn api_provider_flush_failure_reports_extension_error() {
    // runner.ts:357-364 — flush failures surface as `register_provider`
    // extension errors.
    let host = host_with(vec![inline_ext_async("ext-a", |api| {
        Box::pin(async move {
            api.register_provider("bad", json!({})).await.unwrap();
            Ok(())
        })
    })])
    .await;
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    let _unsub = host.on_error(Arc::new(move |e| {
        sink.lock().unwrap_or_else(|e2| e2.into_inner()).push(e);
    }));

    let actions = MockActions {
        fail_provider_registration: true,
        ..MockActions::default()
    };
    host.bind_actions(Arc::new(actions)).await;

    let errors = errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, "register_provider");
    assert_eq!(errors[0].extension_path, "<inline:ext-a>");
    assert_eq!(errors[0].error, "provider rejected");
}

// ---------------------------------------------------------------------------
// Stale contexts (loader.ts:175-179, 201-205)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_stale_runtime_rejects_calls() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.register_flag("f", None, FlagType::Boolean, None)
            .unwrap();
    })])
    .await;
    host.bind_actions(Arc::new(MockActions::default())).await;
    host.invalidate(None);

    let api = api_of(&host);
    assert!(matches!(
        api.send_message(json!({}), None),
        Err(ExtError::Stale(_))
    ));
    assert!(matches!(api.get_flag("f"), Err(ExtError::Stale(_))));
    // Registration methods are guarded too (loader.ts:239).
    assert!(matches!(
        api.on(
            EVENT_SESSION_START,
            Arc::new(|_, _| Box::pin(async { Ok(Value::Null) }))
        ),
        Err(ExtError::Stale(_))
    ));
}

// ---------------------------------------------------------------------------
// Typed handler wrapper
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_on_typed_round_trips_payload_and_result() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        let _unsubscribe = api
            .on_typed::<ext::SessionStartEvent, ext::SessionBeforeSwitchResult, _, _>(
                EVENT_SESSION_START,
                |event, _ctx| async move {
                    assert_eq!(event.reason, ext::SessionStartReason::Startup);
                    Ok(Some(ext::SessionBeforeSwitchResult { cancel: Some(true) }))
                },
            )
            .unwrap();
    })])
    .await;

    // session_start is not a session_before event, so the result is dropped
    // by the generic emit — but the handler ran (the assertion inside it).
    host.emit(
        EVENT_SESSION_START,
        json!({"type": EVENT_SESSION_START, "reason": "startup"}),
    )
    .await;
}

#[tokio::test]
async fn api_on_typed_deserialize_failure_is_a_handler_error() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        let _unsubscribe = api
            .on_typed::<ext::SessionStartEvent, Value, _, _>(
                EVENT_SESSION_START,
                |_event, _ctx| async move { Ok(None) },
            )
            .unwrap();
    })])
    .await;
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    let _unsub = host.on_error(Arc::new(move |e| {
        sink.lock().unwrap_or_else(|e2| e2.into_inner()).push(e);
    }));

    host.emit(
        EVENT_SESSION_START,
        json!({"type": EVENT_SESSION_START, "reason": "bogus"}),
    )
    .await;
    let errors = errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors.len(), 1);
    assert!(errors[0].error.contains("deserialize"));
}

// ---------------------------------------------------------------------------
// Event bus (event-bus.ts)
// ---------------------------------------------------------------------------

#[test]
fn api_event_bus_emit_on_unsubscribe_clear() {
    let bus = EventBus::new();
    let log = Arc::new(Mutex::new(Vec::new()));

    let sink = log.clone();
    let unsub = bus.on(
        "chan",
        Arc::new(move |data| {
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(data);
        }),
    );
    bus.emit("chan", json!({"n": 1}));
    bus.emit("other", json!({"n": 99}));
    unsub();
    bus.emit("chan", json!({"n": 2}));

    let sink = log.clone();
    let _unsub = bus.on(
        "chan",
        Arc::new(move |data| {
            sink.lock().unwrap_or_else(|e| e.into_inner()).push(data);
        }),
    );
    bus.emit("chan", json!({"n": 3}));
    bus.clear();
    bus.emit("chan", json!({"n": 4}));

    assert_eq!(
        log.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        &[json!({"n": 1}), json!({"n": 3})]
    );
}

// ---------------------------------------------------------------------------
// InsertionMap (JS Map semantics)
// ---------------------------------------------------------------------------

#[test]
fn api_insertion_map_set_replaces_in_place() {
    let mut map = InsertionMap::new();
    map.set("a".to_owned(), 1);
    map.set("b".to_owned(), 2);
    map.set("a".to_owned(), 3);
    let entries: Vec<(&str, i32)> = map.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    assert_eq!(entries, [("a", 3), ("b", 2)]);
    assert!(map.contains("b"));
    assert!(!map.contains("c"));
}

// ---------------------------------------------------------------------------
// Event-bus lifecycle (6ca423447 — invalidate auto-unsubscribes)
// ---------------------------------------------------------------------------

#[test]
fn api_invalidate_unsubscribes_tracked_event_bus_subscriptions() {
    // 6ca423447: invalidate() must drain tracked event-bus subscriptions
    // so a stale extension context stops receiving bus events.
    let runtime = ExtensionRuntime::new();
    let bus = runtime.event_bus();

    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let unsubscribe = bus.on(
        "chan",
        Arc::new(move |data| {
            sink.lock().unwrap().push(data);
        }),
    );
    let _tracked = runtime.track_event_bus_subscription(unsubscribe);

    bus.emit("chan", json!(1));
    assert_eq!(
        received.lock().unwrap().as_slice(),
        &[json!(1)],
        "subscription active before invalidate"
    );

    runtime.invalidate(None);

    bus.emit("chan", json!(2));
    assert_eq!(
        received.lock().unwrap().as_slice(),
        &[json!(1)],
        "subscription removed after invalidate — no leak"
    );
}

#[test]
fn api_tracked_unsubscribe_wrapper_is_idempotent() {
    // Early unsubscribe through the returned wrapper should remove the
    // subscription from tracking and not double-fire on invalidate.
    let runtime = ExtensionRuntime::new();
    let bus = runtime.event_bus();

    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let unsubscribe = bus.on(
        "chan",
        Arc::new(move |data| {
            sink.lock().unwrap().push(data);
        }),
    );
    let tracked = runtime.track_event_bus_subscription(unsubscribe);

    tracked(); // early unsubscribe
    bus.emit("chan", json!(1));
    assert!(
        received.lock().unwrap().is_empty(),
        "no delivery after early unsubscribe"
    );

    // invalidate should be a no-op for this subscription.
    runtime.invalidate(None);
    bus.emit("chan", json!(2));
    assert!(
        received.lock().unwrap().is_empty(),
        "no double-unsubscribe effect"
    );
}

#[test]
fn api_invalidate_first_message_wins_for_unsubscribe_drain() {
    // Second invalidate call must not panic or double-fire.
    let runtime = ExtensionRuntime::new();
    let bus = runtime.event_bus();

    let count = Arc::new(Mutex::new(0));
    let sink = count.clone();
    let unsubscribe = bus.on(
        "chan",
        Arc::new(move |_| {
            *sink.lock().unwrap() += 1;
        }),
    );
    let _tracked = runtime.track_event_bus_subscription(unsubscribe);

    bus.emit("chan", json!(1));
    runtime.invalidate(Some("stale".to_owned()));
    runtime.invalidate(Some("second".to_owned()));
    assert_eq!(*count.lock().unwrap(), 1, "handler ran exactly once");
    assert!(runtime.is_stale());
}

// ===========================================================================
// v0.11 additions: ToolCallEventResult.terminate, registerMarkdownTransformer,
// scoped_models, model_registry, #7030 null passthrough
// ===========================================================================

#[test]
fn tool_call_event_result_has_terminate_field() {
    // ToolCallEventResult must serialize/deserialize with `terminate` field
    // (types.ts:1071-1080 @ 4181f66, #7715).
    let result = ext::ToolCallEventResult {
        block: Some(true),
        reason: Some("blocked".to_owned()),
        terminate: Some(true),
    };
    let json = serde_json::to_value(&result).unwrap();
    assert_eq!(json["block"], true);
    assert_eq!(json["reason"], "blocked");
    assert_eq!(json["terminate"], true);

    // Round-trip.
    let back: ext::ToolCallEventResult = serde_json::from_value(json).unwrap();
    assert_eq!(back.terminate, Some(true));
}

#[test]
fn tool_call_event_result_terminate_defaults_to_none() {
    // Missing `terminate` field deserializes to None.
    let json = json!({"block": true, "reason": "blocked"});
    let result: ext::ToolCallEventResult = serde_json::from_value(json).unwrap();
    assert_eq!(result.terminate, None);
}

#[test]
fn register_markdown_transformer_via_host() {
    // registerMarkdownTransformer (loader.ts:309-312 @ 4181f66): one per
    // extension, last registration wins. Tested at the LoadedExtension level.
    let extension = Arc::new(rpi_ext_host::api::LoadedExtension::new(
        "<md-ext>",
        "/test-cwd",
    ));
    let transformer: Arc<dyn Fn(String, ext::MarkdownTransformContext) -> String + Send + Sync> =
        Arc::new(|md, _| format!("transformed:{md}"));
    extension.set_markdown_transformer(transformer);
    assert!(extension.markdown_transformer().is_some());

    // Re-register: last wins.
    let transformer2: Arc<dyn Fn(String, ext::MarkdownTransformContext) -> String + Send + Sync> =
        Arc::new(|md, _| format!("new:{md}"));
    extension.set_markdown_transformer(transformer2);
    let stored = extension.markdown_transformer().expect("transformer set");
    assert_eq!(stored("hello".to_owned(), Default::default()), "new:hello");
}

#[test]
fn scoped_model_serializes_with_camel_case() {
    let model = json!({"id": "claude-3.5-sonnet", "provider": "anthropic"});
    let scoped = ext::ScopedModel {
        model,
        thinking_level: Some("high".to_owned()),
    };
    let json_val = serde_json::to_value(&scoped).unwrap();
    assert_eq!(json_val["thinkingLevel"], "high");
    assert!(json_val["model"].is_object());

    // Without thinking level.
    let scoped2 = ext::ScopedModel {
        model: json!({"id": "gpt-4"}),
        thinking_level: None,
    };
    let json2 = serde_json::to_value(&scoped2).unwrap();
    assert!(json2.as_object().unwrap().get("thinkingLevel").is_none());
}

#[test]
fn resolved_request_auth_ok_variant_serializes_with_tag() {
    // ResolvedRequestAuth must serialize with `"ok": true/false`
    // (model-registry.ts:17-25 @ 4181f66).
    let ok = ext::ResolvedRequestAuth::ok(
        Some("sk-xxx".to_owned()),
        None,
        Some("https://api.example.com".to_owned()),
        None,
    );
    let json_val = serde_json::to_value(&ok).unwrap();
    assert_eq!(json_val["ok"], true);
    assert_eq!(json_val["apiKey"], "sk-xxx");
    assert_eq!(json_val["baseUrl"], "https://api.example.com");
}

#[test]
fn resolved_request_auth_err_variant_serializes_with_tag() {
    let err = ext::ResolvedRequestAuth::err("No API key found".to_owned());
    let json_val = serde_json::to_value(&err).unwrap();
    assert_eq!(json_val["ok"], false);
    assert_eq!(json_val["error"], "No API key found");
}

#[test]
fn resolved_request_auth_preserves_null_header_values_7030() {
    // #7030: null header deletion markers MUST be preserved in serialization.
    // This prevents placeholder OpenAI credentials from being sent through
    // Cloudflare AI Gateway — a `null` Authorization header signals "delete
    // the default Authorization", which must not become empty string or be
    // stripped.
    let mut headers: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    headers.insert("Authorization".to_owned(), None); // null = deletion marker
    headers.insert(
        "cf-aig-authorization".to_owned(),
        Some("Bearer token".to_owned()),
    );

    let auth = ext::ResolvedRequestAuth::ok(Some("sk-test".to_owned()), Some(headers), None, None);
    let json_val = serde_json::to_value(&auth).unwrap();

    // The Authorization null must survive serialization.
    assert_eq!(
        json_val["headers"]["Authorization"],
        serde_json::Value::Null
    );
    assert_eq!(json_val["headers"]["cf-aig-authorization"], "Bearer token");

    // Round-trip: null must survive deserialization.
    let back: ext::ResolvedRequestAuth = serde_json::from_value(json_val).unwrap();
    let headers = back.headers.expect("headers present");
    assert_eq!(headers.get("Authorization"), Some(&None));
    assert_eq!(
        headers.get("cf-aig-authorization").cloned(),
        Some(Some("Bearer token".to_owned()))
    );
}

// ---------------------------------------------------------------------------
// TE01 / ADR-0015: unregisterTool (additive ABI v1 method)
// ---------------------------------------------------------------------------

fn te01_tool_definition(name: &str) -> ext::ToolDefinition {
    ext::ToolDefinition {
        name: name.to_owned(),
        label: name.to_owned(),
        description: "te01 probe tool".to_owned(),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_request, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,

        exposure: Default::default(),
        namespace: None,
        annotations: None,
        output_schema: None,
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
    }
}

fn refresh_count(actions: &MockActions) -> usize {
    *actions
        .refresh_count
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[tokio::test]
async fn unregister_tool_register_unregister_reregister_cycle() {
    let host = host_with(vec![inline_ext("ext-cycle", |api| {
        api.register_tool(te01_tool_definition("cycle_tool"))
            .expect("register at load");
    })])
    .await;
    assert!(host.get_tool_definition("cycle_tool").is_some());

    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    let api = api_of(&host);

    // Unregister: entry removed, refresh fired (drops it from the active set).
    assert!(api.unregister_tool("cycle_tool").expect("unregister"));
    assert!(host.get_tool_definition("cycle_tool").is_none());
    assert_eq!(refresh_count(&actions), 1);

    // Re-register: the name is usable again (also refreshes, like registerTool).
    api.register_tool(te01_tool_definition("cycle_tool"))
        .expect("re-register");
    assert!(host.get_tool_definition("cycle_tool").is_some());
    assert_eq!(refresh_count(&actions), 2);

    // Unregister again — repeatable.
    assert!(api.unregister_tool("cycle_tool").expect("unregister"));
    assert!(host.get_tool_definition("cycle_tool").is_none());
    assert_eq!(refresh_count(&actions), 3);
}

#[tokio::test]
async fn unregister_tool_unknown_name_and_repeat_are_false_without_refresh() {
    let host = host_with(vec![inline_ext("ext-edges", |api| {
        api.register_tool(te01_tool_definition("edge_tool"))
            .expect("register at load");
    })])
    .await;
    let actions = Arc::new(MockActions::default());
    host.bind_actions(actions.clone()).await;
    let api = api_of(&host);

    // Never-registered name (incl. built-in names): false, no error, no refresh.
    assert!(!api.unregister_tool("never_registered").expect("ok"));
    assert!(!api.unregister_tool("bash").expect("ok"));
    assert_eq!(refresh_count(&actions), 0);

    // Repeat unregister: the second call is false.
    assert!(api.unregister_tool("edge_tool").expect("first"));
    assert!(!api.unregister_tool("edge_tool").expect("second"));
    assert_eq!(refresh_count(&actions), 1);
}

#[tokio::test]
async fn unregister_tool_only_removes_own_registration() {
    // Two extensions register the same name; the first-registered wins at
    // query time (runner.ts:447-457). After ext-a unregisters, ext-b's
    // registration becomes visible again.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            let mut definition = te01_tool_definition("shared_tool");
            definition.description = "from ext-a".to_owned();
            api.register_tool(definition).expect("register a");
        }),
        inline_ext("ext-b", |api| {
            let mut definition = te01_tool_definition("shared_tool");
            definition.description = "from ext-b".to_owned();
            api.register_tool(definition).expect("register b");
        }),
    ])
    .await;
    assert_eq!(
        host.get_tool_definition("shared_tool")
            .expect("visible")
            .description,
        "from ext-a"
    );

    let api_a = ExtensionApi::for_extension(
        host.core().extensions()[0].clone(),
        host.runtime(),
        "/test-cwd",
    );
    assert!(api_a.unregister_tool("shared_tool").expect("unregister"));
    let surviving = host
        .get_tool_definition("shared_tool")
        .expect("ext-b registration survives");
    assert_eq!(surviving.description, "from ext-b");
}

#[tokio::test]
async fn unregister_tool_on_stale_runtime_errors() {
    let host = host_with(vec![inline_ext("ext-stale", |api| {
        api.register_tool(te01_tool_definition("stale_tool"))
            .expect("register at load");
    })])
    .await;
    let api = api_of(&host);
    host.invalidate(None);
    assert!(matches!(
        api.unregister_tool("stale_tool"),
        Err(ExtError::Stale(_))
    ));
}

fn pending_namespace_entry(name: &str, ready: ext::PendingNamespaceReady) -> ext::PendingNamespace {
    ext::PendingNamespace {
        namespace: ext::ToolNamespace {
            name: name.to_owned(),
            aliases: Some(vec![name.to_owned()]),
            description: Some(format!("{name} tools")),
            instructions: None,
        },
        ready,
    }
}

/// R3-E02 / R2-K03: the native `PendingNamespace` host surface
/// (`registerPendingNamespace`/`getPendingNamespaces`, loader.ts:455-470).
#[tokio::test]
async fn pending_namespaces_replace_clean_up_by_generation_and_require_an_active_runtime() {
    let host = host_with(vec![inline_ext("ext-pending", |_api| {})]).await;
    let api = api_of(&host);
    let (tx1, rx1) = tokio::sync::oneshot::channel::<()>();
    let ready1 = async move {
        let _ = rx1.await;
        Ok::<(), String>(())
    }
    .boxed()
    .shared();
    let ready1_waiter = ready1.clone();
    api.register_pending_namespace(
        ext::ToolNamespace {
            name: "lab".to_owned(),
            aliases: Some(vec!["lab".to_owned()]),
            description: Some("lab tools".to_owned()),
            instructions: None,
        },
        ready1,
    )
    .expect("register");
    let entries = api.get_pending_namespaces().expect("list");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].namespace.name, "lab");

    // A later declaration of the same name replaces the earlier one; the old
    // one settling must not remove the new registration.
    let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
    let ready2 = async move {
        let _ = rx2.await;
        Err::<(), String>("later failed".to_owned())
    }
    .boxed()
    .shared();
    api.register_pending_namespace(
        ext::ToolNamespace {
            name: "lab".to_owned(),
            aliases: Some(vec!["lab".to_owned()]),
            description: Some("lab tools v2".to_owned()),
            instructions: None,
        },
        ready2,
    )
    .expect("replace");
    tx1.send(()).expect("settle old");
    ready1_waiter.await.expect("old outcome");
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let entries = api.get_pending_namespaces().expect("list");
    assert_eq!(
        entries.len(),
        1,
        "old generation cleanup must not remove the newer entry"
    );
    assert_eq!(
        entries[0].namespace.description.as_deref(),
        Some("lab tools v2")
    );

    tx2.send(()).expect("settle new");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if api.get_pending_namespaces().expect("list").is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("new generation cleans up after settling");

    // A failed ready removes the entry too.
    let failed: ext::PendingNamespaceReady =
        futures::future::ready(Err::<(), String>("failed".to_owned()))
            .boxed()
            .shared();
    api.register_pending_namespace(
        ext::ToolNamespace {
            name: "docs".to_owned(),
            aliases: None,
            description: None,
            instructions: None,
        },
        failed,
    )
    .expect("register failed");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if api.get_pending_namespaces().expect("list").is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("failed ready cleans up");

    // The helper entry shape stays usable.
    let ready: ext::PendingNamespaceReady = futures::future::pending::<Result<(), String>>()
        .boxed()
        .shared();
    let entry = pending_namespace_entry("x", ready);
    assert_eq!(entry.namespace.name, "x");

    host.invalidate(None);
    assert!(matches!(
        api.get_pending_namespaces(),
        Err(ExtError::Stale(_))
    ));
    let ready: ext::PendingNamespaceReady = futures::future::pending::<Result<(), String>>()
        .boxed()
        .shared();
    assert!(matches!(
        api.register_pending_namespace(
            ext::ToolNamespace {
                name: "late".to_owned(),
                aliases: None,
                description: None,
                instructions: None,
            },
            ready
        ),
        Err(ExtError::Stale(_))
    ));
}
