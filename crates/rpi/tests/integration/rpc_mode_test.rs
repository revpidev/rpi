//! RPC-mode contract tests for all 32 commands (`docs/rpc.md` is the
//! per-command parity baseline) plus frame formats/error paths.
//!
//! Driven through `run_rpc_mode` full-stack (real `AgentSessionRuntime` +
//! scripted FauxProvider responses); the client sends commands one by one
//! over a duplex stream and checks each response against the rpc.md wire
//! protocol.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use rpi::core::agent_session_runtime::{
    CreateAgentSessionRuntimeFactory, CreateAgentSessionRuntimeResult, CreateRuntimeOptions,
    create_agent_session_runtime,
};
use rpi::core::agent_session_services::{
    CreateAgentSessionServicesOptions, create_agent_session_services,
};
use rpi::core::model_runtime::{CreateModelRuntimeOptions, ModelsPathInput};
use rpi::core::session_manager::{NewSessionOptions, SessionManager};
use rpi::modes::rpc::run_rpc_mode;
use rpi_agent::messages::AgentMessage;
use rpi_ai::types::Model;
use rpi_test_support::faux::{
    FauxAiProvider, FauxAssistantOptions, FauxModelDefinition, FauxProvider, FauxProviderOptions,
    FauxResponseStep, faux_assistant_message,
};

// ---------------------------------------------------------------------------
// Fixture helpers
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
        let dir =
            std::env::temp_dir().join(format!("rpi-rpc-test-{}-{nanos}-{id}", std::process::id()));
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

/// Shared output capture (`Box<dyn Write + Send>` for `run_rpc_mode`).
#[derive(Clone, Default)]
struct SharedBuf {
    inner: Arc<Mutex<Vec<u8>>>,
}

impl SharedBuf {
    fn bytes(&self) -> Vec<u8> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn assistant(text: &str) -> FauxResponseStep {
    faux_assistant_message(text, FauxAssistantOptions::default()).into()
}

/// Two-model default catalog: `faux-1` (reasoning), `faux-2` (plain).
fn default_models() -> Vec<FauxModelDefinition> {
    vec![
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
            reasoning: Some(false),
            input: None,
            input_limits: None,
            cost: None,
            context_window: Some(100_000),
            max_tokens: Some(4096),
            rank: None,
            label: None,
        },
    ]
}

struct RpcSession {
    provider: Arc<FauxProvider>,
    tmp: TempDir,
    cwd: PathBuf,
    stdin: Option<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
    buf: SharedBuf,
    cursor: usize,
    handle: Option<tokio::task::JoinHandle<i32>>,
}

impl RpcSession {
    async fn send(&mut self, command: &Value) {
        let mut line = serde_json::to_string(command).expect("serialize command");
        line.push('\n');
        self.send_raw(&line).await;
    }

    async fn send_raw(&mut self, raw: &str) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(raw.as_bytes()).await.expect("write raw");
        stdin.flush().await.expect("flush raw");
    }

    /// Next stdout line as JSON (15s deadline).
    async fn next_value(&mut self) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            {
                let buffered = self.buf.bytes();
                if let Some(pos) = buffered[self.cursor..].iter().position(|b| *b == b'\n') {
                    let line = String::from_utf8(buffered[self.cursor..self.cursor + pos].to_vec())
                        .expect("utf8 line");
                    self.cursor += pos + 1;
                    return serde_json::from_str(&line).expect("json line");
                }
            }
            assert!(
                Instant::now() < deadline,
                "timeout waiting for rpc line; buffered so far:\n{}",
                String::from_utf8_lossy(&self.buf.bytes())
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Next response (skipping events), optionally matched by id.
    async fn next_response(&mut self, id: Option<&str>) -> Value {
        self.next_response_with_events(id).await.0
    }

    /// Like [`next_response`], but also returns the events seen on the way
    /// (events and responses interleave on one stream; callers that assert
    /// on both must not discard them).
    async fn next_response_with_events(&mut self, id: Option<&str>) -> (Value, Vec<Value>) {
        let mut events = Vec::new();
        loop {
            let value = self.next_value().await;
            if value.get("type").and_then(Value::as_str) != Some("response") {
                events.push(value);
                continue;
            }
            if let Some(id) = id
                && value.get("id").and_then(Value::as_str) != Some(id)
            {
                events.push(value);
                continue;
            }
            return (value, events);
        }
    }

    /// Next event of the given `type` (skipping everything else).
    async fn next_event(&mut self, event_type: &str) -> Value {
        loop {
            let value = self.next_value().await;
            if value.get("type").and_then(Value::as_str) == Some(event_type) {
                return value;
            }
        }
    }

    /// Close stdin (EOF) and await shutdown; buffered output stays readable.
    async fn close_and_wait(&mut self) -> i32 {
        drop(self.stdin.take());
        let handle = self.handle.take().expect("handle");
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("rpc shutdown timed out")
            .expect("rpc task panicked")
    }
}

/// Boot a full RPC session in `tmp`: real runtime + FauxProvider, in-memory
/// session, duplex stdin, captured stdout. `tmp/agent` and `tmp/cwd` must
/// already exist (callers may plant resources in them first).
async fn boot(
    tmp: TempDir,
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
) -> RpcSession {
    boot_with(tmp, provider_options, responses, None).await
}

/// [`boot`] with an injectable extension host (see [`boot_runtime_with`]).
async fn boot_with(
    tmp: TempDir,
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
    extension_host: Option<Arc<rpi_ext_host::host::NativeExtensionHost>>,
) -> RpcSession {
    let (runtime, provider, cwd) =
        boot_runtime_with(&tmp, provider_options, responses, extension_host).await;

    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    let (_read_half, stdin) = tokio::io::split(client_io);
    let server_io = tokio::io::BufReader::new(server_io);
    let buf = SharedBuf::default();
    let writer_buf = buf.clone();
    let handle =
        tokio::spawn(async move { run_rpc_mode(runtime, server_io, Box::new(writer_buf)).await });

    RpcSession {
        provider,
        tmp,
        cwd,
        stdin: Some(stdin),
        buf,
        cursor: 0,
        handle: Some(handle),
    }
}

/// [`boot`] with inline extensions loaded into a FRESH host per session
/// creation — the app.rs `create_runtime` shape, so every replacement
/// session runs the extensions' `session_start` handlers on its own host.
async fn boot_with_inline(
    tmp: TempDir,
    inline: Vec<rpi_ext_host::loader::InlineExtension>,
) -> RpcSession {
    let (runtime, provider, cwd) =
        boot_runtime_with_inline(&tmp, FauxProviderOptions::default(), inline).await;
    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    let (_read_half, stdin) = tokio::io::split(client_io);
    let server_io = tokio::io::BufReader::new(server_io);
    let buf = SharedBuf::default();
    let writer_buf = buf.clone();
    let handle =
        tokio::spawn(async move { run_rpc_mode(runtime, server_io, Box::new(writer_buf)).await });
    RpcSession {
        provider,
        tmp,
        cwd,
        stdin: Some(stdin),
        buf,
        cursor: 0,
        handle: Some(handle),
    }
}

