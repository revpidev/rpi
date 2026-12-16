use std::time::{Duration, Instant};

use rpi_agent::messages::AgentMessage;
use rpi_ai::types::{UserContent, UserMessage, UserRole};

use super::*;
use crate::core::agent_session::AgentSession;
use crate::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, CreateRuntimeOptions,
};
use crate::core::agent_session_services::{
    CreateAgentSessionServicesOptions, create_agent_session_services,
};
use crate::core::model_resolver::find_exact_model_reference_match;
use crate::core::session_manager::NewSessionOptions;
use crate::modes::interactive::interactive_mode::InteractiveModeOptions;
use crate::modes::interactive::test_support::{
    TempDir, TestSession, TestTerminal, build_switchable_test_session_with, build_test_session,
    build_test_session_with,
};
use crate::sdk::{CreateAgentSessionOptions, NoTools, create_agent_session};

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage {
        role: UserRole::User,
        content: UserContent::Text(text.to_string()),
        timestamp: 1_700_000_000_000,
    })
}

/// `mode_harness` (interactive-mode tests): the `TestSession` is
/// destructured so the temp dir outlives the harness (bash execution and
/// the trust store need a live cwd / agent dir).
async fn mode_harness() -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    install_global_keybindings();
    let harness = build_test_session().await;
    let TestSession {
        _tmp,
        runtime,
        session,
        cwd: _,
    } = harness;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    (mode, terminal, session, _tmp)
}

/// Like [`mode_harness`] but with a working session factory, so the
/// runtime-dependent commands (`/new`, `/resume`, `/clone`) can switch
/// sessions.
async fn switchable_harness() -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    switchable_harness_inner(None, false, Vec::new()).await
}

/// [`switchable_harness`] whose session factory reports the given
/// diagnostics on every replacement (V110-02 FR-C: diagnostics of the
/// new runtime reach the chat once).
async fn switchable_harness_with_rebind_diagnostics(
    rebind_diagnostics: Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    switchable_harness_inner(None, false, rebind_diagnostics).await
}

/// Like [`switchable_harness`] but the session manager persists into a
/// temp session directory. Import tests need a real destination dir: the
/// in-memory manager's empty session dir would copy imported files next
/// to the process cwd.
async fn switchable_harness_with_session_dir()
-> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    switchable_harness_inner(None, true, Vec::new()).await
}

/// Like [`switchable_harness`] but the session factory always fails with
/// the given message, so runtime-dependent commands hit their error
/// branches.
async fn failing_factory_harness(
    factory_error: &str,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    switchable_harness_inner(Some(factory_error.to_owned()), false, Vec::new()).await
}

async fn switchable_harness_inner(
    factory_error: Option<String>,
    persistent_sessions: bool,
    rebind_diagnostics: Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    install_global_keybindings();
    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("models.json"),
        // `${VAR}` reference: the harness wants the provider unavailable
        // unless a test exports the var (see test_support.rs).
        r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "${RPI_TEST_INTERACTIVE_KEY}",
                "models": [{"id": "m1", "contextWindow": 200000}]
            }}}"#,
    )
    .expect("write models.json");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).expect("cwd dir");

    let services = create_agent_session_services(CreateAgentSessionServicesOptions {
        cwd: cwd.clone(),
        agent_dir: Some(agent_dir.clone()),
        settings_manager: None,
        model_runtime: None,
        extension_flag_values: Vec::new(),
        resource_loader_options: None,
    })
    .await
    .expect("create services");

    let model = services
        .model_runtime
        .get_model("custom", "m1")
        .expect("test model must compose");

    let session_manager = if persistent_sessions {
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        let file = sessions.join("s.jsonl");
        Arc::new(Mutex::new(
            SessionManager::open(&file, Some(&sessions), None).expect("session manager"),
        ))
    } else {
        Arc::new(Mutex::new(
            SessionManager::in_memory(Some(&cwd), NewSessionOptions::default())
                .expect("in-memory session manager"),
        ))
    };

    let created = create_agent_session(CreateAgentSessionOptions {
        cwd: Some(cwd.clone()),
        agent_dir: Some(agent_dir.clone()),
        model: Some(model),
        no_tools: Some(NoTools::All),
        services: Some(services.clone()),
        session_manager: Some(session_manager),
        ..Default::default()
    })
    .await
    .expect("create test session");

    let factory = {
        use crate::RpiError;
        use futures::future::BoxFuture;
        match factory_error {
            Some(message) => Arc::new(move |_options: CreateRuntimeOptions| {
                let message = message.clone();
                Box::pin(async move { Err(RpiError::Session(message.clone())) })
                    as BoxFuture<'static, Result<CreateAgentSessionRuntimeResult, RpiError>>
            })
                as crate::core::agent_session_runtime::CreateAgentSessionRuntimeFactory,
            None => {
                let services = services.clone();
                let cwd = cwd.clone();
                let agent_dir = agent_dir.clone();
                let rebind_diagnostics = rebind_diagnostics.clone();
                Arc::new(move |options: CreateRuntimeOptions| {
                    let services = services.clone();
                    let cwd = cwd.clone();
                    let agent_dir = agent_dir.clone();
                    let rebind_diagnostics = rebind_diagnostics.clone();
                    Box::pin(async move {
                        let created = create_agent_session(CreateAgentSessionOptions {
                            cwd: Some(cwd),
                            agent_dir: Some(agent_dir),
                            model: None,
                            no_tools: Some(NoTools::All),
                            services: Some(services),
                            session_manager: Some(options.session_manager),
                            ..Default::default()
                        })
                        .await?;
                        Ok(CreateAgentSessionRuntimeResult {
                            session: created.session,
                            services: created.services.expect("services round-trip"),
                            diagnostics: rebind_diagnostics.clone(),
                            model_fallback_message: created.model_fallback_message,
                        })
                    })
                        as BoxFuture<'static, Result<CreateAgentSessionRuntimeResult, RpiError>>
                })
            }
        }
    };

    let runtime =
        AgentSessionRuntime::new(created.session.clone(), services, factory, Vec::new(), None);
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    (mode, terminal, created.session, tmp)
}

/// The fixture models.json declares `apiKey` for the custom provider,
/// but runtime auth resolution is env/credential-driven; inject a
/// runtime API key so `get_available` marks `custom/m1` as available.
async fn make_model_available(session: &AgentSession) {
    let _ = session
        .model_runtime()
        .set_runtime_api_key("custom", "sk-test-interactive")
        .await;
}

// ---------------------------------------------------------------------
// Radius selection immediacy (V15-03 FR-C / R2.3.3, 4d38031fb +
// 9767ba275)
// ---------------------------------------------------------------------

/// FR-C: the Radius default model resolves from the static public catalog
/// alone — the post-login default selection needs no gateway request on the
/// selection path (`finish_authentication` performs no refresh; the
/// radius provider's baseline comes from the vendored catalog).
#[tokio::test]
async fn login_completion_selects_radius_default_from_static_catalog() {
    let (mut mode, _terminal, session, _tmp) = mode_harness().await;
    mode.init().await;
    // Configure radius with an in-memory API key (no gateway round-trip;
    // the scoped post-credential refresh is offline by construction).
    session
        .model_runtime()
        .set_runtime_api_key("radius", "radius-test-key")
        .await
        .expect("set runtime api key");
    let ui = Arc::clone(&mode.ui_state);
    super::finish_authentication(
        &ui,
        session.model_runtime(),
        "radius",
        "Logged in to Radius",
        None,
    )
    .await
    .expect("finish authentication");
    mode.ui_state.ui.tick(Instant::now());
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("Logged in to Radius. Selected deepseek-v4.1-flash"),
        "chat: {chat}"
    );
    assert_eq!(
        mode.ui_state.session().model().map(|model| model.id),
        Some("deepseek-v4.1-flash".to_string())
    );
    // The selection is a static-catalog model, not a gateway entry.
    let selected = mode.ui_state.session().model().expect("model");
    assert_eq!(selected.base_url, "https://radius.pi.dev/v1");
}

/// `deferSelection` (interactive-mode.ts:5681-5685 @ 9767ba275): waits
/// for catalog discovery only when the default model is missing from
/// the snapshot — with the static Radius catalog `deepseek-v4.1-flash` is
/// present from the start, so selection stays immediate.
#[test]
fn post_login_selection_defer_predicate_matches_upstream() {
    let radius_model = |id: &str| Model {
        id: id.to_owned(),
        name: id.to_owned(),
        api: rpi_ai::types::ApiKind::from("rpi-messages"),
        provider: "radius".to_owned(),
        base_url: "https://radius.pi.dev/v1".to_owned(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![],
        input_limits: None,
        cost: Default::default(),
        prompt_cache: None,
        context_window: 1000,
        max_tokens: 100,
        headers: None,
        compat: None,
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        rank: None,
        label: None,
    };
    // Unknown placeholder + empty snapshot → defer (the account-catalog
    // case: "Refreshing model catalog…" until discovery completes).
    assert!(post_login_selection_should_defer(None, "radius", &[]));
    // Static catalog already lists `deepseek-v4.1-flash` → immediate.
    assert!(!post_login_selection_should_defer(
        None,
        "radius",
        &[radius_model("deepseek-v4.1-flash")]
    ));
    // A different id does not satisfy the default → defer.
    assert!(post_login_selection_should_defer(
        None,
        "radius",
        &[radius_model("cheap")]
    ));
    // A selected model (no unknown placeholder) never defers.
    assert!(!post_login_selection_should_defer(
        Some(&radius_model("cheap")),
        "radius",
        &[]
    ));
    // llama.cpp always waits for its catalog refresh before the post-login
    // guidance (interactive-mode.ts:6437-6445 @ 23b38e60).
    assert!(post_login_selection_should_defer(None, "llama.cpp", &[]));
    // Providers without a configured default (and not llama.cpp) never defer.
    assert!(!post_login_selection_should_defer(None, "no-default", &[]));
}

fn rendered_chat(ui: &InteractiveUi) -> String {
    lock(&ui.chat_container).render(60).join("\n")
}

fn selector_mounted(ui: &InteractiveUi) -> bool {
    lock(&ui.active_selector).is_some()
}

/// Wait for the mounted built-in dialog carrying `needle`, then feed
/// `keys` one per tick (V17-08 #63 built-in selector dialogs).
async fn answer_mounted_dialog(
    ui: &Arc<InteractiveUi>,
    terminal: &Arc<TestTerminal>,
    needle: &str,
    keys: &[&str],
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mounted = lock(&ui.editor_container).render(120).join("\n");
        if mounted.contains(needle) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dialog {needle:?} never mounted; content: {mounted}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for key in keys {
        terminal.feed(key);
        ui.ui.tick(Instant::now());
    }
}

#[tokio::test]
async fn session_selector_progressive_load_routes_through_drain() {
    // V15-04 FR-A (dfbf793b7): the session selector loads progressively
    // on loader threads and its publishes wake the run loop's
    // `UiCommand` drain, which applies them to the mounted component
    // through the typed slot.
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_session_selector(&mode.ui_state);
    assert!(selector_mounted(&mode.ui_state), "session selector mounted");

    // The typed slot is registered and draining settles the load.
    let selector = lock(&mode.ui_state.session_selector)
        .clone()
        .expect("typed session selector slot");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        mode.ui_state.drain_events();
        if !lock(&selector).loads_pending() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "loads never settled through the drain"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // Hiding the selector clears the slot (stale drains become no-ops).
    mode.ui_state.hide_selector();
    assert!(lock(&mode.ui_state.session_selector).is_none());
    mode.ui_state
        .push(crate::modes::interactive::interactive_mode::UiCommand::SessionListEvent);
    mode.ui_state.drain_events();
}

// ---------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------

#[tokio::test]
async fn show_settings_selector_mounts() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_settings_selector(&mode.ui_state);
    assert!(
        selector_mounted(&mode.ui_state),
        "settings selector mounted"
    );
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(60).join("\n"))
        .unwrap_or_default();
    assert!(rendered.contains("Auto-compact"), "rendered: {rendered}");
}

#[tokio::test]
async fn show_model_selector_mounts() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_model_selector(&mode.ui_state, None);
    assert!(selector_mounted(&mode.ui_state), "model selector mounted");
}

