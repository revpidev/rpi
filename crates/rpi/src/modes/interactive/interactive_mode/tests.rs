use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use rpi_ai::types::{ApiKind, UserMessage, UserRole};

use super::*;
use crate::modes::interactive::test_support::{
    TempDir, TestSession, TestTerminal, build_faux_test_session, build_switchable_test_session,
    build_test_session, build_test_session_with, build_test_session_with_manager,
    build_test_session_with_model_runtime, build_test_session_with_settings,
    install_noop_product_transports,
};

// ---------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------

fn assistant_message_raw(
    content: Vec<AssistantContent>,
    stop_reason: StopReason,
) -> rpi_ai::types::AssistantMessage {
    rpi_ai::types::AssistantMessage {
        role: rpi_ai::types::AssistantRole::Assistant,
        content,
        api: ApiKind("openai-completions".into()),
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
    }
}

/// `MessageUpdate` payloads share the live streaming partial.
fn assistant_partial(
    content: Vec<AssistantContent>,
    stop_reason: StopReason,
) -> rpi_ai::types::SharedAssistantMessage {
    rpi_ai::types::SharedAssistantMessage::new(match assistant_message(content, stop_reason) {
        AgentMessage::Assistant(message) => message,
        _ => unreachable!("assistant_message always wraps Assistant"),
    })
}

fn assistant_message(content: Vec<AssistantContent>, stop_reason: StopReason) -> AgentMessage {
    AgentMessage::Assistant(rpi_ai::types::AssistantMessage {
        role: rpi_ai::types::AssistantRole::Assistant,
        content,
        api: ApiKind("openai-completions".into()),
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

fn text_content(text: &str) -> AssistantContent {
    AssistantContent::Text(rpi_ai::types::TextContent {
        text: text.to_string(),
        text_signature: None,
    })
}

fn tool_call_content(id: &str, name: &str) -> AssistantContent {
    AssistantContent::ToolCall(rpi_ai::types::ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: serde_json::Map::new(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    })
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage {
        role: UserRole::User,
        content: rpi_ai::types::UserContent::Text(text.to_string()),
        timestamp: 1_700_000_000_000,
    })
}

/// Build a mode over the test session and terminal. The session is
/// cloned out so tests can append entries / seed agent state.
async fn mode_harness() -> (InteractiveMode, Arc<TestTerminal>, AgentSession) {
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    // M1 (T14 review): unit tests must never reach product endpoints —
    // swap the production transports for no-op ones before `init()`.
    install_noop_product_transports(&mode);
    (mode, terminal, harness.session)
}

/// Regression (streaming submits): while the model streams, a submit must
/// be handled immediately as a steer — the `Steering:` row appears above
/// the editor before the run ends.
///
/// The port used to await `session.prompt` on the run loop, so the run
/// loop sat inside the previous `handle_submit` for the whole run and the
/// new submit stayed unread in `input_rx`: nothing was queued or drawn
/// until the stream finished. Upstream runs the prompt from the editor
/// submit callback, so its run loop keeps dispatching submits.
#[tokio::test]
async fn submit_while_streaming_queues_the_steer_before_the_run_ends() {
    install_global_keybindings();
    let harness = build_faux_test_session(&"tok ".repeat(200), 5.0).await;
    let terminal = Arc::new(TestTerminal::new());
    let mut mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    let ui = Arc::clone(&mode.ui_state);

    // The first submit returns without awaiting the run.
    tokio::time::timeout(
        Duration::from_secs(2),
        mode.handle_submit("first message".to_owned()),
    )
    .await
    .expect("the run loop must not await the model run");
    for _ in 0..200 {
        if mode.session.is_streaming() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        mode.session.is_streaming(),
        "the paced faux stream should still be in flight"
    );

    // A submit during the run is accepted right away (steer), not after
    // the stream.
    tokio::time::timeout(
        Duration::from_secs(2),
        mode.handle_submit("steer text".to_owned()),
    )
    .await
    .expect("a submit during streaming must not block on the run");
    for _ in 0..200 {
        if !mode.session.get_steering_messages().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        mode.session.get_steering_messages(),
        vec!["steer text".to_string()],
        "the streaming submit is queued as a steer"
    );
    let pending = lock(&ui.pending_messages_container).render(80).join("\n");
    assert!(
        pending.contains("Steering: steer text"),
        "the queued row must be on screen while the model still streams: {pending:?}"
    );
    assert!(
        pending.contains("to edit all queued messages"),
        "the dequeue hint follows the row: {pending:?}"
    );
}

/// [`mode_harness`] over a caller-provided model runtime (V17-07 #67:
/// anthropic auth fixtures with an in-memory credential store).
async fn mode_harness_with_model_runtime(
    model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
    model: rpi_ai::types::Model,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession) {
    let harness = build_test_session_with_model_runtime(model_runtime, model).await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    (mode, terminal, harness.session)
}

/// [`mode_harness`] over a caller-provided in-memory settings manager
/// (V17-07 #58: `markdown.codeBlockIndent`).
async fn mode_harness_with_settings(
    settings_manager: crate::core::settings_manager::SettingsManager,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession) {
    let harness = build_test_session_with_settings(settings_manager).await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    (mode, terminal, harness.session)
}

/// [`mode_harness`] with an inline-extension host (the interception
/// tests need a `user_bash` handler registered on the real session).
async fn mode_harness_with_host(
    host: Arc<rpi_ext_host::host::NativeExtensionHost>,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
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
    install_noop_product_transports(&mode);
    (mode, terminal, session, _tmp)
}

/// #62: the startup loaded-resources diagnostics include the built-in
/// command conflicts from the live extension runner
/// (interactive-mode.ts:1944).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_loaded_resources_include_command_conflicts() {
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
    let (mode, _terminal, _session, _tmp) = mode_harness_with_host(host).await;

    mode.ui_state.show_loaded_resources();
    let rendered = lock(&mode.ui_state.loaded_resources_container)
        .render(120)
        .join("\n");
    let normalized = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
            normalized.contains(
                "Extension command '/model' conflicts with built-in interactive command. Skipping in autocomplete."
            ),
            "loaded-resources conflict diagnostic: {rendered}"
        );
}

/// V15-08 FR-D review follow-up: the interactive `!`/`!!` interception
/// (`handle_bash_command`) applies the same fail-closed contract as the
/// RPC path — a full replacement skips local execution and is recorded,
/// a handler error aborts without any local fallback. Without this pin,
/// reverting the interactive arm kept the whole suite green (only the
/// RPC leg had a harness).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_command_runs_user_bash_interception() {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
    use serde_json::{Value, json};

    let factory: ExtensionFactory = Arc::new(|api: ExtensionApi| {
        api.on(
            "user_bash",
            Arc::new(move |payload: Value, _ctx| {
                Box::pin(async move {
                    let command = payload.get("command").and_then(Value::as_str).unwrap_or("");
                    if command.contains("replace") {
                        Ok(json!({
                            "result": {
                                "output": "interactive-extension-output",
                                "exitCode": 5,
                                "cancelled": false,
                                "truncated": false,
                            }
                        }))
                    } else if command.contains("fail") {
                        Err("Routing failed".to_owned())
                    } else {
                        Ok(Value::Null)
                    }
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<Value, String>> + Send>,
                    >
            }),
        )
        .expect("register user_bash handler");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new(
        "/rpi-test-cwd",
    ));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "load errors: {errors:?}");

    let (mode, _terminal, _session, _tmp) = mode_harness_with_host(host).await;
    let ui = &mode.ui_state;

    // 1) Replacement: output/exitCode come from the handler, the
    //    nonexistent command is never executed locally, and the result
    //    is recorded as a bashExecution message.
    ui.handle_bash_command("replace: definitely-not-a-command", false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while lock(&ui.bash_component).is_some() {
        assert!(Instant::now() < deadline, "replacement never completed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let recorded = ui
        .session()
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            AgentMessage::BashExecution(entry) => Some(entry),
            _ => None,
        })
        .find(|entry| entry.command.contains("replace"))
        .expect("replacement recorded");
    assert_eq!(recorded.output, "interactive-extension-output");
    assert_eq!(recorded.exit_code, Some(5));

    // 2) Handler error: fail-closed — the component completes with no
    //    result and nothing is recorded; there is never a local
    //    fallback (the command is not executable).
    // The command is locally executable (the temp cwd must stay alive),
    // so a fail-open fallback would record it — while the trailing
    // comment still trips the handler error branch.
    ui.handle_bash_command("echo local-fallback # fail", false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while lock(&ui.bash_component).is_some() {
        assert!(Instant::now() < deadline, "fail-closed arm never completed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !ui.session().messages().iter().any(|message| match message {
            AgentMessage::BashExecution(entry) => entry.command.contains("fail"),
            _ => false,
        }),
        "an aborted command must not be recorded"
    );
}

fn chat_children(ui: &InteractiveUi) -> usize {
    lock(&ui.chat_container).children.len()
}

/// V110-04 R110-TE59 (rpiv-mono v2.16.0 #323): a lines widget pushed
/// with `onHeadingClick` reports a plain left click on its first row on
/// the extension bus as `rpi:widget:heading-click` `{key}` and handles
/// the event; task rows, modified clicks, drags, wheels and press/release
/// are left to the transcript (not handled, no report). A widget pushed
/// without the flag never reports.
#[tokio::test]
async fn widget_heading_click_is_reported_on_the_extension_bus() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::api::{EventBus, ExtensionWidgetOptions, WidgetContent, WidgetPlacement};
    use rpi_tui::tui::{TuiMouseButton, TuiMouseEvent, TuiMouseEventType, TuiMouseHandlerResult};
    let (mut mode, _terminal, _session) = mode_harness().await;
    let bus = EventBus::new();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = reports.clone();
    let _ = bus.on(
        rpi_ext_host::api::EVENT_WIDGET_HEADING_CLICK,
        Arc::new(move |data: serde_json::Value| sink.lock().unwrap().push(data)),
    );
    *lock(&mode.ui_state.extension_event_bus) = Some(bus);
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    bridge.set_widget(
        "ext-click",
        Some(WidgetContent::Lines(vec![
            "Heading".to_owned(),
            "├─ task".to_owned(),
        ])),
        Some(ExtensionWidgetOptions {
            placement: Some(WidgetPlacement::AboveEditor),
            on_heading_click: true,
        }),
    );
    bridge.set_widget(
        "ext-plain",
        Some(WidgetContent::Lines(vec!["Plain".to_owned()])),
        Some(ExtensionWidgetOptions {
            placement: Some(WidgetPlacement::AboveEditor),
            on_heading_click: false,
        }),
    );
    let event = |event_type, button, y: isize, shift: bool| TuiMouseEvent {
        event_type,
        button,
        x: 0,
        y,
        screen_x: 0,
        screen_y: 0,
        width: 20,
        height: 2,
        shift,
        alt: false,
        ctrl: false,
        wheel_delta: None,
        click_count: None,
    };
    {
        let mut container = lock(&mode.ui_state.widgets_above);
        // The harness carries its own built-in widget above the editor;
        // locate ours by their rendered first row.
        let index_of = |needle: &str| {
            container
                .children
                .iter()
                .position(|child| child.render(80).first().is_some_and(|l| l.contains(needle)))
                .unwrap_or_else(|| panic!("widget {needle} mounted"))
        };
        let click_widget = index_of("Heading");
        let plain_widget = index_of("Plain");
        assert_ne!(click_widget, plain_widget);
        let click = container
            .children
            .get_mut(click_widget)
            .expect("click widget")
            .handle_mouse(&event(
                TuiMouseEventType::Click,
                TuiMouseButton::Left,
                0,
                false,
            ));
        match click {
            Some(TuiMouseHandlerResult::Event(result)) if result.handled => {}
            _ => panic!("heading click must be handled"),
        }
        // Task row / modified / non-click / other button: not handled.
        for unhandled in [
            event(TuiMouseEventType::Click, TuiMouseButton::Left, 1, false),
            event(TuiMouseEventType::Click, TuiMouseButton::Left, 0, true),
            event(TuiMouseEventType::Drag, TuiMouseButton::Left, 0, false),
            event(TuiMouseEventType::Wheel, TuiMouseButton::None, 0, false),
            event(TuiMouseEventType::Press, TuiMouseButton::Left, 0, false),
            event(TuiMouseEventType::Release, TuiMouseButton::Left, 0, false),
            event(TuiMouseEventType::Click, TuiMouseButton::Right, 0, false),
        ] {
            assert!(
                container
                    .children
                    .get_mut(click_widget)
                    .expect("click widget")
                    .handle_mouse(&unhandled)
                    .is_none(),
                "{unhandled:?}"
            );
        }
        // The plain widget never reports, whatever the click.
        assert!(
            container
                .children
                .get_mut(plain_widget)
                .expect("plain widget")
                .handle_mouse(&event(
                    TuiMouseEventType::Click,
                    TuiMouseButton::Left,
                    0,
                    false
                ))
                .is_none()
        );
    }
    let reports = reports.lock().unwrap().clone();
    assert_eq!(reports, vec![serde_json::json!({ "key": "ext-click" })]);
    mode.shutdown().await;
}

/// V110-04 R110-TE56 (rpiv-mono v2.16.0 #345/#350; Pi `CustomOptions
/// .blocked`): a component mounted through the live surface with
/// `options.blocked` reports OSC 7501 `blocked` with the given kind and
/// message while it is mounted — collapsed (hidden) included — and the
/// report clears exactly once on unmount; a host dialog opened meanwhile
/// does not lose it.
#[tokio::test]
async fn mounted_component_reports_blocked_program_status_until_unmount() {
    use rpi_ext_host::interactive_ui::{MountBlockedKind, MountBlockedStatus, MountOptions};
    let (mut mode, _terminal, _session) = mode_harness().await;
    let mount = Arc::new(UiMountPoint::new(&mode.ui_state));
    let handle = mode
        .ui_state
        .component_registry
        .mount(
            "ext-blocked-test",
            MountOptions {
                overlay: false,
                blocked: Some(MountBlockedStatus {
                    kind: MountBlockedKind::Question,
                    message: "Waiting for your answer".to_string(),
                }),
                ..MountOptions::default()
            },
            mount,
        )
        .expect("mount through the live surface");
    let status = lock(&mode.ui_state.program_status).current_status_for_test();
    assert_eq!(
        status.state,
        rpi_tui::program_status::ProgramStatusState::Blocked
    );
    assert_eq!(
        status.kind,
        Some(rpi_tui::program_status::ProgramStatusKind::Question)
    );
    assert_eq!(status.message.as_deref(), Some("Waiting for your answer"));
    // Collapsed: still blocked.
    mode.ui_state
        .component_registry
        .set_hidden("ext-blocked-test", handle, true)
        .expect("hide");
    let status = lock(&mode.ui_state.program_status).current_status_for_test();
    assert_eq!(
        status.state,
        rpi_tui::program_status::ProgramStatusState::Blocked
    );
    mode.ui_state
        .component_registry
        .set_hidden("ext-blocked-test", handle, false)
        .expect("show");
    // Unmount: cleared exactly once.
    mode.ui_state
        .component_registry
        .dispose("ext-blocked-test", handle)
        .expect("dispose");
    let status = lock(&mode.ui_state.program_status).current_status_for_test();
    assert_ne!(
        status.state,
        rpi_tui::program_status::ProgramStatusState::Blocked
    );
    mode.shutdown().await;
}

/// V14-23 C3 (R-U1.5 / design §3.6): mode shutdown delivers
/// `dispose{sessionShutdown}` to a component mounted through the live
/// mount surface — the guest gets its grace window while the runtime
/// still works; the mode itself never waits for it (宿主退出不等待组件).
#[tokio::test]
async fn shutdown_delivers_session_shutdown_dispose_to_mounted_component() {
    use rpi_ext_host::interactive_ui::{ComponentEvent, DisposeReason, MountOptions};
    let (mut mode, _terminal, _session) = mode_harness().await;
    let mount = Arc::new(UiMountPoint::new(&mode.ui_state));
    let handle = mode
        .ui_state
        .component_registry
        .mount("ext-shutdown-test", MountOptions::default(), mount)
        .expect("mount through the live surface");

    mode.shutdown().await;

    // The dispose event was delivered to the guest's queue.
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        mode.ui_state
            .component_registry
            .poll("ext-shutdown-test", handle),
    )
    .await
    .expect("dispose event delivered on shutdown")
    .expect("poll");
    assert_eq!(
        event,
        ComponentEvent::Dispose {
            reason: DisposeReason::SessionShutdown
        }
    );
}

/// M1 anchor: `init()` (changelog recording — install telemetry was
/// removed with the Pi v1.7.0 alignment, V110-02 FR-A) and `run()`
/// (startup version check) perform zero real product requests with the
/// no-op transport installed. `init()` must not record a changelog
/// version for a session that already has messages and must not touch
/// the version-check transport at all.
#[tokio::test]
async fn init_and_run_make_no_product_network_requests() {
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    let version_check = install_noop_product_transports(&mode);

    let mut mode = mode;
    mode.init().await;
    // Let the fire-and-forget spawns run to completion (no-op: instant).
    tokio::task::yield_now().await;
    assert_eq!(
        version_check.0.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "init must not emit version checks"
    );

    // run() spawns the startup version probe; drive it briefly, then
    // shut down and let the probe future resolve.
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(async move {
            mode.run().await;
        });
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(terminal.is_started(), "terminal started by run()");
    terminal.feed("\u{4}"); // Ctrl+D → shutdown
    let _ = handle.join();
    let version_calls = version_check.0.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        version_calls <= 1,
        "run must go through the injected no-op transport, got {version_calls} calls"
    );
}

// ---------------------------------------------------------------------
// Event mapping (all 24 AgentSessionEvent variants)
// ---------------------------------------------------------------------

/// The branch name of a command, for mapping assertions.
fn command_name(command: &UiCommand) -> &'static str {
    match command {
        UiCommand::AgentStart => "agent_start",
        UiCommand::AgentEnd => "agent_end",
        UiCommand::TurnStart => "turn_start",
        UiCommand::TurnEnd => "turn_end",
        UiCommand::MessageStart(_) => "message_start",
        UiCommand::MessageUpdate(_) => "message_update",
        UiCommand::MessageEnd(_) => "message_end",
        UiCommand::ToolExecutionStart { .. } => "tool_execution_start",
        UiCommand::ToolExecutionUpdate { .. } => "tool_execution_update",
        UiCommand::ToolExecutionEnd { .. } => "tool_execution_end",
        UiCommand::QueueUpdate { .. } => "queue_update",
        UiCommand::EntryAppended(_) => "entry_appended",
        UiCommand::SessionInfoChanged { .. } => "session_info_changed",
        UiCommand::ThinkingLevelChanged(_) => "thinking_level_changed",
        UiCommand::BashExecutionUpdate { .. } => "bash_execution_update",
        UiCommand::ExtensionError { .. } => "extension_error",
        UiCommand::AgentSettled { .. } => "agent_settled",
        UiCommand::CompactionStart(_) => "compaction_start",
        UiCommand::CompactionEnd { .. } => "compaction_end",
        UiCommand::AutoRetryStart { .. } => "auto_retry_start",
        UiCommand::AutoRetryEnd { .. } => "auto_retry_end",
        UiCommand::SummarizationRetryScheduled { .. } => "summarization_retry_scheduled",
        UiCommand::SummarizationRetryAttemptStart(_) => "summarization_retry_attempt_start",
        UiCommand::SummarizationRetryFinished => "summarization_retry_finished",
        UiCommand::ClearEditor => "clear_editor",
        UiCommand::RefreshEditorBorder => "refresh_editor_border",
        UiCommand::Escape => "escape",
        UiCommand::ThemeChanged => "theme_changed",
        UiCommand::ApplyThemeName(_) => "apply_theme_name",
        UiCommand::ApplyTerminalColors(_) => "apply_terminal_colors",
        UiCommand::SwitchTuiMode(_) => "switch_tui_mode",
        UiCommand::GitBranchChanged => "git_branch_changed",
        UiCommand::NewVersionAvailable(_) => "new_version_available",
        UiCommand::PackageUpdateCheckCompleted { .. } => "package_update_check_completed",
        UiCommand::ShowWarning(_) => "show_warning",
        UiCommand::ShareAbort => "share_abort",
        UiCommand::ShareCompleted(_) => "share_completed",
        UiCommand::Dequeue => "dequeue",
        UiCommand::CopyMessage { .. } => "copy_message",
        UiCommand::PasteImage => "paste_image",
        UiCommand::ClipboardPasteReady(_) => "clipboard_paste_ready",
        UiCommand::SessionListEvent => "session_list_event",
        UiCommand::RefreshTool(_) => "refresh_tool",
    }
}

#[test]
fn all_24_event_variants_map_to_commands() {
    use crate::core::agent_session::SessionEvent;
    use rpi_agent::types::{AgentEvent, ThinkingLevel};

    let events: Vec<(AgentSessionEvent, &str)> = vec![
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::AgentStart)),
            "agent_start",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::AgentEnd {
                messages: Vec::new(),
            })),
            "agent_end",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::TurnStart)),
            "turn_start",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::TurnEnd {
                message: user_message("x"),
                tool_results: Vec::new(),
            })),
            "turn_end",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::MessageStart {
                message: user_message("x"),
            })),
            "message_start",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::MessageUpdate {
                message: assistant_partial(vec![text_content("x")], StopReason::Pending),
                assistant_message_event: Arc::new(rpi_ai::types::StreamEvent::TextStart {
                    content_index: 0,
                    partial: rpi_ai::types::SharedAssistantMessage::new(assistant_message_raw(
                        vec![text_content("x")],
                        StopReason::Pending,
                    )),
                }),
            })),
            "message_update",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::MessageEnd {
                message: assistant_message(vec![text_content("x")], StopReason::Stop),
            })),
            "message_end",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::ToolExecutionStart {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                args: serde_json::json!({}),

                parent_tool_call_id: None,
            })),
            "tool_execution_start",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::ToolExecutionUpdate {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                args: serde_json::json!({}),
                partial_result: serde_json::json!({}),

                parent_tool_call_id: None,
            })),
            "tool_execution_update",
        ),
        (
            AgentSessionEvent::Agent(Box::new(AgentEvent::ToolExecutionEnd {
                tool_call_id: "c1".to_string(),
                tool_name: "read".to_string(),
                result: serde_json::json!({}),
                is_error: false,
                duration_ms: Some(12),

                parent_tool_call_id: None,
            })),
            "tool_execution_end",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::QueueUpdate {
                steering: Vec::new(),
                follow_up: Vec::new(),
            }),
            "queue_update",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::EntryAppended {
                entry: Box::new(SessionEntry::Label(rpi_agent_entry())),
            }),
            "entry_appended",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::SessionInfoChanged { name: None }),
            "session_info_changed",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::ThinkingLevelChanged {
                level: ThinkingLevel::Low,
            }),
            "thinking_level_changed",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::BashExecutionUpdate {
                id: None,
                delta: String::new(),
            }),
            "bash_execution_update",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::ExtensionError {
                extension_path: String::new(),
                event: String::new(),
                error: String::new(),
            }),
            "extension_error",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::AgentSettled { aborted: true }),
            "agent_settled",
        ),
        (
            AgentSessionEvent::Compaction(Box::new(CompactionEvent::CompactionStart {
                reason: CompactionReason::Threshold,
            })),
            "compaction_start",
        ),
        (
            AgentSessionEvent::Compaction(Box::new(CompactionEvent::CompactionEnd {
                reason: CompactionReason::Threshold,
                result: None,
                aborted: false,
                will_retry: false,
                error_message: None,
            })),
            "compaction_end",
        ),
        (
            AgentSessionEvent::Compaction(Box::new(CompactionEvent::SummarizationRetryScheduled {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 500,
                error_message: String::new(),
            })),
            "summarization_retry_scheduled",
        ),
        (
            AgentSessionEvent::Compaction(Box::new(
                CompactionEvent::SummarizationRetryAttemptStart {
                    source: RetrySource::Compaction {
                        reason: CompactionReason::Threshold,
                    },
                },
            )),
            "summarization_retry_attempt_start",
        ),
        (
            AgentSessionEvent::Compaction(Box::new(CompactionEvent::SummarizationRetryFinished)),
            "summarization_retry_finished",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::AutoRetryStart {
                attempt: 1,
                max_attempts: 3,
                delay_ms: 500,
                error_message: String::new(),
            }),
            "auto_retry_start",
        ),
        (
            AgentSessionEvent::Session(SessionEvent::AutoRetryEnd {
                success: true,
                attempt: 1,
                final_error: None,
            }),
            "auto_retry_end",
        ),
    ];
    assert_eq!(
        events.len(),
        24,
        "all 24 AgentSessionEvent variants covered"
    );
    for (event, expected) in events {
        let command = UiCommand::from(event);
        assert_eq!(
            command_name(&command),
            expected,
            "variant {expected} mapped incorrectly"
        );
    }
}

fn rpi_agent_entry() -> rpi_agent::session::LabelEntry {
    rpi_agent::session::LabelEntry {
        id: "l1".to_string(),
        parent_id: None,
        timestamp: "2026-01-01T00:00:00.000Z".to_string(),
        target_id: "t1".to_string(),
        label: Some("x".to_string()),
    }
}

// ---------------------------------------------------------------------
// Streaming message lifecycle
// ---------------------------------------------------------------------

#[tokio::test]
async fn message_start_creates_streaming_component() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("hi")],
        StopReason::Pending,
    )));
    ui.drain_events();
    assert_eq!(chat_children(ui), 1);
    let streaming = lock(&ui.streaming);
    assert!(streaming.is_some(), "streaming component tracked");
    let track = streaming.as_ref().unwrap();
    let rendered = lock(&track.handle).render(60);
    assert!(rendered.join("\n").contains("hi"));
}

/// Port of the upstream regression
/// `8611-thinking-toggle-pending-bash-output.test.ts` (b07e17faa):
/// toggling thinking visibility updates assistant messages in place —
/// a running Bash tool's partial output stays in the chat and the
/// component stays mounted.
#[tokio::test]
async fn thinking_toggle_preserves_pending_bash_output() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;

    let mut component = ui.new_tool_execution_component(
        "bash",
        "tool-8611",
        &serde_json::json!({"command": "echo first; sleep 10"}),
    );
    component.mark_execution_started();
    component.update_result(
        ToolResultState {
            content: vec![ToolResultContentLoose::text("first")],
            is_error: false,
            details: None,
            duration_ms: None,
        },
        true,
    );
    let component = Arc::new(Mutex::new(component));
    ui.add_chat_child(Box::new(SharedChild(Arc::clone(&component))));

    let render_chat = || lock(&ui.chat_container).render(120).join("\n");
    assert!(render_chat().contains("first"), "partial output visible");

    ui.toggle_thinking_block_visibility();

    // `settingsManager.setHideThinkingBlock(true)` persisted.
    assert!(session.settings_manager(|s| s.get_hide_thinking_block()));
    // The component is still mounted with its partial output (no
    // clear+rebuild) — the status line ("Thinking blocks: hidden") adds
    // its spacer/text pair on top.
    let still_mounted = lock(&ui.chat_container)
        .children
        .iter()
        .any(|child| child.render(120).join("\n").contains("first"));
    assert!(still_mounted, "tool component still mounted");
    let rendered = render_chat();
    assert!(rendered.contains("first"), "partial output preserved");
    assert!(rendered.contains("Thinking blocks: hidden"));
}

#[tokio::test]
async fn message_update_adds_tool_component_once_and_updates_args() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("hi")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![text_content("hi"), tool_call_content("call_1", "read")],
        StopReason::Pending,
    )));
    ui.drain_events();
    assert_eq!(chat_children(ui), 2, "streaming + tool component");
    assert!(lock(&ui.pending_tools).contains_key("call_1"));

    // A second update with the same call id reuses the component (no new
    // chat child).
    let mut args = serde_json::Map::new();
    args.insert("path".to_string(), serde_json::json!("a.txt"));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![
            text_content("hi"),
            AssistantContent::ToolCall(rpi_ai::types::ToolCall {
                id: "call_1".to_string(),
                name: "read".to_string(),
                arguments: args.clone(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            }),
        ],
        StopReason::Pending,
    )));
    ui.drain_events();
    assert_eq!(chat_children(ui), 2, "no duplicate tool component");
    // Args updated on the existing component (rendered args include the
    // new path after expansion).
    let tool = lock(&ui.pending_tools).get("call_1").unwrap().clone();
    lock(&tool).set_expanded(true);
    let rendered = lock(&tool).render(60).join("\n");
    assert!(rendered.contains("a.txt"), "args updated: {rendered}");
}

#[tokio::test]
async fn v1306_drain_folds_consecutive_message_updates_to_last() {
    // FR-A: K consecutive MessageUpdates in one drain fold to the LAST —
    // only it is processed (renders the final accumulated message; the
    // intermediates' tool components never get created, proof they were
    // folded rather than merely skipped by a fingerprint).
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let mk = |text: &str, tool_id: &str| {
        assistant_partial(
            vec![text_content(text), tool_call_content(tool_id, "read")],
            StopReason::Pending,
        )
    };
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    // Three updates in the SAME drain: only the last survives.
    ui.push(UiCommand::MessageUpdate(mk("alpha", "call_a")));
    ui.push(UiCommand::MessageUpdate(mk("beta", "call_b")));
    ui.push(UiCommand::MessageUpdate(mk("gamma", "call_c")));
    ui.drain_events();

    // Streaming + ONLY the last update's tool component (fold dropped
    // `call_a`/`call_b` entirely — a per-update pipeline would have 3).
    assert_eq!(chat_children(ui), 2, "folded to the final update");
    assert!(lock(&ui.pending_tools).contains_key("call_c"));
    assert!(!lock(&ui.pending_tools).contains_key("call_a"));
    assert!(!lock(&ui.pending_tools).contains_key("call_b"));
    // The rendered streaming text is the LAST update's.
    let streamed = lock(&ui.streaming);
    let rendered = lock(&streamed.as_ref().unwrap().handle)
        .render(100)
        .join("\n");
    assert!(rendered.contains("gamma"), "{rendered}");
    assert!(!rendered.contains("alpha"), "{rendered}");
}