/// [`boot_runtime_with`] variant whose factory builds a fresh
/// `NativeExtensionHost` from `inline` for every session creation.
async fn boot_runtime_with_inline(
    tmp: &TempDir,
    provider_options: FauxProviderOptions,
    inline: Vec<rpi_ext_host::loader::InlineExtension>,
) -> (
    rpi::core::agent_session_runtime::AgentSessionRuntime,
    Arc<FauxProvider>,
    PathBuf,
) {
    use rpi_ext_host::host::NativeExtensionHost;
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let provider = FauxProvider::new(provider_options);
    provider.set_responses(Vec::new());
    let model: Model = provider.get_model(None).expect("faux model");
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
    let factory: CreateAgentSessionRuntimeFactory = {
        let model_runtime = model_runtime.clone();
        let model = model.clone();
        let agent_dir = agent_dir.clone();
        let inline = Arc::new(inline);
        Arc::new(move |options: CreateRuntimeOptions| {
            let model_runtime = model_runtime.clone();
            let model = model.clone();
            let agent_dir = agent_dir.clone();
            let inline = inline.clone();
            Box::pin(async move {
                let services = create_agent_session_services(CreateAgentSessionServicesOptions {
                    cwd: options.cwd.clone(),
                    agent_dir: Some(agent_dir.clone()),
                    settings_manager: None,
                    model_runtime: Some(model_runtime.clone()),
                    extension_flag_values: Vec::new(),
                    resource_loader_options: None,
                })
                .await?;
                let host = NativeExtensionHost::new(&options.cwd.to_string_lossy());
                let errors = host.load_inline(&inline).await;
                assert!(errors.is_empty(), "{errors:?}");
                let host = Arc::new(host);
                let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
                    cwd: Some(options.cwd.clone()),
                    agent_dir: Some(agent_dir.clone()),
                    model_runtime: Some(model_runtime.clone()),
                    model: Some(model),
                    services: Some(services),
                    session_manager: Some(options.session_manager),
                    session_start_event: options.session_start_event,
                    extension_host: Some(host.clone()),
                    ..Default::default()
                })
                .await?;
                rpi::core::extension_actions::bind_session_actions(&host, &created.session).await;
                Ok(CreateAgentSessionRuntimeResult {
                    session: created.session,
                    services: created.services.expect("services passed through"),
                    diagnostics: Vec::new(),
                    model_fallback_message: created.model_fallback_message,
                })
            })
        })
    };
    let session_manager = Arc::new(Mutex::new(
        SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
            .expect("in-memory session"),
    ));
    let runtime = create_agent_session_runtime(
        factory,
        CreateRuntimeOptions {
            cwd: cwd.clone(),
            agent_dir,
            session_manager,
            session_start_event: None,
            project_trust_context: None,
        },
    )
    .await
    .expect("create runtime");
    (runtime, provider, cwd)
}

/// Runtime half of [`boot`] (T18 tests that need a custom stdout writer):
/// real `AgentSessionRuntime` + FauxProvider, in-memory session.
async fn boot_runtime(
    tmp: &TempDir,
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
) -> (
    rpi::core::agent_session_runtime::AgentSessionRuntime,
    Arc<FauxProvider>,
    PathBuf,
) {
    boot_runtime_with(tmp, provider_options, responses, None).await
}

/// [`boot_runtime`] with an injectable extension host: the host is bound
/// into every session the runtime's factory creates, so inline extensions
/// (e.g. a `user_bash` handler) participate in the real RPC dispatch.
async fn boot_runtime_with(
    tmp: &TempDir,
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
    extension_host: Option<Arc<rpi_ext_host::host::NativeExtensionHost>>,
) -> (
    rpi::core::agent_session_runtime::AgentSessionRuntime,
    Arc<FauxProvider>,
    PathBuf,
) {
    let cwd = tmp.path().join("cwd");
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");

    let provider = FauxProvider::new(provider_options);
    provider.set_responses(responses);
    let model: Model = provider.get_model(None).expect("faux model");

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

    let factory: CreateAgentSessionRuntimeFactory = {
        let model_runtime = model_runtime.clone();
        Arc::new(move |options: CreateRuntimeOptions| {
            let model_runtime = model_runtime.clone();
            let model = model.clone();
            let extension_host = extension_host.clone();
            Box::pin(async move {
                let services = create_agent_session_services(CreateAgentSessionServicesOptions {
                    cwd: options.cwd.clone(),
                    agent_dir: Some(options.agent_dir.clone()),
                    settings_manager: None,
                    model_runtime: Some(model_runtime.clone()),
                    extension_flag_values: Vec::new(),
                    resource_loader_options: None,
                })
                .await?;
                let created = rpi::sdk::create_agent_session(rpi::sdk::CreateAgentSessionOptions {
                    cwd: Some(options.cwd.clone()),
                    agent_dir: Some(options.agent_dir.clone()),
                    model_runtime: Some(model_runtime.clone()),
                    model: Some(model),
                    services: Some(services),
                    session_manager: Some(options.session_manager),
                    session_start_event: options.session_start_event,
                    extension_host: extension_host.clone(),
                    ..Default::default()
                })
                .await?;
                Ok(CreateAgentSessionRuntimeResult {
                    session: created.session,
                    services: created.services.expect("services passed through"),
                    diagnostics: Vec::new(),
                    model_fallback_message: created.model_fallback_message,
                })
            })
        })
    };

    let session_manager = Arc::new(Mutex::new(
        SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
            .expect("in-memory session"),
    ));
    let runtime = create_agent_session_runtime(
        factory,
        CreateRuntimeOptions {
            cwd: cwd.clone(),
            agent_dir: agent_dir.clone(),
            session_manager,
            session_start_event: None,
            project_trust_context: None,
        },
    )
    .await
    .expect("create runtime");

    (runtime, provider, cwd)
}

/// Default boot: two-model catalog, fresh temp dirs.
async fn start_rpc(responses: Vec<FauxResponseStep>) -> RpcSession {
    start_rpc_with(FauxProviderOptions::default(), responses).await
}

async fn start_rpc_with(
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
) -> RpcSession {
    let mut options = provider_options;
    if options.models.is_none() {
        options.models = Some(default_models());
    }
    boot(TempDir::new(), options, responses).await
}

/// [`start_rpc_with`] bound to an extension host carrying inline handlers
/// (exercises the extension-intercepting RPC arms end to end).
async fn start_rpc_with_host(
    provider_options: FauxProviderOptions,
    responses: Vec<FauxResponseStep>,
    extension_host: Arc<rpi_ext_host::host::NativeExtensionHost>,
) -> RpcSession {
    let mut options = provider_options;
    if options.models.is_none() {
        options.models = Some(default_models());
    }
    boot_with(TempDir::new(), options, responses, Some(extension_host)).await
}