#[tokio::test]
async fn show_models_selector_mounts_with_available_models() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    make_model_available(&session).await;
    InteractiveUi::show_models_selector(&mode.ui_state).await;
    assert!(
        selector_mounted(&mode.ui_state),
        "scoped-models selector mounted; chat: {}",
        rendered_chat(&mode.ui_state)
    );
}

#[tokio::test]
async fn show_session_selector_mounts() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_session_selector(&mode.ui_state);
    assert!(selector_mounted(&mode.ui_state), "session selector mounted");
}

#[tokio::test]
async fn set_session_closes_open_host_selectors() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    InteractiveUi::show_session_selector(&mode.ui_state);
    assert!(selector_mounted(&mode.ui_state), "session selector mounted");
    mode.ui_state.set_session(session);
    assert!(
        !selector_mounted(&mode.ui_state),
        "session rebind must close the outgoing selector stack"
    );
}

#[tokio::test]
async fn trust_selector_saves_decision() {
    let (mut mode, terminal, _session, _tmp) = mode_harness().await;
    // The driver must be running to dispatch input: `on_select` →
    // `hide_selector` mutates the TUI, which is only safe when the
    // dispatch holds the inner Tui lock (UI ops defer through
    // `run_or_queue`; a direct lock-and-dispatch re-locks the focused
    // component in `set_focus` and deadlocks).
    mode.init().await;
    InteractiveUi::show_trust_selector(&mode.ui_state);
    assert!(selector_mounted(&mode.ui_state));

    // Confirm the highlighted option ("Trust") through the driver.
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());

    assert!(
        !selector_mounted(&mode.ui_state),
        "selector hidden after selection"
    );
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("Saved trust decision: trusted"),
        "chat: {chat}"
    );

    // The decision landed in the trust store.
    let cwd = lock(&mode.ui_state.session().session_manager())
        .get_cwd()
        .to_path_buf();
    let agent_dir = lock(&mode.ui_state.session().resource_loader())
        .agent_dir()
        .to_path_buf();
    let store = ProjectTrustStore::new(&agent_dir);
    assert_eq!(store.get(&cwd).unwrap(), Some(true));
}

#[tokio::test]
async fn login_selector_mounts_with_providers() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_login_selector(&mode.ui_state, None, None);
    assert!(
        selector_mounted(&mode.ui_state),
        "login selector mounted; chat: {}",
        rendered_chat(&mode.ui_state)
    );
}

/// `ed8b3bcc1`: the top-level `/login` menu offers Radius last, with its
/// status indicator.
#[tokio::test]
async fn login_auth_type_selector_offers_radius_last() {
    let (mut mode, _terminal, _session, _tmp) = mode_harness().await;
    mode.init().await;
    mode.ui_state.handle_login_command(None).await;
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(70).join("\n"))
        .unwrap_or_default();
    assert!(
        rendered.contains("Sign in with Radius"),
        "radius row missing; rendered: {rendered}"
    );
    let radius_line = rendered
        .lines()
        .position(|line| line.contains("Sign in with Radius"));
    let last_sign_in = rendered
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("Sign in with"))
        .map(|(index, _)| index)
        .last();
    assert_eq!(
        radius_line, last_sign_in,
        "radius row must be the last option; rendered: {rendered}"
    );
    assert!(
        rendered.contains("not configured"),
        "status indicator missing; rendered: {rendered}"
    );
}

/// Restore `RPI_CODING_AGENT_DIR` on drop (test env hygiene).
struct AgentDirEnv(Option<std::ffi::OsString>);
impl Drop for AgentDirEnv {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => rpi_test_env::set_var("RPI_CODING_AGENT_DIR", value),
            None => rpi_test_env::remove_var("RPI_CODING_AGENT_DIR"),
        }
    }
}

/// `ed8b3bcc1`: confirming the Radius MCP offer writes the global
/// `mcp.json` entry (URL + `auth.provider`) and triggers a reload.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn offer_radius_mcp_server_writes_global_config() {
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);
    let (mut mode, terminal, _session, tmp) = mode_harness().await;
    let agent_dir = tmp.path().join("agent");
    let _restore = AgentDirEnv(std::env::var_os("RPI_CODING_AGENT_DIR"));
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
    mode.init().await;

    offer_radius_mcp_server(&mode.ui_state, "radius", "Radius");
    assert!(
        selector_mounted(&mode.ui_state),
        "offer selector mounted; chat: {}",
        rendered_chat(&mode.ui_state)
    );
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    // The offer flow triggers `handleReloadCommand` synchronously in the
    // selector callback, which mounts the reload box (V17-08 #63) before
    // the background reload dismisses it.
    let mounted = lock(&mode.ui_state.editor_container).render(80).join("\n");
    assert!(
        mounted.contains("Reloading keybindings"),
        "reload box mounted by the radius offer flow: {mounted}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let body = std::fs::read_to_string(agent_dir.join("mcp.json")).expect("mcp.json");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("mcp json");
    assert_eq!(
        parsed["mcpServers"]["radius"]["url"],
        serde_json::json!(crate::core::radius::radius_mcp_url())
    );
    assert_eq!(
        parsed["mcpServers"]["radius"]["auth"]["provider"],
        serde_json::json!("radius")
    );
}

/// `ed8b3bcc1`: a global Radius server already using this login asks
/// nothing.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn offer_radius_mcp_server_skips_when_already_configured() {
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);
    let (mut mode, _terminal, _session, tmp) = mode_harness().await;
    let agent_dir = tmp.path().join("agent");
    let _restore = AgentDirEnv(std::env::var_os("RPI_CODING_AGENT_DIR"));
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
    std::fs::write(
        agent_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": {"radius": {
            "url": crate::core::radius::radius_mcp_url(),
            "auth": {"provider": "radius"}
        }}})
        .to_string(),
    )
    .expect("write mcp.json");
    mode.init().await;

    offer_radius_mcp_server(&mode.ui_state, "radius", "Radius");
    assert!(
        !selector_mounted(&mode.ui_state),
        "no offer when already configured"
    );
}

/// `ed8b3bcc1`: a name collision with a different server shifts the new
/// entry to `radius-mcp`.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn offer_radius_mcp_server_avoids_a_name_collision() {
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);
    let (mut mode, terminal, _session, tmp) = mode_harness().await;
    let agent_dir = tmp.path().join("agent");
    let _restore = AgentDirEnv(std::env::var_os("RPI_CODING_AGENT_DIR"));
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
    std::fs::write(
        agent_dir.join("mcp.json"),
        serde_json::json!({"mcpServers": {"radius": {"url": "https://other.example/mcp"}}})
            .to_string(),
    )
    .expect("write mcp.json");
    mode.init().await;

    offer_radius_mcp_server(&mode.ui_state, "radius", "Radius");
    assert!(selector_mounted(&mode.ui_state));
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(Duration::from_millis(100)).await;

    let body = std::fs::read_to_string(agent_dir.join("mcp.json")).expect("mcp.json");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("mcp json");
    assert_eq!(
        parsed["mcpServers"]["radius-mcp"]["url"],
        serde_json::json!(crate::core::radius::radius_mcp_url())
    );
    assert_eq!(
        parsed["mcpServers"]["radius"]["url"],
        serde_json::json!("https://other.example/mcp")
    );
}

/// `/login minimax-cn` must reach the api-key prompt dialog: the built-in
/// provider (seeded since D-052) uses `env_api_key_auth`, whose login
/// prompts for the key.
/// Full user path: bare `/login` → auth-type selector → "Sign in with
/// an API key" → provider list → pick `minimax-cn` → key prompt dialog.
#[tokio::test]
async fn login_bare_flow_to_api_key_prompt_via_input() {
    let (mut mode, terminal, _session, _tmp) = mode_harness().await;
    mode.init().await;
    mode.ui_state.handle_login_command(None).await;
    assert!(
        selector_mounted(&mode.ui_state),
        "auth-type selector mounted"
    );

    // Down + Enter selects "Sign in with an API key".
    terminal.feed("\x1b[B");
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Search narrows the api-key provider list to the two MiniMax rows.
    for ch in "minimax".chars() {
        terminal.feed(&ch.to_string());
    }
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // The fuzzy match puts "MiniMax" (intl) first; move down to the CN
    // row — the provider from the user report.
    terminal.feed("\x1b[B");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(60).join("\n"))
        .unwrap_or_default();
    assert!(
        rendered.contains("MiniMax CN"),
        "api-key provider list after auth-type pick + search; rendered: {rendered}"
    );

    // Enter confirms the highlighted row.
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(60).join("\n"))
        .unwrap_or_default();
    assert!(
        rendered.contains("Enter MiniMax CN API key"),
        "key prompt dialog; rendered: {rendered}"
    );

    // Type the key and confirm; the credential is stored.
    terminal.feed("sk-minimax-test");
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let credentials = mode
        .ui_state
        .session()
        .model_runtime()
        .list_credentials()
        .await
        .expect("list credentials");
    assert!(
        credentials
            .iter()
            .any(|entry| entry.provider_id == "minimax-cn"
                && entry.credential_type == CredentialType::ApiKey),
        "stored credential; got: {:?}",
        credentials
            .iter()
            .map(|entry| (entry.provider_id.as_str(), entry.credential_type))
            .collect::<Vec<_>>()
    );
}

/// The full post-Enter path must complete: store credential → refresh
/// (incl. the remote-catalog overlay) → hide the dialog → status line.
#[tokio::test]
async fn login_enter_completes_flow_and_hides_dialog() {
    let (mut mode, terminal, _session, _tmp) = mode_harness().await;
    mode.init().await;
    mode.ui_state.handle_login_command(Some("minimax-cn")).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    mode.ui_state.ui.tick(std::time::Instant::now());

    terminal.feed("sk-minimax-test");
    terminal.feed("\r");

    // The spawned login task (store + refresh + complete) must finish:
    // the selector is hidden only after `ModelRuntime::login` returns.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        mode.ui_state.ui.tick(std::time::Instant::now());
        if !selector_mounted(&mode.ui_state) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "login flow did not complete: selector still mounted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("Saved API key for MiniMax CN"),
        "completion status; chat: {chat}"
    );
}

/// Regression: a SECOND `/login` for a provider whose credential is
/// already stored must not hang (the real-app report: after the first
/// successful login, `/login minimax-cn` froze the UI).
#[tokio::test]
async fn second_login_with_stored_credential_does_not_hang() {
    let (mut mode, terminal, _session, _tmp) = mode_harness().await;
    mode.init().await;

    // First login stores the credential (full flow incl. refresh).
    mode.ui_state.handle_login_command(Some("minimax-cn")).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    mode.ui_state.ui.tick(std::time::Instant::now());
    terminal.feed("sk-minimax-test");
    terminal.feed("\r");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        mode.ui_state.ui.tick(std::time::Instant::now());
        if !selector_mounted(&mode.ui_state) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "first login stalled");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Second `/login` must reach the prompt again (no hang).
    mode.ui_state.handle_login_command(Some("minimax-cn")).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    mode.ui_state.ui.tick(std::time::Instant::now());
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(60).join("\n"))
        .unwrap_or_default();
    assert!(
        rendered.contains("Enter MiniMax CN API key"),
        "second login prompt; rendered: {rendered}"
    );
}

#[tokio::test]
async fn login_minimax_cn_shows_key_prompt_and_stores_credential() {
    let (mut mode, terminal, _session, _tmp) = mode_harness().await;
    mode.init().await;
    mode.ui_state.handle_login_command(Some("minimax-cn")).await;
    // The login task runs on the spawned async; let it reach the prompt.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    mode.ui_state.ui.tick(std::time::Instant::now());
    let rendered = lock(&mode.ui_state.active_selector)
        .as_ref()
        .map(|entry| entry.lock().unwrap().render(60).join("\n"))
        .unwrap_or_default();
    assert!(
        rendered.contains("Enter MiniMax CN API key"),
        "key prompt visible; rendered: {rendered}"
    );

    // Type the key and confirm; the credential lands in the store.
    terminal.feed("sk-minimax-test");
    terminal.feed("\r");
    mode.ui_state.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let credentials = mode
        .ui_state
        .session()
        .model_runtime()
        .list_credentials()
        .await
        .expect("list credentials");
    assert!(
        credentials
            .iter()
            .any(|entry| entry.provider_id == "minimax-cn"
                && entry.credential_type == CredentialType::ApiKey),
        "stored credential; got: {:?}",
        credentials
            .iter()
            .map(|entry| (entry.provider_id.as_str(), entry.credential_type))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn logout_selector_shows_status_when_no_credentials() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    InteractiveUi::show_logout_selector(&mode.ui_state).await;
    assert!(!selector_mounted(&mode.ui_state));
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("No stored credentials to remove"),
        "chat: {chat}"
    );
}