/// V13-06 §3.4/§4 (M6 follow-up): the promised synthetic-stream
/// integration anchor. 500 accumulating text deltas go through the
/// REAL queue/drain pipeline in two modes:
/// - FOLDED (streaming fast path): all deltas land in one drain — the
///   queue fold collapses the run to ONE `update_content` rebuild, so
///   intermediate rebuilds are capped by the drain cadence (frame-rate
///   cap, D-091), not by the delta count;
/// - UNFOLDED (pre-V13-06 processing shape): drain after every push —
///   one rebuild per delta (~500).
/// Both modes' FINAL rendered frame must be line-identical: folding
/// changes how many intermediate frames are built, never the last one.
#[tokio::test]
async fn m6_synthetic_500_delta_stream_fold_count_and_final_frame_parity() {
    use crate::modes::interactive::components::assistant_message::rebuild_counter;

    const DELTAS: usize = 500;
    let delta_message = |i: usize| {
        assistant_partial(
            vec![text_content(&format!("delta-{i:03}"))],
            StopReason::Pending,
        )
    };

    // -- FOLDED: one drain after the whole run -------------------------
    let (mut mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    for i in 0..DELTAS {
        ui.push(UiCommand::MessageUpdate(delta_message(i)));
    }
    rebuild_counter::reset();
    ui.drain_events();
    let folded_rebuilds = rebuild_counter::get();
    let folded_frame = {
        let streaming = lock(&ui.streaming);

        lock(&streaming.as_ref().unwrap().handle)
            .render(100)
            .to_vec()
    };
    assert_eq!(
        folded_rebuilds, 2,
        "one drain = MessageStart rebuild + exactly ONE folded-update rebuild"
    );
    mode.shutdown().await;

    // -- UNFOLDED: drain after every push (the pre-fold shape) ---------
    let (mut mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    ui.drain_events();
    rebuild_counter::reset();
    for i in 0..DELTAS {
        ui.push(UiCommand::MessageUpdate(delta_message(i)));
        ui.drain_events();
    }
    let unfolded_rebuilds = rebuild_counter::get();
    let unfolded_frame = {
        let streaming = lock(&ui.streaming);

        lock(&streaming.as_ref().unwrap().handle)
            .render(100)
            .to_vec()
    };
    assert_eq!(
        unfolded_rebuilds, DELTAS,
        "drain-per-delta rebuilds once per delta (the fold's whole point)"
    );
    mode.shutdown().await;

    // Final-frame parity: identical last message → identical lines.
    assert_eq!(
        folded_frame, unfolded_frame,
        "folding must never change the final frame"
    );
    assert!(
        folded_frame.iter().any(|l| l.contains("delta-499")),
        "final frame shows the last delta: {folded_frame:?}"
    );
}

#[tokio::test]
async fn v1306_drain_folds_segment_by_other_commands() {
    // FR-A R1: a different command kind breaks the run — each segment
    // folds independently and all event kinds stay processed in order.
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let mk = |tool_id: &str| {
        assistant_partial(
            vec![text_content("seg"), tool_call_content(tool_id, "read")],
            StopReason::Pending,
        )
    };
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(mk("call_1")));
    ui.push(UiCommand::MessageUpdate(mk("call_1"))); // second same-id (fold within segment)
    ui.push(UiCommand::TurnStart); // no-op command breaks the run
    ui.push(UiCommand::MessageUpdate(mk("call_2")));
    ui.push(UiCommand::MessageUpdate(mk("call_2"))); // fold within second segment
    ui.drain_events();

    // Both segments' last updates were processed → BOTH tool components
    // exist (a fold-all implementation would lose call_1).
    assert!(lock(&ui.pending_tools).contains_key("call_1"));
    assert!(lock(&ui.pending_tools).contains_key("call_2"));
    assert_eq!(chat_children(ui), 3, "streaming + call_1 + call_2");
}

#[tokio::test]
async fn v1306_drain_keeps_update_before_message_end_and_empty_single_noop() {
    // FR-A R2/R4: MessageEnd is never folded with the update before it;
    // the last update is processed first, then the end. Empty / single
    // drains are no-ops.
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![text_content("final text")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageEnd(assistant_message(
        vec![text_content("final text")],
        StopReason::Stop,
    )));
    ui.drain_events();
    // MessageEnd consumed the streaming track (taken) → folding must not
    // have eaten either command.
    assert!(lock(&ui.streaming).is_none(), "MessageEnd still processed");
    // The component in chat now holds the final content.
    let lines = chat_children(ui);
    assert!(lines >= 1, "chat has the streamed message");

    // Empty and single drains don't regress.
    ui.drain_events();
    ui.push(UiCommand::AgentStart);
    ui.drain_events();
}

/// rpi#78 A4/0.5: the drain slice budget stops at a deferrable command and
/// re-queues the tail in order — structural commands are never dropped and
/// a later drain still sees the original sequence.
#[tokio::test]
async fn drain_budget_defers_foldable_commands_in_order() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    let mk = |id: &str| {
        UiCommand::MessageUpdate(assistant_partial(
            vec![AssistantContent::ToolCall(rpi_ai::types::ToolCall {
                id: id.to_owned(),
                name: "write".to_owned(),
                arguments: serde_json::Map::new(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            })],
            StopReason::Pending,
        ))
    };
    ui.push(mk("call_1"));
    ui.push(UiCommand::ToolExecutionStart {
        tool_call_id: "call_1".to_owned(),
        tool_name: "write".to_owned(),
        args: serde_json::json!({"path": "a.txt", "content": "x"}),
    });
    ui.push(mk("call_1"));

    // Zero budget: the structural MessageStart still runs, the FIRST
    // deferrable command stops the slice.
    ui.drain_events_with_budget(Duration::ZERO);
    assert_eq!(chat_children(ui), 1, "only the streaming message started");
    assert!(
        lock(&ui.pending_tools).is_empty(),
        "ToolExecutionStart was deferred"
    );
    assert_eq!(lock(&ui.event_queue).len(), 3, "tail re-queued in order");

    // A draining budget processes the tail.
    ui.drain_events_with_budget(Duration::from_secs(30));
    assert!(lock(&ui.pending_tools).contains_key("call_1"));
    assert_eq!(lock(&ui.event_queue).len(), 0);
}

/// Async edit completion must enqueue a driver-side rebuild. A plain
/// `render()` before the drain still shows the pending component; only the
/// queued refresh applies the worker result (rpi#78 review).
#[tokio::test]
async fn edit_preview_completion_rebuilds_the_mounted_tool_on_drain() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let tmp = TempDir::new();
    let path = tmp.path().join("src.txt");
    std::fs::write(&path, "Hello, world!").unwrap();
    let args = serde_json::json!({
        "path": path.to_string_lossy(),
        "edits": [{"oldText": "world", "newText": "testing"}],
    });
    let call = AssistantContent::ToolCall(rpi_ai::types::ToolCall {
        id: "edit-1".to_owned(),
        name: "edit".to_owned(),
        arguments: args.as_object().expect("args object").clone(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    });
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("start")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![call.clone()],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageEnd(assistant_message(
        vec![call],
        StopReason::Stop,
    )));
    ui.drain_events_with_budget(Duration::from_secs(30));
    let component = Arc::clone(lock(&ui.pending_tools).get("edit-1").expect("edit tool"));
    let rendered = lock(&component).render(80).join("\n");
    let rendered = rpi_test_support::vt::strip_ansi(&rendered);
    assert!(!rendered.contains("Hello, testing!"), "{rendered}");

    // The old implementation only requested a frame, leaving this queue
    // empty forever. A redraw alone must not apply the outcome.
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&ui.event_queue).is_empty() {
        assert!(
            Instant::now() < deadline,
            "preview completion was not queued"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let before_drain = lock(&component).render(80).join("\n");
    assert!(!rpi_test_support::vt::strip_ansi(&before_drain).contains("Hello, testing!"));
    ui.drain_events_with_budget(Duration::from_secs(30));
    let after_drain = lock(&component).render(80).join("\n");
    let after_drain = rpi_test_support::vt::strip_ansi(&after_drain);
    assert!(after_drain.contains("+1 Hello, testing!"), "{after_drain}");
}

/// rpi#78 A4: a `message_update` that does not change a tool call's
/// arguments must not rebuild the tool component tree.
#[tokio::test]
async fn unchanged_tool_args_skip_the_component_rebuild() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let args = serde_json::json!({"path": "a.txt", "content": "x"});
    ui.push(UiCommand::ToolExecutionStart {
        tool_call_id: "call_1".to_owned(),
        tool_name: "write".to_owned(),
        args: args.clone(),
    });
    ui.drain_events();
    let component = Arc::clone(lock(&ui.pending_tools).get("call_1").expect("pending tool"));
    let before = lock(&component).render(80);
    let map = args.as_object().expect("object args").clone();
    assert!(
        !lock(&component).update_args_if_changed(&map),
        "identical args must not rebuild"
    );
    assert_eq!(lock(&component).render(80), before);
    let mut changed = map.clone();
    changed.insert("content".to_owned(), serde_json::json!("y"));
    assert!(
        lock(&component).update_args_if_changed(&changed),
        "changed args rebuild"
    );
}

#[tokio::test]
async fn set_tools_expanded_reaches_displayed_chat_tool_after_pending_cleared() {
    // T17 regression: `setToolsExpanded` iterates the loaded-resources + chat
    // containers (interactive-mode.ts:4033-4048), not pending_tools — after tool
    // execution ends, `pending_tools` has already been cleared by
    // `tool_execution_end`/`agent_end`; iterating only the pending map would break
    // ctrl+o for already-shown components, and leftover flags would pollute
    // components created later (write is not collapsed).
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let content = (1..=15)
        .map(|i| format!("l{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("hi")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![
            text_content("hi"),
            AssistantContent::ToolCall(rpi_ai::types::ToolCall {
                id: "call_1".to_string(),
                name: "write".to_string(),
                arguments: serde_json::json!({
                    "path": "a.txt",
                    "content": content,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            }),
        ],
        StopReason::Pending,
    )));
    ui.drain_events();
    let tool = lock(&ui.pending_tools).get("call_1").unwrap().clone();

    // Collapsed by default (10-line clamp + expand hint).
    let collapsed = lock(&tool).render(80).join("\n");
    assert!(collapsed.contains("(5 more lines, 15 total,"));
    assert!(!collapsed.contains("l15"));

    // `agent_end` clears the pending map; the component stays displayed.
    lock(&ui.pending_tools).clear();
    ui.set_tools_expanded(true);

    // The displayed chat component expanded despite the cleared map.
    let expanded = lock(&tool).render(80).join("\n");
    assert!(expanded.contains("l15"), "expanded: {expanded}");
    assert!(!expanded.contains("more lines"));
    assert!(*lock(&ui.tool_output_expanded));

    // And collapses back.
    ui.set_tools_expanded(false);
    let collapsed_again = lock(&tool).render(80).join("\n");
    assert!(collapsed_again.contains("(5 more lines, 15 total,"));
    assert!(!collapsed_again.contains("l15"));
}

#[tokio::test]
async fn message_end_aborted_marks_tools_as_error() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("hi")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageUpdate(assistant_partial(
        vec![text_content("hi"), tool_call_content("call_1", "read")],
        StopReason::Pending,
    )));
    ui.push(UiCommand::MessageEnd(assistant_message(
        vec![text_content("hi"), tool_call_content("call_1", "read")],
        StopReason::Aborted,
    )));
    ui.drain_events();
    // Streaming cleared; pending tools flushed with the error result.
    assert!(lock(&ui.streaming).is_none());
    assert!(lock(&ui.pending_tools).is_empty());
    // The tool component shows the abort error text.
    let rendered = lock(&ui.chat_container)
        .children
        .last()
        .unwrap()
        .render(60)
        .join("\n");
    assert!(
        rendered.contains("Operation aborted"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn agent_end_removes_stray_streaming_component() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("hi")],
        StopReason::Pending,
    )));
    ui.drain_events();
    assert_eq!(chat_children(ui), 1);
    // agent_end without message_end: safety-net removal
    // (interactive-mode.ts:3055-3059).
    ui.push(UiCommand::AgentEnd);
    ui.drain_events();
    assert_eq!(chat_children(ui), 0);
    assert!(lock(&ui.streaming).is_none());
}

#[tokio::test]
async fn agent_start_shows_working_status_and_progress() {
    let (mode, terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::AgentStart);
    ui.drain_events();
    assert!(matches!(*lock(&ui.status), ActiveStatus::Working { .. }));
    // showTerminalProgress is off by default; the status indicator is
    // the observable part.
    ui.push(UiCommand::AgentEnd);
    ui.drain_events();
    assert!(matches!(*lock(&ui.status), ActiveStatus::Idle));
    let _ = terminal;
}

/// Port of "routes every status through the editor opt-in" + "does not
/// reserve separate status height for an embedded <kind> indicator"
/// (interactive-tui.test.ts @ c1d4c8011): every indicator kind —
/// working, compaction (manual/threshold/overflow), branch summary,
/// retry — embeds into the default editor's top border (the mode's only
/// editor always opts in) and renders nothing in the standalone status
/// row; clearing any kind also clears the editor slot.
#[tokio::test]
async fn routes_every_status_kind_through_the_editor_border() {
    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let theme = Arc::clone(&lock(&ui.theme));
    let render_handle = ui.render_handle.clone();

    let compaction = |reason: CompactionStatusReason| ActiveStatus::Compaction {
        indicator: Arc::new(Mutex::new(CompactionStatusIndicator::new(
            render_handle.clone(),
            reason,
            Arc::clone(&theme),
        ))),
        embedded: false,
    };
    let indicators = || {
        vec![
            (
                StatusIndicatorKind::Compaction,
                "Auto-compacting...",
                compaction(CompactionStatusReason::Threshold),
            ),
            (
                StatusIndicatorKind::Compaction,
                "Compacting context...",
                compaction(CompactionStatusReason::Manual),
            ),
            (
                StatusIndicatorKind::Compaction,
                "Context overflow detected, Auto-compacting...",
                compaction(CompactionStatusReason::Overflow),
            ),
            (
                StatusIndicatorKind::BranchSummary,
                "Summarizing branch...",
                ActiveStatus::BranchSummary {
                    indicator: Arc::new(Mutex::new(BranchSummaryStatusIndicator::new(
                        render_handle.clone(),
                        Arc::clone(&theme),
                    ))),
                    embedded: false,
                },
            ),
            (
                StatusIndicatorKind::Retry,
                "Retrying (1/3) in 10s...",
                ActiveStatus::Retry {
                    indicator: Arc::new(Mutex::new(RetryStatusIndicator::new(
                        render_handle.clone(),
                        1,
                        3,
                        10_000,
                        Arc::clone(&theme),
                    ))),
                    embedded: false,
                },
            ),
        ]
    };

    for (kind, label, indicator) in indicators() {
        ui.show_status_indicator(indicator);
        // Embedded: the mode's only editor opts in, so every kind lands
        // in the border and the status row renders nothing.
        let embedded = match &*lock(&ui.status) {
            ActiveStatus::Working { embedded, .. }
            | ActiveStatus::Retry { embedded, .. }
            | ActiveStatus::Compaction { embedded, .. }
            | ActiveStatus::BranchSummary { embedded, .. } => *embedded,
            ActiveStatus::Idle => panic!("indicator not shown"),
        };
        assert!(embedded, "{kind:?} must embed in the editor border");
        assert!(Component::render(&*lock(&ui.status), 60).is_empty());
        let region = CustomEditorRegion::new(Arc::clone(&ui.editor));
        let border = strip_ansi(&Component::render(&region, 100)[0]);
        assert!(border.contains(label), "{kind:?} border: {border:?}");

        // Clearing the kind disposes it and restores the plain border.
        ui.clear_status_indicator(Some(kind));
        assert!(matches!(*lock(&ui.status), ActiveStatus::Idle));
        let plain = strip_ansi(&Component::render(&region, 100)[0]);
        assert_eq!(plain, "─".repeat(100), "border must reset for {kind:?}");
    }
}

/// 1d9787c11 port: the working indicator embeds in the default editor's
/// top border ("Working" label, thinking-level border color) and the
/// status row renders nothing while embedded.
#[tokio::test]
async fn working_indicator_embeds_in_editor_border() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::AgentStart);
    ui.drain_events();

    let status = lock(&ui.status);
    match &*status {
        ActiveStatus::Working { embedded, .. } => {
            assert!(embedded, "default editor embeds the working status");
        }
        _ => panic!("expected working status"),
    }
    drop(status);
    // The status row renders nothing while embedded (the editor border
    // hosts the spinner).
    assert!(Component::render(&*lock(&ui.status), 40).is_empty());
    // The editor top border carries the spinner and the "Working" label
    // (default message, interactive-mode.ts:411 @ 9841914). Rendered
    // through the mounted editor region, like the TUI does.
    let border = |width: usize| {
        let region = lock(&ui.editor_region);
        let lines = (**region).render(width);
        lines.first().cloned().unwrap_or_default()
    };
    let top = border(20);
    assert!(top.contains("⠋"), "spinner in border: {top:?}");
    assert!(top.contains("Working"), "label in border: {top:?}");

    ui.push(UiCommand::AgentEnd);
    ui.drain_events();
    // Cleared: the editor slot is empty again.
    assert!(matches!(*lock(&ui.status), ActiveStatus::Idle));
    assert!(!border(20).contains("Working"));
}

// ---------------------------------------------------------------------
// Tool execution events
// ---------------------------------------------------------------------

#[tokio::test]
async fn tool_execution_start_update_end_lifecycle() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::ToolExecutionStart {
        tool_call_id: "call_1".to_string(),
        // No built-in render definition (T17) → the fallback path keeps
        // the partial/final result text visible.
        tool_name: "custom-tool".to_string(),
        args: serde_json::json!({ "path": "a.txt" }),
    });
    ui.drain_events();
    assert_eq!(chat_children(ui), 1);
    assert!(lock(&ui.pending_tools).contains_key("call_1"));

    ui.push(UiCommand::ToolExecutionUpdate {
        tool_call_id: "call_1".to_string(),
        partial_result: serde_json::json!({
            "content": [{ "type": "text", "text": "partial" }]
        }),
    });
    ui.drain_events();
    let rendered = lock(&ui.chat_container)
        .children
        .last()
        .unwrap()
        .render(60)
        .join("\n");
    assert!(rendered.contains("partial"), "rendered: {rendered}");

    ui.push(UiCommand::ToolExecutionEnd {
        tool_call_id: "call_1".to_string(),
        result: serde_json::json!({
            "content": [{ "type": "text", "text": "file contents" }]
        }),
        is_error: false,
        duration_ms: None,
    });
    ui.drain_events();
    assert!(!lock(&ui.pending_tools).contains_key("call_1"));
    let rendered = lock(&ui.chat_container)
        .children
        .last()
        .unwrap()
        .render(60)
        .join("\n");
    assert!(rendered.contains("file contents"), "rendered: {rendered}");
}

// ---------------------------------------------------------------------
// Compaction / retry escape-handler swaps
// ---------------------------------------------------------------------

#[tokio::test]
async fn compaction_swaps_and_restores_escape_handler() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let marker = Arc::new(AtomicBool::new(false));
    let sentinel = marker.clone();
    lock(&ui.editor).on_escape = Some(Box::new(move || {
        sentinel.store(true, AtomicOrdering::SeqCst);
    }));

    ui.push(UiCommand::CompactionStart(CompactionReason::Threshold));
    ui.drain_events();
    assert!(
        matches!(*lock(&ui.status), ActiveStatus::Compaction { .. }),
        "compaction status shown"
    );
    assert!(lock(&ui.auto_compaction_escape_handler).is_some());
    // The swap handler aborts the compaction instead of the sentinel.
    lock(&ui.editor).on_escape.as_mut().expect("swap handler")();
    assert!(!marker.load(AtomicOrdering::SeqCst));

    ui.push(UiCommand::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: None,
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    ui.drain_events();
    assert!(lock(&ui.auto_compaction_escape_handler).is_none());
    lock(&ui.editor)
        .on_escape
        .as_mut()
        .expect("restored handler")();
    assert!(marker.load(AtomicOrdering::SeqCst), "sentinel restored");
    assert!(matches!(*lock(&ui.status), ActiveStatus::Idle));
    // The run loop was signalled to flush the compaction queue.
    assert_eq!(mode.flush_rx.borrow().generation, 1, "flush signal sent");
    assert!(
        !mode.flush_rx.borrow().will_retry,
        "no retry pending: will_retry false"
    );
}

#[tokio::test]
async fn new_version_available_renders_update_notification() {
    // `showNewVersionNotification` (interactive-mode.ts:3885-3912) via
    // the drain: bordered block, version line, note, changelog link.
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let before = chat_children(ui);
    ui.push(UiCommand::NewVersionAvailable(
        crate::core::version_check::LatestRpiRelease {
            version: "99.0.0".to_string(),
            package_name: None,
            note: Some("**breaking** changes".to_string()),
        },
    ));
    ui.drain_events();
    // Spacer + border + heading + note spacer + note + spacer +
    // changelog + border.
    assert_eq!(chat_children(ui) - before, 8);
    let rendered = lock(&ui.chat_container).render(80).join("\n");
    assert!(
        rendered.contains("Update Available"),
        "rendered: {rendered}"
    );
    // V18-12 FR-A: current → target + channel, then the action. The
    // muted/accent split puts an ANSI boundary between them.
    assert!(
        rendered.contains(&format!("rpi {VERSION} → 99.0.0")),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("stable"), "rendered: {rendered}");
    assert!(
        rendered.contains("Run rpi update --self"),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("rpi update"), "rendered: {rendered}");
    assert!(rendered.contains("breaking"), "rendered: {rendered}");
    assert!(
        rendered.contains("https://revpi.dev/changelog"),
        "rendered: {rendered}"
    );
}

/// V14-19（rpi 自有，R6.4.1）：预发布版本的横幅标注 pre-release，
/// 动作指引换 `rpi update --rc`（RC 端点候选只有经 `--rc` 才能拉到）；
/// stable 版本文案见上一个测试（零回归钉死）。
#[tokio::test]
async fn pre_release_version_banner_labels_channel_and_action() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::NewVersionAvailable(
        crate::core::version_check::LatestRpiRelease {
            version: "99.1.0-rc.2".to_string(),
            package_name: None,
            note: None,
        },
    ));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(80).join("\n");
    assert!(
        rendered.contains(&format!("rpi {VERSION} → 99.1.0-rc.2")),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("pre-release (RC)"),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("Run rpi update --rc"),
        "rendered: {rendered}"
    );
    // The stable action is not present (avoid mixing the two lines).
    assert!(!rendered.contains("--self"), "rendered: {rendered}");
}

#[tokio::test]
async fn package_update_notifications_use_channel_specific_commands() {
    for (channel, expected_command) in [
        (
            crate::core::version_check::UpdateChannel::Stable,
            "rpi update --extensions",
        ),
        (
            crate::core::version_check::UpdateChannel::PreRelease,
            "rpi update --extensions --rc",
        ),
    ] {
        let (mode, _terminal, _session) = mode_harness().await;
        let ui = &mode.ui_state;
        let before = chat_children(ui);
        ui.push(UiCommand::PackageUpdateCheckCompleted {
            packages: vec!["rpi-statusline".to_string(), "rpi-subagents".to_string()],
            channel,
        });
        ui.drain_events();
        assert_eq!(chat_children(ui) - before, 4);
        let rendered = lock(&ui.chat_container).render(100).join("\n");
        assert!(rendered.contains("Package Updates Available"), "{rendered}");
        assert!(rendered.contains(expected_command), "{rendered}");
        assert!(rendered.contains("- rpi-statusline"), "{rendered}");
        assert!(rendered.contains("- rpi-subagents"), "{rendered}");
        if channel == crate::core::version_check::UpdateChannel::Stable {
            assert!(!rendered.contains("--rc"), "{rendered}");
        }
    }
}

#[tokio::test]
async fn startup_package_check_queues_updates_for_the_running_channel() {
    let (mode, _terminal, _session) = mode_harness().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let checker_observed = Arc::clone(&observed);
    mode.ui_state
        .set_package_update_checker(Arc::new(move |channel| {
            lock(&checker_observed).push(channel);
            vec!["rpi-statusline".to_string()]
        }));

    mode.start_package_update_check();
    let before = chat_children(&mode.ui_state);
    for _ in 0..100 {
        mode.ui_state.drain_events();
        if chat_children(&mode.ui_state) > before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let running_channel = crate::core::version_check::channel_of_version(VERSION);
    assert_eq!(*lock(&observed), vec![running_channel]);
    let rendered = lock(&mode.ui_state.chat_container).render(100).join("\n");
    assert!(rendered.contains("Package Updates Available"), "{rendered}");
    assert!(rendered.contains("- rpi-statusline"), "{rendered}");
    match running_channel {
        crate::core::version_check::UpdateChannel::Stable => {
            assert!(rendered.contains("rpi update --extensions"), "{rendered}");
            assert!(!rendered.contains("--rc"), "{rendered}");
        }
        crate::core::version_check::UpdateChannel::PreRelease => {
            assert!(
                rendered.contains("rpi update --extensions --rc"),
                "{rendered}"
            );
        }
    }
}

#[tokio::test]
async fn new_version_available_without_note_skips_markdown() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let before = chat_children(ui);
    ui.push(UiCommand::NewVersionAvailable(
        crate::core::version_check::LatestRpiRelease {
            version: "99.0.0".to_string(),
            package_name: None,
            note: None,
        },
    ));
    ui.drain_events();
    // Spacer + border + heading + changelog + border.
    assert_eq!(chat_children(ui) - before, 5);
}

#[tokio::test]
async fn new_version_note_is_capped_to_three_items() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::NewVersionAvailable(
        crate::core::version_check::LatestRpiRelease {
            version: "99.0.0".to_string(),
            package_name: None,
            note: Some("- first\n- second\n- third\n- fourth\n- fifth".to_string()),
        },
    ));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(rendered.contains("first"), "rendered: {rendered}");
    assert!(rendered.contains("third"), "rendered: {rendered}");
    assert!(!rendered.contains("fourth"), "rendered: {rendered}");
    assert!(
        rendered.contains("and 2 more in the changelog"),
        "rendered: {rendered}"
    );
}

#[test]
fn truncate_update_note_handles_numbered_items_and_plain_notes() {
    let numbered = "**Highlights**\n1. one\n2. two\n3. three\n4. four";
    let trimmed = InteractiveUi::truncate_update_note(numbered, 3);
    assert!(trimmed.contains("three"), "{trimmed}");
    assert!(!trimmed.contains("four"), "{trimmed}");
    assert!(trimmed.contains("and 1 more"), "{trimmed}");
    assert_eq!(
        InteractiveUi::truncate_update_note("plain note", 3),
        "plain note"
    );
}

/// V14-01 FR-G (836aee6d3): compaction / branch-summary usage renders
/// as a transcript cost notice behind the `showCacheMissNotices` gate.
#[tokio::test]
async fn compaction_cost_notices_render_behind_setting_gate() {
    let usage = serde_json::from_value::<rpi_ai::types::Usage>(serde_json::json!({
            "input": 10, "output": 20, "cacheRead": 30, "cacheWrite": 40,
            "totalTokens": 100,
            "cost": { "input": 0.01, "output": 0.02, "cacheRead": 0.03, "cacheWrite": 0.065, "total": 0.125 }
        }))
        .expect("usage");

    // Enabled: both the live compaction_end notice and the persisted
    // branch-summary entry notice render.
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session().settings_manager(|settings| {
        settings.set_notice(
            crate::core::settings_manager::NoticeKey::CompactionCosts,
            true,
        )
    });
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let user_id = manager
            .append_message(user_message("before compaction"))
            .expect("append user");
        manager
            .append_compaction(
                "compacted history",
                Some("kept-id"),
                1234,
                None,
                None,
                Some(usage.clone()),
            )
            .expect("append compaction");
        manager
            .branch_with_summary(
                Some(&user_id),
                "branch summary text",
                None,
                None,
                Some(usage.clone()),
            )
            .expect("append branch summary");
    }
    *lock(&ui.tool_output_expanded) = true;
    ui.push(UiCommand::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: Some(Box::new(rpi_agent::compaction::CompactionResult {
            summary: "summarized".to_string(),
            first_kept_entry_id: "x".to_string(),
            tokens_before: 1234,
            estimated_tokens_after: None,
            usage: Some(usage.clone()),
            details: None,
        })),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(120).join("\n");
    // formatTokens(100) = "100"; cost 0.125 → "(~$0.13)".
    let plain = rpi_test_support::vt::strip_ansi(&rendered);
    assert!(
        plain.contains("Compaction: 100 tokens billed"),
        "live compaction notice missing: {plain}"
    );
    assert!(
        plain.contains("Branch summary: 100 tokens billed"),
        "persisted branch-summary notice missing: {plain}"
    );
    assert!(
        plain.contains("branch summary text"),
        "summary body: {plain}"
    );

    // Disabled: the notice never renders.
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("before compaction"))
            .expect("append user");
        manager
            .append_compaction(
                "compacted history",
                Some("kept-id"),
                1234,
                None,
                None,
                Some(usage.clone()),
            )
            .expect("append compaction");
    }
    *lock(&ui.tool_output_expanded) = true;
    ui.push(UiCommand::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: Some(Box::new(rpi_agent::compaction::CompactionResult {
            summary: "summarized".to_string(),
            first_kept_entry_id: "x".to_string(),
            tokens_before: 1234,
            estimated_tokens_after: None,
            usage: Some(usage),
            details: None,
        })),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(120).join("\n");
    assert!(
        !rendered.contains("tokens billed"),
        "notice must not render when the setting is off: {rendered}"
    );
}

#[tokio::test]
async fn compaction_end_with_result_rebuilds_chat() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    // Seed entries so the rebuild has something to render.
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("before compaction"))
            .expect("append");
    }
    // Expanded state shows the summary body (collapsed hides it).
    *lock(&ui.tool_output_expanded) = true;
    ui.push(UiCommand::CompactionEnd {
        reason: CompactionReason::Threshold,
        result: Some(Box::new(rpi_agent::compaction::CompactionResult {
            summary: "summarized".to_string(),
            first_kept_entry_id: "x".to_string(),
            tokens_before: 1234,
            estimated_tokens_after: None,
            usage: None,
            details: None,
        })),
        aborted: false,
        will_retry: false,
        error_message: None,
    });
    ui.drain_events();
    // Rebuilt chat: user message + spacer + compaction summary.
    assert!(chat_children(ui) >= 3, "children: {}", chat_children(ui));
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("summarized"), "rendered: {rendered}");
}

#[tokio::test]
async fn auto_retry_swaps_and_restores_escape_handler() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let marker = Arc::new(AtomicBool::new(false));
    let sentinel = marker.clone();
    lock(&ui.editor).on_escape = Some(Box::new(move || {
        sentinel.store(true, AtomicOrdering::SeqCst);
    }));
    ui.push(UiCommand::AutoRetryStart {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 1000,
        error_message: "boom".to_string(),
    });
    ui.drain_events();
    assert!(matches!(*lock(&ui.status), ActiveStatus::Retry { .. }));
    assert!(lock(&ui.retry_escape_handler).is_some());

    ui.push(UiCommand::AutoRetryEnd {
        success: false,
        attempt: 3,
        final_error: Some("still broken".to_string()),
    });
    ui.drain_events();
    assert!(lock(&ui.retry_escape_handler).is_none());
    assert!(matches!(*lock(&ui.status), ActiveStatus::Idle));
    lock(&ui.editor)
        .on_escape
        .as_mut()
        .expect("restored handler")();
    assert!(marker.load(AtomicOrdering::SeqCst), "sentinel restored");
    // Final failure shows an error line.
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("Retry failed after 3 attempts: still broken"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn summarization_retry_attempt_switches_status_kind() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::SummarizationRetryScheduled {
        attempt: 1,
        max_attempts: 3,
        delay_ms: 500,
        error_message: "summarize failed".to_string(),
    });
    ui.drain_events();
    assert!(matches!(*lock(&ui.status), ActiveStatus::Retry { .. }));
    ui.push(UiCommand::SummarizationRetryAttemptStart(
        RetrySource::BranchSummary,
    ));
    ui.drain_events();
    assert!(
        matches!(*lock(&ui.status), ActiveStatus::BranchSummary { .. }),
        "branch summary indicator"
    );
    ui.push(UiCommand::SummarizationRetryFinished);
    ui.drain_events();
    // Upstream parity: `clearStatusIndicator("retry")` is a no-op while
    // a branchSummary indicator is active (kind mismatch,
    // interactive-mode.ts:1858-1861) — the indicator stays until the
    // next status event.
    assert!(
        matches!(*lock(&ui.status), ActiveStatus::BranchSummary { .. }),
        "branch summary indicator remains (upstream kind-mismatch quirk)"
    );
}

// ---------------------------------------------------------------------
// Status lines
// ---------------------------------------------------------------------

#[tokio::test]
async fn show_status_coalesces_back_to_back() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.show_status("first");
    ui.show_status("second");
    let children = lock(&ui.chat_container).children.len();
    assert_eq!(children, 2, "spacer + coalesced text");
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("second"), "rendered: {rendered}");
    assert!(
        !rendered.contains("first"),
        "first was replaced: {rendered}"
    );

    // A non-status child breaks the coalescing chain.
    ui.show_error("boom");
    ui.show_status("third");
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("third"), "rendered: {rendered}");
    assert!(rendered.contains("Error: boom"), "rendered: {rendered}");
}

// ---------------------------------------------------------------------
// Escape / Ctrl+C basics
// ---------------------------------------------------------------------

#[tokio::test]
async fn escape_clears_bash_mode() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    lock(&ui.editor).set_text("!ls");
    *lock(&ui.is_bash_mode) = true;
    ui.push(UiCommand::Escape);
    ui.drain_events();
    assert_eq!(lock(&ui.editor).get_text(), "");
    assert!(!*lock(&ui.is_bash_mode));
}

#[tokio::test]
async fn ctrl_c_single_clears_editor_and_double_shuts_down() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    lock(&ui.editor).set_text("typing...");
    ui.handle_ctrl_c();
    ui.drain_events();
    assert_eq!(lock(&ui.editor).get_text(), "");
    assert!(!*mode.shutdown_rx.borrow(), "single press does not quit");

    ui.handle_ctrl_c();
    assert!(
        *mode.shutdown_rx.borrow(),
        "second press within the window quits"
    );
}

#[tokio::test]
async fn ctrl_d_shuts_down() {
    let (mode, _terminal, _session) = mode_harness().await;
    mode.ui_state.handle_ctrl_d();
    assert!(*mode.shutdown_rx.borrow());
}

// ---------------------------------------------------------------------
// Tools expansion linkage
// ---------------------------------------------------------------------

#[tokio::test]
async fn tools_expand_toggles_header_and_pending_tools() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let header = Arc::new(Mutex::new(ExpandableText::new(
        Box::new(|| "collapsed".to_string()),
        Box::new(|| "expanded".to_string()),
        false,
        0,
        0,
    )));
    *lock(&ui.built_in_header) = Some(header.clone());

    ui.push(UiCommand::ToolExecutionStart {
        tool_call_id: "call_1".to_string(),
        tool_name: "read".to_string(),
        args: serde_json::json!({}),
    });
    ui.drain_events();

    ui.toggle_tool_output_expansion();
    assert!(lock(&header).is_expanded());
    assert!(*lock(&ui.tool_output_expanded));
    let tool = lock(&ui.pending_tools).get("call_1").unwrap().clone();
    let expanded_render = lock(&tool).render(60);
    assert!(!expanded_render.is_empty(), "expanded tool renders content");

    ui.toggle_tool_output_expansion();
    assert!(!lock(&header).is_expanded());
    assert!(!*lock(&ui.tool_output_expanded));
}

// ---------------------------------------------------------------------
// Initial message rendering
// ---------------------------------------------------------------------

#[tokio::test]
async fn render_initial_messages_builds_chat_from_entries() {
    let (mode, _terminal, _session) = mode_harness().await;
    let (ui, session) = (&mode.ui_state, _session);
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("first question"))
            .expect("append user");
        manager
            .append_message(assistant_message(
                vec![
                    text_content("first answer"),
                    tool_call_content("call_1", "custom-tool"),
                ],
                StopReason::Stop,
            ))
            .expect("append assistant");
        manager
            .append_message(rpi_agent::messages::AgentMessage::ToolResult(
                rpi_ai::types::ToolResultMessage {
                    role: rpi_ai::types::ToolResultRole::ToolResult,
                    tool_call_id: "call_1".to_string(),
                    // No built-in render definition (T17): the fallback
                    // result path keeps the result text visible.
                    tool_name: "custom-tool".to_string(),
                    content: vec![rpi_ai::types::ToolResultContent::Text(
                        rpi_ai::types::TextContent {
                            text: "the file".to_string(),
                            text_signature: None,
                        },
                    )],
                    is_error: false,
                    details: None,
                    usage: None,
                    nested_calls: None,
                    timestamp: 1_700_000_000_000,
                    duration_ms: None,
                },
            ))
            .expect("append tool result");
    }
    ui.render_initial_messages();
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(rendered.contains("first question"), "rendered: {rendered}");
    assert!(rendered.contains("first answer"), "rendered: {rendered}");
    assert!(
        rendered.contains("the file"),
        "tool result rendered: {rendered}"
    );
    // The completed tool result was matched to its component: nothing
    // stays pending.
    assert!(lock(&ui.pending_tools).is_empty(), "tool result consumed");
    // History populated from the user message.
    let history = lock(&ui.editor);
    assert!(history.get_text().is_empty());
}

// ---------------------------------------------------------------------
// init (tree assembly)
// ---------------------------------------------------------------------

#[tokio::test]
async fn init_assembles_tree_and_starts_terminal() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    assert!(mode.is_initialized);
    // The terminal was started (input handler installed).
    assert!(terminal.is_started(), "terminal started");
    // Non-quiet startup: expandable header linked to tools expansion.
    assert!(lock(&mode.ui_state.built_in_header).is_some());
    // The footer reflects the session's auto-compaction setting.
    assert!(lock(&mode.ui_state.footer).auto_compact_enabled());
    // The editor is focused (TUI set_focus applied the flag).
    let focused = lock(&mode.editor_region)
        .as_focusable()
        .expect("focusable editor region")
        .focused();
    assert!(focused, "editor region focused");
    // Terminal title set.
    assert!(terminal.title().contains("rpi - "));
    // init is idempotent.
    mode.init().await;
    assert!(mode.is_initialized);
}

// ---------------------------------------------------------------------
// Selector integration (showSelector framework, T12-S5a)
// ---------------------------------------------------------------------