// ---------------------------------------------------------------------------
// Prompt lifecycle + messages + state + stats
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_lifecycle_messages_state_stats() {
    let mut rpc = start_rpc(vec![assistant("Hello from faux!")]).await;

    // prompt: acceptance response, then the event stream.
    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "hi"}))
        .await;
    let response = rpc.next_response(Some("p1")).await;
    // V16-13 FR-E (rpc-mode.ts:401-415 @ e473b5cd8): the authoritative
    // success response carries the per-input disposition.
    assert_eq!(
        response,
        json!({
            "id": "p1",
            "type": "response",
            "command": "prompt",
            "success": true,
            "data": {"disposition": "started"}
        })
    );

    // Event sequence (rpc.md §Events).
    let mut event_types = Vec::new();
    let mut message_updates = Vec::new();
    let settled_event: Option<Value>;
    loop {
        let event = rpc.next_value().await;
        let event_type = event["type"].as_str().expect("event type").to_owned();
        let done = event_type == "agent_settled";
        if event_type == "message_update" {
            message_updates.push(event.clone());
        }
        if done {
            settled_event = Some(event);
            event_types.push(event_type);
            break;
        }
        event_types.push(event_type);
    }
    let settled_event = settled_event.expect("agent_settled captured");
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "turn_end",
        "agent_end",
        "agent_settled",
    ] {
        assert!(
            event_types.iter().any(|t| t == expected),
            "missing event {expected} in {event_types:?}"
        );
    }
    assert_eq!(event_types.first().map(String::as_str), Some("agent_start"));
    assert_eq!(
        event_types.last().map(String::as_str),
        Some("agent_settled")
    );
    // V17-06 FR-C R3 (#10607): the JSON face carries `aborted`; a completed
    // run reports false (docs/json-rpc.md §Event sequence).
    assert_eq!(
        settled_event["aborted"],
        Value::Bool(false),
        "{settled_event}"
    );

    // T18 (rpc-mode.ts:355-356 toJsonEvent, docs/rpc.md:952-956): wire
    // `message_update` events are delta-only — no cumulative `message`, no
    // `assistantMessageEvent.partial`; `contentIndex`/`delta` carry the
    // stream and `message_end.message` is the authoritative final state.
    assert!(
        !message_updates.is_empty(),
        "expected message_update events in {event_types:?}"
    );
    let mut assembled = String::new();
    for update in &message_updates {
        assert!(
            update.get("message").is_none(),
            "wire message_update must not carry `message`: {update}"
        );
        let delta_event = &update["assistantMessageEvent"];
        assert!(
            delta_event.get("partial").is_none(),
            "wire message_update must not carry `partial`: {update}"
        );
        if delta_event["type"].as_str() == Some("text_delta") {
            assert!(delta_event.get("contentIndex").is_some());
            assembled.push_str(delta_event["delta"].as_str().expect("delta"));
        }
    }
    assert_eq!(assembled, "Hello from faux!");

    // The scripted response was consumed exactly once.
    assert_eq!(rpc.provider.call_count(), 1);

    // get_last_assistant_text
    rpc.send(&json!({"id": "t1", "type": "get_last_assistant_text"}))
        .await;
    let response = rpc.next_response(Some("t1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["text"], "Hello from faux!");

    // get_messages: system + user + assistant (#9548: the leading system
    // declaration is part of the session transcript).
    rpc.send(&json!({"id": "m1", "type": "get_messages"})).await;
    let response = rpc.next_response(Some("m1")).await;
    let messages = response["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[2]["role"], "assistant");

    // get_state: full RpcSessionState shape (rpc.md §get_state).
    rpc.send(&json!({"id": "s1", "type": "get_state"})).await;
    let response = rpc.next_response(Some("s1")).await;
    let data = &response["data"];
    assert_eq!(data["model"]["id"], "faux-1");
    assert_eq!(data["model"]["provider"], "faux");
    assert_eq!(data["thinkingLevel"], "medium");
    assert_eq!(data["isStreaming"], false);
    assert_eq!(data["isCompacting"], false);
    assert_eq!(data["steeringMode"], "one-at-a-time");
    assert_eq!(data["followUpMode"], "one-at-a-time");
    assert!(data["sessionId"].as_str().is_some());
    assert_eq!(data["autoCompactionEnabled"], true);
    // #9548: messageCount includes the leading system declaration.
    assert_eq!(data["messageCount"], 3);
    assert_eq!(data["pendingMessageCount"], 0);
    // in-memory session: no sessionFile / sessionName keys.
    assert!(data.get("sessionFile").is_none());
    assert!(data.get("sessionName").is_none());

    // get_session_stats (rpc.md §get_session_stats).
    rpc.send(&json!({"id": "st1", "type": "get_session_stats"}))
        .await;
    let response = rpc.next_response(Some("st1")).await;
    let data = &response["data"];
    assert_eq!(data["userMessages"], 1);
    assert_eq!(data["assistantMessages"], 1);
    // #9548: totalMessages counts the leading system declaration too.
    assert_eq!(data["totalMessages"], 3);
    assert!(data["tokens"]["input"].as_u64().is_some());
    assert!(data["cost"].as_f64().is_some());
    assert!(data["contextUsage"]["contextWindow"].as_u64().is_some());

    assert_eq!(rpc.close_and_wait().await, 0);
}

/// V16-13 FR-E (rpc-mode.ts:401-415 @ e473b5cd8): an extension command
/// consumes the prompt (`disposition: "handled"`) and no run starts — the
/// client must not wait for `agent_settled`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_extension_command_reports_handled_without_agent_settled() {
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

    let factory: ExtensionFactory = Arc::new(|api| {
        let handler: rpi_ext_host::types::CommandHandlerFn =
            Arc::new(|_args, _ctx| Box::pin(async { Ok(()) }));
        api.register_command("extcmd", None, handler)
            .expect("register command");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new(
        "/nonexistent-rpc-cwd",
    ));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "load errors: {errors:?}");

    let mut rpc = start_rpc_with_host(FauxProviderOptions::default(), vec![], host).await;
    rpc.send(&json!({"id": "h1", "type": "prompt", "message": "/extcmd"}))
        .await;
    let (response, events) = rpc.next_response_with_events(Some("h1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["disposition"], "handled");
    // No run/agent events may precede the response for a handled prompt.
    assert!(
        events.iter().all(|event| event["type"] != "agent_start"),
        "a run started for a handled prompt: {events:?}"
    );
    // The next command's response is the next value on the stream: no
    // `agent_settled` (or any run event) follows.
    rpc.send(&json!({"id": "h2", "type": "get_state"})).await;
    let next = rpc.next_value().await;
    assert_eq!(next["type"], "response");
    assert_eq!(next["id"], "h2");
    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Model + thinking commands
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_and_thinking_commands() {
    let mut rpc = start_rpc(vec![]).await;

    // get_available_models
    rpc.send(&json!({"id": "a1", "type": "get_available_models"}))
        .await;
    let response = rpc.next_response(Some("a1")).await;
    let models = response["data"]["models"].as_array().expect("models");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], "faux-1");
    assert_eq!(models[1]["id"], "faux-2");

    // set_model (ok): data is the full Model object.
    rpc.send(&json!({"id": "sm1", "type": "set_model", "provider": "faux", "modelId": "faux-2"}))
        .await;
    let response = rpc.next_response(Some("sm1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["id"], "faux-2");
    assert_eq!(response["data"]["provider"], "faux");

    // set_model (unknown): `Model not found: provider/id` (rpc-mode.ts:470).
    rpc.send(&json!({"id": "sm2", "type": "set_model", "provider": "faux", "modelId": "nope"}))
        .await;
    let response = rpc.next_response(Some("sm2")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "Model not found: faux/nope");

    // cycle_model: 2 models → next one (currently faux-2 → faux-1), not scoped.
    rpc.send(&json!({"id": "cm1", "type": "cycle_model"})).await;
    let response = rpc.next_response(Some("cm1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["model"]["id"], "faux-1");
    assert_eq!(response["data"]["isScoped"], false);
    assert!(response["data"]["thinkingLevel"].as_str().is_some());

    // get_available_thinking_levels (reasoning model faux-1).
    rpc.send(&json!({"id": "tl1", "type": "get_available_thinking_levels"}))
        .await;
    let response = rpc.next_response(Some("tl1")).await;
    assert_eq!(
        response["data"]["levels"],
        json!(["off", "minimal", "low", "medium", "high"])
    );

    // set_thinking_level + thinking_level_changed event.
    rpc.send(&json!({"id": "tl2", "type": "set_thinking_level", "level": "high"}))
        .await;
    let (response, events) = rpc.next_response_with_events(Some("tl2")).await;
    assert_eq!(response["success"], true);
    let event = events
        .iter()
        .find(|e| e["type"] == "thinking_level_changed")
        .expect("thinking_level_changed event");
    assert_eq!(event["level"], "high");

    // cycle_thinking_level: high wraps to off.
    rpc.send(&json!({"id": "tl3", "type": "cycle_thinking_level"}))
        .await;
    let response = rpc.next_response(Some("tl3")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["level"], "off");

    assert_eq!(rpc.close_and_wait().await, 0);
}

/// cycle_model / cycle_thinking_level null-data paths for single-model / no-reasoning setups
/// (rpc.md §cycle_model §cycle_thinking_level)。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cycle_commands_null_data_paths() {
    let mut rpc = start_rpc_with(
        FauxProviderOptions {
            models: Some(vec![FauxModelDefinition {
                id: "faux-1".to_owned(),
                name: None,
                reasoning: Some(false),
                input: None,
                input_limits: None,
                cost: None,
                context_window: Some(8192),
                max_tokens: Some(4096),
                rank: None,
                label: None,
            }]),
            ..Default::default()
        },
        vec![],
    )
    .await;

    rpc.send(&json!({"id": "cm1", "type": "cycle_model"})).await;
    let response = rpc.next_response(Some("cm1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"], Value::Null);

    rpc.send(&json!({"id": "ct1", "type": "cycle_thinking_level"}))
        .await;
    let response = rpc.next_response(Some("ct1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"], Value::Null);

    // A non-reasoning model's only available level is off (rpc.md §get_available_thinking_levels).
    rpc.send(&json!({"id": "tl1", "type": "get_available_thinking_levels"}))
        .await;
    let response = rpc.next_response(Some("tl1")).await;
    assert_eq!(response["data"]["levels"], json!(["off"]));

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Queue modes / compaction & retry toggles
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_mode_and_toggle_commands() {
    let mut rpc = start_rpc(vec![]).await;

    rpc.send(&json!({"id": "q1", "type": "set_steering_mode", "mode": "all"}))
        .await;
    assert_eq!(rpc.next_response(Some("q1")).await["success"], true);

    rpc.send(&json!({"id": "q2", "type": "set_follow_up_mode", "mode": "all"}))
        .await;
    assert_eq!(rpc.next_response(Some("q2")).await["success"], true);

    rpc.send(&json!({"id": "q3", "type": "set_auto_compaction", "enabled": false}))
        .await;
    assert_eq!(rpc.next_response(Some("q3")).await["success"], true);

    rpc.send(&json!({"id": "q4", "type": "set_auto_retry", "enabled": false}))
        .await;
    assert_eq!(rpc.next_response(Some("q4")).await["success"], true);

    rpc.send(&json!({"id": "q5", "type": "abort_retry"})).await;
    assert_eq!(rpc.next_response(Some("q5")).await["success"], true);

    rpc.send(&json!({"id": "q6", "type": "get_state"})).await;
    let data = rpc.next_response(Some("q6")).await;
    assert_eq!(data["data"]["steeringMode"], "all");
    assert_eq!(data["data"]["followUpMode"], "all");
    assert_eq!(data["data"]["autoCompactionEnabled"], false);

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Bash commands
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_commands() {
    let mut rpc = start_rpc(vec![]).await;

    // bash with id: bash_execution_update events carry the command id
    // (rpc.md §bash_execution_update).
    rpc.send(&json!({"id": "b1", "type": "bash", "command": "printf 'hello-rpc'"}))
        .await;
    let update = rpc.next_event("bash_execution_update").await;
    assert_eq!(update["id"], "b1");
    assert!(
        update["delta"]
            .as_str()
            .expect("delta")
            .contains("hello-rpc")
    );
    let response = rpc.next_response(Some("b1")).await;
    let data = &response["data"];
    assert_eq!(data["output"], "hello-rpc");
    assert_eq!(data["exitCode"], 0);
    assert_eq!(data["cancelled"], false);
    assert_eq!(data["truncated"], false);
    assert!(data.get("fullOutputPath").is_none());

    // bashExecution message landed in the message state (rpc.md §bash).
    rpc.send(&json!({"id": "b2", "type": "get_messages"})).await;
    let response = rpc.next_response(Some("b2")).await;
    let messages = response["data"]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "bashExecution");
    assert_eq!(messages[0]["command"], "printf 'hello-rpc'");
    assert_eq!(messages[0]["output"], "hello-rpc");

    // abort_bash with nothing running: success no-op.
    rpc.send(&json!({"id": "b3", "type": "abort_bash"})).await;
    assert_eq!(rpc.next_response(Some("b3")).await["success"], true);

    assert_eq!(rpc.close_and_wait().await, 0);
}

/// Review fix regression: the RPC `bash` command runs the extension
/// `user_bash` interception with the SAME contract as the interactive
/// `!`/`!!` path — a full-replacement result skips local execution (and is
/// recorded), a handler error ABORTS the command (fail-closed, never a
/// silent local fallback), and only an abstention runs locally. Reverting
/// the interception (back to bare `execute_bash`) turns this red: the
/// replacement arm would run the (nonexistent) command locally, the error
/// arm would succeed, and the handler would never see any command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_runs_user_bash_interception() {
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let register = {
        let seen = seen.clone();
        move |api: &rpi_ext_host::api::ExtensionApi| {
            let seen = seen.clone();
            api.on(
                "user_bash",
                Arc::new(move |payload: Value, _ctx| {
                    let seen = seen.clone();
                    Box::pin(async move {
                        let command = payload.get("command").and_then(Value::as_str).unwrap_or("");
                        seen.lock().unwrap().push(command.to_string());
                        if command.contains("replace") {
                            Ok(json!({
                                "result": {
                                    "output": "extension output",
                                    "exitCode": 7,
                                    "cancelled": false,
                                    "truncated": false,
                                }
                            }))
                        } else if command.contains("fail") {
                            Err("Routing failed".to_owned())
                        } else {
                            // Abstain: JSON null continues to local execution.
                            Ok(Value::Null)
                        }
                    })
                        as std::pin::Pin<
                            Box<dyn std::future::Future<Output = Result<Value, String>> + Send>,
                        >
                }),
            )
            .expect("register user_bash handler");
        }
    };
    let factory: ExtensionFactory = Arc::new(move |api| {
        register(&api);
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new(
        "/nonexistent-rpc-cwd",
    ));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "load errors: {errors:?}");

    let mut rpc = start_rpc_with_host(FauxProviderOptions::default(), vec![], host).await;

    // 1) Full replacement: the command is not even executable, so a bare
    //    local-execution revert would fail with a nonzero exit — the
    //    replacement output/exit code must win and be recorded.
    rpc.send(&json!({"id": "r1", "type": "bash", "command": "replace: definitely-not-a-command"}))
        .await;
    let response = rpc.next_response(Some("r1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["output"], "extension output");
    assert_eq!(response["data"]["exitCode"], 7);

    rpc.send(&json!({"id": "r2", "type": "get_messages"})).await;
    let response = rpc.next_response(Some("r2")).await;
    let messages = response["data"]["messages"].as_array().expect("messages");
    let bash_entry = messages
        .iter()
        .find(|m| m["role"] == "bashExecution")
        .expect("the replacement is recorded as a bashExecution message");
    assert_eq!(bash_entry["command"], "replace: definitely-not-a-command");
    assert_eq!(bash_entry["output"], "extension output");

    // 2) Handler error: fail-closed — the response carries the handler's
    //    own message (upstream rpc-mode.ts:792-800) and nothing is recorded
    //    (no local execution of any kind).
    rpc.send(&json!({"id": "r3", "type": "bash", "command": "fail: definitely-not-a-command"}))
        .await;
    let response = rpc.next_response(Some("r3")).await;
    assert_eq!(response["success"], false);
    assert!(
        response["error"]
            .as_str()
            .unwrap_or("")
            .contains("Routing failed"),
        "error was: {}",
        response["error"]
    );

    rpc.send(&json!({"id": "r4", "type": "get_messages"})).await;
    let response = rpc.next_response(Some("r4")).await;
    let messages = response["data"]["messages"].as_array().expect("messages");
    assert_eq!(
        messages
            .iter()
            .filter(|m| m["role"] == "bashExecution")
            .count(),
        1,
        "the aborted command records nothing"
    );

    // 3) Abstention: local execution runs the real command.
    rpc.send(&json!({"id": "r5", "type": "bash", "command": "printf local-ok"}))
        .await;
    let response = rpc.next_response(Some("r5")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["output"], "local-ok");
    assert_eq!(response["data"]["exitCode"], 0);

    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "replace: definitely-not-a-command".to_string(),
            "fail: definitely-not-a-command".to_string(),
            "printf local-ok".to_string(),
        ],
        "the handler saw every command exactly once"
    );
    assert_eq!(rpc.close_and_wait().await, 0);
}

/// bash running can be cancelled by abort_bash (bash/abort_bash round-trip).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_abort_roundtrip() {
    let mut rpc = start_rpc(vec![]).await;

    rpc.send(&json!({"id": "b1", "type": "bash", "command": "sleep 30"}))
        .await;
    // Give the executor some startup time, then send abort.
    tokio::time::sleep(Duration::from_millis(150)).await;
    rpc.send(&json!({"id": "b2", "type": "abort_bash"})).await;
    assert_eq!(rpc.next_response(Some("b2")).await["success"], true);
    let response = rpc.next_response(Some("b1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["cancelled"], true);

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Entries / tree / fork messages
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entries_tree_fork_messages() {
    let mut rpc = start_rpc(vec![assistant("answer one")]).await;
    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "question one"}))
        .await;
    rpc.next_response(Some("p1")).await;
    rpc.next_event("agent_settled").await;

    // get_fork_messages (rpc.md §get_fork_messages).
    rpc.send(&json!({"id": "f1", "type": "get_fork_messages"}))
        .await;
    let response = rpc.next_response(Some("f1")).await;
    let fork_messages = response["data"]["messages"].as_array().expect("messages");
    assert_eq!(fork_messages.len(), 1);
    assert_eq!(fork_messages[0]["text"], "question one");
    let fork_entry_id = fork_messages[0]["entryId"]
        .as_str()
        .expect("entryId")
        .to_owned();

    // get_entries: full list + leafId.
    rpc.send(&json!({"id": "e1", "type": "get_entries"})).await;
    let response = rpc.next_response(Some("e1")).await;
    let entries = response["data"]["entries"].as_array().expect("entries");
    assert!(entries.len() >= 3, "entries: {entries:?}");
    let first_id = entries[0]["id"].as_str().expect("entry id").to_owned();
    let leaf_id = response["data"]["leafId"]
        .as_str()
        .expect("leafId")
        .to_owned();
    assert_eq!(
        leaf_id,
        entries.last().expect("last")["id"]
            .as_str()
            .expect("last id")
    );

    // get_entries with since cursor: strictly after the given id.
    rpc.send(&json!({"id": "e2", "type": "get_entries", "since": first_id}))
        .await;
    let response = rpc.next_response(Some("e2")).await;
    let remaining = response["data"]["entries"].as_array().expect("entries");
    assert_eq!(remaining.len(), entries.len() - 1);

    // get_entries with unknown since: error (rpc.md §get_entries).
    rpc.send(&json!({"id": "e3", "type": "get_entries", "since": "nope"}))
        .await;
    let response = rpc.next_response(Some("e3")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "Entry not found: nope");

    // get_tree: {entry, children} nodes + leafId.
    rpc.send(&json!({"id": "e4", "type": "get_tree"})).await;
    let response = rpc.next_response(Some("e4")).await;
    let tree = response["data"]["tree"].as_array().expect("tree");
    assert_eq!(tree.len(), 1, "single root expected: {tree:?}");
    assert!(tree[0]["entry"]["id"].as_str().is_some());
    assert!(tree[0]["children"].as_array().is_some());
    assert_eq!(response["data"]["leafId"], leaf_id);

    // fork from the user message (rpc.md §fork).
    rpc.send(&json!({"id": "f2", "type": "fork", "entryId": fork_entry_id}))
        .await;
    let response = rpc.next_response(Some("f2")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["text"], "question one");
    assert_eq!(response["data"]["cancelled"], false);

    // After fork-before the user message: session replaced, empty branch.
    rpc.send(&json!({"id": "f3", "type": "get_last_assistant_text"}))
        .await;
    let response = rpc.next_response(Some("f3")).await;
    assert_eq!(response["data"]["text"], Value::Null);

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Session replacement: new_session / clone / switch_session
// ---------------------------------------------------------------------------

/// #10470 / #12230 (rpc-mode.ts:323-336 @ fb0fe823, V110-02 FR-C R2):
/// the RPC client receives the events emitted by `session_start` handlers —
/// at startup and on every replacement — because the stream is subscribed
/// before `bind_extensions`; the runtime callback is the only rebind, so
/// `session_start` runs exactly once per session (one marker entry each).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_start_handler_events_reach_the_client_once_per_session() {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::InlineExtension;
    use rpi_ext_host::types as ext;

    let tmp = TempDir::new();
    let inline = vec![InlineExtension::Anonymous(Arc::new(|api: ExtensionApi| {
        let api_for_handler = api.clone();
        api.on(
            ext::EVENT_SESSION_START,
            Arc::new(move |_payload, _ctx| {
                let api = api_for_handler.clone();
                Box::pin(async move {
                    api.append_entry("start-marker", None)
                        .expect("append entry");
                    Ok(Value::Null)
                })
            }),
        )
        .expect("on session_start");
        Box::pin(async { Ok(()) })
    }))];
    let mut rpc = boot_with_inline(tmp, inline).await;

    // Startup: the handler's entry reaches the client before any command.
    let event = rpc.next_event("entry_appended").await;
    assert_eq!(event["entry"]["customType"], "start-marker", "{event}");

    // new_session: exactly one marker for the new session, delivered before
    // the command's response.
    rpc.send(&json!({"id": "n1", "type": "new_session"})).await;
    let (response, events) = rpc.next_response_with_events(Some("n1")).await;
    assert_eq!(response["success"], true, "{response}");
    let markers: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "entry_appended" && e["entry"]["customType"] == "start-marker")
        .collect();
    assert_eq!(
        markers.len(),
        1,
        "one session_start per replacement: {events:?}"
    );

    // fork: same for the forked session.
    rpc.send(&json!({"id": "f1", "type": "fork", "entryId": "nope"}))
        .await;
    let (response, events) = rpc.next_response_with_events(Some("f1")).await;
    let markers = events
        .iter()
        .filter(|e| e["type"] == "entry_appended" && e["entry"]["customType"] == "start-marker")
        .count();
    // A missing entry id errors without replacing the session: no marker.
    if response["success"] == false {
        assert_eq!(markers, 0, "{events:?}");
    } else {
        assert_eq!(markers, 1, "{events:?}");
    }
    rpc.close_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_replacement_commands() {
    let mut rpc = start_rpc(vec![assistant("first answer")]).await;

    // One prompt so clone has a message-bearing leaf.
    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "hello"}))
        .await;
    rpc.next_response(Some("p1")).await;
    rpc.next_event("agent_settled").await;

    // clone: duplicate the active branch at the current position.
    rpc.send(&json!({"id": "c1", "type": "clone"})).await;
    let response = rpc.next_response(Some("c1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["cancelled"], false);

    // new_session with parentSession (rpc.md §new_session).
    rpc.send(&json!({"id": "n1", "type": "new_session", "parentSession": "/tmp/parent.jsonl"}))
        .await;
    let response = rpc.next_response(Some("n1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["cancelled"], false);

    // The replacement rebinds: get_state reports the fresh session.
    rpc.send(&json!({"id": "n2", "type": "get_state"})).await;
    let response = rpc.next_response(Some("n2")).await;
    assert_eq!(response["data"]["messageCount"], 0);

    // switch_session to a file-backed session created beforehand.
    let other_dir = rpc.tmp.path().join("other-sessions");
    std::fs::create_dir_all(&other_dir).expect("other session dir");
    let mut other_manager =
        SessionManager::create(&rpc.cwd, Some(&other_dir), NewSessionOptions::default())
            .expect("create other session");
    let other_id = other_manager.get_session_id().to_owned();
    // SessionManager defers persistence: the file is only created on the first
    // assistant message (session-manager.ts `_persist`); add one first so the header
    // is actually written.
    other_manager
        .append_message(AgentMessage::Assistant(faux_assistant_message(
            "seed",
            FauxAssistantOptions::default(),
        )))
        .expect("append seed message");
    let other_path = other_manager
        .get_session_file()
        .expect("other session file")
        .to_path_buf();

    rpc.send(&json!({"id": "sw1", "type": "switch_session", "sessionPath": other_path.to_string_lossy()}))
        .await;
    let response = rpc.next_response(Some("sw1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["cancelled"], false);

    rpc.send(&json!({"id": "sw2", "type": "get_state"})).await;
    let response = rpc.next_response(Some("sw2")).await;
    assert_eq!(response["data"]["sessionId"], other_id);
    assert_eq!(
        response["data"]["sessionFile"].as_str().map(Path::new),
        Some(other_path.as_path())
    );

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// compact
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_command() {
    // Small sessions are not compactable by default (keepRecentTokens=20000); tighten
    // the threshold so the cut point lands exactly on the second user message (turn
    // start, a single summary call, avoiding the split-turn double call).
    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"compaction": {"keepRecentTokens": 5}}"#,
    )
    .expect("write settings.json");

    let mut rpc = boot(
        tmp,
        FauxProviderOptions {
            models: Some(default_models()),
            ..Default::default()
        },
        vec![
            assistant("first answer"),
            assistant("second answer"),
            assistant("Summary of the conversation so far."),
        ],
    )
    .await;

    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "one"}))
        .await;
    rpc.next_response(Some("p1")).await;
    rpc.next_event("agent_settled").await;
    rpc.send(&json!({"id": "p2", "type": "prompt", "message": "two"}))
        .await;
    rpc.next_response(Some("p2")).await;
    rpc.next_event("agent_settled").await;

    rpc.send(&json!({"id": "cp1", "type": "compact", "customInstructions": "Focus on code"}))
        .await;
    // compaction_start / compaction_end events (rpc.md §compaction_start).
    let start = rpc.next_event("compaction_start").await;
    assert_eq!(start["reason"], "manual");
    let end = rpc.next_event("compaction_end").await;
    assert_eq!(end["reason"], "manual");
    assert_eq!(end["aborted"], false);

    let response = rpc.next_response(Some("cp1")).await;
    assert_eq!(response["success"], true, "compact response: {response}");
    let data = &response["data"];
    assert_eq!(data["summary"], "Summary of the conversation so far.");
    assert!(data["firstKeptEntryId"].as_str().is_some());
    assert!(data["tokensBefore"].as_u64().is_some());
    assert!(data["estimatedTokensAfter"].as_u64().is_some());

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// steer / follow_up / abort during streaming
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steer_follow_up_abort_during_streaming() {
    // Slow stream (tokens_per_second rate limit) keeps the prompt interactive mid-flight.
    let long_text = "word ".repeat(400);
    let mut rpc = start_rpc_with(
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        vec![
            assistant(&long_text),
            assistant("after steer"),
            assistant("steer note answer"),
            assistant("later answer"),
        ],
    )
    .await;

    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "start"}))
        .await;
    rpc.next_response(Some("p1")).await;
    rpc.next_event("agent_start").await;

    // prompt while streaming without streamingBehavior → rejection
    // (rpc.md §prompt "If the agent is streaming and no streamingBehavior
    // is specified, the command returns an error").
    rpc.send(&json!({"id": "p2", "type": "prompt", "message": "no behavior"}))
        .await;
    let response = rpc.next_response(Some("p2")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["command"], "prompt");
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("streamingBehavior")
    );

    // prompt with streamingBehavior=steer queues instead (rpc.md §prompt).
    rpc.send(&json!({"id": "p3", "type": "prompt", "message": "steer via prompt", "streamingBehavior": "steer"}))
        .await;
    let (response, events) = rpc.next_response_with_events(Some("p3")).await;
    assert_eq!(response["success"], true);
    // V16-13 FR-E: a streamed prompt reports `queued`.
    assert_eq!(response["data"]["disposition"], "queued");
    let queue = events
        .iter()
        .find(|e| e["type"] == "queue_update")
        .expect("queue_update event");
    assert_eq!(queue["steering"], json!(["steer via prompt"]));

    // steer command (rpc.md §steer).
    rpc.send(&json!({"id": "st1", "type": "steer", "message": "steer note"}))
        .await;
    let response = rpc.next_response(Some("st1")).await;
    assert_eq!(response["success"], true);
    // V16-13 FR-E: steer/follow_up report their `QueuedInputDisposition`.
    assert_eq!(response["data"]["disposition"], "queued");

    // follow_up command (rpc.md §follow_up).
    rpc.send(&json!({"id": "fu1", "type": "follow_up", "message": "later"}))
        .await;
    let response = rpc.next_response(Some("fu1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["disposition"], "queued");

    // abort stops the in-flight run (rpc.md §abort).
    rpc.send(&json!({"id": "ab1", "type": "abort"})).await;
    let (response, events) = rpc.next_response_with_events(Some("ab1")).await;
    assert_eq!(response["success"], true);
    assert!(
        events.iter().any(|e| e["type"] == "agent_settled"),
        "agent_settled missing: {events:?}"
    );

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// clear_queue (a79b37334, #8432)
// ---------------------------------------------------------------------------

/// `clear_queue` returns both queues' text and purges them: after the
/// clear, `abort` settles the session without consuming the queued
/// steering (docs/rpc.md:137-158 — clients compose Esc as
/// `clear_queue` + `abort`, then restore the returned text in the
/// editor).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clear_queue_returns_and_purges_queues() {
    let long_text = "word ".repeat(400);
    let mut rpc = start_rpc_with(
        FauxProviderOptions {
            tokens_per_second: Some(60.0),
            ..Default::default()
        },
        vec![assistant(&long_text)],
    )
    .await;

    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "start"}))
        .await;
    rpc.next_response(Some("p1")).await;
    rpc.next_event("agent_start").await;
    // #9548 race hardening: the loop runs one initial steering poll before
    // the first LLM call (agent_start → prompt/tool declaration events →
    // poll). A steer sent right after agent_start can slip in ahead of that
    // poll and be delivered immediately, so wait for the first
    // `message_update` (streaming started ⇒ the poll has long passed)
    // before queueing — same shape as the fixture generator's
    // `waitForEvent("message_update")`.
    rpc.next_event("message_update").await;

    // Queue one steering and one follow-up while the stream is in flight.
    rpc.send(&json!({"id": "st1", "type": "steer", "message": "steer note"}))
        .await;
    assert_eq!(rpc.next_response(Some("st1")).await["success"], true);
    rpc.send(&json!({"id": "fu1", "type": "follow_up", "message": "later"}))
        .await;
    assert_eq!(rpc.next_response(Some("fu1")).await["success"], true);

    // `clear_queue` returns both queues' text (rpc.md:141-152).
    rpc.send(&json!({"id": "cq1", "type": "clear_queue"})).await;
    let (response, events) = rpc.next_response_with_events(Some("cq1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["command"], "clear_queue");
    assert_eq!(
        response["data"],
        json!({"steering": ["steer note"], "followUp": ["later"]})
    );
    // The clear also emits a `queue_update` with both queues emptied
    // (`emitQueueUpdate` inside `clearQueue`, agent-session.ts:1587-1595).
    let queue = events
        .iter()
        .find(|e| e["type"] == "queue_update")
        .expect("queue_update event");
    assert_eq!(queue["steering"], json!([]));
    assert_eq!(queue["followUp"], json!([]));

    // Esc composition (rpc.md:155-158): `abort` after `clear_queue` waits
    // for the session to become idle before responding — the cleared
    // steering is NOT consumed (no new turn for it).
    rpc.send(&json!({"id": "ab1", "type": "abort"})).await;
    let (response, events) = rpc.next_response_with_events(Some("ab1")).await;
    assert_eq!(response["success"], true);
    assert!(
        events.iter().any(|e| e["type"] == "agent_settled"),
        "agent_settled missing: {events:?}"
    );
    assert!(
        !events.iter().any(|e| e["type"] == "turn_start"),
        "cleared steering must not drive a new turn: {events:?}"
    );

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// set_session_name / get_commands
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_name_and_get_commands() {
    let mut rpc = start_rpc(vec![]).await;

    // Empty dir: no extension commands/templates/skills (built-in TUI commands are
    // not in the list, rpc.md §get_commands).
    rpc.send(&json!({"id": "c1", "type": "get_commands"})).await;
    let response = rpc.next_response(Some("c1")).await;
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["commands"], json!([]));

    // set_session_name + get_state.sessionName (rpc.md §set_session_name)。
    rpc.send(&json!({"id": "n1", "type": "set_session_name", "name": "my-session"}))
        .await;
    assert_eq!(rpc.next_response(Some("n1")).await["success"], true);
    rpc.send(&json!({"id": "n2", "type": "get_state"})).await;
    let response = rpc.next_response(Some("n2")).await;
    assert_eq!(response["data"]["sessionName"], "my-session");

    // Empty name → error (rpc-mode.ts:642-645).
    rpc.send(&json!({"id": "n3", "type": "set_session_name", "name": "   "}))
        .await;
    let response = rpc.next_response(Some("n3")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["error"], "Session name cannot be empty");

    assert_eq!(rpc.close_and_wait().await, 0);
}

/// get_commands prompt templates and sourceInfo reconstruction (user scope,
/// prompt-templates.ts `getSourceInfo`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_commands_with_prompt_template() {
    let tmp = TempDir::new();
    let prompts_dir = tmp.path().join("agent/prompts");
    std::fs::create_dir_all(&prompts_dir).expect("prompts dir");
    std::fs::write(
        prompts_dir.join("hello.md"),
        "---\ndescription: Greeting template\n---\n\nSay hello.\n",
    )
    .expect("write prompt template");

    let mut rpc = boot(
        tmp,
        FauxProviderOptions {
            models: Some(default_models()),
            ..Default::default()
        },
        vec![],
    )
    .await;
    rpc.send(&json!({"id": "c1", "type": "get_commands"})).await;
    let response = rpc.next_response(Some("c1")).await;
    let commands = response["data"]["commands"].as_array().expect("commands");
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["name"], "hello");
    assert_eq!(commands[0]["description"], "Greeting template");
    assert_eq!(commands[0]["source"], "prompt");
    let source_info = &commands[0]["sourceInfo"];
    assert_eq!(source_info["scope"], "user");
    assert_eq!(source_info["origin"], "top-level");
    assert_eq!(source_info["source"], "local");
    assert!(
        source_info["path"]
            .as_str()
            .expect("path")
            .ends_with("hello.md")
    );

    assert_eq!(rpc.close_and_wait().await, 0);
}