// ---------------------------------------------------------------------
// Command handlers
// ---------------------------------------------------------------------

#[tokio::test]
async fn handle_model_command_empty_opens_selector() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    mode.ui_state.handle_model_command("  ").await;
    assert!(selector_mounted(&mode.ui_state), "model selector mounted");
}

#[tokio::test]
async fn handle_model_command_exact_match_sets_model() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    make_model_available(&session).await;
    mode.ui_state.handle_model_command("custom/m1").await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Model: m1"), "chat: {chat}");
    assert_eq!(
        mode.ui_state.session().model().map(|model| model.id),
        Some("m1".to_string())
    );
}

#[tokio::test]
async fn mount_reload_box_renders_the_reloading_notice() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    // Assert the synchronous mount directly; the background reload would
    // otherwise race the render (see the V18-02 review).
    let reload_box = mode
        .ui_state
        .mount_reload_box()
        .expect("reload box mounted");
    let mounted = lock(&mode.ui_state.editor_container).render(80).join("\n");
    assert!(
        mounted.contains("Reloading keybindings, extensions, skills, prompts,"),
        "reload box: {mounted}"
    );
    mode.ui_state.hide_selector();
    drop(reload_box);
}

/// #62: the `/reload` consumer surfaces the built-in command conflict
/// diagnostics from the live extension runner
/// (interactive-mode.ts:710-723).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reload_warns_about_builtin_command_conflicts() {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

    let factory: ExtensionFactory = Arc::new(|api: ExtensionApi| {
        api.register_command(
            "model",
            Some("shadow".to_owned()),
            Arc::new(|_args, _ctx| Box::pin(async { Ok(()) })),
        )
        .expect("register command");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/w3-cwd"));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");

    let TestSession {
        _tmp,
        runtime,
        session,
        cwd: _,
    } = build_test_session_with(None, Some(host)).await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    // The diagnostic producer sees the registered command.
    let commands = session.extension_runner().registered_commands();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].name, "model");

    mode.ui_state.handle_reload_command();
    let chat = rendered_chat(&mode.ui_state);
    // The message wraps at the render width; normalize whitespace so the
    // full warning text is matched.
    let normalized = chat.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
            normalized.contains(
                "Extension command '/model' conflicts with built-in interactive command. Skipping in autocomplete."
            ),
            "conflict warning: {chat}"
        );
    // Let the spawned reload body settle before the temp dir drops.
    tokio::time::sleep(Duration::from_millis(300)).await;
}

// ---------------------------------------------------------------------
// /import confirmation + missing-cwd recovery (V17-08 #63)
// ---------------------------------------------------------------------

/// Build an outside JSONL whose header cwd is `cwd` (an argument, so
/// callers can point at a missing directory).
fn write_import_file(path: &std::path::Path, cwd: &std::path::Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("import parent dir");
    }
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": "imported",
        "timestamp": "2026-01-01T00:00:00.000Z",
        "cwd": cwd.to_string_lossy(),
    });
    std::fs::write(path, format!("{header}\n")).expect("write import file");
}

/// #63 /import: the confirmation prompt gates the import; declining
/// keeps the current session untouched.
#[tokio::test]
async fn import_command_decline_keeps_current_session() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("cwd"));
    let session_id_before = mode.ui_state.session().session_id();

    // Decline: down to "No", Enter.
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\x1b[B", "\r"]).await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.handle_import_command(&command), feeder);

    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Import cancelled"), "chat: {chat}");
    assert_eq!(
        mode.ui_state.session().session_id(),
        session_id_before,
        "declining must not replace the session"
    );
}

/// #63 /import: `MissingSessionCwdError` routes to the cwd prompt and the
/// confirmed fallback cwd retries the import successfully (instead of the
/// fatal path).
#[tokio::test]
async fn import_command_missing_cwd_prompts_and_retries() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    let missing_cwd = tmp.path().join("gone-cwd");
    write_import_file(&source, &missing_cwd);
    let expected_cwd = tmp.path().join("cwd");

    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        // Confirm the import, then confirm the cwd prompt (fallback cwd).
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\r"]).await;
        answer_mounted_dialog(&ui, &terminal, "Session cwd does not exist", &["\r"]).await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.handle_import_command(&command), feeder);

    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Session imported from:"), "chat: {chat}");
    let imported_cwd = lock(&mode.ui_state.session().session_manager())
        .get_cwd()
        .to_path_buf();
    assert_eq!(
        imported_cwd, expected_cwd,
        "imported under the fallback cwd"
    );
    // The failed first copy must not survive the Continue retry: exactly
    // one imported file, not `imported.jsonl` + `imported-1.jsonl`.
    let imported_files: Vec<_> = std::fs::read_dir(tmp.path().join("sessions"))
        .expect("session dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("imported"))
        .collect();
    assert_eq!(
        imported_files.len(),
        1,
        "failed import left a stray copy: {:?}",
        imported_files
            .iter()
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn resume_command_missing_cwd_continue_uses_fallback_without_rewriting() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let path = tmp.path().join("sessions").join("resume.jsonl");
    write_import_file(&path, &tmp.path().join("gone-cwd"));
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Session cwd does not exist", &["\r"]).await;
    };
    let command = path.display().to_string();
    let (_, ()) = tokio::join!(mode.handle_resume_command(&command), feeder);

    let manager = mode.ui_state.session().session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(manager.get_cwd(), tmp.path().join("cwd"));
    assert_eq!(manager.get_session_file(), Some(path.as_path()));
    drop(manager);
    let header = std::fs::read_to_string(&path).expect("session kept");
    assert!(
        header
            .lines()
            .next()
            .is_some_and(|line| line.contains("gone-cwd")),
        "Continue must not rewrite the stored cwd: {header}"
    );
}

#[tokio::test]
async fn resume_command_missing_cwd_fork_creates_a_new_session_and_keeps_the_original() {
    let (mut mode, terminal, session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let path = tmp.path().join("sessions").join("resume.jsonl");
    write_import_file(&path, &tmp.path().join("gone-cwd"));
    let original = std::fs::read(&path).expect("session bytes");
    let old_session_id = session.session_id();
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(
            &ui,
            &terminal,
            "Session cwd does not exist",
            &["\x1b[B", "\r"],
        )
        .await;
    };
    let command = path.display().to_string();
    let (_, ()) = tokio::join!(mode.handle_resume_command(&command), feeder);

    let manager = mode.ui_state.session().session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(manager.get_cwd(), tmp.path().join("cwd"));
    assert_ne!(manager.get_session_id(), old_session_id);
    let forked = manager
        .get_session_file()
        .expect("forked file")
        .to_path_buf();
    drop(manager);
    assert_ne!(forked, path);
    assert!(forked.exists(), "forked session file exists");
    assert_eq!(
        std::fs::read(&path).expect("original kept"),
        original,
        "fork keeps the original session file"
    );
}

#[tokio::test]
async fn import_command_missing_cwd_fork_preserves_original_and_uses_fallback() {
    let (mut mode, terminal, session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("gone-cwd"));
    let original = std::fs::read(&source).expect("source bytes");
    let old_session_id = session.session_id();
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\r"]).await;
        answer_mounted_dialog(
            &ui,
            &terminal,
            "Session cwd does not exist",
            &["\x1b[B", "\r"],
        )
        .await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.handle_import_command(&command), feeder);

    let manager = mode.ui_state.session().session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(manager.get_cwd(), tmp.path().join("cwd"));
    assert_ne!(manager.get_session_id(), old_session_id);
    assert_eq!(std::fs::read(&source).expect("original kept"), original);
    assert!(source.exists());
}

#[tokio::test]
async fn missing_cwd_fork_veto_removes_the_new_copy() {
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/tmp"));
    let canceller = rpi_ext_host::loader::InlineExtension::Anonymous(Arc::new(|api| {
        api.on(
            rpi_ext_host::types::EVENT_SESSION_BEFORE_SWITCH,
            Arc::new(|_, _| Box::pin(async { Ok(serde_json::json!({"cancel": true})) })),
        )
        .expect("register veto");
        Box::pin(async { Ok(()) })
    }));
    assert!(host.load_inline(&[canceller]).await.is_empty());
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let session_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let manager = crate::core::session_manager::SessionManager::create(
        &cwd,
        Some(&session_dir),
        NewSessionOptions::default(),
    )
    .expect("session");
    let harness = build_switchable_test_session_with(Some(manager), Some(host)).await;
    let mut mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::new()),
    );
    let source = tmp.path().join("outside.jsonl");
    write_import_file(&source, &tmp.path().join("gone"));

    let cancelled = mode
        .switch_to_forked_session(&source.to_string_lossy(), &cwd.to_string_lossy(), None)
        .await
        .expect("veto result");
    assert!(cancelled);
    assert_eq!(
        std::fs::read_dir(&session_dir)
            .expect("session dir")
            .count(),
        0
    );
    assert!(source.exists());
}

/// A provider whose catalog refresh never completes — the `/model`
/// command probe's 15 s bound must cut it (V17-08 #63).
struct NeverFinishingCatalogProvider {
    id: String,
    auth: rpi_ai::auth::ProviderAuth,
    model: Model,
}

impl rpi_ai::models::Provider for NeverFinishingCatalogProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.id
    }

    fn base_url(&self) -> Option<&str> {
        None
    }

    fn headers(&self) -> Option<&rpi_ai::types::ProviderHeaders> {
        None
    }

    fn auth(&self) -> &rpi_ai::auth::ProviderAuth {
        &self.auth
    }

    fn get_models(&self) -> Vec<Model> {
        vec![self.model.clone()]
    }

    fn stream(
        &self,
        _model: &Model,
        _context: &rpi_ai::types::TranscriptContext,
        _options: Option<rpi_ai::types::StreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        rpi_ai::utils::event_stream::AssistantMessageEventStream::new()
    }

    fn stream_simple(
        &self,
        _model: &Model,
        _context: &rpi_ai::types::TranscriptContext,
        _options: Option<rpi_ai::types::SimpleStreamOptions>,
    ) -> Result<rpi_ai::utils::event_stream::AssistantMessageEventStream, String> {
        Err("NeverFinishingCatalogProvider does not stream".to_owned())
    }

    fn refresh_models(
        &self,
        _context: rpi_ai::models::RefreshModelsContext,
    ) -> Option<futures::future::BoxFuture<'_, Result<(), rpi_ai::auth::ModelsError>>> {
        Some(Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(())
        }))
    }
}

/// #63 /model: the command probe (second `refreshModelCatalogs`
/// consumption point) passes a 15 s waiter bound — a hanging catalog
/// refresh times out with the upstream warning and the selector still
/// opens over the cached models.
#[tokio::test(start_paused = true)]
async fn model_command_probe_times_out_and_warns() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let model = session.model().expect("session model");
    session
        .model_runtime()
        .register_native_provider(Arc::new(NeverFinishingCatalogProvider {
            id: "never-catalog".to_owned(),
            auth: rpi_ai::auth::ProviderAuth {
                api_key: None,
                oauth: None,
            },
            model,
        }))
        .await
        .expect("register provider");

    mode.ui_state.handle_model_command("does/not-exist").await;

    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("Model refresh timed out; searching cached models."),
        "chat: {chat}"
    );
    assert!(
        selector_mounted(&mode.ui_state),
        "the selector still opens with cached models"
    );
}

/// #63 /import: declining the missing-cwd prompt cancels the import and
/// keeps the current session.
#[tokio::test]
async fn resume_command_missing_cwd_cancel_keeps_session_and_original_file() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let path = tmp.path().join("sessions").join("resume.jsonl");
    write_import_file(&path, &tmp.path().join("gone-cwd"));
    let original = std::fs::read(&path).expect("session bytes");
    let session_id_before = mode.ui_state.session().session_id();
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(
            &ui,
            &terminal,
            "Session cwd does not exist",
            &["\x1b[B", "\x1b[B", "\r"],
        )
        .await;
    };
    let command = path.display().to_string();
    let (_, ()) = tokio::join!(mode.handle_resume_command(&command), feeder);

    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Resume cancelled"), "chat: {chat}");
    assert_eq!(mode.ui_state.session().session_id(), session_id_before);
    assert_eq!(std::fs::read(&path).expect("original kept"), original);
}