#[tokio::test]
async fn show_selector_swaps_editor_container_content_and_hide_restores() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // The editor container (not the editor region) is the mounted TUI
    // child, holding the editor as its initial content
    // (interactive-mode.ts:568-569 editorContainer).
    assert!(
        ui.ui.child_position(&ui.editor_container_entry).is_some(),
        "editor container mounted"
    );
    assert!(
        ui.ui.child_position(&mode.editor_region).is_none(),
        "editor region is container content, not a TUI child"
    );
    assert_eq!(lock(&ui.editor_container).children.len(), 1);

    // A placeholder selector entry (a Text region stands in for a real
    // selector component).
    let selector = shared_component_from_boxed(Box::new(SharedChild(Arc::new(Mutex::new(
        Text::new("selector", 0, 0, None),
    )))));
    ui.show_selector(selector.clone());

    // The container content swaps to the selector; the mounted child is
    // unchanged, so the selector is visible in both regular and
    // fullscreen mode (the fullscreen layout root replaces children).
    assert!(
        ui.ui.child_position(&ui.editor_container_entry).is_some(),
        "container stays mounted"
    );
    let content = lock(&ui.editor_container).render(40).join("\n");
    assert!(
        content.contains("selector"),
        "selector visible: {content:?}"
    );
    assert!(lock(&ui.active_selector).is_some());
    // Focus moved to the selector entry.
    assert!(
        std::sync::Arc::ptr_eq(&ui.ui.get_focused_component().expect("focused"), &selector),
        "selector focused"
    );

    ui.hide_selector();
    let content = lock(&ui.editor_container).render(40).join("\n");
    assert!(
        !content.contains("selector"),
        "editor restored as container content"
    );
    assert!(lock(&ui.active_selector).is_none());
    // Focus is back on the editor.
    let focused = lock(&mode.editor_region)
        .as_focusable()
        .expect("focusable editor region")
        .focused();
    assert!(focused, "editor focused after hide");
}

// ---------------------------------------------------------------------
// #60 /tree three gaps (skipPrompt gate / ask loop / abort + label)
// ---------------------------------------------------------------------

/// Seed `u1 → a1` (leaf = a1) and return `(u1_id, a1_id)`.
fn seed_tree_pair(session: &AgentSession) -> (String, String) {
    let manager = session.session_manager();
    let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    let user = manager
        .append_message(user_message("first question"))
        .expect("append user message");
    let assistant = manager
        .append_message(assistant_message(
            vec![text_content("first answer")],
            StopReason::Stop,
        ))
        .expect("append assistant message");
    (user, assistant)
}

/// Editor-container content (the mounted selector or editor).
fn mounted_content(ui: &Arc<InteractiveUi>) -> String {
    lock(&ui.editor_container).render(100).join("\n")
}

/// Poll a predicate on the test runtime until it holds.
async fn wait_until<F: FnMut() -> bool>(what: &str, mut probe: F) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        if probe() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

fn feed_and_tick(terminal: &TestTerminal, ui: &Arc<InteractiveUi>, data: &str) {
    terminal.feed(data);
    ui.ui.tick(std::time::Instant::now());
}

/// V17-08 #60: after a tree selection the ask selector mounts; choose the
/// default "No summary" option to keep the legacy navigation assertions.
async fn choose_no_summary(terminal: &Arc<TestTerminal>, ui: &Arc<InteractiveUi>) {
    wait_until("ask selector mounts", || {
        mounted_content(ui).contains("Summarize branch?")
    })
    .await;
    feed_and_tick(terminal, ui, "\r");
}

/// #60 test plan: the three-choice ask loop maps to the summarize flag,
/// and Escape yields `None` (the caller re-opens the tree).
#[tokio::test]
async fn ask_branch_summary_maps_choices_and_escape() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);

    // Default option "No summary" → summarize=false.
    let task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(&ui)
                .await
        }
    });
    wait_until("ask selector mounts", || {
        lock(&ui.active_selector).is_some()
    })
    .await;
    assert!(
        mounted_content(&ui).contains("Summarize branch?"),
        "selector title renders: {}",
        mounted_content(&ui)
    );
    feed_and_tick(&terminal, &ui, "\r");
    assert_eq!(task.await.expect("ask task"), Some((false, None)));

    // "Summarize" (down once) → summarize=true.
    let task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(&ui)
                .await
        }
    });
    wait_until("ask selector remounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\r");
    assert_eq!(task.await.expect("ask task"), Some((true, None)));

    // Escape → None.
    let task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(&ui)
                .await
        }
    });
    wait_until("ask selector remounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\x1b");
    assert_eq!(task.await.expect("ask task"), None);
}

/// #60 test plan: a cancelled custom-prompt editor loops back to the
/// summary selector; a submitted prompt returns the instructions.
#[tokio::test]
async fn ask_branch_summary_custom_prompt_cancel_loops_back() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);

    let task = tokio::spawn({
        let ui = Arc::clone(&ui);
        async move {
            crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(&ui)
                .await
        }
    });
    wait_until("ask selector mounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
    // Third option: "Summarize with custom prompt".
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("custom prompt editor mounts", || {
        mounted_content(&ui).contains("Custom summarization instructions")
    })
    .await;

    // Cancel the editor → back at the summary selector.
    feed_and_tick(&terminal, &ui, "\x1b");
    wait_until("selector remounts after editor cancel", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;

    // Choose the custom prompt again and submit it.
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("custom prompt editor remounts", || {
        mounted_content(&ui).contains("Custom summarization instructions")
    })
    .await;
    for ch in "keep it short".chars() {
        feed_and_tick(&terminal, &ui, &ch.to_string());
    }
    feed_and_tick(&terminal, &ui, "\r");
    assert_eq!(
        task.await.expect("ask task"),
        Some((true, Some("keep it short".to_string())))
    );
}

/// #60 test plan: Escape from the ask selector re-opens the tree with the
/// same selection (Enter on it asks again instead of the leaf no-op).
#[tokio::test]
async fn tree_selector_escape_reopens_with_same_selection() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);
    let (u1, _a1) = seed_tree_pair(&session);

    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1));
    wait_until("tree selector mounts", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("ask selector mounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;

    // Escape → the tree selector re-opens (same selection retained).
    feed_and_tick(&terminal, &ui, "\x1b");
    wait_until("tree selector re-opens", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
    // Enter on the re-opened tree asks again — proof the initial
    // selection is still u1 (the leaf a1 would show the no-op status).
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("ask selector remounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
}

/// #60 test plan: `branchSummary.skipPrompt` skips the ask loop and
/// navigates with `summarize: false`.
#[tokio::test]
async fn tree_selector_skip_prompt_navigates_without_asking() {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "branchSummary".to_owned(),
        serde_json::json!({"skipPrompt": true}),
    );
    let manager = crate::core::settings_manager::SettingsManager::in_memory(
        crate::core::settings_manager::Settings::from_map(fields),
        Default::default(),
    );
    let (mut mode, terminal, session) = mode_harness_with_settings(manager).await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);
    let (u1, _a1) = seed_tree_pair(&session);
    // Navigating to a user message moves the leaf to its parent (the
    // upstream `newLeafId = messageEntry.parentId` rule).
    let u1_parent = {
        let manager = session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .get_entry(&u1)
            .and_then(|entry| match entry.known() {
                Some(rpi_agent::session::SessionEntry::Message(message)) => {
                    message.parent_id.clone()
                }
                _ => None,
            })
    };

    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1));
    wait_until("tree selector mounts", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\r");

    // No ask selector — navigation lands directly (leaf moves to u1's
    // parent, i.e. back to the root).
    wait_until("navigation status", || {
        lock(&ui.chat_container)
            .render(80)
            .join("\n")
            .contains("Navigated to selected point")
    })
    .await;
    assert!(
        !terminal.writes().contains("Summarize branch?"),
        "skipPrompt must suppress the ask selector"
    );
    let manager = session.session_manager();
    let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(
        manager.get_leaf_id().map(str::to_owned),
        u1_parent,
        "leaf moved to the target's parent"
    );
}

/// #60 test plan: choosing "Summarize" passes `summarize: true` into
/// `navigate_tree` — the `session_before_tree` extension summary is only
/// consumed when `options.summarize` is set, and the written
/// `branchSummary` entry proves it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tree_selector_summarize_flag_reaches_navigate_tree() {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
    use rpi_ext_host::types as ext;

    let factory: ExtensionFactory = Arc::new(|api: ExtensionApi| {
        api.on(
            ext::EVENT_SESSION_BEFORE_TREE,
            Arc::new(move |_payload: serde_json::Value, _ctx| {
                Box::pin(async move {
                    Ok(serde_json::json!({
                        "summary": {"summary": "extension branch summary"}
                    }))
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<Output = Result<serde_json::Value, String>>
                                + Send,
                        >,
                    >
            }),
        )
        .expect("register session_before_tree handler");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new(
        "/rpi-test-cwd",
    ));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "load errors: {errors:?}");

    let (mut mode, terminal, session, _tmp) = mode_harness_with_host(host).await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);
    let (u1, _a1) = seed_tree_pair(&session);

    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1));
    wait_until("tree selector mounts", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("ask selector mounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
    // "Summarize" (down once) → navigate with summarize=true.
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\r");

    wait_until("branch summary entry", || {
        let manager = session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager.get_entries().iter().any(|entry| {
            matches!(
                entry.known(),
                Some(rpi_agent::session::SessionEntry::BranchSummary(summary))
                    if summary.summary == "extension branch summary"
            )
        })
    })
    .await;
    // The summary entry is written inside `navigate_tree`; the selector's
    // follow-up only then clears the transcript and shows the status, so
    // the entry can be observable while the chat container is still
    // empty (KI-20). Wait for that status to reach the render before
    // sampling it (same shape as the skip-prompt test above).
    wait_until("navigation status", || {
        lock(&ui.chat_container)
            .render(80)
            .join("\n")
            .contains("Navigated to selected point")
    })
    .await;
    let rendered = lock(&ui.chat_container).render(80).join("\n");
    assert!(
        rendered.contains("Navigated to selected point"),
        "rendered: {rendered}"
    );
}

/// #60 test plan (supplement): Escape during summarization aborts the
/// branch summary (`abort_branch_summary` through the editor's escape
/// handler) and the `result.aborted` arm re-opens the tree with the same
/// selection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tree_selector_escape_aborts_summary_and_reopens_tree() {
    use rpi_test_support::faux::{
        FauxAiProvider, FauxAssistantOptions, FauxProvider, FauxProviderOptions,
        faux_assistant_message,
    };

    let provider = FauxProvider::new(FauxProviderOptions {
        // Slow enough to press Escape mid-summary.
        tokens_per_second: Some(0.5),
        ..Default::default()
    });
    provider.set_responses(vec![
        faux_assistant_message(
            "branch summary ".repeat(50),
            FauxAssistantOptions::default(),
        )
        .into(),
    ]);
    let tmp = TempDir::new();
    let runtime = crate::core::model_runtime::ModelRuntime::create(
        crate::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(tmp.path().join("auth.json")),
            models_path: crate::core::model_runtime::ModelsPathInput::Disabled,
            ..Default::default()
        },
    )
    .await;
    runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider.clone())))
        .await
        .expect("register faux provider");
    let model = runtime
        .get_available(None)
        .await
        .expect("available models")
        .into_iter()
        .next()
        .expect("faux model");
    let (mut mode, terminal, session) = mode_harness_with_model_runtime(runtime, model).await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);
    let (u1, _a1) = seed_tree_pair(&session);
    // A second exchange gives the summarizer entries to summarize.
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("second question"))
            .expect("append u2");
        manager
            .append_message(assistant_message(
                vec![text_content("second answer")],
                StopReason::Stop,
            ))
            .expect("append a2");
    }

    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1));
    wait_until("tree selector mounts", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("ask selector mounts", || {
        mounted_content(&ui).contains("Summarize branch?")
    })
    .await;
    feed_and_tick(&terminal, &ui, "\x1b[B");
    feed_and_tick(&terminal, &ui, "\r");

    // Wait for the summary request to start (the abort token then
    // exists) and the BranchSummary indicator to be mounted.
    wait_until("summary stream starts", || provider.call_count() >= 1).await;
    wait_until("branch summary indicator", || {
        matches!(*lock(&ui.status), ActiveStatus::BranchSummary { .. })
    })
    .await;

    // Escape → abort_branch_summary → `result.aborted` arm.
    feed_and_tick(&terminal, &ui, "\x1b");
    wait_until("aborted status", || {
        lock(&ui.chat_container)
            .render(80)
            .join("\n")
            .contains("Branch summarization cancelled")
    })
    .await;
    wait_until("tree selector reopens", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;
}

/// #60 test plan (label edit): the mounted tree selector's `Shift+L`
/// label input writes through to `SessionManager::append_label_change`
/// and the row shows the label; an empty label clears it.
#[tokio::test]
async fn tree_selector_label_edit_writes_label_change() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    install_global_keybindings();
    let ui = Arc::clone(&mode.ui_state);
    let (u1, _a1) = seed_tree_pair(&session);

    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1.clone()));
    wait_until("tree selector mounts", || {
        mounted_content(&ui).contains("Session Tree")
    })
    .await;

    // Shift+L opens the label input on the selected entry (u1).
    feed_and_tick(&terminal, &ui, "L");
    wait_until("label input mounts", || {
        mounted_content(&ui).contains("Label (empty to remove):")
    })
    .await;
    for ch in "important".chars() {
        feed_and_tick(&terminal, &ui, &ch.to_string());
    }
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("label lands on the entry", || {
        let manager = session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager.get_label(&u1) == Some("important")
    })
    .await;

    // Re-open the selector: the fresh tree is built from the session
    // manager's labels, so the row shows the label.
    feed_and_tick(&terminal, &ui, "\x1b");
    InteractiveUi::show_tree_selector(&Arc::clone(&ui), Some(u1.clone()));
    wait_until("tree selector remounts with label", || {
        mounted_content(&ui).contains("[important]")
    })
    .await;

    // Re-open the label input and submit empty → the label is removed
    // (the input is prefilled with the current label, so clear it).
    feed_and_tick(&terminal, &ui, "L");
    wait_until("label input remounts", || {
        mounted_content(&ui).contains("Label (empty to remove):")
    })
    .await;
    // Clear the prefilled text with the editor's clear-line bindings
    // (ctrl+a + ctrl+k) and submit empty → the label is removed.
    feed_and_tick(&terminal, &ui, "\x01");
    feed_and_tick(&terminal, &ui, "\x0b");
    feed_and_tick(&terminal, &ui, "\r");
    wait_until("label cleared", || {
        let manager = session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager.get_label(&u1).is_none()
    })
    .await;
}

/// V17-08 #63 /debug: the full-render section carries the mounted frame
/// with a non-zero `Total lines` count and visible-width rows.
#[tokio::test]
async fn debug_command_includes_full_render_section() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent-debug");
    let guard = crate::modes::interactive::test_support::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
    let log_path = crate::config::get_agent_dir().join("rpi-debug.log");
    ui.handle_debug_command();
    rpi_test_env::remove_var("RPI_CODING_AGENT_DIR");
    drop(guard);

    let contents = std::fs::read_to_string(&log_path).expect("debug log written");
    let total_lines: usize = contents
        .lines()
        .find_map(|line| line.strip_prefix("Total lines: "))
        .and_then(|value| value.trim().parse().ok())
        .expect("Total lines header");
    assert!(total_lines > 0, "contents: {contents}");
    assert!(contents.contains("[0] (w="), "contents: {contents}");
}

#[tokio::test]
async fn show_tree_selector_mounts_selector_and_escape_closes_it() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // Seed a user message so the tree is non-empty.
    {
        let manager = ui.session().session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("first question"))
            .expect("append user message");
    }

    InteractiveUi::show_tree_selector(&Arc::clone(&mode.ui_state), None);
    assert!(lock(&ui.active_selector).is_some(), "tree selector mounted");

    // Escape through the TUI dispatch closes the selector and restores
    // the editor (upstream `tui.select.cancel`). The cancel runs while
    // the TUI inner lock is held by `tick`, so this also covers the
    // mid-dispatch container-content swap path.
    terminal.feed("\u{1b}");
    ui.ui.tick(std::time::Instant::now());
    assert!(
        lock(&ui.active_selector).is_none(),
        "escape closed the selector"
    );
    // The editor is the container's content again and holds focus.
    let focused = lock(&mode.editor_region)
        .as_focusable()
        .expect("focusable editor region")
        .focused();
    assert!(focused, "editor focused after the selector closed");
}

#[tokio::test]
async fn show_user_message_selector_empty_session_shows_status() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    InteractiveUi::show_user_message_selector(&Arc::clone(&mode.ui_state));
    // No user messages: nothing mounted, a status line instead.
    assert!(lock(&ui.active_selector).is_none());
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("No messages to fork from"),
        "rendered: {rendered}"
    );
}

// ---------------------------------------------------------------------
// Slash dispatch chain (T12-S5b)
// ---------------------------------------------------------------------

#[tokio::test]
async fn slash_quit_requests_shutdown() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/quit".to_string()).await;
    assert!(*mode.shutdown_rx.borrow(), "/quit requests shutdown");
}

#[tokio::test]
async fn slash_name_sets_session_name() {
    let (mut mode, _terminal, session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/name my-session".to_string()).await;
    let name = lock(&session.session_manager()).get_session_name();
    assert_eq!(name.as_deref(), Some("my-session"));
    // Rendered status in chat.
    let rendered = lock(&mode.ui_state.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("Session name set"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn slash_session_renders_stats() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/session".to_string()).await;
    let rendered = lock(&mode.ui_state.chat_container).render(60).join("\n");
    assert!(rendered.contains("Session Info"), "rendered: {rendered}");
    assert!(rendered.contains("Messages"), "rendered: {rendered}");
}

#[tokio::test]
async fn slash_tree_mounts_selector() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/tree".to_string()).await;
    assert!(
        lock(&mode.ui_state.active_selector).is_some(),
        "tree selector mounted"
    );
}

#[tokio::test]
async fn slash_fork_selector_empty_shows_status() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/fork".to_string()).await;
    // No user messages in a fresh session: status instead of selector.
    assert!(lock(&mode.ui_state.active_selector).is_none());
    let rendered = lock(&mode.ui_state.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("No messages to fork from"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn unknown_slash_falls_through_to_prompt() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // `/nosuchcommand` is not a built-in; the session prompt rejects it
    // (no auth configured in the test session) and shows an error. The
    // prompt runs spawned (the run loop must stay free for streaming
    // submits), so poll for the error instead of asserting immediately.
    mode.handle_submit("/nosuchcommand".to_string()).await;
    let mut rendered = String::new();
    for _ in 0..200 {
        rendered = lock(&mode.ui_state.chat_container).render(60).join("\n");
        if rendered.contains("Error:") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(rendered.contains("Error:"), "rendered: {rendered}");
}

#[tokio::test]
async fn bash_bang_runs_command() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("!echo s5b-bash".to_string()).await;
    let rendered = lock(&mode.ui_state.chat_container).render(80).join("\n");
    assert!(rendered.contains("echo s5b-bash"), "rendered: {rendered}");
    assert!(rendered.contains("s5b-bash"), "output rendered: {rendered}");
}

#[tokio::test]
async fn bash_double_bang_excludes_from_context() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("!!echo excluded".to_string()).await;
    let rendered = lock(&mode.ui_state.chat_container).render(80).join("\n");
    assert!(rendered.contains("echo excluded"), "rendered: {rendered}");
}

#[tokio::test]
async fn hotkeys_command_renders_table() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.handle_submit("/hotkeys".to_string()).await;
    let rendered = lock(&mode.ui_state.chat_container).render(80).join("\n");
    assert!(
        rendered.contains("Keyboard Shortcuts"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
// The env lock must stay held across the submit await: other tests set
// RPI_CODING_AGENT_DIR globally and would redirect the debug log.
#[allow(clippy::await_holding_lock)]
async fn debug_command_writes_log() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Use an isolated agent dir under the shared env lock: other tests
    // set RPI_CODING_AGENT_DIR globally, and the real agent dir made this
    // assertion order-dependent.
    let tmp = TempDir::new();
    let agent_dir = tmp.path().join("agent-debug");
    let guard = crate::modes::interactive::test_support::TEST_ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
    let log_path = crate::config::get_agent_dir().join("rpi-debug.log");
    mode.handle_submit("/debug".to_string()).await;
    let rendered = lock(&mode.ui_state.chat_container).render(80).join("\n");
    rpi_test_env::remove_var("RPI_CODING_AGENT_DIR");
    drop(guard);
    assert!(
        rendered.contains("Debug log written"),
        "rendered: {rendered}"
    );
    assert!(log_path.exists(), "debug log written");
    let _ = std::fs::remove_file(&log_path);
}

// ---------------------------------------------------------------------
// Message queue UX (T12-S6)
// ---------------------------------------------------------------------

#[tokio::test]
async fn queue_compaction_message_clears_editor_and_shows_status() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    lock(&ui.editor).set_text("queued text");
    ui.queue_compaction_message("queued text".to_string(), StreamingBehavior::Steer);
    assert_eq!(lock(&ui.compaction_queue).len(), 1);
    assert_eq!(lock(&ui.editor).get_text(), "", "editor cleared");
    let rendered = lock(&ui.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("Queued message for after compaction"),
        "rendered: {rendered}"
    );
    // Pending display shows the queued row.
    let pending = lock(&ui.pending_messages_container).render(60).join("\n");
    assert!(
        pending.contains("Steering: queued text"),
        "pending: {pending}"
    );
    assert!(
        pending.contains("to edit all queued messages"),
        "pending: {pending}"
    );
}

#[tokio::test]
async fn pending_display_shows_both_modes_and_hint() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    ui.queue_compaction_message("steer me".to_string(), StreamingBehavior::Steer);
    ui.queue_compaction_message("follow me".to_string(), StreamingBehavior::FollowUp);
    let pending = lock(&ui.pending_messages_container).render(60).join("\n");
    assert!(pending.contains("Steering: steer me"), "pending: {pending}");
    assert!(
        pending.contains("Follow-up: follow me"),
        "pending: {pending}"
    );
    // The session queues merge into the display too (seed them directly).
    let _ = ui
        .session()
        .steer("session steer", None, InputSource::Interactive)
        .await;
    let _ = ui
        .session()
        .follow_up("session follow", None, InputSource::Interactive)
        .await;
    ui.update_pending_messages_display();
    let pending = lock(&ui.pending_messages_container).render(60).join("\n");
    assert!(
        pending.contains("Steering: session steer"),
        "pending: {pending}"
    );
    assert!(
        pending.contains("Follow-up: session follow"),
        "pending: {pending}"
    );
}

#[tokio::test]
async fn restore_queued_messages_combines_all_queues_and_aborts() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    ui.queue_compaction_message("compaction q".to_string(), StreamingBehavior::Steer);
    let _ = ui
        .session()
        .steer("session q", None, InputSource::Interactive)
        .await;
    lock(&ui.editor).set_text("draft");
    // de2de549b/#9340: the abort now routes through `session.abort()`
    // (spawned); on this idle harness session it must settle cleanly.
    let restored = ui.restore_queued_messages_to_editor(true);
    assert_eq!(restored, 2);
    let text = lock(&ui.editor).get_text();
    assert!(text.contains("compaction q"), "text: {text}");
    assert!(text.contains("session q"), "text: {text}");
    assert!(text.contains("draft"), "text: {text}");
    assert!(
        lock(&ui.compaction_queue).is_empty(),
        "compaction queue drained"
    );
    assert!(
        ui.session().get_steering_messages().is_empty(),
        "session queue drained"
    );
    // Pending display cleared.
    assert!(lock(&ui.pending_messages_container).render(60).is_empty());
}

/// Regression: the TUI driver thread (and any key-dispatch callback) has
/// no Tokio runtime — `restore_queued_messages_to_editor` used a bare
/// `tokio::spawn` for the abort and panicked with "there is no reactor
/// running" when Escape was pressed during streaming. Drive both abort
/// branches from a plain thread to pin the `spawn_async` fallback.
#[test]
fn restore_queued_messages_aborts_without_a_runtime_context() {
    // Build the harness on a scoped runtime, then leave `block_on` so
    // this thread has no ambient runtime either (mirrors the driver
    // thread, where `Handle::try_current()` fails).
    let ui = {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async move {
            let (mut mode, _terminal, _session) = mode_harness().await;
            mode.init().await;
            Arc::clone(&mode.ui_state)
        })
    };
    let empty_ui = Arc::clone(&ui);
    // Empty queues: the early-return abort branch (the exact path from
    // the reported panic).
    let empty = std::thread::spawn(move || {
        empty_ui.restore_queued_messages_to_editor(true);
    });
    empty
        .join()
        .expect("empty-queue abort must not panic off-runtime");

    // Non-empty queues: the tail abort branch.
    ui.queue_compaction_message("queued".to_string(), StreamingBehavior::Steer);
    let queued_ui = Arc::clone(&ui);
    let queued = std::thread::spawn(move || {
        let restored = queued_ui.restore_queued_messages_to_editor(true);
        assert_eq!(restored, 1);
    });
    queued
        .join()
        .expect("queued abort must not panic off-runtime");
    assert!(lock(&ui.compaction_queue).is_empty());
}

#[tokio::test]
async fn flush_compaction_queue_restores_on_prompt_failure() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("first msg".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("second msg".to_string(), StreamingBehavior::FollowUp);
    }
    // The test session has no auth: the first prompt fails and the whole
    // queue is restored with an error status (interactive-mode.ts:4081-4083).
    mode.flush_compaction_queue(false).await;
    assert_eq!(
        lock(&mode.ui_state.compaction_queue).len(),
        2,
        "queue restored after failure"
    );
    let rendered = lock(&mode.ui_state.chat_container).render(60).join("\n");
    assert!(
        rendered.contains("Failed to send queued messages"),
        "rendered: {rendered}"
    );
}

/// The rest of the compaction queue must join the first run, not wait for
/// the next user input (upstream starts the prompt promise without
/// awaiting it, then queues the remaining messages).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flush_compaction_queue_queues_rest_into_the_first_run() {
    use rpi_test_support::faux::{
        FauxAiProvider, FauxAssistantOptions, FauxProvider, FauxProviderOptions,
        faux_assistant_message,
    };

    let provider = FauxProvider::new(FauxProviderOptions::default());
    provider.set_responses(vec![
        faux_assistant_message("first answer", FauxAssistantOptions::default()).into(),
    ]);
    let tmp = TempDir::new();
    let runtime = crate::core::model_runtime::ModelRuntime::create(
        crate::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(tmp.path().join("auth.json")),
            models_path: crate::core::model_runtime::ModelsPathInput::Disabled,
            ..Default::default()
        },
    )
    .await;
    runtime
        .register_native_provider(Arc::new(FauxAiProvider::new(provider)))
        .await
        .expect("register faux provider");
    let model = runtime
        .get_available(None)
        .await
        .expect("available models")
        .into_iter()
        .next()
        .expect("faux model");
    let (mut mode, _terminal, session) = mode_harness_with_model_runtime(runtime, model).await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("first msg".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("second msg".to_string(), StreamingBehavior::Steer);
    }
    mode.flush_compaction_queue(false).await;
    let (steering, follow_up) = session.clear_queue();
    assert!(
        steering.is_empty() && follow_up.is_empty(),
        "rest must be consumed by the first run, got steering={steering:?} follow_up={follow_up:?}"
    );
    assert!(lock(&mode.ui_state.compaction_queue).is_empty());
}

#[tokio::test]
async fn flush_compaction_queue_restores_on_shutdown() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("first msg".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("second msg".to_string(), StreamingBehavior::FollowUp);
    }
    // Shutdown signalled before the flush: the prompt branch loses the
    // (biased) race and the taken messages must be put back — without
    // the restore they would be dropped silently.
    let _ = mode.ui_state.shutdown_tx.send(true);
    mode.flush_compaction_queue(false).await;
    let queue = lock(&mode.ui_state.compaction_queue);
    let texts: Vec<&str> = queue.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(texts, ["first msg", "second msg"], "queue restored");
}

/// V17-11 FR-A: the `willRetry` branch shares the non-retry branch's
/// restore-on-shutdown rule (upstream's try/catch restores the whole
/// queue in both branches).
#[tokio::test]
async fn flush_compaction_queue_will_retry_restores_on_shutdown() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("retry msg".to_string(), StreamingBehavior::Steer);
    }
    let _ = mode.ui_state.shutdown_tx.send(true);
    mode.flush_compaction_queue(true).await;
    let queue = lock(&mode.ui_state.compaction_queue);
    let texts: Vec<&str> = queue.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(texts, ["retry msg"], "willRetry queue restored on shutdown");
}

/// Stub extension exposing one slash command plus an `input` handler that
/// consumes "consume me" (so the non-retry prompt branch can succeed
/// without model auth). Returns the host and the command-run counter.
async fn flush_stub_host() -> (
    Arc<rpi_ext_host::host::NativeExtensionHost>,
    Arc<AtomicUsize>,
) {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
    use serde_json::json;

    let command_runs = Arc::new(AtomicUsize::new(0));
    let factory_runs = Arc::clone(&command_runs);
    let factory: ExtensionFactory = Arc::new(move |api: ExtensionApi| {
        let runs = Arc::clone(&factory_runs);
        api.register_command(
            "ext-cmd",
            Some("stub".to_owned()),
            Arc::new(move |_args, _ctx| {
                let runs = Arc::clone(&runs);
                Box::pin(async move {
                    runs.fetch_add(1, AtomicOrdering::SeqCst);
                    Ok(())
                })
            }),
        )
        .expect("register command");
        api.on(
            "input",
            Arc::new(move |payload: serde_json::Value, _ctx| {
                Box::pin(async move {
                    let text = payload
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if text == "consume me" {
                        Ok(json!({"action": "handled"}))
                    } else {
                        Ok(json!({"action": "continue"}))
                    }
                })
                    as std::pin::Pin<
                        Box<
                            dyn std::future::Future<Output = Result<serde_json::Value, String>>
                                + Send,
                        >,
                    >
            }),
        )
        .expect("register input handler");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/w3-cwd"));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");
    (host, command_runs)
}

/// V17-11 FR-A #61: `willRetry: true` re-queues every message into the
/// retry turn — extension commands through the extension path,
/// followUp/steer by mode (interactive-mode.ts:4801-4814).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flush_compaction_queue_will_retry_requeues_every_message() {
    let (host, command_runs) = flush_stub_host().await;
    let (mut mode, _terminal, session, _tmp) = mode_harness_with_host(host).await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("/ext-cmd".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("steer me".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("follow me".to_string(), StreamingBehavior::FollowUp);
    }
    mode.flush_compaction_queue(true).await;
    assert_eq!(
        command_runs.load(AtomicOrdering::SeqCst),
        1,
        "queued extension command executed through the extension path"
    );
    assert!(
        lock(&mode.ui_state.compaction_queue).is_empty(),
        "willRetry consumed the queue"
    );
    let (steering, follow_up) = session.clear_queue();
    assert_eq!(steering, ["steer me"], "steer queued into the retry turn");
    assert_eq!(
        follow_up,
        ["follow me"],
        "follow-up queued into the retry turn"
    );
}

/// V17-11 FR-A #61: the non-retry `is_extension_command` branches are
/// reachable with a stub runner exposing one command — all-commands,
/// commands before the first prompt, and commands in the rest queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flush_compaction_queue_runs_extension_commands_through_the_extension_path() {
    // All extension commands: every message executes as a command.
    let (host, command_runs) = flush_stub_host().await;
    let (mut mode, _terminal, _session, _tmp) = mode_harness_with_host(host).await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("/ext-cmd".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("/ext-cmd".to_string(), StreamingBehavior::FollowUp);
    }
    mode.flush_compaction_queue(false).await;
    assert_eq!(
        command_runs.load(AtomicOrdering::SeqCst),
        2,
        "all-extension-commands branch executes every command"
    );
    assert!(lock(&mode.ui_state.compaction_queue).is_empty());

    // Commands before the first prompt, and commands in the rest queue:
    // "/ext-cmd" (pre) executes first, "consume me" is handled by the
    // stub input handler (no model call), then "/ext-cmd" (rest)
    // executes through the extension path instead of becoming a prompt.
    let (host, command_runs) = flush_stub_host().await;
    let (mut mode, _terminal, _session, _tmp) = mode_harness_with_host(host).await;
    mode.init().await;
    {
        let ui = &mode.ui_state;
        ui.queue_compaction_message("/ext-cmd".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("consume me".to_string(), StreamingBehavior::Steer);
        ui.queue_compaction_message("/ext-cmd".to_string(), StreamingBehavior::FollowUp);
    }
    mode.flush_compaction_queue(false).await;
    assert_eq!(
        command_runs.load(AtomicOrdering::SeqCst),
        2,
        "pre-command and rest-queue command both executed"
    );
    assert!(
        lock(&mode.ui_state.compaction_queue).is_empty(),
        "successful flush leaves no restored queue"
    );
}

#[tokio::test]
async fn init_stores_unsubscribe_and_shutdown_takes_it() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    assert!(mode.unsubscribe.is_none());
    mode.init().await;
    assert!(
        mode.unsubscribe.is_some(),
        "init keeps the subscription handle"
    );
    mode.shutdown().await;
    assert!(mode.unsubscribe.is_none(), "shutdown consumed it");
}

#[tokio::test]
async fn next_command_routes_selector_picks() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.input_tx
        .send(EditorInput::ResumeSession("/tmp/some.jsonl".to_string()))
        .expect("send resume");
    ui.input_tx
        .send(EditorInput::ForkFrom("entry-1".to_string()))
        .expect("send fork");
    match mode.next_command().await {
        Some(RunCommand::ResumeSession(path)) => assert_eq!(path, "/tmp/some.jsonl"),
        other => panic!("expected ResumeSession, got {other:?}"),
    }
    match mode.next_command().await {
        Some(RunCommand::ForkFrom(entry_id)) => assert_eq!(entry_id, "entry-1"),
        other => panic!("expected ForkFrom, got {other:?}"),
    }
}

// ---------------------------------------------------------------------
// Loaded resources display (`showLoadedResources`, interactive-mode.ts:1421-1627)
// ---------------------------------------------------------------------