// ---------------------------------------------------------------------------
// Protocol errors + framing
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn protocol_errors_and_framing() {
    let mut rpc = start_rpc(vec![]).await;

    // Invalid JSON → command:"parse" (rpc.md §Error Handling).
    rpc.send_raw("this is not json\n").await;
    let response = rpc.next_response(None).await;
    assert_eq!(response["command"], "parse");
    assert_eq!(response["success"], false);
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .starts_with("Failed to parse command: ")
    );
    assert!(response.get("id").is_none());

    // Empty / whitespace-only lines also return a parse error (upstream does not
    // filter empty lines; JSON.parse("") throws).
    rpc.send_raw("\n").await;
    let response = rpc.next_response(None).await;
    assert_eq!(response["command"], "parse");
    assert_eq!(response["success"], false);
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .starts_with("Failed to parse command: ")
    );

    // Unknown command (rpc-mode.ts:695-698).
    rpc.send(&json!({"id": "u1", "type": "frobnicate"})).await;
    let response = rpc.next_response(Some("u1")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["command"], "frobnicate");
    assert_eq!(response["error"], "Unknown command: frobnicate");

    // Non-string type: the command echoes the original value (upstream
    // error(id, unknownCommand.type, ...)).
    rpc.send_raw("{\"id\":\"u9\",\"type\":42}\n").await;
    let response = rpc.next_response(Some("u9")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["command"], 42);
    assert_eq!(response["error"], "Unknown command: 42");

    // Missing type: the command key is omitted entirely (JSON.stringify drops
    // undefined).
    rpc.send_raw("{\"id\":\"u10\"}\n").await;
    let response = rpc.next_response(Some("u10")).await;
    assert_eq!(response["success"], false);
    assert!(response.get("command").is_none());
    assert_eq!(response["error"], "Unknown command: undefined");

    // Known command with a malformed field shape → boundary rejection (upstream is a
    // TypeError, also success:false).
    rpc.send(&json!({"id": "u2", "type": "prompt"})).await;
    let response = rpc.next_response(Some("u2")).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["command"], "prompt");

    // extension_ui_response with no matching request: silently ignored (later
    // commands are unaffected).
    rpc.send(&json!({"type": "extension_ui_response", "id": "nobody", "value": "x"}))
        .await;

    // U+2028/U+2029 inside a payload do not split it + CRLF tolerance (jsonl.ts frame
    // semantics).
    rpc.send_raw(
        "{\"id\":\"f1\",\"type\":\"set_session_name\",\"name\":\"a\u{2028}b\u{2029}c\"}\r\n",
    )
    .await;
    let response = rpc.next_response(Some("f1")).await;
    assert_eq!(response["success"], true);
    rpc.send(&json!({"id": "f2", "type": "get_state"})).await;
    let response = rpc.next_response(Some("f2")).await;
    assert_eq!(response["data"]["sessionName"], "a\u{2028}b\u{2029}c");

    // A trailing line without a final newline is still processed (jsonl.ts:43-49),
    // then EOF closes normally.
    rpc.send_raw("{\"id\":\"f3\",\"type\":\"get_available_thinking_levels\"}")
        .await;
    assert_eq!(rpc.close_and_wait().await, 0);
    let response = rpc.next_response(Some("f3")).await;
    assert_eq!(response["success"], true);
    assert_eq!(
        response["data"]["levels"],
        json!(["off", "minimal", "low", "medium", "high"])
    );
}

