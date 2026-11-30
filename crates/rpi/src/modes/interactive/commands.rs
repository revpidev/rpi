//! T12-S5b slash command handlers (data/display class) — ports of the
//! `handle*Command` methods of
//! `packages/coding-agent/src/modes/interactive/interactive-mode.ts` @ pi
//! 0.82.1 (2efa728).
//!
//! The data/display command family runs on the run loop / drain thread and
//! renders into the chat container (lock contract: command handlers may lock
//! components freely — unlike component callbacks). The handlers that need
//! the runtime (import / session replacement) live on [`InteractiveMode`];
//! the rest extend [`InteractiveUi`].
//!
//! Intentional differences (vs upstream):
//! - Clipboard (`handle_copy_command`): the write chain lives in
//!   [`crate::modes::interactive::clipboard`] — platform commands, WSL
//!   interop and the #9618/#9688 OSC 52 gating, with the native helper
//!   excluded per D-104 (see that module's header). Both clipboard doors
//!   (`/copy` and the fullscreen `copySelection` injection) share it, so
//!   they produce identical bytes and the same verified outcome.
//! - Export (`handle_export_command`): the JSONL branch uses the local
//!   `AgentSession::export_to_jsonl`; the HTML branch uses
//!   `AgentSession::export_to_html` (T14 W5; no `renderedTools`
//!   pre-rendering — export_html.rs header).
//! - Share (`handle_share_command`): gh calls go through the injectable
//!   `ShareRunner` (core/share.rs); the cancellable loader's abort and the
//!   gist worker's completion settle in the drain (`UiCommand::ShareAbort` /
//!   `ShareCompleted`) instead of upstream's inline promise continuation
//!   (component lock contract).
//! - Import (`handle_import_command`): the confirmation prompt
//!   (interactive-mode.ts:6574-6579) and the missing-session-cwd
//!   prompt/recovery (interactive-mode.ts:6590-6608)
//!   run through the built-in selector dialogs (V17-08 #63);
//!   `MissingSessionCwdError` is a typed `RpiError` variant so the import
//!   can retry with the fallback cwd instead of taking the fatal path.
//! - Changelog (`handle_changelog_command`): the embedded CHANGELOG.md asset
//!   (`core/changelog.rs`, compile-time `include_str!`) replaces upstream's
//!   package-adjacent file; the display half of `getChangelogForDisplay`
//!   runs at init (the recording/telemetry side lives in
//!   `prepare_install_report`, D-046); `normalizeChangelogLinks` is not
//!   ported (the asset carries no relative links).
//! - Hotkeys (`handle_hotkeys_command`): the `**Extensions**` section reads
//!   the live host shortcuts (V17-08 #63; `getShortcuts`,
//!   interactive-mode.ts:6901-6916) with `description ?? extensionPath` and
//!   capitalized key text; an empty set renders no section.
//! - Debug (`handle_debug_command`): the full-render section uses
//!   [`rpi_tui::tui_handle::TuiHandle::render`] (V17-08 #63; the main-screen
//!   render is the interactive `ui.render(width)` equivalent), so the log
//!   carries the real `Total lines` count and the visible-width line
//!   section.
//! - Session (`handle_session_command`): the cache-waste "Cache Re-billed"
//!   line comes from `core::cache_stats` (V17-07, #57); it stays distinct
//!   from the cache-warming "Cache miss penalty" economics line.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rpi_agent::session::SessionEntry;
use rpi_tui::components::markdown::Markdown;
use rpi_tui::components::spacer::Spacer;
use rpi_tui::components::text::Text;
use rpi_tui::utils::visible_width;

use crate::RpiError;
use crate::core::session_manager::now_iso8601;
use crate::core::themes::Theme;
use crate::core::usage_totals::get_usage_cost_breakdown;
use crate::modes::interactive::components::DynamicBorder;
use crate::modes::interactive::components::bordered_loader::BorderedLoaderComponent;
use crate::modes::interactive::components::keybinding_hints::{
    KeyTextFormatOptions, format_key_text, key_display_text,
};
use crate::modes::interactive::components::util::to_locale_string;
use crate::modes::interactive::footer::format_tokens;
use crate::modes::interactive::interactive_mode::{
    InteractiveMode, InteractiveUi, ShareState, UiCommand,
};
use crate::modes::interactive::program_status::BlockedStatus;
use rpi_tui::program_status::ProgramStatusKind;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `getPathCommandArgument` (interactive-mode.ts:6511-6538 @ b4afdddf):
/// extract the path argument of `/export` / `/import` — the quoted string
/// when the first char is a quote, otherwise the first whitespace-delimited
/// token; `None` when the text is the bare command or has no argument.
fn get_path_command_argument(text: &str, command: &str) -> Option<String> {
    let args_string = text.strip_prefix(&format!("{command} "))?.trim_start();
    if args_string.is_empty() {
        return None;
    }
    let first_char = args_string.chars().next()?;
    if first_char == '"' || first_char == '\'' {
        let closing_quote_index = args_string[1..].find(first_char)? + 1;
        return Some(args_string[1..closing_quote_index].to_string());
    }
    Some(
        args_string
            .split_whitespace()
            .next()
            .unwrap_or(args_string)
            .to_string(),
    )
}