/// A harness whose session has skills, a prompt template, a custom theme
/// (plus a broken one → diagnostic) and an `AGENTS.md` context file
/// loaded through the resource loader.
async fn loaded_resources_harness(verbose: bool) -> (InteractiveMode, Arc<TestTerminal>, TempDir) {
    let harness = build_test_session().await;
    let agent_dir = harness.runtime.services().agent_dir.clone();

    // Skills (agent_dir/skills/<name>/SKILL.md, same layout as the
    // autocomplete tests).
    for (name, description) in [("skill-b", "B skill"), ("skill-a", "A skill")] {
        let file = agent_dir.join("skills").join(name).join("SKILL.md");
        std::fs::create_dir_all(file.parent().expect("skill dir")).expect("create skill dir");
        std::fs::write(
            &file,
            format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
        )
        .expect("write skill file");
    }
    // Prompt template (agent_dir/prompts/*.md, name from the basename).
    let prompt = agent_dir.join("prompts").join("review.md");
    std::fs::create_dir_all(prompt.parent().expect("prompt dir")).expect("create prompt dir");
    std::fs::write(&prompt, "Review the changes\n").expect("write prompt file");
    // Custom theme (all required color keys) + a broken theme file that
    // produces a load diagnostic.
    let theme = agent_dir.join("themes").join("custom.json");
    std::fs::create_dir_all(theme.parent().expect("theme dir")).expect("create theme dir");
    let mut colors = serde_json::Map::new();
    for key in crate::core::themes::REQUIRED_COLOR_KEYS {
        colors.insert(
            (*key).to_string(),
            serde_json::Value::String("#000000".to_string()),
        );
    }
    std::fs::write(
        &theme,
        serde_json::to_string(&serde_json::json!({"name": "custom", "colors": colors}))
            .expect("theme json"),
    )
    .expect("write theme file");
    let broken = agent_dir.join("themes").join("broken.json");
    std::fs::write(&broken, "{ not json").expect("write broken theme file");
    // Context file (AGENTS.md in the cwd).
    std::fs::write(harness.cwd.join("AGENTS.md"), "project rules\n").expect("write AGENTS.md");
    lock(&harness.session.resource_loader()).reload();

    let TestSession { _tmp, runtime, .. } = harness;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        runtime,
        InteractiveModeOptions {
            verbose,
            ..InteractiveModeOptions::default()
        },
        Box::new(TestTerminal::clone(&terminal)),
    );
    (mode, terminal, _tmp)
}

#[tokio::test]
async fn show_loaded_resources_renders_sections() {
    let (mode, _terminal, _tmp_keep) = loaded_resources_harness(false).await;
    let ui = &mode.ui_state;
    ui.show_loaded_resources();

    let rendered = lock(&ui.loaded_resources_container).render(80).join("\n");
    assert!(rendered.contains("[Context]"), "rendered: {rendered}");
    assert!(rendered.contains("AGENTS.md"), "rendered: {rendered}");
    assert!(rendered.contains("[Skills]"), "rendered: {rendered}");
    // Compact lists are trimmed, sorted and joined (formatCompactList).
    let skills = rendered
        .lines()
        .find(|line| line.contains("skill-a"))
        .expect("skills list");
    let a_index = skills.find("skill-a").expect("skill-a");
    let b_index = skills.find("skill-b").expect("skill-b");
    assert!(a_index < b_index, "sorted compact list: {skills}");
    assert!(rendered.contains("[Prompts]"), "rendered: {rendered}");
    assert!(rendered.contains("/review"), "rendered: {rendered}");
    // 2b0a123de: the [Themes] section is not part of the startup banner.
    assert!(!rendered.contains("[Themes]"), "rendered: {rendered}");
    // The broken theme produced a diagnostics block (warning color).
    // V17-11 FR-C R4: upstream's four per-kind blocks replaced the
    // collapsed `[Resource issues]` block.
    assert!(
        rendered.contains("[Theme conflicts]"),
        "rendered: {rendered}"
    );
    assert!(
        !rendered.contains("[Resource issues]"),
        "single merged block is gone: {rendered}"
    );
    // The diagnostic path may wrap across 80-column lines depending on
    // the temp-dir name length — assert the message, not the path.
    assert!(
        rendered.contains("Failed to parse theme"),
        "rendered: {rendered}"
    );

    // bf8e4b953: a theme change rebuilds the loaded-resources colors
    // instead of leaving the previous theme's ANSI codes. The UI
    // performs the invalidation on the driver thread; the test issues
    // it directly on the container.
    ui.apply_theme(Arc::new(
        crate::core::themes::load_theme("light", None).expect("light theme"),
    ));
    lock(&ui.loaded_resources_container).invalidate();
    let after = lock(&ui.loaded_resources_container).render(80).join("\n");
    assert_ne!(
        rendered, after,
        "loaded resources repaint after a theme change"
    );
    assert!(after.contains("[Context]"), "contents survive the repaint");
}

#[tokio::test]
async fn show_loaded_resources_quiet_shows_diagnostics_only() {
    let (mode, _terminal, _tmp_keep) = loaded_resources_harness(false).await;
    mode.session.settings_manager(|settings| {
        settings.set_quiet_startup(crate::core::settings_manager::QuietStartup::True)
    });
    let ui = &mode.ui_state;
    ui.show_loaded_resources();

    let rendered = lock(&ui.loaded_resources_container).render(80).join("\n");
    assert!(
        !rendered.contains("[Skills]"),
        "quiet hides listings: {rendered}"
    );
    assert!(
        !rendered.contains("[Prompts]"),
        "quiet hides listings: {rendered}"
    );
    assert!(
        rendered.contains("[Theme conflicts]"),
        "showDiagnosticsWhenQuiet keeps diagnostics: {rendered}"
    );
}

/// V17-11 FR-C R4 (#71 item 4): the expanded view groups items into the
/// upstream scope buckets (`buildScopeGroups`/`formatScopeGroups`,
/// interactive-mode.ts:1624-1698) instead of the compact joined list.
#[tokio::test]
async fn show_loaded_resources_expanded_scope_groups() {
    let (mode, _terminal, _tmp_keep) = loaded_resources_harness(false).await;
    let ui = &mode.ui_state;
    *lock(&ui.tool_output_expanded) = true;
    ui.show_loaded_resources();

    let rendered = lock(&ui.loaded_resources_container).render(200).join("\n");
    // Skills live under the agent dir → user scope bucket.
    assert!(rendered.contains("  user"), "rendered: {rendered}");
    // Prompts carry no source info → the upstream default project bucket.
    assert!(rendered.contains("  project"), "rendered: {rendered}");
    // The expanded body lists paths, not the compact name list.
    assert!(
        rendered.contains("SKILL.md"),
        "expanded skill path: {rendered}"
    );
    assert!(
        rendered.contains("review.md"),
        "expanded prompt path: {rendered}"
    );
}

/// V17-11 FR-C R4: the diagnostic renderer groups collisions by name and
/// colors errors/warnings like upstream `formatDiagnostics`.
#[test]
fn loaded_diagnostics_render_collisions_and_severity() {
    use crate::core::skills::{DiagnosticKind, DiagnosticResourceType, ResourceCollision};
    let theme = crate::core::themes::load_theme("dark", None).expect("dark theme");
    let entries = vec![
        LoadedDiagnostic {
            kind: DiagnosticKind::Collision,
            message: "collision".to_owned(),
            path: None,
            collision: Some(ResourceCollision {
                resource_type: DiagnosticResourceType::Skill,
                name: "dup".to_owned(),
                winner_path: std::path::PathBuf::from("/winner/SKILL.md"),
                loser_path: std::path::PathBuf::from("/loser/SKILL.md"),
                winner_source: None,
                loser_source: None,
            }),
        },
        LoadedDiagnostic {
            kind: DiagnosticKind::Error,
            message: "broken prompt".to_owned(),
            path: Some("/prompts/bad.md".to_owned()),
            collision: None,
        },
        LoadedDiagnostic {
            kind: DiagnosticKind::Warning,
            message: "theme warning".to_owned(),
            path: None,
            collision: None,
        },
    ];
    let rendered = render_loaded_diagnostics(&theme, &entries);
    assert!(rendered.contains("\"dup\" collision:"), "{rendered}");
    assert!(rendered.contains("/winner/SKILL.md"), "{rendered}");
    assert!(rendered.contains("(skipped)"), "{rendered}");
    assert!(rendered.contains("/prompts/bad.md"), "{rendered}");
    assert!(rendered.contains("broken prompt"), "{rendered}");
    assert!(rendered.contains("theme warning"), "{rendered}");
}

/// V17-11 FR-C R4: `scope_group_lines` splits package sources into their
/// own `source` sub-group and drops empty scope buckets.
#[test]
fn scope_group_lines_split_packages() {
    use crate::core::skills::{SourceInfo, SourceOrigin, SourceScope};
    let info = |scope: SourceScope, source: &str| SourceInfo {
        path: std::path::PathBuf::from("/x"),
        source: source.to_owned(),
        scope,
        origin: SourceOrigin::TopLevel,
        base_dir: None,
        changelog_path: None,
    };
    let items = vec![
        (
            "/user/a.md".to_owned(),
            Some(info(SourceScope::User, "local")),
        ),
        (
            "/pkg/a.md".to_owned(),
            Some(info(SourceScope::User, "npm:@scope/pkg")),
        ),
        ("/proj/b.md".to_owned(), None),
    ];
    let lines = scope_group_lines(&items);
    let text: Vec<&str> = lines.iter().map(|(_, text)| text.as_str()).collect();
    assert!(text.contains(&"  project"), "{text:?}");
    assert!(text.contains(&"  user"), "{text:?}");
    assert!(text.contains(&"    npm:@scope/pkg"), "{text:?}");
    assert!(text.contains(&"      /pkg/a.md"), "{text:?}");
    assert!(!text.contains(&"  path"), "empty buckets dropped: {text:?}");
}

#[tokio::test]
async fn show_loaded_resources_verbose_overrides_quiet() {
    let (mode, _terminal, _tmp_keep) = loaded_resources_harness(true).await;
    mode.session.settings_manager(|settings| {
        settings.set_quiet_startup(crate::core::settings_manager::QuietStartup::True)
    });
    let ui = &mode.ui_state;
    ui.show_loaded_resources();

    let rendered = lock(&ui.loaded_resources_container).render(80).join("\n");
    assert!(
        rendered.contains("[Skills]"),
        "verbose forces the listing: {rendered}"
    );
}

#[tokio::test]
async fn show_loaded_resources_without_resources_is_empty() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.show_loaded_resources();
    // No sections, no diagnostics → nothing rendered.
    assert!(lock(&ui.loaded_resources_container).render(80).is_empty());
}

// ---------------------------------------------------------------------
// Cache-miss notice hook (`maybeShowCacheMissNotice`, interactive-mode.ts:3449-3455)
// ---------------------------------------------------------------------

/// `maybeShowThinkingDropNotice` (interactive-mode.ts:4413-4445 @
/// fb0fe823 — V14-05 FR-K, V110-02 FR-A R3): `anthropic_input_transformations`
/// diagnostics render as a warning notice naming the reasons behind the
/// `notices.reasoningDrops` gate; the gate off (or no thinking_dropped
/// entries) renders nothing.
#[tokio::test]
async fn assistant_diagnostics_render_behind_reasoning_drops_notice_gate() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session().settings_manager(|settings| {
        settings.set_notice(
            crate::core::settings_manager::NoticeKey::ReasoningDrops,
            true,
        )
    });

    let mut message = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    message.diagnostics = Some(vec![rpi_ai::types::AssistantMessageDiagnostic {
        kind: "anthropic_input_transformations".to_owned(),
        timestamp: 1,
        error: None,
        details: Some(
            serde_json::json!({
                "transformations": [
                    {"type": "thinking_dropped", "reason": "prefix mismatch", "path": "/content/0"},
                    {"type": "thinking_dropped", "reason": "stale signature"},
                    {"type": "unrelated"}
                ]
            })
            .as_object()
            .cloned()
            .expect("details object"),
        ),
    }]);

    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(AgentMessage::Assistant(message)));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(
            rendered.contains(
                "Anthropic dropped 2 thinking blocks: prefix mismatch, stale signature (details in session)"
            ),
            "rendered: {rendered}"
        );

    // Gate off → nothing renders.
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let mut message = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    message.diagnostics = Some(vec![rpi_ai::types::AssistantMessageDiagnostic {
        kind: "anthropic_input_transformations".to_owned(),
        timestamp: 1,
        error: None,
        details: Some(
            serde_json::json!({
                "transformations": [
                    {"type": "thinking_dropped", "reason": "prefix mismatch"}
                ]
            })
            .as_object()
            .cloned()
            .expect("details object"),
        ),
    }]);
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(AgentMessage::Assistant(message)));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(
        !rendered.contains("Anthropic dropped"),
        "gate off must not render: {rendered}"
    );
}

/// V110-02 FR-A R3 (interactive-mode.ts:533-554, 4416-4432 @ fb0fe823):
/// the OpenAI reasoning-drop diagnostic renders with its own nouns and
/// reasons, and a count not above the previous response's is not
/// reported again (providers replay the withheld block on every request).
#[tokio::test]
async fn openai_reasoning_drop_notice_names_reasons_and_dedupes_against_previous_response() {
    use crate::core::settings_manager::NoticeKey;
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session()
        .settings_manager(|settings| settings.set_notice(NoticeKey::ReasoningDrops, true));

    let diagnostic = |count: usize| {
        let transformations: Vec<serde_json::Value> = (0..count)
                .map(|index| serde_json::json!({"type": "reasoning", "action": "removed", "reason": if index == 0 { "prefix_mismatch" } else { "turn_boundary" }}))
                .collect();
        rpi_ai::types::AssistantMessageDiagnostic {
            kind: "openai_input_transformations".to_owned(),
            timestamp: 1,
            error: None,
            details: Some(
                serde_json::json!({ "transformations": transformations })
                    .as_object()
                    .cloned()
                    .expect("details object"),
            ),
        }
    };

    // First response: one withheld reasoning item → notice.
    let mut first = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    first.diagnostics = Some(vec![diagnostic(1)]);
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(AgentMessage::Assistant(first)));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join(
        "
",
    );
    assert!(
        rendered.contains("OpenAI dropped 1 reasoning item: prefix_mismatch (details in session)"),
        "rendered: {rendered}"
    );

    // Persist the first response as the branch's previous assistant
    // message (message_end reaches the UI before persistence).
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let mut persisted = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
        persisted.diagnostics = Some(vec![diagnostic(1)]);
        manager
            .append_message(AgentMessage::Assistant(persisted))
            .expect("append first");
    }
    // Same count again → deduplicated; two items → new loss, both
    // reasons named.
    let mut replayed = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    replayed.diagnostics = Some(vec![diagnostic(1)]);
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(AgentMessage::Assistant(replayed)));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join(
        "
",
    );
    assert_eq!(
        rendered.matches("OpenAI dropped").count(),
        1,
        "same count is not reported again: {rendered}"
    );
    let mut more = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    more.diagnostics = Some(vec![diagnostic(2)]);
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(AgentMessage::Assistant(more)));
    ui.drain_events();
    let rendered = lock(&ui.chat_container).render(100).join(
        "
",
    );
    assert!(
        rendered.contains(
            "OpenAI dropped 2 reasoning items: prefix_mismatch, turn_boundary (details in session)"
        ),
        "rendered: {rendered}"
    );
}

// ---------------------------------------------------------------------
// Cache-miss notices (`maybeShowCacheMissNotice` + restore-path
// re-derivation, cache-stats port — V17-07 FR-A)
// ---------------------------------------------------------------------

/// Assistant message with explicit cache usage and cost, mirroring the
/// upstream `test/cache-stats.test.ts` fixtures.
fn assistant_turn(
    cache_read: u64,
    cache_write: u64,
    cost_cache_write: f64,
    timestamp: i64,
) -> AgentMessage {
    let mut message = assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
    message.usage = rpi_ai::types::Usage {
        input: 0,
        output: 10,
        cache_read,
        cache_write,
        total_tokens: 0,
        cost: rpi_ai::types::UsageCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: cost_cache_write,
            total: 0.0,
            total_from_provider: None,
        },
        ..Default::default()
    };
    message.timestamp = timestamp;
    AgentMessage::Assistant(message)
}

/// Upstream turn 1 + turn 2 in the session history; returns the
/// over-threshold miss message (105k tokens re-billed after 9m idle).
/// The `custom/m1` catalog price is 0, so the paid cache-write rate is
/// the whole difference: 105k * ($0.4125 / 110k) = ~$0.39.
fn append_cache_fixture(session: &AgentSession) -> AgentMessage {
    let session_manager = session.session_manager();
    let mut manager = lock(&session_manager);
    manager
        .append_message(user_message("turn 1"))
        .expect("append turn 1");
    manager
        .append_message(assistant_turn(0, 100_000, 0.375, 0))
        .expect("append turn 1 assistant");
    manager
        .append_message(assistant_turn(100_000, 5_000, 0.019, 60_000))
        .expect("append turn 2 assistant");
    drop(manager);
    assistant_turn(0, 110_000, 0.4125, 600_000)
}

/// Flip of the T14 gap-locking test: a message-end cache miss above the
/// display thresholds renders the notice (label + tokens + cost) behind
/// the `showCacheMissNotices` gate.
#[tokio::test]
async fn cache_miss_notice_renders_on_message_end() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session().settings_manager(|settings| {
        settings.set_notice(crate::core::settings_manager::NoticeKey::CacheMisses, true)
    });
    let miss = append_cache_fixture(&session);

    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(miss));
    ui.drain_events();

    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(
        rendered.contains("Cache miss after 9m idle"),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("105k tokens re-billed"),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("(~$0.39)"), "rendered: {rendered}");
}

/// Below both display thresholds (tokens < 20k and cost < $0.10) the
/// notice stays hidden.
#[tokio::test]
async fn cache_miss_notice_skips_below_display_thresholds() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session().settings_manager(|settings| {
        settings.set_notice(crate::core::settings_manager::NoticeKey::CacheMisses, true)
    });
    {
        let session_manager = session.session_manager();
        let mut manager = lock(&session_manager);
        manager
            .append_message(assistant_turn(0, 10_000, 0.0375, 0))
            .expect("append turn 1");
        manager
            .append_message(assistant_turn(10_000, 1_000, 0.00375, 60_000))
            .expect("append turn 2");
    }

    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(assistant_turn(
        0, 12_000, 0.045, 120_000,
    )));
    ui.drain_events();

    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(!rendered.contains("Cache miss"), "rendered: {rendered}");
}

/// The setting gate still suppresses the notice (default off).
#[tokio::test]
async fn cache_miss_notice_respects_the_gate() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    let miss = append_cache_fixture(&session);

    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("answer")],
        StopReason::Stop,
    )));
    ui.push(UiCommand::MessageEnd(miss));
    ui.drain_events();

    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(!rendered.contains("Cache miss"), "rendered: {rendered}");
}

/// Restore path: the transcript rebuild re-derives the misses from the
/// persisted entries and injects the notice after the paying message.
#[tokio::test]
async fn render_session_entries_re_injects_cache_miss_notice() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    ui.session().settings_manager(|settings| {
        settings.set_notice(crate::core::settings_manager::NoticeKey::CacheMisses, true)
    });
    let miss = append_cache_fixture(&session);
    lock(&session.session_manager())
        .append_message(miss)
        .expect("append miss");

    ui.render_initial_messages();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(
        rendered.contains("Cache miss after 9m idle"),
        "rendered: {rendered}"
    );
    let paid = rendered.rfind("answer").expect("assistant message");
    let notice = rendered
        .find("Cache miss after 9m idle")
        .expect("notice rendered");
    assert!(
        paid < notice,
        "notice follows the paying message: {rendered}"
    );
}

/// `/session` gains a "Cache Re-billed" line, distinct from the
/// cache-warming "Cache miss penalty" economics line. The cost line
/// renders even though the stats cost is zero (only the entry usage is
/// populated here).
#[tokio::test]
async fn session_command_reports_cache_re_billed() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    let miss = append_cache_fixture(&session);
    lock(&session.session_manager())
        .append_message(miss)
        .expect("append miss");

    ui.handle_session_command();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    assert!(
        rendered.contains("Cache Re-billed:"),
        "rendered: {rendered}"
    );
    assert!(
        rendered.contains("105,000 tokens, 1 miss"),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("$0.394"), "rendered: {rendered}");
}

/// Below the $0.0001 amount threshold the line shows tokens/misses only.
#[tokio::test]
async fn session_command_reports_cache_re_billed_without_amount() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    {
        let session_manager = session.session_manager();
        let mut manager = lock(&session_manager);
        manager
            .append_message(assistant_turn(0, 100_000, 0.0, 0))
            .expect("append turn 1");
        manager
            .append_message(assistant_turn(0, 110_000, 0.0, 60_000))
            .expect("append turn 2");
    }

    ui.handle_session_command();
    let rendered = lock(&ui.chat_container).render(100).join("\n");
    let start = rendered
        .find("Cache Re-billed:")
        .expect("Cache Re-billed line rendered");
    let line = rendered[start..].lines().next().unwrap_or("");
    assert!(
        line.contains("100,000 tokens, 1 miss"),
        "rendered: {rendered}"
    );
    assert!(!line.contains('$'), "no amount below $0.0001: {line:?}");
}

// ---------------------------------------------------------------------
// markdown.codeBlockIndent wiring (V17-07 FR-B)
// ---------------------------------------------------------------------

/// The interactive markdown theme reads `markdown.codeBlockIndent`
/// (default "  "), and `apply_theme` re-reads the current value.
#[tokio::test]
async fn interactive_markdown_theme_reads_code_block_indent() {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "markdown".to_owned(),
        serde_json::json!({"codeBlockIndent": "    "}),
    );
    let manager = crate::core::settings_manager::SettingsManager::in_memory(
        crate::core::settings_manager::Settings::from_map(fields),
        Default::default(),
    );
    let (mode, _terminal, _session) = mode_harness_with_settings(manager).await;
    let ui = &mode.ui_state;
    assert_eq!(
        lock(&ui.markdown_theme).code_block_indent.as_deref(),
        Some("    ")
    );

    // A fenced code block renders with the configured indent.
    use rpi_tui::tui::Component as _;
    let markdown = rpi_tui::components::markdown::Markdown::new(
        "```\nlet x = 1;\n```",
        0,
        0,
        Arc::clone(&lock(&ui.markdown_theme)),
        None,
        None,
    );
    let lines = markdown.render(80);
    let code_line = lines
        .iter()
        .find(|line| line.contains('x') && !line.contains("```"))
        .expect("code line rendered");
    let indent = code_line.chars().take_while(|c| *c == ' ').count();
    assert_eq!(
        indent, 4,
        "code line carries the four-space indent: {code_line:?}"
    );

    // apply_theme re-reads the current setting.
    ui.apply_theme(Arc::new(
        crate::core::themes::load_theme("dark", None).expect("dark theme"),
    ));
    assert_eq!(
        lock(&ui.markdown_theme).code_block_indent.as_deref(),
        Some("    ")
    );
}

/// Default keep: the config-level default (`"  "`) is byte-identical to
/// the previous hardcoded `None` fallback.
#[tokio::test]
async fn interactive_markdown_theme_defaults_to_two_space_indent() {
    let (mode, _terminal, _session) = mode_harness().await;
    assert_eq!(
        lock(&mode.ui_state.markdown_theme)
            .code_block_indent
            .as_deref(),
        Some("  ")
    );
}

// ---------------------------------------------------------------------
// Anthropic subscription-auth warning (V17-07 FR-C)
// ---------------------------------------------------------------------

const ANTHROPIC_WARNING: &str = "Anthropic subscription auth is active";

fn oauth_credential() -> rpi_ai::auth::types::Credential {
    rpi_ai::auth::types::Credential::OAuth(rpi_ai::auth::types::OAuthCredential {
        refresh: "refresh-token".to_owned(),
        access: "access-token".to_owned(),
        expires: i64::MAX,
        extra: serde_json::Map::new(),
    })
}

fn api_key_credential(key: &str) -> rpi_ai::auth::types::Credential {
    rpi_ai::auth::types::Credential::ApiKey(rpi_ai::auth::types::ApiKeyCredential {
        key: Some(key.to_owned()),
        env: None,
    })
}

/// V17-07 #67 fixture: the built-in anthropic catalog over an in-memory
/// credential store (the remote catalog overlay is disabled — offline).
async fn anthropic_auth_fixture(
    credential: Option<rpi_ai::auth::types::Credential>,
) -> (
    InteractiveMode,
    Arc<TestTerminal>,
    AgentSession,
    rpi_ai::types::Model,
) {
    use rpi_ai::auth::credential_store::InMemoryCredentialStore;
    use rpi_ai::auth::types::CredentialStore as _;
    let store = Arc::new(InMemoryCredentialStore::new());
    if let Some(credential) = credential {
        store
            .modify(
                "anthropic",
                Arc::new(move |_| {
                    let credential = credential.clone();
                    Box::pin(async move { Ok(Some(credential)) })
                }),
                None,
            )
            .await
            .expect("seed anthropic credential");
    }
    let runtime = crate::core::model_runtime::ModelRuntime::create(
        crate::core::model_runtime::CreateModelRuntimeOptions {
            catalog_base_url: Some("off".to_owned()),
            credentials: Some(store),
            auth_path: None,
            models_path: crate::core::model_runtime::ModelsPathInput::Disabled,
            ..Default::default()
        },
    )
    .await;
    let model = runtime
        .get_models(Some("anthropic"))
        .into_iter()
        .next()
        .expect("built-in anthropic catalog");
    let (mode, terminal, session) = mode_harness_with_model_runtime(runtime, model.clone()).await;
    (mode, terminal, session, model)
}

/// OAuth credential: the warning renders on the model switch and is not
/// repeated for the next switch in the same session.
#[tokio::test]
async fn anthropic_subscription_warning_renders_once_for_oauth() {
    let (mode, _terminal, _session, model) = anthropic_auth_fixture(Some(oauth_credential())).await;
    let search = format!("anthropic/{}", model.id);
    mode.ui_state.handle_model_command(&search).await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(rendered.contains(ANTHROPIC_WARNING), "rendered: {rendered}");

    mode.ui_state.handle_model_command(&search).await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert_eq!(
        rendered.matches(ANTHROPIC_WARNING).count(),
        1,
        "every-session-once: {rendered}"
    );
}

/// Subscription-style API key (`sk-ant-oat…`) also triggers the warning.
#[tokio::test]
async fn anthropic_subscription_warning_renders_for_subscription_key() {
    let (mode, _terminal, _session, model) =
        anthropic_auth_fixture(Some(api_key_credential("sk-ant-oat-123"))).await;
    mode.ui_state
        .handle_model_command(&format!("anthropic/{}", model.id))
        .await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(rendered.contains(ANTHROPIC_WARNING), "rendered: {rendered}");
}

/// A regular API key does not trigger the warning.
#[tokio::test]
async fn anthropic_subscription_warning_ignores_regular_key() {
    let (mode, _terminal, _session, model) =
        anthropic_auth_fixture(Some(api_key_credential("sk-ant-api-123"))).await;
    mode.ui_state
        .handle_model_command(&format!("anthropic/{}", model.id))
        .await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(
        !rendered.contains(ANTHROPIC_WARNING),
        "rendered: {rendered}"
    );
}

/// `warnings.anthropicExtraUsage = false` disables the warning.
#[tokio::test]
async fn anthropic_subscription_warning_respects_the_setting() {
    let (mode, _terminal, _session, model) = anthropic_auth_fixture(Some(oauth_credential())).await;
    mode.ui_state.session().settings_manager(|settings| {
        settings.set_warnings(&crate::core::settings_manager::WarningSettings {
            anthropic_extra_usage: Some(false),
        });
    });
    mode.ui_state
        .handle_model_command(&format!("anthropic/{}", model.id))
        .await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(
        !rendered.contains(ANTHROPIC_WARNING),
        "rendered: {rendered}"
    );
}

/// A non-anthropic model never triggers the warning.
#[tokio::test]
async fn anthropic_subscription_warning_ignores_non_anthropic_models() {
    let (mode, _terminal, session) = mode_harness().await;
    let _ = session
        .model_runtime()
        .set_runtime_api_key("custom", "sk-test-interactive")
        .await;
    mode.ui_state.handle_model_command("custom/m1").await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(
        !rendered.contains(ANTHROPIC_WARNING),
        "rendered: {rendered}"
    );
}

/// Auth lookup failure (no credential configured) is swallowed: no
/// warning and no error banner.
#[tokio::test]
async fn anthropic_subscription_warning_swallows_auth_lookup_failure() {
    let (mode, _terminal, _session, model) = anthropic_auth_fixture(None).await;
    mode.ui_state
        .maybe_warn_about_anthropic_subscription_auth(Some(model))
        .await;
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(
        !rendered.contains(ANTHROPIC_WARNING),
        "rendered: {rendered}"
    );
    assert!(!rendered.contains("Warning:"), "rendered: {rendered}");
}

/// Predicate: only the OAuth-style `sk-ant-oat` prefix counts.
#[test]
fn anthropic_subscription_auth_key_predicate_matches_oat_prefix() {
    assert!(is_anthropic_subscription_auth_key(Some("sk-ant-oat-123")));
    assert!(!is_anthropic_subscription_auth_key(Some("sk-ant-api-123")));
    assert!(!is_anthropic_subscription_auth_key(None));
}

// ---------------------------------------------------------------------
// Startup "What's New" block (V17-07 FR-D)
// ---------------------------------------------------------------------

/// Fresh session + new changelog entries → the startup block renders
/// after `showLoadedResources` (before the initial messages).
#[tokio::test]
async fn startup_notices_show_whats_new_for_fresh_sessions() {
    let (mut mode, _terminal, session) = mode_harness().await;
    session.settings_manager(|settings| settings.set_last_changelog_version("0.1.5"));
    mode.init().await;

    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(rendered.contains("What's New"), "rendered: {rendered}");
}

/// V18-12 FR-E: a prerelease `lastChangelogVersion` (e.g. the previous
/// RC) must not suppress the block. Same-base RC/RC and RC/stable folds
/// fall back to the current version's section once.
#[tokio::test]
async fn startup_notices_show_whats_new_for_rc_to_rc_on_the_same_base() {
    let (mut mode, _terminal, session) = mode_harness().await;
    let base = VERSION.split('-').next().unwrap_or(VERSION);
    // The previous RC on the same base must differ from the running build
    // (an exact match is deduplicated); the first RC of a base is the
    // lowest prerelease, so a `-rc.1` workspace uses `rc.0` as its
    // predecessor instead of itself.
    let previous = if VERSION == format!("{base}-rc.1") {
        format!("{base}-rc.0")
    } else {
        format!("{base}-rc.1")
    };
    session.settings_manager(|settings| {
        settings.set_last_changelog_version(&previous);
    });
    mode.init().await;

    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(rendered.contains("What's New"), "rendered: {rendered}");
    assert_eq!(rendered.matches("What's New").count(), 1);
}

/// A downgrade (last version newer than the running build) shows no
/// What's New block.
#[tokio::test]
async fn startup_notices_skip_downgrades() {
    let (mut mode, _terminal, session) = mode_harness().await;
    session.settings_manager(|settings| {
        settings.set_last_changelog_version("999.0.0");
    });
    mode.init().await;

    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(!rendered.contains("What's New"), "rendered: {rendered}");
    assert!(!rendered.contains("Updated to v"), "rendered: {rendered}");
}

/// `collapseChangelog = true` → condensed single line with the version
/// parsed from the markdown (fallback: the current version).
#[tokio::test]
async fn startup_notices_condense_when_collapse_changelog_is_set() {
    let (mut mode, _terminal, session) = mode_harness().await;
    session.settings_manager(|settings| {
        settings.set_last_changelog_version("0.1.5");
        settings.set_collapse_changelog(true);
    });
    mode.init().await;

    let first = crate::core::changelog::parse_changelog(crate::core::changelog::CHANGELOG_MD)
        .first()
        .cloned()
        .expect("embedded changelog has a top section");
    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(
        rendered.contains(&format!(
            "Updated to v{}.{}.{}.",
            first.major, first.minor, first.patch
        )),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("/changelog"), "rendered: {rendered}");
    assert!(!rendered.contains("What's New"), "rendered: {rendered}");
}

/// Resumed sessions (messages present) skip the block, like `/changelog`
/// does not auto-fire on restore.
#[tokio::test]
async fn startup_notices_skip_resumed_sessions() {
    let (mut mode, _terminal, session) = mode_harness().await;
    session.settings_manager(|settings| settings.set_last_changelog_version("0.1.5"));
    lock(&session.session_manager())
        .append_message(user_message("resume me"))
        .expect("append message");
    session.refresh_context();
    mode.init().await;

    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert!(!rendered.contains("What's New"), "rendered: {rendered}");
    assert!(!rendered.contains("Updated to v"), "rendered: {rendered}");
}

/// The startup block renders exactly once even when the mount path runs
/// twice (renderInitialMessages from session switches does not re-add).
#[tokio::test]
async fn startup_notices_render_once() {
    let (mut mode, _terminal, session) = mode_harness().await;
    session.settings_manager(|settings| settings.set_last_changelog_version("0.1.5"));
    mode.init().await;
    mode.ui_state.render_initial_messages();
    // A second init is a no-op (`is_initialized` guard).
    mode.init().await;

    let rendered = lock(&mode.ui_state.chat_container).render(120).join("\n");
    assert_eq!(
        rendered.matches("What's New").count(),
        1,
        "rendered: {rendered}"
    );
}

// ---------------------------------------------------------------------
// Theme hot reload (T12-S6; theme.ts:886-957)
// ---------------------------------------------------------------------

/// RAII env guard restoring the original value on drop.
struct EnvGuard {
    name: &'static str,
    original: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn with(name: &'static str, value: Option<&str>) -> Self {
        let original = std::env::var_os(name);
        match value {
            Some(value) => rpi_test_env::set_var(name, value),
            None => rpi_test_env::remove_var(name),
        }
        EnvGuard { name, original }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.original {
            Some(value) => rpi_test_env::set_var(self.name, value),
            None => rpi_test_env::remove_var(self.name),
        }
    }
}

/// A valid custom-theme JSON derived from the built-in dark theme.
fn custom_theme_json(name: &str) -> String {
    let mut theme = crate::core::themes::get_builtin_themes()
        .get("dark")
        .expect("builtin dark theme")
        .clone();
    theme.name = name.to_string();
    serde_json::to_string(&theme).expect("serialize theme json")
}