// ---------------------------------------------------------------------------
// export_html (T14-W5: real export; in-memory sessions report the upstream error)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_html_in_memory_session_errors() {
    let mut rpc = start_rpc(vec![]).await;
    rpc.send(&json!({"id": "x1", "type": "export_html"})).await;
    let response = rpc.next_response(Some("x1")).await;
    assert_eq!(response["success"], false);
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("Cannot export in-memory session to HTML")
    );

    assert_eq!(rpc.close_and_wait().await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_extension_shutdown_starts_draining_without_eof() {
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/tmp"));
    let mut rpc =
        start_rpc_with_host(FauxProviderOptions::default(), Vec::new(), host.clone()).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while host.runtime().context_actions().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "RPC input never became ready"
        );
        tokio::task::yield_now().await;
    }
    // The shutdown handler is bound by `bind_extensions`, which runs after
    // the context actions are attached; a request that lands before it is
    // bound is dropped (no handler yet), so keep asking until the mode
    // acts on it — an idle shutdown must never wait for stdin EOF.
    let mut handle = rpc.handle.take().expect("rpc handle");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let code = loop {
        host.core().create_context().shutdown().expect("shutdown");
        match tokio::time::timeout(Duration::from_millis(50), &mut handle).await {
            Ok(joined) => break joined.expect("join"),
            Err(_) if std::time::Instant::now() < deadline => continue,
            Err(_) => panic!("idle shutdown must not wait for EOF"),
        }
    };
    assert_eq!(code, 0);
}