impl InteractiveUi {
    /// `handleSessionCommand` (interactive-mode.ts:5644-5705): render the
    /// session stats + usage breakdown into the chat.
    pub(crate) fn handle_session_command(&self) {
        let stats = self.session().get_session_stats();
        let session_name = self.session().session_name();
        let entries = lock(&self.session().session_manager()).get_entries();
        let known_entries: Vec<SessionEntry> = entries
            .iter()
            .filter_map(|entry| entry.known())
            .cloned()
            .collect();
        let usage_breakdown = get_usage_cost_breakdown(&known_entries);
        let price_source = Arc::clone(self.session().model_runtime());
        let cache_waste =
            crate::core::cache_stats::compute_cache_waste(&entries, price_source.as_ref());

        let mut info = format!("{}\n\n", Theme::bold("Session Info"));
        if let Some(session_name) = &session_name {
            info.push_str(&format!(
                "{} {session_name}\n",
                lock(&self.theme).fg("dim", "Name:")
            ));
        }
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "File:"),
            stats.session_file.as_deref().unwrap_or("In-memory")
        ));
        info.push_str(&format!(
            "{} {}\n\n",
            lock(&self.theme).fg("dim", "ID:"),
            stats.session_id
        ));
        info.push_str(&format!("{}\n", Theme::bold("Messages")));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Total:"),
            to_locale_string(stats.total_messages)
        ));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "User:"),
            to_locale_string(stats.user_messages)
        ));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Assistant:"),
            to_locale_string(stats.assistant_messages)
        ));
        info.push_str(&format!(
            "{} {} calls, {} results\n\n",
            lock(&self.theme).fg("dim", "Tools:"),
            to_locale_string(stats.tool_calls),
            to_locale_string(stats.tool_results)
        ));
        info.push_str(&format!("{}\n", Theme::bold("Tokens")));
        // "Input" is the full prompt volume; with cache activity split it
        // into cached (served from cache) vs uncached — the only
        // provider-independent split (interactive-mode.ts:5667-5672).
        let input = stats.tokens.input;
        let cache_read = stats.tokens.cache_read;
        let cache_write = stats.tokens.cache_write;
        let prompt_tokens = input + cache_read + cache_write;
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Input:"),
            to_locale_string(prompt_tokens)
        ));
        if prompt_tokens > 0 && (cache_read > 0 || cache_write > 0) {
            let hit_rate = format!(
                "({:.1}%)",
                (cache_read as f64 / prompt_tokens as f64) * 100.0
            );
            let cached_label = lock(&self.theme).fg("dim", "Cached:");
            let hit_rate_label = lock(&self.theme).fg("dim", &hit_rate);
            info.push_str(&format!(
                "  {} {} {}\n",
                cached_label,
                to_locale_string(cache_read),
                hit_rate_label
            ));
            let written = if cache_write > 0 {
                format!(
                    " {}",
                    lock(&self.theme).fg(
                        "dim",
                        &format!("({} written to cache)", to_locale_string(cache_write))
                    )
                )
            } else {
                String::new()
            };
            info.push_str(&format!(
                "  {} {}{written}\n",
                lock(&self.theme).fg("dim", "Uncached:"),
                to_locale_string(input + cache_write)
            ));
        }
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Output:"),
            to_locale_string(stats.tokens.output)
        ));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Total:"),
            to_locale_string(stats.tokens.total)
        ));

        // Cache Warming section (interactive-mode.ts:6400-6409, #9668).
        let cache_warming_status = self.session().cache_warming_status();
        info.push_str(&format!("\n{}\n", Theme::bold("Cache Warming")));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Mode:"),
            self.session()
                .settings_manager(|settings| settings.get_cache_warming_mode())
                .as_str()
        ));
        info.push_str(&format!(
            "{} {}\n",
            lock(&self.theme).fg("dim", "Status:"),
            match &cache_warming_status {
                Some(status) => crate::core::cache_warming::format_cache_warming_status(
                    status,
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                ),
                None => "Inactive (cache warming unavailable)".to_owned(),
            }
        ));
        if let Some(decision) = cache_warming_status
            .as_ref()
            .and_then(|status| status.decision.as_ref())
            .filter(|decision| decision.economics_available)
        {
            info.push_str(&format!(
                "{} ${:.3}\n",
                lock(&self.theme).fg("dim", "Cache miss penalty:"),
                decision.miss_cost
            ));
            info.push_str(&format!(
                "{} ${:.3}\n",
                lock(&self.theme).fg("dim", "Refresh cost:"),
                decision.warm_cost
            ));
        }

        if stats.cost > 0.0 || cache_waste.missed_tokens > 0 {
            info.push_str(&format!("\n{}\n", Theme::bold("Cost")));
            info.push_str(&format!(
                "{} ${:.3}",
                lock(&self.theme).fg("dim", "Total:"),
                stats.cost
            ));
            // A single entry repeats the total, unless it names a model
            // other than the selected one (interactive-mode.ts:6671-6672):
            // under a virtual selection the physical bucket never matches
            // the selection key, so the breakdown stays expanded.
            let selected_model_key = self
                .session()
                .model()
                .map(|model| format!("{}/{}", model.provider, model.id));
            let show_breakdown = usage_breakdown.len() > 1
                || usage_breakdown
                    .first()
                    .is_none_or(|entry| Some(&entry.key) != selected_model_key.as_ref());
            if show_breakdown {
                for entry in &usage_breakdown {
                    let key_label = lock(&self.theme).fg("dim", &format!("{}:", entry.key));
                    let tokens_label = lock(&self.theme)
                        .fg("dim", &format!("({} tokens)", format_tokens(entry.tokens)));
                    info.push_str(&format!(
                        "\n  {} ${:.3} {}",
                        key_label, entry.cost, tokens_label
                    ));
                }
            }
            if cache_waste.missed_tokens > 0 {
                let miss_label = if cache_waste.miss_count == 1 {
                    "1 miss".to_owned()
                } else {
                    format!("{} misses", cache_waste.miss_count)
                };
                let detail = format!(
                    "{} tokens, {miss_label}",
                    to_locale_string(cache_waste.missed_tokens)
                );
                let label = lock(&self.theme).fg("dim", "Cache Re-billed:");
                if cache_waste.missed_cost >= 0.0001 {
                    let amount = lock(&self.theme).fg("dim", &format!("({detail})"));
                    info.push_str(&format!(
                        "\n{label} ${:.3} {amount}",
                        cache_waste.missed_cost
                    ));
                } else {
                    info.push_str(&format!("\n{label} {detail}"));
                }
            }
        }

        let mut chat = lock(&self.chat_container);
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children.push(Box::new(Text::new(info, 1, 0, None)));
        self.render_handle.request_render();
    }

    /// `handleNameCommand` (interactive-mode.ts:5620-5642): set the session
    /// name, or show the current name / usage warning when the argument is
    /// empty.
    pub(crate) fn handle_name_command(&self, text: &str) {
        // `text.replace(/^\/name\s*/, "").trim()` (interactive-mode.ts:5621).
        let name = text
            .trim_start()
            .strip_prefix("/name")
            .map(|rest| rest.trim_start().trim())
            .unwrap_or("");
        if name.is_empty() {
            match self.session().session_name() {
                Some(current_name) => {
                    let mut chat = lock(&self.chat_container);
                    chat.children.push(Box::new(Spacer::new(1)));
                    chat.children.push(Box::new(Text::new(
                        lock(&self.theme).fg("dim", &format!("Session name: {current_name}")),
                        1,
                        0,
                        None,
                    )));
                }
                _ => {
                    self.show_warning("Usage: /name <name>");
                }
            }
            self.render_handle.request_render();
            return;
        }

        self.session().set_session_name(name);
        let session_name = self.session().session_name();
        if session_name.as_deref() != Some(name) {
            self.show_warning(&format!(
                "Session name was normalized from {} to {}",
                serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\"")),
                serde_json::to_string(&session_name).unwrap_or_else(|_| "null".to_string())
            ));
        }
        let mut chat = lock(&self.chat_container);
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children.push(Box::new(Text::new(
            lock(&self.theme).fg(
                "dim",
                &format!(
                    "Session name set: {}",
                    session_name.unwrap_or_else(|| name.to_string())
                ),
            ),
            1,
            0,
            None,
        )));
        self.render_handle.request_render();
    }

    /// `handleCopyCommand` (interactive-mode.ts:6134-6165 @ 9841914,
    /// 4e4949299): with `prefer_selection` (the `app.message.copy` keybinding
    /// path), a fullscreen renderer with copyOnSelect disabled and an active
    /// selection copies THAT selection instead of the last assistant
    /// message; otherwise copy the last assistant message through the local
    /// clipboard hook.
    pub(crate) fn handle_copy_command(&self, prefer_selection: bool) {
        if prefer_selection
            && self.ui.mode() == rpi_tui::tui::TuiMode::Fullscreen
            && !self.ui.get_copy_on_select()
            && self.ui.has_active_selection()
        {
            self.ui.copy_active_selection_to_clipboard();
            return;
        }
        let Some(text) = self.session().get_last_assistant_text() else {
            self.show_error("No agent messages to copy yet.");
            return;
        };
        match self.copy_to_clipboard(&text) {
            Ok(()) => self.show_status("Copied last agent message to clipboard"),
            Err(error) => self.show_error(&error),
        }
    }

    /// Clipboard write hook: the full chain from
    /// `utils/clipboard.ts` @ 19451accd (platform commands → WSL interop →
    /// OSC 52 gating, #9618/#9688) via [`crate::modes::interactive::clipboard`].
    /// The environment comes from the test-overridable snapshot
    /// ([`InteractiveUi::clipboard_env`]); OSC 52 goes to the shared
    /// terminal.
    fn copy_to_clipboard(&self, text: &str) -> Result<(), String> {
        let env = self.clipboard_env();
        let mut runner_guard = lock(&self.clipboard_runner_override);
        let runner = runner_guard.as_mut();
        self.ui.with_terminal(|terminal| {
            crate::modes::interactive::clipboard::copy_to_clipboard_with_runner(
                text,
                &env,
                runner,
                &mut |payload| {
                    terminal.write(payload);
                },
            )
        })
    }

    /// `handleExportCommand` (interactive-mode.ts:6493-6509): `.jsonl`
    /// suffix → JSONL branch export, anything else (or no path) → HTML. The
    /// argument is the full command text; `getPathCommandArgument` (:6511)
    /// strips the command prefix.
    pub(crate) fn handle_export_command(&self, text: &str) {
        let output_path = get_path_command_argument(text, "/export");
        if let Some(jsonl_path) = output_path
            .as_deref()
            .filter(|path| path.ends_with(".jsonl"))
        {
            match self.session().export_to_jsonl(Some(jsonl_path)) {
                Ok(file_path) => {
                    self.show_status(&format!("Session exported to: {}", file_path.display()))
                }
                Err(error) => self.show_error(&format!(
                    "Failed to export session: {}",
                    error.raw_message()
                )),
            }
            return;
        }
        match self.session().export_to_html(output_path.as_deref()) {
            Ok(file_path) => self.show_status(&format!("Session exported to: {file_path}")),
            Err(error) => self.show_error(&format!(
                "Failed to export session: {}",
                error.raw_message()
            )),
        }
    }

    /// `handleShareCommand` (interactive-mode.ts:5511-5603): gh auth check →
    /// export a temp HTML → cancellable loader while a worker thread runs
    /// `gh gist create --public=false` → gist ID → viewer URL. Completion
    /// and abort arrive as `UiCommand::ShareCompleted` / `ShareAbort` and
    /// settle in the drain (component lock contract).
    pub(crate) fn handle_share_command(self: &Arc<Self>) {
        use crate::core::share::GhAuthStatus;

        // `sessionShareDestination` (settings-manager.ts:804-817 @
        // cea257439): rpi has the gist backend only. `radius` must fail
        // explicitly instead of silently uploading to a different service.
        if self
            .session()
            .settings_manager(|settings| settings.get_session_share_destination())
            == crate::core::settings_manager::SessionShareDestination::Radius
        {
            self.show_error(
                "The \"radius\" share destination is not supported by rpi. Set \"sessionShareDestination\" to \"auto\" or \"gist\" in settings.json.",
            );
            return;
        }

        let runner = lock(&self.share_runner).clone();
        match runner.auth_status() {
            GhAuthStatus::NotInstalled => {
                self.show_error(
                    "GitHub CLI (gh) is not installed. Install it from https://cli.github.com/",
                );
                return;
            }
            GhAuthStatus::NotLoggedIn => {
                self.show_error("GitHub CLI is not logged in. Run 'gh auth login' first.");
                return;
            }
            GhAuthStatus::Ok => {}
        }

        // Per-invocation unique temp directory (upstream parity:
        // `mkdtempSync(path.join(os.tmpdir(), "pi-share-"))` @ 9841914,
        // 6f35de5b5 #8613 — concurrent shares must not overwrite each
        // other's export). rpi's equivalent unique dir is
        // `rpi-share-{pid}-{nanos}/` (D-045 addendum: same isolation
        // guarantees without adding a tempfile dependency; the basename
        // stays `session.html` — gh uses it as the gist file name).
        let share_dir = std::env::temp_dir().join(format!(
            "rpi-share-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let tmp_file = share_dir.join("session.html");
        if let Err(error) = std::fs::create_dir_all(&share_dir) {
            self.show_error(&format!("Failed to export session: {error}"));
            return;
        }
        if let Err(error) = self
            .session()
            .export_to_html(Some(&tmp_file.to_string_lossy()))
        {
            // T14 review: clean up the (now empty) unique temp directory on
            // the failure path so failed attempts do not leak `rpi-share-*`
            // directories in /tmp.
            crate::core::share::cleanup_share_tmp_file(&tmp_file);
            self.show_error(&format!(
                "Failed to export session: {}",
                error.raw_message()
            ));
            return;
        }
        // The exported HTML may hold private conversation content; keep it
        // readable by this user only (T14 review).
        crate::core::share::restrict_share_tmp_file_permissions(&tmp_file);

        // Cancellable loader replacing the editor
        // (interactive-mode.ts:5529-5538).
        let cancelled = Arc::new(AtomicBool::new(false));
        *lock(&self.share_state) = Some(ShareState {
            cancelled: Arc::clone(&cancelled),
            tmp_file: tmp_file.clone(),
        });
        let mut loader = BorderedLoaderComponent::new(
            self.render_handle.clone(),
            Arc::clone(&lock(&self.theme)),
            "Creating gist...",
            None,
        );
        {
            // `loader.onAbort` (interactive-mode.ts:5549-5554) — component
            // callback, so it only flags + queues; the drain settles.
            let abort_flag = Arc::clone(&cancelled);
            let ui = self.upgrade_self();
            loader.on_abort = Some(Box::new(move || {
                abort_flag.store(true, Ordering::Relaxed);
                if let Some(ui) = &ui {
                    ui.push(UiCommand::ShareAbort);
                    ui.render_handle.request_render();
                }
            }));
        }
        self.show_selector(rpi_tui::tui::shared_component(loader));

        // `spawn("gh", ["gist", "create", "--public=false", tmpFile])`
        // (interactive-mode.ts:5563) on a worker thread — the run loop must
        // keep pumping while gh waits on the network.
        let worker_ui = Arc::clone(self);
        std::thread::spawn(move || {
            let outcome = runner.gist_create(&tmp_file, cancelled);
            worker_ui.push(UiCommand::ShareCompleted(outcome));
            worker_ui.render_handle.request_render();
        });
    }

    /// `handleChangelogCommand` (interactive-mode.ts:5707-5726): renders
    /// `this.changelogMarkdown ?? "No changelog entries found."` — the
    /// new-entry markdown computed at init from the embedded CHANGELOG.md
    /// (`changelog_markdown` on the UI state).
    pub(crate) fn handle_changelog_command(&self) {
        let changelog_markdown = lock(&self.changelog_markdown)
            .clone()
            .unwrap_or_else(|| "No changelog entries found.".to_owned());
        let border_theme = Arc::clone(&lock(&self.theme));
        let border = Box::new(move |text: &str| border_theme.fg("border", text));

        let mut chat = lock(&self.chat_container);
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children
            .push(Box::new(DynamicBorder::new(border.clone())));
        chat.children.push(Box::new(Text::new(
            Theme::bold(&lock(&self.theme).fg("accent", "What's New")),
            1,
            0,
            None,
        )));
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children.push(Box::new(Markdown::new(
            changelog_markdown,
            1,
            1,
            Arc::clone(&lock(&self.markdown_theme)),
            None,
            Some(rpi_tui::components::markdown::MarkdownOptions {
                transform: crate::modes::interactive::components::markdown_transform::create_markdown_transform(
                    "changelog",
                    || false,
                    self.markdown_transformers(),
                ),
                ..Default::default()
            }),
        )));
        chat.children.push(Box::new(DynamicBorder::new(border)));
        self.render_handle.request_render();
    }

    /// `handleHotkeysCommand` (interactive-mode.ts:6809-6924): render the
    /// built-in keybinding tables as markdown plus the extension-registered
    /// shortcuts section (interactive-mode.ts:6901-6916).
    pub(crate) fn handle_hotkeys_command(&self) {
        // Navigation keybindings.
        let cursor_up = key_display_text("tui.editor.cursorUp");
        let cursor_down = key_display_text("tui.editor.cursorDown");
        let cursor_left = key_display_text("tui.editor.cursorLeft");
        let cursor_right = key_display_text("tui.editor.cursorRight");
        let cursor_word_left = key_display_text("tui.editor.cursorWordLeft");
        let cursor_word_right = key_display_text("tui.editor.cursorWordRight");
        let cursor_line_start = key_display_text("tui.editor.cursorLineStart");
        let cursor_line_end = key_display_text("tui.editor.cursorLineEnd");
        let jump_forward = key_display_text("tui.editor.jumpForward");
        let jump_backward = key_display_text("tui.editor.jumpBackward");
        let page_up = key_display_text("tui.editor.pageUp");
        let page_down = key_display_text("tui.editor.pageDown");

        // Editing keybindings.
        let submit = key_display_text("tui.input.submit");
        let new_line = key_display_text("tui.input.newLine");
        let delete_word_backward = key_display_text("tui.editor.deleteWordBackward");
        let delete_word_forward = key_display_text("tui.editor.deleteWordForward");
        let delete_to_line_start = key_display_text("tui.editor.deleteToLineStart");
        let delete_to_line_end = key_display_text("tui.editor.deleteToLineEnd");
        let yank = key_display_text("tui.editor.yank");
        let yank_pop = key_display_text("tui.editor.yankPop");
        let undo = key_display_text("tui.editor.undo");
        let tab = key_display_text("tui.input.tab");
        // #12518 (interactive-mode.ts:7117 @ fb0fe823): autocomplete is
        // cancelled with `tui.select.cancel`; `app.interrupt` only aborts
        // streaming or a running bash command.
        let cancel_autocomplete = key_display_text("tui.select.cancel");

        // App keybindings.
        let interrupt = key_display_text("app.interrupt");
        let clear = key_display_text("app.clear");
        let exit = key_display_text("app.exit");
        let suspend = key_display_text("app.suspend");
        let cycle_thinking_level = key_display_text("app.thinking.cycle");
        let cycle_model_forward = key_display_text("app.model.cycleForward");
        let select_model = key_display_text("app.model.select");
        let expand_tools = key_display_text("app.tools.expand");
        let toggle_thinking = key_display_text("app.thinking.toggle");
        let external_editor = key_display_text("app.editor.external");
        let cycle_model_backward = key_display_text("app.model.cycleBackward");
        let copy_message = key_display_text("app.message.copy");
        let follow_up = key_display_text("app.message.followUp");
        let dequeue = key_display_text("app.message.dequeue");
        let paste_image = key_display_text("app.clipboard.pasteImage");

        // The markdown template matches the upstream hotkeys string
        // (interactive-mode.ts:5786-5832); the win32 new-line annotation is
        // skipped (rpi is not Windows-specific here).
        let mut hotkeys = format!(
            r#"
**Navigation**
| Key | Action |
|-----|--------|
| `{cursor_up}` / `{cursor_down}` / `{cursor_left}` / `{cursor_right}` | Move cursor / browse history |
| `{cursor_word_left}` / `{cursor_word_right}` | Move by word |
| `{cursor_line_start}` | Start of line |
| `{cursor_line_end}` | End of line |
| `{jump_forward}` | Jump forward to character |
| `{jump_backward}` | Jump backward to character |
| `{page_up}` / `{page_down}` | Scroll by page |

**Editing**
| Key | Action |
|-----|--------|
| `{submit}` | Send message |
| `{new_line}` | New line |
| `{delete_word_backward}` | Delete word backwards |
| `{delete_word_forward}` | Delete word forwards |
| `{delete_to_line_start}` | Delete to start of line |
| `{delete_to_line_end}` | Delete to end of line |
| `{yank}` | Paste the most-recently-deleted text |
| `{yank_pop}` | Cycle through the deleted text after pasting |
| `{undo}` | Undo |

**Other**
| Key | Action |
|-----|--------|
| `{tab}` | Path completion / accept autocomplete |
| `{cancel_autocomplete}` | Cancel autocomplete |
| `{interrupt}` | Abort streaming or running bash command |
| `{clear}` | Clear editor (first) / exit (second) |
| `{exit}` | Exit (when editor is empty) |
| `{suspend}` | Suspend to background |
| `{cycle_thinking_level}` | Cycle thinking level |
| `{cycle_model_forward}` / `{cycle_model_backward}` | Cycle models |
| `{select_model}` | Open model selector |
| `{expand_tools}` | Toggle tool output expansion |
| `{toggle_thinking}` | Toggle thinking block visibility |
| `{external_editor}` | Edit message in external editor |
| `{copy_message}` | Copy last assistant message |
| `{follow_up}` | Queue follow-up message |
| `{dequeue}` | Restore queued messages |
| `{paste_image}` | Paste image or text from clipboard |
| `/` | Slash commands |
| `!` | Run bash command |
| `!!` | Run bash command (excluded from context) |
"#
        );

        // Extension-registered shortcuts (interactive-mode.ts:6901-6916):
        // `getShortcuts` with last-wins conflict resolution; the section is
        // omitted when no extension registered one.
        let shortcuts = super::extension_shortcuts::host_of(&self.session()).map(|host| {
            host.get_shortcuts(&super::extension_shortcuts::builtin_keybinding_pairs())
        });
        if let Some(shortcuts) = shortcuts
            && !shortcuts.is_empty()
        {
            hotkeys.push_str("\n**Extensions**\n| Key | Action |\n|-----|--------|\n");
            for (key, shortcut) in shortcuts.iter() {
                let description = shortcut
                    .description
                    .clone()
                    .unwrap_or_else(|| shortcut.extension_path.clone());
                let key_display = format_key_text(key, KeyTextFormatOptions { capitalize: true });
                hotkeys.push_str(&format!("| `{key_display}` | {description} |\n"));
            }
        }

        let border_theme = Arc::clone(&lock(&self.theme));
        let border = Box::new(move |text: &str| border_theme.fg("border", text));

        let mut chat = lock(&self.chat_container);
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children
            .push(Box::new(DynamicBorder::new(border.clone())));
        chat.children.push(Box::new(Text::new(
            Theme::bold(&lock(&self.theme).fg("accent", "Keyboard Shortcuts")),
            1,
            0,
            None,
        )));
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children.push(Box::new(Markdown::new(
            hotkeys.trim(),
            1,
            1,
            Arc::clone(&lock(&self.markdown_theme)),
            None,
            None,
        )));
        chat.children.push(Box::new(DynamicBorder::new(border)));
        self.render_handle.request_render();
    }

    /// `handleDebugCommand` (interactive-mode.ts:6941-6973): write the debug
    /// log to `{agent_dir}/rpi-debug.log` and confirm in the chat. The log
    /// carries the full rendered frame (upstream `this.ui.render(width)`) and
    /// the agent-message JSONL.
    pub(crate) fn handle_debug_command(&self) {
        let width = self.ui.with_terminal(|terminal| terminal.columns());
        let height = self.ui.terminal_rows();
        let all_lines = self.ui.render(width as usize);

        let mut debug_data = format!("Debug output at {}\n", now_iso8601());
        debug_data.push_str(&format!("Terminal: {width}x{height}\n"));
        debug_data.push_str(&format!("Total lines: {}\n\n", all_lines.len()));
        debug_data.push_str("=== All rendered lines with visible widths ===\n");
        for (idx, line) in all_lines.iter().enumerate() {
            let visible = visible_width(line);
            let escaped = serde_json::to_string(line).unwrap_or_default();
            debug_data.push_str(&format!("[{idx}] (w={visible}) {escaped}\n"));
        }
        debug_data.push('\n');
        debug_data.push_str("=== Agent messages (JSONL) ===\n");
        for message in self.session().messages() {
            debug_data.push_str(&serde_json::to_string(&message).unwrap_or_default());
            debug_data.push('\n');
        }
        debug_data.push('\n');

        let debug_log_path = crate::config::get_agent_dir().join("rpi-debug.log");
        if let Some(dir) = debug_log_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(error) = std::fs::write(&debug_log_path, debug_data) {
            self.show_error(&format!("Failed to write debug log: {error}"));
            return;
        }

        let written_label = lock(&self.theme).fg("accent", "✓ Debug log written");
        let path_label = lock(&self.theme).fg("muted", &debug_log_path.display().to_string());
        let mut chat = lock(&self.chat_container);
        chat.children.push(Box::new(Spacer::new(1)));
        chat.children.push(Box::new(Text::new(
            format!("{}\n{}", written_label, path_label),
            1,
            1,
            None,
        )));
        self.render_handle.request_render();
    }

    /// `handleCompactCommand` (interactive-mode.ts:7053-7061). The dispatch
    /// already sliced and trimmed the `/compact ` suffix (interactive-mode.ts
    /// :3266-3270); this forwards the instructions unchanged. Errors are
    /// ignored — compaction failures surface through the event stream.
    pub(crate) async fn handle_compact_command(&self, custom_instructions: Option<&str>) {
        let _ = self.session().compact(custom_instructions).await;
    }

    /// `/quit` (interactive-mode.ts:2783-2787): signal the run loop to shut
    /// down.
    pub(crate) fn handle_quit_command(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl InteractiveMode {
    /// `handleImportCommand` (interactive-mode.ts:6540-6582): the argument is
    /// the full command text; `getPathCommandArgument` (:6511) strips the
    /// command prefix. Confirm, replace the current session with the one in
    /// the JSONL file, and recover from a missing stored cwd by prompting for
    /// the fallback directory.
    pub(crate) async fn handle_import_command(&mut self, text: &str) {
        let Some(input_path) = get_path_command_argument(text, "/import") else {
            self.ui_state.show_error("Usage: /import <path.jsonl>");
            return;
        };

        // `showExtensionConfirm("Import session", …)`
        // (interactive-mode.ts:6574-6579).
        let confirmed = crate::modes::interactive::interactive_mode::commands_selectors::show_extension_selector(
            &self.ui_state,
            &format!("Import session\nReplace current session with {input_path}?"),
            vec!["Yes".to_string(), "No".to_string()],
            BlockedStatus {
                kind: ProgramStatusKind::Permission,
                message: "Import session".to_string(),
            },
        )
        .await
        .as_deref()
            == Some("Yes");
        if !confirmed {
            self.ui_state.show_status("Import cancelled");
            return;
        }

        match self.runtime.import_from_jsonl(&input_path, None).await {
            Ok(true) => self.ui_state.show_status("Import cancelled"),
            Ok(false) => {
                // Full rebind (upstream `rebindCurrentSession` via the
                // `setRebindSession` hook, interactive-mode.ts:4143-4145):
                // detach the old subscription, swap `ui_state.session`,
                // rebuild the chat from the imported entries, re-subscribe.
                self.rebind_session_ui().await;
                self.ui_state
                    .show_status(&format!("Session imported from: {input_path}"));
            }
            Err(RpiError::MissingSessionCwd(error)) => {
                match self.prompt_for_missing_cwd(&error.issue).await {
                    Some(crate::core::session_cwd::MissingCwdDecision::Continue) => {
                        let fallback_cwd = error.issue.fallback_cwd.clone();
                        match self
                            .runtime
                            .import_from_jsonl(&input_path, Some(&fallback_cwd))
                            .await
                        {
                            Ok(true) => self.ui_state.show_status("Import cancelled"),
                            Ok(false) => {
                                self.rebind_session_ui().await;
                                self.ui_state
                                    .show_status(&format!("Session imported from: {input_path}"));
                            }
                            Err(RpiError::SessionImportFileNotFound(error)) => self
                                .ui_state
                                .show_error(&format!("Failed to import session: {error}")),
                            Err(error) => {
                                self.handle_fatal_runtime_error(
                                    "Failed to import session",
                                    &error.raw_message(),
                                )
                                .await
                            }
                        }
                    }
                    Some(crate::core::session_cwd::MissingCwdDecision::Fork) => {
                        match self
                            .switch_to_forked_session(&input_path, &error.issue.fallback_cwd, None)
                            .await
                        {
                            Ok(cancelled) => {
                                if cancelled {
                                    self.ui_state.show_status("Import cancelled");
                                } else {
                                    self.rebind_session_ui().await;
                                    self.ui_state.show_status(&format!(
                                        "Session imported from: {input_path}"
                                    ));
                                }
                            }
                            Err(error) => {
                                self.handle_fatal_runtime_error(
                                    "Failed to import session",
                                    &error.raw_message(),
                                )
                                .await
                            }
                        }
                    }
                    None => self.ui_state.show_status("Import cancelled"),
                }
            }
            // `SessionImportFileNotFoundError` (recoverable showError,
            // interactive-mode.ts:6603-6606); every other import failure is
            // fatal (interactive-mode.ts:6607).
            Err(RpiError::SessionImportFileNotFound(error)) => self
                .ui_state
                .show_error(&format!("Failed to import session: {error}")),
            Err(error) => {
                self.handle_fatal_runtime_error("Failed to import session", &error.raw_message())
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::interactive_mode::InteractiveModeOptions;
    use crate::modes::interactive::test_support::{
        TestTerminal, build_test_session, build_test_session_with, install_noop_product_transports,
    };
    use rpi_agent::messages::AgentMessage;
    use rpi_ai::types::{ApiKind, AssistantMessage, AssistantRole, StopReason, Usage};
    use rpi_tui::tui::Component;

    // ---------------------------------------------------------------------
    // Fixtures
    // ---------------------------------------------------------------------

    fn assistant_message(
        content: Vec<rpi_ai::types::AssistantContent>,
        stop_reason: StopReason,
    ) -> AgentMessage {
        AgentMessage::Assistant(AssistantMessage {
            role: AssistantRole::Assistant,
            content,
            api: ApiKind("openai-completions".into()),
            provider: "custom".to_string(),
            model: "m1".to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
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

    fn user_message(text: &str) -> AgentMessage {
        AgentMessage::User(rpi_ai::types::UserMessage {
            role: rpi_ai::types::UserRole::User,
            content: rpi_ai::types::UserContent::Text(text.to_string()),
            timestamp: 1_700_000_000_000,
        })
    }

    /// Build a mode over the test session and terminal (same pattern as the
    /// interactive_mode.rs tests).
    async fn mode_harness() -> (InteractiveMode, Arc<TestTerminal>) {
        let harness = build_test_session().await;
        let terminal = Arc::new(TestTerminal::new());
        let mode = InteractiveMode::with_terminal(
            harness.runtime,
            InteractiveModeOptions::default(),
            Box::new(TestTerminal::clone(&terminal)),
        );
        // M1 (T14 review): no product-endpoint requests from unit tests.
        install_noop_product_transports(&mode);
        (mode, terminal)
    }

    /// Strip ANSI SGR escape sequences (test-local; the rpi-tui helpers are
    /// module-private).
    fn strip_ansi(text: &str) -> String {
        let mut out = String::new();
        let mut in_escape = false;
        for c in text.chars() {
            if in_escape {
                if c.is_ascii_alphabetic() {
                    in_escape = false;
                }
                continue;
            }
            if c == '\x1b' {
                in_escape = true;
                continue;
            }
            out.push(c);
        }
        out
    }

    fn chat_render(ui: &InteractiveUi) -> String {
        lock(&ui.chat_container).render(60).join("\n")
    }

    fn seed_user_message(session: &crate::core::agent_session::AgentSession, text: &str) {
        let manager = session.session_manager();
        let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        manager
            .append_message(user_message(text))
            .expect("append user message");
    }

    /// Serialize env access for tests that must set `RPI_CODING_AGENT_DIR`
    /// (the debug-log path is read through the env).
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    // ---------------------------------------------------------------------
    // /session
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn session_command_renders_stats() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        seed_user_message(&ui.session(), "first question");
        ui.handle_session_command();
        let rendered = strip_ansi(&chat_render(ui));
        assert!(rendered.contains("Session Info"), "rendered: {rendered}");
        assert!(rendered.contains("Messages"), "rendered: {rendered}");
        assert!(rendered.contains("Tokens"), "rendered: {rendered}");
        assert!(rendered.contains("User: 1"), "user count: {rendered}");
        assert!(
            rendered.contains("In-memory"),
            "in-memory session file label: {rendered}"
        );
        assert!(rendered.contains("User: 1"), "user count: {rendered}");
    }

    /// #9668 (V15-05 FR-D): the `/session` diagnostics include the Cache
    /// Warming section (interactive-mode.ts:6400-6409) — mode line, status
    /// line, and the cost estimates when economics are available.
    #[tokio::test]
    async fn session_command_renders_cache_warming_section() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        seed_user_message(&ui.session(), "first question");
        ui.handle_session_command();
        let rendered = strip_ansi(&chat_render(ui));
        assert!(rendered.contains("Cache Warming"), "rendered: {rendered}");
        assert!(rendered.contains("Mode: idle"), "rendered: {rendered}");
        // The test session goes through sdk assembly, so a warmer exists;
        // before any request it reports "waiting for first request"
        // (cache-warmer.ts:180).
        assert!(
            rendered.contains("Inactive (waiting for first request)"),
            "rendered: {rendered}"
        );
    }

    // ---------------------------------------------------------------------
    // /name
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn name_command_sets_session_name() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.handle_name_command("/name  my session  ");
        assert_eq!(ui.session().session_name().as_deref(), Some("my session"));
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Session name set: my session"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn name_command_empty_shows_current_name() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.handle_name_command("/name");
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Usage: /name <name>"),
            "no current name → usage warning: {rendered}"
        );

        ui.session().set_session_name("existing");
        ui.handle_name_command("/name  ");
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Session name: existing"),
            "current name shown: {rendered}"
        );
    }

    // ---------------------------------------------------------------------
    // /copy
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn copy_command_empty_shows_error() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.handle_copy_command(false);
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("No agent messages to copy yet."),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn copy_command_writes_osc52() {
        let (mode, terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        // Hermetic headless-Linux env (#9688: the terminal is the only
        // clipboard route, so the chain lands on OSC 52 regardless of the
        // host running the test).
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
        ui.session().agent().set_messages(vec![assistant_message(
            vec![text_content("hello")],
            StopReason::Stop,
        )]);
        ui.handle_copy_command(false);
        let writes = terminal.writes();
        assert!(
            writes.contains("\x1b]52;c;") && writes.ends_with('\x07'),
            "OSC 52 written: {:?}",
            writes
        );
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Copied last agent message to clipboard"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn copy_command_desktop_failure_shows_platform_guidance() {
        // #9618: a desktop Linux session with a display reports the failure
        // (no unverified OSC 52 write) — xclip/xsel missing → guidance.
        let (mode, terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        *lock(&ui.clipboard_env_override) =
            Some(crate::modes::interactive::clipboard::ClipboardEnv {
                platform: crate::modes::interactive::clipboard::ClipboardPlatform::Linux,
                remote_session: false,
                termux: false,
                wayland: false,
                x11: true,
                wsl: false,
                windows_terminal: false,
            });
        // Hermetic: a runner that fails every platform command, so the
        // desktop guidance arm is reached regardless of what the host has
        // installed (a real xclip would otherwise succeed and flip this to
        // "Copied").
        let failing: crate::modes::interactive::clipboard::ClipboardRunnerOverride =
            Box::new(|_program, _args, _input, _timeout_ms| None);
        *lock(&ui.clipboard_runner_override) = Some(failing);
        ui.session().agent().set_messages(vec![assistant_message(
            vec![text_content("hello")],
            StopReason::Stop,
        )]);
        ui.handle_copy_command(false);
        let writes = terminal.writes();
        assert!(
            !writes.contains("\x1b]52;c;"),
            "no OSC 52 on a desktop session: {writes:?}"
        );
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Clipboard unavailable: install `xclip` or `xsel`"),
            "platform guidance shown: {rendered}"
        );
    }

    #[tokio::test]
    async fn export_command_writes_jsonl_file() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        seed_user_message(&ui.session(), "export me");
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let output = tmp.path().join("session.jsonl");
        ui.handle_export_command(&format!("/export {}", output.display()));
        assert!(output.exists(), "jsonl file written");
        let contents = std::fs::read_to_string(&output).expect("read jsonl");
        assert!(
            contents.contains("export me"),
            "message in jsonl: {contents}"
        );
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("Session exported to:"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn export_command_html_in_memory_session_errors() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        // The harness session is in-memory → the upstream
        // "Cannot export in-memory session to HTML" error
        // (index.ts:244-246) surfaces via the shared export error wrapper.
        ui.handle_export_command("/export out.html");
        let rendered = chat_render(ui);
        // The 60-col test render wraps the message; assert the unwrapped
        // fragments.
        assert!(
            rendered.contains("Failed to export session: Cannot export in-memory"),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("session to HTML"), "rendered: {rendered}");
    }

    // ---------------------------------------------------------------------
    // /share
    // ---------------------------------------------------------------------

    use crate::core::share::{GhAuthStatus, GistCreateOutcome, ShareRunner};

    struct MockShareRunner {
        auth: GhAuthStatus,
        outcome: GistCreateOutcome,
        /// Recorded gist file argument (assert the temp HTML path).
        gist_file: Mutex<Option<std::path::PathBuf>>,
    }

    impl MockShareRunner {
        fn ok() -> Self {
            MockShareRunner {
                auth: GhAuthStatus::Ok,
                outcome: GistCreateOutcome {
                    code: Some(0),
                    stdout: "https://gist.github.com/user/abc123\n".to_string(),
                    stderr: String::new(),
                },
                gist_file: Mutex::new(None),
            }
        }
    }

    impl ShareRunner for MockShareRunner {
        fn auth_status(&self) -> GhAuthStatus {
            self.auth
        }

        fn gist_create(
            &self,
            file: &std::path::Path,
            _cancelled: Arc<AtomicBool>,
        ) -> GistCreateOutcome {
            *lock(&self.gist_file) = Some(file.to_path_buf());
            self.outcome.clone()
        }
    }

    /// Drain until `pred` matches the chat (the gist worker reports back on
    /// a thread, so the test polls the queue).
    fn drain_until(ui: &InteractiveUi, pred: impl Fn(&str) -> bool) -> String {
        for _ in 0..200 {
            ui.drain_events();
            let rendered = chat_render(ui);
            if pred(&rendered) {
                return rendered;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        chat_render(ui)
    }

    #[tokio::test]
    async fn share_command_gh_not_installed() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        let mut runner = MockShareRunner::ok();
        runner.auth = GhAuthStatus::NotInstalled;
        ui.set_share_runner(Arc::new(runner));
        ui.handle_share_command();
        let rendered = chat_render(ui);
        // 60-col render wraps; assert the unwrapped fragments.
        assert!(
            rendered.contains("GitHub CLI (gh) is not installed."),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("https://cli.github.com/"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn share_command_radius_destination_fails_explicitly() {
        use crate::core::settings_manager::SessionShareDestination;

        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.session().settings_manager(|settings| {
            settings.set_session_share_destination(SessionShareDestination::Radius)
        });
        let runner = Arc::new(MockShareRunner::ok());
        ui.set_share_runner(runner);
        ui.handle_share_command();
        let rendered = chat_render(ui);
        assert!(
            rendered.contains("\"radius\" share destination is not supported"),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("sessionShareDestination"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn share_command_gh_not_logged_in() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        let mut runner = MockShareRunner::ok();
        runner.auth = GhAuthStatus::NotLoggedIn;
        ui.set_share_runner(Arc::new(runner));
        ui.handle_share_command();
        let rendered = chat_render(ui);
        // 60-col render wraps; assert the unwrapped fragments.
        assert!(
            rendered.contains("GitHub CLI is not logged in."),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("gh auth login"), "rendered: {rendered}");
    }

    #[tokio::test]
    async fn share_command_in_memory_session_fails_export() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.set_share_runner(Arc::new(MockShareRunner::ok()));
        ui.handle_share_command();
        let rendered = chat_render(ui);
        // The 60-col test render wraps the message; assert the unwrapped
        // fragments.
        assert!(
            rendered.contains("Failed to export session: Cannot export in-memory"),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("session to HTML"), "rendered: {rendered}");
    }

    /// File-backed `/share` harness: gist create succeeds/fails against the
    /// mock; completion settles through the drain.
    struct ShareHarness {
        mode: InteractiveMode,
        /// Outlives `mode` (field drop order): the file-backed session
        /// manager's directory.
        _tmp: crate::modes::interactive::test_support::TempDir,
    }

    async fn share_harness(runner: Arc<dyn ShareRunner>) -> ShareHarness {
        // A file-backed session so the temp HTML export works.
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let session_file = tmp.path().join("s.jsonl");
        std::fs::write(
            &session_file,
            concat!(
                "{\"type\":\"session\",\"version\":3,\"id\":\"sess-share\",\"timestamp\":\"2025-01-01T00:00:00.000Z\",\"cwd\":\"/tmp\"}\n",
                "{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"timestamp\":\"2025-01-01T00:00:00.000Z\",\"message\":{\"role\":\"user\",\"content\":\"share me\",\"timestamp\":1}}\n",
            ),
        )
        .expect("write session file");
        let manager = crate::core::session_manager::SessionManager::open(
            &session_file,
            Some(tmp.path()),
            None,
        )
        .expect("open session");
        let harness =
            crate::modes::interactive::test_support::build_test_session_with_manager(Some(manager))
                .await;
        let terminal = Arc::new(TestTerminal::new());
        let mode = InteractiveMode::with_terminal(
            harness.runtime,
            InteractiveModeOptions::default(),
            Box::new(TestTerminal::clone(&terminal)),
        );
        mode.ui_state.set_share_runner(runner);
        ShareHarness { mode, _tmp: tmp }
    }

    /// Success / failure / parse-failure settle through the gist worker +
    /// drain. The temp payload lives in a unique `rpi-share-{pid}-{nanos}/`
    /// subdirectory (basename `session.html`, interactive-mode.ts:5526).
    #[tokio::test]
    async fn share_command_completion_paths() {
        // Success: viewer URL + gist URL; temp payload cleaned up.
        let runner = Arc::new(MockShareRunner::ok());
        let harness = share_harness(runner.clone()).await;
        let ui = &harness.mode.ui_state;
        ui.handle_share_command();
        let rendered = drain_until(ui, |r| r.contains("Share URL:"));
        assert!(
            rendered.contains("Share URL: https://revpi.dev/session/#abc123"),
            "rendered: {rendered}"
        );
        assert!(
            rendered.contains("Gist: https://gist.github.com/user/abc123"),
            "rendered: {rendered}"
        );
        // The gist payload is the temp HTML (interactive-mode.ts:5526,
        // 5563) and the drain cleaned it up (interactive-mode.ts:5543-5545).
        let gist_file = lock(&runner.gist_file).clone().expect("gist file recorded");
        assert_eq!(gist_file.file_name().expect("basename"), "session.html");
        let share_dir = gist_file.parent().expect("share dir").to_path_buf();
        assert!(
            share_dir
                .file_name()
                .expect("dir name")
                .to_string_lossy()
                .starts_with("rpi-share-"),
            "unique share dir: {}",
            share_dir.display()
        );
        assert!(!gist_file.exists(), "temp html cleaned up after success");
        assert!(!share_dir.exists(), "share dir cleaned up after success");
        drop(harness);

        // gh exits non-zero → trimmed stderr (interactive-mode.ts:5578-5582).
        let mut failing = MockShareRunner::ok();
        failing.outcome = GistCreateOutcome {
            code: Some(1),
            stdout: String::new(),
            stderr: "  HTTP 403: forbidden  \n".to_string(),
        };
        let harness = share_harness(Arc::new(failing)).await;
        let ui = &harness.mode.ui_state;
        ui.handle_share_command();
        let rendered = drain_until(ui, |r| r.contains("Failed to create gist"));
        assert!(
            rendered.contains("Failed to create gist: HTTP 403: forbidden"),
            "rendered: {rendered}"
        );
        drop(harness);

        // Unparseable gh stdout → gist ID error (interactive-mode.ts:5588-5590).
        let mut empty = MockShareRunner::ok();
        empty.outcome = GistCreateOutcome {
            code: Some(0),
            stdout: "   \n".to_string(),
            stderr: String::new(),
        };
        let harness = share_harness(Arc::new(empty)).await;
        let ui = &harness.mode.ui_state;
        ui.handle_share_command();
        let rendered = drain_until(ui, |r| r.contains("Failed to parse gist ID"));
        assert!(
            rendered.contains("Failed to parse gist ID from gh output"),
            "rendered: {rendered}"
        );
    }

    /// The loader's abort settles the share with "Share cancelled"
    /// (interactive-mode.ts:5549-5554); the late worker completion is
    /// ignored (single `take` on the share state).
    #[tokio::test]
    async fn share_command_abort_cancels() {
        struct BlockingRunner {
            entered: Arc<AtomicBool>,
        }
        impl ShareRunner for BlockingRunner {
            fn auth_status(&self) -> GhAuthStatus {
                GhAuthStatus::Ok
            }

            fn gist_create(
                &self,
                _file: &std::path::Path,
                cancelled: Arc<AtomicBool>,
            ) -> GistCreateOutcome {
                // Signals the wait loop below (T14 review: the previous
                // wait probed the pre-D-045 fixed `{tmpdir}/session.html`
                // path, which the unique `rpi-share-*` layout never
                // produces — the loop spun for its full duration).
                self.entered.store(true, Ordering::Relaxed);
                for _ in 0..2000 {
                    if cancelled.load(Ordering::Relaxed) {
                        // Killed child (upstream `proc.kill()`).
                        return GistCreateOutcome {
                            code: None,
                            stdout: String::new(),
                            stderr: String::new(),
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                panic!("abort flag never reached the gist worker");
            }
        }

        let entered = Arc::new(AtomicBool::new(false));
        let harness = share_harness(Arc::new(BlockingRunner {
            entered: Arc::clone(&entered),
        }))
        .await;
        let ui = &harness.mode.ui_state;
        ui.handle_share_command();
        // Wait for the worker to be in flight (the runner's entry flag —
        // the gist file itself is written by `gh`, which the mock never
        // spawns).
        for _ in 0..200 {
            if entered.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(entered.load(Ordering::Relaxed), "gist worker never started");
        // The loader's on_abort queues `ShareAbort` (component callback →
        // drain); invoke the queued path directly.
        ui.push(UiCommand::ShareAbort);
        let rendered = drain_until(ui, |r| r.contains("Share cancelled"));
        assert!(rendered.contains("Share cancelled"), "rendered: {rendered}");
        // The late completion is a no-op: no gist error surfaces.
        let rendered = drain_until(ui, |r| r.contains("Failed to create gist"));
        assert!(
            !rendered.contains("Failed to create gist"),
            "late completion ignored: {rendered}"
        );
    }

    // ---------------------------------------------------------------------
    // /import
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn import_command_missing_arg_shows_usage() {
        let (mut mode, _terminal) = mode_harness().await;
        mode.handle_import_command("/import").await;
        let rendered = chat_render(&mode.ui_state);
        assert!(
            rendered.contains("Usage: /import <path.jsonl>"),
            "rendered: {rendered}"
        );
    }

    #[tokio::test]
    async fn import_command_missing_file_reports_error() {
        let (mut mode, terminal) = mode_harness().await;
        // Drive the mounted dialog through the TUI dispatch: install the
        // keybindings and start the terminal input handler (the full
        // `init` also mounts the editor/chat tree, not needed here).
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        mode.ui_state.ui.start();
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let missing = tmp.path().join("nope.jsonl");
        // Confirm the import dialog; the missing file then takes the
        // recoverable error arm.
        let ui = Arc::clone(&mode.ui_state);
        let feeder = async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let mounted = ui.editor_region_render(120).join("\n");
                if mounted.contains("Import session") {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "import dialog never mounted: {mounted}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            terminal.feed("\r");
            ui.ui.tick(std::time::Instant::now());
        };
        let command = format!("/import {}", missing.display());
        let (_, ()) = tokio::join!(mode.handle_import_command(&command), feeder);
        let rendered = chat_render(&mode.ui_state);
        assert!(
            rendered.contains("Failed to import session: File not found"),
            "rendered: {rendered}"
        );
    }

    // ---------------------------------------------------------------------
    // /changelog
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn changelog_command_renders_placeholder() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.handle_changelog_command();
        let rendered = chat_render(ui);
        assert!(rendered.contains("What's New"), "rendered: {rendered}");
        assert!(
            rendered.contains("No changelog entries found."),
            "rendered: {rendered}"
        );
        // The border frame is present (structure parity).
        assert!(rendered.contains('─'), "rendered: {rendered}");
    }

    /// The display half of `getChangelogForDisplay` (interactive-mode.ts
    /// :1171-1196): when init computed the new-entry markdown (stored
    /// `lastChangelogVersion` older than VERSION — the computation itself is
    /// covered by `core::changelog` tests), `/changelog` renders it instead
    /// of the placeholder.
    #[tokio::test]
    async fn changelog_command_renders_new_entries_after_version_change() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        *lock(&ui.changelog_markdown) =
            crate::core::changelog::changelog_for_display(Some("0.1.0"), crate::config::VERSION);
        assert!(
            lock(&ui.changelog_markdown).is_some(),
            "a version behind VERSION yields new entries"
        );
        ui.handle_changelog_command();
        let rendered = chat_render(ui);
        assert!(rendered.contains("What's New"), "rendered: {rendered}");
        assert!(
            !rendered.contains("No changelog entries found."),
            "new entries must replace the placeholder: {rendered}"
        );
        assert!(
            rendered.contains("0.1.1"),
            "the new version's section renders: {rendered}"
        );
    }

    // ---------------------------------------------------------------------
    // /hotkeys
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn hotkeys_command_renders_tables() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        // The keybinding globals must be installed for key_display_text.
        crate::modes::interactive::interactive_mode::install_global_keybindings();
        ui.handle_hotkeys_command();
        let rendered = strip_ansi(&chat_render(ui));
        assert!(
            rendered.contains("Keyboard Shortcuts"),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("Navigation"), "rendered: {rendered}");
        assert!(rendered.contains("Editing"), "rendered: {rendered}");
        assert!(rendered.contains("Other"), "rendered: {rendered}");
        assert!(rendered.contains("Move cursor"), "rendered: {rendered}");
        assert!(rendered.contains("Slash commands"), "rendered: {rendered}");
        // No extension host wired: the Extensions section is absent.
        assert!(!rendered.contains("Extensions"), "rendered: {rendered}");
    }

    /// #63 /hotkeys: an extension-registered shortcut renders the
    /// `**Extensions**` table with `description ?? extensionPath` and
    /// capitalized key text (interactive-mode.ts:6901-6916).
    #[tokio::test]
    async fn hotkeys_command_renders_extension_section() {
        use rpi_ext_host::api::{ExtensionApi, ExtensionContext};
        use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

        let factory: ExtensionFactory = Arc::new(|api: ExtensionApi| {
            api.register_shortcut(
                "ctrl+shift+p",
                Some("Plan mode".to_string()),
                Arc::new(|_ctx: ExtensionContext| {
                    Box::pin(async { Ok(()) })
                        as std::pin::Pin<
                            Box<dyn std::future::Future<Output = Result<(), String>> + Send>,
                        >
                }),
            )
            .expect("register shortcut");
            Box::pin(async { Ok(()) })
        });
        let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new(
            "/rpi-test-cwd",
        ));
        let errors = host
            .load_inline(&[InlineExtension::Anonymous(factory)])
            .await;
        assert!(errors.is_empty(), "load errors: {errors:?}");

        let harness = build_test_session_with(None, Some(host)).await;
        let terminal = Arc::new(TestTerminal::new());
        let mode = InteractiveMode::with_terminal(
            harness.runtime,
            InteractiveModeOptions::default(),
            Box::new(TestTerminal::clone(&terminal)),
        );
        install_noop_product_transports(&mode);
        crate::modes::interactive::interactive_mode::install_global_keybindings();

        mode.ui_state.handle_hotkeys_command();
        let rendered = strip_ansi(&chat_render(&mode.ui_state));
        assert!(rendered.contains("Extensions"), "rendered: {rendered}");
        assert!(rendered.contains("Plan mode"), "rendered: {rendered}");
        assert!(rendered.contains("Ctrl+Shift+P"), "rendered: {rendered}");
    }

    // ---------------------------------------------------------------------
    // /debug
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn debug_command_writes_log_with_messages() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        ui.session().agent().set_messages(vec![assistant_message(
            vec![text_content("debug me")],
            StopReason::Stop,
        )]);

        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let agent_dir = tmp.path().join("agent-debug");

        let log_path = {
            let _guard = lock(&ENV_LOCK);
            rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
            // Resolved while the env override is active (get_agent_dir reads
            // the env at call time).
            let log_path = crate::config::get_agent_dir().join("rpi-debug.log");
            ui.handle_debug_command();
            rpi_test_env::remove_var("RPI_CODING_AGENT_DIR");
            log_path
        };

        let contents = std::fs::read_to_string(&log_path).expect("debug log written");
        assert!(
            contents.starts_with("Debug output at "),
            "header: {contents}"
        );
        assert!(contents.contains("Terminal: 80x24"), "contents: {contents}");
        // Full-render section (V17-08 #63): the log carries the section
        // header even when the TUI has no mounted frame yet (this harness
        // does not `init`); the non-zero frame case is covered by the
        // interactive-mode `debug_command_includes_full_render_section`.
        assert!(contents.contains("Total lines: "), "contents: {contents}");
        assert!(
            contents.contains("=== All rendered lines with visible widths ==="),
            "contents: {contents}"
        );
        assert!(
            contents.contains("=== Agent messages (JSONL) ==="),
            "contents: {contents}"
        );
        assert!(contents.contains("debug me"), "contents: {contents}");

        let rendered = chat_render(ui);
        assert!(
            rendered.contains("✓ Debug log written"),
            "rendered: {rendered}"
        );
        assert!(rendered.contains("rpi-debug.log"), "rendered: {rendered}");
    }

    // ---------------------------------------------------------------------
    // /quit
    // ---------------------------------------------------------------------

    #[tokio::test]
    async fn quit_command_signals_shutdown() {
        let (mode, _terminal) = mode_harness().await;
        assert!(!*mode.shutdown_rx.borrow());
        mode.ui_state.handle_quit_command();
        assert!(*mode.shutdown_rx.borrow(), "shutdown signal sent");
    }

    // ---------------------------------------------------------------------
    // path argument parsing
    // ---------------------------------------------------------------------

    #[test]
    fn path_argument_parses_quoted_and_plain() {
        assert_eq!(get_path_command_argument("/export", "/export"), None);
        assert_eq!(get_path_command_argument("/export ", "/export"), None);
        assert_eq!(
            get_path_command_argument("/export out/session.jsonl", "/export"),
            Some("out/session.jsonl".to_string())
        );
        assert_eq!(
            get_path_command_argument("/import \"a b/c.jsonl\" rest", "/import"),
            Some("a b/c.jsonl".to_string())
        );
        assert_eq!(
            get_path_command_argument("/import 'x.jsonl'", "/import"),
            Some("x.jsonl".to_string())
        );
    }

    /// A mode over a test session with an inline virtual-model router whose
    /// route targets `custom/m1`.
    async fn mode_harness_with_router() -> (InteractiveMode, Arc<TestTerminal>) {
        use rpi_ext_host::api::ExtensionApi;
        use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};

        let factory: ExtensionFactory = Arc::new(move |api: ExtensionApi| {
            Box::pin(async move {
                let route: rpi_ext_host::types::VirtualModelRouteFn = Arc::new(move |request| {
                    Box::pin(async move {
                        Ok(serde_json::json!({
                            "model": { "provider": "custom", "id": "m1" },
                            "thinkingLevel": request
                                .get("thinkingLevel")
                                .cloned()
                                .unwrap_or(serde_json::json!("off")),
                        }))
                    })
                });
                api.register_virtual_model(
                    serde_json::json!({
                        "provider": "router", "id": "auto", "name": "Auto",
                        "thinkingLevels": ["off", "high"],
                        "contextWindow": 1000, "maxTokens": 1000,
                    }),
                    route,
                )
                .await
                .map_err(|error| error.to_string())
            })
        });
        let host = Arc::new(rpi_ext_host::host::NativeExtensionHost::new("/x"));
        let errors = host
            .load_inline(&[InlineExtension::Anonymous(factory)])
            .await;
        assert!(errors.is_empty(), "load errors: {errors:?}");
        let harness = build_test_session_with(None, Some(host)).await;
        let terminal = Arc::new(TestTerminal::new());
        let mode = InteractiveMode::with_terminal(
            harness.runtime,
            InteractiveModeOptions::default(),
            Box::new(TestTerminal::clone(&terminal)),
        );
        install_noop_product_transports(&mode);
        (mode, terminal)
    }

    fn seed_costly_assistant(ui: &InteractiveUi) {
        let AgentMessage::Assistant(mut message) =
            assistant_message(vec![text_content("answer")], StopReason::Stop)
        else {
            unreachable!()
        };
        message.usage.input = 100;
        message.usage.cost.total = 0.5;
        let manager = ui.session().session_manager();
        manager
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_message(AgentMessage::Assistant(message))
            .expect("append assistant");
    }

    /// V16-12 FR-E R2: under a virtual selection the physical bucket key
    /// never matches the selection, so a single bucket stays expanded
    /// (interactive-mode.ts:6671-6672).
    #[tokio::test]
    async fn session_command_expands_the_cost_breakdown_under_a_virtual_selection() {
        let (mode, _terminal) = mode_harness_with_router().await;
        let ui = &mode.ui_state;
        let virtual_model = ui
            .session()
            .model_runtime()
            .get_model("router", "auto")
            .expect("virtual model registered before restore");
        ui.session()
            .set_model(virtual_model)
            .await
            .expect("select virtual model");
        seed_costly_assistant(ui);

        ui.handle_session_command();
        let rendered = strip_ansi(&chat_render(ui));
        assert!(
            rendered.contains("custom/m1: $0.500"),
            "breakdown must expand: {rendered}"
        );
    }

    /// A single physical bucket matching the (physical) selection stays
    /// collapsed.
    #[tokio::test]
    async fn session_command_suppresses_a_single_matching_bucket() {
        let (mode, _terminal) = mode_harness().await;
        let ui = &mode.ui_state;
        seed_costly_assistant(ui);

        ui.handle_session_command();
        let rendered = strip_ansi(&chat_render(ui));
        assert!(rendered.contains("Total: $0.500"), "rendered: {rendered}");
        assert!(
            !rendered.contains("custom/m1:"),
            "a single matching bucket stays collapsed: {rendered}"
        );
    }
}