/// Bump a file's mtime (the watcher is mtime-based).
fn touch(path: &std::path::Path) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open theme file");
    file.set_times(std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()))
        .expect("set mtime");
}

/// Write a custom theme into the (env-overridden) global themes dir and
/// point the session's theme setting at it.
fn install_custom_theme(name: &str, session: &AgentSession) -> std::path::PathBuf {
    let themes_dir = crate::config::get_global_themes_dir();
    std::fs::create_dir_all(&themes_dir).expect("themes dir");
    let theme_file = themes_dir.join(format!("{name}.json"));
    std::fs::write(&theme_file, custom_theme_json(name)).expect("write theme file");
    session.settings_manager(|settings| settings.set_theme(name));
    theme_file
}

#[tokio::test]
async fn theme_changed_reloads_custom_theme_and_keeps_last_good_on_failure() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    // The watcher tests + the startup dialog tests override the
    // process-global agent dir env — serialize them.
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);

    let tmp = crate::modes::interactive::test_support::TempDir::new();
    let _agent_env = EnvGuard::with(
        crate::config::ENV_AGENT_DIR,
        Some(&tmp.path().join("agent").display().to_string()),
    );
    let theme_file = install_custom_theme("draintest", &session);

    let before = Arc::clone(&lock(&ui.theme));
    let before_md = Arc::clone(&lock(&ui.markdown_theme));
    ui.push(UiCommand::ThemeChanged);
    ui.drain_events();
    assert_eq!(
        lock(&ui.theme).name.as_deref(),
        Some("draintest"),
        "custom theme applied"
    );
    assert!(
        !Arc::ptr_eq(&before, &lock(&ui.theme)),
        "theme instance swapped"
    );
    assert!(
        !Arc::ptr_eq(&before_md, &lock(&ui.markdown_theme)),
        "markdown theme rebuilt"
    );

    // A broken file keeps the last successfully loaded theme
    // (theme.ts:921-932 ignores reload errors).
    std::fs::write(&theme_file, "{ not json").expect("write broken theme");
    touch(&theme_file);
    ui.push(UiCommand::ThemeChanged);
    ui.drain_events();
    assert_eq!(
        lock(&ui.theme).name.as_deref(),
        Some("draintest"),
        "last good theme retained after parse failure"
    );
}

/// V17-11 FR-C R2 (#71 item 2): a theme swap repaints the already-rendered
/// history and footer with the new palette (the lazy global-proxy
/// equivalent), and a mid-stream swap preserves the streaming component.
#[tokio::test]
async fn theme_swap_repaints_history_and_preserves_streaming() {
    let (mut mode, _terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    lock(&session.session_manager())
        .append_message(user_message("theme history"))
        .expect("append user");
    ui.render_initial_messages();
    ui.push(UiCommand::MessageStart(assistant_message(
        vec![text_content("streaming partial")],
        rpi_ai::types::StopReason::Pending,
    )));
    ui.drain_events();
    assert!(lock(&ui.streaming).is_some(), "streaming component mounted");

    let before_chat = lock(&ui.chat_container).render(120).join("\n");
    let before_footer = lock(&ui.footer).render(120).join("\n");
    let light =
        Arc::new(crate::core::themes::load_theme("light", None).expect("builtin light theme"));
    ui.apply_theme(light);
    let after_chat = lock(&ui.chat_container).render(120).join("\n");
    let after_footer = lock(&ui.footer).render(120).join("\n");

    assert!(
        after_chat.contains("theme history"),
        "history survives the rebuild: {after_chat}"
    );
    assert!(
        after_chat.contains("streaming partial"),
        "streaming tail preserved mid-stream: {after_chat}"
    );
    assert!(
        lock(&ui.streaming).is_some(),
        "streaming track still mounted"
    );
    assert_ne!(before_chat, after_chat, "history bytes use the new palette");
    assert_ne!(
        before_footer, after_footer,
        "footer repaints with the new palette"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn theme_watcher_thread_detects_file_changes_and_queues_reload() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);

    let tmp = crate::modes::interactive::test_support::TempDir::new();
    let _agent_env = EnvGuard::with(
        crate::config::ENV_AGENT_DIR,
        Some(&tmp.path().join("agent").display().to_string()),
    );
    let theme_file = install_custom_theme("watchertest", &session);

    let stop = Arc::new(AtomicBool::new(false));
    let watcher = crate::modes::interactive::theme_watcher::spawn_theme_watcher(
        mode.ui.clone(),
        Arc::clone(ui),
        Arc::clone(&stop),
    );

    // Bump the file repeatedly until the watcher's poll registers the
    // change and queues the reload command (bounded wait).
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut queued = false;
    while std::time::Instant::now() < deadline {
        touch(&theme_file);
        if !lock(&ui.event_queue).is_empty() {
            queued = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, AtomicOrdering::Relaxed);
    let _ = watcher.join();
    assert!(queued, "theme change queued a reload command");

    ui.drain_events();
    assert_eq!(
        lock(&ui.theme).name.as_deref(),
        Some("watchertest"),
        "reload applied by the drain"
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // test env-guard held across awaits
async fn init_auto_theme_applies_slash_setting_branch_without_pump() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    // The harness terminal never answers OSC/DSR queries and nothing
    // pumps, so detection resolves via the query deadline/backstop and
    // falls back to COLORFGBG/"dark" — either built-in branch is valid.
    session.settings_manager(|settings| settings.set_theme("light/dark"));
    mode.init_auto_theme().await;
    let name = lock(&ui.theme).name.clone();
    assert!(
        matches!(name.as_deref(), Some("dark" | "light")),
        "auto branch applied, got {name:?}"
    );
}

/// `applyTerminalColors` (theme-controller.ts:113-124): a report
/// regenerates the selected system theme and switches it to the reported
/// appearance (V16-10 FR-C; the harness stands in for the OSC mock pump).
#[tokio::test]
async fn apply_terminal_colors_regenerates_the_system_theme() {
    let (mode, _terminal, session) = mode_harness().await;
    let ui = &mode.ui_state;
    session.settings_manager(|settings| settings.set_theme("system"));
    *lock(&ui.theme_setting_override) = Some("system".to_string());

    ui.apply_terminal_colors(rpi_tui::terminal_colors::TerminalColors {
        background: Some(rpi_tui::terminal_colors::RgbColor {
            r: 40,
            g: 42,
            b: 54,
        }),
        foreground: Some(rpi_tui::terminal_colors::RgbColor {
            r: 248,
            g: 248,
            b: 242,
        }),
        palette: None,
    });

    let theme = lock(&ui.theme).clone();
    assert_eq!(theme.name.as_deref(), Some("system"));
    assert_eq!(theme.appearance(), crate::core::themes::TerminalTheme::Dark);
    // Body text uses the terminal's reported foreground (OSC 10 default).
    assert_eq!(theme.get_fg_ansi("text"), "\x1b[39m");
    // Cleanup the process-global terminal state.
    crate::core::themes::set_terminal_colors(rpi_tui::terminal_colors::TerminalColors::default());
}

// ---------------------------------------------------------------------
// T12-S7a: self-check list completion
// ---------------------------------------------------------------------

/// Large-session performance benchmark (T12 self-check list "large-session
/// performance"): full rebuild + render of 1k+ messages, asserting completion
/// within a loose time limit and printing the benchmark numbers.
#[tokio::test]
async fn large_session_render_initial_messages_completes() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // 600 user/assistant pairs (with long markdown and code blocks) ≈ 1200 entries.
    {
        let manager = ui.session().session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..600 {
            manager
                .append_message(user_message(&format!(
                    "Question {i}: what is the meaning of life, the universe and everything? "
                )))
                .expect("append user");
            manager
                    .append_message(assistant_message(
                        vec![
                            text_content(&format!(
                                "Answer {i}: **bold** and *italic* and `inline` with a long paragraph that wraps many times: {}",
                                "lorem ipsum dolor sit amet ".repeat(20)
                            )),
                            text_content(&format!(
                                "```rust\nfn main() {{ println!(\"answer {i}\"); }}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |"
                            )),
                        ],
                        StopReason::Stop,
                    ))
                    .expect("append assistant");
        }
    }

    let build_start = std::time::Instant::now();
    ui.render_initial_messages();
    let build_elapsed = build_start.elapsed();
    let children = lock(&ui.chat_container).children.len();
    assert!(children >= 1200, "children: {children}");

    let render_start = std::time::Instant::now();
    let lines = lock(&ui.chat_container).render(80);
    let render_elapsed = render_start.elapsed();
    assert!(!lines.is_empty());

    println!(
        "PERF large_session: build={build_elapsed:?} render={render_elapsed:?} children={children} lines={}",
        lines.len()
    );
    // Loose upper bound: normal machines should be far below this (see the report
    // for the benchmark numbers; when the measurement output is invisible due to
    // RUST_LOG/test capture, the test duration is the measure).
    assert!(build_elapsed.as_secs() < 30, "initial build must complete");
    assert!(render_elapsed.as_secs() < 10, "full render must complete");
}

/// Render-throttle coalescing (T12 self-check list "throttle does not drop
/// frames"): consecutive request_render calls coalesce into one deadline, consumed
/// by a single tick.
#[test]
fn render_throttle_coalesces_requests() {
    let tui = TuiMainScreen::new(Box::new(TestTerminal::new()));
    for _ in 0..10 {
        tui.request_render(false);
    }
    assert!(tui.next_deadline().is_some(), "one coalesced deadline");
    tui.tick(std::time::Instant::now());
    assert!(
        !tui.has_pending_work(),
        "single tick drains the coalesced render"
    );
    // A second burst coalesces the same way.
    tui.request_render(false);
    tui.tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    assert!(!tui.has_pending_work());
}

/// VT-driven message-queue/editor scenario (T12 self-check list "message queue VT
/// driven"): steer enqueues → pending render → Alt+Up coalesces and fills back →
/// Escape clears → input submits.
#[tokio::test]
async fn vt_driven_queue_and_editor_scenario() {
    install_global_keybindings();
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // Mimic enqueueing mid-stream (session.steer queues directly; no real
    // streaming needed).
    let _ = ui
        .session()
        .steer("steer message", None, InputSource::Interactive)
        .await;
    ui.update_pending_messages_display();
    let pending = lock(&ui.pending_messages_container).render(60).join("\n");
    assert!(
        pending.contains("Steering: steer message"),
        "pending: {pending}"
    );
    assert!(
        pending.contains("to edit all queued messages"),
        "pending: {pending}"
    );

    // Alt+Up (legacy sequence \x1bp) queues a Dequeue via TUI dispatch; the test
    // has no driver thread, so a manual drain applies it.
    terminal.feed("\u{1b}p");
    ui.ui.tick(std::time::Instant::now());
    ui.drain_events();
    let text = lock(&ui.editor).get_text();
    assert!(text.contains("steer message"), "editor: {text:?}");
    assert!(
        ui.session().get_steering_messages().is_empty(),
        "queue drained"
    );

    // Escape (editor non-empty, not bash mode) → cleared via dispatch + drain? —
    // when text is being typed, CustomEditor dispatches Escape to the base editor,
    // which does nothing without text; here the Escape command is driven directly to
    // verify the bash-mode clearing path.
    lock(&ui.editor).set_text("!draft bash");
    *lock(&ui.is_bash_mode) = true;
    terminal.feed("\u{1b}");
    ui.ui.tick(std::time::Instant::now());
    ui.drain_events();
    assert_eq!(lock(&ui.editor).get_text(), "", "bash mode cleared");
    assert!(!*lock(&ui.is_bash_mode));

    // Input + Enter: dispatch drives submit_value (clears the editor + callback
    // into the channel).
    terminal.feed("hello");
    ui.ui.tick(std::time::Instant::now());
    assert_eq!(lock(&ui.editor).get_text(), "hello");
    terminal.feed("\r");
    ui.ui.tick(std::time::Instant::now());
    assert_eq!(lock(&ui.editor).get_text(), "", "submit clears editor");
}

/// Regression: after a hot switch to fullscreen, keyboard input must
/// still reach the editor (post-switch input loss; PTY-verified against
/// the real terminal path).
#[tokio::test]
async fn switch_tui_mode_to_fullscreen_input_reaches_editor() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    terminal.feed("abc");
    ui.ui.tick(std::time::Instant::now());
    assert_eq!(lock(&ui.editor).get_text(), "abc", "regular input works");

    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen, "switched");

    terminal.feed("x");
    ui.ui.tick(std::time::Instant::now());
    assert_eq!(
        lock(&ui.editor).get_text(),
        "abcx",
        "fullscreen input works after hot switch"
    );
    mode.shutdown().await;
}

/// #8919 (`f53ac1135` "collapse empty fullscreen footers"): a footer
/// that renders zero lines must not reserve a blank row in the
/// fullscreen dock. Upstream lowered the chat-viewport footer entry's
/// `minSize` from 1 to 0; the rpi dock footer entry follows
/// (`min_size: Some(0.0)`). The zero-render footer is modeled by
/// replacing the footer region's content with an empty `column` (an
/// empty box renders zero lines).
#[tokio::test]
async fn fullscreen_zero_line_footer_reserves_no_blank_row() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let (footer_region, empty_footer, render_handle) = {
        let ui = &mode.ui_state;
        (
            lock(&ui.footer_region).clone().expect("footer region"),
            crate::modes::interactive::component_tree::component_from_tree(
                &serde_json::json!({"type": "column", "props": {}}),
                &Arc::clone(&lock(&ui.theme)),
            ),
            ui.render_handle.clone(),
        )
    };
    *lock(&footer_region) = empty_footer;
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));

    let ui = &mode.ui_state;
    let root = lock(&ui.fullscreen_layout_root)
        .clone()
        .expect("fullscreen layout root");
    let frame = rpi_tui::layout::render_layout_frame(&root, 80, 24, render_handle);

    fn find_box<'a>(
        node: &'a rpi_tui::layout::LayoutBox,
        region: &rpi_tui::tui::SharedComponent,
    ) -> Option<&'a rpi_tui::layout::LayoutBox> {
        if std::sync::Arc::ptr_eq(&node.component, region) {
            return Some(node);
        }
        node.children
            .iter()
            .find_map(|child| find_box(child, region))
    }

    let footer_box = find_box(&frame.root, &footer_region)
        .expect("footer region present in the fullscreen layout");
    assert_eq!(
        footer_box.rect.height, 0,
        "zero-line footer must not reserve a blank row"
    );
    mode.shutdown().await;
}

/// V16-05 FR-B R2/R3: the built-in footer renders the `⏸ plan` badge in
/// Plan mode, and `ui.setFooter` (`statusline` replace) swaps the whole
/// built-in footer region out of the tree — the badge cannot duplicate.
#[tokio::test]
async fn plan_badge_is_replaced_not_duplicated() {
    use crate::core::permission_mode::PermissionMode;
    use rpi_ext_host::api::UiBridge;

    let (mut mode, _terminal, session) = mode_harness().await;
    mode.init().await;
    // The structural tree assertions below target the regular renderer.
    if mode.ui_state.ui.mode() != rpi_tui::tui::TuiMode::Regular {
        assert!(mode.switch_tui_mode(rpi_tui::tui::TuiMode::Regular, false, false));
    }
    let ui = &mode.ui_state;

    // Interactive gate + Plan state: the badge is present.
    session.set_permission_mode(PermissionMode::Plan);
    let badge_visible = |ui: &InteractiveUi| {
        lock(&ui.footer)
            .render(120)
            .iter()
            .any(|line| line.contains("⏸ plan"))
    };
    assert!(
        badge_visible(ui),
        "Plan badge must render in the built-in footer"
    );

    let footer_region = lock(&ui.footer_region).clone().expect("footer region");
    assert!(
        ui.ui
            .children()
            .iter()
            .any(|child| Arc::ptr_eq(child, &footer_region)),
        "built-in footer region is mounted"
    );

    // statusline `replace`: the entire built-in footer region leaves the
    // tree, so the badge cannot appear next to the extension footer.
    let bridge = ui_bridge::InteractiveUiBridge::new(ui);
    bridge.set_footer(Some(serde_json::json!({
        "type": "text", "props": {"text": "STATUSLINE"}
    })));
    assert!(
        !ui.ui
            .children()
            .iter()
            .any(|child| Arc::ptr_eq(child, &footer_region)),
        "the built-in footer must be swapped out under replace"
    );

    // Restoring brings the built-in footer (and its badge) back.
    bridge.set_footer(None);
    assert!(
        ui.ui
            .children()
            .iter()
            .any(|child| Arc::ptr_eq(child, &footer_region)),
        "restoring re-mounts the built-in footer"
    );
    assert!(badge_visible(ui));
    mode.shutdown().await;
}

/// V16-05 FR-B R1: the `app.mode.cycle` keybinding (`shift+tab`) drives
/// the same authority as the API — feeding the key toggles the session
/// mode, and `app.thinking.cycle` no longer reacts to `shift+tab`.
#[tokio::test]
async fn shift_tab_cycles_permission_mode() {
    use crate::core::permission_mode::PermissionMode;

    // The `app.*` keybinding ids live in the process-global registry
    // (`get_keybindings`); production installs it at startup, tests that
    // feed keys must do the same (the other key-feeding tests do).
    install_global_keybindings();
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    assert_eq!(session.permission_mode(), PermissionMode::Default);

    // Kitty-protocol shift+tab (`rpi_tui::keys` parses this sequence).
    terminal.feed("\x1b[27;2;9~");
    mode.ui_state.ui.tick(std::time::Instant::now());
    assert_eq!(session.permission_mode(), PermissionMode::Plan);

    terminal.feed("\x1b[27;2;9~");
    mode.ui_state.ui.tick(std::time::Instant::now());
    assert_eq!(session.permission_mode(), PermissionMode::Default);
    mode.shutdown().await;
}

/// Regression: the real /settings flow — switch with the selector
/// mounted, then close it and type. Covers the editor-container content
/// swap keeping the selector visible and focusable across the switch.
/// The `app.message.copy` fork matrix (interactive-mode.ts:6134-6165 @
/// 9841914, 4e4949299): `preferSelection` copies the active fullscreen
/// selection only when copyOnSelect is OFF and a selection exists;
/// otherwise the last assistant message. Also covers the
/// `fullscreenCopyOnSelect` construction wiring (tui-renderer.ts:36) and
/// the settings runtime toggle (interactive-mode.ts:4774-4776).
#[tokio::test]
async fn copy_command_prefer_selection_fork_matrix() {
    use base64::Engine as _;

    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    // Hermetic headless-Linux env: the empty platform-command list makes
    // OSC 52 the deterministic route on every host (a desktop with a
    // real xclip would otherwise copy locally and emit none).
    *lock(&ui.clipboard_env_override) = Some(crate::modes::interactive::clipboard::ClipboardEnv {
        platform: crate::modes::interactive::clipboard::ClipboardPlatform::Linux,
        remote_session: false,
        termux: false,
        wayland: false,
        x11: false,
        wsl: false,
        windows_terminal: false,
    });
    // An assistant message on the agent backs the message-copy path; the
    // selection target is whatever the transcript renders (the header
    // row suffices).
    ui.session().agent().set_messages(vec![assistant_message(
        vec![text_content("assistant-secret")],
        StopReason::Stop,
    )]);
    let message_osc52 = format!(
        "\x1b]52;c;{}\x07",
        base64::engine::general_purpose::STANDARD.encode("assistant-secret")
    );
    let osc52_count = || -> usize {
        terminal
            .writes()
            .split("\x1b]52;c;")
            .count()
            .saturating_sub(1)
    };
    let latest_osc52_payload = || -> String {
        let writes = terminal.writes();
        writes
            .rsplit_once("\x1b]52;c;")
            .map(|(_, rest)| rest.split('\x07').next().unwrap_or_default().to_string())
            .unwrap_or_default()
    };

    // Switch to fullscreen (reads the default fullscreenCopyOnSelect=true
    // at construction, interactive-mode.ts:825).
    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen);
    assert!(ui.ui.get_copy_on_select(), "default copyOnSelect is on");
    // First frame so the fullscreen selection paths have screen content.
    ui.ui.render_now(false);

    // (copyOnSelect on, no selection) → message path.
    ui.handle_copy_command(true);
    assert_eq!(osc52_count(), 1);
    assert!(terminal.writes().contains(&message_osc52));

    // Runtime toggle off via the settings change
    // (interactive-mode.ts:4774-4776).
    crate::modes::interactive::interactive_mode::commands_selectors::apply_settings_change(
            ui,
            crate::modes::interactive::components::settings_selector::SettingsChange::FullscreenCopyOnSelect(false),
        );
    assert!(!ui.ui.get_copy_on_select());
    assert!(!session.settings_manager(|s| s.get_fullscreen_copy_on_select()));

    // (copyOnSelect off, no selection) → still the message path.
    ui.handle_copy_command(true);
    assert_eq!(osc52_count(), 2);
    assert!(terminal.writes().contains(&message_osc52));

    // Make a fullscreen selection over the transcript's first row
    // (press/drag/release SGR mouse); with copyOnSelect off the release
    // leaves it active.
    terminal.feed("\x1b[<0;1;2M");
    terminal.feed("\x1b[<32;40;2M");
    terminal.feed("\x1b[<0;40;2m");
    ui.ui.tick(std::time::Instant::now());
    assert!(
        ui.ui.has_active_selection(),
        "selection must survive release with copyOnSelect disabled"
    );

    // (copyOnSelect off, selection) → SELECTION path: a new OSC 52 whose
    // payload is not the assistant message.
    ui.handle_copy_command(true);
    assert_eq!(osc52_count(), 3);
    let payload = latest_osc52_payload();
    assert_ne!(payload, "", "selection copy emitted an OSC 52");
    let payload_text = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(payload.as_bytes())
            .unwrap_or_default(),
    )
    .unwrap_or_default();
    assert_ne!(payload_text, "assistant-secret");
    assert!(
        !payload_text.trim().is_empty(),
        "selection text is a rendered screen line: {payload_text:?}"
    );
    mode.shutdown().await;
}

// V17-05 FR-D (#10567): a transcript rebuild drops the fullscreen
// selection and multi-click state (interactive-mode.ts:4096).
#[tokio::test]
async fn transcript_rebuild_drops_the_fullscreen_selection() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen);
    ui.ui.render_now(false);

    // Press/drag/release over the transcript creates an active selection
    // (copyOnSelect is off after `/settings`, or the release would copy
    // and clear it — either way this sequence leaves the selection, as
    // the copy-path matrix test shows).
    terminal.feed("\x1b[<0;1;2M");
    terminal.feed("\x1b[<32;40;2M");
    terminal.feed("\x1b[<0;40;2m");
    ui.ui.tick(std::time::Instant::now());
    assert!(ui.ui.has_active_selection(), "selection established");

    ui.rebuild_chat_from_messages();
    assert!(
        !ui.ui.has_active_selection(),
        "render_session_entries resets the selection (#10567)"
    );
    mode.shutdown().await;
}

#[tokio::test]
async fn switch_tui_mode_with_settings_selector_mounted() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // /settings opens: selector swaps in for the editor region + focus.
    InteractiveUi::show_settings_selector(ui);
    let focused = ui.ui.get_focused_component();
    assert!(focused.is_some(), "selector focused");

    // Change tui-mode through the deferred drain path.
    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen, "switched");

    // Selector still receives input (e.g. j/k navigation does not panic).
    terminal.feed("j");
    ui.ui.tick(std::time::Instant::now());

    // Close the selector (Esc → on_cancel → hide_selector).
    ui.hide_selector();
    terminal.feed("x");
    ui.ui.tick(std::time::Instant::now());
    assert_eq!(
        lock(&ui.editor).get_text(),
        "x",
        "editor receives input after selector closes post-switch"
    );
    mode.shutdown().await;
}

/// /tree three branches (T12 self-check list): user → leaf=parent + text fill-back
/// (UI integration).
#[tokio::test]
async fn tree_select_user_message_restores_leaf_and_editor_text() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("root question"))
            .expect("append");
        manager
            .append_message(assistant_message(
                vec![text_content("root answer")],
                StopReason::Stop,
            ))
            .expect("append");
        manager
            .append_message(user_message("follow-up question"))
            .expect("append");
    }
    InteractiveUi::show_tree_selector(&Arc::clone(&mode.ui_state), None);
    assert!(lock(&ui.active_selector).is_some());

    // Initially the leaf (follow-up) is selected — selecting the leaf itself is a
    // no-op (upstream 4652-4656); Up twice to the first user (root question), then
    // Enter.
    terminal.feed("\u{1b}[A");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\u{1b}[A");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\r");
    ui.ui.tick(std::time::Instant::now());
    choose_no_summary(&terminal, ui).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert!(lock(&ui.active_selector).is_none(), "selector closed");
    // leaf = the selected user's parent (one of the SDK seed entries).
    let leaf = lock(&session.session_manager())
        .get_leaf_id()
        .map(str::to_owned);
    let entries = lock(&session.session_manager()).get_entries();
    let first_user_parent = entries
        .iter()
        .find_map(|e| match e.known() {
            Some(rpi_agent::session::SessionEntry::Message(m))
                if matches!(m.message, AgentMessage::User(_)) =>
            {
                Some(e.parent_id().map(str::to_owned))
            }
            _ => None,
        })
        .expect("first user entry");
    assert_eq!(
        leaf.as_deref(),
        first_user_parent.as_deref(),
        "leaf moved to the user message's parent"
    );
    // The editor fills back the selected user's text (when the editor is empty).
    let text = lock(&ui.editor).get_text();
    assert!(text.contains("root question"), "editor: {text:?}");
}

/// /tree three branches: root user (built after reset_leaf, parent=None) → leaf
/// reset.
#[tokio::test]
async fn tree_select_root_user_resets_leaf() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        // Clear the leaf formed by the SDK seed entries so the next user becomes a
        // true root node.
        manager.reset_leaf();
        manager
            .append_message(user_message("root question"))
            .expect("append");
        manager
            .append_message(assistant_message(
                vec![text_content("root answer")],
                StopReason::Stop,
            ))
            .expect("append");
    }
    InteractiveUi::show_tree_selector(&Arc::clone(&mode.ui_state), None);
    // Select the assistant (leaf) → Up to the root user → Enter; the ask
    // selector then defaults to "No summary".
    terminal.feed("\u{1b}[A");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\r");
    ui.ui.tick(std::time::Instant::now());
    choose_no_summary(&terminal, ui).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let leaf = lock(&session.session_manager())
        .get_leaf_id()
        .map(str::to_owned);
    assert!(leaf.is_none(), "root user resets the leaf, got {leaf:?}");
    let text = lock(&ui.editor).get_text();
    assert!(text.contains("root question"), "editor: {text:?}");
}

/// /tree three branches: assistant → moving the leaf leaves it empty (no editor
/// fill-back).
#[tokio::test]
async fn tree_select_assistant_moves_leaf_without_editor_text() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("root question"))
            .expect("append");
        manager
            .append_message(assistant_message(
                vec![text_content("root answer")],
                StopReason::Stop,
            ))
            .expect("append");
    }
    InteractiveUi::show_tree_selector(&Arc::clone(&mode.ui_state), None);
    // Selecting the assistant (leaf) → Enter is a no-op (Already at this point);
    // Up to user then Down back to assistant? — selecting the assistant directly:
    // the initial selection is already the leaf, so Enter hits "Already at this
    // point". Instead, Up to select the user, then Down back to the assistant.
    terminal.feed("\u{1b}[A");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\u{1b}[B");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\r");
    ui.ui.tick(std::time::Instant::now());
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // The leaf is still the assistant (moved onto itself) and the editor is not
    // filled back.
    let entries = lock(&session.session_manager()).get_entries();
    let assistant_id = entries
        .iter()
        .find_map(|e| match e.known() {
            Some(rpi_agent::session::SessionEntry::Message(m))
                if matches!(m.message, AgentMessage::Assistant(_)) =>
            {
                Some(e.id().to_string())
            }
            _ => None,
        })
        .expect("assistant entry");
    let leaf = lock(&session.session_manager())
        .get_leaf_id()
        .map(str::to_owned);
    assert_eq!(leaf.as_deref(), Some(assistant_id.as_str()));
    assert_eq!(
        lock(&ui.editor).get_text(),
        "",
        "assistant leaves editor empty"
    );
}

/// /tree three branches: custom_message → leaf=parent + text fill-back.
#[tokio::test]
async fn tree_select_custom_message_restores_leaf_and_editor_text() {
    let (mut mode, terminal, session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("root question"))
            .expect("append");
        manager
            .append_custom_message_entry(
                "test.type",
                rpi_ai::types::UserContent::Text("custom payload".to_string()),
                true,
                None,
            )
            .expect("append custom");
    }
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(assistant_message(
                vec![text_content("tail")],
                StopReason::Stop,
            ))
            .expect("append assistant tail");
    }
    InteractiveUi::show_tree_selector(&Arc::clone(&mode.ui_state), None);
    // leaf=tail assistant → Up to the custom → Enter (then "No summary").
    terminal.feed("\u{1b}[A");
    ui.ui.tick(std::time::Instant::now());
    terminal.feed("\r");
    ui.ui.tick(std::time::Instant::now());
    choose_no_summary(&terminal, ui).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // leaf = the custom's parent (root user); the editor fills back the custom text.
    let leaf = lock(&session.session_manager())
        .get_leaf_id()
        .map(str::to_owned);
    let entries = lock(&session.session_manager()).get_entries();
    let custom_parent = entries
        .iter()
        .find_map(|e| match e.known() {
            Some(rpi_agent::session::SessionEntry::CustomMessage(_)) => {
                Some(e.parent_id().map(str::to_owned))
            }
            _ => None,
        })
        .expect("custom entry");
    assert_eq!(
        leaf.as_deref(),
        custom_parent.as_deref(),
        "leaf moved to custom's parent"
    );
    let text = lock(&ui.editor).get_text();
    assert!(text.contains("custom payload"), "editor: {text:?}");
}

/// T12-S7b: the M5-mandatory scripted smoke — full-path VT end-to-end through the
/// run loop: startup → bash question → shortcuts → Ctrl+D exit → terminal restore.
/// Real-machine streaming/abort paths remain manual smoke (no tty/provider-key
/// environment).
#[tokio::test]
async fn run_loop_end_to_end_vt_smoke() {
    install_global_keybindings();
    let (mut mode, terminal, _session) = mode_harness().await;
    // run()'s future is not Send (unsubscribe slots etc.) — drive it with a
    // dedicated thread + current_thread runtime (production uses the main tokio
    // task; semantics are the same).
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(async move {
            mode.run().await;
        });
    });
    // Wait for init + the driver thread to start.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(terminal.is_started(), "terminal started by run()");

    // The "question": a bash command goes through the input channel → run loop →
    // execution.
    terminal.feed("!echo vt-e2e\r");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    // Shortcut: a single Ctrl+C clears the editor (does not exit) — fed separately
    // so  becomes its own dispatch.
    terminal.feed("draft");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    terminal.feed("\u{3}");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Ctrl+D exit: dispatch → shutdown signal → run loop winds down.
    terminal.feed("\u{4}");
    tokio::time::timeout(std::time::Duration::from_secs(5), async move {
        handle.join().expect("run thread")
    })
    .await
    .expect("run loop exits after Ctrl+D");

    // Exit restore: the terminal stop is called (raw mode restored).
    assert!(!terminal.is_started(), "terminal restored on shutdown");
}

/// KI-28 (N-1 of the rc.4 review): a component that panics in `render`
/// must end the driver loop with a recorded crash instead of killing the
/// thread where it happened. Real path: `TuiHandle::pump` renders the
/// root container, the panicking child unwinds through it, the loop
/// catches the payload.
#[tokio::test]
async fn driver_loop_records_a_render_panic_and_stops() {
    struct PanicOnRender;
    impl Component for PanicOnRender {
        fn render(&self, _width: usize) -> Vec<String> {
            panic!("driver crash test: render panicked");
        }
    }
    let (mode, _terminal, _session) = mode_harness().await;
    mode.ui.start();
    mode.ui
        .add_child(shared_component_from_boxed(Box::new(PanicOnRender)));
    mode.ui.request_render(true);
    let crash: driver::DriverCrashCell = Arc::new(Mutex::new(None));
    let stop = AtomicBool::new(false);
    let crashed = driver::run_driver_loop(&mode.ui, &mode.ui_state, &stop, &crash);
    assert!(crashed, "the loop reports the crash");
    let recorded = lock(&crash).clone().expect("the crash is recorded");
    assert_eq!(recorded.message, "driver crash test: render panicked");
    assert!(
        !stop.load(AtomicOrdering::Relaxed),
        "the stop flag is not what ended the loop"
    );
    // The renderer lock recovered from the panic: the TUI stops cleanly.
    mode.ui.stop(TuiStopOptions::default());
}

/// KI-28: once the crash is recorded the run loop ends on its next
/// command. The signal rides the shutdown watch (the driver sends on it
/// so an in-flight prompt aborts like on SIGTERM); a change consumed by
/// `prompt_or_shutdown` must not leave the loop running afterwards.
#[tokio::test]
async fn next_command_ends_the_loop_after_a_driver_crash_or_a_consumed_shutdown() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    *lock(&mode.driver_crash) = Some(driver::DriverCrash {
        message: "boom".into(),
        report: None,
    });
    let command = tokio::time::timeout(Duration::from_secs(1), mode.next_command()).await;
    assert!(
        command.is_ok_and(|command| command.is_none()),
        "the loop ends on the recorded crash"
    );

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.ui_state
        .shutdown_tx
        .send(true)
        .expect("signal shutdown");
    mode.shutdown_rx
        .changed()
        .await
        .expect("consume the change");
    let command = tokio::time::timeout(Duration::from_secs(1), mode.next_command()).await;
    assert!(
        command.is_ok_and(|command| command.is_none()),
        "the loop ends on a shutdown whose change was already consumed"
    );
}

// ---------------------------------------------------------------------
// T15 W4: InteractiveUiBridge VT tests
// ---------------------------------------------------------------------