// ---------------------------------------------------------------------------
// Signal exit codes (print-mode.ts / rpc-mode.ts: SIGTERM=143 / SIGHUP=129)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn signal_exit_code(signal: libc::c_int, expected_code: i32, repeat_signal: bool) {
    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{"providers":{"faux":{"name":"Faux","baseUrl":"http://127.0.0.1:9/unreachable","api":"anthropic-messages","apiKey":"FAUX_E2E_KEY","models":[{"id":"faux-1","name":"Faux One","reasoning":true,"input":["text"],"cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},"contextWindow":200000,"maxTokens":8192}]}}}"#,
    )
    .expect("write models.json");

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rpi-rpc"))
        .args([
            "--no-session",
            "--provider",
            "faux",
            "--model",
            "faux/faux-1",
        ])
        .env("RPI_CODING_AGENT_DIR", &agent_dir)
        .env("FAUX_E2E_KEY", "dummy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn rpi-rpc");

    // Wait for the startup pipeline (rpc loop in place), then send the signal.
    std::thread::sleep(std::time::Duration::from_millis(800));
    let output_writer = repeat_signal.then(|| {
        let mut input = child.stdin.take().expect("stdin");
        std::thread::spawn(move || {
            for index in 0..2000 {
                let command = format!("{{\"id\":\"fill-{index}\",\"type\":\"get_state\"}}\n");
                if std::io::Write::write_all(&mut input, command.as_bytes()).is_err() {
                    break;
                }
            }
        })
    });
    unsafe {
        libc::kill(child.id() as libc::pid_t, signal);
        if repeat_signal {
            // Distinct deliveries are required: POSIX coalesces identical
            // standard signals sent back-to-back.
            std::thread::sleep(std::time::Duration::from_millis(100));
            libc::kill(child.id() as libc::pid_t, signal);
        }
    }
    // Keep stdin open for the single-signal case: `Child::wait` closes it,
    // which would race the signal with the EOF path (exit 0 instead of 143).
    let held_stdin = if repeat_signal {
        None
    } else {
        child.stdin.take()
    };
    let status = child.wait().expect("wait");
    drop(held_stdin);
    if let Some(writer) = output_writer {
        writer.join().expect("output writer");
    }
    assert_eq!(status.code(), Some(expected_code));
}

#[cfg(unix)]
#[test]
fn rpc_mode_sigterm_exits_143() {
    signal_exit_code(libc::SIGTERM, 143, true);
}

#[cfg(unix)]
#[test]
fn rpc_mode_sighup_exits_129() {
    signal_exit_code(libc::SIGHUP, 129, true);
}

#[cfg(unix)]
#[test]
fn rpc_mode_first_sigterm_finishes_cleanup() {
    signal_exit_code(libc::SIGTERM, 143, false);
}

#[test]
fn rpi_rpc_bin_end_to_end() {
    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("models.json"),
        r#"{
  "providers": {
    "faux": {
      "name": "Faux",
      "baseUrl": "http://127.0.0.1:9/unreachable",
      "api": "anthropic-messages",
      "apiKey": "FAUX_E2E_KEY",
      "models": [
        {
          "id": "faux-1",
          "name": "Faux One",
          "reasoning": true,
          "input": ["text"],
          "cost": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite": 0.2},
          "contextWindow": 200000,
          "maxTokens": 8192
        }
      ]
    }
  }
}"#,
    )
    .expect("write models.json");

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rpi-rpc"))
        .args([
            "--no-session",
            "--provider",
            "faux",
            "--model",
            "faux/faux-1",
        ])
        .env("RPI_CODING_AGENT_DIR", &agent_dir)
        .env("FAUX_E2E_KEY", "dummy")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .and_then(|mut child| {
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(b"{\"id\":\"e1\",\"type\":\"get_state\"}\n")?;
            child.wait_with_output()
        })
        .expect("run rpi-rpc");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    let response: Value =
        serde_json::from_str(stdout.lines().next().expect("one line")).expect("json response");
    assert_eq!(response["id"], "e1");
    assert_eq!(response["command"], "get_state");
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["model"]["id"], "faux-1");
}