/// `ctx.switchSession()` uses the same missing-cwd prompt as `/resume`;
/// the extension command entry must offer Continue/Fork/Cancel too.
#[tokio::test]
async fn extension_switch_session_missing_cwd_continue_uses_fallback() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let path = tmp.path().join("sessions").join("extension-resume.jsonl");
    write_import_file(&path, &tmp.path().join("gone-cwd"));
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Session cwd does not exist", &["\r"]).await;
    };
    let command = super::super::ExtensionSessionCommand::SwitchSession {
        session_path: path.display().to_string(),
        with_session: None,
    };
    let (_, ()) = tokio::join!(mode.handle_extension_session_command(command), feeder);

    let manager = mode.ui_state.session().session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(manager.get_cwd(), tmp.path().join("cwd"));
    assert_eq!(manager.get_session_file(), Some(path.as_path()));
}

#[tokio::test]
async fn import_command_missing_cwd_cancel_keeps_session() {
    let (mut mode, terminal, _session, tmp) = switchable_harness_with_session_dir().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("gone-cwd"));
    let session_id_before = mode.ui_state.session().session_id();

    // Confirm the import, then choose Cancel (down twice + Enter).
    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\r"]).await;
        answer_mounted_dialog(
            &ui,
            &terminal,
            "Session cwd does not exist",
            &["\x1b[B", "\x1b[B", "\r"],
        )
        .await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.handle_import_command(&command), feeder);

    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Import cancelled"), "chat: {chat}");
    assert_eq!(
        mode.ui_state.session().session_id(),
        session_id_before,
        "cancelling the cwd prompt must not replace the session"
    );
}

#[tokio::test]
async fn handle_clone_command_forks_leaf() {
    let (mut mode, _terminal, session, _tmp) = switchable_harness().await;
    // Give the session a leaf to fork from.
    lock(&session.session_manager())
        .append_message(user_message("fork me"))
        .expect("append message");
    let old_session_id = mode.session.session_id();
    mode.handle_clone_command().await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Cloned to new session"), "chat: {chat}");
    assert_ne!(mode.session.session_id(), old_session_id);
}

/// B1 (interactive-mode.ts:4947-4949): clone failure is a recoverable
/// `showError`, not a fatal exit. If the handler took the fatal path it
/// would `process::exit` and kill this test binary, so completing the
/// assertions below proves the recoverable path was taken.
#[tokio::test]
async fn handle_clone_command_failure_shows_error_not_fatal() {
    let (mut mode, _terminal, session, _tmp) =
        failing_factory_harness("clone factory exploded").await;
    // Give the session a leaf to fork from.
    lock(&session.session_manager())
        .append_message(user_message("fork me"))
        .expect("append message");
    mode.handle_clone_command().await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("Error: clone factory exploded"),
        "clone failure surfaces a recoverable error, chat: {chat}"
    );
    assert!(
        !chat.contains("Cloned to new session"),
        "clone did not succeed, chat: {chat}"
    );
}

/// V110-02 FR-C (interactive-mode.ts:745 @ fb0fe823, #11264): problems
/// of the new session's runtime reach the chat after `/new`, and an
/// already reported diagnostic is not repeated on the next replacement.
#[tokio::test]
async fn session_replacement_shows_new_runtime_diagnostics_once() {
    use crate::core::agent_session_services::AgentSessionRuntimeDiagnostic;
    let (mut mode, _terminal, _session, _tmp) = switchable_harness_with_rebind_diagnostics(vec![
        AgentSessionRuntimeDiagnostic {
            level: crate::cli::diagnostics::DiagnosticLevel::Warning,
            message: "models.json error: Invalid models.json".to_owned(),
        },
        AgentSessionRuntimeDiagnostic {
            level: crate::cli::diagnostics::DiagnosticLevel::Error,
            message: "Failed to load extension \"/p/ext.ts\": boom".to_owned(),
        },
    ])
    .await;
    assert!(
        !rendered_chat(&mode.ui_state).contains("Invalid models.json"),
        "startup shows nothing the factory did not report"
    );

    mode.handle_new_command().await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(
        chat.contains("models.json error: Invalid models.json"),
        "{chat}"
    );
    assert!(chat.contains("Failed to load extension"), "{chat}");

    // Second replacement: the chat is rebuilt from the new session and
    // the same diagnostics are not repeated (the runtime marked them
    // reported).
    mode.handle_new_command().await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("✓ New session started"), "{chat}");
    assert!(!chat.contains("models.json error"), "{chat}");
    assert!(!chat.contains("Failed to load extension"), "{chat}");
}

#[tokio::test]
async fn handle_new_command_starts_fresh_session() {
    let (mut mode, _terminal, _session, _tmp) = switchable_harness().await;
    let old_session_id = mode.session.session_id();
    mode.handle_new_command().await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("✓ New session started"), "chat: {chat}");
    assert_ne!(mode.session.session_id(), old_session_id);
}

#[tokio::test]
async fn handle_resume_command_without_args_shows_selector() {
    let (mut mode, _terminal, _session, _tmp) = switchable_harness().await;
    mode.handle_resume_command("").await;
    assert!(selector_mounted(&mode.ui_state), "session selector mounted");
}

#[tokio::test]
async fn handle_resume_command_with_path_switches_session() {
    let (mut mode, _terminal, _session, _tmp) = switchable_harness().await;
    // A persisted session file to resume.
    let cwd = lock(&_session.session_manager()).get_cwd().to_path_buf();
    let mut manager = SessionManager::create(&cwd, None, NewSessionOptions::default())
        .expect("create persisted session");
    manager
        .append_message(user_message("resume target"))
        .expect("persist message");
    let session_file = manager
        .get_session_file()
        .expect("session file")
        .to_string_lossy()
        .into_owned();
    drop(manager);

    let old_session_id = mode.session.session_id();
    mode.handle_resume_command(&session_file).await;
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Resumed session"), "chat: {chat}");
    assert_ne!(mode.session.session_id(), old_session_id);
}

#[tokio::test]
async fn handle_resume_command_rebinds_ui_and_resubscribes() {
    let (mut mode, terminal, session, tmp) = switchable_harness().await;
    // A persisted session file to resume. Written directly:
    // `SessionManager` defers file creation to the first assistant
    // message (session-manager.ts:1172-1194), so a user-message-only
    // session never lands on disk. Written under the harness temp dir —
    // the manager's default session dir resolves CWD-relative here and
    // would litter the crate dir.
    let cwd = lock(&session.session_manager()).get_cwd().to_path_buf();
    let session_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&session_dir).expect("session dir");
    let session_path = session_dir.join("resume-target.jsonl");
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": "resumet1",
        "timestamp": "2026-01-01T00:00:00.000Z",
        "cwd": cwd.to_string_lossy(),
    });
    let message = serde_json::json!({
        "type": "message",
        "id": "m-resumet1",
        "parentId": null,
        "timestamp": "2026-01-01T00:00:01.000Z",
        "message": {
            "role": "user",
            "content": [{"type": "text", "text": "resume target"}],
            "timestamp": 1_700_000_000_000i64,
        },
    });
    std::fs::write(&session_path, format!("{header}\n{message}\n")).expect("write session");
    let session_file = session_path.to_string_lossy().into_owned();

    mode.handle_resume_command(&session_file).await;

    // The ui_state session clone is swapped (the pre-fix bug left it
    // bound to the old session).
    assert_eq!(
        mode.ui_state.session().session_id(),
        mode.session.session_id()
    );
    // The chat is rebuilt from the resumed session's entries.
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("resume target"), "chat: {chat}");

    // Events from the NEW session reach the UI (re-subscribed):
    // SessionInfoChanged → terminal title (interactive-mode.ts:2894-2898).
    mode.session.set_session_name("resumed-name");
    mode.ui_state.drain_events();
    assert!(
        terminal.title().contains("resumed-name"),
        "title: {}",
        terminal.title()
    );

    // Events from the OLD session no longer reach the UI.
    session.set_session_name("old-name");
    mode.ui_state.drain_events();
    assert!(
        !terminal.title().contains("old-name"),
        "title: {}",
        terminal.title()
    );
}

#[tokio::test]
async fn handle_fork_command_forks_and_restores_editor_text() {
    let (mut mode, _terminal, session, _tmp) = switchable_harness().await;
    lock(&session.session_manager())
        .append_message(user_message("fork me"))
        .expect("append message");
    let entry_id = session
        .get_user_messages_for_forking()
        .last()
        .map(|(id, _)| id.clone())
        .expect("a forkable user message");

    let old_session_id = mode.session.session_id();
    mode.handle_fork_command(&entry_id).await;

    // Forked to a new session (interactive-mode.ts:4589-4602) and the
    // selected user message text is back in the editor.
    assert_ne!(mode.session.session_id(), old_session_id);
    assert_eq!(lock(&mode.ui_state.editor).get_text(), "fork me");
    let chat = rendered_chat(&mode.ui_state);
    assert!(chat.contains("Forked to new session"), "chat: {chat}");
    // The ui_state session clone follows the fork.
    assert_eq!(
        mode.ui_state.session().session_id(),
        mode.session.session_id()
    );
}

// ---------------------------------------------------------------------
// Bash mode
// ---------------------------------------------------------------------

#[tokio::test]
async fn bash_command_streams_and_completes() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_bash_command("echo hello-from-bash-test", false);
    assert!(lock(&ui.bash_component).is_some(), "bash component mounted");

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if lock(&ui.bash_component).is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "bash command never completed; chat: {}",
            rendered_chat(ui)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let chat = rendered_chat(ui);
    assert!(chat.contains("hello-from-bash-test"), "chat: {chat}");
    assert!(!ui.session().is_bash_running());
}

#[tokio::test]
async fn flush_pending_bash_components_moves_to_chat() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    let component = Arc::new(Mutex::new(BashExecutionComponent::new(
        "echo pending",
        ui.render_handle.clone(),
        Arc::clone(&lock(&ui.theme)),
        false,
        1,
    )));
    let entry = Box::new(SharedChild(Arc::clone(&component)));
    let address = child_address(&*entry);
    lock(&ui.pending_messages_container).children.push(entry);
    lock(&ui.pending_bash_components).push((address, component));

    assert_eq!(lock(&ui.pending_messages_container).children.len(), 1);
    assert!(lock(&ui.chat_container).children.is_empty());

    ui.flush_pending_bash_components();

    assert!(lock(&ui.pending_messages_container).children.is_empty());
    assert_eq!(lock(&ui.chat_container).children.len(), 1);
    assert!(lock(&ui.pending_bash_components).is_empty());
}