#[tokio::test]
async fn w4_bridge_select_dialog_roundtrip_and_timeout() {
    use rpi_ext_host::api::UiBridge;
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let bridge = Arc::new(bridge);

    // select: the dialog mounts at the editor position; Enter resolves to the
    // option value.
    let b = bridge.clone();
    let task = tokio::spawn(async move {
        b.select("Pick one", &["Allow".to_owned(), "Block".to_owned()], None)
            .await
    });
    for _ in 0..100 {
        if lock(&mode.ui_state.active_selector).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let selector = lock(&mode.ui_state.active_selector)
        .clone()
        .expect("selector mounted");
    lock(&selector).handle_input("\r");
    assert_eq!(task.await.expect("task"), Some("Allow".to_owned()));
    // The dialog closes and the editor resets.
    assert!(lock(&mode.ui_state.active_selector).is_none());

    // confirm goes through the Yes/No selector (interactive-mode.ts:2262-2269).
    let b = bridge.clone();
    let task = tokio::spawn(async move { b.confirm("Sure?", "really", None).await });
    for _ in 0..100 {
        if lock(&mode.ui_state.active_selector).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let selector = lock(&mode.ui_state.active_selector)
        .clone()
        .expect("confirm mounted");
    lock(&selector).handle_input("\r");
    assert!(task.await.expect("task"));

    // timeout: resolves the default value automatically and closes.
    let b = bridge.clone();
    let task = tokio::spawn(async move {
        b.select(
            "t",
            &["x".to_owned()],
            Some(rpi_ext_host::api::UiDialogOptions {
                timeout: Some(40),
                ..Default::default()
            }),
        )
        .await
    });
    assert_eq!(task.await.expect("task"), None);
    assert!(lock(&mode.ui_state.active_selector).is_none());
    mode.shutdown().await;
}

/// ADR-0041 / b4afdddf: concurrent extension dialogs form a stack. The
/// second dialog supersedes the first but does not settle it; closing the
/// top restores the previous one, and closing the last restores the
/// editor. Both promises settle in order.
#[tokio::test]
async fn w4_dialog_stack_restores_previous_and_settles_both() {
    use rpi_ext_host::api::{HasOverlayState, UiBridge};
    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("condition not reached");
    }

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));

    let a = bridge.clone();
    let task_a = tokio::spawn(async move { a.select("A", &["a".to_owned()], None).await });
    wait_until(|| lock(&mode.ui_state.selector_stack).len() == 1).await;
    assert_eq!(
        bridge.has_overlay(),
        HasOverlayState {
            visible: true,
            capturing: true
        }
    );

    let b = bridge.clone();
    let task_b = tokio::spawn(async move { b.select("B", &["b".to_owned()], None).await });
    wait_until(|| lock(&mode.ui_state.selector_stack).len() == 2).await;
    // Top is B and A is still pending.
    assert!(!task_a.is_finished(), "A must not settle when B opens");
    let top_b = lock(&mode.ui_state.selector_stack)
        .last()
        .map(|frame| frame.entry.clone())
        .expect("B frame");
    lock(&top_b).handle_input("\r");
    assert_eq!(task_b.await.expect("join"), Some("b".to_owned()));
    assert!(!task_a.is_finished(), "A stays pending after B closes");
    assert_eq!(lock(&mode.ui_state.selector_stack).len(), 1);
    // A is visible again and still capturing.
    assert_eq!(
        bridge.has_overlay(),
        HasOverlayState {
            visible: true,
            capturing: true
        }
    );

    let top_a = lock(&mode.ui_state.selector_stack)
        .last()
        .map(|frame| frame.entry.clone())
        .expect("A frame");
    lock(&top_a).handle_input("\r");
    assert_eq!(task_a.await.expect("join"), Some("a".to_owned()));
    assert!(lock(&mode.ui_state.selector_stack).is_empty());
    assert_eq!(bridge.has_overlay(), HasOverlayState::default());
    mode.shutdown().await;
}

/// ADR-0041: `ui.hasOverlay` counts visible capturing/non-capturing
/// overlay components, excludes hidden and inline-only components, and
/// never turns a non-capturing HUD into `capturing`.
#[tokio::test]
async fn c1_has_overlay_tracks_capture_hidden_and_inline_components() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{MountOptions, OverlayOptions};

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState::default(),
        "empty session"
    );

    let capturing = bridge
        .mount_component("ext", MountOptions::default())
        .await
        .expect("capturing overlay");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: true
        }
    );
    bridge
        .set_component_hidden("ext", capturing, true)
        .expect("hide");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState::default(),
        "hidden capturing overlay is not visible"
    );
    bridge
        .set_component_hidden("ext", capturing, false)
        .expect("show");
    bridge.dispose_component("ext", capturing).expect("dispose");

    let non_capturing = bridge
        .mount_component(
            "ext",
            MountOptions {
                overlay_options: Some(OverlayOptions {
                    non_capturing: true,
                    ..OverlayOptions::default()
                }),
                ..MountOptions::default()
            },
        )
        .await
        .expect("non-capturing overlay");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: false
        },
        "HUD counts as visible, never capturing"
    );
    bridge
        .dispose_component("ext", non_capturing)
        .expect("dispose");

    let inline = bridge
        .mount_component(
            "ext",
            MountOptions {
                overlay: false,
                ..MountOptions::default()
            },
        )
        .await
        .expect("inline component");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState::default(),
        "inline-only components do not count"
    );
    bridge.dispose_component("ext", inline).expect("dispose");
    mode.shutdown().await;
}

#[tokio::test]
async fn c1_has_overlay_stacks_custom_components_across_extensions() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{ComponentFrame, MountOptions, OverlayOptions};

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let first = bridge
        .mount_component("ext-a", MountOptions::default())
        .await
        .expect("first capturing overlay");
    let error = bridge
        .mount_component("ext-a", MountOptions::default())
        .await
        .expect_err("one active component per owner");
    assert!(error.message.contains("componentAlreadyMounted"));
    let second = bridge
        .mount_component(
            "ext-b",
            MountOptions {
                overlay_options: Some(OverlayOptions {
                    non_capturing: true,
                    ..OverlayOptions::default()
                }),
                ..MountOptions::default()
            },
        )
        .await
        .expect("non-capturing overlay from another extension");
    let third = bridge
        .mount_component("ext-c", MountOptions::default())
        .await
        .expect("third capturing overlay");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: true
        }
    );
    assert_eq!(
        mode.ui_state.component_registry.active_handle(),
        Some(third)
    );

    bridge
        .dispose_component("ext-a", first)
        .expect("dispose first");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: true
        },
        "the third overlay remains capturing after the first closes"
    );
    bridge
        .render_component(
            "ext-c",
            third,
            ComponentFrame::lines(vec!["done".to_owned()]).with_done(serde_json::Value::Null),
        )
        .expect("done closes only its own overlay");
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: false
        },
        "only the non-capturing overlay remains"
    );
    let terminal = bridge
        .poll_component("ext-c", third)
        .await
        .expect_err("done is terminal");
    assert!(terminal.message.contains("unknownHandle"));
    bridge
        .dispose_component("ext-b", second)
        .expect("dispose second");
    assert_eq!(bridge.has_overlay(), Default::default());
    mode.shutdown().await;
}

#[tokio::test]
async fn c1_has_overlay_combines_a_host_dialog_with_a_non_capturing_overlay() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{MountOptions, OverlayOptions};

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("condition not reached");
    }

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = std::sync::Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    let overlay = bridge
        .mount_component(
            "ext-hud",
            MountOptions {
                overlay_options: Some(OverlayOptions {
                    non_capturing: true,
                    ..OverlayOptions::default()
                }),
                ..MountOptions::default()
            },
        )
        .await
        .expect("non-capturing overlay");
    let task = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.select("host", &["ok".to_owned()], None).await })
    };
    wait_until(|| lock(&mode.ui_state.selector_stack).len() == 1).await;
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: true
        }
    );
    let top = lock(&mode.ui_state.selector_stack)
        .last()
        .map(|frame| frame.entry.clone())
        .expect("host dialog");
    lock(&top).handle_input("\r");
    assert_eq!(task.await.expect("join"), Some("ok".to_owned()));
    assert_eq!(
        bridge.has_overlay(),
        rpi_ext_host::api::HasOverlayState {
            visible: true,
            capturing: false
        }
    );
    bridge
        .dispose_component("ext-hud", overlay)
        .expect("dispose");
    assert_eq!(bridge.has_overlay(), Default::default());
    mode.shutdown().await;
}

#[tokio::test]
async fn w4_bridge_widget_footer_header_and_status() {
    use rpi_ext_host::api::{UiBridge, WidgetContent};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;

    // setWidget (string[], aboveEditor default) → rendered into widgets_above.
    bridge.set_widget(
        "w1",
        Some(WidgetContent::Lines(vec!["WIDGET-LINE".to_owned()])),
        None,
    );
    {
        let container = lock(&ui.widgets_above);
        assert_eq!(container.children.len(), 2, "leading spacer + one widget");
        let rendered = container.render(80);
        assert_eq!(rendered.len(), 2, "spacer line + widget line");
        assert_eq!(rendered[0], "", "spacer renders the leading blank line");
        assert!(
            rpi_test_support::vt::strip_ansi(&rendered[1]).contains("WIDGET-LINE"),
            "widget rendered: {rendered:?}"
        );
    }
    // Clear → the widget is gone; the leading Spacer(1) stays (upstream
    // renderWidgetContainer spacerWhenEmpty, abb1775ff / PR #850).
    bridge.set_widget("w1", None, None);
    {
        let container = lock(&ui.widgets_above);
        assert_eq!(
            container.children.len(),
            1,
            "leading spacer survives widget removal"
        );
        assert_eq!(
            container.render(80),
            vec![String::new()],
            "empty widget dock renders exactly one blank line"
        );
    }

    // setHeader replaces the header area with the component description; None
    // restores the built-in.
    bridge.set_header(Some(serde_json::json!({
        "type": "text", "props": {"text": "EXT-HEADER"}
    })));
    assert!(lock(&ui.custom_header).is_some());
    bridge.set_header(None);
    assert!(lock(&ui.custom_header).is_none());

    // setFooter likewise.
    bridge.set_footer(Some(serde_json::json!({
        "type": "text", "props": {"text": "EXT-FOOTER"}
    })));
    assert!(lock(&ui.custom_footer).is_some());
    bridge.set_footer(None);
    assert!(lock(&ui.custom_footer).is_none());

    // setStatus goes into the footer data; None clears it.
    bridge.set_status("ext", Some("busy"));
    assert_eq!(
        ui.footer_data
            .get_extension_statuses()
            .get("ext")
            .map(String::as_str),
        Some("busy")
    );
    bridge.set_status("ext", None);
    assert!(!ui.footer_data.get_extension_statuses().contains_key("ext"));

    // ui.emitText → the info status row (ADR-0040 / V18-02);
    // validateOnly only checks the channel.
    let before_text = lock(&ui.chat_container).children.len();
    bridge
        .emit_text("EXT-TEXT", true)
        .expect("validate channel");
    assert_eq!(
        lock(&ui.chat_container).children.len(),
        before_text,
        "validateOnly must not write"
    );
    bridge.emit_text("EXT-TEXT", false).expect("emit text");
    assert!(
        lock(&ui.chat_container).children.len() > before_text,
        "emitText renders through notify"
    );

    // ui.emitStructured → notification body (usageText as is, usageReport
    // pretty JSON); validateOnly only checks the channel. Status
    // notifications coalesce into the same row, so assert the message.
    let status_message = || {
        lock(&ui.last_status_text)
            .as_ref()
            .map(|track| lock(&track.message).clone())
            .unwrap_or_default()
    };
    let before_structured = status_message();
    bridge
        .emit_structured("usageText", &serde_json::json!("USAGE-TEXT"), true)
        .expect("validate structured channel");
    assert_eq!(
        status_message(),
        before_structured,
        "structured validateOnly must not write"
    );
    bridge
        .emit_structured(
            "usageReport",
            &serde_json::json!({"provider": "x", "stale": false}),
            false,
        )
        .expect("emit structured report");
    let report = status_message();
    assert!(
        report.contains("\"provider\": \"x\""),
        "usageReport renders as pretty JSON: {report:?}"
    );
    bridge
        .emit_structured("usageText", &serde_json::json!("USAGE-TEXT"), false)
        .expect("emit structured text");
    assert_eq!(status_message(), "USAGE-TEXT");

    // editor text read/write + paste path.
    bridge.set_editor_text("hello");
    assert_eq!(bridge.get_editor_text(), "hello");
    bridge.paste_to_editor("pasted-content");
    assert!(bridge.get_editor_text().contains("pasted-content"));

    // tools expanded。
    assert!(!bridge.get_tools_expanded());
    bridge.set_tools_expanded(true);
    assert!(bridge.get_tools_expanded());
    mode.shutdown().await;
}

/// A blank line in a widget's line set must render as a blank row.
/// Extensions deliberately end their line sets with an empty string
/// (rpi-ext-todo's `withTrailingSpacer`) to keep the panel off the
/// editor's top border; `Text` renders whitespace-only input as zero
/// lines, so mounting blank lines as `Text` silently dropped the row
/// and glued the widget onto the input box.
#[tokio::test]
async fn w4_blank_widget_lines_render_as_rows() {
    use rpi_ext_host::api::{UiBridge, WidgetContent};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;

    bridge.set_widget(
        "w1",
        Some(WidgetContent::Lines(vec![
            "ROW-A".to_owned(),
            String::new(),
        ])),
        None,
    );
    let rendered = lock(&ui.widgets_above).render(80);
    assert_eq!(rendered.len(), 3, "leading spacer + row + blank row");
    assert!(
        rpi_test_support::vt::strip_ansi(&rendered[1]).contains("ROW-A"),
        "widget rendered: {rendered:?}"
    );
    assert_eq!(rendered[2].trim(), "", "trailing spacer row: {rendered:?}");
    mode.shutdown().await;
}

/// rpi#27: a same-key widget re-mount must keep the widget's slot among
/// the container's children — upstream `Map.set` on an existing key
/// keeps its insertion position, while the port's remove+append sank
/// every re-mount to the container end. Two belowEditor widgets that
/// re-mount frequently (rpi-statusline pushes a fresh tree on every
/// script success; the subagents fleet re-mounts on each 500ms dirty
/// tick) therefore swapped order back and forth — the bottom widget
/// block visibly flickered. The regression assertions pin the order
/// across re-mounts, removal still compacts, and a later re-add
/// appends (first-mount semantics, matching upstream Map delete+set).
#[tokio::test]
async fn rpi27_widget_remount_keeps_container_order() {
    use rpi_ext_host::api::{ExtensionWidgetOptions, UiBridge, WidgetContent, WidgetPlacement};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;
    let below = Some(ExtensionWidgetOptions {
        placement: Some(WidgetPlacement::BelowEditor),
        on_heading_click: false,
    });

    let rendered = |ui: &Arc<InteractiveUi>| {
        lock(&ui.widgets_below)
            .children
            .iter()
            .flat_map(|child| child.render(80))
            .map(|line| {
                rpi_test_support::vt::strip_ansi(&line)
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };

    // Production mount order: the statusline widget first, the fleet
    // widget after it.
    bridge.set_widget(
        "statusline",
        Some(WidgetContent::Lines(vec![
            "SL-1".to_owned(),
            "SL-2".to_owned(),
        ])),
        below,
    );
    bridge.set_widget(
        "fleet",
        Some(WidgetContent::Lines(vec!["FLEET".to_owned()])),
        below,
    );
    assert_eq!(rendered(ui), vec!["SL-1", "SL-2", "FLEET"]);

    // The statusline re-mounting (every script success) must replace
    // in place — not sink below the fleet widget (the rpi#27 flicker).
    bridge.set_widget(
        "statusline",
        Some(WidgetContent::Lines(vec![
            "SL-1'".to_owned(),
            "SL-2'".to_owned(),
        ])),
        below,
    );
    assert_eq!(
        rendered(ui),
        vec!["SL-1'", "SL-2'", "FLEET"],
        "same-key re-mount keeps the widget's slot (rpi#27)"
    );

    // The fleet re-mounting likewise keeps its slot at the end.
    bridge.set_widget(
        "fleet",
        Some(WidgetContent::Lines(vec!["FLEET'".to_owned()])),
        below,
    );
    assert_eq!(rendered(ui), vec!["SL-1'", "SL-2'", "FLEET'"]);

    // Removal compacts the order; a later re-add appends.
    bridge.set_widget("fleet", None, below);
    assert_eq!(rendered(ui), vec!["SL-1'", "SL-2'"]);
    bridge.set_widget(
        "fleet",
        Some(WidgetContent::Lines(vec!["FLEET-NEW".to_owned()])),
        below,
    );
    assert_eq!(rendered(ui), vec!["SL-1'", "SL-2'", "FLEET-NEW"]);
    mode.shutdown().await;
}

/// TE11 FR-E.3: theme replay — a mounted Component widget bakes the
/// current theme's ANSI codes at mount time, so `apply_theme` must
/// rebuild it from the bridge's archive; a removed widget stays
/// removed.
#[tokio::test]
async fn te11_widget_theme_replay_rebuilds_on_apply_theme() {
    use rpi_ext_host::api::{UiBridge, WidgetContent};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // The harness session carries no extension host, so init never took
    // the set_ui branch — register the bridge the way that branch does
    // (the replay contract under test is "the stored bridge is
    // replayed", which is what apply_theme depends on).
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    *lock(&mode.ui_state.extension_ui_bridge) = Some(Arc::clone(&bridge));
    let ui = &mode.ui_state;
    let render_widgets = |ui: &Arc<InteractiveUi>| {
        lock(&ui.widgets_above)
            .children
            .iter()
            .flat_map(|c| c.render(80))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let tree = serde_json::json!({
        "type": "text",
        "props": {"text": "THEME-REPLAY", "fg": "accent"},
    });
    bridge.set_widget("k", Some(WidgetContent::Component(tree)), None);
    let dark = render_widgets(ui);
    assert!(
        rpi_test_support::vt::strip_ansi(&dark).contains("THEME-REPLAY"),
        "{dark:?}"
    );

    // Switch theme: the archived push is replayed against the new
    // palette (dark accent ≠ light accent → the rendered bytes change).
    let light = crate::core::themes::load_theme("light", None).unwrap();
    ui.apply_theme(Arc::new(light));
    let replayed = render_widgets(ui);
    assert!(
        rpi_test_support::vt::strip_ansi(&replayed).contains("THEME-REPLAY"),
        "text survives the replay: {replayed:?}"
    );
    assert_ne!(dark, replayed, "widget rebuilt with the new theme");

    // Removal clears the archive: a later theme switch re-mounts
    // nothing — only the permanent leading spacer remains.
    bridge.set_widget("k", None, None);
    let dark_theme = crate::core::themes::load_theme("dark", None).unwrap();
    ui.apply_theme(Arc::new(dark_theme));
    assert_eq!(lock(&ui.widgets_above).children.len(), 1);
    mode.shutdown().await;
}

// ---------------------------------------------------------------------
// V14-21 C1: interactive component registry (native end-to-end)
// ---------------------------------------------------------------------

/// FR-A/B/C/D/E/F end-to-end on the real TUI: mount → render → keyboard
/// input through the terminal → `done` unmount, with the frame composited
/// into the captured terminal writes.
#[tokio::test]
async fn c1_component_overlay_mount_render_input_done() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{ComponentEvent, ComponentFrame, MountOptions};

    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;
    let options = MountOptions {
        label: Some("c1-e2e".to_owned()),
        ..MountOptions::default()
    };
    let handle = bridge.mount_component("ext", options).await.expect("mount");
    ui.ui.tick(std::time::Instant::now());
    bridge
        .render_component(
            "ext",
            handle,
            ComponentFrame::lines(vec!["C1-OVERLAY-FRAME".to_owned()]),
        )
        .expect("render");
    ui.ui.render_now(true);
    assert!(
        terminal.writes().contains("C1-OVERLAY-FRAME"),
        "frame composited into the terminal writes"
    );
    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("initial resize")
    .expect("poll");
    assert!(
        matches!(initial, ComponentEvent::Resize { .. }),
        "{initial:?}"
    );

    // Raw key bytes reach the focused component (R-U2.1).
    terminal.feed("x");
    ui.ui.tick(std::time::Instant::now());
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("input event")
    .expect("poll");
    assert_eq!(
        event,
        ComponentEvent::Input {
            data: "x".to_owned()
        }
    );

    // `done` unmounts and removes the overlay (R-U1.4).
    bridge
        .render_component(
            "ext",
            handle,
            ComponentFrame::lines(vec!["final".to_owned()])
                .with_done(serde_json::json!({"ok": true})),
        )
        .expect("done");
    assert_eq!(ui.component_registry.active_handle(), None);
    assert!(!ui.ui.has_overlay(), "overlay removed on done");
    mode.shutdown().await;
}

/// FR-E/R-U2.2/R-U10: a host dialog blurs the component, keys go to the
/// dialog only, and closing the dialog restores component focus.
#[tokio::test]
async fn c1_component_dialog_blur_focus_and_key_isolation() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{ComponentEvent, ComponentFrame, MountOptions};

    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    let ui = &mode.ui_state;
    let handle = bridge
        .mount_component("ext", MountOptions::default())
        .await
        .expect("mount");
    ui.ui.tick(std::time::Instant::now());
    bridge
        .render_component(
            "ext",
            handle,
            ComponentFrame::lines(vec!["dialog-under-test".to_owned()]),
        )
        .expect("render");
    ui.ui.render_now(true);
    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("initial resize")
    .expect("poll");
    assert!(
        matches!(initial, ComponentEvent::Resize { .. }),
        "{initial:?}"
    );

    // Open a bridge dialog on another task; it stays open until the test
    // feeds Enter to its selector.
    let dialog_bridge = Arc::clone(&bridge);
    let dialog = tokio::spawn(async move {
        dialog_bridge
            .select("Pick", &["Allow".to_owned()], None)
            .await
    });
    for _ in 0..200 {
        if lock(&ui.active_selector).is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("blur")
    .expect("poll");
    assert_eq!(event, ComponentEvent::Blur);

    // Keys during the dialog go to the dialog, not the component.
    terminal.feed("z");
    ui.ui.tick(std::time::Instant::now());
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            bridge.poll_component("ext", handle)
        )
        .await
        .is_err(),
        "blurred component must not receive keys"
    );
    let selector = lock(&ui.active_selector).clone().expect("selector");
    selector.lock().unwrap().handle_input("\r");
    assert_eq!(dialog.await.expect("dialog task"), Some("Allow".to_owned()));

    // Dialog closed → focus restored (R-U2.2).
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("focus")
    .expect("poll");
    assert_eq!(event, ComponentEvent::Focus);
    bridge.dispose_component("ext", handle).expect("dispose");
    mode.shutdown().await;
}

/// FR-B/E/R-U4.2/R-U2.3: editor-region mount, hide/show restore and the
/// `keysWhenHidden` whitelist through the real input pipeline.
#[tokio::test]
async fn c1_component_editor_region_hidden_keys_roundtrip() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{ComponentEvent, ComponentFrame, MountOptions};

    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;
    let options = MountOptions {
        overlay: false,
        keys_when_hidden: vec!["ctrl+]".to_owned()],
        ..MountOptions::default()
    };
    let handle = bridge.mount_component("ext", options).await.expect("mount");
    ui.ui.tick(std::time::Instant::now());
    assert!(lock(&ui.active_selector).is_some(), "editor region owned");
    bridge
        .render_component(
            "ext",
            handle,
            ComponentFrame::lines(vec!["C1-EDITOR-FRAME".to_owned()]),
        )
        .expect("render");
    ui.ui.render_now(true);
    assert!(terminal.writes().contains("C1-EDITOR-FRAME"));
    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("initial resize")
    .expect("poll");
    assert!(
        matches!(initial, ComponentEvent::Resize { .. }),
        "{initial:?}"
    );

    // Hide restores the editor; the whitelisted key still routes.
    bridge
        .set_component_hidden("ext", handle, true)
        .expect("hide");
    assert!(lock(&ui.active_selector).is_none(), "editor restored");
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("visibility")
    .expect("poll");
    assert_eq!(event, ComponentEvent::Visibility { hidden: true });
    terminal.feed("\u{1d}");
    ui.ui.tick(std::time::Instant::now());
    let event = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("hidden key")
    .expect("poll");
    assert_eq!(
        event,
        ComponentEvent::Input {
            data: "\u{1d}".to_owned()
        }
    );

    // Unhide remounts the region; dispose restores the editor.
    bridge
        .set_component_hidden("ext", handle, false)
        .expect("show");
    assert!(lock(&ui.active_selector).is_some(), "region remounted");
    bridge.dispose_component("ext", handle).expect("dispose");
    assert!(lock(&ui.active_selector).is_none());
    mode.shutdown().await;
}

/// FR-E/R-U2.4: `nonCapturing` never steals the keyboard.
#[tokio::test]
async fn c1_component_non_capturing_does_not_steal_keys() {
    use rpi_ext_host::api::UiBridge;
    use rpi_ext_host::interactive_ui::{
        ComponentEvent, MountOptions, OverlayOptions as WireOverlay,
    };

    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = ui_bridge::InteractiveUiBridge::new(&mode.ui_state);
    let ui = &mode.ui_state;
    let options = MountOptions {
        overlay_options: Some(WireOverlay {
            non_capturing: true,
            ..WireOverlay::default()
        }),
        ..MountOptions::default()
    };
    let handle = bridge.mount_component("ext", options).await.expect("mount");
    ui.ui.tick(std::time::Instant::now());
    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        bridge.poll_component("ext", handle),
    )
    .await
    .expect("initial resize")
    .expect("poll");
    assert!(
        matches!(initial, ComponentEvent::Resize { .. }),
        "{initial:?}"
    );
    terminal.feed("q");
    ui.ui.tick(std::time::Instant::now());
    assert!(
        lock(&ui.editor).get_text().contains('q'),
        "nonCapturing overlay leaves the editor focused"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            bridge.poll_component("ext", handle)
        )
        .await
        .is_err(),
        "nonCapturing component must not receive keys"
    );
    bridge.dispose_component("ext", handle).expect("dispose");
    mode.shutdown().await;
}

// ---------------------------------------------------------------------
// V13-05: extension UI atomic swap (FR-C per-frame stress)
// ---------------------------------------------------------------------

/// FR-C R1: another thread pounds `request_render` at ~8ms while the
/// writer replaces the same widget key 120×, alternating placement to
/// drive BOTH the same-container (single critical section) and
/// cross-container (add-then-remove) paths under render pressure. A
/// checker snapshots the containers at render-race frequency and
/// asserts the widget is NEVER missing across the two containers — a
/// missing snapshot is exactly the frame a renderer would draw without
/// the widget (the pre-V13-05 two-critical-section mount exposed it).
#[tokio::test]
async fn w4_v1305_widget_swap_never_missing_during_concurrent_renders() {
    use rpi_ext_host::api::{ExtensionWidgetOptions, UiBridge, WidgetContent, WidgetPlacement};
    use std::sync::atomic::{AtomicBool, Ordering};

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    let ui = &mode.ui_state;
    let above = Arc::clone(&ui.widgets_above);
    let below = Arc::clone(&ui.widgets_below);

    bridge.set_widget(
        "w",
        Some(WidgetContent::Lines(vec![
            "W0".to_owned(),
            "W1".to_owned(),
            "W2".to_owned(),
        ])),
        None,
    );
    // children[0] is the permanent leading spacer (PR #850 port) — the
    // seeded widget is the second child.
    assert_eq!(
        lock(&above).children.len(),
        2,
        "leading spacer + seeded widget"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let render_handle = ui.render_handle.clone();
    let renderer_stop = Arc::clone(&stop);
    let renderer = std::thread::spawn(move || {
        while !renderer_stop.load(Ordering::Relaxed) {
            render_handle.request_render();
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    });
    let checker_stop = Arc::clone(&stop);
    let above_c = Arc::clone(&above);
    let below_c = Arc::clone(&below);
    let checker = std::thread::spawn(move || {
        let mut checks = 0usize;
        while !checker_stop.load(Ordering::Relaxed) {
            let total = lock(&above_c).children.len() + lock(&below_c).children.len();
            assert!(
                total >= 1,
                "frame snapshot without the widget (missing-frame violation): total={total}"
            );
            checks += 1;
            std::thread::sleep(std::time::Duration::from_micros(400));
        }
        checks
    });

    // Writer: 120 same-key swaps; placement alternates every iteration.
    for i in 0..120 {
        let below_placement = i % 2 == 0;
        let options = below_placement.then_some(ExtensionWidgetOptions {
            placement: Some(WidgetPlacement::BelowEditor),
            on_heading_click: false,
        });
        bridge.set_widget(
            "w",
            Some(WidgetContent::Lines(vec![
                format!("W{i}"),
                "W-X".to_owned(),
                "W-Y".to_owned(),
            ])),
            options,
        );
        std::thread::sleep(std::time::Duration::from_micros(1200));
    }

    stop.store(true, Ordering::Relaxed);
    renderer.join().expect("renderer thread");
    let checks = checker.join().expect("checker thread");
    assert!(checks > 40, "checker sampled {checks} snapshots");

    // Final state: exactly one widget in the placement of the last write
    // (i=119 is odd → above).
    let (final_above, final_below) = (lock(&above).children.len(), lock(&below).children.len());
    assert_eq!(
        (final_above, final_below),
        (2, 0),
        "spacer + exactly one widget, above (last write i=119): {final_above}/{final_below}"
    );
    mode.shutdown().await;
}

/// FR-C R1 + retheme regression: the theme-replay path reuses the same
/// atomic primitive, so after `apply_theme` the widget stays COMPLETE
/// (all 3 lines) — and a removal fully empties the container, never a
/// partial intermediate.
#[tokio::test]
async fn w4_v1305_theme_replay_preserves_complete_widget() {
    use rpi_ext_host::api::{UiBridge, WidgetContent};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    *lock(&mode.ui_state.extension_ui_bridge) = Some(Arc::clone(&bridge));
    let ui = &mode.ui_state;

    bridge.set_widget(
        "w",
        Some(WidgetContent::Lines(vec![
            "LINE-A".to_owned(),
            "LINE-B".to_owned(),
            "LINE-C".to_owned(),
        ])),
        None,
    );
    let render_lines = || {
        lock(&ui.widgets_above)
            .children
            .iter()
            .flat_map(|c| c.render(80))
            .collect::<Vec<_>>()
    };
    let before = render_lines();
    // spacer blank line + three widget lines (children[0] = Spacer(1)).
    assert_eq!(before.len(), 4, "spacer + three widget lines: {before:?}");

    ui.apply_theme(Arc::new(
        crate::core::themes::load_theme("light", None).unwrap(),
    ));
    let after = render_lines();
    assert_eq!(
        after.len(),
        4,
        "replay keeps spacer + all three lines: {after:?}"
    );
    assert!(
        after
            .iter()
            .skip(1) // children[0] is the permanent leading spacer
            .all(|l| rpi_test_support::vt::strip_ansi(l).contains("LINE-")),
        "{after:?}"
    );

    bridge.set_widget("w", None, None);
    assert_eq!(
        lock(&ui.widgets_above).children.len(),
        1,
        "removal leaves the permanent leading spacer"
    );
    mode.shutdown().await;
}

/// FR-C R2: selector churn under concurrent render pressure — the
/// editor container must hold EXACTLY one entry at every snapshot (no
/// empty/bare intermediate), and the content identity must track the
/// active selector state (post-conditions verified after each phase).
#[tokio::test]
async fn w4_v1305_selector_swap_under_render_pressure() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    let stop = Arc::new(AtomicBool::new(false));
    let render_handle = ui.render_handle.clone();
    let renderer_stop = Arc::clone(&stop);
    let renderer = std::thread::spawn(move || {
        while !renderer_stop.load(Ordering::Relaxed) {
            render_handle.request_render();
            std::thread::sleep(std::time::Duration::from_millis(6));
        }
    });
    let checker_stop = Arc::clone(&stop);
    let container = Arc::clone(&ui.editor_container);
    let checker = std::thread::spawn(move || {
        let mut checks = 0usize;
        while !checker_stop.load(Ordering::Relaxed) {
            let children = lock(&container).children.len();
            assert!(
                children == 1,
                "editor container must hold exactly one entry at every snapshot, got {children}"
            );
            checks += 1;
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
        checks
    });

    let selector = shared_component_from_boxed(Box::new(SharedChild(Arc::new(Mutex::new(
        rpi_tui::components::r#box::Box::new(0, 0, None),
    )))));
    for _ in 0..40 {
        ui.show_selector(selector.clone());
        // Content follows the active selector immediately (post-swap).
        assert!(lock(&ui.active_selector).is_some());
        assert_eq!(lock(&ui.editor_container).children.len(), 1);
        std::thread::sleep(std::time::Duration::from_micros(1500));
    }
    ui.hide_selector();
    assert!(lock(&ui.active_selector).is_none());
    assert_eq!(lock(&ui.editor_container).children.len(), 1);

    stop.store(true, Ordering::Relaxed);
    renderer.join().expect("renderer thread");
    let checks = checker.join().expect("checker thread");
    assert!(checks > 30, "checker sampled {checks} snapshots");
    mode.shutdown().await;
}

// ---------------------------------------------------------------------
// M1 (V13-05 FR-A R3 follow-up): cross-container address bookkeeping
// under concurrent writers.
// ---------------------------------------------------------------------

/// Two writers swap two widget keys concurrently with alternating
/// placements, so most writes take the cross-container add-then-remove
/// arm while BOTH writers target the same containers. Each new child's
/// address must be captured inside the add critical section (M1): the
/// pre-fix code re-locked the container to read `children.last()`,
/// which could observe the OTHER writer's child — the address book
/// would hold a wrong address, later swaps would remove the wrong
/// widget, and the containers would accumulate leaked children.
/// Asserts: exactly one child per key across the two containers and
/// only the last-written content for each key (a follow-up
/// same-placement swap per key proves the recorded addresses still
/// point at the right children).
#[tokio::test]
async fn m1_concurrent_cross_container_swaps_keep_widget_addresses_exact() {
    use rpi_ext_host::api::{ExtensionWidgetOptions, UiBridge, WidgetContent, WidgetPlacement};

    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&mode.ui_state));
    let ui = &mode.ui_state;

    // Seed both keys in known placements (a below, b above).
    bridge.set_widget(
        "a",
        Some(WidgetContent::Lines(vec!["A-seed".to_owned()])),
        Some(ExtensionWidgetOptions {
            placement: Some(WidgetPlacement::BelowEditor),
            on_heading_click: false,
        }),
    );
    bridge.set_widget(
        "b",
        Some(WidgetContent::Lines(vec!["B-seed".to_owned()])),
        None,
    );

    let iterations = 160u64;
    let writer =
        |key: &'static str, prefix: &'static str, phase: u64| -> std::thread::JoinHandle<u64> {
            let bridge = Arc::clone(&bridge);
            std::thread::spawn(move || {
                let mut i: u64 = 0;
                while i < iterations {
                    let below = (i + phase).is_multiple_of(2);
                    let options = below.then_some(ExtensionWidgetOptions {
                        placement: Some(WidgetPlacement::BelowEditor),
                        on_heading_click: false,
                    });
                    bridge.set_widget(
                        key,
                        Some(WidgetContent::Lines(vec![format!("{prefix}{i}")])),
                        options,
                    );
                    i += 1;
                    std::thread::sleep(std::time::Duration::from_micros(250));
                }
                i
            })
        };
    // Opposite phases: when writer A adds below, writer B adds above,
    // and they swap every iteration — the two writers keep crossing
    // paths in the same containers.
    let wa = writer("a", "A", 0);
    let wb = writer("b", "B", 1);
    let (ia, ib) = (wa.join().expect("writer a"), wb.join().expect("writer b"));

    // One more same-placement swap per key: removal by the recorded
    // address must take out exactly the key's own widget.
    bridge.set_widget(
        "a",
        Some(WidgetContent::Lines(vec!["A-final".to_owned()])),
        None,
    );
    bridge.set_widget(
        "b",
        Some(WidgetContent::Lines(vec!["B-final".to_owned()])),
        Some(ExtensionWidgetOptions {
            placement: Some(WidgetPlacement::BelowEditor),
            on_heading_click: false,
        }),
    );

    // above carries its permanent leading spacer + one widget; below has
    // no spacer (spacerWhenEmpty=false) + one widget.
    let total = lock(&ui.widgets_above).children.len() + lock(&ui.widgets_below).children.len();
    assert_eq!(
        total, 3,
        "spacer + exactly one child per key (no leaked widgets)"
    );
    let mut rendered: Vec<String> = Vec::new();
    for container in [&ui.widgets_above, &ui.widgets_below] {
        let guard = lock(container);
        for child in &guard.children {
            rendered.extend(child.render(80));
        }
    }
    let all = rendered.concat();
    assert!(all.contains("A-final") && all.contains("B-final"));
    assert!(!all.contains("A-seed") && !all.contains("B-seed"));
    // Every intermediate write (except each writer's last placement
    // phase) must have been superseded — the last cross-container write
    // for a key is at index iterations-1; check a few early markers.
    for marker in ["A0", "A1", "B0", "B1"] {
        assert!(
            !all.contains(marker),
            "stale widget {marker} leaked: {all:?}"
        );
    }
    assert!(ia == iterations && ib == iterations);
    mode.shutdown().await;
}