// ---------------------------------------------------------------------------
// T18: shutdown timing — write errors and in-flight prompts
// ---------------------------------------------------------------------------

/// T18b: a broken stdout breaks the input loop immediately with exit code 1
/// (upstream's write-chain catch exits the moment the write rejects,
/// output-guard.ts:90-92) instead of running on until stdin EOF.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stdout_write_error_exits_1_immediately() {
    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _data: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let tmp = TempDir::new();
    let (runtime, _provider, _cwd) = boot_runtime(
        &tmp,
        FauxProviderOptions {
            models: Some(default_models()),
            ..Default::default()
        },
        Vec::new(),
    )
    .await;
    let (client_io, server_io) = tokio::io::duplex(1 << 16);
    let (_read_half, mut stdin) = tokio::io::split(client_io);
    let server_io = tokio::io::BufReader::new(server_io);
    let handle =
        tokio::spawn(
            async move { run_rpc_mode(runtime, server_io, Box::new(FailingWriter)).await },
        );

    // A command whose response write fails. stdin stays OPEN: the loop must
    // break on the write-error notification, not on EOF.
    stdin
        .write_all(b"{\"id\":\"g1\",\"type\":\"get_state\"}\n")
        .await
        .expect("write command");
    stdin.flush().await.expect("flush command");
    let code = tokio::time::timeout(Duration::from_secs(15), handle)
        .await
        .expect("rpc must exit on a write error even without stdin EOF")
        .expect("rpc task panicked");
    assert_eq!(code, 1);
    drop(stdin);
}