#[test]
fn find_exact_model_match_semantics() {
    let models = vec![
        Model {
            id: "claude-3-5-sonnet".into(),
            name: "Claude 3.5 Sonnet".into(),
            api: rpi_ai::types::ApiKind("anthropic-messages".into()),
            provider: "anthropic".into(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: Vec::new(),
            input_limits: None,
            cost: rpi_ai::types::ModelCost::default(),
            prompt_cache: None,
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        },
        Model {
            id: "m1".into(),
            name: "M1".into(),
            api: rpi_ai::types::ApiKind("openai-completions".into()),
            provider: "custom".into(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: Vec::new(),
            input_limits: None,
            cost: rpi_ai::types::ModelCost::default(),
            prompt_cache: None,
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        },
        Model {
            id: "m1".into(),
            name: "M1 alt".into(),
            api: rpi_ai::types::ApiKind("openai-completions".into()),
            provider: "other".into(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: Vec::new(),
            input_limits: None,
            cost: rpi_ai::types::ModelCost::default(),
            prompt_cache: None,
            context_window: 200_000,
            max_tokens: 64_000,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        },
    ];
    // Canonical provider/id.
    assert_eq!(
        find_exact_model_reference_match("anthropic/claude-3-5-sonnet", &models)
            .map(|model| model.provider),
        Some("anthropic".to_string())
    );
    // Provider/id with different case (canonical match is case-insensitive).
    assert_eq!(
        find_exact_model_reference_match("Custom/M1", &models).map(|model| model.provider),
        Some("custom".to_string())
    );
    // Bare id that is ambiguous across providers.
    assert_eq!(find_exact_model_reference_match("m1", &models), None);
    // Empty / unknown.
    assert_eq!(find_exact_model_reference_match("  ", &models), None);
    assert_eq!(find_exact_model_reference_match("nope", &models), None);
}

// ---------------------------------------------------------------------
// Clipboard paste (`handle_paste_image`, interactive-mode.ts:2629-2652)
// ---------------------------------------------------------------------

/// Serializes `$PATH` mutation (process-global env) across the paste
/// tests.
static PATH_ENV_LOCK: Mutex<()> = Mutex::new(());

struct PathEnvRestore {
    previous: Option<String>,
}

impl Drop for PathEnvRestore {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => rpi_test_env::set_var("PATH", value),
            None => rpi_test_env::remove_var("PATH"),
        }
    }
}

/// Prepend a fake-tool dir to `$PATH` (never replace it — concurrent
/// tests spawn `git` etc. by name).
fn prepend_path(dir: &std::path::Path) -> PathEnvRestore {
    let previous = std::env::var("PATH").ok();
    let mut path = dir.display().to_string();
    if let Some(previous) = &previous {
        path.push(':');
        path.push_str(previous);
    }
    rpi_test_env::set_var("PATH", &path);
    PathEnvRestore { previous }
}

/// Environment keys the paste chain reads. Tests clear all of them so
/// the ambient session (Wayland / X11 / WSL / Termux) cannot pick a
/// branch, then set only the branch they exercise.
const PASTE_ENV_KEYS: [&str; 6] = [
    "WAYLAND_DISPLAY",
    "XDG_SESSION_TYPE",
    "DISPLAY",
    "WSL_DISTRO_NAME",
    "WSLENV",
    "TERMUX_VERSION",
];

struct PasteEnvRestore {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl Drop for PasteEnvRestore {
    fn drop(&mut self) {
        for (key, value) in &self.previous {
            match value {
                Some(value) => rpi_test_env::set_var(key, value),
                None => rpi_test_env::remove_var(key),
            }
        }
    }
}

/// Clears every environment key the paste chain reads (restores on
/// drop); callers set the branch they exercise explicitly.
fn clear_paste_env() -> PasteEnvRestore {
    let previous = PASTE_ENV_KEYS
        .iter()
        .map(|key| (*key, std::env::var_os(key)))
        .collect();
    for key in PASTE_ENV_KEYS {
        rpi_test_env::remove_var(key);
    }
    PasteEnvRestore { previous }
}

/// Write fake `xclip`/`wl-paste` executables: `-t TARGETS` advertises
/// `image/png` only when `image` is true (otherwise `text/plain`), the
/// `-t image/png` probe emits PNG bytes when `image` is true, and plain
/// text reads always print `pasted-text`. Every call is appended to
/// `arguments_log` when given, so tests can assert which targets were
/// probed.
fn fake_clipboard_tools_with_log(
    dir: &TempDir,
    image: bool,
    arguments_log: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let image_payload = if image {
        "printf '\\211PNG\\r\\n\\032\\n';\n"
    } else {
        ""
    };
    let targets_payload = if image {
        "printf 'image/png\\n';\n"
    } else {
        "printf 'text/plain\\n';\n"
    };
    let log_line = match arguments_log {
        Some(log) => format!("printf '%s\\n' \"$*\" >> '{}';\n", log.display()),
        None => String::new(),
    };
    for name in ["xclip", "wl-paste"] {
        let script = bin.join(name);
        std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\n{log_line}for arg in \"$@\"; do\n  if [ \"$arg\" = TARGETS ]; then\n    {targets_payload}    exit 0\n  fi\n  if [ \"$arg\" = --list-types ]; then\n    {targets_payload}    exit 0\n  fi\n  if [ \"$arg\" = image/png ]; then\n    {image_payload}exit 0\n  fi\ndone\nprintf pasted-text\n"
                ),
            )
            .expect("write fake clipboard tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake clipboard tool");
        }
    }
    bin
}

fn fake_clipboard_tools(dir: &TempDir, image: bool) -> std::path::PathBuf {
    fake_clipboard_tools_with_log(dir, image, None)
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn background_paste_reads_off_thread_and_applies_on_drain() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = fake_clipboard_tools(&tmp, false);
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.start_clipboard_paste();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        ui.drain_events();
        if !lock(&ui.editor).get_text().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(lock(&ui.editor).get_text(), "pasted-text");
    assert!(
        !ui.clipboard_paste_in_flight.load(Ordering::SeqCst),
        "the in-flight flag must be released after the read"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_with_clipboard_image_inserts_temp_path() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = fake_clipboard_tools(&tmp, true);
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();

    // The PNG bytes are written to `rpi-clipboard-{uuid}.png` under the
    // temp dir and the path is inserted at the cursor
    // (interactive-mode.ts:2633-2640).
    let inserted = lock(&ui.editor).get_text();
    let temp_prefix = std::env::temp_dir().display().to_string();
    assert!(
        inserted.starts_with(&temp_prefix),
        "inserted absolute temp path: {inserted}"
    );
    assert!(
        inserted.contains("rpi-clipboard-") && inserted.ends_with(".png"),
        "uuid file name: {inserted}"
    );
    let bytes = std::fs::read(&inserted).expect("clipboard image file must exist");
    assert_eq!(bytes, b"\x89PNG\r\n\x1a\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&inserted)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "clipboard images must not be world-readable");
    }
    let _ = std::fs::remove_file(&inserted);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_without_image_inserts_clipboard_text() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = fake_clipboard_tools(&tmp, false);
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();

    assert_eq!(
        lock(&ui.editor).get_text(),
        "pasted-text",
        "text fallback inserts the clipboard text"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_does_not_probe_unadvertised_image_targets() {
    // Regression for #9786 (`8676a0dcd`).
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let log = tmp.path().join("clipboard-args.log");
    let bin = fake_clipboard_tools_with_log(&tmp, false, Some(&log));
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();

    // The text fallback still runs, but the image probe was skipped.
    assert_eq!(lock(&ui.editor).get_text(), "pasted-text");
    let log = std::fs::read_to_string(&log).expect("argument log");
    assert!(log.contains("TARGETS"), "targets are listed first: {log}");
    assert!(
        !log.contains("image/png"),
        "unadvertised image targets must not be probed: {log}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_does_not_probe_image_targets_when_listing_fails() {
    // Regression for #9786 (`8676a0dcd`).
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let log = tmp.path().join("clipboard-args.log");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("xclip");
    std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}';\nfor arg in \"$@\"; do\n  if [ \"$arg\" = TARGETS ]; then exit 1; fi\n  if [ \"$arg\" = image/png ]; then printf 'PNG'; exit 0; fi\ndone\nprintf pasted-text\n",
                log.display()
            ),
        )
        .expect("write fake xclip");
    let wl_paste = bin.join("wl-paste");
    std::fs::write(&wl_paste, "#!/bin/sh\nprintf pasted-text\n").expect("write fake wl-paste");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&script, &wl_paste] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake clipboard tool");
        }
    }
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();

    assert_eq!(lock(&ui.editor).get_text(), "pasted-text");
    let log = std::fs::read_to_string(&log).expect("argument log");
    assert!(log.contains("TARGETS"), "targets are listed first: {log}");
    assert!(
        !log.contains("image/png"),
        "a failed listing must skip the image probe: {log}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_without_clipboard_tools_shows_status() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    // The host really has a working clipboard tool (dev machine): the
    // status path is environment-dependent, so skip instead of flaking.
    // CI has none, which is what this test asserts.
    if read_clipboard_image().is_some() || read_clipboard_text().is_some() {
        eprintln!(
            "skipping paste_without_clipboard_tools_shows_status: host clipboard tool present"
        );
        return;
    }

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();

    assert_eq!(lock(&ui.editor).get_text(), "", "nothing to insert");
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("no clipboard tool found"),
        "status must explain the missing tool: {rendered}"
    );
}

// ---------------------------------------------------------------------
// V17-10 #66: the clipboard paste chain (files → images → text).
// ---------------------------------------------------------------------

/// Write a fake clipboard tool answering a MIME listing (`TARGETS` /
/// `--list-types`) with `listing` (shell `\n` escapes are interpreted)
/// and every other invocation with the bytes of `payload` (or
/// `pasted-text`); every call is appended to `log` when given.
fn fake_reader_tool(
    dir: &TempDir,
    name: &str,
    listing: &str,
    payload: Option<&[u8]>,
    log: Option<&std::path::Path>,
) -> std::path::PathBuf {
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join(name);
    let payload_command = match payload {
        Some(bytes) => {
            let payload_path = bin.join(format!("{name}-payload.bin"));
            std::fs::write(&payload_path, bytes).expect("write fake payload");
            format!("cat '{}'", payload_path.display())
        }
        None => "printf pasted-text".to_string(),
    };
    let log_line = match log {
        Some(log) => format!("printf '%s\\n' \"$*\" >> '{}';\n", log.display()),
        None => String::new(),
    };
    std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n{log_line}for arg in \"$@\"; do\n  if [ \"$arg\" = TARGETS ] || [ \"$arg\" = --list-types ]; then\n    printf '{listing}\\n'; exit 0\n  fi\ndone\n{payload_command}\n"
            ),
        )
        .expect("write fake tool");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tool");
    }
    script
}

#[test]
fn cursor_spacing_matches_upstream_rules() {
    // interactive-mode.ts:3160-3165.
    assert_eq!(apply_cursor_spacing("/p", "abc", 3), " /p");
    assert_eq!(apply_cursor_spacing("/p", "abc", 0), "/p ");
    assert_eq!(apply_cursor_spacing("/p", "abcd", 2), " /p ");
    assert_eq!(apply_cursor_spacing("/p", "ab ", 3), "/p");
    assert_eq!(apply_cursor_spacing("/p", " ab", 1), "/p ");
    assert_eq!(apply_cursor_spacing("/p", "", 0), "/p");
}

#[test]
fn image_mime_helpers_match_upstream() {
    // clipboard-image.ts:26-65.
    assert_eq!(base_mime_type("Image/PNG; charset=x"), "image/png");
    assert_eq!(extension_for_image_mime_type("image/png"), Some("png"));
    assert_eq!(extension_for_image_mime_type("image/jpeg"), Some("jpg"));
    assert_eq!(extension_for_image_mime_type("image/webp"), Some("webp"));
    assert_eq!(extension_for_image_mime_type("image/gif"), Some("gif"));
    assert_eq!(extension_for_image_mime_type("image/bmp"), None);
    assert_eq!(
        select_preferred_image_mime_type("text/plain\nimage/gif\nimage/png\n").as_deref(),
        Some("image/png"),
        "fixed preference order: png before gif"
    );
    assert_eq!(
        select_preferred_image_mime_type("image/bmp\n").as_deref(),
        Some("image/bmp"),
        "any image/* is selected when no supported type is on offer"
    );
    assert_eq!(select_preferred_image_mime_type("text/plain\n"), None);
}

