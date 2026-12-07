//! Interactive mode — port of
//! `packages/coding-agent/src/modes/interactive/interactive-mode.ts` @ pi
//! 0.82.1 (2efa728).
//!
//! The mode skeleton (layout container chain, initialization, session event
//! → component-tree dispatch over all 24 `AgentSessionEvent` branches,
//! initial-message rendering, editor submit/escape basics,
//! footer/custom-editor/header wiring, app.rs startup hook) plus the
//! selectors, slash commands, queue UX, model cycling, clipboard, suspend
//! and settings hot-apply all live here and in the `commands.rs` /
//! `commands_selectors.rs` submodules. Remaining upstream gaps carry
//! `TODO(unassigned)` markers (gaps no v0.1 task claims).
//!
//! ## Structure vs upstream
//!
//! Upstream is a single class where the TUI, the component tree and the
//! session event callback all live on one thread (JS). The port splits the
//! responsibilities because the synchronous [`AgentSession::subscribe`]
//! callback can fire from the agent task while the TUI event loop and the
//! prompt-sequencing loop run elsewhere:
//!
//! - [`InteractiveUi`] (shared, `Arc`-wrapped) owns the component tree and
//!   all UI state. Its [`InteractiveUi::drain_events`] applies queued
//!   [`UiCommand`]s; it is driven by the TUI driver thread (between `pump`
//!   calls), which preserves the upstream ordering (session events are
//!   processed by the event loop, never from inside the subscribe callback —
//!   rpi-tui lock contract, tui.rs header note).
//! - [`InteractiveMode`] owns the session/runtime, the driver thread and the
//!   prompt-sequencing run loop (upstream `run`'s `while (true) { await
//!   prompt(...) }`). Submits from the editor arrive over a channel; the
//!   compaction flush is signalled over a watch channel.
//! - The subscribe callback only converts the event and pushes it onto the
//!   queue — no component locking inside callbacks.
//!
//! The component tree uses the region pattern (same idiom as
//! `BashExecutionComponent.loader`): tree entries are thin wrappers around
//! `Arc<Mutex<...>>` handles so the mode can mutate components from the
//! drain. Removal from the chat container uses address-only comparisons
//! (mirroring `Container::remove_child`'s pointer-identity semantics) — the
//! stored addresses are `usize` casts, never dereferenced.
//!
//! Intentional differences:
//! - `bindExtensions` is called with `mode: None` (upstream binds via
//!   `bindCurrentSessionExtensions` with no explicit mode for interactive).
//! - Startup notices are ported (`show_startup_notices_if_needed`, V17-07
//!   #68 — the changelog asset in condensed or full form); the asynchronous
//!   package-update check follows the running host's stable/RC channel; the
//!   startup version check and install telemetry landed with T14-W6a
//!   (ADR-0002 §8); the tmux keyboard checks landed with V17-10 #65
//!   (`tmux_check`, async probe at startup);
//!   the `loadedResourcesContainer` shows the merged diagnostics block only
//!   (see `show_loaded_resources`).
//! - `setRebindSession`/`setBeforeSessionInvalidate` runtime hooks stay
//!   `None`: session switching rebinds the UI explicitly via
//!   `InteractiveMode::rebind_session_ui` (called from each command handler)
//!   instead of the runtime callback (interactive-mode.ts:455-457).
//! - Terminal input draining before exit uses `Terminal::drain_input_blocking`
//!   (the async future cannot be polled while holding the terminal lock); it
//!   discards late DA/Kitty replies before `Tui::stop` clears the channel.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::IsTerminal;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::modes::interactive::component_tree::component_from_tree;
use rpi_agent::messages::{
    AgentMessage, BranchSummaryMessage, BranchSummaryRole, CompactionSummaryMessage,
    CompactionSummaryRole, CustomMessage, CustomRole,
};
use rpi_agent::session::{SessionEntry, parse_iso8601_ms};
use rpi_agent::types::{AgentEvent, ThinkingLevel};
use rpi_ai::types::{
    AssistantContent, ImageContent, ModelThinkingLevel, StopReason, ToolResultContent,
};
use rpi_tui::components::editor::{EditorOptions, EditorTheme};
use rpi_tui::components::loader::LoaderIndicatorOptions;
use rpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownTheme};
use rpi_tui::components::select_list::SelectListTheme;
use rpi_tui::components::spacer::Spacer;
use rpi_tui::components::text::Text;
use rpi_tui::components::truncated_text::TruncatedText;
use rpi_tui::keybindings as tui_keybindings;
use rpi_tui::transcript::{TranscriptDocument, TranscriptStats, TranscriptSync};
use rpi_tui::tui::{
    Component, Container, Focusable, OverlayHandle, RenderHandle, SharedComponent, TuiMode,
    TuiMouseEvent, TuiMouseHandlerResult, TuiStopOptions, shared_component_from_boxed,
};
use rpi_tui::tui_handle::{Renderer, TuiHandle};
use rpi_tui::tui_main_screen::{TuiMainScreen, TuiMainScreenRenderState};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;

use crate::config::{APP_NAME, VERSION};
use crate::core::agent_session::{
    AgentSession, AgentSessionEvent, ExtensionBindings, PromptOptions, PromptOutcome,
};
use crate::core::agent_session_runtime::AgentSessionRuntime;
use crate::core::compaction_runner::{CompactionEvent, CompactionReason, RetrySource};
use crate::core::extensions::{ExtensionRunner, InputSource, StreamingBehavior};
use crate::core::settings_manager::DoubleEscapeAction;
use crate::core::themes::{TerminalTheme, Theme, load_theme};
use crate::core::trust_manager::has_trust_requiring_project_resources;
use crate::error::RpiError;
use crate::modes::interactive::clipboard;
use crate::modes::interactive::components::keybinding_hints::key_display_text;
use crate::modes::interactive::components::session_selector::SessionSelectorComponent;
use crate::modes::interactive::components::settings_selector::SettingsSelectorComponent;
use crate::modes::interactive::components::status_indicator::{
    BranchSummaryStatusIndicator, CompactionStatusIndicator, CompactionStatusReason,
    RetryStatusIndicator, StatusIndicatorKind, WorkingStatusIndicator,
};
use crate::modes::interactive::components::tree_selector::TreeSelectorComponent;
use crate::modes::interactive::components::user_message_selector::UserMessageSelectorComponent;
use crate::modes::interactive::components::{
    BashExecutionComponent, BranchSummaryMessageComponent, CompactionSummaryMessageComponent,
    CustomEntryComponent, CustomMessageComponent, SharedStatusIndicator,
    SkillInvocationMessageComponent, ToolExecutionComponent, ToolExecutionOptions,
    ToolResultContentLoose, UserMessageComponent, dynamic_border::DynamicBorder,
    tool_execution::ToolResultState,
};
use crate::modes::interactive::custom_editor::{CustomEditor, CustomEditorRegion, EscapeHandler};
use crate::modes::interactive::footer::{FooterComponent, FooterDataProvider};
use crate::modes::interactive::header::{ExpandableText, build_builtin_header};
use crate::modes::interactive::program_resume::ProgramResumeReporter;
use crate::modes::interactive::program_status::{BlockedStatus, ProgramStatusReporter};
use crate::modes::interactive::theme::markdown_theme_with_settings;
use crate::tools::truncate::TruncationResult;

/// Terminal title prefix (upstream `APP_TITLE`, config.ts:490: `"π"` when no
/// config name is set, else the app name). Rpi uses `APP_NAME` (ADR-0001).
const APP_TITLE: &str = "rpi";

/// Per-frame budget for the UI command drain (rpi#78 A4/0.5). The driver
/// thread renders and drains in one loop, so a single slow command delays
/// input and rendering together; foldable/idempotent commands past this budget
/// are re-queued for the next slice instead.
const DRAIN_SLICE_BUDGET: Duration = Duration::from_millis(4);

/// Whether a command may be deferred to the next drain slice.
///
/// Only commands whose effect a later same-kind command fully supersedes
/// qualify: `MessageUpdate` carries the latest accumulated partial (already
/// folded above), `ToolExecutionUpdate` a partial tool result. Structural
/// commands (`MessageEnd`, `ToolExecutionStart/End`, turn boundaries, …)
/// always run in order and are never deferred on their own account.
fn is_deferrable(command: &UiCommand) -> bool {
    matches!(
        command,
        UiCommand::MessageUpdate(_) | UiCommand::ToolExecutionUpdate { .. }
    )
}

/// Extra wait on top of the terminal-color query deadline. The Tui's own
/// deadline is the real timeout; this backstop only covers tests without a
/// pump. The deadline itself is SSH-aware
/// (`rpi_tui::terminal::resolve_terminal_color_timeout_ms`, ADR-0045).
const TERMINAL_QUERY_BACKSTOP_MARGIN_MS: u64 = 50;

/// A first color report without a background cannot generate the system
/// theme's panel backgrounds. Treat it as unsettled and retry once (issue
/// #77) instead of committing to the indexed/no-panel tier for the whole
/// session.
fn terminal_color_report_needs_retry(colors: &rpi_tui::terminal_colors::TerminalColors) -> bool {
    colors.background.is_none()
}

/// Double-press window for Ctrl+C exit / double-Escape
/// (interactive-mode.ts:3533-3541, 2573-2588).
const DOUBLE_PRESS_MS: u64 = 500;

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) mod answer_channel;
/// Slash-command handlers and selector wiring: `commands_selectors.rs`. A
/// submodule so it can extend the private `InteractiveUi` /
/// `InteractiveMode` impls without exposing their fields. The `dead_code`
/// allowance covers hook-only paths (e.g. selectors mounted while their
/// follow-up flow is still a T13/T15 hook).
#[allow(dead_code)]
pub(crate) mod commands_selectors;
pub(crate) mod component_registry;
/// The `rpi-tui-driver` thread: pump/drain loop, the panic boundary that
/// turns a render panic into a controlled exit (KI-28), the crash log.
pub(crate) mod driver;
pub(crate) mod tmux_check;
pub(crate) mod ui_bridge;
#[cfg(feature = "v19-benchmark")]
#[doc(hidden)]
pub mod v19_replay;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// =============================================================================
// Startup plumbing (app.rs hook)
// =============================================================================

/// `InteractiveModeOptions` (interactive-mode.ts:306-321), S4b subset.
#[derive(Debug, Default, Clone)]
pub struct InteractiveModeOptions {
    /// Warning message if the session model couldn't be restored.
    pub model_fallback_message: Option<String>,
    /// Initial message to send on startup (may contain `@file` content).
    pub initial_message: Option<String>,
    /// Images to attach to the initial message.
    pub initial_images: Option<Vec<ImageContent>>,
    /// Additional messages to send after the initial message.
    pub initial_messages: Vec<String>,
    /// Force verbose startup (overrides the quietStartup setting).
    pub verbose: bool,
    /// TUI layout mode (interactive-mode.ts:331 @ f074efd92). Merged
    /// CLI > settings before construction (interactive-mode.ts:530).
    pub tui_mode: TuiMode,
    /// `initialThemeSetting` (main.ts:1062 → interactive-mode.ts:372 →
    /// theme-controller.ts:42): the `--use-theme` value — the session-local
    /// initial theme setting, not persisted; an explicit in-run selection
    /// overrides it.
    pub initial_theme_setting: Option<String>,
    /// `startupDiagnostics` (interactive-mode.ts:356, 1075-1093): shown as
    /// error/warning/status messages once the TUI is up (visible, with
    /// paths, non-blocking).
    pub startup_diagnostics:
        Vec<crate::core::agent_session_services::AgentSessionRuntimeDiagnostic>,
    /// `programResumeToken` (interactive-mode.ts:495 @ fb0fe823): the OSC
    /// 7577 token the terminal supplied (`OSC7577_TOKEN`, taken out of the
    /// environment at startup); interactive mode reports the resume command
    /// only when present.
    pub program_resume_token: Option<String>,
    /// `programResumeFlags` (interactive-mode.ts:496-497 @ fb0fe823): the
    /// restriction and resource flags rpi was started with, as typed
    /// (`Args.resume_flags`), repeated in the OSC 7577 resume command.
    pub program_resume_flags: Vec<String>,
}

/// Install the keybinding managers into both globals
/// (interactive-mode.ts:468-469): the rpi core global (73-entry table,
/// `app.*` included — read by the keybinding-hint helpers) and the rpi-tui
/// global (read by `CustomEditor` dispatch and the editor's `tui.*`
/// matching). The rpi core manager owns the definition table, JSON loading
/// and legacy-name migration (core/keybindings.rs); the rpi-tui manager is
/// rebuilt from the same definitions + user overrides (T12 plan, keybindings
/// both tracks connected).
pub fn install_global_keybindings() {
    use crate::core::keybindings as core_keybindings;
    use rpi_tui::keybindings::{
        KeyBindingValue as TuiKeyBindingValue, KeybindingDefinition, KeybindingsConfig,
    };

    let manager = core_keybindings::KeybindingsManager::create();
    core_keybindings::set_keybindings(manager.clone());

    let definitions: Vec<(String, KeybindingDefinition)> =
        core_keybindings::keybinding_definitions()
            .iter()
            .map(|(id, definition)| {
                (
                    id.clone(),
                    KeybindingDefinition {
                        default_keys: match &definition.default_keys {
                            core_keybindings::KeyBindingValue::Single(key) => {
                                TuiKeyBindingValue::Single(key.clone())
                            }
                            core_keybindings::KeyBindingValue::Multiple(keys) => {
                                TuiKeyBindingValue::Multiple(keys.clone())
                            }
                        },
                        description: Some(definition.description),
                    },
                )
            })
            .collect();
    let mut user_bindings = KeybindingsConfig::new();
    for (id, keys) in manager.get_user_bindings() {
        let value = match keys.as_slice() {
            [single] => TuiKeyBindingValue::Single(single.clone()),
            _ => TuiKeyBindingValue::Multiple(keys),
        };
        user_bindings.insert(id, value);
    }
    tui_keybindings::set_keybindings(tui_keybindings::KeybindingsManager::new(
        definitions,
        user_bindings,
    ));
}

/// `quoteIfNeeded` (interactive-mode.ts:224-229).
fn quote_if_needed(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|c| !matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' | '.' | '/' | '~' | ':' | '@')) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// `getResumeArgs` (interactive-mode.ts:352-370 @ fb0fe823): arguments that
/// open the session in a new process, or `None` while the session has no
/// file to open. `--agent-dir` is included when the config directory is not
/// the default (`usesDefaultAgentDir`, config.ts:646-648): a terminal resumes
/// the command without the environment rpi was started in, so the
/// `RPI_CODING_AGENT_DIR` profile must travel in the command (Pi v1.7.0,
/// [VARIANT]: rpi command name and config directory per ADR-0001/0010).
fn get_resume_args(session: &AgentSession) -> Option<Vec<String>> {
    let session_manager_arc = session.session_manager();
    let manager = lock(&session_manager_arc);
    if !manager.is_persisted() {
        return None;
    }
    let session_file = manager.get_session_file()?.to_path_buf();
    if !session_file.exists() {
        return None;
    }
    let mut args = vec![APP_NAME.to_string()];
    if !crate::config::uses_default_agent_dir() {
        args.push("--agent-dir".to_string());
        args.push(quote_if_needed(
            &crate::config::get_agent_dir().display().to_string(),
        ));
    }
    if !manager.uses_default_session_dir() {
        args.push("--session-dir".to_string());
        args.push(quote_if_needed(
            &manager.get_session_dir().display().to_string(),
        ));
    }
    args.push("--session".to_string());
    args.push(manager.get_session_id().to_string());
    Some(args)
}

/// `formatResumeCommand` (interactive-mode.ts:373-376 @ fb0fe823): the
/// resume command as shell text for the user to copy.
fn format_resume_command(session: &AgentSession) -> Option<String> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    get_resume_args(session).map(|args| args.join(" "))
}

/// `getProgramResumeCommand` (interactive-mode.ts:384-393 @ fb0fe823): the
/// command a terminal runs to bring this session back (OSC 7577) — the
/// command printed on exit plus the restriction and resource flags rpi was
/// started with, run in the session's directory. `None`, so the terminal
/// clears it, when there is no session file, or when flags were typed in
/// another directory than the session's: a relative path in them would point
/// elsewhere, and a session without its restrictions must not come back.
fn get_program_resume_command(
    session: &AgentSession,
    resume_flags: &[String],
) -> Option<rpi_tui::program_resume::ProgramResumeCommand> {
    let argv = get_resume_args(session)?;
    let cwd = session
        .session_manager()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_cwd()
        .display()
        .to_string();
    // rpi never changes its working directory, so it is still the one the
    // flags were typed in (`pathsEqual`).
    let process_cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    if !resume_flags.is_empty() && !paths_equal(&cwd, &process_cwd) {
        return None;
    }
    let mut argv = argv;
    argv.extend(resume_flags.iter().cloned());
    Some(rpi_tui::program_resume::ProgramResumeCommand {
        argv,
        cwd: Some(cwd),
    })
}

/// `pathsEqual` for the two directories compared above (same path after
/// normalization; both are absolute here).
fn paths_equal(a: &str, b: &str) -> bool {
    fn normalize(p: &str) -> Vec<std::path::Component<'_>> {
        std::path::Path::new(p).components().collect()
    }
    normalize(a) == normalize(b)
}

/// SIGINT last-resort restore: in raw mode Ctrl+C is an editor key and never
/// reaches this handler, but the fullscreen `transcript` exit path restores
/// cooked mode before reprinting the transcript, so a second/third Ctrl+C in
/// that window is a real signal. The renderer writes each frame as one
/// `?2026h…?2026l` buffer; dying mid-write can leave synchronized output open
/// and the next process's startup color query buffered/unanswered. Restore
/// the fixed sequence (which starts with `?2026l`) and exit immediately.
#[cfg(unix)]
fn register_sigint_restore() {
    use tokio::signal::unix::{SignalKind, signal};
    if let Ok(mut stream) = signal(SignalKind::interrupt()) {
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            if let Ok(runtime) = runtime {
                runtime.block_on(async move {
                    stream.recv().await;
                });
            }
            rpi_tui::recovery::emergency_restore();
            crate::process_exit::exit(130);
        });
    }
}

/// `registerSignalHandlers` (interactive-mode.ts:3643-3681): SIGTERM/SIGHUP
/// trigger a graceful shutdown (SIGHUP no longer hard-exits — the terminal
/// restore is attempted and a genuinely dead terminal surfaces on the
/// restore writes). The handler thread signals the run loop's shutdown watch
/// channel; the run loop performs the shutdown.
fn register_signal_handlers(shutdown_tx: watch::Sender<bool>) {
    #[cfg(not(unix))]
    let _ = &shutdown_tx;
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        for kind in [SignalKind::terminate(), SignalKind::hangup()] {
            let shutdown_tx = shutdown_tx.clone();
            if let Ok(mut stream) = signal(kind) {
                std::thread::spawn(move || {
                    // Dedicated thread with a tiny runtime: the handler must
                    // fire even while the main runtime is parked on I/O
                    // (same pattern as print_mode.rs).
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build();
                    if let Ok(runtime) = runtime {
                        runtime.block_on(async move {
                            stream.recv().await;
                        });
                    }
                    // A signal-ended rpi keeps the OSC 7577 resume command
                    // (program-resume-reporter.ts:19-20 @ fb0fe823).
                    crate::core::console_signals::mark_signal_shutdown();
                    let _ = shutdown_tx.send(true);
                });
            }
        }
    }
    #[cfg(windows)]
    {
        // Ctrl+Break shuts down normally with the terminal restored
        // (#12553); closing the console window/tab runs the shutdown
        // cleanup and kills the tracked shell trees (#11889, #12133).
        let break_tx = shutdown_tx.clone();
        if let Ok(mut stream) = tokio::signal::windows::ctrl_break() {
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(runtime) = runtime {
                    runtime.block_on(async move {
                        stream.recv().await;
                    });
                }
                crate::core::console_signals::mark_signal_shutdown();
                let _ = break_tx.send(true);
            });
        }
        let close_tx = shutdown_tx.clone();
        crate::core::console_signals::install_console_close_handler(Arc::new(move || {
            let _ = close_tx.send(true);
        }));
    }
}

/// `runInteractiveMode` entry point (app.rs `AppMode::Interactive` branch).
pub async fn run_interactive_mode(
    runtime: AgentSessionRuntime,
    options: InteractiveModeOptions,
) -> i32 {
    install_global_keybindings();
    // First-time setup (main.ts:563-565): shown before the mode when no
    // settings file exists yet. Failures degrade to the normal interactive
    // startup with a warning (the setup is a convenience flow; upstream
    // would let the error propagate).
    if crate::modes::interactive::startup_ui::should_run_first_time_setup(
        &crate::config::get_global_settings_path(),
    ) {
        match crate::modes::interactive::startup_ui::run_first_time_setup(&runtime).await {
            Ok(_completed) => {}
            Err(error) => eprintln!("Warning: first-time setup failed: {error}"),
        }
    }
    let mut mode = InteractiveMode::new(runtime, options);
    // §8.5 hard requirement (coding-standards "终端状态恢复"): a panic in
    // any component render / extension callback / tool execution must not
    // leave the terminal in raw mode or the alternate screen. The hook
    // covers both renderer variants (regular `TuiMainScreen` and fullscreen
    // `TuiAltScreen`) and chains onto whatever hook is current (the
    // first-time-setup UI installs its own below while it is live).
    rpi_tui::recovery::install_panic_hook_for_handle(&mode.ui);
    register_signal_handlers(mode.shutdown_sender());
    #[cfg(unix)]
    register_sigint_restore();
    mode.run().await;
    0
}

// =============================================================================
// Event commands
// =============================================================================

/// A clipboard payload read off the driver thread. The drain applies it on
/// the TUI thread, so the read (subprocess + image decode, up to several
/// seconds) never freezes input handling.
#[derive(Debug, Clone)]
pub(crate) enum ClipboardPaste {
    Files(Vec<String>),
    Image { bytes: Vec<u8>, mime_type: String },
    Text(String),
    Empty,
}

/// A queued session event (or mode-internal UI command), applied by
/// [`InteractiveUi::drain_events`]. Variants mirror the 24
/// `AgentSessionEvent` variants (10 `AgentEvent` + 9 `SessionEvent` + 5
/// `CompactionEvent`), plus two mode-internal commands that may not be
/// executed from inside an editor dispatch (lock contract).
#[derive(Debug, Clone)]
pub(crate) enum UiCommand {
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    MessageStart(AgentMessage),
    /// V15-13 (rpi#53): the streaming partial is shared by `Arc` from the
    /// agent loop through the event and this queue — no deep copies per delta.
    MessageUpdate(rpi_ai::types::SharedAssistantMessage),
    MessageEnd(AgentMessage),
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        partial_result: serde_json::Value,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        result: serde_json::Value,
        is_error: bool,
        /// `durationMs` from the event (agent-loop.ts `tool_execution_end`
        /// @ b4afdddf): rides the event, not the result payload.
        duration_ms: Option<u64>,
    },
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    EntryAppended(SessionEntry),
    SessionInfoChanged {
        name: Option<String>,
    },
    ThinkingLevelChanged(ThinkingLevel),
    BashExecutionUpdate {
        id: Option<String>,
        delta: String,
    },
    ExtensionError {
        extension_path: String,
        event: String,
        error: String,
    },
    AgentSettled {
        /// `aborted` from the V17-06 `agent_settled` payload
        /// (`_agentRunAbortRequested`, agent-session.ts:1083). Aborted runs
        /// report `idle` instead of `done`.
        aborted: bool,
    },
    CompactionStart(CompactionReason),
    CompactionEnd {
        reason: CompactionReason,
        result: Option<Box<rpi_agent::compaction::CompactionResult>>,
        aborted: bool,
        will_retry: bool,
        error_message: Option<String>,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    SummarizationRetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    SummarizationRetryAttemptStart(RetrySource),
    SummarizationRetryFinished,
    /// Mode-internal: clear the editor (Ctrl+C single press).
    ClearEditor,
    /// Mode-internal: refresh the editor border color (bash mode /
    /// thinking level change) from outside the editor lock.
    RefreshEditorBorder,
    /// Mode-internal: the Escape key was pressed while the editor had focus
    /// (deferred from the dispatch — the handler cannot lock the editor it
    /// is dispatched from).
    Escape,
    /// Mode-internal: the theme watcher detected a change to the current
    /// custom theme file (theme.ts:921-932). The drain reloads the file and
    /// applies the new theme; the watcher thread never touches the theme
    /// fields itself.
    ThemeChanged,
    /// Mode-internal: apply a resolved theme name from the `/settings` theme
    /// change (theme-controller.ts `applyFromSettings`, 37-60). Routed
    /// through the drain so [`InteractiveUi::apply_theme`] never runs inside
    /// a component callback (lock contract); automatic pairs resolve the
    /// terminal appearance asynchronously and push the resolved branch name.
    ApplyThemeName(String),
    /// Mode-internal: the terminal reported its colors (single-pass OSC
    /// 10/11/4 query, theme-controller.ts `applyTerminalColors` 113-124).
    /// Routed through the drain so regeneration happens on the driver
    /// thread.
    ApplyTerminalColors(rpi_tui::terminal_colors::TerminalColors),
    /// Mode-internal: hot-swap the TUI renderer from the `/settings`
    /// tui-mode change (interactive-mode.ts:4559-4567). MUST be routed
    /// through the drain: the settings callback fires inside the focused
    /// component's `handle_input`, which runs with the renderer's inner
    /// lock held (`TuiMainScreen::tick` / `TuiAltScreen` equivalent), and
    /// `switch_tui_mode` calls blocking-lock APIs (`capture_render_state`,
    /// `stop`, `start`) that would self-deadlock the non-reentrant mutex if
    /// invoked synchronously from the dispatch.
    SwitchTuiMode(TuiMode),
    /// Mode-internal: the git branch watcher observed a branch change and
    /// already updated the `FooterDataProvider`; the drain invalidates the
    /// footer (upstream `onBranchChange` subscriber,
    /// interactive-mode.ts:807-809).
    GitBranchChanged,
    /// Mode-internal: the startup version check found a newer release
    /// (interactive-mode.ts:843-847 → `showNewVersionNotification`).
    NewVersionAvailable(crate::core::version_check::LatestRpiRelease),
    /// The blocking startup package probe completed. It is drained even with
    /// no updates so Windows can restore the terminal title after npm exits.
    PackageUpdateCheckCompleted {
        packages: Vec<String>,
        channel: crate::core::version_check::UpdateChannel,
    },
    /// Mode-internal: the async tmux keyboard check resolved with a warning
    /// (interactive-mode.ts:1180-1185 → `showWarning`). Routed through the
    /// drain like every other async result (the chat container is mutated
    /// on the driver thread).
    ShowWarning(String),
    /// `/share`: the loader's `on_abort` (interactive-mode.ts:5549-5554) —
    /// kill gh, restore the editor, clean up, "Share cancelled".
    ShareAbort,
    /// `/share`: the gist worker finished
    /// (interactive-mode.ts:5575-5602).
    ShareCompleted(crate::core::share::GistCreateOutcome),
    /// Mode-internal: Alt+Up dequeue (deferred — restore touches the editor).
    Dequeue,
    /// Mode-internal: `app.message.copy` (interactive-mode.ts:2895-2896 →
    /// `void this.handleCopyCommand({ flashConfirmation: true,
    /// preferSelection: true })` @ 9841914, 4e4949299). Deferred like the
    /// upstream fire-and-forget promise: the prefer-selection fork reads
    /// alt-screen selection state whose lock is held by the input dispatch
    /// invoking this action, and `copy_active_selection_to_clipboard` must
    /// not block on that non-reentrant mutex.
    CopyMessage {
        prefer_selection: bool,
    },
    /// Mode-internal: clipboard paste (deferred — insertion touches the
    /// editor and clipboard reads block).
    PasteImage,
    /// Mode-internal: the background clipboard reader finished; the drain
    /// applies the payload without touching the clipboard/subprocess APIs.
    ClipboardPasteReady(ClipboardPaste),
    /// Mode-internal: a progressive session-list loader published events
    /// (dfbf793b7 @ 19451accd, V15-04 FR-A). The drain applies them to the
    /// mounted session selector via its typed slot; the loader threads
    /// never lock the component themselves (lock contract — the same
    /// discipline as the git branch watcher).
    SessionListEvent,
    /// An async tool renderer completed. The weak handle targets exactly the
    /// mounted component without retaining dropped tools or risking id reuse.
    RefreshTool(Weak<Mutex<ToolExecutionComponent>>),
}

impl From<AgentSessionEvent> for UiCommand {
    fn from(event: AgentSessionEvent) -> Self {
        match event {
            AgentSessionEvent::AgentEnd(_) => UiCommand::AgentEnd,
            AgentSessionEvent::Agent(event) => match *event {
                AgentEvent::AgentStart => UiCommand::AgentStart,
                AgentEvent::AgentEnd { .. } => UiCommand::AgentEnd,
                AgentEvent::TurnStart => UiCommand::TurnStart,
                AgentEvent::TurnEnd { .. } => UiCommand::TurnEnd,
                AgentEvent::MessageStart { message } => UiCommand::MessageStart(message),
                AgentEvent::MessageUpdate { message, .. } => UiCommand::MessageUpdate(message),
                AgentEvent::MessageEnd { message } => UiCommand::MessageEnd(message),
                AgentEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                    ..
                } => UiCommand::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                },
                AgentEvent::ToolExecutionUpdate {
                    tool_call_id,
                    partial_result,
                    ..
                } => UiCommand::ToolExecutionUpdate {
                    tool_call_id,
                    partial_result,
                },
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    result,
                    is_error,
                    duration_ms,
                    ..
                } => UiCommand::ToolExecutionEnd {
                    tool_call_id,
                    result,
                    is_error,
                    duration_ms,
                },
            },
            AgentSessionEvent::Compaction(event) => match *event {
                CompactionEvent::CompactionStart { reason } => UiCommand::CompactionStart(reason),
                CompactionEvent::CompactionEnd {
                    reason,
                    result,
                    aborted,
                    will_retry,
                    error_message,
                } => UiCommand::CompactionEnd {
                    reason,
                    result,
                    aborted,
                    will_retry,
                    error_message,
                },
                CompactionEvent::SummarizationRetryScheduled {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                } => UiCommand::SummarizationRetryScheduled {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                },
                CompactionEvent::SummarizationRetryAttemptStart { source } => {
                    UiCommand::SummarizationRetryAttemptStart(source)
                }
                CompactionEvent::SummarizationRetryFinished => {
                    UiCommand::SummarizationRetryFinished
                }
            },
            AgentSessionEvent::Session(event) => match event {
                crate::core::agent_session::SessionEvent::AgentSettled { aborted } => {
                    UiCommand::AgentSettled { aborted }
                }
                crate::core::agent_session::SessionEvent::QueueUpdate {
                    steering,
                    follow_up,
                } => UiCommand::QueueUpdate {
                    steering,
                    follow_up,
                },
                crate::core::agent_session::SessionEvent::EntryAppended { entry } => {
                    UiCommand::EntryAppended(*entry)
                }
                crate::core::agent_session::SessionEvent::SessionInfoChanged { name } => {
                    UiCommand::SessionInfoChanged { name }
                }
                crate::core::agent_session::SessionEvent::ThinkingLevelChanged { level } => {
                    UiCommand::ThinkingLevelChanged(level)
                }
                crate::core::agent_session::SessionEvent::AutoRetryStart {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                } => UiCommand::AutoRetryStart {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                },
                crate::core::agent_session::SessionEvent::AutoRetryEnd {
                    success,
                    attempt,
                    final_error,
                } => UiCommand::AutoRetryEnd {
                    success,
                    attempt,
                    final_error,
                },
                crate::core::agent_session::SessionEvent::BashExecutionUpdate { id, delta } => {
                    UiCommand::BashExecutionUpdate { id, delta }
                }
                crate::core::agent_session::SessionEvent::ExtensionError {
                    extension_path,
                    event,
                    error,
                } => UiCommand::ExtensionError {
                    extension_path,
                    event,
                    error,
                },
            },
        }
    }
}

// =============================================================================
// Component-tree helpers
// =============================================================================

/// Tree entry rendering through a shared handle (region pattern): the mode
/// keeps the concrete `Arc<Mutex<T>>` for mutations from the drain, the tree
/// owns this thin wrapper. `render`/`invalidate` lock the handle; the drain
/// and the render loop run on the same (driver) thread, so the locks never
/// contend.
struct SharedChild<T: Component>(Arc<Mutex<T>>);

impl<T: Component> Component for SharedChild<T> {
    fn render(&self, width: usize) -> Vec<String> {
        lock(&self.0).render(width)
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        lock(&self.0).handle_mouse(event)
    }

    fn invalidate(&mut self) {
        lock(&self.0).invalidate();
    }

    fn set_expanded(&mut self, expanded: bool) {
        lock(&self.0).set_expanded(expanded);
    }

    /// Forwards the chat-region walk's thinking-visibility toggle to the
    /// wrapped component (upstream shares the component object itself).
    fn set_hide_thinking_block(&mut self, hide: bool) {
        lock(&self.0).set_hide_thinking_block(hide);
    }

    /// Forwards the `"setOutputPad" in child` walk (#10557) to the wrapped
    /// component.
    fn set_output_pad(&mut self, output_pad: usize) {
        lock(&self.0).set_output_pad(output_pad);
    }

    /// Forwards the `child instanceof ToolExecutionComponent` show-images
    /// walk (#59) to the wrapped component.
    fn set_show_images(&mut self, show: bool) {
        lock(&self.0).set_show_images(show);
    }

    /// Forwards the `child instanceof ToolExecutionComponent` image-width
    /// walk (#59) to the wrapped component.
    fn set_image_width_cells(&mut self, width: usize) {
        lock(&self.0).set_image_width_cells(width);
    }

    /// V19-06: the wrapper is transparent to the cross-frame identity
    /// protocol, so a trusted region (an assistant message) is validated by
    /// its own `(instance id, revision)` in the transcript height index.
    fn cache_revision(&self) -> Option<u64> {
        lock(&self.0).cache_revision()
    }

    fn cache_instance_id(&self) -> Option<u64> {
        lock(&self.0).cache_instance_id()
    }

    fn cache_revision_marks_dirty(&self) -> bool {
        lock(&self.0).cache_revision_marks_dirty()
    }

    /// V19-06: a region over a transcript document (a `Container`) exposes
    /// the document contract, so the fullscreen transcript measures the
    /// nested regions through their height indexes.
    fn as_transcript_document(&self) -> Option<&dyn TranscriptDocument> {
        lock(&self.0).as_transcript_document()?;
        Some(self)
    }
}

impl<T: Component> TranscriptDocument for SharedChild<T> {
    fn sync(&self, width: usize) -> TranscriptSync {
        lock(&self.0).as_transcript_document().map_or(
            TranscriptSync {
                stamp: 0,
                height: 0,
            },
            |document| document.sync(width),
        )
    }
    fn total_height(&self) -> usize {
        lock(&self.0)
            .as_transcript_document()
            .map_or(0, |d| d.total_height())
    }
    fn child_count(&self) -> usize {
        lock(&self.0)
            .as_transcript_document()
            .map_or(0, |d| d.child_count())
    }
    fn revision_at(&self, index: usize) -> Option<u64> {
        lock(&self.0).as_transcript_document()?.revision_at(index)
    }
    fn height_at(&self, index: usize) -> Option<usize> {
        lock(&self.0).as_transcript_document()?.height_at(index)
    }
    fn visible_range(&self, scroll_top: usize, viewport: usize, overscan: usize) -> Range<usize> {
        lock(&self.0)
            .as_transcript_document()
            .map_or(0..0, |d| d.visible_range(scroll_top, viewport, overscan))
    }
    fn render_range(&self, children: Range<usize>, width: usize) -> Arc<[String]> {
        lock(&self.0).as_transcript_document().map_or_else(
            || Arc::from(Vec::new()),
            |d| d.render_range(children, width),
        )
    }
    fn rows(&self, rows: Range<usize>, width: usize) -> Arc<[String]> {
        lock(&self.0)
            .as_transcript_document()
            .map_or_else(|| Arc::from(Vec::new()), |d| d.rows(rows, width))
    }
    fn line(&self, row: usize, width: usize) -> Option<String> {
        lock(&self.0).as_transcript_document()?.line(row, width)
    }
    fn materialize(&self, width: usize) -> Arc<[String]> {
        lock(&self.0)
            .as_transcript_document()
            .map_or_else(|| Arc::from(Vec::new()), |d| d.materialize(width))
    }
    fn prompt_rows(&self) -> Vec<usize> {
        lock(&self.0)
            .as_transcript_document()
            .map_or_else(Vec::new, |d| d.prompt_rows())
    }
    fn block_row(&self, index: usize) -> usize {
        lock(&self.0)
            .as_transcript_document()
            .map_or(0, |d| d.block_row(index))
    }
    fn stats(&self) -> TranscriptStats {
        lock(&self.0)
            .as_transcript_document()
            .map_or_else(TranscriptStats::default, |document| document.stats())
    }
}

/// Tree entry for a shared focusable component (selectors, T12-S5a): the
/// TUI owns this wrapper; the mode keeps the concrete `Arc<Mutex<T>>` and
/// drives it through the drain. `focused` state lives in the wrapped
/// component (its `Focusable` impl), which is what the wrapper delegates to.
struct FocusableRegion<T: Component + Focusable>(Arc<Mutex<T>>);

impl<T: Component + Focusable> Component for FocusableRegion<T> {
    fn render(&self, width: usize) -> Vec<String> {
        lock(&self.0).render(width)
    }

    fn handle_input(&mut self, data: &str) {
        lock(&self.0).handle_input(data);
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        lock(&self.0).handle_mouse(event)
    }

    fn invalidate(&mut self) {
        lock(&self.0).invalidate();
    }

    fn as_focusable(&self) -> Option<&dyn Focusable> {
        Some(self)
    }

    fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }
}

impl<T: Component + Focusable> Focusable for FocusableRegion<T> {
    fn focused(&self) -> bool {
        lock(&self.0).focused()
    }

    fn set_focused(&mut self, focused: bool) {
        lock(&self.0).set_focused(focused);
    }
}

/// Container child that delegates to a type-erased [`SharedComponent`]
/// (interactive-mode.ts `editorContainer` content-swap pattern): the entry
/// stays addressable as a `SharedComponent` — focus target identity for
/// `set_focus` — while rendering as container content. Upstream mounts the
/// editor/selector objects directly in `editorContainer`; the port needs
/// this delegating wrapper because `Container.children` are boxed values.
///
/// Used by the editor container: selectors swap in for the editor by
/// replacing the container CONTENT (visible in both regular and fullscreen
/// mode, since the container itself stays mounted in the children list and
/// the fullscreen dock), instead of swapping top-level TUI children (which
/// fullscreen never renders — the layout root replaces them).
struct SharedEntry(SharedComponent);

impl Component for SharedEntry {
    fn render(&self, width: usize) -> Vec<String> {
        lock(&self.0).render(width)
    }

    fn handle_input(&mut self, data: &str) {
        lock(&self.0).handle_input(data);
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        // Upstream: the editor container forwards clicks through
        // `dispatchMouseEvent(child)` and passes the child's dispatch
        // result through verbatim (tui.ts:355-358 — a plain Container
        // defines no `handleInput`, so the result's `focusTarget` stays the
        // CHILD). The port's bare `Event` result carries no target, so the
        // outer dispatcher would attach the container ENTRY as the focus
        // target — a keyboard-dead wrapper (`Container::handle_input` is a
        // no-op): a left click on the editor/selector rows moved keyboard
        // focus off the editor and every following keystroke died (the
        // fullscreen "input frozen after first interaction" report).
        // Re-resolve through `dispatch_mouse_event` so the entry's inner
        // shared component stays both the gesture target and the focus
        // target, exactly like the upstream child dispatch
        // (mouse-region.ts:26 pass-through pattern).
        rpi_tui::tui::dispatch_mouse_event(&self.0, event).map(TuiMouseHandlerResult::Forwarded)
    }

    fn invalidate(&mut self) {
        lock(&self.0).invalidate();
    }

    fn set_expanded(&mut self, expanded: bool) {
        lock(&self.0).set_expanded(expanded);
    }

    fn set_output_pad(&mut self, output_pad: usize) {
        // `"setOutputPad" in child` walk equivalent (#10557): a selector or
        // dashed editor mounted in the editor container is not a transcript
        // block; forwarding keeps the wrapper transparent.
        lock(&self.0).set_output_pad(output_pad);
    }

    fn set_show_images(&mut self, show: bool) {
        // Transparent-forwarding counterpart of the tool-component walk
        // (#59); the editor container never holds tool executions.
        lock(&self.0).set_show_images(show);
    }

    fn set_image_width_cells(&mut self, width: usize) {
        // Transparent-forwarding counterpart of the tool-component walk
        // (#59).
        lock(&self.0).set_image_width_cells(width);
    }

    fn as_focusable(&self) -> Option<&dyn Focusable> {
        Some(self)
    }

    fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }
}

impl Focusable for SharedEntry {
    fn focused(&self) -> bool {
        lock(&self.0)
            .as_focusable()
            .map(|f| f.focused())
            .unwrap_or(false)
    }

    fn set_focused(&mut self, focused: bool) {
        if let Some(f) = lock(&self.0).as_focusable_mut() {
            f.set_focused(focused);
        }
    }
}

/// The address of a boxed child inside a container — used for removal by
/// identity (mirrors `Container::remove_child`'s pointer comparison). Stored
/// as `usize` and never dereferenced; valid because the box stays owned by
/// the container until the removal.
fn child_address(child: &dyn Component) -> usize {
    child as *const dyn Component as *const () as usize
}

/// Remove the child whose address matches (upstream `removeChild` identity
/// semantics without holding a reference).
fn remove_child_by_address(container: &mut Container, address: usize) {
    container
        .children
        .retain(|child| child_address(child) != address);
}

/// The index of the child whose address matches, if any (upstream
/// `indexOf` reference-equality lookup without holding a reference).
/// Same-key widget re-mounts swap **in place** at this index — upstream
/// `Map.set` on an existing key keeps its insertion position, so a
/// re-mount must not sink to the container end (rpi#27).
fn child_index_by_address(container: &Container, address: usize) -> Option<usize> {
    container
        .children
        .iter()
        .position(|child| child_address(&**child) == address)
}

/// The streaming assistant message currently being rendered
/// (interactive-mode.ts:365-366).
struct StreamingTrack {
    handle: Arc<Mutex<crate::modes::interactive::components::AssistantMessageComponent>>,
    /// Address of the `SharedChild` wrapper inside the chat container, for
    /// the `agent_end` safety-net removal (interactive-mode.ts:3055-3059).
    entry_address: usize,
}

/// The status container's active indicator (upstream `activeStatusIndicator`
/// and `idleStatus`; `Idle` renders nothing). Since c1d4c8011 every kind
/// tracks whether it is embedded in the editor border (upstream
/// `activeWorkingIndicatorEmbedded`, interactive-mode.ts:407 — the name
/// predates the all-kinds embedding): embedded indicators render nothing in
/// the status row, and the editor border hosts the shared handle.
enum ActiveStatus {
    Idle,
    Working {
        indicator: Arc<Mutex<WorkingStatusIndicator>>,
        embedded: bool,
    },
    Retry {
        indicator: Arc<Mutex<RetryStatusIndicator>>,
        embedded: bool,
    },
    Compaction {
        indicator: Arc<Mutex<CompactionStatusIndicator>>,
        embedded: bool,
    },
    BranchSummary {
        indicator: Arc<Mutex<BranchSummaryStatusIndicator>>,
        embedded: bool,
    },
}

impl ActiveStatus {
    fn kind(&self) -> Option<StatusIndicatorKind> {
        match self {
            ActiveStatus::Idle => None,
            ActiveStatus::Working { .. } => Some(StatusIndicatorKind::Working),
            ActiveStatus::Retry { .. } => Some(StatusIndicatorKind::Retry),
            ActiveStatus::Compaction { .. } => Some(StatusIndicatorKind::Compaction),
            ActiveStatus::BranchSummary { .. } => Some(StatusIndicatorKind::BranchSummary),
        }
    }

    /// The shared handle for the editor border slot (upstream passes the
    /// `StatusIndicator` object itself; `Idle` has none).
    fn shared(&self) -> Option<SharedStatusIndicator> {
        match self {
            ActiveStatus::Idle => None,
            ActiveStatus::Working { indicator, .. } => {
                Some(SharedStatusIndicator::Working(Arc::clone(indicator)))
            }
            ActiveStatus::Retry { indicator, .. } => {
                Some(SharedStatusIndicator::Retry(Arc::clone(indicator)))
            }
            ActiveStatus::Compaction { indicator, .. } => {
                Some(SharedStatusIndicator::Compaction(Arc::clone(indicator)))
            }
            ActiveStatus::BranchSummary { indicator, .. } => {
                Some(SharedStatusIndicator::BranchSummary(Arc::clone(indicator)))
            }
        }
    }

    fn dispose(&mut self) {
        match self {
            ActiveStatus::Idle => {}
            ActiveStatus::Working { indicator, .. } => lock(indicator).dispose(),
            ActiveStatus::Retry { indicator, .. } => lock(indicator).dispose(),
            ActiveStatus::Compaction { indicator, .. } => lock(indicator).dispose(),
            ActiveStatus::BranchSummary { indicator, .. } => lock(indicator).dispose(),
        }
    }
}

impl Component for ActiveStatus {
    fn render(&self, width: usize) -> Vec<String> {
        match self {
            ActiveStatus::Idle => Vec::new(),
            // The embedded indicator lives in the editor's top border; the
            // status row stays empty (showStatusIndicator,
            // interactive-mode.ts:2180-2188).
            ActiveStatus::Working {
                indicator,
                embedded: false,
            } => lock(indicator).render(width),
            ActiveStatus::Retry {
                indicator,
                embedded: false,
            } => lock(indicator).render(width),
            ActiveStatus::Compaction {
                indicator,
                embedded: false,
            } => lock(indicator).render(width),
            ActiveStatus::BranchSummary {
                indicator,
                embedded: false,
            } => lock(indicator).render(width),
            ActiveStatus::Working { embedded: true, .. }
            | ActiveStatus::Retry { embedded: true, .. }
            | ActiveStatus::Compaction { embedded: true, .. }
            | ActiveStatus::BranchSummary { embedded: true, .. } => Vec::new(),
        }
    }

    fn invalidate(&mut self) {
        match self {
            ActiveStatus::Idle => {}
            ActiveStatus::Working { indicator, .. } => lock(indicator).invalidate(),
            ActiveStatus::Retry { indicator, .. } => lock(indicator).invalidate(),
            ActiveStatus::Compaction { indicator, .. } => lock(indicator).invalidate(),
            ActiveStatus::BranchSummary { indicator, .. } => lock(indicator).invalidate(),
        }
    }
}

/// Write the `embedded` flag on any indicator variant (`showStatusIndicator`
/// decides it after the editor opt-in probe; upstream mutates
/// `activeWorkingIndicatorEmbedded` instead, interactive-mode.ts:2183).
fn set_embedded(status: &mut ActiveStatus, embedded: bool) {
    match status {
        ActiveStatus::Idle => {}
        ActiveStatus::Working { embedded: slot, .. }
        | ActiveStatus::Retry { embedded: slot, .. }
        | ActiveStatus::Compaction { embedded: slot, .. }
        | ActiveStatus::BranchSummary { embedded: slot, .. } => *slot = embedded,
    }
}

/// `CompactionQueuedMessage` (interactive-mode.ts:192-195).
#[derive(Debug, Clone)]
struct CompactionQueuedMessage {
    text: String,
    mode: StreamingBehavior,
}

/// Flush payload for the compaction queue (V17-11 FR-A): the previous
/// generation counter plus the `compaction_end` event's `willRetry` flag.
/// Upstream passes `{ willRetry: event.willRetry }` directly to
/// `flushCompactionQueue` (interactive-mode.ts:3733); the watch channel is
/// the Rust equivalent of that call, so the flag rides the signal instead of
/// a second channel (02 §1.3 裁决 5; the `compaction_end` event contract is
/// unchanged).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FlushSignal {
    generation: u64,
    will_retry: bool,
}

/// Render options for [`InteractiveUi::render_session_entries`]
/// (interactive-mode.ts:3340-3342).
#[derive(Debug, Clone, Copy, Default)]
struct RenderOptions {
    update_footer: bool,
    populate_history: bool,
}

/// Editor submit / follow-up command, plus selector picks routed back to the
/// run loop (the selector callbacks run on the driver thread and have no
/// runtime access; the run loop owns the runtime).
enum EditorInput {
    Submit(String),
    /// Alt+Enter follow-up (handleFollowUp, interactive-mode.ts:3727-3757).
    #[allow(dead_code)]
    FollowUp(String),
    /// Session-selector pick (interactive-mode.ts:4779-4781): resume the
    /// session file via `InteractiveMode::handle_resume_command`.
    ResumeSession(String),
    /// User-message-selector pick (interactive-mode.ts:4589-4602): fork from
    /// the entry via `InteractiveMode::handle_fork_command`.
    ForkFrom(String),
    /// Extension `ctx.command.*` session-control action (V17-11 FR-B R2):
    /// queued through the inbox so the run loop owns the mutation and the
    /// TUI event pump is never re-entered from inside an extension command.
    ExtensionCommand(Box<ExtensionSessionCommand>),
}

/// One queued extension session-control command (V17-11 FR-B R2). The
/// actions mirror the upstream `ExtensionCommandContextActions` handlers
/// (interactive-mode.ts:2000-2030); they are plain data (plus the
/// `withSession` callback Arcs) so the action can be sent to the run loop.
enum ExtensionSessionCommand {
    NewSession {
        parent_session: Option<String>,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    },
    Fork {
        entry_id: String,
        position: Option<String>,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    },
    NavigateTree {
        target_id: String,
        options: rpi_ext_host::api::NavigateTreeOptions,
    },
    SwitchSession {
        session_path: String,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    },
    Reload,
}

/// `RunCommand` derives `Debug`; the callback `Arc`s inside the session
/// command are not printable, so report their presence instead.
impl std::fmt::Debug for ExtensionSessionCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NewSession {
                parent_session,
                with_session,
            } => formatter
                .debug_struct("NewSession")
                .field("parent_session", parent_session)
                .field("with_session", &with_session.is_some())
                .finish(),
            Self::Fork {
                entry_id,
                position,
                with_session,
            } => formatter
                .debug_struct("Fork")
                .field("entry_id", entry_id)
                .field("position", position)
                .field("with_session", &with_session.is_some())
                .finish(),
            Self::NavigateTree { target_id, options } => formatter
                .debug_struct("NavigateTree")
                .field("target_id", target_id)
                .field("options", options)
                .finish(),
            Self::SwitchSession {
                session_path,
                with_session,
            } => formatter
                .debug_struct("SwitchSession")
                .field("session_path", session_path)
                .field("with_session", &with_session.is_some())
                .finish(),
            Self::Reload => formatter.write_str("Reload"),
        }
    }
}

/// Which `ProgramResumeReporter` call a report request maps to
/// (program-resume-reporter.ts: `report` / `reportIfNone` / `reportAgain` /
/// `clear`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProgramResumeReport {
    Report,
    IfNone,
    /// Constructed by the SIGCONT handler only (unix); tests cover it.
    #[cfg_attr(not(unix), allow(dead_code))]
    Again,
    Clear,
}

/// `CompactionCostNotice.kind` (interactive-mode.ts:207-210 @ 836aee6d3):
/// which persisted summary usage a cost notice derives from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionCostKind {
    Compaction,
    BranchSummary,
}

/// `ReasoningDropDiagnostic` (interactive-mode.ts:500-524 @ fb0fe823): one
/// assistant diagnostic type that lists reasoning a provider withheld from
/// the model — the provider name for the notice, the transformation `type`
/// of a withheld block, and its singular/plural nouns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReasoningDropDiagnostic {
    provider: &'static str,
    dropped_type: &'static str,
    noun: [&'static str; 2],
}

/// `REASONING_DROP_DIAGNOSTICS` (interactive-mode.ts:515-524 @ fb0fe823).
const REASONING_DROP_DIAGNOSTICS: [(&str, ReasoningDropDiagnostic); 2] = [
    (
        "anthropic_input_transformations",
        ReasoningDropDiagnostic {
            provider: "Anthropic",
            dropped_type: "thinking_dropped",
            noun: ["thinking block", "thinking blocks"],
        },
    ),
    (
        "openai_input_transformations",
        ReasoningDropDiagnostic {
            provider: "OpenAI",
            dropped_type: "reasoning",
            noun: ["reasoning item", "reasoning items"],
        },
    ),
];

/// `DroppedReasoning` (interactive-mode.ts:526-530 @ fb0fe823).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DroppedReasoning {
    diagnostic: ReasoningDropDiagnostic,
    count: usize,
    reasons: Vec<String>,
}

/// `getDroppedReasoning` (interactive-mode.ts:533-554 @ fb0fe823): count the
/// reasoning blocks a provider reported as withheld from the request that
/// produced `message`. Session data: diagnostic details are untyped JSON.
fn dropped_reasoning(message: &rpi_ai::types::AssistantMessage) -> Option<DroppedReasoning> {
    for diagnostic in message.diagnostics.as_deref().unwrap_or(&[]) {
        let Some((_, kind)) = REASONING_DROP_DIAGNOSTICS
            .iter()
            .find(|(kind_name, _)| *kind_name == diagnostic.kind)
        else {
            continue;
        };
        let transformations = diagnostic
            .details
            .as_ref()
            .and_then(|details| details.get("transformations"))
            .and_then(serde_json::Value::as_array)?;
        let dropped: Vec<&serde_json::Value> = transformations
            .iter()
            .filter(|transformation| {
                transformation
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    == Some(kind.dropped_type)
            })
            .collect();
        if dropped.is_empty() {
            continue;
        }
        let mut reasons: Vec<String> = Vec::new();
        for transformation in &dropped {
            if let Some(reason) = transformation
                .get("reason")
                .and_then(serde_json::Value::as_str)
                && !reasons.iter().any(|known| known == reason)
            {
                reasons.push(reason.to_owned());
            }
        }
        return Some(DroppedReasoning {
            diagnostic: *kind,
            count: dropped.len(),
            reasons,
        });
    }
    None
}

/// `sessionEntryToContextMessages` (session-manager.ts:383-405): project one
/// selected session entry into renderable messages. Plain custom entries are
/// display/state entries handled separately by the caller.
fn session_entry_to_context_messages(entry: &SessionEntry) -> Vec<AgentMessage> {
    match entry {
        SessionEntry::Message(message_entry) => vec![message_entry.message.clone()],
        SessionEntry::CustomMessage(custom_message_entry) => {
            vec![AgentMessage::Custom(CustomMessage {
                role: CustomRole::Custom,
                custom_type: custom_message_entry.custom_type.clone(),
                content: custom_message_entry.content.clone(),
                display: custom_message_entry.display,
                details: custom_message_entry.details.clone(),
                timestamp: parse_iso8601_ms(&custom_message_entry.timestamp).unwrap_or(0),
            })]
        }
        SessionEntry::BranchSummary(branch_summary) if !branch_summary.summary.is_empty() => {
            vec![AgentMessage::BranchSummary(BranchSummaryMessage {
                role: BranchSummaryRole::BranchSummary,
                summary: branch_summary.summary.clone(),
                from_id: branch_summary.from_id.clone(),
                timestamp: parse_iso8601_ms(&branch_summary.timestamp).unwrap_or(0),
            })]
        }
        SessionEntry::Compaction(compaction) => {
            vec![AgentMessage::CompactionSummary(CompactionSummaryMessage {
                role: CompactionSummaryRole::CompactionSummary,
                summary: compaction.summary.clone(),
                tokens_before: compaction.tokens_before,
                timestamp: parse_iso8601_ms(&compaction.timestamp).unwrap_or(0),
            })]
        }
        _ => Vec::new(),
    }
}

/// `createCompactionSummaryMessage` (core/messages.ts:109-120) — the
/// "session compacted" entry appended after a successful compaction.
fn create_compaction_summary_message(summary: &str, tokens_before: u64) -> AgentMessage {
    AgentMessage::CompactionSummary(CompactionSummaryMessage {
        role: CompactionSummaryRole::CompactionSummary,
        summary: summary.to_string(),
        tokens_before,
        timestamp: now_millis() as i64,
    })
}

/// Convert a `ToolResultMessage` into the loose result state the component
/// renders (tool-execution.ts `updateResult` input shape). The error flag is
/// read from the message: a caller-supplied constant made the transcript
/// rebuild render persisted failures as successes (v0.1.6 review round-2
/// blocker).
fn tool_result_state_from_message(
    tool_result: &rpi_ai::types::ToolResultMessage,
) -> ToolResultState {
    ToolResultState {
        content: tool_result
            .content
            .iter()
            .map(|block| match block {
                ToolResultContent::Text(text) => ToolResultContentLoose::text(text.text.clone()),
                ToolResultContent::Image(image) => {
                    ToolResultContentLoose::image(image.data.clone(), image.mime_type.clone())
                }
            })
            .collect(),
        is_error: tool_result.is_error,
        details: tool_result.details.clone(),
        duration_ms: tool_result.duration_ms,
    }
}

/// Convert a partial/final tool result JSON (`{ content: [...], details }`)
/// into the loose result state (upstream spreads `...event.result`).
fn tool_result_state_from_value(value: &serde_json::Value, is_error: bool) -> ToolResultState {
    let mut content = Vec::new();
    let mut details = None;
    if let Some(object) = value.as_object() {
        if let Some(content_value) = object.get("content").and_then(|v| v.as_array()) {
            for block in content_value {
                let Some(block_object) = block.as_object() else {
                    continue;
                };
                match block_object.get("type").and_then(|t| t.as_str()) {
                    Some("text") => content.push(ToolResultContentLoose::text(
                        block_object
                            .get("text")
                            .and_then(|t| t.as_str())
                            .unwrap_or(""),
                    )),
                    Some("image") => content.push(ToolResultContentLoose::image(
                        block_object
                            .get("data")
                            .and_then(|d| d.as_str())
                            .unwrap_or(""),
                        block_object
                            .get("mimeType")
                            .and_then(|m| m.as_str())
                            .unwrap_or(""),
                    )),
                    _ => {}
                }
            }
        }
        details = object.get("details").cloned();
    }
    ToolResultState {
        content,
        is_error,
        details,
        // `result.durationMs` (agent-loop.ts:919-928): present on finalized
        // tool results, absent for legacy/deferred ones.
        duration_ms: value.get("durationMs").and_then(serde_json::Value::as_u64),
    }
}

/// Shared border-color slot type (see `InteractiveUi::border_color_slot`).
type BorderColorSlot = Arc<Mutex<Arc<dyn Fn(&str) -> String + Send + Sync>>>;

/// `getThinkingBorderColor` (theme.ts:407-425): map the thinking level to
/// its dedicated theme color.
fn thinking_border_color(
    theme: &Theme,
    level: ModelThinkingLevel,
) -> Box<dyn Fn(&str) -> String + Send + Sync> {
    let color = match level {
        ModelThinkingLevel::Off => "thinkingOff",
        ModelThinkingLevel::Minimal => "thinkingMinimal",
        ModelThinkingLevel::Low => "thinkingLow",
        ModelThinkingLevel::Medium => "thinkingMedium",
        ModelThinkingLevel::High => "thinkingHigh",
        ModelThinkingLevel::Xhigh => "thinkingXhigh",
        ModelThinkingLevel::Max => "thinkingMax",
    };
    let theme = theme.clone();
    Box::new(move |text: &str| theme.fg(color, text))
}

/// `getEditorTheme`/`getSelectListTheme` (theme.ts:1279-1284, 1224-1230).
fn editor_theme(theme: &Arc<Theme>) -> EditorTheme {
    let select_list = select_list_theme(theme);
    let theme = theme.clone();
    EditorTheme {
        border_color: Box::new(move |text: &str| theme.fg("borderMuted", text)),
        select_list,
    }
}

fn select_list_theme(theme: &Arc<Theme>) -> Arc<SelectListTheme> {
    let accent_theme = theme.clone();
    let selected_theme = theme.clone();
    let dim_theme = theme.clone();
    let scroll_theme = theme.clone();
    let error_theme = theme.clone();
    Arc::new(SelectListTheme {
        selected_prefix: Box::new(move |text: &str| accent_theme.fg("accent", text)),
        selected_text: Box::new(move |text: &str| selected_theme.fg("accent", text)),
        description: Box::new(move |text: &str| dim_theme.fg("dim", text)),
        scroll_info: Box::new(move |text: &str| scroll_theme.fg("dim", text)),
        no_match: Box::new(move |text: &str| error_theme.fg("error", text)),
    })
}

/// `createInteractiveTui` fullscreen branch (tui-renderer.ts:21-42 @ 9841914,
/// 00121ed99 + 79680533c + 4e4949299 + 4caa3c440 + #9618 `60e7e76bd`):
/// theme-aware search styling, the clickable jump-to-end indicator, the
/// copyOnSelect default and the verified `copySelection` injection. The
/// closures capture the shared theme handle so they follow theme changes
/// without recreating the renderer.
///
/// The injected clipboard write runs the full chain from
/// [`clipboard::copy_to_clipboard`] (#9618/#9688 platform commands, WSL
/// interop, gated OSC 52 — the same chain as the `/copy` door); failures
/// return the chain's error message for the 5s flash.
fn fullscreen_alt_screen_options(
    theme_handle: &Arc<Mutex<Arc<Theme>>>,
    copy_on_select: bool,
    wheel_scroll_lines: rpi_tui::wheel_scroll::WheelScrollLines,
    terminal: &rpi_tui::tui::SharedTerminal,
    clipboard_env_override: &Arc<Mutex<Option<clipboard::ClipboardEnv>>>,
) -> rpi_tui::tui_alt_screen::TuiAltScreenOptions {
    use rpi_tui::tui_alt_screen::{
        CopySelectionFn, CopySelectionOutcome, ScrollToEndIndicatorFn, SearchTextStyleFn,
        TuiAltScreenOptions,
    };
    use std::sync::Arc as StdArc;

    let style_search_match: StdArc<dyn Fn(&str) -> String + Send + Sync> = {
        let match_theme: Arc<Mutex<Arc<Theme>>> = Arc::clone(theme_handle);
        StdArc::new(move |text: &str| {
            let theme = lock(&match_theme);
            theme.bg("searchMatchBg", &theme.fg("searchMatchText", text))
        })
    };
    let search_match_style: SearchTextStyleFn = {
        let style = StdArc::clone(&style_search_match);
        StdArc::new(move |text: &str| Theme::underline(&style(text)))
    };
    let search_current_match_style: SearchTextStyleFn = {
        let style = StdArc::clone(&style_search_match);
        StdArc::new(move |text: &str| Theme::bold(&Theme::inverse(&style(text))))
    };
    let search_navigation_button_style: rpi_tui::alt_screen_search::NavigationButtonStyleFn =
        StdArc::new(move |text: &str, hovered: bool| {
            if hovered {
                Theme::underline(text)
            } else {
                text.to_string()
            }
        });
    let scroll_to_end_indicator: ScrollToEndIndicatorFn = {
        let indicator_theme: Arc<Mutex<Arc<Theme>>> = Arc::clone(theme_handle);
        StdArc::new(move || {
            let theme = lock(&indicator_theme);
            let shortcut = key_display_text("tui.altScreen.bottom");
            let label = if shortcut.is_empty() {
                " ↓ Jump to latest message ".to_string()
            } else {
                format!(" ↓ Jump to latest message · {shortcut} ")
            };
            theme.bg("selectedBg", &theme.fg("text", &label))
        })
    };

    let copy_selection: CopySelectionFn = {
        let terminal = Arc::clone(terminal);
        let clipboard_env_override = Arc::clone(clipboard_env_override);
        StdArc::new(move |text: &str| {
            // The full #9618/#9688 chain (see the clipboard module header):
            // platform commands → WSL interop → gated OSC 52. Errors carry
            // the platform guidance for the 5s flash.
            let env = lock(&clipboard_env_override)
                .clone()
                .unwrap_or_else(clipboard::ClipboardEnv::from_env);
            let result = clipboard::copy_to_clipboard(text, &env, &mut |payload| {
                lock(&terminal).write(payload);
            });
            match result {
                Ok(()) => CopySelectionOutcome::Copied,
                Err(message) => CopySelectionOutcome::Error(message),
            }
        })
    };

    TuiAltScreenOptions {
        search_match_style: Some(search_match_style),
        search_current_match_style: Some(search_current_match_style),
        search_navigation_button_style: Some(search_navigation_button_style),
        scroll_to_end_indicator: Some(scroll_to_end_indicator),
        copy_on_select: Some(copy_on_select),
        copy_selection: Some(copy_selection),
        wheel_scroll_lines: Some(wheel_scroll_lines),
        ..TuiAltScreenOptions::default()
    }
}

/// Resolve the active theme from settings (default `system`).
fn resolve_theme(session: &AgentSession, initial_theme_setting: Option<&str>) -> Arc<Theme> {
    // ThemeController constructor (theme-controller.ts:41-46): the
    // session-local `currentThemeSetting` (the `--use-theme` value) takes
    // priority over the persisted settings value; automatic pairs resolve
    // against the env-detected terminal background
    // (`detectTerminalBackgroundFromEnv`) until the async detection in
    // `init_auto_theme` refines it. Without a setting the system theme is
    // the default (`resolveThemeSetting(...) ?? SYSTEM_THEME_NAME`).
    let setting = initial_theme_setting
        .map(str::to_string)
        .or_else(|| session.settings_manager(|settings| settings.get_theme_setting()));
    let env_scheme = crate::modes::interactive::theme_watcher::detect_terminal_background_from_env(
        std::env::var("COLORFGBG").ok().as_deref(),
    );
    let terminal_theme = match env_scheme {
        rpi_tui::terminal_colors::TerminalColorScheme::Light => TerminalTheme::Light,
        rpi_tui::terminal_colors::TerminalColorScheme::Dark => TerminalTheme::Dark,
    };
    // The system theme starts in grayscale until `init_auto_theme` reports
    // the terminal colors (theme-controller.ts:42-44).
    crate::core::themes::mark_terminal_colors_pending();
    let theme_name = crate::core::themes::resolve_theme_setting(setting.as_deref(), terminal_theme)
        .unwrap_or_else(|| crate::core::themes::SYSTEM_THEME_NAME.to_string());
    let theme = load_theme(
        &theme_name,
        Some(crate::core::themes::terminal_color_mode()),
    )
    .unwrap_or_else(|_| {
        // Upstream replaces a failed load with the generated system theme
        // (theme-controller.ts:180), not with `dark` (v0.1.6 review P2-5);
        // `dark` stays as the final built-in safety net.
        crate::core::themes::load_theme(
            crate::core::themes::SYSTEM_THEME_NAME,
            Some(crate::core::themes::terminal_color_mode()),
        )
        .unwrap_or_else(|_| {
            load_theme("dark", Some(crate::core::themes::terminal_color_mode()))
                .expect("builtin dark theme must load")
        })
    });
    Arc::new(theme)
}

// =============================================================================
// InteractiveUi — the shared component-tree state
// =============================================================================

/// All component-tree state plus the UI logic that runs on the driver
/// thread (event drain) and inside editor dispatches (key handlers). The
/// interactive mode keeps one `Arc<InteractiveUi>`; the key-handler closures
/// capture it, which intentionally forms a cycle with the editor it lives in
/// (upstream GCs this; here the mode lives for the process lifetime).
/// `pub(crate)` so the slash-command handlers in `commands.rs` can
/// extend it.
/// One frame of the editor-region selector stack (ADR-0041 / b4afdddf):
/// each dialog/selector mounts on top of the previous one. `dialog` marks
/// host/extension dialogs that capture input and count for `ui.hasOverlay`;
/// inline editor components (`setEditorComponent`) share the region but do
/// not count as overlays. `blocked` is the OSC 7501 report to restore when
/// this frame becomes visible again.
struct SelectorFrame {
    entry: SharedComponent,
    dialog: bool,
    blocked: Option<BlockedStatus>,
    /// `true` for extension dialogs that must stack over the current frame;
    /// `false` for legacy host selectors / inline mounts that replace the
    /// current frame.
    push: bool,
}

pub(crate) type PackageUpdateChecker =
    dyn Fn(crate::core::version_check::UpdateChannel) -> Vec<String> + Send + Sync;

pub(crate) struct InteractiveUi {
    pub(crate) ui: TuiHandle,
    /// The bound session. Replaceable behind an `RwLock` so session
    /// switching (`/new`/`/resume`/`/clone`/`/fork`/`/import`) can rebind the
    /// shared `ui_state` (upstream `rebindCurrentSession`,
    /// interactive-mode.ts:1732-1758). Access only through
    /// [`InteractiveUi::session`] / [`InteractiveUi::set_session`]: the read
    /// guard never outlives the cheap `AgentSession` clone (Arc inner), so
    /// no lock is held across session calls — same lock contract as the
    /// component tree (D-019).
    session: RwLock<AgentSession>,
    /// The active theme. `Mutex` because the theme watcher / auto-theme
    /// listener swaps it on the driver thread while the run loop reads it
    /// (T12-S6; the write always happens on the driver thread via
    /// [`InteractiveUi::apply_theme`]). `Arc` so themed components
    /// (the startup header, loaded resources, chat notices) can share the
    /// slot and rebuild their text on a theme change (#9973/ThemedText,
    /// bf8e4b953).
    pub(crate) theme: crate::modes::interactive::components::ThemeHandle,
    /// `currentThemeSetting` (theme-controller.ts:22-23): session-local
    /// theme-setting override — set from `--use-theme`
    /// (`initialThemeSetting`) and updated on an explicit in-run theme
    /// selection (`setThemeSetting`). Preferred over the persisted setting
    /// wherever the controller reads `currentThemeSetting ??
    /// settingsManager.getThemeSetting()`. `Mutex` because settings-change
    /// callbacks write it on the driver thread while the color-scheme
    /// listener reads it.
    theme_setting_override: Mutex<Option<String>>,
    /// `activeThemeName` (theme-controller.ts:23): the theme currently
    /// applied, used by the terminal-color/scheme reapply logic to leave
    /// other selections alone. Written by [`Self::apply_theme`].
    active_theme_name: Mutex<Option<String>>,
    /// The markdown palette derived from [`Self::theme`] (theme.ts:1230-1271);
    /// swapped together with it.
    pub(crate) markdown_theme: Mutex<Arc<MarkdownTheme>>,
    pub(crate) render_handle: RenderHandle,
    event_queue: Arc<Mutex<VecDeque<UiCommand>>>,
    /// One clipboard read at a time; repeated Alt+V presses while a slow
    /// PowerShell probe is in flight are ignored.
    clipboard_paste_in_flight: Arc<AtomicBool>,

    // Tree regions (wrapped into the Tui's child list at init).
    header_container: Arc<Mutex<Container>>,
    loaded_resources_container: Arc<Mutex<Container>>,
    pub(crate) chat_container: Arc<Mutex<Container>>,
    pending_messages_container: Arc<Mutex<Container>>,
    status: Arc<Mutex<ActiveStatus>>,
    widgets_above: Arc<Mutex<Container>>,
    widgets_below: Arc<Mutex<Container>>,
    pub(crate) editor: Arc<Mutex<CustomEditor>>,
    footer: Arc<Mutex<FooterComponent>>,
    /// Shared with the footer and the git branch watcher
    /// (`git_branch_watcher.rs` reads `cwd` / writes `git_branch`).
    pub(crate) footer_data: Arc<FooterDataProvider>,

    /// The editor's focus identity (T12-S5a): the mounted tree entry is
    /// [`Self::editor_container_entry`]; this handle is the focus target and
    /// the container's idle content.
    editor_region: SharedComponent,
    /// `editorContainer` (interactive-mode.ts:403, 568-569): the permanently
    /// mounted container whose CONTENT is swapped between the editor region
    /// and the active selector. Selectors must swap container content, not
    /// top-level TUI children: in fullscreen mode the layout root replaces
    /// the children for rendering, so a child-level swap mounts the selector
    /// invisibly while it holds focus — the "hot-switch into fullscreen /
    /// /settings eats all input" bug.
    editor_container: Arc<Mutex<Container>>,
    /// The mounted tree entry wrapping [`Self::editor_container`], added to
    /// the TUI children and the fullscreen dock.
    editor_container_entry: SharedComponent,
    /// Header/footer tree entries (stored at init) + the active extension
    /// overrides (T15 W4 `setHeader`/`setFooter` region swaps).
    header_region: Mutex<Option<SharedComponent>>,
    footer_region: Mutex<Option<SharedComponent>>,
    custom_header: Mutex<Option<SharedComponent>>,
    custom_footer: Mutex<Option<SharedComponent>>,
    /// Clipboard environment override (V15-11 FR-A test seam): `None` →
    /// live snapshot per call ([`Self::clipboard_env`]). Shared with the
    /// fullscreen `copySelection` closure so both doors see the same env.
    pub(crate) clipboard_env_override: Arc<Mutex<Option<clipboard::ClipboardEnv>>>,
    /// Test-only injected clipboard command runner (`clipboard_env_override`
    /// precedent): lets the UI copy paths run the full chain without
    /// touching the host clipboard.
    pub(crate) clipboard_runner_override: Arc<Mutex<Option<clipboard::ClipboardRunnerOverride>>>,
    /// The active selector entry, if any (T12-S5a).
    active_selector: Mutex<Option<SharedComponent>>,
    /// Editor-region selector frames in open order (last = visible top).
    selector_stack: Mutex<Vec<SelectorFrame>>,
    /// Weak self-reference for callbacks that need the `Arc<InteractiveUi>`
    /// (selector onSelect closures, escape double-press actions).
    self_arc: Mutex<Option<std::sync::Weak<InteractiveUi>>>,
    /// The extension UI bridge installed on the extension host (T15 W4), so
    /// [`Self::apply_theme`] can ask it to rebuild mounted widgets against
    /// the new theme (TE11 FR-E.3 theme replay).
    extension_ui_bridge:
        Mutex<Option<Arc<super::interactive_mode::ui_bridge::InteractiveUiBridge>>>,
    /// Interactive custom UI components (ADR-0024 / V14-21 C1): the native
    /// host registry behind `ui.mountComponent` … `ui.disposeComponent`.
    pub(crate) component_registry: component_registry::ComponentRegistry,
    extension_overlays: Mutex<HashMap<u64, (OverlayHandle, bool)>>,
    next_extension_overlay_id: AtomicU64,
    /// V110-04 R110-TE59: the extension event bus, handed over by the
    /// answer-channel install hook; widgets that asked for heading clicks
    /// emit [`rpi_ext_host::api::EVENT_WIDGET_HEADING_CLICK`] here.
    pub(crate) extension_event_bus: Mutex<Option<rpi_ext_host::api::EventBus>>,

    /// The built-in startup header (only when not quiet), for the
    /// tools-expanded linkage (interactive-mode.ts:3812-3824).
    built_in_header: Mutex<Option<Arc<Mutex<ExpandableText>>>>,

    /// `this.changelogMarkdown` (interactive-mode.ts:1171-1196
    /// `getChangelogForDisplay`): the new-entry markdown computed at init
    /// (None when there is nothing newer than `lastChangelogVersion`);
    /// `/changelog` renders it, falling back to the placeholder.
    pub(crate) changelog_markdown: Mutex<Option<String>>,
    extension_changelog_updates: Mutex<Vec<ExtensionChangelogUpdate>>,

    /// Streaming assistant message (interactive-mode.ts:365-366).
    streaming: Mutex<Option<StreamingTrack>>,
    /// Tool call id → component (interactive-mode.ts:369).
    pending_tools: Mutex<HashMap<String, Arc<Mutex<ToolExecutionComponent>>>>,

    /// `toolOutputExpanded` (interactive-mode.ts:372).
    tool_output_expanded: Mutex<bool>,
    /// `hideThinkingBlock` (interactive-mode.ts:375).
    hide_thinking_block: Mutex<bool>,
    /// `outputPad` (interactive-mode.ts:376). Atomic because
    /// `apply_runtime_settings` refreshes it on session rebind
    /// (interactive-mode.ts:1715).
    output_pad: AtomicUsize,
    /// `programStatus` (interactive-mode.ts:550-554): reports working,
    /// blocked, done, and error states to terminals that support OSC 7501.
    /// Single status authority for the interactive layer (02 §1.3 裁决 3).
    pub(crate) program_status: Mutex<ProgramStatusReporter>,
    /// OSC 7577 program-resume reporter (program-resume-reporter.ts @
    /// fb0fe823); `None` unless the terminal supplied a token. The flags
    /// are kept beside it because the command is derived per report.
    pub(crate) program_resume: Mutex<Option<ProgramResumeReporter>>,
    pub(crate) program_resume_flags: Vec<String>,
    /// `hiddenThinkingLabel` (interactive-mode.ts:351-352). Mutex: the T15
    /// extension UI bridge updates it (`setHiddenThinkingLabel`).
    hidden_thinking_label: Mutex<String>,
    /// `workingVisible` (interactive-mode.ts:348). Atomic: the T15 bridge
    /// updates it (`setWorkingVisible`).
    working_visible: AtomicBool,
    /// `workingMessage` (interactive-mode.ts:347) — extension-driven (T15).
    working_message: Mutex<Option<String>>,

    /// Status-line coalescing (interactive-mode.ts:361-362): the last
    /// spacer/text pair appended by `showStatus`, tracked by child address
    /// (mirrors the upstream reference-identity check).
    last_status_spacer: Mutex<Option<usize>>,
    last_status_text: Mutex<Option<StatusTextTrack>>,

    /// `isBashMode` (interactive-mode.ts:386).
    is_bash_mode: Mutex<bool>,
    /// Shared copy of the editor border color fn (rpi seam for upstream's
    /// `(text) => this.editor.borderColor(text)` colorFn,
    /// interactive-mode.ts:2136-2139 @ 9841914): `update_editor_border_color`
    /// writes it, the embedded working indicator reads it at render time so
    /// thinking-level changes recolor the spinner without rebuilding it.
    /// A leaf lock — nothing locks the editor while holding it (no cycles).
    border_color_slot: BorderColorSlot,
    /// `bashComponent` (interactive-mode.ts:346) — the latest bash execution
    /// component; streaming output is appended through it (written by
    /// `handle_bash_command`, cleared on completion).
    #[allow(dead_code)] // write-only outside tests (interface parity)
    bash_component: Mutex<Option<Arc<Mutex<BashExecutionComponent>>>>,
    /// `pendingBashComponents` (interactive-mode.ts:352) — bash components
    /// deferred to the pending area while the agent is streaming; the entry
    /// address is stored for identity removal in
    /// `flush_pending_bash_components`.
    #[allow(dead_code)] // read only by flush + tests
    pending_bash_components: Mutex<Vec<(usize, Arc<Mutex<BashExecutionComponent>>)>>,
    /// Injectable `gh` runner for `/share` (core/share.rs; the W2
    /// `PackageCommandRunner` pattern). `SystemShareRunner` in production;
    /// tests swap a mock via [`InteractiveUi::set_share_runner`].
    pub(crate) share_runner: Mutex<Arc<dyn crate::core::share::ShareRunner>>,
    /// Injectable version-check transport (core/version_check.rs).
    /// `ReqwestLatestVersionTransport` in production; tests swap a no-op via
    /// [`InteractiveUi::set_latest_version_transport`] (same M1 discipline).
    pub(crate) latest_version_transport:
        Mutex<Arc<dyn crate::core::version_check::LatestVersionTransport>>,
    /// Blocking startup package probe. Tests replace it with a no-op so the
    /// interactive suite never reaches npm, Git, or the extension registry.
    package_update_checker: Mutex<Arc<PackageUpdateChecker>>,
    /// In-flight `/share` state between the loader swap and the gist
    /// worker's completion (interactive-mode.ts:5540-5560). `None` once the
    /// drain has settled the share (success, failure or abort) — the
    /// single-`take` makes a late completion/abort double-queue a no-op.
    pub(crate) share_state: Mutex<Option<ShareState>>,
    /// `lastSigintTime` / `lastEscapeTime` (interactive-mode.ts:354-355).
    last_sigint_time: AtomicU64,
    last_escape_time: AtomicU64,
    /// `anthropicSubscriptionWarningShown` (interactive-mode.ts:328 @
    /// b4afdddf): the Anthropic extra-usage warning fires at most once per
    /// session, no matter which call site reaches it first.
    anthropic_subscription_warning_shown: AtomicBool,
    /// `startupNoticesShown` (interactive-mode.ts:494 @ b4afdddf):
    /// `show_startup_notices_if_needed` renders the changelog block only
    /// once per mode instance.
    startup_notices_shown: AtomicBool,

    /// Saved escape handlers while compaction / retry install their own
    /// (interactive-mode.ts:395-398).
    auto_compaction_escape_handler: Mutex<Option<EscapeHandler>>,
    retry_escape_handler: Mutex<Option<EscapeHandler>>,

    /// Settings snapshot (read at init).
    show_terminal_progress: bool,
    /// `showImages` (interactive-mode.ts:373): the terminal image-surface
    /// toggle. Atomic because the `/settings` arm
    /// (`onShowImagesChange`) rewrites it through `&Arc<InteractiveUi>` and
    /// new tool components read it at construction.
    show_images: AtomicBool,
    /// `imageWidthCells` (interactive-mode.ts:374): the image render width.
    /// Atomic for the same reason.
    image_width_cells: AtomicUsize,
    double_escape_action: DoubleEscapeAction,
    cwd: String,
    /// `options.verbose` (interactive-mode.ts:1077-1079) — startup listing
    /// and section expansion state.
    verbose: bool,

    /// `shutdownRequested` (interactive-mode.ts:404) — set by extension
    /// shutdown requests; checked on `agent_settled`.
    shutdown_requested: AtomicBool,
    /// Signals the run loop to shut down (Ctrl+C double press, Ctrl+D,
    /// `/quit`, SIGTERM/SIGHUP, extension shutdown).
    pub(crate) shutdown_tx: watch::Sender<bool>,
    /// Incremented when a compaction ends and the queued messages should be
    /// flushed (run loop drains the compaction queue). The payload carries
    /// the event's `willRetry` flag (V17-11 FR-A).
    flush_tx: watch::Sender<FlushSignal>,
    /// Messages queued while compaction is running
    /// (interactive-mode.ts:401).
    compaction_queue: Mutex<Vec<CompactionQueuedMessage>>,
    /// Monotonic flush counter (bumped on `compaction_end`).
    flush_generation: AtomicU64,
    /// Editor submit channel (dispatch → run loop).
    input_tx: UnboundedSender<EditorInput>,

    /// `skillCommands` (interactive-mode.ts:374, 611-616): `skill:<name>` →
    /// skill file path, populated by `createBaseAutocompleteProvider` (the
    /// `modes/interactive/autocomplete` port) and read by the slash-command
    /// dispatch.
    pub(crate) skill_commands: Mutex<HashMap<String, String>>,

    /// `autocompleteProviderWrappers` (interactive-mode.ts:467): the
    /// extension-registered declarative autocomplete sources (V17-11 FR-B
    /// R4). Read by `createBaseAutocompleteProvider` on every rebuild;
    /// cleared by the reset path that mirrors upstream's `resetExtensionUI`
    /// (session replacement / reload).
    pub(crate) autocomplete_providers:
        Mutex<Vec<rpi_ext_host::types::AutocompleteProviderDescriptor>>,

    /// `mainScreenRenderState` (interactive-mode.ts:389 @ b103937d3):
    /// captured from the main-screen renderer before a switch, restored on
    /// the way back. Held on `InteractiveUi` so the settings callback (which
    /// runs on the driver thread with only `&Arc<InteractiveUi>`) can drive
    /// `switch_tui_mode`.
    pub(crate) main_screen_render_state: Mutex<Option<TuiMainScreenRenderState>>,
    /// `fullscreenLayoutRoot` (interactive-mode.ts:394, 884-887 @ 5446cd754):
    /// created once at init, held for the process lifetime, applied via
    /// `set_layout_root` whenever the fullscreen renderer is active.
    pub(crate) fullscreen_layout_root: Mutex<Option<SharedComponent>>,
    /// `transcriptScrollView` (interactive-mode.ts:869-873, 1895): the
    /// fullscreen transcript scroll view inside [`Self::fullscreen_layout_root`],
    /// created once at init. Retained so `applyFullscreenScrollbarSetting`
    /// (interactive-mode.ts:1894-1896) reaches it regardless of the active
    /// renderer (a setting change in regular mode must stick for the next
    /// fullscreen switch).
    pub(crate) fullscreen_transcript_scroll_view: Mutex<Option<SharedComponent>>,
    /// Agent directory (for renderer log directories), stored so
    /// `switch_tui_mode` on `InteractiveUi` can construct a new renderer.
    pub(crate) agent_dir: Mutex<PathBuf>,
    /// Shared theme handle for the fullscreen renderer closures — the
    /// scrollbar track/thumb styles (interactive-mode.ts:884-885 @ 9841914
    /// `scrollbarTrackStyle`/`scrollbarThumbStyle` over `theme.fg`) and,
    /// since V14-15, the transcript-search styles and jump-to-end indicator
    /// (tui-renderer.ts:21-40 @ 9841914). Updated in `apply_theme` so every
    /// closure follows theme changes without recreating the renderer.
    pub(crate) scrollbar_theme: Arc<Mutex<Arc<Theme>>>,
    /// Weak ref to the mounted settings selector, for the TuiMode rollback
    /// path (interactive-mode.ts:4561). Set when the selector mounts, cleared
    /// when it unmounts.
    pub(crate) settings_selector_weak: Mutex<Option<Weak<Mutex<SettingsSelectorComponent>>>>,
    /// Typed handle to a mounted session selector (the drain target for
    /// [`UiCommand::SessionListEvent`]; `SharedComponent` is type-erased so
    /// the drain cannot downcast). Cleared wherever the settings selector
    /// weak ref is cleared (any selector mount/unmount makes a stale entry
    /// unreachable).
    pub(crate) session_selector: Mutex<Option<Arc<Mutex<SessionSelectorComponent>>>>,
    /// Extension terminal input listeners registered via the UI bridge
    /// (interactive-mode.ts:2303-2312). Each entry is `(listener_id, handler)`.
    /// On `switch_tui_mode`, all handlers are re-registered on the new
    /// renderer (interactive-mode.ts:2314-2318).
    pub(crate) extension_input_listeners:
        Mutex<Vec<(u64, rpi_ext_host::api::TerminalInputHandler)>>,
}

/// Live-TUI mount surface for the interactive component registry
/// (ADR-0024 C1). Holds a weak UI reference so a mounted component's state
/// never keeps the UI (and its session) alive; every operation degrades to a
/// no-op when the UI is gone (process teardown).
pub(crate) struct UiMountPoint {
    ui: Weak<InteractiveUi>,
}

/// Live [`component_registry::OverlayControl`] over an rpi-tui overlay
/// handle. An overlay registered with a blocked status (V110-04 R110-TE56)
/// closes through the host's extension-overlay table so the OSC 7501 report
/// is cleared exactly once with the overlay.
struct TuiOverlayControl {
    handle: OverlayHandle,
    extension_overlay: Option<(Weak<InteractiveUi>, u64)>,
}

impl UiMountPoint {
    pub(crate) fn new(ui: &Arc<InteractiveUi>) -> Self {
        Self {
            ui: Arc::downgrade(ui),
        }
    }
}

impl component_registry::OverlayControl for TuiOverlayControl {
    fn set_hidden(&self, hidden: bool) {
        self.handle.set_hidden(hidden);
    }

    fn focus(&self) {
        self.handle.focus();
    }

    fn hide(&self) {
        if let Some((ui, id)) = &self.extension_overlay
            && let Some(ui) = ui.upgrade()
        {
            ui.close_extension_overlay(*id);
            return;
        }
        self.handle.hide();
    }
}

impl component_registry::ComponentMountPoint for UiMountPoint {
    fn mount_overlay(
        &self,
        entry: SharedComponent,
        options: rpi_tui::tui::OverlayOptions,
        blocked: Option<BlockedStatus>,
    ) -> Option<Arc<dyn component_registry::OverlayControl>> {
        self.ui.upgrade().map(|ui| {
            let handle = ui.ui.show_overlay(entry, Some(options));
            let extension_overlay = match blocked {
                Some(blocked) => {
                    let id = ui.register_extension_overlay(handle.clone(), Some(blocked));
                    Some((Arc::downgrade(&ui), id))
                }
                None => None,
            };
            Arc::new(TuiOverlayControl {
                handle,
                extension_overlay,
            }) as Arc<dyn component_registry::OverlayControl>
        })
    }

    fn show_editor_region(&self, entry: SharedComponent) {
        if let Some(ui) = self.ui.upgrade() {
            // ADR-0024 editor-region components are inline-only mounts: they
            // must not enter the dialog stack or count for `ui.hasOverlay`.
            ui.show_inline_selector(entry);
        }
    }

    fn set_inline_blocked(&self, mount_id: u64, blocked: Option<BlockedStatus>) {
        if let Some(ui) = self.ui.upgrade() {
            // R110-TE56: own source key per mount — a collapse (hidden) or a
            // covering host dialog leaves it untouched; unmount clears once.
            ui.set_program_status_blocked(&format!("extension-mount:{mount_id}"), blocked);
        }
    }

    fn hide_editor_region(&self, entry: &SharedComponent) {
        if let Some(ui) = self.ui.upgrade() {
            ui.hide_selector_if_current(entry);
        }
    }

    fn request_render(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.render_handle.request_render();
        }
    }

    fn add_input_listener(&self, listener: rpi_tui::tui::TuiInputListener) -> u64 {
        match self.ui.upgrade() {
            Some(ui) => ui.ui.add_input_listener(listener),
            None => 0,
        }
    }

    fn remove_input_listener(&self, id: u64) {
        if let Some(ui) = self.ui.upgrade() {
            ui.ui.remove_input_listener(id);
        }
    }

    fn terminal_size(&self) -> (usize, usize) {
        match self.ui.upgrade() {
            Some(ui) => ui
                .ui
                .with_terminal(|terminal| (terminal.columns() as usize, terminal.rows() as usize)),
            None => (0, 0),
        }
    }
}

/// The last `showStatus` text child (tracked for back-to-back coalescing).
#[derive(Clone)]
struct StatusTextTrack {
    /// Address of the `SharedChild` wrapper inside the chat container.
    entry_address: usize,
    handle: Arc<Mutex<crate::modes::interactive::components::ThemedText>>,
    /// Current status message; coalescing updates it and rebuilds `handle`.
    message: Arc<Mutex<String>>,
}

/// In-flight `/share` (gist) state — the loader's cancel flag and the temp
/// HTML file to clean up (interactive-mode.ts:5540-5560).
pub(crate) struct ShareState {
    /// Set by the loader's `on_abort`; the gist worker's runner polls it and
    /// kills `gh` (upstream `proc.kill()`, interactive-mode.ts:5551).
    pub(crate) cancelled: Arc<AtomicBool>,
    /// `{tmpdir}/rpi-share-{pid}-{nanos}/session.html` — basename kept from
    /// upstream `path.join(os.tmpdir(), "session.html")`
    /// (interactive-mode.ts:5526); the unique subdirectory avoids two
    /// concurrent instances clobbering each other's export. Removed via
    /// [`crate::core::share::cleanup_share_tmp_file`].
    pub(crate) tmp_file: std::path::PathBuf,
}

/// `ANTHROPIC_SUBSCRIPTION_AUTH_WARNING` (interactive-mode.ts:321-322 @
/// b4afdddf), verbatim.
const ANTHROPIC_SUBSCRIPTION_AUTH_WARNING: &str = "Anthropic subscription auth is active. Third-party harness usage draws from extra usage and is billed per token, not your Claude plan limits. Manage extra usage at https://claude.ai/settings/usage. Disable this warning in /settings.";

/// `isAnthropicSubscriptionAuthKey` (interactive-mode.ts:324-326): the key
/// itself is never logged — only the prefix is inspected.
fn is_anthropic_subscription_auth_key(api_key: Option<&str>) -> bool {
    api_key.is_some_and(|key| key.starts_with("sk-ant-oat"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtensionChangelogUpdate {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) markdown: String,
}

/// V19-09 (ADR-0050): the update notices of this start, already rendered
/// (the first-boot reminder, a rollback or a degradation, then at most one
/// warning). Windows only; elsewhere there are none.
fn update_startup_notice_lines() -> Vec<String> {
    #[cfg(windows)]
    {
        crate::core::windows_update::startup::interactive_notices()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

fn mark_update_notices_read() {
    #[cfg(windows)]
    {
        crate::core::windows_update::startup::mark_notices_read();
    }
}

/// The `showStartupNoticesIfNeeded` body (interactive-mode.ts:856-887 @
/// b4afdddf): host and extension changelogs in one bordered notice. The
/// update notices of a Windows start (V19-09, ADR-0050) open the box
/// ahead of What's New.
pub(crate) fn startup_notice_components(
    update_notice_lines: &[String],
    changelog_markdown: Option<&str>,
    extension_updates: &[ExtensionChangelogUpdate],
    collapse_changelog: bool,
    theme: &crate::modes::interactive::components::ThemeHandle,
    markdown_theme: &Mutex<Arc<MarkdownTheme>>,
    markdown_transformers: Vec<rpi_ext_host::types::MarkdownTransformerFn>,
) -> Vec<Box<dyn rpi_tui::tui::Component>> {
    let border_theme = Arc::clone(&lock(theme));
    let border = Box::new(move |text: &str| border_theme.fg("border", text));
    let mut components: Vec<Box<dyn rpi_tui::tui::Component>> = Vec::new();
    components.push(Box::new(DynamicBorder::new(border.clone())));
    if !update_notice_lines.is_empty() {
        let whats_new_follows = changelog_markdown.is_some() || !extension_updates.is_empty();
        components.push(Box::new(Spacer::new(1)));
        for line in update_notice_lines {
            components.push(Box::new(Text::new(line.clone(), 1, 0, None)));
        }
        components.push(Box::new(Spacer::new(1)));
        if !whats_new_follows {
            components.pop();
        }
    }
    if let Some(changelog_markdown) = changelog_markdown {
        if collapse_changelog {
            let version = crate::core::changelog::parse_changelog(changelog_markdown)
                .first()
                .map(|entry| format!("{}.{}.{}", entry.major, entry.minor, entry.patch))
                .unwrap_or_else(|| VERSION.to_owned());
            components.push(Box::new(Text::new(
                format!(
                    "Updated to v{version}. Use {} to view full changelog.",
                    Theme::bold("/changelog")
                ),
                1,
                0,
                None,
            )));
        } else {
            components.push(Box::new(
                crate::modes::interactive::components::ThemedText::new(
                    Arc::clone(theme),
                    |theme| Theme::bold(&theme.fg("accent", "What's New")),
                    1,
                    0,
                ),
            ));
            components.push(Box::new(Spacer::new(1)));
            components.push(Box::new(Markdown::new(
                changelog_markdown.trim().to_owned(),
                1,
                0,
                Arc::clone(&lock(markdown_theme)),
                None,
                Some(rpi_tui::components::markdown::MarkdownOptions {
                    transform: crate::modes::interactive::components::markdown_transform::create_markdown_transform(
                        "changelog",
                        || false,
                        markdown_transformers.clone(),
                    ),
                    ..Default::default()
                }),
            )));
            components.push(Box::new(Spacer::new(1)));
        }
    }
    if !extension_updates.is_empty() {
        if changelog_markdown.is_some() {
            components.push(Box::new(Spacer::new(1)));
        }
        if collapse_changelog {
            let text = extension_updates
                .iter()
                .map(|update| format!("Updated {} to v{}.", update.name, update.version))
                .collect::<Vec<_>>()
                .join("\n");
            components.push(Box::new(Text::new(text, 1, 0, None)));
        } else {
            components.push(Box::new(
                crate::modes::interactive::components::ThemedText::new(
                    Arc::clone(theme),
                    |theme| Theme::bold(&theme.fg("accent", "Extension Updates")),
                    1,
                    0,
                ),
            ));
            components.push(Box::new(Spacer::new(1)));
            let markdown = extension_updates
                .iter()
                .map(|update| update.markdown.clone())
                .collect::<Vec<_>>()
                .join("\n\n");
            components.push(Box::new(Markdown::new(
                markdown,
                1,
                0,
                Arc::clone(&lock(markdown_theme)),
                None,
                Some(rpi_tui::components::markdown::MarkdownOptions {
                    transform: crate::modes::interactive::components::markdown_transform::create_markdown_transform(
                        "changelog",
                        || false,
                        markdown_transformers,
                    ),
                    ..Default::default()
                }),
            )));
            components.push(Box::new(Spacer::new(1)));
        }
    }
    components.push(Box::new(DynamicBorder::new(border)));
    components
}

impl InteractiveUi {
    pub(crate) fn push(&self, command: UiCommand) {
        lock(&self.event_queue).push_back(command);
    }

    /// `maybeWarnAboutAnthropicSubscriptionAuth` (interactive-mode.ts:
    /// 5261-5289 @ b4afdddf): warn once per session when the selected
    /// anthropic model authenticates through a Claude subscription (OAuth or
    /// an `sk-ant-oat…` key). Auth lookup failures are swallowed
    /// (warning-only); `warnings.anthropicExtraUsage === false` disables it.
    pub(crate) async fn maybe_warn_about_anthropic_subscription_auth(
        &self,
        model: Option<rpi_ai::types::Model>,
    ) {
        if self.session().settings_manager(|settings| {
            settings.get_warnings().anthropic_extra_usage == Some(false)
        }) {
            return;
        }
        if self
            .anthropic_subscription_warning_shown
            .load(Ordering::SeqCst)
        {
            return;
        }
        let model = match model.or_else(|| self.session().model()) {
            Some(model) => model,
            None => return,
        };
        if model.provider != "anthropic" {
            return;
        }

        let runtime = Arc::clone(self.session().model_runtime());
        let check = match runtime.check_auth("anthropic").await {
            Ok(check) => check,
            // Ignore auth lookup failures for warning-only checks.
            Err(_) => return,
        };
        if check.is_some_and(|check| check.kind == rpi_ai::auth::types::AuthType::Oauth) {
            self.anthropic_subscription_warning_shown
                .store(true, Ordering::SeqCst);
            self.show_warning(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING);
            return;
        }
        let api_key = match runtime.get_auth(&model, None).await {
            Ok(Some(auth)) => auth.auth.api_key,
            _ => return,
        };
        if !is_anthropic_subscription_auth_key(api_key.as_deref()) {
            return;
        }
        self.anthropic_subscription_warning_shown
            .store(true, Ordering::SeqCst);
        self.show_warning(ANTHROPIC_SUBSCRIPTION_AUTH_WARNING);
    }

    /// `switchTuiMode` (interactive-mode.ts:788-837 @ b103937d3) —
    /// `InteractiveUi`-level entry point for the settings callback (which
    /// runs on the driver thread with `&Arc<InteractiveUi>`). Returns
    /// `false` when an overlay is open; otherwise swaps the renderer.
    ///
    /// `restore_progress`: restore the terminal progress indicator if the
    /// session is streaming/compacting. `start_renderer`: start the new
    /// renderer + restore progress (false = used by exit path).
    pub(crate) fn switch_tui_mode(
        &self,
        mode: TuiMode,
        restore_progress: bool,
        start_renderer: bool,
    ) -> bool {
        // 1. Same mode → no-op (interactive-mode.ts:790).
        if self.ui.mode() == mode {
            return true;
        }
        // 2. Overlay rejection (interactive-mode.ts:791).
        if self.ui.has_overlay_entries() {
            return false;
        }
        // 3. Save component tree + renderer-carried state
        //    (interactive-mode.ts:793-798).
        let components = self.ui.children();
        let focus = self.ui.get_focused_component();
        let terminal = self.ui.terminal();
        let show_hardware_cursor = self.ui.get_show_hardware_cursor();
        let clear_on_shrink = self.ui.get_clear_on_shrink();
        let on_debug = self.ui.take_on_debug();

        // 4. Capture main-screen render state (interactive-mode.ts:799-801).
        if self.ui.mode() == TuiMode::Regular {
            *lock(&self.main_screen_render_state) = self.ui.capture_render_state();
        }

        // 5. Stop old renderer, clear focus + children
        //    (interactive-mode.ts:803-806).
        self.ui.stop(TuiStopOptions {
            preserve_screen: true,
        });
        self.ui.set_focus(None);
        self.ui.clear();
        if self.ui.mode() == TuiMode::Fullscreen {
            self.ui.set_layout_root(None);
        }

        // 6. Build the new renderer reusing the same terminal
        //    (interactive-mode.ts:808-814). The fresh renderer reads the
        //    current `fullscreenCopyOnSelect` (interactive-mode.ts:825).
        let agent_dir = lock(&self.agent_dir).clone();
        let copy_on_select = self
            .session()
            .settings_manager(|s| s.get_fullscreen_copy_on_select());
        let wheel_scroll_lines = self
            .session()
            .settings_manager(|s| s.get_fullscreen_wheel_scroll_lines());
        let new_renderer: Renderer = match mode {
            TuiMode::Fullscreen => {
                Renderer::Alt(rpi_tui::tui_alt_screen::TuiAltScreen::with_shared_terminal(
                    Arc::clone(&terminal),
                    Some(show_hardware_cursor),
                    Some(agent_dir),
                    fullscreen_alt_screen_options(
                        &self.scrollbar_theme,
                        copy_on_select,
                        wheel_scroll_lines,
                        &terminal,
                        &self.clipboard_env_override,
                    ),
                ))
            }
            TuiMode::Regular => Renderer::Main(TuiMainScreen::with_shared_terminal(
                terminal,
                Some(show_hardware_cursor),
                Some(agent_dir),
            )),
        };
        self.ui.swap_renderer(new_renderer);

        // 7. Restore clear_on_shrink (interactive-mode.ts:815).
        self.ui.set_clear_on_shrink(clear_on_shrink);
        // Restore the debug callback (interactive-mode.ts:816
        // `nextUi.onDebug = onDebug`).
        self.ui.set_on_debug(on_debug);
        // Upstream also records `this.options.tuiMode = mode`
        // (interactive-mode.ts:821); locally the options struct's `tui_mode`
        // is only read at construction — afterwards the TuiHandle's mode is
        // the single source of truth — so there is nothing to update.

        // 8. Restore main-screen render state (interactive-mode.ts:817-819).
        if mode == TuiMode::Regular {
            let state = lock(&self.main_screen_render_state).take();
            if let Some(state) = state {
                self.ui.restore_render_state(state);
            }
        }

        // 9. Re-mount children + layout root (interactive-mode.ts:822).
        for component in &components {
            self.ui.add_child(component.clone());
        }
        if mode == TuiMode::Fullscreen {
            let layout_root = lock(&self.fullscreen_layout_root).clone();
            if let Some(layout_root) = layout_root {
                self.ui.set_layout_root(Some(layout_root));
            }
            // Divergence: upstream throws when the layout root is missing
            // (interactive-mode.ts:774 "Fullscreen layout is not
            // initialized"); locally the root is created at init and lives
            // for the process lifetime, so the `None` case is unreachable
            // in practice and silently skipped instead of crashing the
            // switch.
        }

        // 10. Invalidate + restore focus (interactive-mode.ts:823-824).
        self.ui.invalidate();
        self.ui.set_focus(focus);

        if !start_renderer {
            return true;
        }

        // 11. Start (interactive-mode.ts:826).
        self.ui.start();

        // themeController.rebindTui() (interactive-mode.ts:827): the
        // color-scheme listener lived on the swapped-out renderer; rebind it
        // on the new one and restore the notification flag (upstream tracks
        // `autoSyncEnabled`, theme-controller.ts:38-42; here the flag is
        // derived from the theme setting — it is enabled exactly when the
        // setting is an automatic pair, matching `init_auto_theme` and the
        // `/settings` theme-change path).
        self.bind_terminal_color_scheme_listener();
        let auto_sync_enabled = crate::modes::interactive::theme_watcher::auto_theme_pair(
            self.theme_setting().as_deref(),
        )
        .is_some()
            || self.resolved_theme_name() == crate::core::themes::SYSTEM_THEME_NAME;
        self.ui
            .set_terminal_color_scheme_notifications(auto_sync_enabled);

        // Rebind extension terminal input listeners on the new renderer
        // (interactive-mode.ts:827-828, 2314-2318). The old listener IDs
        // were on the previous (now-swapped) renderer; re-register each
        // handler and update the tracked IDs.
        {
            let mut listeners = lock(&self.extension_input_listeners);
            for (id, handler) in listeners.iter_mut() {
                let handler = Arc::clone(handler);
                let new_id = self.ui.add_input_listener(Box::new(move |data: &str| {
                    handler(data.to_owned()).map(|result| rpi_tui::tui::TuiInputListenerResult {
                        consume: result.consume.unwrap_or(false),
                        data: result.data,
                    })
                }));
                *id = new_id;
            }
        }

        // Restore progress indicator if streaming/compacting
        // (interactive-mode.ts:829-835).
        if restore_progress {
            let session = self.session();
            let show_progress =
                session.settings_manager(|settings| settings.get_show_terminal_progress());
            if show_progress && (session.is_streaming() || session.is_compacting()) {
                self.ui.with_terminal(|t| t.set_progress(true));
            }
        }
        true
    }

    /// `applyFullscreenScrollbarSetting` (interactive-mode.ts:1894-1896 @
    /// 6129a353b): apply the scrollbar mode directly to the transcript
    /// scroll view. Upstream applies unconditionally — the scroll view is
    /// created at init and lives in `fullscreen_layout_root` for the
    /// process lifetime, so a change made in regular mode sticks for the
    /// next fullscreen switch (the `TuiHandle::set_fullscreen_scrollbar`
    /// dispatch alone no-ops while the main-screen renderer is active).
    pub(crate) fn apply_fullscreen_scrollbar(
        &self,
        mode: rpi_tui::components::scroll_view::ScrollbarMode,
    ) {
        let scroll_view = lock(&self.fullscreen_transcript_scroll_view).clone();
        if let Some(scroll_view) = scroll_view {
            let guard = lock(&scroll_view);
            if let Some(view) = guard.as_scroll_view() {
                view.set_scrollbar(mode);
            }
        }
    }

    /// Swap the `/share` gh runner (tests inject a mock; production keeps
    /// the `SystemShareRunner` installed at init).
    #[allow(dead_code)] // test hook (lib builds never swap the runner)
    pub(crate) fn set_share_runner(&self, runner: Arc<dyn crate::core::share::ShareRunner>) {
        *lock(&self.share_runner) = runner;
    }

    /// Swap the version-check transport (tests inject a no-op; T14 review
    /// M1).
    #[allow(dead_code)] // test hook (lib builds never swap the transport)
    pub(crate) fn set_latest_version_transport(
        &self,
        transport: Arc<dyn crate::core::version_check::LatestVersionTransport>,
    ) {
        *lock(&self.latest_version_transport) = transport;
    }

    #[allow(dead_code)] // test hook (lib builds never swap the checker)
    pub(crate) fn set_package_update_checker(&self, checker: Arc<PackageUpdateChecker>) {
        *lock(&self.package_update_checker) = checker;
    }

    /// The live `Arc<InteractiveUi>` for callbacks that need one; `None`
    /// once the mode is dropped.
    pub(crate) fn upgrade_self(&self) -> Option<Arc<Self>> {
        lock(&self.self_arc)
            .as_ref()
            .and_then(|weak| weak.upgrade())
    }

    /// `bindTerminalColorSchemeListener` (theme-controller.ts:35, 120-124):
    /// register the listener that re-resolves the theme when the terminal
    /// reports a color-scheme change (`applyTerminalColorSchemeChange`,
    /// theme-controller.ts:126-135), then queries the terminal colors again
    /// (they decide the appearance). Shared by `init_auto_theme` (initial
    /// bind) and `switch_tui_mode` (`themeController.rebindTui()`,
    /// interactive-mode.ts:827) so the two bind sites cannot drift. The
    /// listener runs on the driver thread (the TUI's tick) — the same thread
    /// as the drain, so the theme field lock never contends. Registrations
    /// live on the renderer; the swapped-out renderer is dropped on a mode
    /// switch, so no explicit unsubscribe is needed (upstream keeps one TUI
    /// instance and unsubscribes explicitly).
    pub(crate) fn bind_terminal_color_scheme_listener(&self) {
        let Some(listener_ui) = self.upgrade_self() else {
            return;
        };
        self.ui
            .on_terminal_color_scheme_change(Box::new(move |scheme| {
                // `if (!this.autoSyncEnabled) return;` (theme-controller.ts:127).
                let setting = listener_ui.theme_setting();
                let auto_sync =
                    crate::modes::interactive::theme_watcher::auto_theme_pair(setting.as_deref())
                        .is_some()
                        || listener_ui.resolved_theme_name()
                            == crate::core::themes::SYSTEM_THEME_NAME;
                if !auto_sync {
                    return;
                }
                let previous = crate::core::themes::get_terminal_theme();
                let scheme = match scheme {
                    rpi_tui::terminal_colors::TerminalColorScheme::Light => {
                        crate::core::themes::TerminalTheme::Light
                    }
                    rpi_tui::terminal_colors::TerminalColorScheme::Dark => {
                        crate::core::themes::TerminalTheme::Dark
                    }
                };
                crate::core::themes::set_terminal_color_scheme(Some(scheme));
                if crate::core::themes::get_terminal_theme() != previous {
                    listener_ui.reapply_for_terminal();
                }
                // `this.queryTerminalColors()` (theme-controller.ts:135): the
                // terminal's colors changed too, so query them again.
                listener_ui.query_terminal_colors_async();
            }));
    }

    /// The bound session (cheap Arc-shared clone). The read guard is
    /// dropped before the clone is returned, so callers never hold the lock
    /// across session calls.
    pub(crate) fn session(&self) -> AgentSession {
        self.session
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `currentThemeSetting ?? settingsManager.getThemeSetting()`
    /// (theme-controller.ts:59, :84): the session-local override (from
    /// `--use-theme` or an explicit in-run selection) wins over the
    /// persisted setting.
    pub(crate) fn theme_setting(&self) -> Option<String> {
        lock(&self.theme_setting_override)
            .clone()
            .or_else(|| self.session().settings_manager(|s| s.get_theme_setting()))
    }

    /// Swap the bound session (session switching; upstream
    /// `rebindCurrentSession`, interactive-mode.ts:1732-1758). Callers must
    /// re-subscribe via [`InteractiveUi::subscribe_to_agent`] afterwards.
    pub(crate) fn set_session(&self, session: AgentSession) {
        // ADR-0024 C1 (R-U1.5): a mounted interactive component belongs to
        // the session that mounted it; a rebind (session switch/reload)
        // delivers `dispose{sessionReload}` and force-unmounts after the
        // grace. The rest of the host-forced matrix — tool abort
        // (`PendingToolAborts` watcher), session shutdown (`shutdown`),
        // extension unload (`clear_ui`/`reload`) — landed with C3 (V14-23).
        // Host dialogs belong to the outgoing session too; close the whole
        // selector stack before swapping it (upstream `resetExtensionUI`).
        self.reset_selectors();
        self.reset_extension_overlays();
        self.component_registry
            .dispose_active(rpi_ext_host::interactive_ui::DisposeReason::SessionReload);
        *self
            .session
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = session;
    }

    /// `subscribeToAgent` (interactive-mode.ts:2843-2847): the callback only
    /// converts and queues — no component locking inside the callback (lock
    /// contract, tui.rs header note).
    pub(crate) fn subscribe_to_agent(&self) -> Box<dyn FnOnce() + Send> {
        let queue = Arc::clone(&self.event_queue);
        let render_handle = self.render_handle.clone();
        self.session()
            .subscribe(Arc::new(move |event: AgentSessionEvent| {
                lock(&queue).push_back(UiCommand::from(event));
                render_handle.request_render();
            }))
    }

    /// Apply all queued commands. Runs on the driver thread between `pump`
    /// calls (or directly in tests); never from inside a component callback.
    ///
    /// V13-06 FR-A: consecutive `MessageUpdate` commands are folded — only
    /// the LAST of a same-kind run survives (the final message in a drain is
    /// the latest accumulated state; rendering the intermediates is wasted
    /// work since only the last rebuild is ever drawn at the 16ms frame
    /// tick). Any other command kind breaks the run (segmented folding —
    /// event ordering is untouched), and `MessageStart`/`MessageEnd`/
    /// `AgentEnd` are never swallowed: the update immediately before
    /// `MessageEnd` is still processed first (ordering preserved).
    pub(crate) fn drain_events(&self) {
        self.drain_events_with_budget(DRAIN_SLICE_BUDGET);
    }

    /// [`Self::drain_events`] with an explicit slice budget — the seam the
    /// budget tests drive (a wall-clock assertion would be flaky in CI).
    pub(crate) fn drain_events_with_budget(&self, budget: Duration) {
        let commands: Vec<UiCommand> = lock(&self.event_queue).drain(..).collect();
        let mut folded: Vec<UiCommand> = Vec::with_capacity(commands.len());
        for command in commands {
            if matches!(command, UiCommand::MessageUpdate(_))
                && matches!(folded.last(), Some(UiCommand::MessageUpdate(_)))
            {
                folded.pop();
            }
            folded.push(command);
        }
        // V13-06 FR-B (rpi#78 A4/0.5): bound the driver-thread slice. After
        // folding, the remaining commands are still one-per-boundary; a single
        // expensive one (or a burst of partial tool updates) must not own the
        // frame. `MessageUpdate`/`ToolExecutionUpdate` are idempotent — a later
        // command of the same kind supersedes them — so processing may STOP at
        // one of them and re-queue the tail in order. Structural commands are
        // never dropped or reordered: the tail (including them) goes back to
        // the FRONT of the queue, so the next drain sees the original order.
        let started = Instant::now();
        let mut deferred: Vec<UiCommand> = Vec::new();
        let mut iter = folded.into_iter();
        while let Some(command) = iter.next() {
            if started.elapsed() >= budget && is_deferrable(&command) {
                deferred.push(command);
                deferred.extend(iter);
                break;
            }
            self.handle_command(command);
        }
        if !deferred.is_empty() {
            {
                let mut queue = lock(&self.event_queue);
                for command in deferred.into_iter().rev() {
                    queue.push_front(command);
                }
            }
            // Make sure the driver loop comes back for the tail instead of
            // sleeping until the next producer-driven render.
            self.render_handle.request_render();
        }
    }

    /// `handleEvent` (interactive-mode.ts:2849-3176) — all 24 branches.
    fn handle_command(&self, command: UiCommand) {
        match command {
            UiCommand::AgentStart => {
                // agent_start (interactive-mode.ts:2857-2880).
                lock(&self.pending_tools).clear();
                if self.show_terminal_progress {
                    self.ui
                        .with_terminal(|terminal| terminal.set_progress(true));
                }
                // `programStatus.handleEvent` (program-status-reporter.ts:
                // 36-39): run result defaults to done.
                lock(&self.program_status).handle_agent_start();
                self.report_program_status();
                // Restore the main escape handler if the retry handler is
                // still active (the retry success event fires later, but the
                // main handler is needed now).
                if let Some(handler) = lock(&self.retry_escape_handler).take() {
                    lock(&self.editor).on_escape = Some(handler);
                }
                if self.working_visible.load(Ordering::Relaxed) {
                    self.show_working_status_indicator(None);
                } else {
                    self.clear_status_indicator(Some(StatusIndicatorKind::Working));
                }
                self.render_handle.request_render();
            }
            UiCommand::TurnStart | UiCommand::TurnEnd => {
                // Upstream `handleEvent` has no turn_start/turn_end cases —
                // no-op (interactive-mode.ts:2856-3175).
            }
            UiCommand::QueueUpdate {
                steering,
                follow_up,
            } => {
                // queue_update (interactive-mode.ts:2882-2885). The display
                // re-reads the queues (`update_pending_messages_display`
                // renders the Steering:/Follow-up: rows); the event fields
                // are carried for interface parity.
                let _ = (steering, follow_up);
                self.update_pending_messages_display();
                self.render_handle.request_render();
            }
            UiCommand::EntryAppended(entry) => {
                // entry_appended (interactive-mode.ts:3288-3292; usage arm
                // at :3290-3291, #9668).
                match entry {
                    SessionEntry::Custom(_) => {
                        self.add_custom_entry_to_chat(&entry);
                        self.render_handle.request_render();
                    }
                    SessionEntry::Usage(usage_entry) if usage_entry.kind == "cache_warm" => {
                        self.add_cache_warming_usage(&usage_entry);
                        self.render_handle.request_render();
                    }
                    _ => {}
                }
            }
            UiCommand::SessionInfoChanged { name } => {
                // session_info_changed (interactive-mode.ts:2894-2898).
                let _ = name;
                self.update_terminal_title();
                Component::invalidate(&mut *lock(&self.footer));
                // The session name is part of working/done reports
                // (program-status-reporter.ts:70-72).
                self.report_program_status();
                self.render_handle.request_render();
            }
            UiCommand::ThinkingLevelChanged(level) => {
                // thinking_level_changed (interactive-mode.ts:2900-2903 @
                // 9841914, 1d9787c11; c1d4c8011 widened the invalidation to
                // every active indicator): refresh the footer, re-tint the
                // editor border and invalidate the active spinner so it
                // re-renders in the new border color.
                let _ = level;
                Component::invalidate(&mut *lock(&self.footer));
                self.update_editor_border_color();
                lock(&self.status).invalidate();
            }
            UiCommand::MessageStart(message) => {
                // Report the resume command once the session gets a file to
                // resume (interactive-mode.ts:3630 @ fb0fe823).
                self.report_program_resume(ProgramResumeReport::IfNone);
                // message_start (interactive-mode.ts:2905-2926).
                match &message {
                    AgentMessage::Custom(_) => {
                        self.add_message_to_chat(message, false);
                        self.render_handle.request_render();
                    }
                    AgentMessage::User(_) => {
                        self.add_message_to_chat(message, false);
                        self.update_pending_messages_display();
                        self.render_handle.request_render();
                    }
                    AgentMessage::Assistant(assistant) => {
                        // Compute transformers first: `markdown_transformers`
                        // takes the theme lock, and the `lock(&self.theme)`
                        // guard in the argument list below would still be
                        // held while arguments evaluate (Rust temporaries
                        // live to the end of the statement).
                        let markdown_transformers = self.markdown_transformers();
                        let mut component =
                            crate::modes::interactive::components::AssistantMessageComponent::new(
                                None,
                                *lock(&self.hide_thinking_block),
                                Arc::clone(&lock(&self.theme)),
                                Arc::clone(&lock(&self.markdown_theme)),
                                lock(&self.hidden_thinking_label).clone(),
                                self.output_pad.load(Ordering::Relaxed),
                                markdown_transformers,
                            );
                        component.set_transform_revision_trusted(true);
                        // streaming component: `updateContent(message, true)`
                        // (interactive-mode.ts:3140). MessageStart fires once
                        // per turn — the Arc wrap is a single move.
                        component.update_content(
                            &rpi_ai::types::SharedAssistantMessage::new(assistant.clone()),
                            true,
                        );
                        let handle = Arc::new(Mutex::new(component));
                        let entry_address =
                            self.add_chat_child(Box::new(SharedChild(handle.clone())));
                        *lock(&self.streaming) = Some(StreamingTrack {
                            handle,
                            entry_address,
                        });
                        self.render_handle.request_render();
                    }
                    _ => {}
                }
            }
            UiCommand::RefreshTool(component) => {
                if let Some(component) = component.upgrade() {
                    lock(&component).rebuild_display();
                }
            }
            UiCommand::MessageUpdate(message) => {
                // message_update (interactive-mode.ts:2928-2961). The payload
                // is the shared live streaming partial; the queue push is a
                // refcount bump, never a deep copy.
                {
                    // interactive-mode.ts:3148: streaming updates pass
                    // isStreaming = true. The live handle flows into the component.
                    if let Some(track) = lock(&self.streaming).as_ref() {
                        lock(&track.handle).update_content(&message, true);
                        // rpi#78 A4: update known tool calls in place while the
                        // live message is borrowed, so a text/thinking delta
                        // neither clones a growing `write`/`edit` argument map
                        // nor rebuilds the component tree. New calls are
                        // collected (they need the one initial args clone) and
                        // mounted after the message lock is released.
                        let mut new_tools = Vec::new();
                        message.with(|message| {
                            for content in &message.content {
                                let AssistantContent::ToolCall(tool_call) = content else {
                                    continue;
                                };
                                let pending_tools = lock(&self.pending_tools);
                                match pending_tools.get(&tool_call.id) {
                                    Some(component) => {
                                        // Lock order: live message -> tool
                                        // component. No host API reads the live
                                        // partial from inside a renderer, so the
                                        // order cannot cycle.
                                        lock(component)
                                            .update_args_if_changed(&tool_call.arguments);
                                    }
                                    None => new_tools.push((
                                        tool_call.name.clone(),
                                        tool_call.id.clone(),
                                        tool_call.arguments.clone(),
                                    )),
                                }
                            }
                        });
                        for (name, id, args) in new_tools {
                            let mut pending_tools = lock(&self.pending_tools);
                            if pending_tools.contains_key(&id) {
                                continue;
                            }
                            let handle = self.new_shared_tool_execution_component(
                                &name,
                                &id,
                                &serde_json::Value::Object(args),
                            );
                            self.add_chat_child(Box::new(SharedChild(handle.clone())));
                            pending_tools.insert(id, handle);
                        }
                    }
                }
                self.render_handle.request_render();
            }
            UiCommand::MessageEnd(message) => {
                // message_end (interactive-mode.ts:2963-3001).
                if matches!(message, AgentMessage::User(_)) {
                    return;
                }
                // Take ownership: the message is stored by the streaming
                // component as-is, so the end of a turn no longer deep-clones
                // the whole assistant message (rpi#78 A4: two clones used to
                // run on the driver thread here).
                if let AgentMessage::Assistant(mut assistant) = message {
                    // `programStatus.handleEvent` (program-status-reporter.ts:
                    // 40-46): the latest response decides the outcome.
                    lock(&self.program_status).handle_message_end(&assistant);
                    self.report_program_status();
                    let streamed = lock(&self.streaming).take();
                    if let Some(track) = streamed {
                        let mut component = lock(&track.handle);
                        let mut error_message: Option<String> = None;
                        if assistant.stop_reason == StopReason::Aborted {
                            let retry_attempt = self.session().retry_attempt();
                            error_message = Some(if retry_attempt > 0 {
                                format!(
                                    "Aborted after {retry_attempt} retry attempt{}",
                                    if retry_attempt > 1 { "s" } else { "" }
                                )
                            } else {
                                "Operation aborted".to_string()
                            });
                        }
                        if let Some(message) = &error_message {
                            assistant.error_message = Some(message.clone());
                        }
                        let fallback_error_message = assistant.error_message.clone();
                        let stop_is_error = self.streaming_stop_reason_is_error(&assistant);
                        // `maybeShowThinkingDropNotice` and
                        // `maybeShowCacheMissNotice` (interactive-mode.ts
                        // @ fb0fe823) run in the non-error branch; they only
                        // borrow the message, so it can be moved into the
                        // component below.
                        if !stop_is_error {
                            self.maybe_show_thinking_drop_notice(&assistant);
                            self.maybe_show_cache_miss_notice(&assistant);
                        }
                        // interactive-mode.ts:3193: message_end updates with
                        // isStreaming = false. The Arc wrap is a move.
                        component.update_content(
                            &rpi_ai::types::SharedAssistantMessage::new(assistant),
                            false,
                        );
                        drop(component);

                        if stop_is_error {
                            let error_message = error_message
                                .or(fallback_error_message)
                                .unwrap_or_else(|| "Error".to_string());
                            let mut pending_tools = lock(&self.pending_tools);
                            for tool in pending_tools.values() {
                                lock(tool).update_result(
                                    ToolResultState {
                                        content: vec![ToolResultContentLoose::text(
                                            error_message.clone(),
                                        )],
                                        is_error: true,
                                        details: None,
                                        duration_ms: None,
                                    },
                                    false,
                                );
                            }
                            pending_tools.clear();
                        } else {
                            // Args are now complete — trigger diff computation
                            // for edit tools.
                            let pending_tools = lock(&self.pending_tools);
                            for tool in pending_tools.values() {
                                lock(tool).set_args_complete();
                            }
                        }
                        Component::invalidate(&mut *lock(&self.footer));
                    }
                }
                self.render_handle.request_render();
            }
            UiCommand::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                // tool_execution_start (interactive-mode.ts:3007-3029).
                let mut pending_tools = lock(&self.pending_tools);
                let component = match pending_tools.get(&tool_call_id) {
                    Some(component) => Arc::clone(component),
                    None => {
                        let handle = self.new_shared_tool_execution_component(
                            &tool_name,
                            &tool_call_id,
                            &args,
                        );
                        self.add_chat_child(Box::new(SharedChild(handle.clone())));
                        pending_tools.insert(tool_call_id.clone(), handle.clone());
                        handle
                    }
                };
                lock(&component).mark_execution_started();
                self.render_handle.request_render();
            }
            UiCommand::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
            } => {
                // tool_execution_update (interactive-mode.ts:3031-3038).
                let pending_tools = lock(&self.pending_tools);
                if let Some(component) = pending_tools.get(&tool_call_id) {
                    lock(component)
                        .update_result(tool_result_state_from_value(&partial_result, false), true);
                    self.render_handle.request_render();
                }
            }
            UiCommand::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                duration_ms,
            } => {
                // tool_execution_end (interactive-mode.ts:3040-3048).
                let mut pending_tools = lock(&self.pending_tools);
                if let Some(component) = pending_tools.remove(&tool_call_id) {
                    // `component.updateResult({ ...event.result, isError:
                    // event.isError, durationMs: event.durationMs })`
                    // (interactive-mode.ts:3646 @ b4afdddf): `durationMs`
                    // is a sibling of the tool result on the event.
                    let mut result = result;
                    if let Some(duration_ms) = duration_ms
                        && let Some(object) = result.as_object_mut()
                    {
                        object.insert("durationMs".to_owned(), serde_json::json!(duration_ms));
                    }
                    lock(&component)
                        .update_result(tool_result_state_from_value(&result, is_error), false);
                    self.render_handle.request_render();
                }
            }
            UiCommand::AgentEnd => {
                // agent_end (interactive-mode.ts:3050-3063).
                if self.show_terminal_progress {
                    self.ui
                        .with_terminal(|terminal| terminal.set_progress(false));
                }
                self.clear_status_indicator(Some(StatusIndicatorKind::Working));
                if let Some(track) = lock(&self.streaming).take() {
                    remove_child_by_address(&mut lock(&self.chat_container), track.entry_address);
                }
                lock(&self.pending_tools).clear();
                self.render_handle.request_render();
            }
            UiCommand::AgentSettled { aborted } => {
                // agent_settled (interactive-mode.ts:3065-3067): extension
                // shutdown requests complete here; the program status reports
                // idle for aborted runs (program-status-reporter.ts:66-69).
                lock(&self.program_status).handle_agent_settled(aborted);
                self.report_program_status();
                self.report_program_resume(ProgramResumeReport::IfNone);
                if self.shutdown_requested.load(Ordering::Relaxed) {
                    let _ = self.shutdown_tx.send(true);
                }
            }
            UiCommand::CompactionStart(reason) => {
                // compaction_start (interactive-mode.ts:3069-3081).
                if self.show_terminal_progress {
                    self.ui
                        .with_terminal(|terminal| terminal.set_progress(true));
                }
                // `programStatus.handleEvent` (program-status-reporter.ts:
                // 47-49): compaction reports working.
                lock(&self.program_status).handle_compaction_start();
                self.report_program_status();
                // Keep the editor active; submissions are queued during
                // compaction.
                let mut editor = lock(&self.editor);
                *lock(&self.auto_compaction_escape_handler) = editor.on_escape.take();
                let session = self.session();
                editor.on_escape = Some(Box::new(move || {
                    session.abort_compaction();
                }));
                drop(editor);
                self.show_status_indicator(ActiveStatus::Compaction {
                    indicator: Arc::new(Mutex::new(CompactionStatusIndicator::new(
                        self.render_handle.clone(),
                        compaction_status_reason(reason),
                        Arc::clone(&lock(&self.theme)),
                    ))),
                    // `showStatusIndicator` decides the final embed state.
                    embedded: false,
                });
                self.render_handle.request_render();
            }
            UiCommand::CompactionEnd {
                reason,
                result,
                aborted,
                will_retry,
                error_message,
            } => {
                // `willRetry` drives the flush semantics
                // (interactive-mode.ts:3733): when a retry is pending the
                // queued messages are re-queued into the retry turn instead
                // of being flushed into the aborted run.
                // `programStatus.handleEvent` (program-status-reporter.ts:
                // 50-65): a failed recovery compaction ends the run unless a
                // later response succeeds; a manual compaction reports its
                // own result.
                lock(&self.program_status).handle_compaction_end(
                    reason,
                    aborted,
                    error_message.as_deref(),
                );
                self.report_program_status();
                // compaction_end (interactive-mode.ts:3083-3120).
                if self.show_terminal_progress {
                    self.ui
                        .with_terminal(|terminal| terminal.set_progress(false));
                }
                if let Some(handler) = lock(&self.auto_compaction_escape_handler).take() {
                    lock(&self.editor).on_escape = Some(handler);
                }
                self.clear_status_indicator(Some(StatusIndicatorKind::Compaction));
                if aborted {
                    if reason == CompactionReason::Manual {
                        self.show_error("Compaction cancelled");
                    } else {
                        self.show_status("Auto-compaction cancelled");
                    }
                } else if let Some(result) = result {
                    // The completed compaction is prepended to the model
                    // context; render the remaining entries and append the
                    // synthetic summary below at its chronological position
                    // (836aee6d3, interactive-mode.ts:3362-3377).
                    let entries = lock(&self.session().session_manager()).build_context_entries();
                    let rest = match entries.first().and_then(|e| e.known()) {
                        Some(SessionEntry::Compaction(_)) => entries[1..].to_vec(),
                        _ => {
                            tracing::error!(
                                "Completed compaction is missing from the session context"
                            );
                            entries
                        }
                    };
                    lock(&self.chat_container).clear();
                    self.render_session_entries(&rest, RenderOptions::default());
                    self.add_message_to_chat(
                        create_compaction_summary_message(&result.summary, result.tokens_before),
                        false,
                    );
                    if let Some(usage) = &result.usage {
                        self.add_compaction_cost_notice(CompactionCostKind::Compaction, usage);
                    }
                    Component::invalidate(&mut *lock(&self.footer));
                } else if let Some(error_message) = error_message {
                    if reason == CompactionReason::Manual {
                        self.show_error(&error_message);
                    } else {
                        let message = error_message;
                        self.add_chat_child(Box::new(
                            crate::modes::interactive::components::ThemedText::new(
                                Arc::clone(&self.theme),
                                move |theme| theme.fg("error", &message),
                                1,
                                0,
                            ),
                        ));
                    }
                }
                // Signal the run loop to flush messages queued during
                // compaction, carrying the event's `willRetry`
                // (interactive-mode.ts:3733).
                let _ = self.flush_tx.send(FlushSignal {
                    generation: self.flush_generation.fetch_add(1, Ordering::Relaxed) + 1,
                    will_retry,
                });
                self.render_handle.request_render();
            }
            UiCommand::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                // The message is informational; the retry status indicator
                // renders the countdown (interactive-mode.ts:3122-3133).
                let _ = error_message;
                // auto_retry_start (interactive-mode.ts:3122-3133).
                let mut editor = lock(&self.editor);
                *lock(&self.retry_escape_handler) = editor.on_escape.take();
                let session = self.session();
                editor.on_escape = Some(Box::new(move || {
                    session.abort_retry();
                }));
                drop(editor);
                self.show_status_indicator(ActiveStatus::Retry {
                    indicator: Arc::new(Mutex::new(RetryStatusIndicator::new(
                        self.render_handle.clone(),
                        attempt,
                        max_attempts,
                        delay_ms,
                        Arc::clone(&lock(&self.theme)),
                    ))),
                    // `showStatusIndicator` decides the final embed state.
                    embedded: false,
                });
                self.render_handle.request_render();
            }
            UiCommand::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => {
                // auto_retry_end (interactive-mode.ts:3135-3148).
                if let Some(handler) = lock(&self.retry_escape_handler).take() {
                    lock(&self.editor).on_escape = Some(handler);
                }
                self.clear_status_indicator(Some(StatusIndicatorKind::Retry));
                // Show an error only on final failure (success shows the
                // normal response).
                if !success {
                    self.show_error(&format!(
                        "Retry failed after {attempt} attempts: {}",
                        final_error.unwrap_or_else(|| "Unknown error".to_string())
                    ));
                }
                self.render_handle.request_render();
            }
            UiCommand::SummarizationRetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                // summarization_retry_scheduled (interactive-mode.ts:3150-3157).
                self.show_error(&error_message);
                self.show_status_indicator(ActiveStatus::Retry {
                    indicator: Arc::new(Mutex::new(RetryStatusIndicator::new(
                        self.render_handle.clone(),
                        attempt,
                        max_attempts,
                        delay_ms,
                        Arc::clone(&lock(&self.theme)),
                    ))),
                    // `showStatusIndicator` decides the final embed state.
                    embedded: false,
                });
                self.render_handle.request_render();
            }
            UiCommand::SummarizationRetryAttemptStart(source) => {
                // summarization_retry_attempt_start (interactive-mode.ts:3159-3168).
                self.clear_status_indicator(Some(StatusIndicatorKind::Retry));
                match source {
                    RetrySource::BranchSummary => {
                        self.show_status_indicator(ActiveStatus::BranchSummary {
                            indicator: Arc::new(Mutex::new(BranchSummaryStatusIndicator::new(
                                self.render_handle.clone(),
                                Arc::clone(&lock(&self.theme)),
                            ))),
                            // `showStatusIndicator` decides the final embed
                            // state.
                            embedded: false,
                        });
                    }
                    RetrySource::Compaction { reason } => {
                        self.show_status_indicator(ActiveStatus::Compaction {
                            indicator: Arc::new(Mutex::new(CompactionStatusIndicator::new(
                                self.render_handle.clone(),
                                compaction_status_reason(reason),
                                Arc::clone(&lock(&self.theme)),
                            ))),
                            // `showStatusIndicator` decides the final embed
                            // state.
                            embedded: false,
                        });
                    }
                }
                self.render_handle.request_render();
            }
            UiCommand::SummarizationRetryFinished => {
                // summarization_retry_finished (interactive-mode.ts:3170-3174).
                self.clear_status_indicator(Some(StatusIndicatorKind::Retry));
                self.render_handle.request_render();
            }
            UiCommand::BashExecutionUpdate { id, delta } => {
                // bash_execution_update (interactive-mode.ts:3003-3005): the
                // bash execution callback renders the TUI output directly.
                let _ = (id, delta);
            }
            UiCommand::ExtensionError {
                extension_path,
                event,
                error,
            } => {
                // No upstream `handleEvent` case; the no-op extension runner
                // never emits these (T15 wires the extension host).
                let _ = (extension_path, event, error);
            }
            UiCommand::ClearEditor => {
                lock(&self.editor).set_text("");
                *lock(&self.is_bash_mode) = false;
                self.update_editor_border_color();
                self.render_handle.request_render();
            }
            UiCommand::RefreshEditorBorder => {
                self.update_editor_border_color();
            }
            UiCommand::Escape => {
                // The Escape handler (interactive-mode.ts:2564-2590),
                // applied from the drain: the dispatch-side onEscape closure
                // only queues this command (it cannot lock the editor it is
                // dispatched from).
                self.handle_escape();
            }
            UiCommand::Dequeue => {
                // `handleDequeue` (interactive-mode.ts:3759-3766) from the
                // drain (restore touches the editor).
                self.handle_dequeue();
            }
            UiCommand::CopyMessage { prefer_selection } => {
                // `handleCopyCommand` (interactive-mode.ts:6134-6165 @
                // 9841914) from the drain — the prefer-selection fork needs
                // the alt-screen inner lock (see the enum doc).
                self.handle_copy_command(prefer_selection);
            }
            UiCommand::PasteImage => {
                // `handleClipboardPaste` (interactive-mode.ts:2629-2652) from
                // the drain. The blocking read runs on a background thread;
                // insertion happens when `ClipboardPasteReady` is drained.
                self.start_clipboard_paste();
            }
            UiCommand::ClipboardPasteReady(paste) => {
                self.apply_clipboard_paste(paste);
            }
            UiCommand::SessionListEvent => {
                // Progressive session-list publish (dfbf793b7 @ 19451accd,
                // V15-04 FR-A): apply pending loader events to the mounted
                // session selector. Ignored when no selector is mounted —
                // the component cancelled its loads on select/cancel and
                // the slot was cleared with the selector.
                let Some(selector) = lock(&self.session_selector).clone() else {
                    return;
                };
                let mut selector = lock(&selector);
                // Fast path: a settled selector has an empty channel (its
                // load slot was consumed with the final event).
                if selector.loads_pending() {
                    selector.drain_load_events();
                }
            }
            UiCommand::ThemeChanged => {
                // Theme watcher reload (theme.ts:921-932): reload the custom
                // theme file, keeping the last successfully loaded theme when
                // the file is missing or invalid.
                let reloaded = self
                    .session()
                    .settings_manager(|settings| settings.get_theme())
                    .and_then(|name| crate::core::themes::get_theme_watch_path(&name))
                    .and_then(|path| crate::core::themes::load_theme_from_path(&path, None).ok());
                if let Some(reloaded) = reloaded {
                    self.apply_theme(Arc::new(reloaded));
                }
            }
            UiCommand::ApplyThemeName(name) => {
                // `applyThemeName` (theme-controller.ts:92-100): fall back to
                // the built-in dark theme on load failure and surface the
                // error.
                let theme = match crate::core::themes::load_theme(
                    &name,
                    Some(crate::core::themes::terminal_color_mode()),
                ) {
                    Ok(theme) => theme,
                    Err(error) => {
                        self.show_error(&format!(
                            "Failed to load theme \"{name}\": {error}\nFell back to dark theme."
                        ));
                        crate::core::themes::load_theme(
                            "dark",
                            Some(crate::core::themes::terminal_color_mode()),
                        )
                        .expect("builtin dark theme must load")
                    }
                };
                self.apply_theme(Arc::new(theme));
            }
            UiCommand::ApplyTerminalColors(colors) => {
                // `applyTerminalColors` (theme-controller.ts:113-124): merge
                // with the last report, regenerate the system theme (or a
                // pair branch) and re-render.
                self.apply_terminal_colors(colors);
            }
            UiCommand::SwitchTuiMode(mode) => {
                // onTuiModeChange (interactive-mode.ts:4559-4567 @ b103937d3),
                // applied from the drain (see the variant's doc comment):
                // switch → on failure, roll back the selector value + show
                // rejection status (no persistence); on success, persist +
                // show confirmation.
                if !self.switch_tui_mode(mode, true, true) {
                    // Roll back the selector's displayed value to the actual
                    // mode (interactive-mode.ts:4561 `selector.getSettingsList()
                    // .updateValue("tui-mode", this.ui.mode)`).
                    let actual_mode = self.ui.mode();
                    let mode_str = match actual_mode {
                        TuiMode::Regular => "regular",
                        TuiMode::Fullscreen => "fullscreen",
                    };
                    if let Some(weak) = lock(&self.settings_selector_weak).as_ref()
                        && let Some(selector) = weak.upgrade()
                    {
                        selector
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_settings_list()
                            .update_value("tui-mode", mode_str);
                    }
                    self.show_status("Close active overlays before changing TUI mode");
                } else {
                    self.session().settings_manager(|s| s.set_tui_mode(mode));
                    let mode_str = match mode {
                        TuiMode::Regular => "regular",
                        TuiMode::Fullscreen => "fullscreen",
                    };
                    self.show_status(&format!("TUI mode: {mode_str}"));
                }
            }
            UiCommand::GitBranchChanged => {
                // `onBranchChange` subscriber (interactive-mode.ts:807-809):
                // the watcher thread already updated the data provider; the
                // drain invalidates the footer (component lock contract).
                Component::invalidate(&mut *lock(&self.footer));
                self.render_handle.request_render();
            }
            UiCommand::NewVersionAvailable(release) => {
                // `checkForNewPiVersion(...).then(...)` continuation
                // (interactive-mode.ts:843-847), routed through the drain
                // like every other async result.
                self.show_new_version_notification(&release);
            }
            UiCommand::PackageUpdateCheckCompleted { packages, channel } => {
                if !packages.is_empty() {
                    self.show_package_update_notification(&packages, channel);
                }
                #[cfg(windows)]
                self.update_terminal_title();
            }
            UiCommand::ShowWarning(message) => {
                // `checkTmuxKeyboardSetup().then((warning) => ...)`
                // (interactive-mode.ts:1180-1185): the async probe result
                // is appended on the driver thread.
                self.show_warning(&message);
            }
            UiCommand::ShareAbort => {
                // `loader.onAbort` (interactive-mode.ts:5549-5554): kill gh
                // (the runner polls the flag), restore the editor, clean up.
                // Ignored when the share already settled (single `take`).
                let Some(state) = lock(&self.share_state).take() else {
                    return;
                };
                state.cancelled.store(true, Ordering::Relaxed);
                self.hide_selector();
                crate::core::share::cleanup_share_tmp_file(&state.tmp_file);
                self.show_status("Share cancelled");
            }
            UiCommand::ShareCompleted(outcome) => {
                // The `close` handler (interactive-mode.ts:5575-5602).
                // Ignored when the share already settled (abort won).
                let Some(state) = lock(&self.share_state).take() else {
                    return;
                };
                if state.cancelled.load(Ordering::Relaxed) {
                    return;
                }
                self.hide_selector();
                crate::core::share::cleanup_share_tmp_file(&state.tmp_file);
                if outcome.code != Some(0) {
                    let trimmed = outcome.stderr.trim();
                    let detail = if trimmed.is_empty() {
                        "Unknown error"
                    } else {
                        trimmed
                    };
                    self.show_error(&format!("Failed to create gist: {detail}"));
                    return;
                }
                // `gh` prints `https://gist.github.com/<user>/<gistId>`.
                let gist_url = outcome.stdout.trim();
                let Some(gist_id) = crate::core::share::parse_gist_id(gist_url) else {
                    self.show_error("Failed to parse gist ID from gh output");
                    return;
                };
                let preview_url = crate::config::get_share_viewer_url(gist_id);
                self.show_status(&format!("Share URL: {preview_url}\nGist: {gist_url}"));
            }
        }
    }

    fn streaming_stop_reason_is_error(&self, assistant: &rpi_ai::types::AssistantMessage) -> bool {
        assistant.stop_reason == StopReason::Aborted || assistant.stop_reason == StopReason::Error
    }

    /// `new ToolExecutionComponent` with the mode's settings
    /// (interactive-mode.ts:2936-2947).
    fn new_tool_execution_component(
        &self,
        tool_name: &str,
        tool_call_id: &str,
        args: &serde_json::Value,
    ) -> ToolExecutionComponent {
        // The theme clone is hoisted out of the constructor call: a
        // temporary `lock(&self.theme)` guard in an argument expression
        // lives until the whole `new(...)` statement ends, and the
        // constructor synchronously runs `update_display()` → extension
        // render closures — a renderer that host-calls `ui.theme` (the
        // only channel for multi-color single lines, ComponentTree v1
        // has no `row`) would re-enter the same mutex on this thread and
        // self-deadlock (TE41 e2e; same class for the custom entry/message
        // constructors below).
        let theme = Arc::clone(&lock(&self.theme));
        let mut component = ToolExecutionComponent::new(
            tool_name.to_string(),
            tool_call_id.to_string(),
            args.clone(),
            ToolExecutionOptions {
                show_images: self.show_images.load(Ordering::Relaxed),
                image_width_cells: self.image_width_cells.load(Ordering::Relaxed),
                output_pad: self.output_pad.load(Ordering::Relaxed),
            },
            // `getRegisteredToolDefinition` (interactive-mode.ts:2944):
            // extension render hooks; overrides without hooks inherit the
            // built-in rendering.
            crate::modes::interactive::extension_renderers::host_tool_definition(
                &self.session(),
                tool_name,
            ),
            theme,
            self.render_handle.clone(),
            self.cwd.clone(),
        );
        component.set_expanded(*lock(&self.tool_output_expanded));
        component
    }

    /// Shared production component with a component-targeted invalidation
    /// channel. Async renderer workers enqueue `RefreshTool`; only the driver
    /// drain upgrades the weak handle and mutates the component tree.
    fn new_shared_tool_execution_component(
        &self,
        tool_name: &str,
        tool_call_id: &str,
        args: &serde_json::Value,
    ) -> Arc<Mutex<ToolExecutionComponent>> {
        let component = self.new_tool_execution_component(tool_name, tool_call_id, args);
        let handle = Arc::new(Mutex::new(component));
        let weak = Arc::downgrade(&handle);
        let queue = Arc::clone(&self.event_queue);
        let render_handle = self.render_handle.clone();
        let invalidate = RenderHandle::new(move || {
            lock(&queue).push_back(UiCommand::RefreshTool(weak.clone()));
            render_handle.request_render();
        });
        lock(&handle).set_invalidate_handle(invalidate);
        handle
    }

    /// Add a chat child; returns the child's address for later removal.
    pub(crate) fn add_chat_child(&self, child: Box<dyn Component>) -> usize {
        let address = child_address(&*child);
        lock(&self.chat_container).children.push(child);
        address
    }

    /// `showSelector` (interactive-mode.ts:4122-4133): swap the selector in
    /// as the editor CONTAINER's content (upstream `editorContainer.clear();
    /// editorContainer.addChild(selector)`). The container itself stays
    /// mounted in the TUI children and the fullscreen dock, so the selector
    /// is visible in both modes — swapping top-level TUI children would
    /// mount it invisibly in fullscreen (the layout root replaces the
    /// children, tui-alt-screen.ts:205) while it holds focus, eating all
    /// input.
    ///
    /// Re-entrant shows (e.g. settings → theme submenu) hide the previous
    /// selector first. May be called from inside a component dispatch (e.g.
    /// a keybinding or a selector's own cancel): the dispatch holds the TUI
    /// inner lock and the focused component's lock, not the editor
    /// container's, so the content swap is safe; `set_focus`/
    /// `request_render` go through the renderer's re-entrancy queue.
    pub(crate) fn show_selector(&self, entry: SharedComponent) {
        self.push_selector(entry, true, None, false);
    }

    /// Mount an extension dialog with its OSC 7501 blocked report
    /// (interactive-mode.ts:2690-2745). The dialog joins the selector stack;
    /// closing it restores the previous frame.
    pub(crate) fn show_dialog(&self, entry: SharedComponent, blocked: BlockedStatus) {
        self.show_dialog_with_blocked(entry, Some(blocked));
    }

    pub(crate) fn show_dialog_with_blocked(
        &self,
        entry: SharedComponent,
        blocked: Option<BlockedStatus>,
    ) {
        self.push_selector(entry, true, blocked, true);
    }

    /// Mount an inline editor-region component (`setEditorComponent`): it
    /// shares the region but is not a dialog and does not count for
    /// `ui.hasOverlay`.
    pub(crate) fn show_inline_selector(&self, entry: SharedComponent) {
        self.push_selector(entry, false, None, false);
    }

    pub(crate) fn defer_inline_selector(&self, entry: SharedComponent) {
        lock(&self.selector_stack).push(SelectorFrame {
            entry,
            dialog: false,
            blocked: None,
            push: false,
        });
    }

    /// Push one selector frame and make it visible. Lock order is
    /// `selector_stack → active_selector → editor_container` (never the
    /// reverse). Host dialogs blur an active extension component on the
    /// 0→1 dialog transition and restore it on 1→0.
    fn push_selector(
        &self,
        entry: SharedComponent,
        dialog: bool,
        blocked: Option<BlockedStatus>,
        force_push: bool,
    ) {
        let mut stack = lock(&self.selector_stack);
        let had_dialog = stack.iter().any(|frame| frame.dialog);
        // Legacy host selectors replace the visible selector (rpi's pre-stack
        // behavior); extension dialogs force-push so a second dialog stacks
        // instead of settling the first. Inline mounts replace each other but
        // cover a dialog if one is open.
        let replace_top = !force_push && stack.last().is_some_and(|frame| !frame.push);
        if replace_top {
            stack.pop();
        }
        stack.push(SelectorFrame {
            entry: entry.clone(),
            dialog,
            blocked: blocked.clone(),
            push: force_push,
        });
        let has_dialog = stack.iter().any(|frame| frame.dialog);
        // Blur BEFORE the region swap moves TUI focus to the dialog: the
        // proxy's `set_focused(false)` runs during the swap, and
        // `dialog_opened` must observe the component as focused to deliver
        // the blur event (R-U2.2).
        if has_dialog && !had_dialog {
            self.component_registry.dialog_opened();
        }
        {
            let mut active = lock(&self.active_selector);
            *active = Some(entry.clone());
            self.swap_editor_region(entry.clone(), entry);
        }
        if !has_dialog && had_dialog {
            self.component_registry.dialog_closed();
        }
        self.set_program_status_blocked("extension-dialog", blocked);
        drop(stack);
        // Clear the settings selector weak ref (selector changed / reinstated).
        *lock(&self.settings_selector_weak) = None;
        // Clear the typed session-selector slot (same supersede semantics —
        // a stale drain target must not outlive its selector).
        *lock(&self.session_selector) = None;
    }

    /// The `done()` callback (interactive-mode.ts:4123-4127): pop the top
    /// frame and restore the previous one (or the editor when the stack is
    /// empty). The legacy "clear everything" behavior is intentionally gone:
    /// a dialog closing must not settle another dialog's promise.
    pub(crate) fn hide_selector(&self) {
        let frame = {
            let mut stack = lock(&self.selector_stack);
            stack.pop()
        };
        if let Some(frame) = frame {
            self.finish_selector_removal(Some(frame));
        }
    }

    /// Guarded close for extension dialogs (M3, upstream's
    /// `activeSelectorToken` guard, interactive-mode.ts:4355-4361): remove
    /// exactly `entry` from the stack. A late `done()`/timeout for a
    /// superseded (non-top) frame removes its frame without touching the
    /// visible dialog; a top frame restores the previous one.
    pub(crate) fn hide_selector_if_current(&self, entry: &SharedComponent) {
        let mut stack = lock(&self.selector_stack);
        let Some(index) = stack
            .iter()
            .rposition(|frame| Arc::ptr_eq(&frame.entry, entry))
        else {
            return;
        };
        let was_top = index + 1 == stack.len();
        let active_was_removed = lock(&self.active_selector)
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, entry));
        let removed = stack.remove(index);
        drop(stack);
        if was_top || active_was_removed {
            self.finish_selector_removal(Some(removed));
        } else {
            self.sync_dialog_state_after_removal(removed.dialog);
        }
    }

    /// Restore the new top frame (or editor) after a top-frame removal and
    /// reconcile the dialog/blur/program-status state.
    fn finish_selector_removal(&self, removed: Option<SelectorFrame>) {
        let (top_entry, top_dialog, top_blocked, has_dialog) = {
            let stack = lock(&self.selector_stack);
            let top = stack.last();
            (
                top.map(|frame| frame.entry.clone()),
                top.is_some_and(|frame| frame.dialog),
                top.and_then(|frame| frame.blocked.clone()),
                stack.iter().any(|frame| frame.dialog),
            )
        };
        {
            let mut active = lock(&self.active_selector);
            *active = top_entry.clone();
            match top_entry {
                Some(entry) => self.swap_editor_region(entry.clone(), entry),
                None => {
                    self.swap_editor_region(self.editor_region.clone(), self.editor_region.clone())
                }
            }
        }
        self.set_program_status_blocked("extension-dialog", top_blocked);
        // A dialog/component transition 1→0 restores the blurred component;
        // no transition means the other frame keeps it blurred.
        if let Some(removed) = removed {
            if removed.dialog && !has_dialog {
                self.component_registry.dialog_closed();
            }
        } else if !top_dialog && !has_dialog {
            self.component_registry.dialog_closed();
        }
        *lock(&self.settings_selector_weak) = None;
        *lock(&self.session_selector) = None;
    }

    /// A non-top frame closed: the visible dialog does not change, but the
    /// last remaining dialog may have disappeared underneath an inline frame.
    fn sync_dialog_state_after_removal(&self, removed_was_dialog: bool) {
        if !removed_was_dialog {
            return;
        }
        let has_dialog = lock(&self.selector_stack).iter().any(|frame| frame.dialog);
        if !has_dialog {
            self.component_registry.dialog_closed();
        }
    }

    /// Whether any visible overlay exists in this session (ADR-0041):
    /// host/extension dialogs on the editor-region stack and ADR-0024
    /// overlay components (hidden and inline-only components excluded).
    /// `capturing` counts only visible capturing overlays and therefore
    /// implies `visible`.
    pub(crate) fn has_overlay(&self) -> rpi_ext_host::api::HasOverlayState {
        let top_dialog = lock(&self.selector_stack)
            .last()
            .is_some_and(|frame| frame.dialog);
        let (component_visible, component_capturing) = self.component_registry.overlay_state();
        rpi_ext_host::api::HasOverlayState {
            visible: top_dialog || component_visible,
            capturing: top_dialog || component_capturing,
        }
    }

    /// Whether `entry` still owns the editor region (ADR-0024 C1): the
    /// interactive component bridge uses this to avoid restoring a component
    /// after a superseding selector replaced it (the same guard as
    /// [`Self::hide_selector_if_current`]).
    pub(crate) fn selector_is_current(&self, entry: &SharedComponent) -> bool {
        lock(&self.active_selector)
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    /// Rendered editor-region content (the mounted selector or editor) —
    /// test probe for the built-in dialogs (V17-08 #63).
    #[cfg(test)]
    pub(crate) fn editor_region_render(&self, width: usize) -> Vec<String> {
        lock(&self.editor_container).render(width)
    }

    /// Swap the editor-container content to `entry` and move focus to
    /// `focus` in ONE container critical section (V13-05 FR-B): clear →
    /// add → set_focus under the same `editor_container` lock, so no render
    /// deadline can capture the bare editor (old two-critical-section shape
    /// had a hole between them and called set_focus twice → transient focus
    /// jitter). `set_focus` MUST go through `set_focus_nonblocking` here:
    /// the plain `set_focus` uncontended branch drains pending ops with a
    /// BLOCKING inner-lock acquisition, which under this container lock
    /// would open an ABBA deadlock against the render path (the driver
    /// holds `inner` and takes container locks through
    /// `SharedChild::render`). The nonblocking variant only try-locks
    /// (applying the focus change immediately) or queues the op for the
    /// event loop's next drain — either way this thread never waits on
    /// `inner` while holding the container lock.
    fn swap_editor_region(&self, entry: SharedComponent, focus: SharedComponent) {
        {
            let mut container = lock(&self.editor_container);
            container.clear();
            container.children.push(Box::new(SharedEntry(entry)));
            self.ui.set_focus_nonblocking(Some(focus));
        }
        self.ui.request_render(false);
    }

    /// `showTreeSelector` (interactive-mode.ts:5559-5706): selecting an entry
    /// closes the selector, asks about branch summarization when
    /// `branchSummary.skipPrompt` is off (#60; No summary / Summarize /
    /// custom prompt with the Escape-back-to-tree and abort-summary escape
    /// arms), then navigates the session.
    pub(crate) fn show_tree_selector(ui: &Arc<Self>, initial_selected_id: Option<String>) {
        let session_manager_arc = ui.session().session_manager();
        let manager = lock(&session_manager_arc);
        let tree = manager.get_tree();
        let real_leaf_id = manager.get_leaf_id().map(str::to_owned);
        drop(manager);
        let initial_filter_mode = ui
            .session()
            .settings_manager(|settings| settings.get_tree_filter_mode());
        if tree.is_empty() {
            ui.show_status("No entries in session");
            return;
        }

        let select_ui = Arc::clone(ui);
        let selector = Arc::new(Mutex::new(TreeSelectorComponent::new(
            tree,
            real_leaf_id.clone(),
            ui.ui.terminal_rows(),
            Arc::clone(&lock(&ui.theme)),
            ui.ui.clone(),
            Box::new(move |entry_id: &str| {
                let entry_id = entry_id.to_string();
                let real_leaf_id = real_leaf_id.clone();
                // `done()` first, then navigate (interactive-mode.ts:5583).
                select_ui.hide_selector();
                let session = select_ui.session();
                let ui = Arc::clone(&select_ui);
                commands_selectors::spawn_async(async move {
                    if Some(entry_id.as_str()) == real_leaf_id.as_deref() {
                        // Selecting the current leaf is a no-op
                        // (interactive-mode.ts:5580-5585).
                        ui.show_status("Already at this point");
                        return;
                    }

                    // Ask about summarization unless the setting suppresses
                    // the prompt (interactive-mode.ts:5590-5616).
                    let mut wants_summary = false;
                    let mut custom_instructions: Option<String> = None;
                    if !ui
                        .session()
                        .settings_manager(|settings| settings.get_branch_summary_skip_prompt())
                    {
                        match commands_selectors::ask_branch_summary(&ui).await {
                            Some((summarize, custom)) => {
                                wants_summary = summarize;
                                custom_instructions = custom;
                            }
                            None => {
                                // User pressed escape — re-show the tree
                                // selector with the same selection.
                                InteractiveUi::show_tree_selector(&ui, Some(entry_id));
                                return;
                            }
                        }
                    }

                    // The user committed to navigating: stop the active
                    // response first (interactive-mode.ts:5619-5624).
                    if session.is_streaming() {
                        ui.restore_queued_messages_to_editor(false);
                        session.abort().await;
                    }

                    // Recheck after the dialogs and streaming abort, before
                    // replacing another operation's UI
                    // (interactive-mode.ts:5627-5633).
                    if session.is_compacting() {
                        ui.show_error(
                            "Wait for the current compaction or tree navigation to finish before navigating the session tree.",
                        );
                        return;
                    }

                    // Escape aborts an in-flight branch summary
                    // (interactive-mode.ts:5636-5650).
                    let mut showing_summary_indicator = false;
                    let original_on_escape = lock(&ui.editor).on_escape.take();
                    if wants_summary {
                        let abort_session = session.clone();
                        lock(&ui.editor).on_escape = Some(Box::new(move || {
                            abort_session.abort_branch_summary();
                        }));
                        lock(&ui.chat_container)
                            .children
                            .push(Box::new(Spacer::new(1)));
                        ui.show_status_indicator(ActiveStatus::BranchSummary {
                            indicator: Arc::new(Mutex::new(BranchSummaryStatusIndicator::new(
                                ui.render_handle.clone(),
                                Arc::clone(&lock(&ui.theme)),
                            ))),
                            // `showStatusIndicator` decides the final embed
                            // state.
                            embedded: false,
                        });
                        showing_summary_indicator = true;
                        ui.render_handle.request_render();
                    }

                    let navigate = session
                        .navigate_tree(
                            &entry_id,
                            crate::core::agent_session::NavigateTreeOptions {
                                summarize: wants_summary,
                                custom_instructions: custom_instructions.clone(),
                                replace_instructions: false,
                                label: None,
                            },
                        )
                        .await;

                    // `finally` (interactive-mode.ts:5676-5680).
                    if showing_summary_indicator {
                        ui.clear_status_indicator(Some(StatusIndicatorKind::BranchSummary));
                    }
                    lock(&ui.editor).on_escape = original_on_escape;

                    match navigate {
                        Ok(result) => {
                            if result.aborted {
                                // Summarization aborted — re-show the tree
                                // selector with the same selection
                                // (interactive-mode.ts:5653-5658).
                                ui.show_status("Branch summarization cancelled");
                                InteractiveUi::show_tree_selector(&ui, Some(entry_id));
                                return;
                            }
                            if result.cancelled {
                                ui.show_status("Navigation cancelled");
                                return;
                            }
                            // Update UI (interactive-mode.ts:5664-5682).
                            lock(&ui.chat_container).clear();
                            ui.render_initial_messages();
                            if let Some(editor_text) = result.editor_text
                                && lock(&ui.editor).get_text().trim().is_empty()
                            {
                                lock(&ui.editor).set_text(&editor_text);
                            }
                            ui.show_status("Navigated to selected point");
                            // `flushCompactionQueue({ willRetry: false })`
                            // (interactive-mode.ts:5671).
                            ui.flush_compaction_queue_now();
                        }
                        Err(error) => ui.show_error(&error.raw_message()),
                    }
                });
            }),
            Box::new({
                let ui = Arc::clone(ui);
                move || {
                    ui.hide_selector();
                    ui.render_handle.request_render();
                }
            }),
            // Label editing writes through to the session manager and
            // re-renders (interactive-mode.ts:5684-5688).
            Some(Box::new({
                let ui = Arc::clone(ui);
                move |entry_id: &str, label: Option<&str>| {
                    let session_manager = ui.session().session_manager();
                    let mut manager = lock(&session_manager);
                    if let Err(error) = manager.append_label_change(entry_id, label) {
                        drop(manager);
                        ui.show_error(&format!("Failed to update label: {error}"));
                        return;
                    }
                    drop(manager);
                    ui.render_handle.request_render();
                }
            })),
            initial_selected_id,
            initial_filter_mode,
        )));

        let entry = shared_component_from_boxed(Box::new(FocusableRegion(selector)));
        ui.show_selector(entry);
    }

    /// `showUserMessageSelector` (interactive-mode.ts:4576-4612): fork-start
    /// selection. The pick is routed to the run loop (the callback has no
    /// runtime access) which runs `InteractiveMode::handle_fork_command`.
    pub(crate) fn show_user_message_selector(ui: &Arc<Self>) {
        let user_messages = ui.session().get_user_messages_for_forking();
        if user_messages.is_empty() {
            ui.show_status("No messages to fork from");
            return;
        }
        let initial_selected_id = user_messages.last().map(|(id, _)| id.clone());

        let select_ui = Arc::clone(ui);
        let selector = Arc::new(Mutex::new(UserMessageSelectorComponent::new(
            Arc::clone(&lock(&ui.theme)),
            user_messages,
            Box::new(move |entry_id: &str| {
                // `onSelect` (interactive-mode.ts:4589-4602): `done()` first,
                // then the runtime fork runs on the run loop.
                select_ui.hide_selector();
                let _ = select_ui
                    .input_tx
                    .send(EditorInput::ForkFrom(entry_id.to_string()));
            }),
            Box::new({
                let ui = Arc::clone(ui);
                move || {
                    ui.hide_selector();
                    ui.render_handle.request_render();
                }
            }),
            initial_selected_id,
        )));

        let entry = shared_component_from_boxed(Box::new(FocusableRegion(selector)));
        ui.show_selector(entry);
    }

    /// `setEditorWorkingStatusIndicator` (interactive-mode.ts:2173-2178 @
    /// c1d4c8011): clear the default editor's slot, then install on the
    /// active editor if it embeds the status spinners. The port's only
    /// `CustomEditor` is the default editor (extension editor trees replace
    /// the container content but are declarative, never `CustomEditor`
    /// subclasses), so the embed decision is its `embed_working_status`
    /// flag — mirrors upstream's `isWorkingStatusEditor(this.editor)`.
    fn set_editor_working_status_indicator(
        &self,
        indicator: Option<SharedStatusIndicator>,
    ) -> bool {
        lock(&self.editor).set_working_status_indicator(indicator);
        lock(&self.editor).embed_working_status()
    }

    /// `showStatusIndicator` (interactive-mode.ts:2180-2190 @ c1d4c8011):
    /// every indicator kind first tries the editor border; the status row
    /// only hosts what is not embedded.
    fn show_status_indicator(&self, mut indicator: ActiveStatus) {
        let embedded = self.set_editor_working_status_indicator(indicator.shared());
        set_embedded(&mut indicator, embedded);
        let mut status = lock(&self.status);
        status.dispose();
        *status = indicator;
    }

    /// `clearStatusIndicator` (interactive-mode.ts:2192-2210 @ c1d4c8011):
    /// dispose, clear the editor slot too (embedded or not — every kind may
    /// be embedded since c1d4c8011), and — the idle-status re-add branch is
    /// a no-op here because `Idle` renders nothing (rpi reserves no
    /// status-row height; see the v0.1 baseline).
    fn clear_status_indicator(&self, kind: Option<StatusIndicatorKind>) {
        let mut status = lock(&self.status);
        if let Some(kind) = kind
            && status.kind() != Some(kind)
        {
            return;
        }
        status.dispose();
        *status = ActiveStatus::Idle;
        drop(status);
        self.set_editor_working_status_indicator(None);
    }

    // ==================================================================
    // T15 W4: extension UI bridge support
    // ==================================================================

    /// Re-apply the working indicator after a bridge `setWorking*` call:
    /// only touches the status row when a Working indicator is currently
    /// active (otherwise the stored values apply at the next turn start,
    /// interactive-mode.ts:1181-1190).
    pub(crate) fn refresh_working_indicator(
        &self,
        indicator: Option<rpi_ext_host::api::WorkingIndicatorOptions>,
    ) {
        let active = matches!(&*lock(&self.status), ActiveStatus::Working { .. });
        if !self.working_visible.load(Ordering::Relaxed) {
            self.clear_status_indicator(Some(StatusIndicatorKind::Working));
        } else if active {
            let indicator = indicator.map(|options| LoaderIndicatorOptions {
                frames: options.frames,
                interval_ms: options.interval_ms,
            });
            self.show_working_status_indicator(indicator);
        }
        self.render_handle.request_render();
    }

    /// `showWorkingStatusIndicator` (interactive-mode.ts:2128-2143 @ 9841914,
    /// 1d9787c11): build the working indicator with a colorFn that follows
    /// the editor border color — the thinking-level color, or bash mode —
    /// so spinner and label match the border; the mode's only editor embeds
    /// it (the default `CustomEditor` opts in).
    fn show_working_status_indicator(&self, indicator: Option<LoaderIndicatorOptions>) {
        // `defaultWorkingMessage` (interactive-mode.ts:411 @ 9841914):
        // "Working" (was "Working..." before 1d9787c11).
        let message = lock(&self.working_message)
            .clone()
            .unwrap_or_else(|| "Working".to_string());
        let theme = Arc::clone(&lock(&self.theme));
        let slot = Arc::clone(&self.border_color_slot);
        let color_fn = Box::new(move |text: &str| {
            let color = Arc::clone(&lock(&slot));
            color(text)
        });
        self.show_status_indicator(ActiveStatus::Working {
            indicator: Arc::new(Mutex::new(WorkingStatusIndicator::with_color_fn(
                self.render_handle.clone(),
                message,
                theme,
                indicator,
                color_fn,
            ))),
            // `showStatusIndicator` decides the final embed state.
            embedded: false,
        });
    }

    /// The clipboard environment for the write chain (V15-11 FR-A): the
    /// test override when set ([`Self::clipboard_env_override`]), else a
    /// live snapshot of the process environment (upstream reads
    /// `process.env` per call).
    pub(crate) fn clipboard_env(&self) -> clipboard::ClipboardEnv {
        lock(&self.clipboard_env_override)
            .clone()
            .unwrap_or_else(clipboard::ClipboardEnv::from_env)
    }

    /// `setHeader`/`setFooter` region swap: a declarative tree replaces the
    /// region's content; `None` restores the built-in region.
    pub(crate) fn swap_region_component(
        &self,
        default_region: &SharedComponent,
        component: Option<rpi_ext_host::types::ComponentTree>,
        slot: &Mutex<Option<SharedComponent>>,
    ) {
        let current = lock(slot).take();
        match (component, current) {
            (Some(tree), current) => {
                let component = component_from_tree(&tree, &Arc::clone(&lock(&self.theme)));
                let entry = shared_component_from_boxed(component);
                match current {
                    Some(custom) => self.ui.swap_child(&custom, &entry),
                    None => self.ui.swap_child(default_region, &entry),
                }
                *lock(slot) = Some(entry);
            }
            (None, Some(custom)) => {
                self.ui.swap_child(&custom, default_region);
            }
            (None, None) => {}
        }
        self.ui.request_render(false);
    }

    fn get_extension_changelog_updates(&self, has_messages: bool) -> Vec<ExtensionChangelogUpdate> {
        if has_messages {
            return Vec::new();
        }
        let session = self.session();
        let Some(host) =
            crate::core::extension_host_adapter::host_of_runner(&session.extension_runner())
        else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut updates = Vec::new();
        for info in host.get_extension_source_infos() {
            if info.origin != rpi_ext_host::types::SourceOrigin::Package {
                continue;
            }
            let Some(base_dir) = info.base_dir.as_deref() else {
                continue;
            };
            let key =
                serde_json::to_string(&(info.source.as_str(), info.scope)).unwrap_or_default();
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(package) =
                crate::core::changelog::extension_package_metadata(std::path::Path::new(base_dir))
            else {
                continue;
            };
            let last_version =
                session.settings_manager(|settings| settings.get_extension_changelog_version(&key));
            let Some(last_version) = last_version else {
                session.settings_manager(|settings| {
                    settings.set_extension_changelog_version(&key, &package.version);
                });
                continue;
            };
            let Some(markdown) = crate::core::changelog::extension_changelog_for_display(
                &package,
                &info.source,
                &last_version,
            ) else {
                continue;
            };
            session.settings_manager(|settings| {
                settings.set_extension_changelog_version(&key, &package.version);
            });
            updates.push(ExtensionChangelogUpdate {
                name: if package.name.is_empty() {
                    info.source.clone()
                } else {
                    package.name.clone()
                },
                version: package.version,
                markdown,
            });
        }
        updates
    }

    /// `showStartupNoticesIfNeeded` (interactive-mode.ts:843-887 @
    /// b4afdddf): render new host and extension changelog entries once.
    pub(crate) fn show_startup_notices_if_needed(&self) {
        if self.startup_notices_shown.swap(true, Ordering::SeqCst) {
            return;
        }
        let changelog_markdown = lock(&self.changelog_markdown).clone();
        let extension_updates = lock(&self.extension_changelog_updates).clone();
        let update_notice_lines = update_startup_notice_lines();
        if changelog_markdown.is_none()
            && extension_updates.is_empty()
            && update_notice_lines.is_empty()
        {
            return;
        }
        let collapse_changelog = self
            .session()
            .settings_manager(|settings| settings.get_collapse_changelog());
        let components = startup_notice_components(
            &update_notice_lines,
            changelog_markdown.as_deref(),
            &extension_updates,
            collapse_changelog,
            &self.theme,
            &self.markdown_theme,
            self.markdown_transformers(),
        );
        let mut chat = lock(&self.chat_container);
        if !chat.children.is_empty() {
            chat.children.push(Box::new(Spacer::new(1)));
        }
        chat.children.extend(components);
        drop(chat);
        self.render_handle.request_render();
        // Shown in the interactive start: the result is read (V19-09).
        mark_update_notices_read();
    }

    /// `showLoadedResources` (interactive-mode.ts:1421-1627): the loaded
    /// resources listing — Context / Skills / Prompts / Extensions sections (ExpandableText, compact name lists) plus the diagnostics
    /// block. Renders into the dedicated `loaded_resources_container`, so
    /// chat clears do not remove it (interactive-mode.ts:1426-1427).
    ///
    /// The init call mirrors `showLoadedResources({ force: false,
    /// showDiagnosticsWhenQuiet: true })` (interactive-mode.ts:1705).
    pub(crate) fn show_loaded_resources(&self) {
        self.show_loaded_resources_inner(false, true);
    }

    fn show_loaded_resources_inner(&self, force: bool, show_diagnostics_when_quiet: bool) {
        let mut container = lock(&self.loaded_resources_container);
        container.clear();

        // Reading the quiet-startup setting takes the resource-loader lock
        // (session.settings_manager), so it must happen before the loader
        // snapshot below (interactive-mode.ts:1429).
        let quiet_startup = self
            .session()
            .settings_manager(|settings| settings.get_quiet_startup());
        let show_listing = force || self.verbose || quiet_startup.shows_details();
        let show_diagnostics = show_listing || show_diagnostics_when_quiet;
        if !show_listing && !show_diagnostics {
            return;
        }

        // Snapshot the loaded resources so the loader lock is released
        // before any further `self` locks.
        let loader = self.session().resource_loader();
        let (
            skill_items,
            prompt_items,
            extension_items,
            skill_labels,
            prompt_labels,
            extension_labels,
            context_files,
            skill_diagnostics,
            prompt_diagnostics,
            theme_diagnostics,
            mut extension_diagnostics,
        ) = {
            let loader = lock(&loader);
            let loaded = loader.resources();
            // Expanded-list items: `(display path, source info)` — upstream
            // `buildScopeGroups` consumes `{ path, sourceInfo }`
            // (interactive-mode.ts:1624-1659). Prompts and extension paths
            // carry no source info in the local loader, so they group under
            // "project" exactly like upstream's `getScopeGroup` default
            // (source "local", scope "project").
            let skill_items: Vec<(String, Option<crate::core::skills::SourceInfo>)> = loaded
                .skills
                .iter()
                .map(|skill| {
                    (
                        skill.file_path.display().to_string(),
                        Some(skill.source_info.clone()),
                    )
                })
                .collect();
            let prompt_items: Vec<(String, Option<crate::core::skills::SourceInfo>)> = loaded
                .prompts
                .iter()
                .map(|template| (template.file_path.display().to_string(), None))
                .collect();
            let extension_items: Vec<(String, Option<crate::core::skills::SourceInfo>)> = loaded
                .extensions
                .paths
                .iter()
                .map(|path| (path.display().to_string(), None))
                .collect();
            let skill_labels: Vec<String> = loaded
                .skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect();
            let prompt_labels: Vec<String> = loaded
                .prompts
                .iter()
                .map(|template| format!("/{}", template.name))
                .collect();
            let extension_labels: Vec<String> = loaded
                .extensions
                .paths
                .iter()
                .filter_map(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect();
            // Context listing (interactive-mode.ts:1495): system prompt
            // source → append system prompt sources → agents files.
            let mut context_files: Vec<String> = Vec::new();
            if let Some(path) = &loaded.system_prompt_source_path {
                context_files.push(path.display().to_string());
            }
            for path in &loaded.append_system_prompt_source_paths {
                context_files.push(path.display().to_string());
            }
            for file in &loaded.context_files {
                context_files.push(file.path.display().to_string());
            }
            // The loader keeps skill/prompt/theme diagnostics apart; snapshot
            // each category so the four upstream blocks can be rendered
            // (interactive-mode.ts:1916-1968).
            let skill_diagnostics = loader
                .skill_diagnostics()
                .iter()
                .cloned()
                .map(LoadedDiagnostic::from_resource)
                .collect();
            let prompt_diagnostics = loader
                .prompt_diagnostics()
                .iter()
                .cloned()
                .map(LoadedDiagnostic::from_resource)
                .collect();
            let theme_diagnostics = loader
                .theme_diagnostics()
                .iter()
                .cloned()
                .map(LoadedDiagnostic::from_resource)
                .collect();
            let extension_diagnostics: Vec<LoadedDiagnostic> = loaded
                .extensions
                .errors
                .iter()
                .map(|error| LoadedDiagnostic {
                    kind: crate::core::skills::DiagnosticKind::Error,
                    message: error.error.clone(),
                    path: Some(error.path.display().to_string()),
                    collision: None,
                })
                .collect();
            (
                skill_items,
                prompt_items,
                extension_items,
                skill_labels,
                prompt_labels,
                extension_labels,
                context_files,
                skill_diagnostics,
                prompt_diagnostics,
                theme_diagnostics,
                extension_diagnostics,
            )
        };
        drop(loader);

        // `extensionDiagnostics.push(...getBuiltInCommandConflictDiagnostics(...))`
        // (interactive-mode.ts:1944): extension commands shadowing a built-in
        // join the `[Extension issues]` block at startup and reload. A
        // configuration without conflicts appends nothing.
        if show_diagnostics {
            let commands = self.session().extension_runner().registered_commands();
            extension_diagnostics.extend(
                crate::modes::interactive::autocomplete::get_builtin_command_conflict_diagnostics(
                    &commands,
                )
                .into_iter()
                .map(|diagnostic| LoadedDiagnostic {
                    kind: crate::core::skills::DiagnosticKind::Warning,
                    message: diagnostic.message,
                    path: diagnostic.path.map(|path| path.display().to_string()),
                    collision: None,
                }),
            );
        }

        // Bodies are plain text; the closures style them with the shared
        // theme on every invalidation, so a theme change repaints the
        // loaded-resources block instead of keeping stale colors
        // (bf8e4b953, ThemedText).
        let format_compact_list = |items: Vec<String>, sort: bool| -> String {
            let mut labels: Vec<String> = items
                .into_iter()
                .map(|item| item.trim().to_string())
                .filter(|item| !item.is_empty())
                .collect();
            if sort {
                labels.sort();
            }
            format!("  {}", labels.join(", "))
        };
        // `addLoadedSection` (interactive-mode.ts:1443-1458): an
        // ExpandableText with the header + compact body, expanded state
        // `getStartupExpansionState()` (interactive-mode.ts:1077-1079).
        // Bodies are `(color, text)` line pairs so the expanded scope-group
        // view can color its section headers (accent/mdLink) distinctly from
        // the dim paths (interactive-mode.ts:1661-1698).
        let add_loaded_section =
            |container: &mut Container,
             name: &str,
             compact_body: Vec<(String, String)>,
             expanded_body: Option<Vec<(String, String)>>| {
                let expanded_state = self.verbose || *lock(&self.tool_output_expanded);
                let theme = Arc::clone(&self.theme);
                let header_name = name.to_string();
                let compact_body_plain = compact_body.clone();
                let expanded_body_plain = expanded_body.unwrap_or(compact_body);
                let build = move |body: &[(String, String)]| {
                    let theme = lock(&theme).clone();
                    let mut lines = vec![theme.fg("mdHeading", &format!("[{header_name}]"))];
                    for (color, text) in body {
                        lines.push(theme.fg(color, text));
                    }
                    lines.join("\n")
                };
                let collapsed_build = build.clone();
                let collapsed_body = compact_body_plain;
                let collapsed = move || collapsed_build(&collapsed_body);
                let expanded_body = expanded_body_plain;
                let expanded_text = move || build(&expanded_body);
                let section = ExpandableText::new(
                    Box::new(collapsed),
                    Box::new(expanded_text),
                    expanded_state,
                    0,
                    0,
                );
                container.add_child(Box::new(section));
                container.add_child(Box::new(Spacer::new(1)));
            };

        if show_listing {
            // Context first, unsorted (interactive-mode.ts:1495-1506).
            if !context_files.is_empty() {
                container.add_child(Box::new(Spacer::new(1)));
                add_loaded_section(
                    &mut container,
                    "Context",
                    vec![("dim".to_owned(), format_compact_list(context_files, false))],
                    None,
                );
            }
            if !skill_items.is_empty() {
                add_loaded_section(
                    &mut container,
                    "Skills",
                    vec![("dim".to_owned(), format_compact_list(skill_labels, true))],
                    Some(scope_group_lines(&skill_items)),
                );
            }
            if !prompt_items.is_empty() {
                add_loaded_section(
                    &mut container,
                    "Prompts",
                    vec![("dim".to_owned(), format_compact_list(prompt_labels, true))],
                    Some(scope_group_lines(&prompt_items)),
                );
            }
            if !extension_items.is_empty() {
                add_loaded_section(
                    &mut container,
                    "Extensions",
                    vec![(
                        "dim".to_owned(),
                        format_compact_list(extension_labels, true),
                    )],
                    Some(scope_group_lines(&extension_items)),
                );
            }
        }

        if show_diagnostics {
            // Four per-kind blocks, matching upstream `showLoadedResources`
            // (interactive-mode.ts:1916-1968): [Skill conflicts], [Prompt
            // conflicts], [Extension issues], [Theme conflicts]. The local
            // loader keeps the three resource categories apart; extension
            // load errors and the built-in command conflicts join the
            // extension block.
            let diagnostics_blocks: [(&str, Vec<LoadedDiagnostic>); 4] = [
                ("Skill conflicts", skill_diagnostics),
                ("Prompt conflicts", prompt_diagnostics),
                ("Extension issues", extension_diagnostics),
                ("Theme conflicts", theme_diagnostics),
            ];
            for (name, entries) in diagnostics_blocks {
                if entries.is_empty() {
                    continue;
                }
                container.add_child(Box::new(
                    crate::modes::interactive::components::ThemedText::new(
                        Arc::clone(&self.theme),
                        move |theme| {
                            let header = theme.fg("warning", &format!("[{name}]"));
                            let body = render_loaded_diagnostics(theme, &entries);
                            format!("{header}\n{body}")
                        },
                        0,
                        0,
                    ),
                ));
                container.add_child(Box::new(Spacer::new(1)));
            }
        }
    }

    /// `maybeShowCacheMissNotice` (interactive-mode.ts:4450-4457 @
    /// fb0fe823): behind the `notices.cacheMisses` gate, detect a cache miss
    /// on the just-completed assistant message and render the notice. rpi's
    /// session listener may have already persisted the message before the
    /// UI drain; the detector skips the message itself either way.
    pub(crate) fn maybe_show_cache_miss_notice(&self, assistant: &rpi_ai::types::AssistantMessage) {
        if !self
            .session()
            .settings_manager(|settings| settings.get_notices().cache_misses)
        {
            return;
        }
        let entries = lock(&self.session().session_manager()).get_entries();
        let price_source = Arc::clone(self.session().model_runtime());
        let miss =
            crate::core::cache_stats::detect_cache_miss(&entries, assistant, price_source.as_ref());
        if let Some(miss) = miss {
            self.add_cache_miss_notice(&miss);
        }
    }

    /// `addCacheMissNotice` (interactive-mode.ts:4193-4206 @ b4afdddf):
    /// display thresholds (20k tokens or $0.10), label priority
    /// model-switch > idle > generic, `{tokens} tokens re-billed (~$x.xx)`.
    /// The notice is derived state and is never persisted.
    fn add_cache_miss_notice(&self, miss: &crate::core::cache_stats::CacheMiss) {
        if miss.missed_tokens < 20_000 && miss.missed_cost < 0.1 {
            return;
        }
        let cost = if miss.missed_cost >= 0.01 {
            format!(" (~${:.2})", miss.missed_cost)
        } else {
            String::new()
        };
        let re_billed = format!(
            "{} tokens re-billed{cost}",
            crate::modes::interactive::footer::format_tokens(miss.missed_tokens)
        );
        let label = if miss.model_changed {
            "Cache miss after model switch".to_owned()
        } else if miss.idle_ms >= crate::core::cache_stats::CACHE_TTL_MS {
            format!(
                "Cache miss after {}m idle",
                (miss.idle_ms as f64 / 60_000.0).round() as i64
            )
        } else {
            "Cache miss".to_owned()
        };
        let message = format!("{label}: {re_billed}");
        self.add_chat_child(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("warning", &message),
                1,
                0,
            ),
        ));
    }

    /// `maybeShowThinkingDropNotice` (interactive-mode.ts:4413-4445 @
    /// fb0fe823, Pi v1.6.0/v1.6.1): behind the `notices.reasoningDrops`
    /// gate, render a transcript warning when the provider withheld
    /// reasoning blocks from the request that produced `message` — Anthropic
    /// thinking blocks (`anthropic_input_transformations`, `thinking_dropped`)
    /// or OpenAI reasoning items (`openai_input_transformations`, type
    /// `reasoning`). Providers report a withheld block again on every later
    /// request that replays it, so only a count above the previous response's
    /// means new losses; `message_end` reaches the UI before the current
    /// message is persisted, so the branch's last assistant message is the
    /// previous response. Both notices name the reasons.
    pub(crate) fn maybe_show_thinking_drop_notice(
        &self,
        message: &rpi_ai::types::AssistantMessage,
    ) {
        if !self
            .session()
            .settings_manager(|settings| settings.get_notices().reasoning_drops)
        {
            return;
        }
        let Some(dropped) = dropped_reasoning(message) else {
            return;
        };
        let entries = lock(&self.session().session_manager()).get_entries();
        for entry in entries.iter().rev() {
            if let crate::core::session_manager::StoredEntry::Known { typed, .. } = entry
                && let rpi_agent::session::SessionEntry::Message(message_entry) = typed.as_ref()
                && let AgentMessage::Assistant(previous_message) = &message_entry.message
            {
                let previous = dropped_reasoning(previous_message);
                if let Some(previous) = previous
                    && previous.diagnostic == dropped.diagnostic
                    && dropped.count <= previous.count
                {
                    return;
                }
                break;
            }
        }
        let noun = if dropped.count == 1 {
            dropped.diagnostic.noun[0]
        } else {
            dropped.diagnostic.noun[1]
        };
        let reasons = if dropped.reasons.is_empty() {
            String::new()
        } else {
            format!(": {}", dropped.reasons.join(", "))
        };
        let text = format!(
            "{} dropped {} {noun}{reasons} (details in session)",
            dropped.diagnostic.provider, dropped.count
        );
        self.add_chat_child(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("warning", &text),
                1,
                0,
            ),
        ));
    }

    /// `addCompactionCostNotice` (interactive-mode.ts:3750-3762 @
    /// 836aee6d3): render billing usage for a compaction or branch summary.
    /// The notice is derived from persisted summary usage and is not stored
    /// as a separate session entry.
    /// `addCacheWarmingUsage` (interactive-mode.ts:4380-4394 @ fb0fe823,
    /// #9668): one dim transcript line per successful refresh, behind the
    /// `notices.cacheWarming` gate.
    fn add_cache_warming_usage(&self, entry: &rpi_agent::session::UsageEntry) {
        if !self
            .session()
            .settings_manager(|settings| settings.get_notices().cache_warming)
        {
            return;
        }
        let message = crate::core::cache_warming::format_cache_warming_usage(entry);
        self.add_chat_child(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("dim", &message),
                1,
                0,
            ),
        ));
    }

    fn add_compaction_cost_notice(&self, kind: CompactionCostKind, usage: &rpi_ai::types::Usage) {
        if !self
            .session()
            .settings_manager(|settings| settings.get_notices().compaction_costs)
        {
            return;
        }

        let tokens = usage.input + usage.output + usage.cache_read + usage.cache_write;
        let cost = if usage.cost.total >= 0.01 {
            format!(" (~${:.2})", usage.cost.total)
        } else {
            String::new()
        };
        let label = match kind {
            CompactionCostKind::Compaction => "Compaction",
            CompactionCostKind::BranchSummary => "Branch summary",
        };
        let message = format!(
            "{label}: {} tokens billed{cost}",
            crate::modes::interactive::footer::format_tokens(tokens)
        );
        self.add_chat_child(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("warning", &message),
                1,
                0,
            ),
        ));
    }

    /// `showStatus` (interactive-mode.ts:3194-3212): dim status line with
    /// back-to-back coalescing (a status emitted right after the previous
    /// one updates the previous line instead of appending).
    pub(crate) fn show_status(&self, message: &str) {
        let mut chat = lock(&self.chat_container);
        let last_spacer_address = *lock(&self.last_status_spacer);
        let mut last_text = lock(&self.last_status_text).clone();
        let children = &mut chat.children;
        let coalesces = children.len() >= 2
            && last_text.as_ref().is_some_and(|track| {
                child_address(&*children[children.len() - 1]) == track.entry_address
            })
            && Some(child_address(&*children[children.len() - 2])) == last_spacer_address;
        if coalesces {
            let track = last_text.take().expect("checked above");
            *lock(&track.message) = message.to_owned();
            lock(&track.handle).rebuild();
            self.render_handle.request_render();
            return;
        }

        let spacer = Box::new(rpi_tui::components::spacer::Spacer::new(1));
        let spacer_address = child_address(&*spacer);
        children.push(spacer);
        let message_cell = Arc::new(Mutex::new(message.to_owned()));
        let build_cell = Arc::clone(&message_cell);
        let handle = Arc::new(Mutex::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| {
                    let message = build_cell.lock().unwrap_or_else(|e| e.into_inner());
                    theme.fg("dim", &message)
                },
                1,
                0,
            ),
        ));
        let wrapper = Box::new(SharedChild(handle.clone()));
        let entry_address = child_address(&*wrapper);
        children.push(wrapper);
        *lock(&self.last_status_spacer) = Some(spacer_address);
        *lock(&self.last_status_text) = Some(StatusTextTrack {
            entry_address,
            handle,
            message: message_cell,
        });
        self.render_handle.request_render();
    }

    /// `showError` (interactive-mode.ts:3868-3873).
    pub(crate) fn show_error(&self, message: &str) {
        let message = format!("Error: {message}");
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("error", &message),
                1,
                0,
            ),
        ));
        self.render_handle.request_render();
    }

    /// `showWarning` (interactive-mode.ts:3874-3878).
    pub(crate) fn show_warning(&self, message: &str) {
        let message = format!("Warning: {message}");
        self.add_chat_child(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| theme.fg("warning", &message),
                1,
                0,
            ),
        ));
        self.render_handle.request_render();
    }

    /// V18-12 FR-A: keep at most `max` markdown list items and summarize the
    /// rest as `and N more in the changelog`. Notes without list items pass
    /// through unchanged (the changelog link is added by the caller).
    pub(crate) fn truncate_update_note(note: &str, max: usize) -> String {
        let lines: Vec<&str> = note.lines().collect();
        let is_item = |line: &str| {
            let trimmed = line.trim_start();
            trimmed.starts_with("- ")
                || trimmed.starts_with("* ")
                || trimmed.starts_with("+ ")
                || trimmed.split_once('.').is_some_and(|(number, rest)| {
                    !number.is_empty()
                        && number.chars().all(|c| c.is_ascii_digit())
                        && rest.starts_with(' ')
                })
        };
        let item_count = lines.iter().filter(|line| is_item(line)).count();
        if item_count <= max {
            return note.to_owned();
        }
        let mut out: Vec<&str> = Vec::new();
        let mut kept = 0;
        let mut skipping = false;
        for line in &lines {
            if is_item(line) {
                if kept == max {
                    skipping = true;
                    continue;
                }
                kept += 1;
                out.push(line);
            } else if !skipping {
                out.push(line);
            }
        }
        out.push("");
        out.push("");
        let mut text = out.join("\n").trim_end().to_owned();
        text.push_str(&format!(
            "\n\nand {} more in the changelog",
            item_count - max
        ));
        text
    }

    /// `showNewVersionNotification` (interactive-mode.ts:3885-3912): bordered
    /// "Update Available" block with the run-prompt line, an optional
    /// Markdown note, and the changelog link (OSC 8 when the terminal
    /// supports hyperlinks).
    pub(crate) fn show_new_version_notification(
        &self,
        release: &crate::core::version_check::LatestRpiRelease,
    ) {
        let theme = Arc::clone(&lock(&self.theme));
        let note_text = release
            .note
            .as_deref()
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .map(str::to_owned);
        let is_pre_release = crate::core::version_check::is_prerelease_version(&release.version);
        let is_security = note_text
            .as_deref()
            .is_some_and(|note| note.to_ascii_lowercase().contains("security"));
        // V18-12 FR-A: accent for a normal update, warning kept for RC and
        // security notes (never the error surface).
        let emphasis_color = if is_pre_release || is_security {
            "warning"
        } else {
            "accent"
        };
        let emphasis_border = |theme: &Arc<crate::core::themes::Theme>| {
            let theme = Arc::clone(theme);
            Box::new(move |text: &str| theme.fg(emphasis_color, text))
                as rpi_tui::components::text::ColorFn
        };
        // T18 (ADR-0011 §6): the action matches self-update availability —
        // `rpi update --self` when this install can self-update, the
        // download URL when it cannot (binary build without a target
        // triple).
        //
        // V14-19（rpi 自有，R6.4.1）：预发布版本的横幅标注 pre-release，
        // 动作指引同步换 `rpi update --rc`（RC 端点的候选版本只有经
        // `--rc` 才能拉到）；stable 版本文案不变。
        let instruction = if is_pre_release {
            format!("Run {APP_NAME} update --rc")
        } else {
            crate::config::self_update_instruction()
        };
        let action = theme.fg("accent", &instruction);
        let channel = crate::core::version_check::release_channel_label(&release.version);
        let transition = crate::core::version_check::version_transition(VERSION, &release.version);
        let version_line = theme.fg("muted", &format!("{transition} · {channel}")) + "\n" + &action;
        let changelog_url = "https://revpi.dev/changelog";
        let styled_url = theme.fg("accent", changelog_url);
        let changelog_link = if rpi_tui::terminal_image::get_capabilities().hyperlinks {
            rpi_tui::terminal_image::hyperlink(&styled_url, changelog_url)
        } else {
            styled_url
        };
        let changelog_line = theme.fg("muted", "Changelog: ") + &changelog_link;
        let heading =
            crate::core::themes::Theme::bold(&theme.fg(emphasis_color, "Update Available"));
        let note = note_text.map(|note| Self::truncate_update_note(&note, 3));

        self.add_chat_child(Box::new(Spacer::new(1)));
        self.add_chat_child(Box::new(DynamicBorder::new(emphasis_border(&theme))));
        self.add_chat_child(Box::new(Text::new(
            format!("{heading}\n{version_line}"),
            1,
            0,
            None,
        )));
        if let Some(note) = note {
            let muted = {
                let theme = Arc::clone(&theme);
                Box::new(move |text: &str| theme.fg("muted", text))
                    as rpi_tui::components::text::ColorFn
            };
            self.add_chat_child(Box::new(Spacer::new(1)));
            self.add_chat_child(Box::new(Markdown::new(
                note,
                1,
                0,
                Arc::clone(&lock(&self.markdown_theme)),
                Some(DefaultTextStyle {
                    color: Some(muted),
                    ..Default::default()
                }),
                Some(rpi_tui::components::markdown::MarkdownOptions {
                    transform: crate::modes::interactive::components::markdown_transform::create_markdown_transform(
                        "changelog",
                        || false,
                        self.markdown_transformers(),
                    ),
                    ..Default::default()
                }),
            )));
            self.add_chat_child(Box::new(Spacer::new(1)));
        }
        self.add_chat_child(Box::new(Text::new(changelog_line, 1, 0, None)));
        self.add_chat_child(Box::new(DynamicBorder::new(emphasis_border(&theme))));
        self.render_handle.request_render();
    }

    /// `showPackageUpdateNotification` (interactive-mode.ts:4636-4654):
    /// list every outdated package and use the running host's registry
    /// channel in the update command.
    pub(crate) fn show_package_update_notification(
        &self,
        packages: &[String],
        channel: crate::core::version_check::UpdateChannel,
    ) {
        let theme = Arc::clone(&lock(&self.theme));
        let command = match channel {
            crate::core::version_check::UpdateChannel::Stable => {
                format!("{APP_NAME} update --extensions")
            }
            crate::core::version_check::UpdateChannel::PreRelease => {
                format!("{APP_NAME} update --extensions --rc")
            }
        };
        let instruction = theme.fg("muted", "Package updates are available. Run ")
            + &theme.fg("accent", &command);
        let package_lines = packages
            .iter()
            .map(|package| format!("- {package}"))
            .collect::<Vec<_>>()
            .join("\n");
        let heading =
            crate::core::themes::Theme::bold(&theme.fg("warning", "Package Updates Available"));
        let border = || {
            let theme = Arc::clone(&theme);
            Box::new(move |text: &str| theme.fg("warning", text))
                as rpi_tui::components::text::ColorFn
        };

        self.add_chat_child(Box::new(Spacer::new(1)));
        self.add_chat_child(Box::new(DynamicBorder::new(border())));
        self.add_chat_child(Box::new(Text::new(
            format!(
                "{heading}\n{instruction}\n{}\n{package_lines}",
                theme.fg("muted", "Packages:")
            ),
            1,
            0,
            None,
        )));
        self.add_chat_child(Box::new(DynamicBorder::new(border())));
        self.render_handle.request_render();
    }

    /// `updatePendingMessagesDisplay` (interactive-mode.ts:3968-3985):
    /// render the steering/follow-up queues (session queues + the compaction
    /// queue) as dim rows plus the dequeue hint.
    fn update_pending_messages_display(&self) {
        let mut container = lock(&self.pending_messages_container);
        container.clear();
        let (steering, follow_up) = self.get_all_queued_messages();
        if steering.is_empty() && follow_up.is_empty() {
            return;
        }
        container.children.push(Box::new(Spacer::new(1)));
        for message in steering {
            container.children.push(Box::new(TruncatedText::new(
                lock(&self.theme).fg("dim", &format!("Steering: {message}")),
                1,
                0,
            )));
        }
        for message in follow_up {
            container.children.push(Box::new(TruncatedText::new(
                lock(&self.theme).fg("dim", &format!("Follow-up: {message}")),
                1,
                0,
            )));
        }
        let dequeue_hint = key_display_text("app.message.dequeue");
        container.children.push(Box::new(TruncatedText::new(
            lock(&self.theme).fg(
                "dim",
                &format!("↳ {dequeue_hint} to edit all queued messages"),
            ),
            1,
            0,
        )));
    }

    /// `getAllQueuedMessages` (interactive-mode.ts:3936-3947): session
    /// queues plus the compaction queue, split by mode.
    fn get_all_queued_messages(&self) -> (Vec<String>, Vec<String>) {
        let mut steering = self.session().get_steering_messages();
        let mut follow_up = self.session().get_follow_up_messages();
        let compaction_queue = lock(&self.compaction_queue);
        for message in compaction_queue.iter() {
            match message.mode {
                StreamingBehavior::Steer => steering.push(message.text.clone()),
                StreamingBehavior::FollowUp => follow_up.push(message.text.clone()),
            }
        }
        (steering, follow_up)
    }

    /// `clearAllQueues` (interactive-mode.ts:3953-3965): session queues plus
    /// the compaction queue, cleared and returned split by mode.
    fn clear_all_queues(&self) -> (Vec<String>, Vec<String>) {
        let (steering, follow_up) = self.session().clear_queue();
        let mut compaction_queue = lock(&self.compaction_queue);
        let mut compaction_steering = Vec::new();
        let mut compaction_follow_up = Vec::new();
        for message in compaction_queue.drain(..) {
            match message.mode {
                StreamingBehavior::Steer => compaction_steering.push(message.text),
                StreamingBehavior::FollowUp => compaction_follow_up.push(message.text),
            }
        }
        (
            steering.into_iter().chain(compaction_steering).collect(),
            follow_up.into_iter().chain(compaction_follow_up).collect(),
        )
    }

    /// `addCustomEntryToChat` (interactive-mode.ts:3214-3234).
    fn add_custom_entry_to_chat(&self, entry: &SessionEntry) {
        let SessionEntry::Custom(custom_entry) = entry else {
            return;
        };
        // `getEntryRenderer` (custom-entry.ts); no renderer → renders
        // nothing, matching upstream with zero extensions loaded.
        let renderer: crate::modes::interactive::components::custom_entry::EntryRenderer =
            crate::modes::interactive::extension_renderers::host_entry_renderer(
                &self.session(),
                &custom_entry.custom_type,
            )
            .unwrap_or_else(|| Box::new(|_, _, _| None));
        // Hoisted for the same reason as `new_tool_execution_component`
        // above: `CustomEntryComponent::new` runs `rebuild()` → the entry
        // renderer closure synchronously.
        let theme = Arc::clone(&lock(&self.theme));
        // Upstream `new CustomEntryComponent(entry, renderer, this.outputPad)`
        // (interactive-mode.ts:3851 @ 18336987a): the pad is only used by the
        // renderer-throw fallback box, which the Rust `Option`-returning
        // renderer cannot produce — the trait `set_output_pad` override is
        // the structural no-op (custom_entry.rs).
        let mut component = CustomEntryComponent::new(custom_entry.clone(), renderer, theme);
        component.set_expanded(*lock(&self.tool_output_expanded));
        if !component.has_content() {
            return;
        }
        // Insert before the streaming component if present
        // (interactive-mode.ts:3225-3231).
        let mut chat = lock(&self.chat_container);
        if let Some(track) = lock(&self.streaming).as_ref()
            && let Some(index) = chat
                .children
                .iter()
                .position(|child| child_address(&**child) == track.entry_address)
        {
            chat.children.insert(index, Box::new(component));
            return;
        }
        chat.children.push(Box::new(component));
    }

    /// `getMarkdownTransformers` (interactive-mode.ts:1975-1976): the
    /// mermaid transformer first (interactive-mode.ts:447-450), then the
    /// extension-registered width-aware Markdown transform chain, in
    /// extension load order.
    pub(crate) fn markdown_transformers(&self) -> Vec<rpi_ext_host::types::MarkdownTransformerFn> {
        let session = self.session();
        let mermaid =
            crate::modes::interactive::components::mermaid::create_mermaid_markdown_transformer(
                {
                    let session = session.clone();
                    // The mode is read lazily per render call, like upstream's
                    // `getMode: () => settingsManager.getMermaidRenderingMode()`.
                    move || session.settings_manager(|s| s.get_mermaid_rendering_mode())
                },
                // Upstream captures the theme once when the transformer is
                // built (interactive-mode.ts:450); here the transformer is
                // rebuilt per message, so newly added messages follow theme
                // changes (deviation).
                Some(Arc::clone(&lock(&self.theme))),
            );
        let mut transformers = vec![mermaid];
        transformers.extend(session.extension_runner().get_markdown_transformers());
        transformers
    }

    /// `addMessageToChat` (interactive-mode.ts:3236-3338).
    fn add_message_to_chat(&self, message: AgentMessage, populate_history: bool) {
        self.add_message_to_chat_with_metadata(message, populate_history, None);
    }

    fn add_message_to_chat_with_metadata(
        &self,
        message: AgentMessage,
        populate_history: bool,
        metadata: Option<(&str, &str)>,
    ) {
        let markdown_transformers = self.markdown_transformers();
        let message_id = metadata.map(|metadata| metadata.0.to_owned());
        let timestamp = metadata.map(|metadata| metadata.1.to_owned());
        match &message {
            // #9548: prompt/tool state entries are not user-visible chat
            // messages (upstream interactive-mode.ts:3711 `case "system": break`).
            AgentMessage::System(_) => {}
            AgentMessage::BashExecution(bash_execution) => {
                let mut component = BashExecutionComponent::new(
                    bash_execution.command.clone(),
                    self.render_handle.clone(),
                    Arc::clone(&lock(&self.theme)),
                    bash_execution.exclude_from_context.unwrap_or(false),
                    self.output_pad.load(Ordering::Relaxed),
                );
                if !bash_execution.output.is_empty() {
                    component.append_output(&bash_execution.output);
                }
                component.set_complete(
                    bash_execution.exit_code,
                    bash_execution.cancelled,
                    bash_execution.truncated.then(|| TruncationResult {
                        content: String::new(),
                        truncated: true,
                        truncated_by: None,
                        total_lines: 0,
                        total_bytes: 0,
                        output_lines: 0,
                        output_bytes: 0,
                        last_line_partial: false,
                        first_line_exceeds_limit: false,
                        max_lines: 0,
                        max_bytes: 0,
                    }),
                    bash_execution.full_output_path.clone(),
                );
                component.set_full_output_error(bash_execution.full_output_error.clone());
                // `component.setExpanded(this.toolOutputExpanded)`
                // (interactive-mode.ts:4123 @ fb0fe823, #12426): a `!`
                // command re-rendered from history (after compaction,
                // /reload, /resume or /tree) follows the Ctrl+O state like
                // every other tool component instead of coming back
                // collapsed.
                component.set_expanded(*lock(&self.tool_output_expanded));
                self.add_chat_child(Box::new(component));
            }
            AgentMessage::Custom(custom_message) => {
                if custom_message.display {
                    // Hoisted for the same reason as
                    // `new_tool_execution_component` above:
                    // `CustomMessageComponent::new` runs `rebuild()` → the
                    // message renderer closure synchronously.
                    let theme = Arc::clone(&lock(&self.theme));
                    let markdown_theme = Arc::clone(&lock(&self.markdown_theme));
                    let mut component = CustomMessageComponent::new(
                        custom_message.clone(),
                        // `getMessageRenderer` (custom-message.ts:69-85).
                        crate::modes::interactive::extension_renderers::host_message_renderer(
                            &self.session(),
                            &custom_message.custom_type,
                        ),
                        theme,
                        markdown_theme,
                        self.output_pad.load(Ordering::Relaxed),
                    );
                    component.set_markdown_context(
                        markdown_transformers.clone(),
                        message_id.clone(),
                        timestamp.clone(),
                    );
                    component.set_expanded(*lock(&self.tool_output_expanded));
                    self.add_chat_child(Box::new(component));
                }
            }
            AgentMessage::CompactionSummary(compaction_summary) => {
                let spacer = Box::new(rpi_tui::components::spacer::Spacer::new(1));
                self.add_chat_child(spacer);
                let mut component = CompactionSummaryMessageComponent::new(
                    compaction_summary.clone(),
                    Arc::clone(&lock(&self.theme)),
                    Arc::clone(&lock(&self.markdown_theme)),
                    self.output_pad.load(Ordering::Relaxed),
                );
                component.set_markdown_context(
                    markdown_transformers.clone(),
                    message_id.clone(),
                    timestamp.clone(),
                );
                component.set_expanded(*lock(&self.tool_output_expanded));
                self.add_chat_child(Box::new(component));
            }
            AgentMessage::BranchSummary(branch_summary) => {
                let spacer = Box::new(rpi_tui::components::spacer::Spacer::new(1));
                self.add_chat_child(spacer);
                let mut component = BranchSummaryMessageComponent::new(
                    branch_summary.clone(),
                    Arc::clone(&lock(&self.theme)),
                    Arc::clone(&lock(&self.markdown_theme)),
                    self.output_pad.load(Ordering::Relaxed),
                );
                component.set_markdown_context(
                    markdown_transformers.clone(),
                    message_id.clone(),
                    timestamp.clone(),
                );
                component.set_expanded(*lock(&self.tool_output_expanded));
                self.add_chat_child(Box::new(component));
            }
            AgentMessage::User(user_message) => {
                let text_content =
                    rpi_ai::utils::text::content_text_user(&user_message.content, "");
                if text_content.is_empty() {
                    return;
                }
                let mut chat = lock(&self.chat_container);
                if !chat.children.is_empty() {
                    chat.children
                        .push(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
                }
                if let Some(skill_block) =
                    crate::core::agent_session::parse_skill_block(&text_content)
                {
                    // Render the skill block (collapsible), then the user
                    // message separately if present
                    // (interactive-mode.ts:3286-3304).
                    let mut skill_component = SkillInvocationMessageComponent::new(
                        skill_block.clone(),
                        Arc::clone(&lock(&self.theme)),
                        Arc::clone(&lock(&self.markdown_theme)),
                        self.output_pad.load(Ordering::Relaxed),
                    );
                    skill_component.set_markdown_context(
                        markdown_transformers.clone(),
                        message_id.clone(),
                        timestamp.clone(),
                    );
                    skill_component.set_expanded(*lock(&self.tool_output_expanded));
                    chat.children.push(Box::new(skill_component));
                    if let Some(user_message) = &skill_block.user_message {
                        chat.children
                            .push(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
                        let mut component = UserMessageComponent::new(
                            user_message.clone(),
                            Arc::clone(&lock(&self.theme)),
                            Arc::clone(&lock(&self.markdown_theme)),
                            self.output_pad.load(Ordering::Relaxed),
                            markdown_transformers.clone(),
                        );
                        component.set_message_metadata(message_id.clone(), timestamp.clone());
                        chat.children.push(Box::new(component));
                    }
                } else {
                    let mut component = UserMessageComponent::new(
                        text_content.clone(),
                        Arc::clone(&lock(&self.theme)),
                        Arc::clone(&lock(&self.markdown_theme)),
                        self.output_pad.load(Ordering::Relaxed),
                        markdown_transformers.clone(),
                    );
                    component.set_message_metadata(message_id.clone(), timestamp.clone());
                    chat.children.push(Box::new(component));
                }
                drop(chat);
                if populate_history {
                    lock(&self.editor).add_to_history(&text_content);
                }
            }
            AgentMessage::Assistant(assistant) => {
                let mut component =
                    crate::modes::interactive::components::AssistantMessageComponent::new(
                        Some(assistant.clone()),
                        *lock(&self.hide_thinking_block),
                        Arc::clone(&lock(&self.theme)),
                        Arc::clone(&lock(&self.markdown_theme)),
                        lock(&self.hidden_thinking_label).clone(),
                        self.output_pad.load(Ordering::Relaxed),
                        markdown_transformers,
                    );
                component.set_transform_revision_trusted(true);
                component.set_message_metadata(message_id, timestamp);
                self.add_chat_child(Box::new(component));
            }
            AgentMessage::ToolResult(_) => {
                // Tool results are rendered inline with tool calls, handled
                // separately (interactive-mode.ts:3330-3332).
            }
        }
    }

    /// `renderSessionItems` (interactive-mode.ts:3340-3423) over the
    /// compaction-aware entry list.
    fn render_session_entries(
        &self,
        entries: &[crate::core::session_manager::StoredEntry],
        options: RenderOptions,
    ) {
        // `renderer.resetTextSelection()` (interactive-mode.ts:4096 @
        // 83c9e2645, #10567): a transcript rebuild discards the fullscreen
        // selection and multi-click state so stale coordinates cannot
        // highlight unrelated text after a session switch.
        self.ui.reset_text_selection();
        lock(&self.pending_tools).clear();
        let mut rendered_pending_tools: HashMap<String, Arc<Mutex<ToolExecutionComponent>>> =
            HashMap::new();
        // Cache misses are not persisted, unlike successful cache-warming
        // usage. Re-derive them and inject the notice after the assistant
        // messages that paid for them (interactive-mode.ts:3999-4001,
        // 4063-4064); the map is keyed by the paying `MessageEntry.id`.
        let cache_misses = if self
            .session()
            .settings_manager(|settings| settings.get_notices().cache_misses)
        {
            let entries = lock(&self.session().session_manager()).get_entries();
            let price_source = Arc::clone(self.session().model_runtime());
            crate::core::cache_stats::collect_cache_misses(&entries, price_source.as_ref())
        } else {
            HashMap::new()
        };
        if options.update_footer {
            Component::invalidate(&mut *lock(&self.footer));
            self.update_editor_border_color();
        }

        for stored_entry in entries {
            let Some(entry) = stored_entry.known() else {
                continue;
            };
            if matches!(entry, SessionEntry::Custom(_)) {
                self.add_custom_entry_to_chat(entry);
                continue;
            }
            // `isUsageSessionEntry` (interactive-mode.ts:3799, #9668):
            // successful cache-warming usage renders as a transcript notice.
            if let SessionEntry::Usage(usage_entry) = entry {
                if usage_entry.kind == "cache_warm" {
                    self.add_cache_warming_usage(usage_entry);
                }
                continue;
            }
            let messages = session_entry_to_context_messages(entry);
            // Compaction / branch-summary entries with persisted usage get
            // a cost notice right after their summary message
            // (interactive-mode.ts:3727-3731 @ 836aee6d3).
            let summary_cost = match entry {
                SessionEntry::Compaction(compaction) => compaction
                    .usage
                    .as_ref()
                    .map(|usage| (CompactionCostKind::Compaction, usage.clone())),
                SessionEntry::BranchSummary(branch_summary) => branch_summary
                    .usage
                    .as_ref()
                    .map(|usage| (CompactionCostKind::BranchSummary, usage.clone())),
                _ => None,
            };
            let has_messages = !messages.is_empty();
            for message in messages {
                if let AgentMessage::Assistant(assistant) = &message {
                    self.add_message_to_chat_with_metadata(
                        message.clone(),
                        options.populate_history,
                        Some((stored_entry.id(), stored_entry.timestamp())),
                    );
                    // Render tool-call components
                    // (interactive-mode.ts:3367-3401).
                    for content in &assistant.content {
                        if let AssistantContent::ToolCall(tool_call) = content {
                            let handle = self.new_shared_tool_execution_component(
                                &tool_call.name,
                                &tool_call.id,
                                &serde_json::Value::Object(tool_call.arguments.clone()),
                            );
                            self.add_chat_child(Box::new(SharedChild(handle.clone())));
                            if assistant.stop_reason == StopReason::Aborted
                                || assistant.stop_reason == StopReason::Error
                            {
                                let error_message = if assistant.stop_reason == StopReason::Aborted
                                {
                                    let retry_attempt = self.session().retry_attempt();
                                    if retry_attempt > 0 {
                                        format!(
                                            "Aborted after {retry_attempt} retry attempt{}",
                                            if retry_attempt > 1 { "s" } else { "" }
                                        )
                                    } else {
                                        "Operation aborted".to_string()
                                    }
                                } else {
                                    assistant
                                        .error_message
                                        .clone()
                                        .unwrap_or_else(|| "Error".to_string())
                                };
                                lock(&handle).update_result(
                                    ToolResultState {
                                        content: vec![ToolResultContentLoose::text(error_message)],
                                        is_error: true,
                                        details: None,
                                        duration_ms: None,
                                    },
                                    false,
                                );
                            } else {
                                rendered_pending_tools.insert(tool_call.id.clone(), handle);
                            }
                        }
                    }
                    if assistant.stop_reason != StopReason::Aborted
                        && assistant.stop_reason != StopReason::Error
                        && let Some(miss) = cache_misses.get(stored_entry.id())
                    {
                        self.add_cache_miss_notice(miss);
                    }
                } else if let AgentMessage::ToolResult(tool_result) = &message {
                    // Match tool results to pending tool components
                    // (interactive-mode.ts:3406-3412).
                    if let Some(component) =
                        rendered_pending_tools.remove(&tool_result.tool_call_id)
                    {
                        lock(&component)
                            .update_result(tool_result_state_from_message(tool_result), false);
                    }
                } else {
                    self.add_message_to_chat_with_metadata(
                        message.clone(),
                        options.populate_history,
                        Some((stored_entry.id(), stored_entry.timestamp())),
                    );
                }
            }
            if has_messages && let Some((kind, usage)) = summary_cost {
                self.add_compaction_cost_notice(kind, &usage);
            }
        }

        for (tool_call_id, component) in rendered_pending_tools {
            lock(&self.pending_tools).insert(tool_call_id, component);
        }
        self.render_handle.request_render();
    }

    /// `renderInitialMessages` (interactive-mode.ts:3473-3488).
    pub(crate) fn render_initial_messages(&self) {
        let entries = lock(&self.session().session_manager()).build_context_entries();
        self.render_session_entries(
            &entries,
            RenderOptions {
                update_footer: true,
                populate_history: true,
            },
        );
        self.render_project_trust_warning_if_needed();

        // Show compaction info if the session was compacted
        // (interactive-mode.ts:3481-3487).
        let all_entries = lock(&self.session().session_manager()).get_entries();
        let compaction_count = all_entries
            .iter()
            .filter(|entry| matches!(entry.known(), Some(SessionEntry::Compaction(_))))
            .count();
        if compaction_count > 0 {
            self.show_status(&format!(
                "Session compacted {} time{}",
                compaction_count,
                if compaction_count == 1 { "" } else { "s" }
            ));
        }
    }

    /// `renderProjectTrustWarningIfNeeded` (interactive-mode.ts:3490-3508).
    fn render_project_trust_warning_if_needed(&self) {
        let trusted = lock(&self.session().resource_loader()).is_project_trusted();
        if trusted || !has_trust_requiring_project_resources(Path::new(&self.cwd)) {
            return;
        }
        let mut chat = lock(&self.chat_container);
        if !chat.children.is_empty() {
            chat.children
                .push(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        }
        chat.children.push(Box::new(
            crate::modes::interactive::components::ThemedText::new(
                Arc::clone(&self.theme),
                move |theme| {
                    theme.fg(
                        "warning",
                        &format!(
                            "This project is not trusted. Project {} resources and packages are ignored. Use /trust to save a trust decision, then restart rpi.",
                            crate::config::CONFIG_DIR_NAME
                        ),
                    )
                },
                1,
                0,
            ),
        ));
        self.render_handle.request_render();
    }

    /// `resolveThemeName` (theme-controller.ts:87-90): the theme for the
    /// current setting and terminal appearance. Without a setting the system
    /// theme is the default.
    pub(crate) fn resolved_theme_name(&self) -> String {
        let terminal_theme = crate::core::themes::get_terminal_theme();
        crate::core::themes::resolve_theme_setting(self.theme_setting().as_deref(), terminal_theme)
            .unwrap_or_else(|| crate::core::themes::SYSTEM_THEME_NAME.to_string())
    }

    /// `applyTerminalColors` (theme-controller.ts:113-124): record reported
    /// colors — themes use the terminal defaults for tokens set to `""`,
    /// the system theme is generated from all of them, and light/dark
    /// detection uses them. Re-renders only when they changed (including
    /// timeouts).
    pub(crate) fn apply_terminal_colors(&self, reported: rpi_tui::terminal_colors::TerminalColors) {
        let previous = crate::core::themes::get_terminal_colors();
        let first_report = !crate::core::themes::has_terminal_colors();
        let next = rpi_tui::terminal_colors::TerminalColors {
            foreground: reported.foreground.or(previous.foreground),
            background: reported.background.or(previous.background),
            palette: reported.palette.or_else(|| previous.palette.clone()),
        };
        if !first_report && next == previous {
            return;
        }
        crate::core::themes::set_terminal_colors(next);
        self.reapply_for_terminal();
        self.ui.invalidate();
        self.ui.request_render(false);
    }

    /// `reapplyForTerminal` (theme-controller.ts:126-135): re-apply the
    /// setting after the terminal's colors or appearance changed:
    /// regenerate the system theme, or switch the theme of a pair.
    fn reapply_for_terminal(&self) {
        let name = self.resolved_theme_name();
        let active = lock(&self.active_theme_name).clone();
        if (name == crate::core::themes::SYSTEM_THEME_NAME || Some(&name) != active.as_ref())
            && let Ok(theme) = crate::core::themes::load_theme(
                &name,
                Some(crate::core::themes::terminal_color_mode()),
            )
        {
            self.apply_theme(Arc::new(theme));
        }
    }

    /// `queryTerminalColors()` (theme-controller.ts:101-103): submit a
    /// single-pass query with the late-reply hook installed. The caller owns
    /// the returned receiver (first result); late replies always route
    /// through the drain as [`UiCommand::ApplyTerminalColors`].
    pub(crate) fn submit_terminal_color_query(
        self: &Arc<Self>,
    ) -> tokio::sync::oneshot::Receiver<rpi_tui::terminal_colors::TerminalColors> {
        let late_ui = Arc::clone(self);
        self.ui
            .query_terminal_colors(rpi_tui::tui::TerminalColorQueryOptions {
                timeout: rpi_tui::terminal::resolve_terminal_color_timeout_ms(),
                on_late_reply: Some(Box::new(move |colors| {
                    late_ui.push(UiCommand::ApplyTerminalColors(colors));
                    late_ui.render_handle.request_render();
                })),
            })
    }

    /// One retry after an empty/background-less first report (issue #77).
    /// The first query may have been closed by a stale DA1 or timed out on a
    /// slow SSH pty; the retry starts from a clean FIFO and gets a full
    /// SSH-aware deadline. The late-reply hook stays installed, so a delayed
    /// first report still wins if it arrives sooner.
    pub(crate) fn retry_terminal_colors_async(self: &Arc<Self>) {
        let ui = Arc::clone(self);
        commands_selectors::spawn_async(async move {
            // Let a just-arriving DA1/deadline settle before replacing the
            // pending entry; the retry then owns the next replies.
            tokio::time::sleep(Duration::from_millis(50)).await;
            ui.ui.cancel_terminal_color_queries();
            let timeout = rpi_tui::terminal::resolve_terminal_color_timeout_ms();
            let receiver = ui.submit_terminal_color_query();
            let backstop = timeout + Duration::from_millis(TERMINAL_QUERY_BACKSTOP_MARGIN_MS);
            if let Ok(Ok(colors)) = tokio::time::timeout(backstop, receiver).await {
                // Even an empty second report is final: it falls back to the
                // indexed tier exactly once.
                ui.push(UiCommand::ApplyTerminalColors(colors));
                ui.render_handle.request_render();
            }
        });
    }

    /// Fire-and-forget variant used by runtime paths that do not await the
    /// first result (the color-scheme listener, `/settings` changes): the
    /// first result and late replies both route through the drain. Runs off
    /// the driver thread (the replies are pumped by it) via `spawn_async`.
    pub(crate) fn query_terminal_colors_async(self: &Arc<Self>) {
        let receiver = self.submit_terminal_color_query();
        let first_ui = Arc::clone(self);
        commands_selectors::spawn_async(async move {
            // The Tui's own deadline resolves the oneshot; the tokio timeout
            // is a backstop for tests without a pump.
            let backstop = rpi_tui::terminal::resolve_terminal_color_timeout_ms()
                + Duration::from_millis(TERMINAL_QUERY_BACKSTOP_MARGIN_MS);
            if let Ok(Ok(colors)) = tokio::time::timeout(backstop, receiver).await {
                first_ui.push(UiCommand::ApplyTerminalColors(colors));
                first_ui.render_handle.request_render();
            }
        });
    }

    /// `resetExtensionUI` autocomplete slice (interactive-mode.ts:2452-2472,
    /// :2469-2471): extensions re-register their autocomplete sources on the
    /// next session bind / reload, so the outgoing session's descriptors are
    /// dropped and the base provider rebuilt (V17-11 FR-B R4).
    pub(crate) fn reset_extension_autocomplete(&self) {
        lock(&self.autocomplete_providers).clear();
        if let Some(ui) = self.upgrade_self() {
            crate::modes::interactive::autocomplete::setup_autocomplete(&ui);
        }
    }

    /// `flushCompactionQueue({ willRetry: false })` (interactive-mode.ts:2018,
    /// :5671 — V17-11 FR-A R2): both explicit non-retry call sites are
    /// session-tree navigation completions; the queued messages belong to
    /// the navigated turn.
    pub(crate) fn flush_compaction_queue_now(&self) {
        let _ = self.flush_tx.send(FlushSignal {
            generation: self.flush_generation.fetch_add(1, Ordering::Relaxed) + 1,
            will_retry: false,
        });
    }

    /// `rebuildChatFromMessages` (interactive-mode.ts:3524-3527).
    pub(crate) fn rebuild_chat_from_messages(&self) {
        lock(&self.chat_container).clear();
        let entries = lock(&self.session().session_manager()).build_context_entries();
        self.render_session_entries(&entries, RenderOptions::default());
    }

    /// V17-11 FR-C R2 (#71 item 2): rebuild the transcript for a theme hot
    /// reload. Upstream reads colors through the global `theme` Proxy
    /// (theme/theme.ts:727), so a reload repaints everything; the Rust
    /// components bake ANSI codes at construction, so the sanctioned
    /// equivalent (02 §4.5, task §8-5) is a rebuild. A mid-stream rebuild
    /// preserves the current-turn tail (the streaming component and the
    /// tool components rendered after it, which are not in the persisted
    /// entries yet) plus their pending-tool map entries; the rebuild path
    /// is the same one the settings changes use.
    pub(crate) fn rebuild_chat_for_theme_change(&self) {
        let tail = {
            let mut chat = lock(&self.chat_container);
            match lock(&self.streaming).as_ref().and_then(|track| {
                chat.children
                    .iter()
                    .position(|child| child_address(&**child) == track.entry_address)
            }) {
                Some(index) => chat.children.split_off(index),
                None => Vec::new(),
            }
        };
        let pending = lock(&self.pending_tools).clone();
        self.rebuild_chat_from_messages();
        if !pending.is_empty() {
            lock(&self.pending_tools).extend(pending);
        }
        if !tail.is_empty() {
            lock(&self.chat_container).children.extend(tail);
        }
        self.render_handle.request_render();
    }

    /// `updateEditorBorderColor` (interactive-mode.ts:3768-3775).
    /// Swap the active theme instance (theme-controller.ts `applyThemeName`
    /// → `onChanged`): update the shared theme + markdown palette, invalidate
    /// the tree, refresh the editor border and re-render (interactive-mode.ts:
    /// 800-804). Called from the drain / the color-scheme listener — never
    /// concurrently with component callbacks.
    pub(crate) fn apply_theme(&self, theme: Arc<Theme>) {
        // Read the code-block indent before swapping the theme: the session
        // settings lock must not be taken under the theme lock
        // (interactive-mode.ts:1378-1383).
        let code_block_indent = self
            .session()
            .settings_manager(|settings| settings.get_code_block_indent());
        *lock(&self.active_theme_name) = theme.name.clone();
        crate::core::themes::bump_theme_generation();
        *lock(&self.theme) = Arc::clone(&theme);
        *lock(&self.scrollbar_theme) = Arc::clone(&theme);
        let markdown = {
            let current = lock(&self.theme);
            markdown_theme_with_settings(&current, &code_block_indent)
        };
        *lock(&self.markdown_theme) = markdown;
        // V17-11 FR-C R2 (#71 item 2): the transcript and footer bake the
        // previous palette; rebuild the history with the new theme and
        // re-inject the footer's theme snapshot so the whole UI repaints
        // (the lazy global-proxy equivalent, task §8-5).
        self.rebuild_chat_for_theme_change();
        {
            let mut footer = lock(&self.footer);
            footer.set_theme(Arc::clone(&theme));
            Component::invalidate(&mut *footer);
        }
        // Rebuild the pending-messages block from the queue with the new
        // theme (the notice lines bake colors at build time; bf8e4b953).
        self.update_pending_messages_display();
        self.ui.invalidate();
        self.update_editor_border_color();
        // Extension widgets bake theme ANSI codes at mount time; rebuild
        // them from the bridge's archive so they follow the new theme
        // (TE11 FR-E.3).
        if let Some(bridge) = lock(&self.extension_ui_bridge).clone() {
            bridge.retheme_widgets();
        }
        // Interactive components get the new theme JSON so they can repaint
        // on their next frame (R-U3.4, ADR-0024 C1).
        self.component_registry.notify_theme(
            crate::core::themes::theme_json_value(theme.name.as_deref().unwrap_or("dark"))
                .unwrap_or_else(crate::core::themes::default_theme_json),
        );
        self.ui.request_render(false);
    }

    fn update_editor_border_color(&self) {
        let border_color: Arc<dyn Fn(&str) -> String + Send + Sync> = if *lock(&self.is_bash_mode) {
            let theme = Arc::clone(&lock(&self.theme));
            Arc::new(move |text: &str| theme.fg("bashMode", text))
        } else {
            Arc::from(thinking_border_color(
                &lock(&self.theme),
                self.session().thinking_level(),
            ))
        };
        // Share the current color with the embedded working indicator
        // (upstream reads `this.editor.borderColor` live through colorFn).
        *lock(&self.border_color_slot) = Arc::clone(&border_color);
        let editor_color = Arc::clone(&border_color);
        lock(&self.editor).set_border_color(Box::new(move |text: &str| editor_color(text)));
        self.render_handle.request_render();
    }

    /// `updateTerminalTitle` (interactive-mode.ts:818-826).
    fn update_terminal_title(&self) {
        let session_manager_arc = self.session().session_manager();
        let manager = lock(&session_manager_arc);
        let cwd_basename = manager
            .get_cwd()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.cwd.clone());
        let session_name = manager.get_session_name();
        let title = match session_name {
            Some(name) => format!("{APP_TITLE} - {name} - {cwd_basename}"),
            None => format!("{APP_TITLE} - {cwd_basename}"),
        };
        drop(manager);
        self.ui.with_terminal(|terminal| terminal.set_title(&title));
    }

    /// Send the current program status to the terminal (OSC 7501). Called
    /// after every status-relevant event; [`ProgramStatusReporter::report`]
    /// dedups so repeated calls are silent (interactive-mode.ts:550-554,
    /// 1000, 2729, 3412, 6321).
    pub(crate) fn report_program_status(&self) {
        let session_name = {
            let session_manager = self.session().session_manager();
            let manager = lock(&session_manager);
            manager.get_session_name()
        };
        let status = lock(&self.program_status).report(session_name.as_deref());
        if let Some(status) = status {
            self.ui
                .with_terminal(|terminal| terminal.set_program_status(&status));
        }
    }

    /// `programStatus.setBlocked(source, status)` + report: report `blocked`
    /// while a dialog waits for the user; `None` clears the source
    /// (interactive-mode.ts:2729/2742/2810/2823/2854/2866/6321/6334).
    pub(crate) fn set_program_status_blocked(&self, source: &str, status: Option<BlockedStatus>) {
        lock(&self.program_status).set_blocked(source, status);
        self.report_program_status();
    }

    /// Send the OSC 7577 resume report (`this.programResume?.…()`,
    /// interactive-mode.ts:1142/2303/3630/4588/4735 @ fb0fe823). The command
    /// is derived from the live session on every call; a `None` result from
    /// the reporter means nothing changed and nothing is written.
    pub(crate) fn report_program_resume(&self, how: ProgramResumeReport) {
        let command = get_program_resume_command(&self.session(), &self.program_resume_flags);
        let sequence = {
            let mut guard = lock(&self.program_resume);
            let Some(reporter) = guard.as_mut() else {
                return;
            };
            match how {
                ProgramResumeReport::Report => reporter.report(command.as_ref()),
                ProgramResumeReport::IfNone => reporter.report_if_none(command.as_ref()),
                ProgramResumeReport::Again => reporter.report_again(command.as_ref()),
                ProgramResumeReport::Clear => reporter.clear(),
            }
        };
        if let Some(sequence) = sequence {
            self.ui.with_terminal(|terminal| terminal.write(&sequence));
        }
    }

    pub(crate) fn register_extension_overlay(
        &self,
        handle: OverlayHandle,
        blocked: Option<BlockedStatus>,
    ) -> u64 {
        let id = self
            .next_extension_overlay_id
            .fetch_add(1, Ordering::SeqCst);
        let has_blocked = blocked.is_some();
        lock(&self.extension_overlays).insert(id, (handle, has_blocked));
        if let Some(blocked) = blocked {
            self.set_program_status_blocked(&format!("extension-overlay:{id}"), Some(blocked));
        }
        id
    }

    pub(crate) fn close_extension_overlay(&self, id: u64) {
        let Some((handle, has_blocked)) = lock(&self.extension_overlays).remove(&id) else {
            return;
        };
        handle.hide();
        if has_blocked {
            self.set_program_status_blocked(&format!("extension-overlay:{id}"), None);
        }
    }

    /// Close every host selector/dialog frame (session rebind/reload). The
    /// frames belong to the outgoing session; restoring the editor once is
    /// enough, so pop until the stack is empty.
    pub(crate) fn reset_selectors(&self) {
        while !lock(&self.selector_stack).is_empty() {
            self.hide_selector();
        }
    }

    pub(crate) fn reset_extension_overlays(&self) {
        let mut ids = lock(&self.extension_overlays)
            .keys()
            .copied()
            .collect::<Vec<_>>();
        ids.sort_unstable_by(|left, right| right.cmp(left));
        for id in ids {
            self.close_extension_overlay(id);
        }
    }

    pub(crate) fn has_open_extension_dialog(&self) -> bool {
        lock(&self.selector_stack).iter().any(|frame| frame.dialog)
    }

    /// `programStatus.reset()` (interactive-mode.ts:2095): forget the previous
    /// session's run on rebind.
    pub(crate) fn reset_program_status(&self) {
        lock(&self.program_status).reset();
        self.report_program_status();
    }

    /// `ensurePngTranscoder` (interactive-mode.ts:2053-2058 @ a276dabe5,
    /// #10292): register the PNG transcoder on Kitty terminals; the callback
    /// invalidates and re-renders so images that showed a text fallback
    /// repaint. Called from `init` and `apply_runtime_settings`.
    pub(crate) fn ensure_png_transcoder(&self) {
        let ui = self.ui.clone();
        crate::utils::image_convert::ensure_png_transcoder(move || {
            ui.invalidate();
            ui.request_render(false);
        });
    }

    fn model_scope_notice(
        scoped_models: &[crate::core::model_resolver::ScopedModel],
        show_details: bool,
        theme: &Theme,
    ) -> Option<String> {
        if scoped_models.is_empty() || !show_details {
            return None;
        }
        let models = scoped_models
            .iter()
            .map(|scoped| {
                let suffix = match scoped.thinking_level {
                    Some(rpi_agent::types::ThinkingLevel::Minimal) => ":minimal",
                    Some(rpi_agent::types::ThinkingLevel::Low) => ":low",
                    Some(rpi_agent::types::ThinkingLevel::Medium) => ":medium",
                    Some(rpi_agent::types::ThinkingLevel::High) => ":high",
                    Some(rpi_agent::types::ThinkingLevel::Xhigh) => ":xhigh",
                    Some(rpi_agent::types::ThinkingLevel::Max) => ":max",
                    Some(rpi_agent::types::ThinkingLevel::Off) | None => "",
                };
                format!("{}{suffix}", scoped.model.id)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let keys = key_display_text("app.model.cycleForward");
        let hint = if keys.is_empty() {
            String::new()
        } else {
            theme.fg("muted", &format!(" ({keys} to cycle)"))
        };
        Some(theme.fg("dim", &format!("Model scope: {models}{hint}")))
    }

    fn get_model_scope_notice(&self, show_details: bool) -> Option<String> {
        Self::model_scope_notice(
            &self.session().scoped_models(),
            show_details,
            &lock(&self.theme),
        )
    }

    /// `updateAvailableProviderCount` (interactive-mode.ts:4364-4371).
    fn update_available_provider_count(&self) {
        let models = if !self.session().scoped_models().is_empty() {
            self.session()
                .scoped_models()
                .into_iter()
                .map(|scoped| scoped.model)
                .collect::<Vec<_>>()
        } else {
            self.session().model_runtime().get_available_snapshot()
        };
        let unique_providers: HashSet<&str> =
            models.iter().map(|model| model.provider.as_str()).collect();
        self.footer_data
            .set_available_provider_count(unique_providers.len());
    }

    /// `toggleToolOutputExpansion` / `setToolsExpanded`
    /// (interactive-mode.ts:3808-3826).
    fn toggle_tool_output_expansion(&self) {
        let expanded = !*lock(&self.tool_output_expanded);
        self.set_tools_expanded(expanded);
    }

    pub(crate) fn set_tools_expanded(&self, expanded: bool) {
        *lock(&self.tool_output_expanded) = expanded;
        // `const activeHeader = this.customHeader ?? this.builtInHeader`
        // (interactive-mode.ts:4036-4038).
        if let Some(header) = lock(&self.custom_header).as_ref() {
            lock(header).set_expanded(expanded);
        } else if let Some(header) = lock(&self.built_in_header).as_ref() {
            lock(header).set_expanded(expanded);
        }
        // `setToolsExpanded` (interactive-mode.ts:4033-4048): upstream walks
        // the loadedResources + chat containers for `isExpandable` children.
        // Tool components stay in the chat container after execution —
        // `pending_tools` is cleared at `tool_execution_end`/`agent_end` — so
        // the chat walk (not the pending map) is what reaches the displayed
        // components; components without expansion state no-op via the
        // defaulted `Component::set_expanded`.
        for child in lock(&self.loaded_resources_container).children.iter_mut() {
            child.set_expanded(expanded);
        }
        for child in lock(&self.chat_container).children.iter_mut() {
            child.set_expanded(expanded);
        }
        self.render_handle.request_render();
    }

    /// `updateThinkingBlockVisibility` (interactive-mode.ts:4198-4205 @
    /// 9841914, b07e17faa): update every assistant message in the chat
    /// container in place — no clear/rebuild, so streaming tool components
    /// keep their partial output and the component tree identity is
    /// preserved.
    fn update_thinking_block_visibility(&self) {
        let hide = {
            let h = lock(&self.hide_thinking_block);
            *h
        };
        let mut chat = lock(&self.chat_container);
        for child in chat.children.iter_mut() {
            child.set_hide_thinking_block(hide);
        }
        drop(chat);
        self.render_handle.request_render();
    }

    /// `toggleThinkingBlockVisibility` (interactive-mode.ts:4207-4214 @
    /// 9841914, b07e17faa).
    fn toggle_thinking_block_visibility(&self) {
        // Scoped guard (a shadowed `drop` would drop the copy, not the lock).
        let hide = {
            let mut guard = lock(&self.hide_thinking_block);
            *guard = !*guard;
            *guard
        };
        self.session()
            .settings_manager(|settings| settings.set_hide_thinking_block(hide));
        self.update_thinking_block_visibility();
        self.show_status(&format!(
            "Thinking blocks: {}",
            if hide { "hidden" } else { "visible" }
        ));
    }

    /// `handleCtrlC` (interactive-mode.ts:3533-3541).
    fn handle_ctrl_c(&self) {
        let now = now_millis();
        if now - self.last_sigint_time.load(Ordering::Relaxed) < DOUBLE_PRESS_MS {
            let _ = self.shutdown_tx.send(true);
        } else {
            // Deferred: cannot touch the editor from inside its own dispatch.
            self.push(UiCommand::ClearEditor);
            self.last_sigint_time.store(now, Ordering::Relaxed);
        }
    }

    /// `handleCtrlD` (interactive-mode.ts:3543-3546).
    fn handle_ctrl_d(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// `restoreQueuedMessagesToEditor` (interactive-mode.ts:3987-4007):
    /// merges all queues (session steering + follow-up + compaction queue)
    /// into the editor, optionally aborting the run. The abort routes
    /// through `session.abort()` (de2de549b/#9340), not `agent.abort()`, so
    /// the abort-requested flag, retry/compaction/branch-summary aborts and
    /// `waitForIdle` all run.
    fn restore_queued_messages_to_editor(&self, abort: bool) -> usize {
        let (steering, follow_up) = self.clear_all_queues();
        let all_queued: Vec<String> = steering.into_iter().chain(follow_up).collect();
        if all_queued.is_empty() {
            self.update_pending_messages_display();
            if abort {
                let session = self.session();
                // The drain runs on the TUI driver thread (no Tokio runtime);
                // a bare `tokio::spawn` there panics with "there is no
                // reactor running" — route through the `spawn_async`
                // fallback (commands_selectors.rs:296).
                commands_selectors::spawn_async(async move {
                    session.abort().await;
                });
            }
            return 0;
        }
        let queued_text = all_queued.join("\n\n");
        let current_text = lock(&self.editor).get_text();
        let combined = [queued_text, current_text]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        lock(&self.editor).set_text(&combined);
        self.update_pending_messages_display();
        if abort {
            let session = self.session();
            // Same driver-thread context as above — use `spawn_async`, not
            // a bare `tokio::spawn`.
            commands_selectors::spawn_async(async move {
                session.abort().await;
            });
        }
        all_queued.len()
    }

    /// The Escape handler (interactive-mode.ts:2564-2590).
    fn handle_escape(&self) {
        if self.session().is_streaming() {
            self.restore_queued_messages_to_editor(true);
        } else if self.session().is_bash_running() {
            self.session().abort_bash();
        } else if *lock(&self.is_bash_mode) {
            lock(&self.editor).set_text("");
            *lock(&self.is_bash_mode) = false;
            self.update_editor_border_color();
        } else if lock(&self.editor).get_text().trim().is_empty() {
            // Double-escape with an empty editor triggers /tree, /fork, or
            // nothing based on the setting (interactive-mode.ts:2573-2588).
            if self.double_escape_action != DoubleEscapeAction::None {
                let now = now_millis();
                if now - self.last_escape_time.load(Ordering::Relaxed) < DOUBLE_PRESS_MS {
                    match self.double_escape_action {
                        DoubleEscapeAction::Tree => {
                            // `showTreeSelector()` (interactive-mode.ts:2579-2580).
                            let Some(ui) = self.upgrade_self() else {
                                return;
                            };
                            InteractiveUi::show_tree_selector(&ui, None);
                        }
                        DoubleEscapeAction::Fork => {
                            let Some(ui) = self.upgrade_self() else {
                                return;
                            };
                            InteractiveUi::show_user_message_selector(&ui);
                        }
                        DoubleEscapeAction::None => {}
                    }
                    self.last_escape_time.store(0, Ordering::Relaxed);
                } else {
                    self.last_escape_time.store(now, Ordering::Relaxed);
                }
            }
        }
    }

    /// `queueCompactionMessage` (interactive-mode.ts:4008-4014) — S4b
    /// interface shape; the full queue semantics (extension commands
    /// `queueCompactionMessage` (interactive-mode.ts:4008-4014): queue for
    /// after compaction, record history, clear the editor, refresh the
    /// pending display and confirm with a status line.
    fn queue_compaction_message(&self, text: String, mode: StreamingBehavior) {
        lock(&self.editor).add_to_history(&text);
        lock(&self.editor).set_text("");
        lock(&self.compaction_queue).push(CompactionQueuedMessage { text, mode });
        self.update_pending_messages_display();
        self.show_status("Queued message for after compaction");
    }

    /// `setupKeyHandlers` (interactive-mode.ts:2561-2627): installs the
    /// app-level actions (model cycling, selectors, suspend, clipboard).
    fn setup_key_handlers(ui: &Arc<Self>) {
        let mut editor = lock(&ui.editor);

        let escape_ui = Arc::clone(ui);
        editor.on_escape = Some(Box::new(move || {
            // Deferred to the drain: the handler cannot lock the editor it
            // is dispatched from (interactive-mode.ts:2564-2590).
            escape_ui.push(UiCommand::Escape);
        }));

        let ctrl_c_ui = Arc::clone(ui);
        editor.on_action("app.clear", Box::new(move || ctrl_c_ui.handle_ctrl_c()));
        let ctrl_d_ui = Arc::clone(ui);
        editor.on_ctrl_d = Some(Box::new(move || ctrl_d_ui.handle_ctrl_d()));

        // App-level actions (keybindings.md app.* table).
        let suspend_ui = Arc::clone(ui);
        editor.on_action("app.suspend", Box::new(move || suspend_ui.handle_ctrl_z()));
        let thinking_cycle_ui = Arc::clone(ui);
        editor.on_action(
            "app.thinking.cycle",
            Box::new(move || thinking_cycle_ui.cycle_thinking_level()),
        );
        // V16-05 FR-B R1: `shift+tab` cycles the permission mode; the
        // thinking cycle moved to `alt+t` (value migration in
        // `core/keybindings.rs`).
        let mode_cycle_ui = Arc::clone(ui);
        editor.on_action(
            "app.mode.cycle",
            Box::new(move || mode_cycle_ui.cycle_permission_mode()),
        );
        let model_forward_ui = Arc::clone(ui);
        editor.on_action(
            "app.model.cycleForward",
            Box::new(move || {
                model_forward_ui.cycle_model(crate::core::agent_session::CycleDirection::Forward)
            }),
        );
        let model_backward_ui = Arc::clone(ui);
        editor.on_action(
            "app.model.cycleBackward",
            Box::new(move || {
                model_backward_ui.cycle_model(crate::core::agent_session::CycleDirection::Backward)
            }),
        );
        let model_select_ui = Arc::clone(ui);
        editor.on_action(
            "app.model.select",
            Box::new(move || {
                InteractiveUi::show_model_selector(&model_select_ui, None);
            }),
        );
        let external_editor_ui = Arc::clone(ui);
        editor.on_action(
            "app.editor.external",
            Box::new(move || external_editor_ui.handle_open_external_editor()),
        );
        let copy_ui = Arc::clone(ui);
        editor.on_action(
            "app.message.copy",
            Box::new(move || {
                // Deferred to the drain: the prefer-selection fork reads
                // alt-screen selection state under its inner lock, which is
                // held by the input dispatch invoking this action.
                copy_ui.push(UiCommand::CopyMessage {
                    prefer_selection: true,
                });
            }),
        );
        // Alt+Enter follow-up: forwarded to the run loop, which owns the
        // prompt sequencing (handle_follow_up).
        let follow_up_ui = Arc::clone(ui);
        editor.on_action(
            "app.message.followUp",
            Box::new(move || {
                let _ = follow_up_ui
                    .input_tx
                    .send(EditorInput::FollowUp(String::new()));
            }),
        );
        let dequeue_ui = Arc::clone(ui);
        editor.on_action(
            "app.message.dequeue",
            Box::new(move || {
                // Deferred to the drain: restore touches the editor, which is
                // locked during this dispatch.
                dequeue_ui.push(UiCommand::Dequeue);
            }),
        );
        // app.session.* actions have no default bindings (keybindings.md);
        // when user-configured they route through the slash-command chain.
        let tree_ui = Arc::clone(ui);
        editor.on_action(
            "app.session.tree",
            Box::new(move || {
                let _ = tree_ui
                    .input_tx
                    .send(EditorInput::Submit("/tree".to_string()));
            }),
        );
        let fork_ui = Arc::clone(ui);
        editor.on_action(
            "app.session.fork",
            Box::new(move || {
                let _ = fork_ui
                    .input_tx
                    .send(EditorInput::Submit("/fork".to_string()));
            }),
        );
        let resume_ui = Arc::clone(ui);
        editor.on_action(
            "app.session.resume",
            Box::new(move || {
                let _ = resume_ui
                    .input_tx
                    .send(EditorInput::Submit("/resume".to_string()));
            }),
        );
        let new_ui = Arc::clone(ui);
        editor.on_action(
            "app.session.new",
            Box::new(move || {
                let _ = new_ui
                    .input_tx
                    .send(EditorInput::Submit("/new".to_string()));
            }),
        );
        let named_filter_ui = Arc::clone(ui);
        editor.on_action(
            "app.session.toggleNamedFilter",
            Box::new(move || named_filter_ui.handle_toggle_named_filter()),
        );

        let tools_ui = Arc::clone(ui);
        editor.on_action(
            "app.tools.expand",
            Box::new(move || tools_ui.toggle_tool_output_expansion()),
        );
        let thinking_ui = Arc::clone(ui);
        editor.on_action(
            "app.thinking.toggle",
            Box::new(move || thinking_ui.toggle_thinking_block_visibility()),
        );
        let paste_ui = Arc::clone(ui);
        editor.on_action(
            "app.clipboard.pasteImage",
            Box::new(move || {
                // Deferred to the drain (insertion touches the locked editor).
                paste_ui.push(UiCommand::PasteImage);
            }),
        );
        // Ctrl+V also reaches `handle_paste_image` through
        // `CustomEditor::on_paste_image` (custom-editor.ts:37-41), which
        // dispatches on the same `app.clipboard.pasteImage` id.
        let change_ui = Arc::clone(ui);
        editor.set_on_change(Some(Box::new(move |text: &str| {
            let is_bash_mode = text.trim_start().starts_with('!');
            let mut current = lock(&change_ui.is_bash_mode);
            if *current != is_bash_mode {
                *current = is_bash_mode;
                change_ui.push(UiCommand::RefreshEditorBorder);
            }
        })));
    }

    /// `setupEditorSubmitHandler` (interactive-mode.ts:2654-2841): the
    /// dispatch-side half — forward the (already-trimmed, editor-cleared)
    /// text to the run loop, which owns the session calls.
    fn setup_editor_submit_handler(ui: &Arc<Self>) {
        let input_tx = ui.input_tx.clone();
        lock(&ui.editor).set_on_submit(Some(Box::new(move |text: &str| {
            let _ = input_tx.send(EditorInput::Submit(text.to_string()));
        })));
    }
}

/// One loaded-resources diagnostic normalized for the four upstream blocks
/// (V17-11 FR-C R4). The loader keeps skill/prompt/theme diagnostics in
/// separate pipelines (`skill_diagnostics` / `prompt_diagnostics` /
/// `theme_diagnostics`) and extension load errors live on
/// `LoadedExtensions::errors`; this shape carries the category and the
/// collision detail across the `ThemedText` render boundary.
#[derive(Debug, Clone)]
pub(crate) struct LoadedDiagnostic {
    pub(crate) kind: crate::core::skills::DiagnosticKind,
    pub(crate) message: String,
    pub(crate) path: Option<String>,
    pub(crate) collision: Option<crate::core::skills::ResourceCollision>,
}

impl LoadedDiagnostic {
    pub(crate) fn from_resource(diagnostic: crate::core::skills::ResourceDiagnostic) -> Self {
        Self {
            kind: diagnostic.kind,
            message: diagnostic.message,
            path: diagnostic.path.map(|path| path.display().to_string()),
            collision: diagnostic.collision,
        }
    }
}

/// `formatDiagnostics` (interactive-mode.ts:1719-1764): collision diagnostics
/// group by resource name (winner marked with the success glyph, losers with
/// the warning glyph + `(skipped)`), the rest render as `path` + optional
/// message colored by kind (error vs warning).
pub(crate) fn render_loaded_diagnostics(
    theme: &crate::core::themes::Theme,
    entries: &[LoadedDiagnostic],
) -> String {
    use crate::core::skills::DiagnosticKind;

    let mut collisions: Vec<(String, Vec<&LoadedDiagnostic>)> = Vec::new();
    let mut others: Vec<&LoadedDiagnostic> = Vec::new();
    for diagnostic in entries {
        if diagnostic.kind == DiagnosticKind::Collision
            && let Some(collision) = &diagnostic.collision
        {
            match collisions
                .iter_mut()
                .find(|(name, _)| name == &collision.name)
            {
                Some((_, list)) => list.push(diagnostic),
                None => collisions.push((collision.name.clone(), vec![diagnostic])),
            }
        } else {
            others.push(diagnostic);
        }
    }

    let mut lines: Vec<String> = Vec::new();
    for (name, list) in collisions {
        let Some(first) = list
            .first()
            .and_then(|diagnostic| diagnostic.collision.as_ref())
        else {
            continue;
        };
        lines.push(theme.fg("warning", &format!("  \"{name}\" collision:")));
        lines.push(theme.fg(
            "dim",
            &format!(
                "    {} {}",
                theme.fg("success", "✓"),
                first.winner_path.display()
            ),
        ));
        for diagnostic in list {
            if let Some(collision) = &diagnostic.collision {
                lines.push(theme.fg(
                    "dim",
                    &format!(
                        "    {} {} (skipped)",
                        theme.fg("warning", "✗"),
                        collision.loser_path.display()
                    ),
                ));
            }
        }
    }
    for diagnostic in others {
        let color = if diagnostic.kind == DiagnosticKind::Error {
            "error"
        } else {
            "warning"
        };
        match &diagnostic.path {
            Some(path) => {
                lines.push(theme.fg(color, &format!("  {path}")));
                lines.push(theme.fg(color, &format!("    {}", diagnostic.message)));
            }
            None => lines.push(theme.fg(color, &format!("  {}", diagnostic.message))),
        }
    }
    lines.join("\n")
}

/// `buildScopeGroups` + `formatScopeGroups` (interactive-mode.ts:1624-1698):
/// group items into project → user → path (empty groups dropped), splitting
/// `npm:`/`git:` package sources into a `source` sub-group. Returns themed
/// `(color, text)` line pairs for the expandable section body.
pub(crate) fn scope_group_lines(
    items: &[(String, Option<crate::core::skills::SourceInfo>)],
) -> Vec<(String, String)> {
    use crate::core::skills::SourceScope;

    #[derive(Default)]
    struct Group {
        paths: Vec<String>,
        packages: Vec<(String, Vec<String>)>,
    }

    let mut project = Group::default();
    let mut user = Group::default();
    let mut path_group = Group::default();
    for (path, info) in items {
        let source = info
            .as_ref()
            .map(|info| info.source.as_str())
            .unwrap_or("local");
        let scope = info.as_ref().map(|info| info.scope);
        // `getScopeGroup` (interactive-mode.ts:1601-1615): a missing source
        // info defaults to `{ source: "local", scope: "project" }`.
        let group = if source == "cli" || scope == Some(SourceScope::Temporary) {
            &mut path_group
        } else if scope == Some(SourceScope::User) {
            &mut user
        } else if scope == Some(SourceScope::Project) || scope.is_none() {
            &mut project
        } else {
            &mut path_group
        };
        // `isPackageSource` (interactive-mode.ts:1617-1620).
        if source.starts_with("npm:") || source.starts_with("git:") {
            match group.packages.iter_mut().find(|(name, _)| name == source) {
                Some((_, paths)) => paths.push(path.clone()),
                None => group.packages.push((source.to_owned(), vec![path.clone()])),
            }
        } else {
            group.paths.push(path.clone());
        }
    }

    let mut lines: Vec<(String, String)> = Vec::new();
    for (scope, mut group) in [("project", project), ("user", user), ("path", path_group)] {
        if group.paths.is_empty() && group.packages.is_empty() {
            continue;
        }
        lines.push(("accent".to_owned(), format!("  {scope}")));
        group.paths.sort();
        for path in group.paths {
            lines.push(("dim".to_owned(), format!("    {path}")));
        }
        group.packages.sort_by(|left, right| left.0.cmp(&right.0));
        for (source, mut paths) in group.packages {
            lines.push(("mdLink".to_owned(), format!("    {source}")));
            paths.sort();
            for path in paths {
                lines.push(("dim".to_owned(), format!("      {path}")));
            }
        }
    }
    lines
}

/// `isExtensionCommand` (interactive-mode.ts:4771-4779 @ b4afdddf).
fn is_extension_command(runner: &Arc<dyn ExtensionRunner>, text: &str) -> bool {
    if !text.starts_with('/') {
        return false;
    }
    let space_index = text.find(' ');
    let command_name = match space_index {
        Some(index) => &text[1..index],
        None => &text[1..],
    };
    runner.get_command(command_name).is_some()
}

fn compaction_status_reason(reason: CompactionReason) -> CompactionStatusReason {
    match reason {
        CompactionReason::Manual => CompactionStatusReason::Manual,
        CompactionReason::Threshold => CompactionStatusReason::Threshold,
        CompactionReason::Overflow => CompactionStatusReason::Overflow,
    }
}

// =============================================================================
// InteractiveMode — session + run loop
// =============================================================================

/// The interactive mode (interactive-mode.ts:323-920). Owns the runtime and
/// the prompt-sequencing run loop; the component tree lives in
/// [`InteractiveUi`]. The `runtime`/`session`/`ui_state` fields are
/// `pub(crate)` for the command handlers in `commands.rs`.
pub struct InteractiveMode {
    pub(crate) runtime: AgentSessionRuntime,
    ui: TuiHandle,
    pub(crate) session: AgentSession,
    options: InteractiveModeOptions,
    pub(crate) ui_state: Arc<InteractiveUi>,
    input_rx: UnboundedReceiver<EditorInput>,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    flush_rx: watch::Receiver<FlushSignal>,
    driver_stop: Arc<AtomicBool>,
    driver: Option<std::thread::JoinHandle<()>>,
    /// Filled by the driver thread when it panics (KI-28); read by the run
    /// loop after the shutdown watch fires, see `driver.rs`.
    driver_crash: driver::DriverCrashCell,
    /// Theme watcher stop flag + handle (T12-S6; joined in `shutdown`).
    theme_watcher_stop: Arc<AtomicBool>,
    theme_watcher: Option<std::thread::JoinHandle<()>>,
    /// Git branch watcher stop flag + handle (footer-data-provider.ts
    /// `setupGitWatcher`; joined in `shutdown`).
    git_watcher_stop: Arc<AtomicBool>,
    git_watcher: Option<std::thread::JoinHandle<()>>,
    editor_region: SharedComponent,
    /// Agent subscription unsubscribe (interactive-mode.ts:381-382); called
    /// on shutdown, and on session rebind (`rebind_session_ui`).
    unsubscribe: Option<Box<dyn FnOnce() + Send>>,
    is_initialized: bool,
    is_shutting_down: bool,
}

impl InteractiveMode {
    /// Build the mode on the process terminal (interactive-mode.ts:448-495).
    pub fn new(runtime: AgentSessionRuntime, options: InteractiveModeOptions) -> Self {
        Self::with_terminal(
            runtime,
            options,
            Box::new(rpi_tui::terminal::ProcessTerminal::new()),
        )
    }

    /// Build the mode on an injected terminal (test injection point).
    pub fn with_terminal(
        runtime: AgentSessionRuntime,
        options: InteractiveModeOptions,
        terminal: Box<dyn rpi_tui::terminal::Terminal + Send>,
    ) -> Self {
        let session = runtime.session().clone();
        let theme = resolve_theme(&session, options.initial_theme_setting.as_deref());
        let markdown_theme = markdown_theme_with_settings(
            &theme,
            &session.settings_manager(|settings| settings.get_code_block_indent()),
        );
        // Clipboard env override seam (V15-11 FR-A): created before the
        // renderer (the fullscreen copySelection closure captures it) and
        // owned by InteractiveUi afterwards.
        let clipboard_env_override: Arc<Mutex<Option<clipboard::ClipboardEnv>>> =
            Arc::new(Mutex::new(None));
        let clipboard_runner_override: Arc<Mutex<Option<clipboard::ClipboardRunnerOverride>>> =
            Arc::new(Mutex::new(None));
        let agent_dir = runtime.services().agent_dir.clone();
        let show_hardware_cursor =
            session.settings_manager(|settings| settings.get_show_hardware_cursor());
        let clear_on_shrink = session.settings_manager(|settings| settings.get_clear_on_shrink());
        // `setCapabilityOverrides(this.settingsManager.getTerminalCapabilityOverrides())`
        // (interactive-mode.ts:522 @ 9841914, e86823096 / #8665): the JSON
        // `terminal.{hyperlinks,images,trueColor}` settings are injected as
        // programmatic overrides before any renderer queries capabilities.
        rpi_tui::terminal_image::set_capability_overrides(
            session.settings_manager(|settings| settings.get_terminal_capability_overrides()),
        );
        // Shared fullscreen theme handle (tui-renderer.ts:21-40): the
        // search-style and jump-indicator closures capture it; `apply_theme`
        // swaps the inner Arc so every closure follows theme changes.
        let theme_handle: Arc<Mutex<Arc<Theme>>> = Arc::new(Mutex::new(Arc::clone(&theme)));
        // Renderer selection (interactive-mode.ts:343-352, 540-546 @ f074efd92):
        // `tui_mode == Fullscreen` → `TuiAltScreen`; otherwise → `TuiMainScreen`.
        let ui: TuiHandle = if options.tui_mode == TuiMode::Fullscreen {
            // `fullscreenCopyOnSelect` rides the options
            // (tui-renderer.ts:36, interactive-mode.ts:539 @ 9841914,
            // 4e4949299).
            let copy_on_select = session.settings_manager(|s| s.get_fullscreen_copy_on_select());
            let wheel_scroll_lines =
                session.settings_manager(|s| s.get_fullscreen_wheel_scroll_lines());
            let terminal: rpi_tui::tui::SharedTerminal = Arc::new(std::sync::Mutex::new(terminal));
            let alt = rpi_tui::tui_alt_screen::TuiAltScreen::with_shared_terminal(
                Arc::clone(&terminal),
                Some(show_hardware_cursor),
                Some(agent_dir.clone()),
                fullscreen_alt_screen_options(
                    &theme_handle,
                    copy_on_select,
                    wheel_scroll_lines,
                    &terminal,
                    &clipboard_env_override,
                ),
            );
            let handle = TuiHandle::from_alt(alt);
            handle.set_clear_on_shrink(clear_on_shrink);
            handle
        } else {
            let main = TuiMainScreen::with_options(
                terminal,
                Some(show_hardware_cursor),
                Some(agent_dir.clone()),
            );
            main.set_clear_on_shrink(clear_on_shrink);
            TuiHandle::from_main(main)
        };
        let render_handle = ui.render_handle();
        let cwd = session
            .session_manager()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_cwd()
            .to_path_buf();

        let footer_data = Arc::new(FooterDataProvider::new(&cwd));
        let footer = Arc::new(Mutex::new(FooterComponent::new(
            session.clone(),
            Arc::clone(&footer_data),
            Arc::clone(&theme),
        )));
        let editor = Arc::new(Mutex::new(CustomEditor::new(
            ui.clone(),
            editor_theme(&theme),
            EditorOptions {
                padding_x: Some(
                    session
                        .settings_manager(|settings| settings.get_editor_padding_x())
                        .min(128) as usize,
                ),
                autocomplete_max_visible: Some(
                    session
                        .settings_manager(|settings| settings.get_autocomplete_max_visible())
                        .min(20) as usize,
                ),
            },
            // The default editor embeds the working status in its border
            // (`embedWorkingStatus: true`, interactive-mode.ts:561 @ 9841914,
            // 1d9787c11); custom editors keep the standalone row.
            true,
        )));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (flush_tx, flush_rx) = watch::channel(FlushSignal::default());
        let (input_tx, input_rx) = unbounded_channel();

        // The editor region is the focus identity; it lives inside the
        // permanently mounted editor container (interactive-mode.ts:568-569
        // `editorContainer`) so selectors can swap container content.
        let editor_region =
            shared_component_from_boxed(Box::new(CustomEditorRegion::new(editor.clone())));
        let editor_container = Arc::new(Mutex::new(Container::new()));
        lock(&editor_container)
            .children
            .push(Box::new(SharedEntry(editor_region.clone())));
        let editor_container_entry =
            shared_component_from_boxed(Box::new(SharedChild(editor_container.clone())));

        // `widgetContainerAbove` starts with (and always keeps) a leading
        // `Spacer(1)` — upstream `renderWidgetContainer(…, spacerWhenEmpty:
        // true, leadingSpacer: true)` (interactive-mode.ts:2281-2303 @
        // 9841914, introduced by abb1775ff / PR #850). The blank line
        // separates the transcript / status area from the editor's top
        // border — most visibly the embedded `⠋ Working` indicator (#8799,
        // V14-17): without it the streamed output sits flush against the
        // border line. `widgets_below` gets no spacer (upstream passes
        // `false, false`). The spacer is permanent: widget mount/remove
        // ([`ui_bridge`] address book) only ever touches widget children,
        // and `Spacer` renders exactly one empty line.
        let widgets_above = {
            let mut container = Container::new();
            container.add_child(Box::new(Spacer::new(1)));
            Arc::new(Mutex::new(container))
        };

        let package_update_checker: Arc<PackageUpdateChecker> = {
            let cwd = cwd.clone();
            let agent_dir = agent_dir.clone();
            let project_trusted =
                session.settings_manager(|settings| settings.is_project_trusted());
            Arc::new(move |channel| {
                let settings_manager = crate::core::settings_manager::SettingsManager::create(
                    &cwd,
                    Some(&agent_dir),
                    crate::core::settings_manager::SettingsManagerCreateOptions { project_trusted },
                );
                let manager = crate::core::package_manager::DefaultPackageManager::new(
                    cwd.clone(),
                    agent_dir.clone(),
                    settings_manager,
                );
                manager
                    .check_for_available_updates_with_channel(channel)
                    .map(|updates| {
                        updates
                            .into_iter()
                            .map(|update| update.display_name)
                            .collect()
                    })
                    .unwrap_or_default()
            })
        };

        let ui_state = Arc::new(InteractiveUi {
            ui: ui.clone(),
            session: RwLock::new(session.clone()),
            theme: Arc::new(Mutex::new(Arc::clone(&theme))),
            theme_setting_override: Mutex::new(options.initial_theme_setting.clone()),
            active_theme_name: Mutex::new(None),
            markdown_theme: Mutex::new(markdown_theme),
            render_handle,
            event_queue: Arc::new(Mutex::new(VecDeque::new())),
            clipboard_paste_in_flight: Arc::new(AtomicBool::new(false)),
            header_container: Arc::new(Mutex::new(Container::new())),
            loaded_resources_container: Arc::new(Mutex::new(Container::new())),
            chat_container: Arc::new(Mutex::new(Container::new())),
            pending_messages_container: Arc::new(Mutex::new(Container::new())),
            status: Arc::new(Mutex::new(ActiveStatus::Idle)),
            widgets_above,
            widgets_below: Arc::new(Mutex::new(Container::new())),
            editor,
            footer,
            footer_data,
            editor_region: editor_region.clone(),
            editor_container: editor_container.clone(),
            editor_container_entry: editor_container_entry.clone(),
            header_region: Mutex::new(None),
            footer_region: Mutex::new(None),
            custom_header: Mutex::new(None),
            custom_footer: Mutex::new(None),
            clipboard_env_override,
            clipboard_runner_override,
            active_selector: Mutex::new(None),
            selector_stack: Mutex::new(Vec::new()),
            self_arc: Mutex::new(None),
            extension_ui_bridge: Mutex::new(None),
            component_registry: component_registry::ComponentRegistry::new(),
            extension_overlays: Mutex::new(HashMap::new()),
            extension_event_bus: Mutex::new(None),
            next_extension_overlay_id: AtomicU64::new(1),
            changelog_markdown: Mutex::new(None),
            extension_changelog_updates: Mutex::new(Vec::new()),
            built_in_header: Mutex::new(None),
            streaming: Mutex::new(None),
            pending_tools: Mutex::new(HashMap::new()),
            tool_output_expanded: Mutex::new(false),
            hide_thinking_block: Mutex::new(
                session.settings_manager(|settings| settings.get_hide_thinking_block()),
            ),
            output_pad: AtomicUsize::new(
                session.settings_manager(|settings| settings.get_output_pad()) as usize,
            ),
            program_status: Mutex::new(ProgramStatusReporter::new()),
            program_resume: Mutex::new(
                options
                    .program_resume_token
                    .clone()
                    .map(ProgramResumeReporter::new),
            ),
            program_resume_flags: options.program_resume_flags.clone(),
            hidden_thinking_label: Mutex::new("Thinking...".to_string()),
            working_visible: AtomicBool::new(true),
            working_message: Mutex::new(None),
            last_status_spacer: Mutex::new(None),
            last_status_text: Mutex::new(None),
            is_bash_mode: Mutex::new(false),
            // Initial value mirrors the editor's construction-time border
            // color (`editor_theme` → `borderMuted`); `update_editor_border_color`
            // replaces it on init and on every thinking-level/theme change.
            border_color_slot: Arc::new(Mutex::new({
                let theme = Arc::clone(&theme);
                Arc::new(move |text: &str| theme.fg("borderMuted", text))
                    as Arc<dyn Fn(&str) -> String + Send + Sync>
            })),
            bash_component: Mutex::new(None),
            pending_bash_components: Mutex::new(Vec::new()),
            share_runner: Mutex::new(Arc::new(crate::core::share::SystemShareRunner)),
            latest_version_transport: Mutex::new(Arc::new(
                crate::core::version_check::ReqwestLatestVersionTransport,
            )),
            package_update_checker: Mutex::new(package_update_checker),
            share_state: Mutex::new(None),
            last_sigint_time: AtomicU64::new(0),
            last_escape_time: AtomicU64::new(0),
            anthropic_subscription_warning_shown: AtomicBool::new(false),
            startup_notices_shown: AtomicBool::new(false),
            auto_compaction_escape_handler: Mutex::new(None),
            retry_escape_handler: Mutex::new(None),
            show_terminal_progress: session
                .settings_manager(|settings| settings.get_show_terminal_progress()),
            show_images: AtomicBool::new(
                session.settings_manager(|settings| settings.get_show_images()),
            ),
            image_width_cells: AtomicUsize::new(
                session
                    .settings_manager(|settings| settings.get_image_width_cells())
                    .clamp(1, 1024) as usize,
            ),
            double_escape_action: session
                .settings_manager(|settings| settings.get_double_escape_action()),
            cwd: cwd.display().to_string(),
            verbose: options.verbose,
            shutdown_requested: AtomicBool::new(false),
            shutdown_tx,
            flush_tx,
            compaction_queue: Mutex::new(Vec::new()),
            flush_generation: AtomicU64::new(0),
            input_tx,
            skill_commands: Mutex::new(HashMap::new()),
            autocomplete_providers: Mutex::new(Vec::new()),
            main_screen_render_state: Mutex::new(None),
            fullscreen_layout_root: Mutex::new(None),
            fullscreen_transcript_scroll_view: Mutex::new(None),
            agent_dir: Mutex::new(agent_dir),
            scrollbar_theme: theme_handle,
            settings_selector_weak: Mutex::new(None),
            session_selector: Mutex::new(None),
            extension_input_listeners: Mutex::new(Vec::new()),
        });
        *lock(&ui_state.self_arc) = Some(Arc::downgrade(&ui_state));

        InteractiveMode {
            runtime,
            ui,
            session,
            options,
            ui_state,
            input_rx,
            shutdown_rx,
            flush_rx,
            driver_stop: Arc::new(AtomicBool::new(false)),
            driver: None,
            driver_crash: Arc::new(Mutex::new(None)),
            theme_watcher_stop: Arc::new(AtomicBool::new(false)),
            theme_watcher: None,
            git_watcher_stop: Arc::new(AtomicBool::new(false)),
            git_watcher: None,
            editor_region,
            unsubscribe: None,
            is_initialized: false,
            is_shutting_down: false,
        }
    }

    /// The shutdown signal sender (signal-handler registration).
    pub fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.ui_state.shutdown_tx.clone()
    }

    /// `init` (interactive-mode.ts:679-813) — S4b skeleton.
    async fn init(&mut self) {
        if self.is_initialized {
            return;
        }
        self.is_initialized = true;

        // `setUIContext(createExtensionUIContext(), "tui")` (T15 W4): the
        // interactive bridge on the session's extension host. The bridge is
        // also kept on the UI for the theme-replay callback (TE11 FR-E.3).
        //
        // ORDERING (rc.2, upstream parity): upstream binds extensions and
        // the UI context ATOMICALLY (`bindExtensions({ uiContext, mode:
        // "tui" })`, interactive-mode.ts:1818-1821) — every `session_start`
        // handler dispatches with the UI already attached. The rpi T15 W4
        // port split the two (host-level `set_ui` + separate
        // `bind_extensions`) and originally ran `bind_extensions` FIRST:
        // `session_start` then fired with no UI bridge, so extensions that
        // claim UI work at session start (rpi-todo's overlay foreground
        // claim) silently never ran — found in v0.1.5-rc.1 field
        // verification. Attach the bridge BEFORE binding so the dispatch
        // order matches upstream.
        {
            let runner = self.session.extension_runner();
            if let Some(host) = runner
                .as_any()
                .and_then(|any| {
                    any.downcast_ref::<crate::core::extension_host_adapter::ExtensionHostAdapter>()
                })
                .map(|adapter| adapter.host().clone())
            {
                let bridge = Arc::new(ui_bridge::InteractiveUiBridge::new(&self.ui_state));
                *lock(&self.ui_state.extension_ui_bridge) = Some(Arc::clone(&bridge));
                host.set_ui(Some(bridge), rpi_ext_host::types::ExtensionMode::Tui);
                {
                    let ui = Arc::downgrade(&self.ui_state);
                    host.install_answer_channel(Arc::new(move |bus| {
                        answer_channel::install_tui(&bus, ui.clone());
                    }));
                }
                // `bindCommandContext` (agent-session.ts:3338): interactive
                // `ctx.command.*` actions (V17-11 FR-B R2). The actions hold a
                // Weak UI and queue on the input inbox; the run loop owns the
                // actual mutation.
                host.set_command_actions(Some(Arc::new(InteractiveCommandActions::new(
                    &self.ui_state,
                ))));
            }
        }

        // Extension bindings (interactive-mode.ts binds via
        // bindCurrentSessionExtensions). Fires `session_start` — dispatched
        // after the UI attach above. V16-05: the interactive bind carries
        // `ExtensionMode::Interactive` explicitly — the permission-mode
        // gate (`AgentSession::permission_mode`) keys on it.
        self.session
            .bind_extensions(ExtensionBindings {
                mode: Some(crate::core::extensions::ExtensionMode::Interactive),
                on_error: None,
                shutdown: Some({
                    let shutdown_tx = self.ui_state.shutdown_tx.clone();
                    std::sync::Arc::new(move || {
                        let _ = shutdown_tx.send(true);
                    })
                }),
            })
            .await;

        // Extension shortcuts on the default editor
        // (interactive-mode.ts:1827-1841): the editor consults this hook
        // before its own key handling; conflict resolution (reserved keys,
        // last-wins) lives in the host (runner.ts:490-533).
        crate::modes::interactive::extension_shortcuts::install_extension_shortcuts(
            &self.ui_state,
            &self.session,
        );

        // Changelog for display (interactive-mode.ts:1095 →
        // `getChangelogForDisplay` 1462-1487 @ fb0fe823): a fresh install,
        // a version change with new entries, or an unreadable saved version
        // records `lastChangelogVersion`. Resumed/continued sessions
        // (messages present) skip both, matching upstream's early return.
        // Install telemetry (`reportInstallTelemetry`, the
        // `/api/report-install` ping) was removed upstream in v1.7.0
        // (484da3a86) and with it in rpi (V110-02 FR-A, ADR-0051 decision 3).
        let has_messages = self.session.has_messages();
        // The DISPLAY half runs first: it needs the PREVIOUS
        // `lastChangelogVersion`, which the recording half overwrites as its
        // side effect. Version inequality stands in for "new entries" (the
        // embedded CHANGELOG.md gains a section with every release).
        *lock(&self.ui_state.changelog_markdown) = if has_messages {
            None
        } else {
            self.session.settings_manager(|settings| {
                crate::core::changelog::changelog_for_display(
                    settings.get_last_changelog_version().as_deref(),
                    VERSION,
                )
            })
        };
        *lock(&self.ui_state.extension_changelog_updates) =
            self.ui_state.get_extension_changelog_updates(has_messages);
        if !has_messages {
            self.session.settings_manager(|settings| {
                if settings.get_last_changelog_version().as_deref() != Some(VERSION) {
                    settings.set_last_changelog_version(VERSION);
                }
            });
        }

        // Assemble the UI tree (interactive-mode.ts:707-719, 867-897): the
        // header → loaded resources → chat are grouped into a document
        // container; the direct TUI children are:
        // [document, pending_messages, status, widgets_above, editor,
        //  widgets_below, footer].
        let ui_state = Arc::clone(&self.ui_state);
        let add_region = |container: Arc<Mutex<Container>>| {
            shared_component_from_boxed(Box::new(SharedChild(container)))
        };
        let header_region = add_region(ui_state.header_container.clone());
        *lock(&ui_state.header_region) = Some(header_region.clone());
        let pending_messages_region = add_region(ui_state.pending_messages_container.clone());
        let status_region =
            shared_component_from_boxed(Box::new(SharedChild(ui_state.status.clone())));
        let widgets_above_region = add_region(ui_state.widgets_above.clone());
        let widgets_below_region = add_region(ui_state.widgets_below.clone());
        let footer_region =
            shared_component_from_boxed(Box::new(SharedChild(ui_state.footer.clone())));
        *lock(&ui_state.footer_region) = Some(footer_region.clone());

        // Group header + loaded_resources + chat into the document container
        // (interactive-mode.ts:551-554, 867-875).
        let document_container = Arc::new(Mutex::new(Container::new()));
        {
            let mut doc = lock(&document_container);
            doc.children
                .push(Box::new(SharedChild(ui_state.header_container.clone())));
            doc.children.push(Box::new(SharedChild(
                ui_state.loaded_resources_container.clone(),
            )));
            doc.children
                .push(Box::new(SharedChild(ui_state.chat_container.clone())));
        }
        let document_region =
            shared_component_from_boxed(Box::new(SharedChild(document_container)));

        // `mountInteractiveTui` (interactive-mode.ts:888-896): the 7 regions
        // are direct TUI children in both modes.
        self.ui.add_child(document_region.clone());
        self.ui.add_child(pending_messages_region.clone());
        self.ui.add_child(status_region.clone());
        self.ui.add_child(widgets_above_region.clone());
        // The editor container (not the editor region itself) is the mounted
        // child: selectors swap the container's content, so they stay
        // visible when the fullscreen layout root replaces the children.
        self.ui.add_child(ui_state.editor_container_entry.clone());
        self.ui.add_child(widgets_below_region.clone());
        self.ui.add_child(footer_region.clone());
        self.ui.set_focus(Some(self.editor_region.clone()));

        // Fullscreen layout root (interactive-mode.ts:869-887 @ 5446cd754):
        // transcriptScrollView wraps the document container; dock is a VStack
        // of pending/status/widgets/editor/widgets/footer; the layout root is
        // a VStack of [scrollview(grow), dock(auto)].
        // `scrollbarTrackStyle: (text) => theme.fg("scrollbarTrack", text)` /
        // `scrollbarThumbStyle: (text) => theme.fg("scrollbarThumb", text)`
        // (interactive-mode.ts:884-885 @ 9841914, 457ae8c79 — the single
        // bg-styled hook became two fg-styled hooks). The closures capture
        // the shared theme handle so they follow theme changes.
        let scrollbar_theme = Arc::clone(&ui_state.scrollbar_theme);
        let scrollbar_track_theme = Arc::clone(&ui_state.scrollbar_theme);
        let scrollbar_track_style: rpi_tui::components::scroll_view::ScrollbarStyleFn =
            Arc::new(move |text: &str| {
                let theme = lock(&scrollbar_track_theme);
                theme.fg("scrollbarTrack", text)
            });
        let scrollbar_thumb_style: rpi_tui::components::scroll_view::ScrollbarStyleFn =
            Arc::new(move |text: &str| {
                let theme = lock(&scrollbar_theme);
                theme.fg("scrollbarThumb", text)
            });
        let transcript_scroll_view = shared_component_from_boxed(Box::new(
            rpi_tui::components::scroll_view::ScrollView::new(
                document_region,
                rpi_tui::components::scroll_view::ScrollViewOptions {
                    follow: rpi_tui::components::scroll_view::Follow::End,
                    primary: true,
                    overscroll: rpi_tui::components::scroll_view::Overscroll::Chain,
                    scrollbar: self
                        .session
                        .settings_manager(|s| s.get_fullscreen_scrollbar()),
                    scrollbar_track_style: Some(scrollbar_track_style),
                    scrollbar_thumb_style: Some(scrollbar_thumb_style),
                    ..rpi_tui::components::scroll_view::ScrollViewOptions::default()
                },
            ),
        ));
        let dock =
            shared_component_from_boxed(Box::new(rpi_tui::components::v_stack::VStack::new(
                vec![
                    rpi_tui::components::stack::StackChild::Entry(
                        pending_messages_region,
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            min_size: Some(0.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        status_region,
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            min_size: Some(0.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        widgets_above_region,
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            min_size: Some(0.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        ui_state.editor_container_entry.clone(),
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            min_size: Some(3.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        widgets_below_region,
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            min_size: Some(0.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        footer_region,
                        rpi_tui::components::stack::StackEntryOptions {
                            shrink: Some(1.0),
                            // `minSize: 0` (#8919, f53ac1135): a custom
                            // footer that renders zero lines must not
                            // reserve a blank row in fullscreen mode.
                            min_size: Some(0.0),
                            ..Default::default()
                        },
                    ),
                ],
                rpi_tui::components::stack::StackOptions::default(),
            )));
        let fullscreen_layout_root =
            shared_component_from_boxed(Box::new(rpi_tui::components::v_stack::VStack::new(
                vec![
                    rpi_tui::components::stack::StackChild::Entry(
                        transcript_scroll_view.clone(),
                        rpi_tui::components::stack::StackEntryOptions {
                            basis: Some(rpi_tui::layout_node::Basis::Fixed(0.0)),
                            grow: Some(1.0),
                            shrink: Some(1.0),
                            min_size: Some(1.0),
                            ..Default::default()
                        },
                    ),
                    rpi_tui::components::stack::StackChild::Entry(
                        dock,
                        rpi_tui::components::stack::StackEntryOptions {
                            basis: Some(rpi_tui::layout_node::Basis::Auto),
                            grow: Some(0.0),
                            shrink: Some(1.0),
                            min_size: Some(1.0),
                            ..Default::default()
                        },
                    ),
                ],
                rpi_tui::components::stack::StackOptions::default(),
            )));
        *lock(&ui_state.fullscreen_layout_root) = Some(fullscreen_layout_root.clone());
        *lock(&ui_state.fullscreen_transcript_scroll_view) = Some(transcript_scroll_view.clone());

        // Apply layout root if starting in fullscreen mode
        // (interactive-mode.ts:773-775).
        if self.ui.mode() == TuiMode::Fullscreen {
            self.ui.set_layout_root(Some(fullscreen_layout_root));
        }

        InteractiveUi::setup_key_handlers(&ui_state);
        InteractiveUi::setup_editor_submit_handler(&ui_state);
        // Four-source autocomplete (builtin + templates + extensions + skills,
        // interactive-mode.ts:631-647).
        crate::modes::interactive::autocomplete::setup_autocomplete(&ui_state);
        // Kept on the mode so `shutdown` (and session rebinds) can detach
        // (interactive-mode.ts:381-382, 1734-1735).
        self.unsubscribe = Some(ui_state.subscribe_to_agent());

        // Start the UI (interactive-mode.ts:726).
        self.ui.start();
        // `this.programStatus.report()` (interactive-mode.ts:1000): the
        // resting `idle` status reaches the terminal from startup on.
        self.ui_state.report_program_status();
        // `this.programResume?.report()` (interactive-mode.ts:1142 @
        // fb0fe823): a resumed/forked session has a file from the start.
        self.ui_state
            .report_program_resume(ProgramResumeReport::Report);
        // `this.ensurePngTranscoder()` (interactive-mode.ts:1001 @
        // a276dabe5, #10292).
        self.ui_state.ensure_png_transcoder();

        // Theme file watcher (theme.ts:886-957): a polling thread detects
        // custom-theme file changes and queues `UiCommand::ThemeChanged`;
        // the drain reloads and applies (theme.ts:921-932).
        let watcher_stop = Arc::clone(&self.theme_watcher_stop);
        let watcher = crate::modes::interactive::theme_watcher::spawn_theme_watcher(
            self.ui.clone(),
            Arc::clone(&ui_state),
            watcher_stop,
        );
        self.theme_watcher = Some(watcher);

        // Git branch watcher (footer-data-provider.ts:120-124, 307-381): a
        // polling thread tracks `.git/HEAD` and queues
        // `UiCommand::GitBranchChanged`; the drain invalidates the footer.
        // Resolve once up front so the first footer paint shows the branch
        // (upstream resolves lazily on the first `getGitBranch`,
        // footer-data-provider.ts:127-132).
        let initial_branch = crate::modes::interactive::git_branch_watcher::resolve_branch_for_cwd(
            &ui_state.footer_data.cwd(),
        );
        ui_state.footer_data.set_git_branch(initial_branch);
        let git_stop = Arc::clone(&self.git_watcher_stop);
        let git_watcher = crate::modes::interactive::git_branch_watcher::spawn_git_branch_watcher(
            Arc::clone(&ui_state),
            git_stop,
            crate::modes::interactive::git_branch_watcher::GIT_WATCH_POLL_INTERVAL,
        );
        self.git_watcher = Some(git_watcher);

        // Header (interactive-mode.ts:731-791 @ f29ea3deb): `quietStartup:
        // true` hides the header; `"header"` keeps it but suppresses the
        // model-scope notice and loaded-resource details.
        let quiet_startup = self
            .session
            .settings_manager(|settings| settings.get_quiet_startup());
        let show_header = self.options.verbose || !quiet_startup.hides_header();
        let show_details = self.options.verbose || quiet_startup.shows_details();
        if self.ui.mode() != TuiMode::Fullscreen
            && let Some(notice) = self.ui_state.get_model_scope_notice(show_details)
        {
            println!("{notice}");
        }
        let expanded = self.options.verbose || *lock(&ui_state.tool_output_expanded);
        let (header, expandable) =
            build_builtin_header(Arc::clone(&ui_state.theme), VERSION, expanded, show_details);
        let mut header_container = lock(&ui_state.header_container);
        if show_header {
            header_container
                .children
                .push(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        }
        header_container.children.push(header);
        if self.ui.mode() == TuiMode::Fullscreen
            && let Some(notice) = self.ui_state.get_model_scope_notice(show_details)
        {
            let scoped_models = self.session.scoped_models();
            let theme = Arc::clone(&ui_state.theme);
            header_container.children.push(Box::new(
                crate::modes::interactive::components::ThemedText::new(
                    theme,
                    move |theme| {
                        InteractiveUi::model_scope_notice(&scoped_models, show_details, theme)
                            .unwrap_or_else(|| notice.clone())
                    },
                    1,
                    0,
                ),
            ));
            header_container.children.push(Box::new(Spacer::new(1)));
        }
        if show_header {
            header_container
                .children
                .push(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
        }
        *lock(&ui_state.built_in_header) = expandable;
        drop(header_container);
        self.ui.request_render(false);

        // `showLoadedResources({ force: false, showDiagnosticsWhenQuiet: true })`
        // (interactive-mode.ts:1705). Session switching rebinds through
        // `rebind_session_ui` (commands_selectors.rs); the git branch watcher
        // was started above and follows `FooterDataProvider::set_cwd`.
        ui_state.show_loaded_resources();
        ui_state.show_startup_notices_if_needed();
        lock(&ui_state.footer).set_auto_compact_enabled(self.session.auto_compaction_enabled());

        // Render initial messages AFTER showing loaded resources
        // (interactive-mode.ts:1102-1103).
        ui_state.render_initial_messages();
        ui_state.update_available_provider_count();
        ui_state.update_editor_border_color();
        ui_state.update_terminal_title();
    }

    /// Start the upstream package-update probe without blocking the UI.
    /// The result returns through the normal driver-thread event drain.
    fn start_package_update_check(&self) {
        let channel = crate::core::version_check::channel_of_version(VERSION);
        let checker = lock(&self.ui_state.package_update_checker).clone();
        let ui_state = Arc::clone(&self.ui_state);
        tokio::spawn(async move {
            let Ok(packages) = tokio::task::spawn_blocking(move || checker(channel)).await else {
                return;
            };
            ui_state.push(UiCommand::PackageUpdateCheckCompleted { packages, channel });
        });
    }

    /// Run the interactive mode (interactive-mode.ts:832-920): drive the TUI
    /// from a dedicated thread while this loop sequences prompts.
    pub async fn run(&mut self) {
        self.init().await;

        // Start the version check asynchronously (interactive-mode.ts:
        // 842-847): the resolved endpoint (ADR-0002 §8) already applies the
        // skip/offline/disabled gates — `None` means no probe at all.
        let probe_url = self.session.settings_manager(|settings| {
            crate::core::version_check::startup_version_check_url(
                settings.get_version_check_url().as_deref(),
            )
        });
        if let Some(probe_url) = probe_url {
            let ui_state = Arc::clone(&self.ui_state);
            let transport = lock(&self.ui_state.latest_version_transport).clone();
            tokio::spawn(async move {
                if let Some(release) = crate::core::version_check::check_for_new_rpi_release(
                    VERSION,
                    &*transport,
                    Some(&probe_url),
                )
                .await
                {
                    ui_state.push(UiCommand::NewVersionAvailable(release));
                }
            });
        }

        self.start_package_update_check();

        let driver_ui = self.ui.clone();
        let driver_shared = Arc::clone(&self.ui_state);
        let driver_stop = Arc::clone(&self.driver_stop);
        self.driver = Some(driver::spawn_driver(
            driver_ui,
            driver_shared,
            driver_stop,
            Arc::clone(&self.driver_crash),
        ));
        // V19-09 (ADR-0050, Windows): the main loop is up — a confirmation
        // point for the first boot of an applied update.
        #[cfg(windows)]
        crate::core::windows_update::startup::confirm_point(
            crate::core::windows_update::startup::ConfirmPoint::TuiReady,
        );

        // Auto theme (theme-controller.ts:37-45): resolve `light/dark`-style
        // settings against the terminal appearance and follow color scheme
        // changes. Runs after the driver is up so the OSC 11 / DSR queries
        // are answered by `pump`.
        self.init_auto_theme().await;

        // An external SIGTSTP (`kill -TSTP`) suspends as with Ctrl+Z and
        // redraws on `fg` (interactive-mode.ts:1136 @ fb0fe823, #12283):
        // while the TUI owns the terminal the signal is caught, the TUI is
        // stopped (terminal restored) and the process group then stops with
        // the default action; the SIGCONT handler below restarts the TUI.
        #[cfg(unix)]
        {
            let suspend_ui = self.ui.clone();
            self.ui.set_suspend_signal_handler(Some(Arc::new(move || {
                suspend_ui.stop(TuiStopOptions::default());
                rpi_tui::suspend_signal::suspend_process_group();
            })));
        }

        // Resume handler for Ctrl+Z suspend (interactive-mode.ts:3707-3712):
        // restore the TUI when the process group is continued.
        #[cfg(unix)]
        {
            let resume_ui = self.ui.clone();
            let resume_state = Arc::clone(&self.ui_state);
            let mut sigcont = tokio::signal::unix::signal(
                tokio::signal::unix::SignalKind::from_raw(libc::SIGCONT),
            )
            .expect("SIGCONT handler");
            tokio::spawn(async move {
                loop {
                    sigcont.recv().await;
                    resume_ui.start();
                    // A program that ran while rpi was suspended may have
                    // replaced its command (interactive-mode.ts:4735 @
                    // fb0fe823).
                    resume_state.report_program_resume(ProgramResumeReport::Again);
                    resume_state.render_handle.request_render();
                }
            });
        }

        // `void this.maybeWarnAboutAnthropicSubscriptionAuth()`
        // (interactive-mode.ts:1228 @ b4afdddf): fire-and-forget before the
        // initial-message processing (rpi has no crash-notification face to
        // sit after; the startup sequence position is the correspondence).
        {
            let ui = Arc::clone(&self.ui_state);
            commands_selectors::spawn_async(async move {
                ui.maybe_warn_about_anthropic_subscription_auth(None).await;
            });
        }

        // Process initial messages (interactive-mode.ts:889-908).
        if let Some(initial_message) = self.options.initial_message.clone() {
            self.prompt_or_shutdown(
                &initial_message,
                PromptOptions {
                    images: self.options.initial_images.clone(),
                    ..Default::default()
                },
            )
            .await;
        }
        for message in self.options.initial_messages.clone() {
            self.prompt_or_shutdown(&message, PromptOptions::default())
                .await;
        }

        // Check tmux keyboard setup asynchronously
        // (interactive-mode.ts:1180-1185): the probe runs off the main loop
        // and its warning, if any, is appended through the drain.
        {
            let ui = Arc::clone(&self.ui_state);
            commands_selectors::spawn_async(async move {
                let warning = tokio::task::spawn_blocking(|| {
                    tmux_check::check_tmux_keyboard_setup(tmux_check::TMUX_CHECK_TIMEOUT)
                })
                .await
                .unwrap_or(None);
                if let Some(warning) = warning {
                    ui.push(UiCommand::ShowWarning(warning));
                }
            });
        }

        // Show startup warnings (interactive-mode.ts:872-885).
        if let Some(message) = self.options.model_fallback_message.clone() {
            self.ui_state.show_warning(&message);
        }
        self.show_startup_diagnostics();

        // Main interactive loop (interactive-mode.ts:910-919).
        loop {
            match self.next_command().await {
                None => break,
                Some(RunCommand::Submit(text)) => self.handle_submit(text).await,
                Some(RunCommand::FollowUp) => self.handle_follow_up().await,
                Some(RunCommand::ResumeSession(path)) => self.handle_resume_command(&path).await,
                Some(RunCommand::ForkFrom(entry_id)) => self.handle_fork_command(&entry_id).await,
                Some(RunCommand::FlushCompactionQueue) => {
                    let will_retry = self.flush_rx.borrow_and_update().will_retry;
                    self.flush_compaction_queue(will_retry).await
                }
                Some(RunCommand::ExtensionCommand(command)) => {
                    self.handle_extension_session_command(*command).await
                }
            }
        }

        self.shutdown().await;
        if self.driver_crashed() {
            // KI-28: a render panic is a crash even though the session was
            // finalized — Rust's panic exit code, after the terminal restore
            // and the resume hint, instead of a process that waits forever.
            crate::process_exit::exit_fatal(101);
        }
    }

    /// Whether the driver thread panicked (KI-28, `driver.rs`).
    fn driver_crashed(&self) -> bool {
        lock(&self.driver_crash).is_some()
    }

    /// Theme controller init (theme-controller.ts:37-45 and 107-135): bind
    /// the color-scheme listener, enable terminal notifications when the
    /// setting follows the terminal (pair or `system`), apply the resolved
    /// theme (the system theme starts in grayscale via
    /// `markTerminalColorsPending`), then query the terminal's colors; late
    /// replies re-apply through the drain (`ApplyTerminalColors`). The change
    /// listener is registered unconditionally (upstream registers it in the
    /// controller constructor, theme-controller.ts:34) so a `/settings`
    /// switch to an automatic pair at runtime is followed too.
    async fn init_auto_theme(&self) {
        let ui = &self.ui_state.ui;
        self.ui_state.bind_terminal_color_scheme_listener();

        let setting = self.ui_state.theme_setting();
        let is_system =
            self.ui_state.resolved_theme_name() == crate::core::themes::SYSTEM_THEME_NAME;
        let is_pair =
            crate::modes::interactive::theme_watcher::auto_theme_pair(setting.as_deref()).is_some();
        // `setAutoSync(pair || system)` (theme-controller.ts:39-41, 107-111).
        ui.set_terminal_color_scheme_notifications(is_pair || is_system);

        // `markTerminalColorsPending()` + `initTheme(activeThemeName, true)`
        // (theme-controller.ts:42-44): the first system frame is grayscale.
        crate::core::themes::mark_terminal_colors_pending();
        let name = self.ui_state.resolved_theme_name();
        if let Ok(theme) =
            crate::core::themes::load_theme(&name, Some(crate::core::themes::terminal_color_mode()))
        {
            self.ui_state.apply_theme(Arc::new(theme));
        }

        // `applyFromSettings()`'s `queryTerminalColors()`
        // (theme-controller.ts:45) + `waitForTerminalColors()` (50-56): await
        // the first result (or the 100ms timeout) so startup rendering uses
        // the reported colors when the terminal answers; late replies still
        // route through the drain.
        let receiver = self.ui_state.submit_terminal_color_query();
        let backstop = rpi_tui::terminal::resolve_terminal_color_timeout_ms()
            + Duration::from_millis(TERMINAL_QUERY_BACKSTOP_MARGIN_MS);
        match tokio::time::timeout(backstop, receiver).await {
            Ok(Ok(colors)) if !terminal_color_report_needs_retry(&colors) => {
                self.ui_state.apply_terminal_colors(colors);
            }
            _ => {
                // Empty/background-less report or a missing first result:
                // keep the pending/grayscale theme and try once more rather
                // than committing to the no-panel tier for the session.
                self.ui_state.retry_terminal_colors_async();
            }
        }
    }

    /// `startupDiagnostics` rendering (interactive-mode.ts:1075-1093 @
    /// 913bcf339): errors → showError, warnings → showWarning, info →
    /// showStatus — visible at startup, includes settings file paths,
    /// non-blocking.
    fn show_startup_diagnostics(&self) {
        for diagnostic in &self.options.startup_diagnostics {
            match diagnostic.level {
                crate::cli::diagnostics::DiagnosticLevel::Error => {
                    self.ui_state.show_error(&diagnostic.message);
                }
                crate::cli::diagnostics::DiagnosticLevel::Warning => {
                    self.ui_state.show_warning(&diagnostic.message);
                }
                crate::cli::diagnostics::DiagnosticLevel::Info => {
                    self.ui_state.show_status(&diagnostic.message);
                }
            }
        }
    }

    /// Await the next submit / flush / shutdown (upstream `getUserInput`,
    /// interactive-mode.ts:3510-3522 — the editor submit handler resolves
    /// it; here the TUI driver keeps rendering while this waits).
    async fn next_command(&mut self) -> Option<RunCommand> {
        // A shutdown signalled while a prompt was in flight (an initial
        // message in `prompt_or_shutdown`) was consumed there, and a driver
        // crash ends the loop through the same watch (KI-28): both must end
        // the loop on the next call, not on the next change of the watch.
        if *self.shutdown_rx.borrow() || self.driver_crashed() {
            return None;
        }
        tokio::select! {
            biased;
            _ = self.shutdown_rx.changed() => None,
            input = self.input_rx.recv() => {
                let input = input?;
                Some(match input {
                    EditorInput::Submit(text) => RunCommand::Submit(text),
                    // Alt+Enter follow-up (interactive-mode.ts:3727-3757):
                    // the run loop reads the editor text at processing time
                    // (the dispatch cannot lock the editor).
                    EditorInput::FollowUp(_) => RunCommand::FollowUp,
                    // Selector picks routed from the driver-thread callbacks
                    // (interactive-mode.ts:4779-4781, 4589-4602).
                    EditorInput::ResumeSession(path) => RunCommand::ResumeSession(path),
                    EditorInput::ForkFrom(entry_id) => RunCommand::ForkFrom(entry_id),
                    EditorInput::ExtensionCommand(command) => {
                        RunCommand::ExtensionCommand(command)
                    }
                })
            }
            _ = self.flush_rx.changed() => Some(RunCommand::FlushCompactionQueue),
        }
    }

    /// `handleSubmit` — the run-loop half of `setupEditorSubmitHandler`
    /// (interactive-mode.ts:2655-2840): slash-command dispatch, bash mode,
    /// the compaction queue and steer/follow-up are all wired here.
    async fn handle_submit(&mut self, text: String) {
        if text.is_empty() {
            return;
        }

        // First, move any pending bash components to chat
        // (interactive-mode.ts:2831-2832).
        self.ui_state.flush_pending_bash_components();

        // Slash command dispatch (interactive-mode.ts:2660-2787).
        if text.starts_with('/') && self.dispatch_slash_command(&text).await {
            return;
        }
        // Bash command (! for normal, !! for excluded from context)
        // (interactive-mode.ts:2790-2805).
        if text.starts_with('!') {
            let is_excluded = text.starts_with("!!");
            let command = text
                .strip_prefix("!!")
                .or_else(|| text.strip_prefix('!'))
                .unwrap_or("")
                .trim()
                .to_string();
            if !command.is_empty() {
                if self.session.is_bash_running() {
                    self.ui_state.show_warning(
                        "A bash command is already running. Press Esc to cancel it first.",
                    );
                    return;
                }
                lock(&self.ui_state.editor).add_to_history(&text);
                self.ui_state.handle_bash_command(&command, is_excluded);
                *lock(&self.ui_state.is_bash_mode) = false;
                self.ui_state.update_editor_border_color();
                return;
            }
            return;
        }

        lock(&self.ui_state.editor).add_to_history(&text);

        // Queue input during compaction; extension commands execute
        // immediately (interactive-mode.ts:3366-3373, `is_extension_command`
        // is now reachable via the live runner).
        if self.session.is_compacting() {
            if is_extension_command(&self.session.extension_runner(), &text) {
                self.spawn_prompt(text, PromptOptions::default());
                return;
            }
            self.ui_state
                .queue_compaction_message(text, StreamingBehavior::Steer);
            return;
        }

        // If streaming, prompt() with steer behavior; otherwise a normal
        // prompt (interactive-mode.ts:2819-2840).
        let options = if self.session.is_streaming() {
            PromptOptions {
                streaming_behavior: Some(StreamingBehavior::Steer),
                ..Default::default()
            }
        } else {
            PromptOptions::default()
        };
        self.spawn_prompt(text, options);
        self.ui_state.update_pending_messages_display();
        self.ui_state.render_handle.request_render();
    }

    /// `setupEditorSubmitHandler` command dispatch
    /// (interactive-mode.ts:2660-2787): exact and prefix matches; returns
    /// `true` when the input was consumed by a command. Extension commands
    /// (T15), the input event hook and the skill/prompt-template expansion
    /// stay inside `session.prompt` (agent_session.rs), which the fall-through
    /// below reaches.
    async fn dispatch_slash_command(&mut self, text: &str) -> bool {
        let ui = &self.ui_state;
        let rest = &text[1..];
        let (name, args) = match rest.find(' ') {
            Some(index) => (&rest[..index], &rest[index + 1..]),
            None => (rest, ""),
        };
        let handled = match name {
            "settings" => {
                InteractiveUi::show_settings_selector(&self.ui_state);
                Some(())
            }
            "model" => {
                let search_term = if args.is_empty() {
                    None
                } else {
                    Some(args.to_string())
                };
                ui.handle_model_command(search_term.as_deref().unwrap_or(""))
                    .await;
                Some(())
            }
            "thinking" => {
                // `/thinking [level]` (496185f6e): opens the selector or
                // applies an exact level name session-only.
                ui.handle_thinking_command(args);
                Some(())
            }
            "scoped-models" => {
                InteractiveUi::show_models_selector(&self.ui_state).await;
                Some(())
            }
            "export" => {
                // `handleExportCommand(text)` (interactive-mode.ts:3184-3187):
                // the handler parses the full command text, so dispatch must
                // not pre-split it.
                ui.handle_export_command(text);
                Some(())
            }
            "import" => {
                // `handleImportCommand(text)` (interactive-mode.ts:3189-3192).
                self.handle_import_command(text).await;
                Some(())
            }
            "share" => {
                ui.handle_share_command();
                Some(())
            }
            "copy" => {
                ui.handle_copy_command(false);
                Some(())
            }
            "name" => {
                ui.handle_name_command(text);
                Some(())
            }
            "session" => {
                ui.handle_session_command();
                Some(())
            }
            "changelog" => {
                ui.handle_changelog_command();
                Some(())
            }
            "hotkeys" => {
                ui.handle_hotkeys_command();
                Some(())
            }
            "fork" => {
                InteractiveUi::show_user_message_selector(&self.ui_state);
                Some(())
            }
            "clone" => {
                self.handle_clone_command().await;
                Some(())
            }
            "tree" => {
                InteractiveUi::show_tree_selector(&self.ui_state, None);
                Some(())
            }
            "trust" => {
                InteractiveUi::show_trust_selector(&self.ui_state);
                Some(())
            }
            "login" => {
                // `/login` or `/login <ref>` (interactive-mode.ts:2736-2741):
                // a ref goes through `handleLoginCommand` — exact provider
                // match starts the flow directly; otherwise the provider
                // list opens with the ref pre-filled into the search.
                let provider_ref = if args.is_empty() {
                    None
                } else {
                    Some(args.to_string())
                };
                ui.handle_login_command(provider_ref.as_deref()).await;
                Some(())
            }
            "logout" => {
                InteractiveUi::show_logout_selector(&self.ui_state).await;
                Some(())
            }
            "new" => {
                self.handle_new_command().await;
                Some(())
            }
            "compact" => {
                // `const customInstructions = text.startsWith("/compact ")
                // ? text.slice(9).trim() : undefined`
                // (interactive-mode.ts:3266-3270). `/compact` alone passes
                // None; a whitespace-only suffix keeps the upstream empty
                // string.
                let custom_instructions = text.strip_prefix("/compact ").map(str::trim);
                ui.handle_compact_command(custom_instructions).await;
                Some(())
            }
            "resume" => {
                self.handle_resume_command(args).await;
                Some(())
            }
            "reload" => {
                ui.handle_reload_command();
                Some(())
            }
            "quit" => {
                ui.handle_quit_command();
                Some(())
            }
            "debug" => {
                ui.handle_debug_command();
                Some(())
            }
            // Extension commands (incl. the built-in llama.cpp `/llama`)
            // fall through to `session.prompt`'s extension-command path
            // (agent-session.ts:1121-1129) — registered with the real host
            // since T15 W3/W7.
            _ => None,
        };
        handled.is_some()
    }

    /// `handleFollowUp` (interactive-mode.ts:3727-3757): Alt+Enter queues a
    /// follow-up message (waits until the agent finishes); when idle it acts
    /// like a normal submit.
    async fn handle_follow_up(&mut self) {
        let text = lock(&self.ui_state.editor).get_expanded_text();
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        // Queue input during compaction; extension commands execute
        // immediately (interactive-mode.ts:4481-4488).
        if self.session.is_compacting() {
            if is_extension_command(&self.session.extension_runner(), &text) {
                lock(&self.ui_state.editor).set_text("");
                self.spawn_prompt(text, PromptOptions::default());
                return;
            }
            self.ui_state
                .queue_compaction_message(text, StreamingBehavior::FollowUp);
            return;
        }
        if self.session.is_streaming() {
            // streamingBehavior: "followUp" (interactive-mode.ts:3745-3750).
            self.spawn_prompt(
                text,
                PromptOptions {
                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                    ..Default::default()
                },
            );
            self.ui_state.update_pending_messages_display();
            self.ui_state.render_handle.request_render();
        } else {
            // Not streaming: Alt+Enter acts like regular Enter
            // (interactive-mode.ts:3752-3756).
            self.handle_submit(text).await;
        }
    }

    /// Run one prompt off the run loop.
    ///
    /// Upstream runs `session.prompt` from the editor submit callback
    /// (interactive-mode.ts:3319-3340 @ b4afdddf), so its run loop
    /// (`getUserInput` → `prompt`, 1255-1262) never blocks and keeps
    /// dispatching submits while a run is active — a message typed then is
    /// queued as a steer and its `Steering:` row appears immediately. The
    /// port dispatches submits on the run loop, so awaiting the prompt there
    /// held the loop inside `handle_submit` for the whole run: a submit typed
    /// during streaming sat unread in `input_rx` (no steer, no pending row,
    /// nothing visible) until the run ended. Spawning restores the upstream
    /// shape; the shutdown race is the run loop's (`next_command`) plus the
    /// select below.
    fn spawn_prompt(&self, text: String, options: PromptOptions) {
        let session = self.session.clone();
        let ui = Arc::clone(&self.ui_state);
        let mut shutdown_rx = self.shutdown_rx.clone();
        commands_selectors::spawn_async(async move {
            tokio::select! {
                result = session.prompt(&text, options) => {
                    if let Err(error) = result {
                        ui.show_error(&error.raw_message());
                    }
                }
                _ = shutdown_rx.changed() => {}
            }
            // A steer/follow-up queued above is already in the session
            // queue: surface its `Steering:`/`Follow-up:` row now instead of
            // at the end of the run.
            ui.update_pending_messages_display();
            ui.render_handle.request_render();
        });
    }

    /// `session.prompt` bounded by the shutdown signal: the initial messages
    /// and idle submits await the full turn; streaming steers return
    /// immediately from the session (the steer is queued).
    async fn prompt_or_shutdown(&mut self, text: &str, options: PromptOptions) {
        tokio::select! {
            result = self.session.prompt(text, options) => {
                if let Err(error) = result {
                    self.ui_state.show_error(&error.raw_message());
                }
            }
            _ = self.shutdown_rx.changed() => {}
        }
    }

    /// `flushCompactionQueue(options)` (interactive-mode.ts:4781-4858 @ b4afdddf) — the
    /// priority chain: `will_retry` re-queues everything into the retry
    /// turn; otherwise extension commands run immediately, the first
    /// non-extension message becomes the prompt (with its mode), and the
    /// rest are queued by mode. On failure the queue is restored and the
    /// error shown.
    async fn flush_compaction_queue(&mut self, will_retry: bool) {
        let messages: Vec<CompactionQueuedMessage> =
            std::mem::take(&mut *lock(&self.ui_state.compaction_queue));
        if messages.is_empty() {
            return;
        }
        self.ui_state.update_pending_messages_display();

        // The restore helpers are shared by both branches: upstream wraps
        // the whole body in try/catch -> restoreQueue
        // (interactive-mode.ts:4801-4858, :4887-4891).
        let restore_messages = |ui_state: &InteractiveUi, msgs: &[CompactionQueuedMessage]| {
            *lock(&ui_state.compaction_queue) = msgs.to_vec();
            ui_state.update_pending_messages_display();
        };
        let restore_queue = |ui_state: &InteractiveUi, error: &RpiError| {
            ui_state.session().clear_queue();
            restore_messages(ui_state, &messages);
            ui_state.show_error(&format!(
                "Failed to send queued message{}: {}",
                if messages.len() > 1 { "s" } else { "" },
                error.raw_message()
            ));
        };
        let restore_all = |ui_state: &InteractiveUi| {
            ui_state.session().clear_queue();
            restore_messages(ui_state, &messages);
        };

        // When a retry is pending, queue every message for the retry turn
        // instead of flushing them into the aborted run
        // (interactive-mode.ts:4802-4815). A failed send restores the whole
        // queue like the non-retry branch (upstream try/catch).
        if will_retry {
            for message in &messages {
                let result = if is_extension_command(
                    &self.session.extension_runner(),
                    &message.text,
                ) {
                    tokio::select! {
                        biased;
                        _ = self.shutdown_rx.changed() => {
                            restore_messages(&self.ui_state, &messages);
                            return;
                        }
                        result = self.session.prompt(&message.text, PromptOptions::default()) => {
                            result.map(|_| ())
                        }
                    }
                } else if message.mode == StreamingBehavior::FollowUp {
                    tokio::select! {
                        biased;
                        _ = self.shutdown_rx.changed() => {
                            restore_messages(&self.ui_state, &messages);
                            return;
                        }
                        result = self.session.follow_up(
                            &message.text,
                            None,
                            InputSource::Interactive,
                        ) => result.map(|_| ()),
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = self.shutdown_rx.changed() => {
                            restore_messages(&self.ui_state, &messages);
                            return;
                        }
                        result = self.session.steer(
                            &message.text,
                            None,
                            InputSource::Interactive,
                        ) => result.map(|_| ()),
                    }
                };
                if let Err(error) = result {
                    restore_queue(&self.ui_state, &error);
                    return;
                }
            }
            self.ui_state.update_pending_messages_display();
            return;
        }

        // `isExtensionCommand` (interactive-mode.ts:4771-4779): registered
        // extension slash commands execute through the extension path
        // instead of becoming a prompt.
        let first_prompt_index = messages.iter().position(|message| {
            !is_extension_command(&self.session.extension_runner(), &message.text)
        });
        let Some(first_prompt_index) = first_prompt_index else {
            // All extension commands — execute them all.
            for message in messages {
                self.prompt_or_shutdown(&message.text, PromptOptions::default())
                    .await;
            }
            return;
        };

        let pre_commands = &messages[..first_prompt_index];
        let first_prompt = messages[first_prompt_index].clone();
        let rest = &messages[first_prompt_index + 1..];

        // Execute extension commands before the first prompt.
        for message in pre_commands {
            self.prompt_or_shutdown(&message.text, PromptOptions::default())
                .await;
        }

        // The first message becomes the prompt (its mode); failures restore
        // the queue (interactive-mode.ts:4081-4083). The shutdown race has
        // no upstream equivalent (single-threaded JS); the local rule is
        // that a shutdown mid-flush restores the not-yet-sent messages so
        // they are not lost (the mode's shutdown path reports them via the
        // resume hint, and a subsequent `/resume` re-enqueues nothing — the
        // queue simply survives in memory until then).
        // Run the preflight first (upstream calls the async prompt method,
        // which executes synchronously up to its first await), then queue the
        // remaining messages BEFORE awaiting the run. The old code awaited
        // the whole first run, so `rest` landed after it finished and stayed
        // pending until the next user input.
        let first_outcome = tokio::select! {
            // `biased`: an in-flight shutdown wins over a simultaneously
            // ready preflight, so the queue restore below always runs.
            biased;
            _ = self.shutdown_rx.changed() => {
                restore_all(&self.ui_state);
                return;
            }
            result = self.session.begin_prompt(
                &first_prompt.text,
                PromptOptions {
                    streaming_behavior: Some(first_prompt.mode),
                    ..Default::default()
                },
            ) => result,
        };
        let first_run = match first_outcome {
            Err(error) => {
                restore_queue(&self.ui_state, &error);
                return;
            }
            Ok(PromptOutcome::Handled | PromptOutcome::Queued) => None,
            Ok(PromptOutcome::Started(run_messages)) => {
                Some(self.session.run_agent_prompt(run_messages))
            }
        };

        // Queue the remaining messages by mode
        // (interactive-mode.ts:4088-4092).
        for message in rest {
            let queue_future = async {
                if is_extension_command(&self.session.extension_runner(), &message.text) {
                    self.session
                        .prompt(&message.text, PromptOptions::default())
                        .await
                } else if message.mode == StreamingBehavior::FollowUp {
                    self.session
                        .follow_up(&message.text, None, InputSource::Interactive)
                        .await
                        .map(|_| ())
                } else {
                    self.session
                        .steer(&message.text, None, InputSource::Interactive)
                        .await
                        .map(|_| ())
                }
            };
            let result = tokio::select! {
                biased;
                _ = self.shutdown_rx.changed() => {
                    restore_all(&self.ui_state);
                    return;
                }
                result = queue_future => result,
            };
            if let Err(error) = result {
                restore_queue(&self.ui_state, &error);
                return;
            }
        }

        if let Some(run) = first_run {
            let run_result = tokio::select! {
                biased;
                _ = self.shutdown_rx.changed() => {
                    restore_all(&self.ui_state);
                    return;
                }
                result = run => result,
            };
            if let Err(error) = run_result {
                restore_queue(&self.ui_state, &error);
                return;
            }
        }
        self.ui_state.update_pending_messages_display();
        self.ui_state.render_handle.request_render();
    }

    /// Run one queued `ctx.command.*` session-control action (V17-11 FR-B
    /// R2): the interactive-mode versions of upstream's
    /// `ExtensionCommandContextActions` handlers (interactive-mode.ts:
    /// 2000-2030). Session replacement rebinds the UI/host exactly like the
    /// user-facing commands do; `navigateTree` follows the `/tree` selector's
    /// post-navigation path including the explicit non-retry compaction
    /// flush (interactive-mode.ts:2018).
    async fn handle_extension_session_command(&mut self, command: ExtensionSessionCommand) {
        match command {
            ExtensionSessionCommand::NewSession {
                parent_session,
                with_session,
            } => {
                let with_session = crate::core::extension_context::map_with_session(with_session)
                    .map(|callback| Box::new(callback) as _);
                match self
                    .runtime
                    .new_session(parent_session.as_deref(), None, with_session)
                    .await
                {
                    Ok(cancelled) => {
                        if cancelled {
                            return;
                        }
                        self.rebind_session_ui().await;
                        self.ui_state.show_status("✓ New session started");
                    }
                    Err(error) => {
                        self.handle_fatal_runtime_error(
                            "Failed to create session",
                            &error.raw_message(),
                        )
                        .await
                    }
                }
            }
            ExtensionSessionCommand::Fork {
                entry_id,
                position,
                with_session,
            } => {
                let position = match position.as_deref() {
                    Some("at") => crate::core::agent_session_runtime::ForkPosition::At,
                    _ => crate::core::agent_session_runtime::ForkPosition::Before,
                };
                let with_session = crate::core::extension_context::map_with_session(with_session)
                    .map(|callback| Box::new(callback) as _);
                match self.runtime.fork(&entry_id, position, with_session).await {
                    Ok(result) => {
                        if result.cancelled {
                            return;
                        }
                        self.rebind_session_ui().await;
                        lock(&self.ui_state.editor)
                            .set_text(result.selected_text.as_deref().unwrap_or(""));
                        self.ui_state.show_status("Forked to new session");
                    }
                    Err(error) => {
                        self.handle_fatal_runtime_error(
                            "Failed to fork session",
                            &error.raw_message(),
                        )
                        .await
                    }
                }
            }
            ExtensionSessionCommand::NavigateTree { target_id, options } => {
                let navigate = self
                    .session
                    .navigate_tree(
                        &target_id,
                        crate::core::agent_session::NavigateTreeOptions {
                            summarize: options.summarize.unwrap_or(false),
                            custom_instructions: options.custom_instructions,
                            replace_instructions: options.replace_instructions.unwrap_or(false),
                            label: options.label,
                        },
                    )
                    .await;
                match navigate {
                    Ok(result) => {
                        if result.aborted || result.cancelled {
                            return;
                        }
                        lock(&self.ui_state.chat_container).clear();
                        self.ui_state.render_initial_messages();
                        if let Some(editor_text) = result.editor_text
                            && lock(&self.ui_state.editor).get_text().trim().is_empty()
                        {
                            lock(&self.ui_state.editor).set_text(&editor_text);
                        }
                        self.ui_state.show_status("Navigated to selected point");
                        self.ui_state.flush_compaction_queue_now();
                    }
                    Err(error) => self.ui_state.show_error(&error.raw_message()),
                }
            }
            ExtensionSessionCommand::SwitchSession {
                session_path,
                with_session,
            } => {
                let with_session = crate::core::extension_context::map_with_session(with_session)
                    .map(|callback| Box::new(callback) as _);
                self.handle_resume_session_path(&session_path, with_session)
                    .await;
            }
            ExtensionSessionCommand::Reload => self.ui_state.handle_reload_command(),
        }
    }

    /// `switchTuiMode` (interactive-mode.ts:788-837 @ b103937d3): swap the
    /// active renderer while preserving the component tree and focus. Returns
    /// `false` (without side effects) when an overlay is open.
    ///
    /// `restore_progress`: restore the terminal progress indicator if the
    /// session is streaming/compacting (interactive-mode.ts:829-835).
    /// `start_renderer`: start the new renderer + rebind watchers
    /// (interactive-mode.ts:825-828). `false` is used by `stopInteractiveTui`
    /// for the transcript-exit path.
    fn switch_tui_mode(
        &mut self,
        mode: TuiMode,
        restore_progress: bool,
        start_renderer: bool,
    ) -> bool {
        self.ui_state
            .switch_tui_mode(mode, restore_progress, start_renderer)
    }

    /// `stopInteractiveTui` (interactive-mode.ts:779-786 @ ac4ac9eaf): the
    /// fullscreen exit-output logic. `transcript` switches back to regular
    /// first (so the main-screen renderer can paint the full transcript);
    /// `resume-hint` stops the fullscreen renderer with `preserve_screen`
    /// (only emits EXIT_ALT_SCREEN, no transcript).
    fn stop_interactive_tui(
        &mut self,
        exit_output: crate::core::settings_manager::FullscreenExitOutput,
    ) {
        use crate::core::settings_manager::FullscreenExitOutput;
        if self.ui.mode() == TuiMode::Fullscreen && exit_output == FullscreenExitOutput::Transcript
        {
            // Hide all overlays first (interactive-mode.ts:781).
            while self.ui.has_overlay_entries() {
                self.ui.hide_overlay();
            }
            // Switch back to regular, no progress restore, no start.
            self.switch_tui_mode(TuiMode::Regular, false, false);
            self.ui.render_now(false);
        }
        let preserve = self.ui.mode() == TuiMode::Fullscreen;
        self.ui.stop(TuiStopOptions {
            preserve_screen: preserve,
        });
    }

    /// `handleFatalRuntimeError` (interactive-mode.ts:1949-1955): hardcodes
    /// `transcript` exit output (ignores user setting) and exits the process.
    pub(crate) async fn handle_fatal_runtime_error(&mut self, prefix: &str, error: &str) -> ! {
        self.ui_state.show_error(&format!("{prefix}: {error}"));
        // stopThemeWatcher + driver stop happen in shutdown; the fatal path
        // skips the normal shutdown and directly stops the TUI.
        self.driver_stop.store(true, Ordering::Relaxed);
        if let Some(driver) = self.driver.take() {
            let _ = driver.join();
        }
        self.theme_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.theme_watcher.take() {
            let _ = watcher.join();
        }
        self.git_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.git_watcher.take() {
            let _ = watcher.join();
        }
        // The fatal path calls upstream `stop("transcript")`
        // (interactive-mode.ts:1953), whose sequence starts with
        // disposeActiveSelector + clearing the terminal progress indicator +
        // clearStatusIndicator (interactive-mode.ts:6381-6386). Mirror that
        // prefix here (footer/extension-listener disposal has no local
        // equivalent on this path; `shutdown` covers the normal exit).
        self.ui_state.hide_selector();
        let show_progress = self
            .session
            .settings_manager(|settings| settings.get_show_terminal_progress());
        if show_progress {
            self.ui.with_terminal(|t| t.set_progress(false));
        }
        self.ui_state.clear_status_indicator(None);
        if let Some(unsubscribe) = self.unsubscribe.take() {
            unsubscribe();
        }
        self.stop_interactive_tui(fatal_exit_output());
        crate::process_exit::exit_fatal(1);
    }

    /// `shutdown` (interactive-mode.ts:3555-3594, 6380-6398) — S4b version
    /// with T32 fullscreen exit behavior (interactive-mode.ts:779-786).
    async fn shutdown(&mut self) {
        if self.is_shutting_down {
            return;
        }
        self.is_shutting_down = true;

        // ADR-0024 C3 (R-U1.5 / design §3.6): the session is going away —
        // deliver `dispose{sessionShutdown}` to a mounted interactive
        // component up front, while the extension runtime still works. The
        // mode does not wait for the guest (design §3.6 宿主退出不等待组件):
        // the grace timer force-unmounts on its own schedule.
        self.ui_state.reset_extension_overlays();
        self.ui_state
            .component_registry
            .dispose_active(rpi_ext_host::interactive_ui::DisposeReason::SessionShutdown);

        // Stop the driver thread (bounded by DRIVER_PUMP_CAP).
        self.driver_stop.store(true, Ordering::Relaxed);
        if let Some(driver) = self.driver.take() {
            let _ = driver.join();
        }

        // Stop the theme watcher thread (bounded by its poll interval).
        self.theme_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.theme_watcher.take() {
            let _ = watcher.join();
        }

        // Stop the git branch watcher thread (bounded by its poll interval).
        self.git_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.git_watcher.take() {
            let _ = watcher.join();
        }

        // Dispose active selectors, clear progress, clear status, unsubscribe
        // (interactive-mode.ts:6381-6392).
        self.ui_state.hide_selector();
        let show_progress = self
            .session
            .settings_manager(|settings| settings.get_show_terminal_progress());
        if show_progress {
            self.ui.with_terminal(|t| t.set_progress(false));
        }
        self.ui_state.clear_status_indicator(None);

        // Unsubscribe from session events (interactive-mode.ts:1735).
        if let Some(unsubscribe) = self.unsubscribe.take() {
            unsubscribe();
        }

        // The user ended rpi, so the terminal must not bring it back
        // (interactive-mode.ts:4588 @ fb0fe823). Signal shutdowns (SIGTERM,
        // SIGHUP, console close, Ctrl+Break) keep the command: that is when
        // the terminal needs it (program-resume-reporter.ts:19-20).
        if !crate::core::console_signals::signal_shutdown_requested() {
            self.ui_state
                .report_program_resume(ProgramResumeReport::Clear);
        }

        // Drain in-flight replies before stop clears the event channel
        // (interactive-mode.ts:3572-3583 `terminal.drainInput(1000)`): a late
        // DA1 / Kitty release left in the pty must not be re-read by the
        // next process (issue #77). The driver is already joined, so the
        // blocking form can take the terminal lock safely.
        self.ui
            .with_terminal(|terminal| terminal.drain_input_blocking(Some(1000), Some(50)));

        // T32: stopInteractiveTui applies the fullscreen exit-output logic
        // (interactive-mode.ts:6393-6396, 779-786 @ ac4ac9eaf). A driver
        // crash (KI-28) skips it: the panic hook already restored the
        // terminal (the fixed sequence when the renderer lock was held), and
        // the transcript exit would render the component that panicked again.
        let driver_crash = lock(&self.driver_crash).clone();
        if driver_crash.is_some() {
            self.ui.stop(TuiStopOptions::default());
        } else {
            let exit_output = self
                .session
                .settings_manager(|s| s.get_fullscreen_exit_output());
            self.stop_interactive_tui(exit_output);
        }

        self.runtime.dispose().await;
        // `dispose()` only starts killing a running `!` command, which on
        // Windows loses the race with exit; after the last await, so it also
        // catches a shell spawned after the abort (#11889).
        self.session.kill_tracked_shell_children();
        crate::core::console_signals::mark_console_shutdown_complete();

        if let Some(crash) = driver_crash {
            // The panic hook's stderr line is above; the report with its
            // backtrace goes to the crash log, and one line points at it.
            let report = rpi_tui::recovery::take_last_panic_report();
            match driver::write_crash_log(
                &crate::config::get_agent_dir(),
                VERSION,
                &crash,
                report.as_deref().unwrap_or(&crash.message),
            ) {
                Ok(path) => eprintln!(
                    "{APP_NAME}: the TUI render thread panicked ({}); the session was saved. Diagnostics: {}",
                    crash.message,
                    path.display()
                ),
                Err(error) => eprintln!(
                    "{APP_NAME}: the TUI render thread panicked ({}); the crash log could not be written ({error}).",
                    crash.message
                ),
            }
        }

        if let Some(resume_command) = format_resume_command(&self.session) {
            // Own line so the command can be selected with a triple-click
            // (#12237, interactive-mode.ts:4593-4597 @ fb0fe823).
            println!(
                "{}\n{resume_command}",
                lock(&self.ui_state.theme).fg("dim", "To resume this session:")
            );
        }
    }
}

/// The exit output used by the fatal path (`handleFatalRuntimeError`,
/// interactive-mode.ts:1949-1955 `this.stop("transcript")` @ ac4ac9eaf):
/// always `Transcript`, regardless of the user's `fullscreenExitOutput`
/// setting — the main-screen renderer must repaint the full transcript so
/// the fatal error stays visible after the process exits.
fn fatal_exit_output() -> crate::core::settings_manager::FullscreenExitOutput {
    crate::core::settings_manager::FullscreenExitOutput::Transcript
}

#[derive(Debug)]
enum RunCommand {
    Submit(String),
    FollowUp,
    ResumeSession(String),
    ForkFrom(String),
    FlushCompactionQueue,
    ExtensionCommand(Box<ExtensionSessionCommand>),
}

/// `ExtensionCommandContextActions` implementation for interactive mode
/// (V17-11 FR-B R2). The upstream handlers run the session mutation inline
/// (interactive-mode.ts:2000-2030); the rpi form queues an
/// [`ExtensionSessionCommand`] on the input inbox so the run loop — not the
/// extension command handler, which may run inside a session dispatch — owns
/// the mutation. The trait's `cancelled` return is `false` (accepted): the
/// action completes asynchronously on the run loop and reports through the
/// usual status/error surfaces (a documented form difference; the previous
/// behavior was a silent no-op).
pub(crate) struct InteractiveCommandActions {
    ui: Weak<InteractiveUi>,
}

impl InteractiveCommandActions {
    pub(crate) fn new(ui: &Arc<InteractiveUi>) -> Self {
        Self {
            ui: Arc::downgrade(ui),
        }
    }

    fn queue(&self, command: ExtensionSessionCommand) {
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui
                .input_tx
                .send(EditorInput::ExtensionCommand(Box::new(command)));
        }
    }
}

#[async_trait::async_trait]
impl rpi_ext_host::api::CommandContextActions for InteractiveCommandActions {
    async fn wait_for_idle(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.session().wait_for_idle().await;
        }
    }

    async fn new_session(
        &self,
        parent_session: Option<String>,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    ) -> bool {
        self.queue(ExtensionSessionCommand::NewSession {
            parent_session,
            with_session,
        });
        false
    }

    async fn fork(
        &self,
        entry_id: &str,
        position: Option<String>,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    ) -> bool {
        self.queue(ExtensionSessionCommand::Fork {
            entry_id: entry_id.to_owned(),
            position,
            with_session,
        });
        false
    }

    async fn navigate_tree(
        &self,
        target_id: &str,
        options: rpi_ext_host::api::NavigateTreeOptions,
    ) -> bool {
        self.queue(ExtensionSessionCommand::NavigateTree {
            target_id: target_id.to_owned(),
            options,
        });
        false
    }

    async fn switch_session(
        &self,
        session_path: &str,
        with_session: Option<rpi_ext_host::api::WithSessionFn>,
    ) -> bool {
        self.queue(ExtensionSessionCommand::SwitchSession {
            session_path: session_path.to_owned(),
            with_session,
        });
        false
    }

    async fn reload(&self) {
        self.queue(ExtensionSessionCommand::Reload);
    }
}

#[cfg(test)]
mod tests {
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
        use rpi_tui::tui::{
            TuiMouseButton, TuiMouseEvent, TuiMouseEventType, TuiMouseHandlerResult,
        };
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
                AgentSessionEvent::Compaction(Box::new(
                    CompactionEvent::SummarizationRetryScheduled {
                        attempt: 1,
                        max_attempts: 3,
                        delay_ms: 500,
                        error_message: String::new(),
                    },
                )),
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
                AgentSessionEvent::Compaction(Box::new(
                    CompactionEvent::SummarizationRetryFinished,
                )),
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
                crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(
                    &ui,
                )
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
                crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(
                    &ui,
                )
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
                crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(
                    &ui,
                )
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
                crate::modes::interactive::interactive_mode::commands_selectors::ask_branch_summary(
                    &ui,
                )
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
    async fn loaded_resources_harness(
        verbose: bool,
    ) -> (InteractiveMode, Arc<TestTerminal>, TempDir) {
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
            rendered
                .contains("OpenAI dropped 1 reasoning item: prefix_mismatch (details in session)"),
            "rendered: {rendered}"
        );

        // Persist the first response as the branch's previous assistant
        // message (message_end reaches the UI before persistence).
        {
            let manager = session.session_manager();
            let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            let mut persisted =
                assistant_message_raw(vec![text_content("answer")], StopReason::Stop);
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
        let (mode, terminal, session) =
            mode_harness_with_model_runtime(runtime, model.clone()).await;
        (mode, terminal, session, model)
    }

    /// OAuth credential: the warning renders on the model switch and is not
    /// repeated for the next switch in the same session.
    #[tokio::test]
    async fn anthropic_subscription_warning_renders_once_for_oauth() {
        let (mode, _terminal, _session, model) =
            anthropic_auth_fixture(Some(oauth_credential())).await;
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
        let (mode, _terminal, _session, model) =
            anthropic_auth_fixture(Some(oauth_credential())).await;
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
        crate::core::themes::set_terminal_colors(
            rpi_tui::terminal_colors::TerminalColors::default(),
        );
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
        *lock(&ui.clipboard_env_override) =
            Some(crate::modes::interactive::clipboard::ClipboardEnv {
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
            rendered
                .contains("Warning: tmux extended-keys is off. Modified Enter keys may not work."),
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

        let provider =
            crate::modes::interactive::autocomplete::create_base_autocomplete_provider(ui);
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
    async fn mode_harness_switchable() -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir)
    {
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
    async fn mode_harness_file_backed()
    -> (InteractiveMode, Arc<TestTerminal>, AgentSession, TempDir) {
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
            InteractiveUi::model_scope_notice(&scoped, false, &lock(&mode.ui_state.theme))
                .is_none()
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
        let (mode_with_token, terminal, session, _tmp) =
            mode_harness_file_backed_with(options).await;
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
}