/// T18a: stdin EOF with a prompt still in flight — shutdown drains the
/// prompt continuation, so the terminal prompt response lands on the wire
/// before the mode returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_in_flight_at_eof_still_lands_its_response() {
    let mut rpc = start_rpc(vec![assistant("Hello from faux!")]).await;
    rpc.send(&json!({"id": "p1", "type": "prompt", "message": "hi"}))
        .await;
    // EOF immediately after the command: the prompt continuation is spawned
    // by the command task and may still be running when the input loop
    // breaks; shutdown must wait it out.
    let code = rpc.close_and_wait().await;
    assert_eq!(code, 0);
    let out = String::from_utf8(rpc.buf.bytes()).expect("utf8 output");
    let response = out
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| {
            value.get("type").and_then(Value::as_str) == Some("response")
                && value.get("id").and_then(Value::as_str) == Some("p1")
        });
    assert!(
        response.is_some(),
        "prompt response must land before shutdown returns; output:\n{out}"
    );
}

/// V16-13 任务特有门禁 1: the disposition contract is documented in
/// `docs/json-rpc.md` with the same field names and values the wire tests
/// assert (documentation and implementation share one source of truth).
#[test]
fn json_rpc_doc_pins_prompt_dispositions() {
    let doc = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/json-rpc.md"),
    )
    .expect("docs/json-rpc.md");
    for needle in [
        "data.disposition",
        "\"disposition\":\"started\"",
        "streamingBehavior",
        "`\"handled\"`",
        "`\"queued\"`",
        "`\"started\"`",
        "agent_settled",
        "{\"type\":\"agent_settled\",\"aborted\":false}",
        "`steer` / `follow_up`",
    ] {
        assert!(
            doc.contains(needle),
            "docs/json-rpc.md is missing {needle:?}"
        );
    }
}