#[test]
fn file_uri_list_parsing_matches_rfc_2483() {
    assert_eq!(
            parse_file_uri_list(
                b"# comment\nfile:///tmp/a%20b.txt\nfile://localhost/tmp/d.txt\nfile://otherhost/tmp/c.txt\nhttps://x/y\n\n",
                "text/uri-list"
            ),
            Some(vec![
                "/tmp/a b.txt".to_string(),
                "/tmp/d.txt".to_string()
            ]),
            "comments, non-file URLs and non-local hosts are skipped"
        );
    assert_eq!(parse_file_uri_list(b"", "text/uri-list"), None);
    // GNOME's flavour carries a copy/cut header line.
    assert_eq!(
        parse_file_uri_list(b"copy\nfile:///tmp/x\n", "x-special/gnome-copied-files"),
        Some(vec!["/tmp/x".to_string()])
    );
    assert_eq!(
        select_file_list_mime_type("image/png\ntext/uri-list\n"),
        Some("text/uri-list")
    );
    assert_eq!(select_file_list_mime_type("text/plain\n"), None);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_file_paths_inserts_joined_paths() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    fake_reader_tool(
        &tmp,
        "xclip",
        "text/uri-list",
        Some(b"file:///tmp/a%20b.txt\nfile:///tmp/c.txt\n"),
        None,
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "/tmp/a b.txt\n/tmp/c.txt");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_file_paths_quote_in_bash_mode_and_space_at_cursor() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    fake_reader_tool(
        &tmp,
        "xclip",
        "text/uri-list",
        Some(b"file:///tmp/a%20b.txt\nfile:///tmp/c.txt\n"),
        None,
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    // Bash mode: `quoteIfNeeded` joined by a single space
    // (interactive-mode.ts:3159).
    *lock(&ui.is_bash_mode) = true;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "'/tmp/a b.txt' /tmp/c.txt");

    // Non-bash: joined by newlines; the cursor after "abc" adds the
    // leading spacing space (interactive-mode.ts:3160-3165).
    lock(&ui.editor).set_text("abc");
    *lock(&ui.is_bash_mode) = false;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "abc /tmp/a b.txt\n/tmp/c.txt");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_file_paths_reject_control_characters() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    fake_reader_tool(
        &tmp,
        "xclip",
        "text/uri-list",
        Some(b"file:///tmp/a%01b.txt\n"),
        None,
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "", "nothing inserted");
    let rendered = lock(&ui.chat_container).render(120).join("\n");
    assert!(
        rendered.contains("Clipboard file path contains control characters"),
        "control-character guard surfaces the upstream message: {rendered}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_file_paths_short_circuit_image_and_text() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let log = tmp.path().join("args.log");
    fake_reader_tool(
        &tmp,
        "xclip",
        "text/uri-list\\nimage/png",
        Some(b"file:///tmp/f\n"),
        Some(&log),
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "/tmp/f");
    let log = std::fs::read_to_string(&log).expect("argument log");
    assert!(log.contains("-t text/uri-list -o"), "file list read: {log}");
    assert!(
        !log.contains("image/png"),
        "the image stage must not run once file paths were found: {log}"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_wayland_file_paths_via_wl_paste() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    rpi_test_env::set_var("WAYLAND_DISPLAY", "wayland-0");
    let tmp = TempDir::new();
    fake_reader_tool(
        &tmp,
        "wl-paste",
        "text/uri-list",
        Some(b"file:///tmp/wayland%20file.txt\n"),
        None,
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "/tmp/wayland file.txt");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_wayland_empty_clipboard_does_not_fall_through_to_x11() {
    // clipboard-image.ts:89-90: an empty Wayland clipboard must not
    // fall through to stale X11 contents.
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    rpi_test_env::set_var("WAYLAND_DISPLAY", "wayland-0");
    let tmp = TempDir::new();
    let log = tmp.path().join("xclip.log");
    fake_reader_tool(&tmp, "wl-paste", "text/plain", None, None);
    fake_reader_tool(
        &tmp,
        "xclip",
        "image/png",
        Some(b"\x89PNG\r\n\x1a\n"),
        Some(&log),
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    assert_eq!(lock(&ui.editor).get_text(), "pasted-text");
    assert!(
        !log.exists(),
        "the xclip fallback must be skipped when wl-paste reported no image"
    );
}

/// The image hit must short-circuit the text fallback (task §4 chain
/// order: files → image → text).
#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_image_short_circuits_the_text_fallback() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let log = tmp.path().join("args.log");
    fake_reader_tool(
        &tmp,
        "xclip",
        "image/png",
        Some(b"\x89PNG\r\n\x1a\n"),
        Some(&log),
    );
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    let inserted = lock(&ui.editor).get_text();
    assert!(
        inserted.ends_with(".png"),
        "image path inserted: {inserted}"
    );
    let log = std::fs::read_to_string(&log).expect("argument log");
    assert!(
        !log.lines().any(|line| line == "-selection clipboard -o"),
        "the text fallback must not be read after an image hit: {log}"
    );
    let _ = std::fs::remove_file(&inserted);
}

/// Upstream `maxBufferBytes` default (`options?.maxBufferBytes ?? 50 *
/// 1024 * 1024`, clipboard-command.ts:38): past the cap the read
/// aborts and resolves `undefined` (rpi `None`).
#[cfg(unix)]
#[test]
fn run_clipboard_command_aborts_past_the_buffer_cap() {
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("huge");
    std::fs::write(
            &script,
            "#!/bin/sh\ni=0\nwhile [ $i -lt 100 ]; do printf '0123456789012345678901234567890123456789'; i=$((i+1)); done\n",
        )
        .expect("write fake tool");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tool");
    }
    let small = run_clipboard_command_with_cap(
        script.to_str().expect("script path"),
        &[],
        Duration::from_millis(5000),
        32,
    );
    assert!(small.is_none(), "output past the cap yields None");
    let within = run_clipboard_command_with_cap(
        script.to_str().expect("script path"),
        &[],
        Duration::from_millis(5000),
        8192,
    );
    assert!(
        within.is_some_and(|bytes| bytes.len() == 4000),
        "a payload within the cap is returned whole"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_image_uses_the_mime_derived_extension() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    fake_reader_tool(&tmp, "xclip", "image/jpeg", Some(b"JPEGDATA"), None);
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    let inserted = lock(&ui.editor).get_text();
    assert!(inserted.ends_with(".jpg"), "jpeg maps to .jpg: {inserted}");
    assert_eq!(
        std::fs::read(&inserted).expect("image written"),
        b"JPEGDATA"
    );
    let _ = std::fs::remove_file(&inserted);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_unsupported_image_mime_converts_to_png() {
    // `convertToPng` (clipboard-image.ts:71-87): a BMP offer is
    // converted, so the file lands as `.png` (not a BMP named .png).
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bmp = {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut out, image::ImageFormat::Bmp)
            .expect("encode bmp");
        out.into_inner()
    };
    fake_reader_tool(&tmp, "xclip", "image/bmp", Some(&bmp), None);
    let _path_restore = prepend_path(&tmp.path().join("bin"));

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    let inserted = lock(&ui.editor).get_text();
    assert!(inserted.ends_with(".png"), "converted to PNG: {inserted}");
    let bytes = std::fs::read(&inserted).expect("image written");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(image::load_from_memory(&bytes).is_ok(), "valid PNG bytes");
    let _ = std::fs::remove_file(&inserted);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn paste_wsl_falls_back_to_powershell() {
    // clipboard-image.ts:113-170/219-220: Win+Shift+S images land on
    // the Windows clipboard, reached through PowerShell on WSL.
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    rpi_test_env::set_var("WSL_DISTRO_NAME", "Ubuntu");
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    for name in ["xclip", "wl-paste"] {
        let script = bin.join(name);
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").expect("write failing tool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
    }
    let png = b"\x89PNG\r\n\x1a\nWSL";
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    let powershell = bin.join("powershell.exe");
    std::fs::write(&powershell, format!("#!/bin/sh\nprintf '%s' '{encoded}'\n"))
        .expect("write fake powershell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&powershell, std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }
    let _path_restore = prepend_path(&bin);

    let (mode, _terminal, _session, _tmp_keep) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.handle_paste_image();
    let inserted = lock(&ui.editor).get_text();
    assert!(inserted.ends_with(".png"), "{inserted}");
    assert_eq!(std::fs::read(&inserted).expect("image written"), png);
    let _ = std::fs::remove_file(&inserted);
}

/// The macOS file-path arm parses the `POSIX path of` output of the
/// `getFilePaths()` command-line equivalent (stubbed `osascript`).
#[test]
fn macos_file_paths_reader_parses_osascript_output() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("osascript");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '/tmp/a b.txt\\n/tmp/c.txt\\n'\n",
    )
    .expect("write fake osascript");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(
        read_clipboard_file_paths_macos(),
        Some(vec!["/tmp/a b.txt".to_string(), "/tmp/c.txt".to_string()])
    );
}

/// The Windows file-path arm parses the `FileDropList` output.
#[test]
fn windows_file_paths_reader_parses_powershell_output() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("powershell.exe");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s\\n' 'C:\\Users\\me\\a.txt' 'C:\\b.txt'\n",
    )
    .expect("write fake powershell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(
        read_clipboard_file_paths_windows(),
        Some(vec![
            "C:\\Users\\me\\a.txt".to_string(),
            "C:\\b.txt".to_string()
        ])
    );
    assert!(
        WINDOWS_CLIPBOARD_FILE_PATHS_SCRIPT.contains("$_.FullName"),
        "the PowerShell projection must emit full paths, not FileInfo objects"
    );
    assert!(WINDOWS_CLIPBOARD_TEXT_SCRIPT.contains("Get-Clipboard -Raw"));
}

#[test]
fn windows_file_paths_reader_rejects_powershell_table_output() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("powershell.exe");
    std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' 'Mode LastWriteTime Length Name' '---- ------------- ------ ----' '-a--- 2026-01-01 0 a.txt'\n",
        )
        .expect("write fake powershell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(read_clipboard_file_paths_windows(), None);
}

#[test]
fn windows_text_reader_reads_raw_multiline_output() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("powershell.exe");
    std::fs::write(&script, "#!/bin/sh\nprintf 'line one\\nline two'\n")
        .expect("write fake powershell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(
        read_clipboard_text_windows(),
        Some("line one\nline two".to_string())
    );
}

#[test]
fn linux_text_reader_falls_back_to_xsel() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let xclip = bin.join("xclip");
    std::fs::write(&xclip, "#!/bin/sh\nexit 1\n").expect("write fake xclip");
    let xsel = bin.join("xsel");
    std::fs::write(&xsel, "#!/bin/sh\nprintf 'xsel text'\n").expect("write fake xsel");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&xclip, &xsel] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(read_clipboard_text_linux(), Some("xsel text".to_string()));
}

#[test]
fn linux_text_reader_continues_after_an_empty_wayland_read() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    rpi_test_env::set_var("WAYLAND_DISPLAY", "wayland-0");
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let wl = bin.join("wl-paste");
    std::fs::write(&wl, "#!/bin/sh\n: > /dev/null\n").expect("write fake wl-paste");
    let xclip = bin.join("xclip");
    std::fs::write(&xclip, "#!/bin/sh\nprintf 'from xclip'\n").expect("write fake xclip");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for script in [&wl, &xclip] {
            std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(read_clipboard_text_linux(), Some("from xclip".to_string()));
}

#[test]
fn applescript_string_escapes_quotes_and_backslashes() {
    assert_eq!(applescript_string("a\"b\\c"), "a\\\"b\\\\c");
}

/// The macOS image arm writes the pasteboard image to a temp file and
/// derives the MIME from the class token (stubbed `osascript`).
#[test]
fn osascript_image_reader_writes_and_reads_the_temp_file() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let payload = bin.join("payload.png");
    std::fs::write(&payload, b"\x89PNG\r\n\x1a\nMAC").expect("write payload");
    let script = bin.join("osascript");
    std::fs::write(
            &script,
            format!(
                "#!/bin/sh\npath=$(printf '%s' \"$2\" | sed -n 's/.*set outPath to \"\\(.*\\)\".*/\\1/p' | head -1)\ncat '{}' > \"$path\"\nprintf 'png'\n",
                payload.display()
            ),
        )
        .expect("write fake osascript");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);

    let image = read_clipboard_image_via_osascript().expect("image read");
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.bytes, b"\x89PNG\r\n\x1a\nMAC");
    let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
        .expect("temp dir")
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("rpi-clipboard-")
                && entry.path().extension().is_some_and(|ext| ext == "img")
        })
        .collect();
    assert!(leftovers.is_empty(), "the temp file is removed");
}

#[test]
fn osascript_image_reader_returns_none_without_an_image() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _paste_env = clear_paste_env();
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("osascript");
    std::fs::write(&script, "#!/bin/sh\nprintf ''\n").expect("write fake osascript");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let _path_restore = prepend_path(&bin);
    assert_eq!(
        read_clipboard_image_via_osascript().map(|i| i.mime_type),
        None
    );
}

// ---------------------------------------------------------------------
// /settings on_change handlers (apply_settings_change)
// ---------------------------------------------------------------------