// ---------------------------------------------------------------------
// M3 (V13-05 FR-B R3): a superseded dialog's late close must not hide
// the replacement selector.
// ---------------------------------------------------------------------

#[tokio::test]
async fn m3_late_dialog_close_leaves_replacement_selector_mounted() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    let marker = |text: &'static str| {
        shared_component_from_boxed(Box::new(rpi_tui::components::text::Text::new(
            text, 0, 0, None,
        )))
    };
    let a = marker("DIALOG-A");
    let b = marker("DIALOG-B");
    let render_editor_container = || {
        lock(&ui.editor_container)
            .children
            .iter()
            .flat_map(|c| c.render(80))
            .collect::<String>()
    };

    ui.show_selector(a.clone());
    assert!(render_editor_container().contains("DIALOG-A"));
    // B replaces A (another extension dialog / built-in selector).
    ui.show_selector(b.clone());
    assert!(render_editor_container().contains("DIALOG-B"));
    assert!(lock(&ui.active_selector).is_some());

    // A's late timeout wake (it mounted BEFORE B): must be a no-op —
    // the pre-M3 unconditional hide closed the replacement.
    ui.hide_selector_if_current(&a);
    assert!(
        lock(&ui.active_selector).is_some(),
        "replacement selector stays mounted"
    );
    assert!(
        render_editor_container().contains("DIALOG-B"),
        "B still owns the editor region"
    );

    // B's own close still restores the editor.
    ui.hide_selector_if_current(&b);
    assert!(lock(&ui.active_selector).is_none());
    assert!(!render_editor_container().contains("DIALOG-B"));
    mode.shutdown().await;
}

// ---------------------------------------------------------------------
// T32: renderer selection + switch_tui_mode + exit behavior
// ---------------------------------------------------------------------

#[tokio::test]
async fn switch_tui_mode_same_mode_is_noop() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Default mode is regular → switching to regular is a no-op.
    let result = mode.switch_tui_mode(TuiMode::Regular, true, true);
    assert!(result, "same-mode switch returns true");
    assert_eq!(mode.ui.mode(), TuiMode::Regular);
    mode.shutdown().await;
}

#[tokio::test]
async fn switch_tui_mode_rejects_when_overlay_open() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Mount an overlay to block the switch.
    let overlay_component = shared_component_from_boxed(Box::new(Container::new()));
    let _handle = mode.ui.show_overlay(overlay_component, None);
    assert!(mode.ui.has_overlay_entries());
    let result = mode.switch_tui_mode(TuiMode::Fullscreen, true, true);
    assert!(!result, "overlay rejection returns false");
    assert_eq!(mode.ui.mode(), TuiMode::Regular, "mode unchanged");
    mode.shutdown().await;
}

#[tokio::test]
async fn switch_tui_mode_regular_to_fullscreen_and_back_preserves_children_and_focus() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let children_before = mode.ui.children_len();
    let focus_before = mode.ui.get_focused_component();
    assert!(focus_before.is_some(), "editor is focused");

    // Regular → Fullscreen.
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    assert_eq!(
        mode.ui.children_len(),
        children_before,
        "children preserved after switch to fullscreen"
    );

    // Fullscreen → Regular.
    assert!(mode.switch_tui_mode(TuiMode::Regular, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Regular);
    assert_eq!(
        mode.ui.children_len(),
        children_before,
        "children preserved after round-trip"
    );
    let focus_after = mode.ui.get_focused_component();
    assert!(focus_after.is_some(), "focus restored after round-trip");
    mode.shutdown().await;
}

/// rc.4 实测回归（"切换显示模式后刷新卡死——按一次键刷一帧"）：
/// 热切换后，事件驱动的 request_render 必须达当前渲染器的调度器。
/// 根因：TuiHandle::render_handle 冻结了创建时渲染器的 schedule
/// Weak——swap_renderer 后旧渲染器被丢弃，upgrade 失败 → 每次事件
/// 驱动的 request_render 静默 no-op，驱动线程 next_deadline 永远
/// None，只有按键路径（输入分发即时渲染）能刷帧。修复 = 对齐上游
/// Proxy 语义（createInteractiveTuiReference）：调用时解析当前渲染器。
#[tokio::test]
async fn switch_tui_mode_render_requests_reach_swapped_renderer() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // The subscription callback's request_render path (the one that
    // paints agent updates) must arm the driver's wake deadline after a
    // hot-switch, in BOTH directions.
    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen);
    ui.ui.tick(std::time::Instant::now());
    // Drain any pending render request left by the switch itself.
    ui.ui
        .tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    assert!(!ui.ui.has_pending_work(), "switch settled");

    ui.render_handle.request_render();
    assert!(
        ui.ui.has_pending_work(),
        "request_render after switching to fullscreen must mark the live renderer"
    );
    assert!(
        ui.ui.next_deadline().is_some(),
        "driver wake deadline armed after switching to fullscreen"
    );
    ui.ui
        .tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    assert!(!ui.ui.has_pending_work());

    ui.push(UiCommand::SwitchTuiMode(TuiMode::Regular));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Regular);
    ui.ui
        .tick(std::time::Instant::now() + std::time::Duration::from_millis(20));
    assert!(!ui.ui.has_pending_work(), "switch settled");

    ui.render_handle.request_render();
    assert!(
        ui.ui.has_pending_work(),
        "request_render after switching back to regular must mark the live renderer"
    );
    assert!(
        ui.ui.next_deadline().is_some(),
        "driver wake deadline armed after switching back to regular"
    );
    mode.shutdown().await;
}

/// rc.1 实测回归：已有会话热切换全屏后，鼠标分发路径不得向
/// stdout/stderr 直写（v0.1.4-rc.1 遗留的 `[DBG layout dispatch]` /
/// `[DBG selection press]` eprintln 在 raw mode + alt screen 下逐事件
/// 落在光标处——右下角多行乱字、进度条被冲、输入区被覆写；根治 =
/// 移除两处调试行 + rpi-tui 库 crate `deny(print_stdout/print_stderr/
/// dbg_macro)`）。本测试钉死触发序列：内容超视口 → 热切换 → 鼠标
/// 移动/点击全屏布局 → 渲染/tick 不崩溃、输入仍达编辑器。
#[tokio::test]
async fn rc1_repro_existing_session_hot_switch_to_fullscreen_renders() {
    use rpi_tui::components::text::Text;

    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    // 已有会话：50 行内容（视口 24 行 → 滚动条必然出现）。
    for i in 0..50 {
        ui.add_chat_child(Box::new(Text::new(format!("LINE-{i:02}"), 0, 0, None)));
    }

    // /settings 选择器挂载中热切换（用户真实路径）。
    InteractiveUi::show_settings_selector(ui);
    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    assert_eq!(ui.ui.mode(), TuiMode::Fullscreen);
    ui.ui.render_now(false);

    ui.ui.render_now(false);

    // 鼠标序列（用户触发 DBG 输出的路径）：全屏布局上的移动 + 点击 +
    // 释放 + 右键——逐事件走 handle_mouse_event 的 layout dispatch 与
    // selection press 分支。
    for (x, y) in [(1, 1), (40, 5), (40, 20), (79, 23)] {
        terminal.feed(&format!("\x1b[<35;{x};{y}M")); // motion (no button)
        terminal.feed(&format!("\x1b[<0;{x};{y}M")); // left press
        terminal.feed(&format!("\x1b[<0;{x};{y}m")); // release
        ui.ui.tick(std::time::Instant::now());
        ui.ui.render_now(false);
    }
    terminal.feed("\x1b[<2;40;10M");
    terminal.feed("\x1b[<2;40;10m"); // right click (paste branch)
    ui.ui.tick(std::time::Instant::now());
    ui.ui.render_now(false);

    // 关闭 selector（Esc）后输入（用户真实序列）。
    terminal.feed("\u{1b}");
    ui.ui.tick(std::time::Instant::now());
    ui.ui.render_now(false);
    for _ in 0..5 {
        terminal.feed("e");
        ui.ui.tick(std::time::Instant::now());
        ui.ui.render_now(false);
    }

    // 输入区仍在：编辑器收到字符（无崩溃 + 焦点存活）。
    let editor_text = lock(&ui.editor).get_text();
    assert_eq!(
        editor_text, "eeeee",
        "editor consumed the input after the switch"
    );

    // 写出的字节流本身是合法 UTF-8（滚动条多字节字符无撕裂）。
    let writes = terminal.writes();
    assert!(
        std::str::from_utf8(writes.as_bytes()).is_ok(),
        "terminal byte stream must stay valid utf-8"
    );
    assert!(writes.contains("LINE-"), "transcript rendered");
    mode.shutdown().await;
}

/// 排查定论测试（另一 agent PTY 疑点，单测级断言）：全屏下对
/// dock/编辑器区域逐行逐列左键 click（press+release），焦点
/// 不得丢失、按键必须继续送达编辑器——定论 `apply_mouse_dispatch_
/// result` 的 `set_focus` 路径不会把键盘焦点引离编辑器。若未来
/// 复现「点击后输入卡死」，此测试应是最小复现点。
#[tokio::test]
async fn fullscreen_left_click_across_dock_keeps_editor_focus_and_input() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    let ui = &mode.ui_state;

    ui.push(UiCommand::SwitchTuiMode(TuiMode::Fullscreen));
    ui.drain_events();
    // 首帧，让 layout 生成（鼠标分发依赖 current_layout）。
    ui.ui.render_now(false);

    // 24 行终端：转录区在上，dock（editor/footer）在下。覆盖整个
    // dock 及转录底部若干行，多列点击。
    for row in 12..=24u32 {
        for col in [1u32, 5, 40, 78] {
            terminal.feed(&format!("\x1b[<0;{col};{row}M"));
            terminal.feed(&format!("\x1b[<0;{col};{row}m"));
            ui.ui.tick(std::time::Instant::now());

            let focused = ui.ui.get_focused_component();
            assert!(
                focused.is_some(),
                "row {row} col {col}: keyboard focus lost entirely"
            );

            let before = lock(&ui.editor).get_text();
            terminal.feed("k");
            ui.ui.tick(std::time::Instant::now());
            let after = lock(&ui.editor).get_text();
            assert_eq!(
                after,
                format!("{before}k"),
                "row {row} col {col}: keystroke lost after click"
            );
        }
    }
    mode.shutdown().await;
}

#[tokio::test]
async fn stop_interactive_tui_fullscreen_resume_hint_preserves_screen() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Switch to fullscreen first.
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    // Exit with resume-hint: should stop with preserve_screen=true.
    mode.stop_interactive_tui(crate::core::settings_manager::FullscreenExitOutput::ResumeHint);
    // The mode is still fullscreen (resume-hint doesn't switch back).
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
}

#[tokio::test]
async fn stop_interactive_tui_fullscreen_transcript_switches_to_regular() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Switch to fullscreen first.
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    // Exit with transcript: should switch back to regular first.
    mode.stop_interactive_tui(crate::core::settings_manager::FullscreenExitOutput::Transcript);
    assert_eq!(
        mode.ui.mode(),
        TuiMode::Regular,
        "transcript exit switches to regular"
    );
}

/// Issue #77: the shutdown must drain queued terminal replies BEFORE
/// `stop` clears the event channel (upstream `drainInput(1000)`).
#[tokio::test]
async fn shutdown_drains_terminal_input_before_stop() {
    let (mut mode, terminal, _session) = mode_harness().await;
    mode.init().await;
    mode.shutdown().await;
    assert_eq!(
        terminal.drain_calls(),
        vec![(Some(1000), Some(50))],
        "drain must run once, with the upstream defaults"
    );
}

#[tokio::test]
async fn renderer_selection_defaults_to_regular() {
    let (mode, _terminal, _session) = mode_harness().await;
    assert_eq!(
        mode.ui.mode(),
        TuiMode::Regular,
        "default renderer is regular"
    );
}

/// `--use-theme` (theme-controller.ts:42 + main.ts:780-782/1062): the
/// initial theme setting resolves as the session-local override — plain
/// name wins over the persisted setting, never writes settings.
#[tokio::test]
async fn initial_theme_setting_resolves_as_session_local_override() {
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions {
            initial_theme_setting: Some("light".to_string()),
            ..Default::default()
        },
        Box::new(TestTerminal::clone(&terminal)),
    );
    let ui = &mode.ui_state;
    assert_eq!(ui.theme_setting().as_deref(), Some("light"));
    assert_eq!(ui.theme.lock().unwrap().name.as_deref(), Some("light"));
    // Session-local only: the persisted setting stays untouched
    // (main.ts:781 `applyOverrides` is an in-memory override).
    assert_eq!(
        ui.session().settings_manager(|s| s.get_theme_setting()),
        None
    );
}

#[tokio::test]
async fn renderer_selection_fullscreen_from_options() {
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions {
            tui_mode: TuiMode::Fullscreen,
            ..Default::default()
        },
        Box::new(TestTerminal::clone(&terminal)),
    );
    assert_eq!(
        mode.ui.mode(),
        TuiMode::Fullscreen,
        "CLI tui_mode=fullscreen selects alt screen"
    );
}

/// B2 (interactive-mode.ts:827 `themeController.rebindTui()`): after a
/// renderer swap, the new renderer holds the terminal color-scheme
/// listener registration (dark/light auto-follow keeps working).
#[tokio::test]
async fn switch_tui_mode_rebinds_theme_listener_on_new_renderer() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // `init` alone does not bind the listener (`init_auto_theme` runs in
    // `run`), so the initial renderer starts without a registration.
    assert_eq!(mode.ui.terminal_color_scheme_listener_count(), 0);

    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, true, true));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    assert_eq!(
        mode.ui.terminal_color_scheme_listener_count(),
        1,
        "theme listener rebound on the fullscreen renderer"
    );

    assert!(mode.switch_tui_mode(TuiMode::Regular, true, true));
    assert_eq!(mode.ui.mode(), TuiMode::Regular);
    assert_eq!(
        mode.ui.terminal_color_scheme_listener_count(),
        1,
        "theme listener rebound on the round-tripped regular renderer"
    );
    mode.shutdown().await;
}

/// S1 (interactive-mode.ts:1894-1896 `applyFullscreenScrollbarSetting`):
/// a fullscreenScrollbar change made in regular mode applies to the
/// transcript scroll view living in `fullscreen_layout_root`, so the new
/// value is in effect after switching to fullscreen.
#[tokio::test]
async fn fullscreen_scrollbar_change_in_regular_mode_sticks_for_fullscreen_switch() {
    use rpi_tui::components::scroll_view::ScrollbarMode;
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    assert_eq!(mode.ui.mode(), TuiMode::Regular);
    let transcript_scrollbar = |mode: &InteractiveMode| {
        let scroll_view = lock(&mode.ui_state.fullscreen_transcript_scroll_view)
            .clone()
            .expect("transcript scroll view retained at init");
        let guard = lock(&scroll_view);
        guard.as_scroll_view().map(|view| view.scrollbar())
    };
    assert_eq!(transcript_scrollbar(&mode), Some(ScrollbarMode::Auto));

    // Change the setting while the main-screen renderer is active (the
    // `TuiHandle::set_fullscreen_scrollbar` dispatch no-ops on Main, so
    // only the direct apply can land).
    mode.ui_state
        .apply_fullscreen_scrollbar(ScrollbarMode::Always);
    assert_eq!(
        transcript_scrollbar(&mode),
        Some(ScrollbarMode::Always),
        "change in regular mode reaches the transcript scroll view"
    );

    // Switch to fullscreen: the mounted layout root carries the new
    // value (the scroll view is the same component).
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    assert_eq!(
        transcript_scrollbar(&mode),
        Some(ScrollbarMode::Always),
        "fullscreen switch keeps the value set in regular mode"
    );
    mode.shutdown().await;
}

/// V19-06 FR-B: the application's document region exposes the transcript
/// contract through its `SharedChild` wrappers, so the fullscreen
/// transcript is measured through its height index — once measured, a
/// stable history is validated by `(instance id, revision)` on every
/// frame without a single `render()` of the off-screen messages.
#[tokio::test]
async fn fullscreen_transcript_measures_history_through_the_height_index() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, true));
    for index in 0..40 {
        mode.ui_state.add_message_to_chat(
            assistant_message(
                vec![rpi_ai::types::AssistantContent::Text(
                    rpi_ai::types::TextContent {
                        text: format!("answer {index}\n\nsecond paragraph {index}"),
                        text_signature: None,
                    },
                )],
                StopReason::Stop,
            ),
            false,
        );
    }
    let transcript_stats = |mode: &InteractiveMode| -> TranscriptStats {
        let scroll_view = lock(&mode.ui_state.fullscreen_transcript_scroll_view)
            .clone()
            .expect("transcript scroll view retained at init");
        let child = {
            let guard = lock(&scroll_view);
            guard
                .as_scroll_view()
                .expect("transcript scroll view")
                .child()
        };
        let guard = lock(&child);
        guard
            .as_transcript_document()
            .expect("the document region is a transcript document")
            .stats()
    };
    // The Mermaid-mode and terminal-capability generations are
    // process-wide inputs of every trusted block's revision (the built-in
    // Mermaid transformer folds both into `transform_revision`), and
    // other tests in the parallel suite bump them at any moment. The
    // revision protocol then re-measures once, by design, so a frame the
    // suite crossed counts for nothing: a frame is counted only when both
    // generations stayed constant from the previous frame's start through
    // this frame's end, and every counted frame must be free of history
    // re-renders. Heavily loaded runs need more frames for the same
    // evidence, never weaker evidence.
    let generations = || {
        (
            crate::core::settings_manager::mermaid_mode_generation(),
            rpi_tui::terminal_image::capabilities_generation(),
        )
    };
    let generations_before_first = generations();
    mode.ui_state.ui.render_now(true);
    let first = transcript_stats(&mode);
    let mut previous_generations = (generations_before_first, generations());
    assert!(first.blocks >= 40, "blocks: {first:?}");
    assert!(
        first.trusted_blocks >= 40,
        "assistant messages are trusted: {first:?}"
    );
    const STABLE_FRAMES_NEEDED: usize = 12;
    const MAX_FRAMES: usize = STABLE_FRAMES_NEEDED * 50;
    let mut stable_frames = 0;
    let mut frames = 0;
    let mut previous = first;
    while stable_frames < STABLE_FRAMES_NEEDED && frames < MAX_FRAMES {
        let before = generations();
        mode.ui_state.ui.render_now(false);
        let current = transcript_stats(&mode);
        let after = generations();
        frames += 1;
        let crossed = before != after
            || previous_generations.0 != previous_generations.1
            || previous_generations.1 != before;
        if !crossed {
            assert!(
                current.trusted_renders == previous.trusted_renders
                    && current.on_demand_renders == previous.on_demand_renders,
                "a frame with unchanged generations re-rendered the history: {current:?} (previous {previous:?})"
            );
            stable_frames += 1;
        }
        previous = current;
        previous_generations = (before, after);
    }
    assert_eq!(
        stable_frames, STABLE_FRAMES_NEEDED,
        "the suite bumped the process-wide generations in every one of {frames} frames"
    );
    assert_eq!(
        previous.syncs,
        first.syncs + frames as u64,
        "one sync per frame"
    );
    assert!(
        previous.trusted_hits >= first.trusted_hits + (STABLE_FRAMES_NEEDED * 40) as u64,
        "hits: {} after {first:?}",
        previous.trusted_hits
    );
    mode.shutdown().await;
}

/// Verifies the fatal exit path hardcodes Transcript even when the user
/// setting is ResumeHint (interactive-mode.ts:1949-1955 @ ac4ac9eaf).
/// We can't call `handle_fatal_runtime_error` (it calls `process::exit`),
/// so the test goes through the extracted decision point
/// (`fatal_exit_output`) and then verifies the exit behavior that
/// decision drives.
#[tokio::test]
async fn fatal_exit_hardcodes_transcript_even_when_setting_is_resume_hint() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    mode.init().await;
    // Set user setting to resume-hint (must be ignored on fatal exit).
    mode.session.settings_manager(|s| {
        s.set_fullscreen_exit_output(
            crate::core::settings_manager::FullscreenExitOutput::ResumeHint,
        )
    });
    // The fatal decision ignores the user setting.
    assert_eq!(
        fatal_exit_output(),
        crate::core::settings_manager::FullscreenExitOutput::Transcript,
        "fatal path decides Transcript regardless of the resume-hint setting"
    );
    // Switch to fullscreen.
    assert!(mode.switch_tui_mode(TuiMode::Fullscreen, false, false));
    assert_eq!(mode.ui.mode(), TuiMode::Fullscreen);
    // The fatal exit uses the decision output: switches back to regular.
    mode.stop_interactive_tui(fatal_exit_output());
    assert_eq!(
        mode.ui.mode(),
        TuiMode::Regular,
        "fatal exit with Transcript switches to regular regardless of user setting"
    );
}

/// V14-12 FR-G R3 (#7829): invalid settings surface in the TUI as a
/// visible warning naming the offending file (startup diagnostics
/// path, `913bcf339`).
#[tokio::test]
async fn startup_diagnostics_render_as_tui_warnings_with_path() {
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let options = InteractiveModeOptions {
        startup_diagnostics: vec![
            crate::core::agent_session_services::AgentSessionRuntimeDiagnostic {
                level: crate::cli::diagnostics::DiagnosticLevel::Warning,
                message: format!(
                    "Invalid settings file {}: expected value",
                    harness
                        .runtime
                        .services()
                        .agent_dir
                        .join("settings.json")
                        .display()
                ),
            },
        ],
        ..Default::default()
    };
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        options,
        Box::new(TestTerminal::clone(&terminal)),
    );
    let before = chat_children(&mode.ui_state);
    // The same rendering the run loop performs right after init.
    mode.show_startup_diagnostics();
    let after = chat_children(&mode.ui_state);
    assert_eq!(after, before + 1, "warning appended to the transcript");
}

/// V17-10 #65: the async tmux check warning reaches the transcript
/// through the drain with the `showWarning` "Warning: " prefix.
#[tokio::test]
async fn tmux_warning_command_renders_through_the_drain() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let before = chat_children(ui);
    ui.push(UiCommand::ShowWarning(
        crate::modes::interactive::interactive_mode::tmux_check::EXTENDED_KEYS_OFF_WARNING
            .to_string(),
    ));
    ui.drain_events();
    assert_eq!(chat_children(ui), before + 1, "warning appended");
    let rendered = lock(&ui.chat_container).render(120).join("\n");
    assert!(
        rendered.contains("Warning: tmux extended-keys is off. Modified Enter keys may not work."),
        "showWarning prefix + verbatim upstream text: {rendered}"
    );
}

/// Round-2 blocker: the transcript rebuild must carry the persisted
/// `isError` into the render state (it used to hard-code false, so
/// errored cards re-rendered as successes after resume/rebuild).
#[test]
fn tool_result_state_from_message_carries_the_error_flag() {
    let message = |is_error: bool| rpi_ai::types::ToolResultMessage {
        role: rpi_ai::types::ToolResultRole::ToolResult,
        tool_call_id: "call-1".to_owned(),
        tool_name: "subagent".to_owned(),
        content: Vec::new(),
        details: Some(serde_json::json!({"mode": "parallel", "results": []})),
        usage: None,
        nested_calls: None,
        is_error,
        timestamp: 0,
        duration_ms: None,
    };
    assert!(!tool_result_state_from_message(&message(false)).is_error);
    let failed = tool_result_state_from_message(&message(true));
    assert!(
        failed.is_error,
        "a persisted error must rebuild as an error card"
    );
    assert_eq!(failed.details.as_ref().unwrap()["mode"], "parallel");
}

/// V17-11 FR-B R4: `addAutocompleteProvider` stores the declarative
/// source and rebuilds the base provider; the session reset path clears
/// it (upstream `resetExtensionUI`, interactive-mode.ts:2452-2472).
#[tokio::test]
async fn add_autocomplete_provider_registers_declarative_source() {
    use rpi_ext_host::api::UiBridge;
    use rpi_tui::autocomplete::GetSuggestionsOptions;

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = &mode.ui_state;
    let bridge =
        crate::modes::interactive::interactive_mode::ui_bridge::InteractiveUiBridge::new(ui);
    bridge.add_autocomplete_provider(serde_json::json!({
        "trigger": "!",
        "items": [{"value": "task", "label": "Task"}],
    }));
    assert_eq!(lock(&ui.autocomplete_providers).len(), 1);

    let provider = crate::modes::interactive::autocomplete::create_base_autocomplete_provider(ui);
    let suggestions = provider
        .get_suggestions(
            &["!ta".to_string()],
            0,
            3,
            &GetSuggestionsOptions {
                abort: Arc::new(AtomicBool::new(false)),
                force: false,
            },
        )
        .expect("declarative source suggestions");
    assert_eq!(suggestions.items[0].value, "task");
    assert_eq!(suggestions.items[0].label, "Task");

    // Session replacement / reload drops the outgoing descriptors.
    ui.reset_extension_autocomplete();
    assert!(lock(&ui.autocomplete_providers).is_empty());
}

/// V17-11 FR-B R2: `ctx.command.*` actions are bound in interactive
/// mode, queue on the input inbox (no synchronous session mutation, no
/// TUI event-pump re-entry), and the run loop applies them. Session
/// replacement cannot run in this harness (the test runtime's session
/// factory is a deliberate `unreachable!`), so the apply half covers
/// `navigateTree` (no session replacement). `reload` is pinned at the
/// queue boundary; its box mount is asserted through `mount_reload_box`,
/// because the command handler spawns the background reload and that can
/// dismiss the box before a render assertion. fork/newSession are pinned
/// at the queue boundary and by the runtime-level action tests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn extension_command_actions_queue_and_apply_in_interactive_mode() {
    // A real host is required: the command-action binding lives on the
    // session's extension host (the no-op runner has no runtime).
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/w3-cwd"));
    let (mut mode, _terminal, session, _tmp) = mode_harness_with_host(host).await;
    mode.init().await;
    lock(&session.session_manager())
        .append_message(user_message("first message"))
        .expect("append user");
    session.refresh_context();
    let target_id = lock(&session.session_manager())
        .get_entries()
        .first()
        .map(|entry| entry.id().to_string())
        .expect("entry id");
    let original_leaf = lock(&session.session_manager())
        .get_leaf_id()
        .map(str::to_owned)
        .expect("leaf id");

    let host =
        crate::core::extension_host_adapter::host_of_runner(&mode.session.extension_runner())
            .expect("session host");
    let actions = host
        .runtime()
        .command_actions()
        .expect("ctx.command actions bound in interactive mode");

    // The actions queue instead of mutating synchronously (the previous
    // behavior was an inert no-op).
    assert!(!actions.fork(&original_leaf, None, None).await);
    assert!(!actions.new_session(None, None).await);
    actions.reload().await;
    assert_eq!(
        lock(&mode.session.session_manager())
            .get_leaf_id()
            .map(str::to_owned),
        Some(original_leaf),
        "no synchronous session mutation"
    );

    // The run loop picks the actions up from the inbox in order.
    let mut queued = Vec::new();
    for _ in 0..3 {
        match mode.next_command().await {
            Some(RunCommand::ExtensionCommand(command)) => queued.push(command),
            other => panic!("expected queued extension command, got {other:?}"),
        }
    }
    assert!(matches!(*queued[0], ExtensionSessionCommand::Fork { .. }));
    assert!(matches!(
        *queued[1],
        ExtensionSessionCommand::NewSession { .. }
    ));
    assert!(matches!(*queued[2], ExtensionSessionCommand::Reload));

    // Reload queues its command. The box mount is asserted through the
    // synchronous helper: `handle_extension_session_command(Reload)`
    // spawns the background reload, which can dismiss the box before a
    // render assertion (the load-dependent race this test used to have).
    assert!(matches!(
        *queued.pop().expect("reload queued"),
        ExtensionSessionCommand::Reload
    ));
    let reload_box = mode
        .ui_state
        .mount_reload_box()
        .expect("reload box mounted");
    let editor = lock(&mode.ui_state.editor_container).render(80).join("\n");
    assert!(
        editor.contains("Reloading keybindings"),
        "reload box mounted: {editor}"
    );
    mode.ui_state.hide_selector();
    drop(reload_box);

    // `navigateTree` applies through the same handler (no session
    // replacement) and issues the explicit non-retry compaction flush
    // (interactive-mode.ts:2018).
    let before = mode.flush_rx.borrow().generation;
    mode.handle_extension_session_command(ExtensionSessionCommand::NavigateTree {
        target_id: target_id.clone(),
        options: rpi_ext_host::api::NavigateTreeOptions::default(),
    })
    .await;
    assert_eq!(
        lock(&mode.session.session_manager())
            .get_leaf_id()
            .map(str::to_owned),
        Some(target_id),
        "navigateTree moved the session leaf"
    );
    let signal = *mode.flush_rx.borrow();
    assert_eq!(signal.generation, before + 1, "navigation flush signalled");
    assert!(!signal.will_retry, "navigation flush is non-retry");
}

/// V17-11 FR-B R1: `custom()` mounts the declarative tree with focus,
/// resolves through `done` on Enter and `undefined` on Escape, and
/// restores the editor afterwards.
#[tokio::test]
async fn custom_mounts_tree_with_focus_and_resolves_done() {
    use rpi_ext_host::api::UiBridge;

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = Arc::clone(&mode.ui_state);
    let bridge = Arc::new(
        crate::modes::interactive::interactive_mode::ui_bridge::InteractiveUiBridge::new(&ui),
    );
    let tree = serde_json::json!({
        "type": "box",
        "children": [
            {"type": "text", "props": {"text": "choose", "done": {"value": "a"}}},
            {"type": "text", "props": {"text": "other", "done": "b"}},
        ]
    });
    let mounted = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move { bridge.custom(tree, None).await })
    };
    tokio::task::yield_now().await;
    let rendered = ui.editor_region_render(60).join("\n");
    assert!(rendered.contains("choose"), "tree mounted: {rendered}");

    let focused = ui.ui.get_focused_component().expect("focused dialog");
    lock(&focused).handle_input("\x1b[B");
    lock(&focused).handle_input("\r");
    let result = mounted.await.expect("join").expect("done value");
    assert_eq!(result, serde_json::json!("b"));

    // Guarded close restored the default editor.
    let after = lock(&ui.active_selector);
    assert!(after.is_none(), "selector cleared after done");
}

/// V17-11 FR-B R1/R3: `custom()` resolves `undefined` on Escape and
/// `setEditorComponent` mounts/restores the editor region.
#[tokio::test]
async fn custom_escape_and_set_editor_component_mount_roundtrip() {
    use rpi_ext_host::api::UiBridge;

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = Arc::clone(&mode.ui_state);
    let bridge = Arc::new(
        crate::modes::interactive::interactive_mode::ui_bridge::InteractiveUiBridge::new(&ui),
    );

    // Escape → None.
    let tree = serde_json::json!({"type": "text", "props": {"text": "dismiss me"}});
    let mounted = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move { bridge.custom(tree, None).await })
    };
    tokio::task::yield_now().await;
    let focused = ui.ui.get_focused_component().expect("focused dialog");
    lock(&focused).handle_input("\x1b");
    assert!(
        mounted.await.expect("join").is_none(),
        "Escape resolves None"
    );

    // setEditorComponent mounts the descriptor; None restores the editor.
    let editor_tree = serde_json::json!({"type": "text", "props": {"text": "custom editor"}});
    bridge.set_editor_component(Some(editor_tree.clone()));
    assert_eq!(bridge.get_editor_component(), Some(editor_tree));
    let rendered = ui.editor_region_render(60).join("\n");
    assert!(
        rendered.contains("custom editor"),
        "editor mounted: {rendered}"
    );
    bridge.set_editor_component(None);
    assert_eq!(bridge.get_editor_component(), None);
    let restored = ui.editor_region_render(60).join("\n");
    assert!(
        !restored.contains("custom editor"),
        "editor restored: {restored}"
    );
}