fn assistant_message(
    content: Vec<rpi_ai::types::AssistantContent>,
    stop_reason: rpi_ai::types::StopReason,
) -> AgentMessage {
    AgentMessage::Assistant(rpi_ai::types::AssistantMessage {
        role: rpi_ai::types::AssistantRole::Assistant,
        content,
        api: rpi_ai::types::ApiKind("openai-completions".into()),
        provider: "custom".to_string(),
        model: "m1".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: rpi_ai::types::Usage::default(),
        stop_reason,
        error_message: None,
        timestamp: 1_700_000_000_000,
        deferred: None,
        end_turn: None,
        raw_stop_reason: None,
        duration_ms: None,
    })
}

fn text_content(text: &str) -> rpi_ai::types::AssistantContent {
    rpi_ai::types::AssistantContent::Text(rpi_ai::types::TextContent {
        text: text.to_string(),
        text_signature: None,
    })
}

fn thinking_content(text: &str) -> rpi_ai::types::AssistantContent {
    rpi_ai::types::AssistantContent::Thinking(rpi_ai::types::ThinkingContent {
        thinking: text.to_string(),
        thinking_signature: None,
        redacted: None,
    })
}

fn chat_addresses(ui: &InteractiveUi) -> Vec<usize> {
    lock(&ui.chat_container)
        .children
        .iter()
        .map(|child| child_address(&**child))
        .collect()
}

#[tokio::test]
async fn settings_theme_change_applies_named_theme_via_drain() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    assert_eq!(lock(&ui.theme).name.as_deref(), Some("system"));

    apply_settings_change(ui, SettingsChange::Theme("light".to_string()));
    assert_eq!(
        session
            .settings_manager(|s| s.get_theme_setting())
            .as_deref(),
        Some("light"),
        "setting persisted"
    );
    // The theme itself is applied by the drain (ApplyThemeName), not
    // inside the selector callback.
    ui.drain_events();
    assert_eq!(lock(&ui.theme).name.as_deref(), Some("light"));
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn settings_theme_auto_pair_resolves_terminal_appearance() {
    // COLORFGBG drives the final detection fallback; pin it to a dark
    // background so the pair's dark branch ("light" here) is picked
    // regardless of the host environment.
    let _env_guard = crate::modes::interactive::test_support::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _restore = ColorFgBg(std::env::var_os("COLORFGBG"));
    rpi_test_env::set_var("COLORFGBG", "15;0");

    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    apply_settings_change(ui, SettingsChange::Theme("dark/light".to_string()));

    // The detection queries time out against the unstarted test Tui
    // (~300ms) before the env fallback resolves the pair.
    tokio::time::sleep(Duration::from_millis(700)).await;
    ui.drain_events();
    assert_eq!(
        lock(&ui.theme).name.as_deref(),
        Some("light"),
        "auto pair's dark-scheme branch applied"
    );
}

/// Restore COLORFGBG on drop (test env hygiene).
struct ColorFgBg(Option<std::ffi::OsString>);
impl Drop for ColorFgBg {
    fn drop(&mut self) {
        match &self.0 {
            Some(value) => rpi_test_env::set_var("COLORFGBG", value),
            None => rpi_test_env::remove_var("COLORFGBG"),
        }
    }
}

#[tokio::test]
async fn settings_hide_thinking_block_change_updates_in_place() {
    // G2 (b07e17faa): the setting now updates assistant messages in
    // place (`updateThinkingBlockVisibility`) instead of rebuilding the
    // chat container — non-entry chat children (status lines) survive.
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(assistant_message(
                vec![
                    thinking_content("some reasoning"),
                    text_content("the answer"),
                ],
                rpi_ai::types::StopReason::Stop,
            ))
            .expect("append assistant");
    }
    ui.render_initial_messages();
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("some reasoning"), "visible: {rendered}");
    // No-rebuild signal: a status line is a chat child but not a
    // session entry, so only the in-place update keeps it.
    ui.show_status("no-rebuild-sentinel");

    apply_settings_change(ui, SettingsChange::HideThinkingBlock(true));
    assert!(*lock(&ui.hide_thinking_block));
    assert!(session.settings_manager(|s| s.get_hide_thinking_block()));

    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("no-rebuild-sentinel"), "chat NOT rebuilt");
    assert!(!rendered.contains("some reasoning"), "hidden: {rendered}");
    assert!(
        rendered.contains("Thinking..."),
        "hidden label shown: {rendered}"
    );
}

/// V110-02 FR-A R2 (`notices.*`, Pi v1.6.1): a notice switch change
/// persists only its own key and rebuilds the chat so transcript notices
/// follow the new setting.
#[tokio::test]
async fn settings_notice_change_rebuilds_chat_and_writes_one_key() {
    use crate::core::settings_manager::NoticeKey;
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("hello"))
            .expect("append user");
    }
    ui.render_initial_messages();
    ui.show_status("rebuild-sentinel");

    assert!(!session.settings_manager(|s| s.get_notices()).cache_misses);
    apply_settings_change(ui, SettingsChange::Notice(NoticeKey::CacheMisses, true));
    let notices = session.settings_manager(|s| s.get_notices());
    assert!(notices.cache_misses, "the written key is on");
    assert!(!notices.reasoning_drops, "other keys keep their defaults");
    let raw = session.settings_manager(|s| s.notice_settings());
    assert_eq!(raw.cache_misses, Some(true));
    assert_eq!(raw.reasoning_drops, None, "only the written key is stored");
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(!rendered.contains("rebuild-sentinel"), "chat rebuilt");
    assert!(rendered.contains("hello"), "content kept: {rendered}");
}

#[tokio::test]
async fn settings_editor_padding_x_applies_to_editor() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    let initial = lock(&ui.editor).get_padding_x();

    // The settings manager clamps editorPaddingX to <= 3
    // (settings-manager.ts:1195-1199).
    apply_settings_change(ui, SettingsChange::EditorPaddingX(3));
    assert_eq!(session.settings_manager(|s| s.get_editor_padding_x()), 3);
    assert_eq!(lock(&ui.editor).get_padding_x(), 3);
    assert_ne!(initial, 3, "test assumes a non-3 default");
}

#[tokio::test]
async fn settings_autocomplete_max_visible_applies_to_editor() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;

    apply_settings_change(ui, SettingsChange::AutocompleteMaxVisible(12));
    assert_eq!(
        session.settings_manager(|s| s.get_autocomplete_max_visible()),
        12
    );
    assert_eq!(lock(&ui.editor).get_autocomplete_max_visible(), 12);
}

/// A mounted transcript block that records the image-surface walk calls
/// (`child instanceof ToolExecutionComponent` equivalent, #59).
struct ImageSurfaceProbe {
    show_images: Arc<Mutex<Vec<bool>>>,
    image_widths: Arc<Mutex<Vec<usize>>>,
}

impl Component for ImageSurfaceProbe {
    fn render(&self, _width: usize) -> Vec<String> {
        Vec::new()
    }

    fn set_show_images(&mut self, show: bool) {
        lock(&self.show_images).push(show);
    }

    fn set_image_width_cells(&mut self, width: usize) {
        lock(&self.image_widths).push(width);
    }
}

#[tokio::test]
async fn settings_show_images_and_image_width_update_mounted_children() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    let show_images = Arc::new(Mutex::new(Vec::new()));
    let image_widths = Arc::new(Mutex::new(Vec::new()));
    ui.add_chat_child(Box::new(ImageSurfaceProbe {
        show_images: Arc::clone(&show_images),
        image_widths: Arc::clone(&image_widths),
    }));

    let before = ui.show_images.load(Ordering::Relaxed);
    apply_settings_change(ui, SettingsChange::ShowImages(!before));
    assert_eq!(
        session.settings_manager(|s| s.get_show_images()),
        !before,
        "setting persisted"
    );
    assert_eq!(
        ui.show_images.load(Ordering::Relaxed),
        !before,
        "the mode's field is updated for components mounted later"
    );
    assert_eq!(
        lock(&show_images).as_slice(),
        &[!before],
        "mounted children got the new show-images value"
    );

    apply_settings_change(ui, SettingsChange::ImageWidthCells(120));
    assert_eq!(
        session.settings_manager(|s| s.get_image_width_cells()),
        120,
        "setting persisted"
    );
    assert_eq!(
        ui.image_width_cells.load(Ordering::Relaxed),
        120,
        "the mode's field is updated for components mounted later"
    );
    assert_eq!(
        lock(&image_widths).as_slice(),
        &[120],
        "mounted children got the new image width"
    );
}

#[tokio::test]
async fn settings_transport_updates_the_live_agent() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    // The fixture's settings default to Auto; a plain settings write
    // (pre-#59) left the constructed agent's transport untouched.
    assert_eq!(session.agent().transport(), rpi_ai::types::Transport::Auto);

    apply_settings_change(
        ui,
        SettingsChange::Transport(rpi_ai::types::Transport::Websocket),
    );
    assert_eq!(
        session.settings_manager(|s| s.get_transport()),
        rpi_ai::types::Transport::Websocket,
        "setting persisted"
    );
    assert_eq!(
        session.agent().transport(),
        rpi_ai::types::Transport::Websocket,
        "the live agent reads the new transport on its next request"
    );
}

#[tokio::test]
async fn settings_http_idle_timeout_reconfigures_the_dispatcher() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;

    apply_settings_change(ui, SettingsChange::HttpIdleTimeoutMs(60_000));
    assert_eq!(
        session
            .settings_manager(|s| s.get_http_idle_timeout_ms())
            .expect("valid setting"),
        60_000,
        "setting persisted"
    );
    assert_eq!(
        session.http_dispatcher().timeout_ms(),
        60_000,
        "the live dispatcher slot is reconfigured"
    );
}

#[tokio::test]
async fn settings_enable_skill_commands_rebuilds_autocomplete() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    // Load a skill after the mode mounted (its init provider saw none).
    let skills_dir = lock(&session.resource_loader()).agent_dir().join("skills");
    let skill_file = skills_dir.join("test-skill").join("SKILL.md");
    std::fs::create_dir_all(skill_file.parent().expect("skill dir")).expect("create skill dir");
    std::fs::write(
        &skill_file,
        "---\nname: test-skill\ndescription: A test skill\n---\nbody\n",
    )
    .expect("write skill file");
    lock(&session.resource_loader()).reload();
    assert!(lock(&ui.skill_commands).is_empty(), "not yet rebuilt");

    // Toggling the setting rebuilds the provider (`setupAutocompleteProvider`,
    // interactive-mode.ts:4986-4990); the rebuild repopulates the map.
    apply_settings_change(ui, SettingsChange::EnableSkillCommands(true));
    assert!(
        lock(&ui.skill_commands).contains_key("skill:test-skill"),
        "provider rebuilt with the skill: {:?}",
        lock(&ui.skill_commands).keys().collect::<Vec<_>>()
    );

    apply_settings_change(ui, SettingsChange::EnableSkillCommands(false));
    assert!(
        lock(&ui.skill_commands).is_empty(),
        "provider rebuilt without skill commands"
    );
}

#[tokio::test]
async fn settings_output_pad_updates_children_in_place_when_idle() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("hello"))
            .expect("append user");
    }
    ui.render_initial_messages();
    ui.show_status("rebuild-sentinel");

    let before = lock(&ui.chat_container).render(60).join("\n");
    apply_settings_change(ui, SettingsChange::OutputPad(0));
    assert_eq!(session.settings_manager(|s| s.get_output_pad()), 0);
    assert_eq!(ui.output_pad.load(Ordering::Relaxed), 0);
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("rebuild-sentinel"),
        "no rebuild: the walk updates children in place (#10557)"
    );
    assert_ne!(before, rendered, "the walk reached the user message");
    assert!(
        !rendered.contains(" hello"),
        "user message repadded to outputPad 0: {rendered:?}"
    );
}

#[tokio::test]
async fn settings_output_pad_updates_streaming_component_in_place() {
    let (mode, _terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    // Start a streaming assistant message (the streaming component is
    // part of the chat tree).
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("partial")],
        rpi_ai::types::StopReason::Pending,
    )));
    ui.drain_events();
    assert!(lock(&ui.streaming).is_some());
    assert!(
        !chat_addresses(ui).is_empty(),
        "streaming component mounted"
    );
    // No-rebuild signal: the status sentinel survives an in-place update.
    ui.show_status("rebuild-sentinel");

    apply_settings_change(ui, SettingsChange::OutputPad(1));
    assert_eq!(ui.output_pad.load(Ordering::Relaxed), 1);
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("rebuild-sentinel"),
        "no rebuild while streaming (interactive-mode.ts:4273-4288)"
    );
    assert!(lock(&ui.streaming).is_some(), "stream survives the change");
}

// V17-05 FR-A: OSC 7501 statuses reach the terminal through the drain
// (program-status-reporter state authority, 02 §1.3 裁决 3).
#[tokio::test]
async fn program_status_reports_idle_working_done_and_idle_on_abort() {
    let (mode, terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.report_program_status();
    let statuses = terminal.program_statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(
        statuses[0].state,
        rpi_tui::program_status::ProgramStatusState::Idle
    );
    assert_eq!(statuses[0].app.as_deref(), Some("rpi"));

    ui.push(UiCommand::AgentStart);
    ui.drain_events();
    // Dedup: a second report of the same state stays silent.
    ui.report_program_status();
    let statuses = terminal.program_statuses();
    assert_eq!(statuses.len(), 2);
    assert_eq!(
        statuses[1].state,
        rpi_tui::program_status::ProgramStatusState::Working
    );

    ui.push(UiCommand::MessageEnd(assistant_message(
        vec![text_content("done")],
        rpi_ai::types::StopReason::Stop,
    )));
    ui.push(UiCommand::AgentSettled { aborted: false });
    ui.drain_events();
    let statuses = terminal.program_statuses();
    assert_eq!(
        statuses.last().unwrap().state,
        rpi_tui::program_status::ProgramStatusState::Done
    );

    ui.push(UiCommand::AgentStart);
    ui.push(UiCommand::AgentSettled { aborted: true });
    ui.drain_events();
    let statuses = terminal.program_statuses();
    assert_eq!(
        statuses.last().unwrap().state,
        rpi_tui::program_status::ProgramStatusState::Idle
    );
}

// V17-05 FR-A: blocked reports come from the extension dialog / login
// seams (`programStatus.setBlocked`).
#[tokio::test]
async fn program_status_reports_blocked_dialogs() {
    let (mode, terminal, _session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.set_program_status_blocked(
        "extension-dialog",
        Some(crate::modes::interactive::program_status::BlockedStatus {
            kind: rpi_tui::program_status::ProgramStatusKind::Permission,
            message: "Allow bash?".into(),
        }),
    );
    let statuses = terminal.program_statuses();
    let last = statuses.last().unwrap();
    assert_eq!(
        last.state,
        rpi_tui::program_status::ProgramStatusState::Blocked
    );
    assert_eq!(
        last.kind,
        Some(rpi_tui::program_status::ProgramStatusKind::Permission)
    );
    assert_eq!(last.message.as_deref(), Some("Allow bash?"));

    // Most recent dialog wins; clearing returns to the underlying idle.
    ui.set_program_status_blocked(
        "login",
        Some(crate::modes::interactive::program_status::BlockedStatus {
            kind: rpi_tui::program_status::ProgramStatusKind::Auth,
            message: "Log in to Anthropic".into(),
        }),
    );
    ui.set_program_status_blocked("login", None);
    let statuses = terminal.program_statuses();
    assert_eq!(
        statuses[statuses.len() - 2].kind,
        Some(rpi_tui::program_status::ProgramStatusKind::Auth)
    );
    assert_eq!(
        statuses.last().unwrap().state,
        rpi_tui::program_status::ProgramStatusState::Blocked
    );
    assert_eq!(
        statuses.last().unwrap().kind,
        Some(rpi_tui::program_status::ProgramStatusKind::Permission)
    );
}

/// Regression: the tui-mode settings callback fires inside the settings
/// selector's `handle_input` with the renderer's inner lock held
/// (`TuiMainScreen::tick` → `lock_inner().handle_input(...)`). The switch
/// must be deferred to the drain (`UiCommand::SwitchTuiMode`): the
/// synchronous path calls `capture_render_state`/`stop`/`start`, which
/// take that same non-reentrant mutex — the driver thread self-deadlocked
/// (the "/settings tui-mode switch hang").
#[tokio::test]
async fn settings_tui_mode_change_is_deferred_to_the_drain() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    assert_eq!(ui.ui.mode(), rpi_tui::tui::TuiMode::Regular);

    apply_settings_change(
        ui,
        SettingsChange::TuiMode(rpi_tui::tui::TuiMode::Fullscreen),
    );
    // Queue-only: no synchronous renderer access, no persistence yet.
    assert_eq!(
        ui.ui.mode(),
        rpi_tui::tui::TuiMode::Regular,
        "the switch must not run inside the dispatch"
    );
    assert_eq!(
        session.settings_manager(|s| s.get_tui_mode()),
        rpi_tui::tui::TuiMode::Fullscreen,
        "not persisted before the switch succeeds (the settings default is fullscreen)"
    );

    // The drain performs the switch + persists + confirms.
    ui.drain_events();
    assert_eq!(ui.ui.mode(), rpi_tui::tui::TuiMode::Fullscreen);
    assert_eq!(
        session.settings_manager(|s| s.get_tui_mode()),
        rpi_tui::tui::TuiMode::Fullscreen
    );

    // And back to regular through the same deferred path.
    apply_settings_change(ui, SettingsChange::TuiMode(rpi_tui::tui::TuiMode::Regular));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), rpi_tui::tui::TuiMode::Regular);
    assert_eq!(
        session.settings_manager(|s| s.get_tui_mode()),
        rpi_tui::tui::TuiMode::Regular
    );
}

/// The overlay-open rejection survives the deferral: no switch, no
/// persistence (rollback path through the drain).
#[tokio::test]
async fn settings_tui_mode_change_rejection_still_not_persisted() {
    let (mode, _terminal, session, _tmp) = mode_harness().await;
    let ui = &mode.ui_state;
    let overlay = shared_component_from_boxed(Box::new(rpi_tui::tui::Container::new()));
    let _handle = ui.ui.show_overlay(overlay, None);
    assert!(ui.ui.has_overlay_entries());

    apply_settings_change(
        ui,
        SettingsChange::TuiMode(rpi_tui::tui::TuiMode::Fullscreen),
    );
    ui.drain_events();
    assert_eq!(
        ui.ui.mode(),
        rpi_tui::tui::TuiMode::Regular,
        "overlay rejection: mode unchanged"
    );
    assert_eq!(
        session.settings_manager(|s| s.get_tui_mode()),
        rpi_tui::tui::TuiMode::Fullscreen,
        "overlay rejection: not persisted (the settings default is fullscreen)"
    );
}

/// Regression: selector/keybinding callbacks run on the TUI driver
/// thread, which has no Tokio runtime — a bare `tokio::spawn` there
/// panics with "there is no reactor running". `spawn_async` must fall
/// back to a dedicated thread + current-thread runtime.
#[test]
fn spawn_async_runs_on_plain_thread_without_runtime() {
    let (tx, rx) = std::sync::mpsc::channel();
    // Simulate the driver thread: a plain OS thread with no Tokio
    // runtime context.
    let driver = std::thread::Builder::new()
        .name("rpi-tui-driver-test".to_string())
        .spawn(move || {
            spawn_async(async move {
                // Needs a real reactor: tokio::time only works inside a
                // runtime, exactly like the async session calls.
                tokio::time::sleep(Duration::from_millis(10)).await;
                tx.send(42).expect("send");
            });
        })
        .expect("driver thread");
    driver.join().expect("driver joined without panic");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)),
        Ok(42),
        "future must complete via the fallback thread runtime"
    );
}

/// Same callback, but invoked from inside a runtime (tests, RPC paths):
/// `spawn_async` must use the ambient runtime and still complete. The
/// multi-thread flavor lets the spawned task run on a worker while this
/// test thread blocks on the channel.
#[tokio::test(flavor = "multi_thread")]
async fn spawn_async_uses_ambient_runtime_when_present() {
    let (tx, rx) = std::sync::mpsc::channel();
    spawn_async(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        tx.send(7).expect("send");
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(7));
}

/// V14-13 FR-F R5（a1bc0ec79，#8203）：llama.cpp 登录引导双态文案。
#[test]
fn llama_cpp_post_login_guidance_two_states() {
    assert_eq!(
        llama_cpp_post_login_guidance("Logged in to llama.cpp", 0),
        (
            None,
            Some(
                "Logged in to llama.cpp. No llama.cpp models are available. Use /llama to download or load a model, then /model to select it."
                    .to_owned()
            )
        )
    );
    assert_eq!(
        llama_cpp_post_login_guidance("Logged in to llama.cpp", 2),
        (
            Some("Logged in to llama.cpp. Use /model to select a llama.cpp model.".to_owned()),
            None
        )
    );
}

// ------------------------------------------------------------------
// V17-10 #65: the tmux keyboard check through the real spawn path.
// These mutate `TMUX`/`$PATH`, so they share `PATH_ENV_LOCK` with the
// clipboard tests (the process environment is global).
// ------------------------------------------------------------------

/// Temporarily sets `TMUX` (restores on drop). `TMUX` is only read by
/// the tmux keyboard check.
struct TmuxEnvRestore {
    previous: Option<std::ffi::OsString>,
}

impl Drop for TmuxEnvRestore {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => rpi_test_env::set_var("TMUX", value),
            None => rpi_test_env::remove_var("TMUX"),
        }
    }
}

fn set_tmux_env(value: &str) -> TmuxEnvRestore {
    let previous = std::env::var_os("TMUX");
    rpi_test_env::set_var("TMUX", value);
    TmuxEnvRestore { previous }
}

/// Write a fake `tmux` answering the two `show -gv` queries.
fn fake_tmux(dir: &TempDir, keys: &str, format: &str) -> std::path::PathBuf {
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("tmux");
    std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = extended-keys ]; then\n    printf '%s\\n' '{keys}'\n    exit 0\n  fi\n  if [ \"$arg\" = extended-keys-format ]; then\n    printf '%s\\n' '{format}'\n    exit 0\n  fi\ndone\nexit 1\n"
            ),
        )
        .expect("write fake tmux");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tmux");
    }
    bin
}

fn run_tmux_check(timeout: Duration) -> Option<String> {
    crate::modes::interactive::interactive_mode::tmux_check::check_tmux_keyboard_setup(timeout)
}

/// Issue #65 test plan ①: `TMUX` set + a stubbed `tmux` on `$PATH`
/// returning `off` → the verbatim warning; `on` + `csi-u` → nothing.
#[test]
fn tmux_keyboard_check_warns_through_the_real_spawn_path() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new();
    let bin = fake_tmux(&tmp, "off", "xterm");
    let _path_restore = prepend_path(&bin);
    let _tmux_restore = set_tmux_env("1");
    assert_eq!(
        run_tmux_check(Duration::from_millis(2000)).as_deref(),
        Some(crate::modes::interactive::interactive_mode::tmux_check::EXTENDED_KEYS_OFF_WARNING)
    );
}

#[test]
fn tmux_keyboard_check_passes_through_the_real_spawn_path() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new();
    let bin = fake_tmux(&tmp, "on", "csi-u");
    let _path_restore = prepend_path(&bin);
    let _tmux_restore = set_tmux_env("1");
    assert_eq!(run_tmux_check(Duration::from_millis(2000)), None);
}

/// Issue #65 test plan ②: a hanging `tmux` is killed at the timeout
/// with no warning and no error surface.
#[test]
fn tmux_keyboard_check_times_out_silently() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("tmux");
    std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").expect("write fake tmux");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tmux");
    }
    let _path_restore = prepend_path(&bin);
    let _tmux_restore = set_tmux_env("1");
    assert_eq!(run_tmux_check(Duration::from_millis(150)), None);
}

/// Issue #65 test plan ② (real spawn path): a non-zero exit is silent.
#[test]
fn tmux_keyboard_check_stays_silent_on_a_non_zero_exit() {
    let _env_guard = PATH_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = TempDir::new();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("fake bin dir");
    let script = bin.join("tmux");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n").expect("write fake tmux");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake tmux");
    }
    let _path_restore = prepend_path(&bin);
    let _tmux_restore = set_tmux_env("1");
    assert_eq!(run_tmux_check(Duration::from_millis(2000)), None);
}