// ---------------------------------------------------------------------
// V18-08 / issue #73: real slash dispatch argument contracts
// ---------------------------------------------------------------------

fn rendered_chat(ui: &InteractiveUi) -> String {
    lock(&ui.chat_container).render(60).join("\n")
}

fn seed_session_message(session: &AgentSession, text: &str) {
    let manager_handle = session.session_manager();
    lock(&manager_handle)
        .append_message(user_message(text))
        .expect("append user message");
}

/// [`mode_harness`] over a working runtime factory, so `/import` can
/// replace the current session.
async fn mode_harness_switchable() -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    let TestSession {
        _tmp,
        runtime,
        session,
        cwd: _,
    } = build_switchable_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    (mode, terminal, session, _tmp)
}

/// A file-backed session so the HTML export branch has a real session
/// file (the in-memory harness can only exercise the error arm).
async fn mode_harness_file_backed() -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    let tmp = TempDir::new();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).expect("cwd dir");
    let manager = crate::core::session_manager::SessionManager::create(
        &cwd,
        Some(&sessions),
        crate::core::session_manager::NewSessionOptions::default(),
    )
    .expect("file-backed session manager");
    let harness = build_test_session_with_manager(Some(manager)).await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    (mode, terminal, harness.session, tmp)
}

fn write_import_file(path: &std::path::Path, cwd: &std::path::Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("import parent dir");
    }
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": "imported-by-dispatch",
        "timestamp": "2026-01-01T00:00:00.000Z",
        "cwd": cwd.to_string_lossy(),
    });
    let message = serde_json::json!({
        "type": "message",
        "id": "m-imported",
        "parentId": null,
        "timestamp": "2026-01-01T00:00:01.000Z",
        "message": {"role": "user", "content": "imported by dispatch", "timestamp": 1},
    });
    std::fs::write(path, format!("{header}\n{message}\n")).expect("write import file");
}

/// Wait for the mounted dialog carrying `needle`, then feed `keys` one
/// per tick.
async fn answer_mounted_dialog(
    ui: &Arc<InteractiveUi>,
    terminal: &Arc<TestTerminal>,
    needle: &str,
    keys: &[&str],
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let mounted = lock(&ui.editor_container).render(120).join("\n");
        if mounted.contains(needle) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "dialog {needle:?} never mounted; content: {mounted}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    for key in keys {
        terminal.feed(key);
        ui.ui.tick(std::time::Instant::now());
    }
}

#[tokio::test]
async fn dispatch_export_bare_uses_default_html_path() {
    let (mut mode, _terminal, session) = mode_harness().await;
    seed_session_message(&session, "export me");

    assert!(mode.dispatch_slash_command("/export").await);

    // The in-memory harness reaches the default HTML branch; the branch
    // itself is the assertion here (a file-backed bare export would write
    // to the process cwd).
    let rendered = rendered_chat(&mode.ui_state);
    assert!(
        rendered.contains("Failed to export session: Cannot export in-memory"),
        "rendered: {rendered}"
    );
}

#[tokio::test]
async fn dispatch_export_jsonl_path_writes_file() {
    let (mut mode, _terminal, session) = mode_harness().await;
    seed_session_message(&session, "export by dispatch");
    let tmp = TempDir::new();
    let output = tmp.path().join("dispatch-session.jsonl");

    assert!(
        mode.dispatch_slash_command(&format!("/export {}", output.display()))
            .await
    );

    assert!(output.exists(), "jsonl file written at the requested path");
    let contents = std::fs::read_to_string(&output).expect("read jsonl");
    assert!(
        contents.contains("export by dispatch"),
        "message in jsonl: {contents}"
    );
    assert!(
        rendered_chat(&mode.ui_state).contains("Session exported to:"),
        "status: {}",
        rendered_chat(&mode.ui_state)
    );
}

#[tokio::test]
async fn dispatch_export_quoted_path_with_spaces_writes_html() {
    use base64::Engine as _;

    let (mut mode, _terminal, session, _tmp) = mode_harness_file_backed().await;
    seed_session_message(&session, "html export by dispatch");
    let tmp = TempDir::new();
    let output = tmp.path().join("a b.html");

    assert!(
        mode.dispatch_slash_command(&format!("/export \"{}\"", output.display()))
            .await
    );

    assert!(output.exists(), "html file written at the quoted path");
    let html = std::fs::read_to_string(&output).expect("read html");
    let marker = r#"<script id="session-data" type="application/json">"#;
    let start = html.find(marker).expect("session-data script") + marker.len();
    let end = html[start..].find("</script>").expect("script close") + start;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&html[start..end])
        .expect("session data base64");
    let session_data: serde_json::Value =
        serde_json::from_slice(&bytes).expect("session data json");
    assert!(
        session_data.to_string().contains("html export by dispatch"),
        "exported session data carries the seeded message"
    );
}

#[tokio::test]
async fn dispatch_import_bare_shows_usage() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    assert!(mode.dispatch_slash_command("/import").await);
    assert!(
        rendered_chat(&mode.ui_state).contains("Usage: /import <path.jsonl>"),
        "rendered: {}",
        rendered_chat(&mode.ui_state)
    );
}

#[tokio::test]
async fn dispatch_import_confirm_replaces_session() {
    install_global_keybindings();
    let (mut mode, terminal, _session, tmp) = mode_harness_switchable().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("cwd"));

    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\r"]).await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.dispatch_slash_command(&command), feeder);

    let rendered = rendered_chat(&mode.ui_state);
    assert!(
        rendered.contains("Session imported from:"),
        "rendered: {rendered}"
    );
    assert!(
        mode.ui_state
            .session()
            .messages()
            .iter()
            .any(|message| format!("{message:?}").contains("imported by dispatch")),
        "imported message visible in the replacement session"
    );
}

#[tokio::test]
async fn dispatch_import_decline_keeps_current_session() {
    install_global_keybindings();
    let (mut mode, terminal, _session, tmp) = mode_harness_switchable().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("cwd"));
    let session_id_before = mode.ui_state.session().session_id();

    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\x1b[B", "\r"]).await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.dispatch_slash_command(&command), feeder);

    let rendered = rendered_chat(&mode.ui_state);
    assert!(
        rendered.contains("Import cancelled"),
        "rendered: {rendered}"
    );
    assert_eq!(
        mode.ui_state.session().session_id(),
        session_id_before,
        "declining keeps the current session"
    );
}

#[tokio::test]
async fn dispatch_import_missing_cwd_prompts_and_retries() {
    install_global_keybindings();
    let (mut mode, terminal, _session, tmp) = mode_harness_switchable().await;
    mode.init().await;
    let source = tmp.path().join("outside").join("imported.jsonl");
    write_import_file(&source, &tmp.path().join("gone-cwd"));
    let expected_cwd = tmp.path().join("cwd");

    let ui = Arc::clone(&mode.ui_state);
    let feeder = async move {
        answer_mounted_dialog(&ui, &terminal, "Import session", &["\r"]).await;
        answer_mounted_dialog(&ui, &terminal, "Session cwd does not exist", &["\r"]).await;
    };
    let command = format!("/import {}", source.display());
    let (_, ()) = tokio::join!(mode.dispatch_slash_command(&command), feeder);

    let rendered = rendered_chat(&mode.ui_state);
    assert!(
        rendered.contains("Session imported from:"),
        "rendered: {rendered}"
    );
    assert_eq!(
        lock(&mode.ui_state.session().session_manager())
            .get_cwd()
            .to_path_buf(),
        expected_cwd,
        "imported under the fallback cwd"
    );
}

fn seed_compaction_turns(session: &AgentSession) {
    let manager_handle = session.session_manager();
    let mut manager = lock(&manager_handle);
    manager
        .append_message(user_message("older question"))
        .expect("append older user");
    manager
        .append_message(assistant_message(
            vec![text_content("older answer")],
            StopReason::Stop,
        ))
        .expect("append older assistant");
    manager
        .append_message(user_message("recent question"))
        .expect("append recent user");
    manager
        .append_message(assistant_message(
            // Exceeds the default 20k keepRecentTokens budget, so the cut
            // lands in this turn and older content is summarized.
            vec![text_content(&"x".repeat(90_000))],
            StopReason::Stop,
        ))
        .expect("append recent assistant");
}

async fn compact_harness(
    captured: Arc<Mutex<serde_json::Value>>,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    use rpi_ext_host::api::ExtensionApi;
    use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

    let factory: ExtensionFactory = Arc::new(move |api: ExtensionApi| {
        let captured = Arc::clone(&captured);
        api.on(
            "session_before_compact",
            Arc::new(move |event, _ctx| {
                *lock(&captured) = event.clone();
                let last_id = event["branchEntries"]
                    .as_array()
                    .and_then(|entries| entries.last())
                    .and_then(|entry| entry["id"].as_str())
                    .expect("last branch entry id")
                    .to_owned();
                Box::pin(async move {
                    Ok(serde_json::json!({
                        "compaction": {
                            "summary": "dispatch compact summary",
                            "firstKeptEntryId": last_id,
                            "tokensBefore": 42,
                        }
                    }))
                })
            }),
        )
        .expect("register session_before_compact");
        Box::pin(async { Ok(()) })
    });
    let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/v18-08-cwd"));
    let errors = host
        .load_inline(&[InlineExtension::Anonymous(factory)])
        .await;
    assert!(errors.is_empty(), "load errors: {errors:?}");
    mode_harness_with_host(host).await
}

#[tokio::test]
async fn dispatch_compact_passes_trimmed_instructions_to_hook() {
    let captured = Arc::new(Mutex::new(serde_json::Value::Null));
    let (mut mode, _terminal, session, _tmp) = compact_harness(Arc::clone(&captured)).await;
    seed_compaction_turns(&session);

    assert!(
        mode.dispatch_slash_command("/compact   focus on the API changes only   ")
            .await
    );

    let event = lock(&captured).clone();
    assert_eq!(
        event["customInstructions"],
        serde_json::json!("focus on the API changes only"),
        "dispatch trims the `/compact ` suffix"
    );
}

#[tokio::test]
async fn dispatch_compact_bare_passes_none_to_hook() {
    let captured = Arc::new(Mutex::new(serde_json::Value::Null));
    let (mut mode, _terminal, session, _tmp) = compact_harness(Arc::clone(&captured)).await;
    seed_compaction_turns(&session);

    assert!(mode.dispatch_slash_command("/compact").await);

    let event = lock(&captured).clone();
    assert!(
        event["customInstructions"].is_null(),
        "bare /compact passes none: {event}"
    );
}

#[tokio::test]
async fn dispatch_compact_whitespace_suffix_keeps_upstream_empty_string() {
    let captured = Arc::new(Mutex::new(serde_json::Value::Null));
    let (mut mode, _terminal, session, _tmp) = compact_harness(Arc::clone(&captured)).await;
    seed_compaction_turns(&session);

    assert!(mode.dispatch_slash_command("/compact    ").await);

    let event = lock(&captured).clone();
    assert_eq!(
        event["customInstructions"],
        serde_json::json!(""),
        "`text.slice(9).trim()` normalizes a whitespace-only suffix to an empty string"
    );
}

#[tokio::test]
async fn dispatch_neighbor_name_keeps_full_text_argument() {
    let (mut mode, _terminal, _session) = mode_harness().await;
    assert!(mode.dispatch_slash_command("/name  my session  ").await);
    assert_eq!(
        mode.ui_state.session().session_name().as_deref(),
        Some("my session")
    );
}

fn overlay_test_status(ui: &Arc<InteractiveUi>) -> rpi_tui::program_status::ProgramStatus {
    lock(&ui.program_status).current_status_for_test()
}

#[tokio::test]
async fn custom_inline_is_unblocked_by_default_and_overlays_reset_independently() {
    use rpi_ext_host::api::UiBridge;
    use rpi_tui::program_status::ProgramStatusState;

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = Arc::clone(&mode.ui_state);
    let bridge = Arc::new(
        crate::modes::interactive::interactive_mode::ui_bridge::InteractiveUiBridge::new(&ui),
    );
    let tree = serde_json::json!({
        "type": "text",
        "props": {"text": "answer", "done": true}
    });
    let inline = {
        let bridge = Arc::clone(&bridge);
        let tree = tree.clone();
        tokio::spawn(async move { bridge.custom(tree, None).await })
    };
    tokio::task::yield_now().await;
    assert_ne!(overlay_test_status(&ui).state, ProgramStatusState::Blocked);
    lock(&ui.ui.get_focused_component().expect("inline focus")).handle_input("\r");
    assert_eq!(
        inline.await.expect("inline settled"),
        Some(serde_json::json!(true))
    );

    let blocking = {
        let bridge = Arc::clone(&bridge);
        let tree = tree.clone();
        tokio::spawn(async move {
            bridge
                .custom(
                    tree,
                    Some(serde_json::json!({
                        "overlay": true,
                        "blocked": {"kind": "question", "message": "Pick a color"}
                    })),
                )
                .await
        })
    };
    tokio::task::yield_now().await;
    let status = overlay_test_status(&ui);
    assert_eq!(status.state, ProgramStatusState::Blocked);
    assert_eq!(status.message.as_deref(), Some("Pick a color"));

    let plain = {
        let bridge = Arc::clone(&bridge);
        let tree = tree.clone();
        tokio::spawn(async move {
            bridge
                .custom(tree, Some(serde_json::json!({"overlay": true})))
                .await
        })
    };
    tokio::task::yield_now().await;
    assert_eq!(
        overlay_test_status(&ui).message.as_deref(),
        Some("Pick a color")
    );
    lock(&ui.ui.get_focused_component().expect("plain overlay focus")).handle_input("\r");
    assert_eq!(
        plain.await.expect("plain settled"),
        Some(serde_json::json!(true))
    );
    assert_eq!(
        overlay_test_status(&ui).message.as_deref(),
        Some("Pick a color")
    );

    ui.reset_extension_overlays();
    assert_ne!(overlay_test_status(&ui).state, ProgramStatusState::Blocked);
    assert!(!ui.has_overlay().visible);
    blocking.abort();
}

#[tokio::test]
async fn editor_replacement_waits_for_open_dialog() {
    use rpi_ext_host::api::UiBridge;

    let (mode, _terminal, _session) = mode_harness().await;
    let ui = Arc::clone(&mode.ui_state);
    let bridge = Arc::new(
        crate::modes::interactive::interactive_mode::ui_bridge::InteractiveUiBridge::new(&ui),
    );
    let dialog = {
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move {
            bridge
                .custom(
                    serde_json::json!({
                        "type": "text",
                        "props": {"text": "still open", "done": true}
                    }),
                    None,
                )
                .await
        })
    };
    tokio::task::yield_now().await;
    bridge.set_editor_component(Some(serde_json::json!({
        "type": "text",
        "props": {"text": "replacement editor"}
    })));
    assert!(
        ui.editor_region_render(60)
            .join("\n")
            .contains("still open")
    );
    lock(&ui.ui.get_focused_component().expect("dialog focus")).handle_input("\r");
    assert_eq!(
        dialog.await.expect("dialog settled"),
        Some(serde_json::json!(true))
    );
    let rendered = ui.editor_region_render(60).join("\n");
    assert!(
        rendered.contains("replacement editor"),
        "rendered: {rendered}; stack={}",
        lock(&ui.selector_stack).len()
    );
}

#[tokio::test]
async fn fullscreen_header_carries_model_scope_and_quiet_details_hide_it() {
    install_global_keybindings();
    let harness = build_test_session().await;
    let terminal = Arc::new(TestTerminal::new());
    let session = harness.session.clone();
    let mut mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions {
            tui_mode: TuiMode::Fullscreen,
            ..InteractiveModeOptions::default()
        },
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    let model = session.model().expect("test model");
    let model_id = model.id.clone();
    let scoped = vec![crate::core::model_resolver::ScopedModel {
        model,
        thinking_level: Some(rpi_agent::types::ThinkingLevel::High),
    }];
    assert!(
        InteractiveUi::model_scope_notice(&scoped, false, &lock(&mode.ui_state.theme)).is_none()
    );
    session.set_scoped_models(scoped);
    mode.init().await;
    let rendered = lock(&mode.ui_state.header_container).render(100).join("\n");
    assert!(
        rendered.contains(&format!("Model scope: {model_id}:high")),
        "{rendered}"
    );
    assert!(rendered.contains("Ctrl+P to cycle"), "{rendered}");
}

// ---------------------------------------------------------------------
// V110-02 FR-B: Program Resume (OSC 7577) and `--agent-dir`
// ---------------------------------------------------------------------

/// `getResumeArgs` / `getProgramResumeCommand` (interactive-mode.ts
/// :352-393 @ fb0fe823): a persisted session yields `rpi --session <id>`
/// (plus `--session-dir`/`--agent-dir` when not default), the OSC 7577
/// command adds the typed restriction flags and runs in the session's
/// directory, and flags typed in another directory than the session's
/// yield no command (so the terminal clears it).
#[tokio::test]
async fn program_resume_command_derives_from_the_persisted_session() {
    let (_mode, _terminal, session, _tmp) = mode_harness_file_backed().await;
    // No session file until the first entry is written.
    assert_eq!(get_resume_args(&session), None);
    assert_eq!(
        get_program_resume_command(&session, &[]),
        None,
        "nothing to resume: the terminal clears the slot"
    );
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("hello"))
            .expect("append user");
    }
    let args = get_resume_args(&session).expect("persisted session resumes");
    assert_eq!(args[0], APP_NAME);
    assert_eq!(
        args.last().unwrap(),
        session
            .session_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_session_id()
    );
    assert!(args.contains(&"--session".to_string()));
    // The harness uses a non-default session directory and the default
    // agent directory (the test environment removes the override).
    assert!(args.contains(&"--session-dir".to_string()));
    assert!(
        !args.contains(&"--agent-dir".to_string()),
        "default agent dir: {args:?}"
    );

    let command = get_program_resume_command(&session, &[]).expect("command without flags");
    assert_eq!(command.argv, args);
    assert_eq!(
        command.cwd.as_deref().map(std::path::Path::new),
        Some(
            session
                .session_manager()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_cwd()
        )
    );

    // The harness session lives in a temporary directory, not the
    // process's working directory: restriction flags typed here would
    // point elsewhere when the terminal resumes in the session's
    // directory, so no command is reported (the terminal clears it).
    let flags = vec![
        "-t".to_owned(),
        "read".to_owned(),
        "--no-extensions".to_owned(),
    ];
    assert_eq!(
        get_program_resume_command(&session, &flags),
        None,
        "flags typed in another directory than the session's"
    );
    // Without flags the directory does not matter.
    assert!(get_program_resume_command(&session, &[]).is_some());
}

/// V111-04 R2-B06: `/login` consumes the provider's own
/// `loginLabel`/`signedInLabel` instead of the generic folded copy
/// (interactive-mode.ts:6248, 6431, 6710 @ 23b38e60).
#[tokio::test]
async fn oauth_login_and_signed_in_labels_come_from_the_provider() {
    let (_mode, _terminal, session) = mode_harness().await;
    let runtime = session.model_runtime();
    assert_eq!(
        crate::modes::interactive::interactive_mode::commands_selectors::oauth_login_label(
            runtime, "meta"
        )
        .as_deref(),
        Some("Sign in with Meta")
    );
    assert_eq!(
        crate::modes::interactive::interactive_mode::commands_selectors::oauth_login_label(
            runtime,
            "anthropic"
        ),
        None,
        "providers without a loginLabel keep the generic fallback"
    );
    assert_eq!(
        crate::modes::interactive::interactive_mode::commands_selectors::oauth_signed_in_label(
            runtime, "meta"
        ),
        None,
        "signedInLabel missing falls back to Logged in to <provider>"
    );
}

/// V111-04 R2-B10 (#12317): a dead-terminal I/O error on the process
/// terminal ends the run loop through the shutdown path: the crash log
/// records `terminal_lost`, no restore sequences are written to the dead
/// terminal, and the exit hook runs (129 in production).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_lost_shuts_down_without_writing_restore_sequences() {
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    struct FailingWriter(Arc<Mutex<Vec<String>>>);
    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(String::from_utf8_lossy(buf).into_owned());
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "write EPIPE",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let harness = build_test_session().await;
    let agent_dir = harness.runtime.services().agent_dir.clone();
    let writes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let terminal = rpi_tui::terminal::ProcessTerminal::with_writer(FailingWriter(writes.clone()));
    let mut mode = InteractiveMode::with_terminal(
        harness.runtime,
        InteractiveModeOptions::default(),
        Box::new(terminal),
    );
    install_noop_product_transports(&mode);
    let exit_calls = Arc::new(AtomicUsize::new(0));
    let exit_hook = exit_calls.clone();
    *lock(&mode.ui_state.terminal_lost_exit) = Arc::new(move || {
        exit_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let ui_state = Arc::clone(&mode.ui_state);

    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(async move {
            mode.run().await;
        });
    });
    tokio::time::timeout(Duration::from_secs(10), async move {
        handle.join().expect("run thread");
    })
    .await
    .expect("run loop exits after terminal_lost");

    assert!(
        lock(&ui_state.terminal_lost).is_some(),
        "terminal_lost recorded"
    );
    let exit_count = exit_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(exit_count, 1, "the exit hook ran once");
    let log = std::fs::read_to_string(agent_dir.join("logs").join("rpi-crash.log"))
        .expect("terminal_lost crash log");
    assert!(log.contains("terminal_lost"), "{log}");
    assert!(log.contains("EPIPE"), "{log}");
    let writes = writes.lock().unwrap_or_else(|e| e.into_inner());
    for restore in ["\x1b[?2004l", "\x1b[?1049l", "\x1b[?25h"] {
        assert!(
            !writes.iter().any(|write| write.contains(restore)),
            "restore sequence {restore:?} must not be written to a lost terminal: {writes:?}"
        );
    }
}

/// V111-04 R2-B10: the 5 s fallback timer runs the exit hook (production:
/// kill tracked detached children + exit 129) after the configured bound.
#[tokio::test]
async fn terminal_lost_fallback_timer_runs_the_exit_hook() {
    use std::sync::atomic::AtomicUsize;

    let (mode, _terminal, _session) = mode_harness().await;
    let exit_calls = Arc::new(AtomicUsize::new(0));
    let exit_hook = exit_calls.clone();
    *lock(&mode.ui_state.terminal_lost_exit) = Arc::new(move || {
        exit_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    assert!(driver::record_terminal_lost_with_timeout(
        &mode.ui_state,
        "write EIO".to_owned(),
        Duration::from_millis(30),
    ));
    assert!(
        !driver::record_terminal_lost_with_timeout(
            &mode.ui_state,
            "write EIO".to_owned(),
            Duration::from_millis(30),
        ),
        "only the first error arms the fallback"
    );
    assert_eq!(
        exit_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "not fired before the bound"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        exit_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the fallback timer fired once"
    );
}

/// V111-04 R4.2 (KI-30): the built-in extension selector/editor dialogs
/// compete with the shutdown watch, so a SIGTERM/SIGHUP/terminal_lost while a
/// dialog is open cancels it instead of waiting for the user.
#[tokio::test]
async fn builtin_extension_dialogs_cancel_on_shutdown() {
    let (mode, _terminal, _session) = mode_harness().await;
    let ui = Arc::clone(&mode.ui_state);
    let selector = tokio::spawn({
        let ui = ui.clone();
        async move {
            commands_selectors::show_extension_selector(
                &ui,
                "Pick one",
                vec!["A".to_owned(), "B".to_owned()],
                crate::modes::interactive::program_status::BlockedStatus {
                    kind: rpi_tui::program_status::ProgramStatusKind::Question,
                    message: "Pick one".to_owned(),
                },
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = ui.shutdown_tx.send(true);
    let selected = tokio::time::timeout(Duration::from_secs(1), selector)
        .await
        .expect("selector cancelled by shutdown")
        .expect("join");
    assert_eq!(selected, None);

    // With shutdown already requested the editor and the branch-summary ask
    // loop also return immediately (no reopen busy loop).
    let ui_editor = Arc::clone(&mode.ui_state);
    let editor = tokio::spawn(async move {
        commands_selectors::show_extension_editor(&ui_editor, "Custom instructions").await
    });
    let text = tokio::time::timeout(Duration::from_secs(1), editor)
        .await
        .expect("editor cancelled by shutdown")
        .expect("join");
    assert_eq!(text, None);

    let ui_summary = Arc::clone(&mode.ui_state);
    let summary =
        tokio::spawn(async move { commands_selectors::ask_branch_summary(&ui_summary).await });
    let choice = tokio::time::timeout(Duration::from_secs(1), summary)
        .await
        .expect("ask_branch_summary exits on shutdown")
        .expect("join");
    assert_eq!(choice, None);
}

/// V111-04 R2-B05 (interactive-mode.ts:3704-3707 @ 23b38e60): any
/// `SessionEntry::Usage` entry invalidates the footer and re-renders; only
/// `cache_warm` adds a transcript notice.
#[tokio::test]
async fn entry_appended_usage_refreshes_the_footer_for_any_kind() {
    let (mode, _terminal, session, _tmp) = mode_harness_file_backed().await;
    let ui = &mode.ui_state;
    let before_chat = lock(&ui.chat_container).render(120).join("\n");
    let usage = rpi_ai::types::Usage {
        input: 100,
        output: 20,
        cache_read: 0,
        cache_write: 0,
        cache_write1h: None,
        reasoning: None,
        image_output: None,
        total_tokens: 120,
        cost: rpi_ai::types::UsageCost {
            input: 0.01,
            output: 0.02,
            cache_read: 0.0,
            cache_write: 0.0,
            total: 0.03,
            total_from_provider: None,
        },
    };
    let entry = {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_usage("subagent", "faux", "faux-1", usage, None)
            .expect("usage entry")
    };
    ui.push(UiCommand::EntryAppended(
        rpi_agent::session::SessionEntry::Usage(entry),
    ));
    ui.drain_events();
    let footer = lock(&ui.footer).render(120).join("\n");
    assert!(
        footer.contains("0.03"),
        "footer shows the new cost: {footer}"
    );
    let after_chat = lock(&ui.chat_container).render(120).join("\n");
    assert_eq!(
        before_chat, after_chat,
        "non-cache_warm usage adds no transcript notice"
    );
}

/// V111-04 R2-B03 (`getResumeArgs`, interactive-mode.ts:367-385 @
/// 23b38e60): `--session-dir` is emitted only for a custom session dir, and
/// a session file outside the session directory resumes by its path instead
/// of an ID.
#[tokio::test]
async fn resume_args_use_the_file_path_outside_the_session_dir() {
    let tmp = TempDir::new();
    let cwd = tmp.path().join("cwd");
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere");
    let mut created = crate::core::session_manager::SessionManager::create(
        &cwd,
        Some(&elsewhere),
        crate::core::session_manager::NewSessionOptions::default(),
    )
    .expect("create");
    created
        .append_message(user_message("hello"))
        .expect("persist");
    let file = created
        .get_session_file()
        .expect("session file")
        .to_path_buf();
    let session_id = created.get_session_id().to_owned();
    drop(created);

    // Opened with the cwd's default directory (the file lives elsewhere):
    // no --session-dir, and --session carries the file path.
    let opened = crate::core::session_manager::SessionManager::open(&file, None, Some(&cwd))
        .expect("open default");
    let harness = build_test_session_with_manager(Some(opened)).await;
    let args = get_resume_args(&harness.session).expect("resume args");
    assert!(!args.contains(&"--session-dir".to_string()), "{args:?}");
    let position = args
        .iter()
        .position(|arg| arg == "--session")
        .expect("--session");
    assert_eq!(
        args[position + 1],
        quote_if_needed(&file.display().to_string()),
        "file outside the session dir resumes by path: {args:?}"
    );
    assert_ne!(args[position + 1], session_id);

    // With an explicit custom session dir, --session-dir is emitted and a
    // file inside it resumes by ID.
    let opened_custom =
        crate::core::session_manager::SessionManager::open(&file, Some(&elsewhere), Some(&cwd))
            .expect("open custom");
    let harness = build_test_session_with_manager(Some(opened_custom)).await;
    let args = get_resume_args(&harness.session).expect("resume args");
    let dir_position = args
        .iter()
        .position(|arg| arg == "--session-dir")
        .expect("--session-dir");
    assert_eq!(
        args[dir_position + 1],
        quote_if_needed(&elsewhere.display().to_string())
    );
    let session_position = args
        .iter()
        .position(|arg| arg == "--session")
        .expect("--session");
    assert_eq!(
        args[session_position + 1],
        session_id,
        "file inside the session dir resumes by ID"
    );
}

/// [`mode_harness_file_backed`] with explicit options (the token the
/// terminal supplied).
async fn mode_harness_file_backed_with(
    options: InteractiveModeOptions,
) -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
    let tmp = TempDir::new();
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(&cwd).expect("cwd dir");
    let manager = crate::core::session_manager::SessionManager::create(
        &cwd,
        Some(&sessions),
        crate::core::session_manager::NewSessionOptions::default(),
    )
    .expect("file-backed session manager");
    let harness = build_test_session_with_manager(Some(manager)).await;
    let terminal = Arc::new(TestTerminal::new());
    let mode = InteractiveMode::with_terminal(
        harness.runtime,
        options,
        Box::new(TestTerminal::clone(&terminal)),
    );
    install_noop_product_transports(&mode);
    (mode, terminal, harness.session, tmp)
}

/// The OSC 7577 report reaches the terminal only when the terminal
/// supplied a token; a session switch reports again, the user's quit
/// clears, and `--agent-dir` travels in the command when the agent dir
/// is not the default.
#[tokio::test]
async fn program_resume_reports_through_the_terminal_only_with_a_token() {
    let (mode, terminal, session, _tmp) = mode_harness_file_backed().await;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("hello"))
            .expect("append user");
    }
    let ui = &mode.ui_state;
    // No token: nothing is ever written.
    ui.report_program_resume(ProgramResumeReport::Report);
    ui.report_program_resume(ProgramResumeReport::Clear);
    assert!(
        !terminal.writes().contains("\x1b]7577;"),
        "{}",
        terminal.writes()
    );

    // With a token: the first report carries the command, a repeated one
    // is silent, and the clear takes it back.
    let options = InteractiveModeOptions {
        program_resume_token: Some("terminal-token".to_owned()),
        ..Default::default()
    };
    let (mode_with_token, terminal, session, _tmp) = mode_harness_file_backed_with(options).await;
    {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message("hello"))
            .expect("append user");
    }
    let ui = &mode_with_token.ui_state;
    ui.report_program_resume(ProgramResumeReport::IfNone);
    let writes = terminal.writes();
    let reports: Vec<&str> = writes
        .split('\x1b')
        .filter(|s| s.starts_with("]7577;"))
        .collect();
    assert_eq!(reports.len(), 1, "one report: {writes:?}");
    assert!(reports[0].contains(&format!("pid={}:time=", std::process::id())));
    // `argv=` carries base64-encoded arguments (`LS1zZXNzaW9uLWRpcg==`
    // is `--session-dir`; the harness session dir is not the default).
    assert!(reports[0].contains(":argv=cnBp,"));
    assert!(reports[0].contains("LS1zZXNzaW9uLWRpcg=="));
    // `LS1hZ2VudC1kaXI=` is `--agent-dir`: absent with the default dir.
    assert!(!reports[0].contains("LS1hZ2VudC1kaXI="), "{}", reports[0]);
    // Unchanged: silent.
    ui.report_program_resume(ProgramResumeReport::Report);
    assert_eq!(
        terminal
            .writes()
            .split('\x1b')
            .filter(|s| s.starts_with("]7577;"))
            .count(),
        1
    );
    // Report-again after a suspend repeats the command.
    ui.report_program_resume(ProgramResumeReport::Again);
    assert_eq!(
        terminal
            .writes()
            .split('\x1b')
            .filter(|s| s.starts_with("]7577;"))
            .count(),
        2
    );
    ui.report_program_resume(ProgramResumeReport::Clear);
    let writes = terminal.writes();
    let reports: Vec<&str> = writes
        .split('\x1b')
        .filter(|s| s.starts_with("]7577;"))
        .collect();
    assert_eq!(reports.len(), 3);
    assert!(reports[2].contains(":clear=1:mac="));
    // A second clear is silent.
    ui.report_program_resume(ProgramResumeReport::Clear);
    assert_eq!(
        terminal
            .writes()
            .split('\x1b')
            .filter(|s| s.starts_with("]7577;"))
            .count(),
        3
    );
}

/// `--agent-dir` (agent-dir-arg.ts @ fb0fe823): the flag is taken out of
/// the arguments, applied as an absolute `RPI_CODING_AGENT_DIR` that wins
/// over a pre-set variable, and `uses_default_agent_dir()` flips; the
/// resume command then carries `--agent-dir <dir>`.
#[test]
fn agent_dir_flag_overrides_the_environment_and_joins_the_resume_command() {
    let _env_guard = lock(&crate::modes::interactive::test_support::TEST_ENV_LOCK);
    let previous = std::env::var_os(crate::config::ENV_AGENT_DIR);
    let cwd = std::env::current_dir().expect("cwd");
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: test body runs on one thread; the guard lock keeps
            // other environment-reading tests out.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var(crate::config::ENV_AGENT_DIR, value),
                    None => std::env::remove_var(crate::config::ENV_AGENT_DIR),
                }
            }
        }
    }
    let _restore = Restore(previous);
    // A relative directory is resolved against the process cwd; the
    // flag wins over the variable.
    let launch = crate::app::prepare_launch(vec![
        "--agent-dir".to_owned(),
        "profiles/work".to_owned(),
        "--session".to_owned(),
        "abc".to_owned(),
    ])
    .expect("launch");
    assert_eq!(
        launch.args,
        vec!["--session".to_owned(), "abc".to_owned()],
        "the flag is consumed before parse_args"
    );
    let applied = std::env::var_os(crate::config::ENV_AGENT_DIR).expect("applied");
    assert_eq!(
        std::path::PathBuf::from(&applied),
        cwd.join("profiles").join("work"),
        "absolute, tilde-expanded"
    );
    assert!(!crate::config::uses_default_agent_dir());
    assert_eq!(
        crate::config::get_agent_dir(),
        cwd.join("profiles").join("work")
    );
    // Error shape: a missing value.
    assert_eq!(
        crate::app::prepare_launch(vec!["--agent-dir".to_owned()]).expect_err("error"),
        "--agent-dir requires a directory"
    );
}
