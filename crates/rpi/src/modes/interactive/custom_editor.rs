//! Custom editor with app-level keybinding dispatch — port of
//! `packages/coding-agent/src/modes/interactive/components/custom-editor.ts`
//! @ pi 0.82.1 (2efa728), with the prompt-history precedence block tracking
//! 4181f66 (16ad96ae8: explicit `tui.editor.historyPrevious`/`historyNext`
//! bindings dispatch to the editor before app actions).
//!
//! Intentional differences:
//! - Upstream extends the `Editor` class and is placed in the tree directly;
//!   here the mode keeps a concrete `Arc<Mutex<CustomEditor>>` (for
//!   out-of-dispatch mutations like submit history / border color) and the
//!   tree holds a [`CustomEditorRegion`] wrapper that renders/dispatches
//!   through that handle (see tui.rs lock-contract note; the region is the
//!   TUI-visible focusable and delegates to the inner editor).
//! - The keybindings manager is read from the rpi-tui global registry
//!   (`get_keybindings`) instead of being injected — upstream's
//!   `setKeybindings` global singleton, with the manager installed once at
//!   startup (interactive-mode.ts:468-469). `app.*` ids match via
//!   [`KeybindingsManager::matches_id`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rpi_tui::components::editor::{
    AutocompleteOutcome, BorderStatusProvider, Editor, EditorOptions, EditorTheme,
};
use rpi_tui::keybindings::get_keybindings;
use rpi_tui::tui::{Component, Focusable, TuiMouseEvent, TuiMouseHandlerResult};
use rpi_tui::tui_handle::TuiHandle;

use crate::modes::interactive::components::SharedStatusIndicator;

/// App-action handler (upstream `() => void`).
pub type ActionHandler = Box<dyn FnMut() + Send>;
/// Dynamic escape handler slot (upstream `onEscape?`).
pub type EscapeHandler = Box<dyn FnMut() + Send>;
/// Extension-registered shortcut handler (upstream
/// `onExtensionShortcut?: (data: string) => boolean`).
pub type ExtensionShortcutHandler = Box<dyn FnMut(&str) -> bool + Send>;

/// `CustomEditor` (custom-editor.ts:7-79 @ 9841914).
pub struct CustomEditor {
    editor: Editor,
    /// `embedWorkingStatus` (custom-editor.ts:16-18, 1d9787c11): render
    /// working, compaction, summarization, and retry status in the editor's
    /// top border (c1d4c8011). Opt-in; the default editor passes `true`,
    /// custom editors keep the standalone status row
    /// (interactive-mode.ts:561).
    embed_working_status: bool,
    /// App action handlers, keyed by `app.*` keybinding id
    /// (`actionHandlers`, custom-editor.ts:9).
    pub action_handlers: HashMap<&'static str, ActionHandler>,
    /// Dynamic escape handler (custom-editor.ts:12).
    pub on_escape: Option<EscapeHandler>,
    /// Dynamic Ctrl+D handler (custom-editor.ts:13).
    pub on_ctrl_d: Option<EscapeHandler>,
    /// Clipboard paste handler (custom-editor.ts:14).
    pub on_paste_image: Option<EscapeHandler>,
    /// Extension shortcut hook (custom-editor.ts:16).
    pub on_extension_shortcut: Option<ExtensionShortcutHandler>,
}

impl CustomEditor {
    /// `embed_working_status` mirrors upstream's fourth constructor argument
    /// `{ embedWorkingStatus: true }` (custom-editor.ts:31-37, 1d9787c11);
    /// `false` keeps the standalone working-status row.
    pub fn new(
        tui: TuiHandle,
        theme: EditorTheme,
        options: EditorOptions,
        embed_working_status: bool,
    ) -> Self {
        Self {
            editor: Editor::new(tui, theme, options),
            embed_working_status,
            action_handlers: HashMap::new(),
            on_escape: None,
            on_ctrl_d: None,
            on_paste_image: None,
            on_extension_shortcut: None,
        }
    }

    /// `embedWorkingStatus` (custom-editor.ts:18).
    pub fn embed_working_status(&self) -> bool {
        self.embed_working_status
    }

    /// `setWorkingStatusIndicator` (custom-editor.ts:26-28 @ c1d4c8011):
    /// install/clear the status spinner rendered in the top border — any
    /// indicator kind (working/compaction/summarization/retry) may host
    /// here. Editors that did not opt in never host it (upstream gates at
    /// render time on `embedWorkingStatus`; the port gates at set time —
    /// equivalent since the flag never changes after construction).
    pub fn set_working_status_indicator(&mut self, indicator: Option<SharedStatusIndicator>) {
        if !self.embed_working_status {
            // Not opted in: never host the indicator (plain border), the
            // set-time equivalent of upstream's render-time
            // `!this.embedWorkingStatus` check.
            self.editor.set_border_status(None);
            return;
        }
        self.editor.set_border_status(indicator.map(|shared| {
            let provider: Arc<dyn BorderStatusProvider> = Arc::new(shared);
            provider
        }));
    }

    /// `onAction` (custom-editor.ts:26-28).
    pub fn on_action(&mut self, action: &'static str, handler: ActionHandler) {
        self.action_handlers.insert(action, handler);
    }

    // --- Editor delegation (the mode mutates through the shared handle) ----

    pub fn get_text(&self) -> String {
        self.editor.get_text()
    }

    /// Cursor position (`getCursor`, editor.ts:1110): (line, col) in
    /// characters. Used by the clipboard file-path spacing rule
    /// (interactive-mode.ts:3160-3165, V17-10).
    pub fn get_cursor(&self) -> (usize, usize) {
        self.editor.get_cursor()
    }

    /// `pasteToEditor` (types.ts:212): full paste handling (large-paste
    /// collapse) via the inner editor's paste path.
    pub fn paste_text(&mut self, text: &str) {
        self.editor.handle_paste(text);
    }

    pub fn set_text(&mut self, text: &str) {
        self.editor.set_text(text);
    }

    /// `editor.setPaddingX` (applyRuntimeSettings,
    /// interactive-mode.ts:1724-1726).
    pub fn set_padding_x(&mut self, padding: usize) {
        self.editor.set_padding_x(padding);
    }

    /// Current horizontal padding (test assertions for the /settings
    /// `EditorPaddingX` change).
    pub fn get_padding_x(&self) -> usize {
        self.editor.get_padding_x()
    }

    /// `editor.setAutocompleteMaxVisible` (applyRuntimeSettings,
    /// interactive-mode.ts:1724-1726).
    pub fn set_autocomplete_max_visible(&mut self, max_visible: usize) {
        self.editor.set_autocomplete_max_visible(max_visible);
    }

    /// Current autocomplete popup cap (test assertions for the /settings
    /// `AutocompleteMaxVisible` change).
    pub fn get_autocomplete_max_visible(&self) -> usize {
        self.editor.get_autocomplete_max_visible()
    }

    pub fn get_expanded_text(&self) -> String {
        self.editor.get_expanded_text()
    }

    pub fn add_to_history(&mut self, text: &str) {
        self.editor.add_to_history(text);
    }

    pub fn insert_text_at_cursor(&mut self, text: &str) {
        self.editor.insert_text_at_cursor(text);
    }

    pub fn set_autocomplete_provider(
        &mut self,
        provider: Arc<dyn rpi_tui::autocomplete::AutocompleteProvider>,
    ) {
        self.editor.set_autocomplete_provider(provider);
    }

    pub fn is_showing_autocomplete(&self) -> bool {
        self.editor.is_showing_autocomplete()
    }

    /// Submit callback (delegates to the base editor's `onSubmit` field).
    pub fn set_on_submit(&mut self, callback: Option<rpi_tui::components::editor::SubmitFn>) {
        self.editor.on_submit = callback;
    }

    /// Change callback (delegates to the base editor's `onChange` field).
    pub fn set_on_change(&mut self, callback: Option<rpi_tui::components::editor::ChangeFn>) {
        self.editor.on_change = callback;
    }

    /// The base editor's border color (upstream `borderColor`, replaced
    /// dynamically by `updateEditorBorderColor`).
    pub fn border_color(&self) -> &(dyn Fn(&str) -> String + Send + Sync) {
        &*self.editor.border_color
    }

    pub fn set_border_color(&mut self, border_color: Box<dyn Fn(&str) -> String + Send + Sync>) {
        self.editor.border_color = border_color;
    }

    /// `handleInput` (custom-editor.ts:30-79).
    pub fn handle_input(&mut self, data: &str) {
        let keybindings = get_keybindings();
        let read = keybindings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // Extension-registered shortcuts first (custom-editor.ts:32-34).
        if let Some(handler) = self.on_extension_shortcut.as_mut()
            && handler(data)
        {
            return;
        }

        // Clipboard paste keybinding (custom-editor.ts:37-41).
        if read.matches_id(data, "app.clipboard.pasteImage") {
            if let Some(handler) = self.on_paste_image.as_mut() {
                handler();
            }
            return;
        }

        // Escape/interrupt — only if autocomplete is NOT active
        // (custom-editor.ts:45-57): use the dynamic onEscape if set, otherwise
        // the registered handler; let the parent handle autocomplete
        // cancellation.
        if read.matches_id(data, "app.interrupt") {
            if !self.editor.is_showing_autocomplete() {
                let handler = match self.on_escape.as_mut() {
                    Some(handler) => Some(handler.as_mut() as &mut dyn FnMut()),
                    None => self
                        .action_handlers
                        .get_mut("app.interrupt")
                        .map(|handler| handler.as_mut() as &mut dyn FnMut()),
                };
                if let Some(handler) = handler {
                    handler();
                    return;
                }
            }
            self.editor.handle_input(data);
            return;
        }

        // Exit (Ctrl+D) — only when editor is empty (custom-editor.ts:60-67);
        // otherwise fall through to delete-char-forward.
        if read.matches_id(data, "app.exit") && self.editor.get_text().is_empty() {
            let handler = match self.on_ctrl_d.as_mut() {
                Some(handler) => Some(handler.as_mut() as &mut dyn FnMut()),
                None => self
                    .action_handlers
                    .get_mut("app.exit")
                    .map(|handler| handler.as_mut() as &mut dyn FnMut()),
            };
            if let Some(handler) = handler {
                handler();
                return;
            }
        }

        // Explicit history bindings take precedence over app actions while the
        // editor is focused (custom-editor.ts:69-75 @ 4181f66, 16ad96ae8).
        // This lets users bind Ctrl+P even though it cycles models by default.
        if read.matches_id(data, "tui.editor.historyPrevious")
            || read.matches_id(data, "tui.editor.historyNext")
        {
            self.editor.handle_input(data);
            return;
        }

        // Alt+Enter follow-up with an open autocomplete menu applies the
        // selected suggestion like Enter instead of queuing the half-typed
        // text (#12518, custom-editor.ts:148-156 @ fb0fe823): a completed
        // command name is queued by the follow-up itself; other completions
        // are inserted without queuing.
        if self.editor.is_showing_autocomplete()
            && read.matches_id(data, "app.message.followUp")
            && self.editor.confirm_autocomplete() == AutocompleteOutcome::Applied
        {
            return;
        }

        // All other app actions (custom-editor.ts:157-169).
        for (action, handler) in self.action_handlers.iter_mut() {
            if *action != "app.interrupt" && *action != "app.exit" && read.matches_id(data, action)
            {
                handler();
                return;
            }
        }

        // Pass to the parent editor (custom-editor.ts:78).
        self.editor.handle_input(data);
    }
}

// The editor border's [`BorderStatusProvider`] for the mode-owned
// indicator handles is [`SharedStatusIndicator`] (status_indicator.rs,
// custom-editor.ts:24-26 @ c1d4c8011 — upstream shares the `StatusIndicator`
// base object with the editor).

/// Tree entry for a shared [`CustomEditor`]: the TUI owns this wrapper while
/// the interactive mode keeps the concrete `Arc<Mutex<CustomEditor>>` for
/// mutations from the event-drain (submit history, border color). The region
/// itself is the focusable the TUI tracks; `focused` state lives in the inner
/// editor (its render emits the cursor marker).
pub struct CustomEditorRegion {
    inner: Arc<Mutex<CustomEditor>>,
}

impl CustomEditorRegion {
    pub fn new(inner: Arc<Mutex<CustomEditor>>) -> Self {
        Self { inner }
    }

    /// The shared editor handle (mode-side mutation entry point).
    pub fn inner(&self) -> &Arc<Mutex<CustomEditor>> {
        &self.inner
    }
}

fn lock_editor(editor: &Arc<Mutex<CustomEditor>>) -> std::sync::MutexGuard<'_, CustomEditor> {
    editor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Component for CustomEditorRegion {
    fn render(&self, width: usize) -> Vec<String> {
        lock_editor(&self.inner).editor.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        lock_editor(&self.inner).handle_input(data);
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        lock_editor(&self.inner).editor.handle_mouse(event)
    }

    fn invalidate(&mut self) {
        lock_editor(&self.inner).editor.invalidate();
    }

    fn as_focusable(&self) -> Option<&dyn Focusable> {
        Some(self)
    }

    fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }
}

impl Focusable for CustomEditorRegion {
    fn focused(&self) -> bool {
        lock_editor(&self.inner).editor.focused()
    }

    fn set_focused(&mut self, focused: bool) {
        lock_editor(&self.inner).editor.set_focused(focused);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_tui::tui_main_screen::TuiMainScreen;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Serializes the tests in this module: every test installs the global
    /// keybinding registry (and one test installs user overrides), and cargo
    /// runs them on parallel threads.
    static KEYBINDINGS_LOCK: Mutex<()> = Mutex::new(());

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

    /// Install the full 83-entry keybinding table (the ids the dispatch
    /// checks are all default bindings, so the full table is equivalent to
    /// the previously-used custom manager — and identical across parallel
    /// test threads, avoiding global-manager races).
    fn install_keybindings() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
    }

    struct Harness {
        editor: Arc<Mutex<CustomEditor>>,
        _tui: TuiHandle,
        _keybindings_guard: MutexGuard<'static, ()>,
    }

    impl Harness {
        fn new() -> Self {
            let guard = KEYBINDINGS_LOCK.lock().unwrap();
            install_keybindings();
            let tui = TuiHandle::from_main(TuiMainScreen::new(Box::new(
                super::super::test_support::TestTerminal::new(),
            )));
            let editor = Arc::new(Mutex::new(CustomEditor::new(
                tui.clone(),
                EditorTheme {
                    border_color: Box::new(|text: &str| text.to_string()),
                    select_list: Arc::new(
                        rpi_tui::components::select_list::SelectListTheme::identity(),
                    ),
                },
                EditorOptions::default(),
                false,
            )));
            Self {
                editor,
                _tui: tui,
                _keybindings_guard: guard,
            }
        }

        fn dispatch(&self, data: &str) {
            lock_editor(&self.editor).handle_input(data);
        }

        fn set_text(&self, text: &str) {
            lock_editor(&self.editor).editor.set_text(text);
        }
    }

    // --- Working-status embedding (status-indicator.test.ts @ 9841914,
    //     1d9787c11: "keeps the top border unchanged unless the editor opts
    //     in" / "embeds the working indicator when the editor opts in") ----

    fn dark_theme() -> Arc<crate::core::themes::Theme> {
        Arc::new(crate::core::themes::load_theme("dark", None).expect("builtin dark theme"))
    }

    fn editor_theme_with(theme: &Arc<crate::core::themes::Theme>) -> EditorTheme {
        EditorTheme {
            border_color: Box::new({
                let theme = Arc::clone(theme);
                move |text: &str| theme.fg("borderMuted", text)
            }),
            select_list: Arc::new(rpi_tui::components::select_list::SelectListTheme::identity()),
        }
    }

    #[test]
    fn keeps_top_border_unchanged_unless_opted_in() {
        let _guard = KEYBINDINGS_LOCK.lock().unwrap();
        install_keybindings();
        let tui = TuiHandle::from_main(TuiMainScreen::new(Box::new(
            super::super::test_support::TestTerminal::new(),
        )));
        let theme = dark_theme();
        let editor = Arc::new(Mutex::new(CustomEditor::new(
            tui.clone(),
            editor_theme_with(&theme),
            EditorOptions::default(),
            false,
        )));
        assert!(!lock_editor(&editor).embed_working_status());

        let indicator = Arc::new(Mutex::new(
            crate::modes::interactive::components::WorkingStatusIndicator::new(
                rpi_tui::tui::RenderHandle::new(|| {}),
                "Working",
                Arc::clone(&theme),
            ),
        ));
        lock_editor(&editor).set_working_status_indicator(Some(
            crate::modes::interactive::components::SharedStatusIndicator::Working(Arc::clone(
                &indicator,
            )),
        ));
        let region = CustomEditorRegion::new(Arc::clone(&editor));
        let lines = Component::render(&region, 20);
        assert_eq!(strip_ansi(&lines[0]), "─".repeat(20), "plain border");
        // The standalone row still renders with the default accent/muted
        // colors (upstream asserts the accent and muted fg codes).
        let standalone = Component::render(
            &*indicator
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            20,
        );
        let joined = standalone.join("\n");
        assert!(
            joined.contains(theme.get_fg_ansi("accent").as_str()),
            "accent spinner: {joined:?}"
        );
        assert!(
            joined.contains(theme.get_fg_ansi("muted").as_str()),
            "muted label: {joined:?}"
        );
    }

    #[test]
    fn embeds_working_indicator_when_opted_in() {
        let _guard = KEYBINDINGS_LOCK.lock().unwrap();
        install_keybindings();
        let tui = TuiHandle::from_main(TuiMainScreen::new(Box::new(
            super::super::test_support::TestTerminal::new(),
        )));
        let theme = dark_theme();
        let editor = Arc::new(Mutex::new(CustomEditor::new(
            tui.clone(),
            editor_theme_with(&theme),
            EditorOptions::default(),
            true,
        )));
        assert!(lock_editor(&editor).embed_working_status());
        // Border color = thinkingHigh (upstream: `theme.getThinkingBorderColor("high")`).
        lock_editor(&editor).set_border_color(Box::new({
            let theme = Arc::clone(&theme);
            move |text: &str| theme.fg("thinkingHigh", text)
        }));
        let indicator = Arc::new(Mutex::new(
            crate::modes::interactive::components::WorkingStatusIndicator::with_color_fn(
                rpi_tui::tui::RenderHandle::new(|| {}),
                "Working",
                Arc::clone(&theme),
                None,
                Box::new({
                    let theme = Arc::clone(&theme);
                    // Upstream: `(text) => editor.borderColor(text)` — here
                    // the shared border color fn directly.
                    move |text: &str| theme.fg("thinkingHigh", text)
                }),
            ),
        ));
        lock_editor(&editor).set_working_status_indicator(Some(
            crate::modes::interactive::components::SharedStatusIndicator::Working(indicator),
        ));

        let region = CustomEditorRegion::new(Arc::clone(&editor));
        let lines = Component::render(&region, 20);
        let top = &lines[0];
        assert_eq!(strip_ansi(top), "── ⠋ Working ───────");
        assert_eq!(rpi_tui::utils::visible_width(top), 20);
        // Four border-color applications (upstream: `topBorder.split(
        // theme.getFgAnsi("thinkingHigh"))` has length 5).
        let thinking_prefix = theme.get_fg_ansi("thinkingHigh");
        assert_eq!(
            top.matches(thinking_prefix.as_str()).count(),
            4,
            "border runs + spinner + label"
        );
    }

    /// Port of "embeds compaction, summary, and retry labels within the
    /// border width" (status-indicator.test.ts @ c1d4c8011): every
    /// indicator kind embeds in the opted-in editor's top border, the
    /// border width is preserved at every clamp width, and clearing the
    /// slot restores the plain border.
    #[test]
    fn embeds_compaction_summary_and_retry_labels_within_border_width() {
        let _guard = KEYBINDINGS_LOCK.lock().unwrap();
        install_keybindings();
        let tui = TuiHandle::from_main(TuiMainScreen::new(Box::new(
            super::super::test_support::TestTerminal::new(),
        )));
        let theme = dark_theme();
        let editor = Arc::new(Mutex::new(CustomEditor::new(
            tui.clone(),
            editor_theme_with(&theme),
            EditorOptions::default(),
            true,
        )));
        let render_handle = rpi_tui::tui::RenderHandle::new(|| {});
        // Labels per the indicator constructors (cancel hints resolved by
        // the default keybinding table); the border prefix includes the
        // frame-0 spinner (⠋), as in the upstream `── ${label} ` slice.
        let indicators: Vec<(
            &str,
            crate::modes::interactive::components::SharedStatusIndicator,
        )> = vec![
            (
                "Compacting context... (escape to cancel)",
                crate::modes::interactive::components::SharedStatusIndicator::Compaction(
                    Arc::new(Mutex::new(
                        crate::modes::interactive::components::CompactionStatusIndicator::new(
                            render_handle.clone(),
                            crate::modes::interactive::components::CompactionStatusReason::Manual,
                            Arc::clone(&theme),
                        ),
                    )),
                ),
            ),
            (
                "Auto-compacting... (escape to cancel)",
                crate::modes::interactive::components::SharedStatusIndicator::Compaction(
                    Arc::new(Mutex::new(
                        crate::modes::interactive::components::CompactionStatusIndicator::new(
                            render_handle.clone(),
                            crate::modes::interactive::components::CompactionStatusReason::Threshold,
                            Arc::clone(&theme),
                        ),
                    )),
                ),
            ),
            (
                "Context overflow detected, Auto-compacting... (escape to cancel)",
                crate::modes::interactive::components::SharedStatusIndicator::Compaction(
                    Arc::new(Mutex::new(
                        crate::modes::interactive::components::CompactionStatusIndicator::new(
                            render_handle.clone(),
                            crate::modes::interactive::components::CompactionStatusReason::Overflow,
                            Arc::clone(&theme),
                        ),
                    )),
                ),
            ),
            (
                "Summarizing branch... (escape to cancel)",
                crate::modes::interactive::components::SharedStatusIndicator::BranchSummary(
                    Arc::new(Mutex::new(
                        crate::modes::interactive::components::BranchSummaryStatusIndicator::new(
                            render_handle.clone(),
                            Arc::clone(&theme),
                        ),
                    )),
                ),
            ),
            (
                "Retrying (1/3) in 10s... (escape to cancel)",
                crate::modes::interactive::components::SharedStatusIndicator::Retry(Arc::new(
                    Mutex::new(crate::modes::interactive::components::RetryStatusIndicator::new(
                        render_handle.clone(),
                        1,
                        3,
                        10_000,
                        Arc::clone(&theme),
                    )),
                )),
            ),
        ];

        let region = CustomEditorRegion::new(Arc::clone(&editor));
        for (label, shared) in &indicators {
            lock_editor(&editor).set_working_status_indicator(Some(shared.clone()));
            let lines = Component::render(&region, 120);
            assert!(
                strip_ansi(&lines[0]).contains(&format!("── ⠋ {label} ")),
                "{label}: {}",
                strip_ansi(&lines[0])
            );
            for width in [1, 4, 10, 20, 80, 120] {
                let top = &Component::render(&region, width)[0];
                assert_eq!(
                    rpi_tui::utils::visible_width(top),
                    width,
                    "{label} @{width}"
                );
            }
        }

        lock_editor(&editor).set_working_status_indicator(None);
        let plain = &Component::render(&region, 120)[0];
        assert_eq!(strip_ansi(plain), "─".repeat(120));
    }

    #[test]
    fn interrupt_routes_to_on_escape_when_set() {
        let h = Harness::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        lock_editor(&h.editor).on_escape = Some(Box::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        h.dispatch("\u{1b}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Editor text unchanged (escape handler consumed the key).
        assert_eq!(h.editor.lock().unwrap().get_text(), "");
    }

    #[test]
    fn interrupt_falls_back_to_action_handler() {
        let h = Harness::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        lock_editor(&h.editor).on_action(
            "app.interrupt",
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );
        h.dispatch("\u{1b}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn clear_action_routes_to_handler() {
        let h = Harness::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        lock_editor(&h.editor).on_action(
            "app.clear",
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );
        h.dispatch("\u{3}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn exit_only_fires_on_empty_editor() {
        let h = Harness::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        lock_editor(&h.editor).on_action(
            "app.exit",
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            }),
        );
        // Empty editor: Ctrl+D dispatches to the exit handler.
        h.dispatch("\u{4}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Non-empty editor: falls through to delete-char-forward (upstream
        // custom-editor.ts:60-67). At the line end there is nothing to
        // delete; move the cursor left first.
        h.set_text("abc");
        h.dispatch("\u{1b}[D"); // left
        h.dispatch("\u{4}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(h.editor.lock().unwrap().get_text(), "ab");
    }

    #[test]
    fn paste_image_matches_before_generic_actions() {
        let h = Harness::new();
        let pastes = Arc::new(AtomicUsize::new(0));
        let p = pastes.clone();
        lock_editor(&h.editor).on_paste_image = Some(Box::new(move || {
            p.fetch_add(1, Ordering::SeqCst);
        }));
        h.dispatch("\u{16}");
        assert_eq!(pastes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn unknown_input_passes_through_to_editor() {
        let h = Harness::new();
        h.dispatch("a");
        assert_eq!(h.editor.lock().unwrap().get_text(), "a");
        h.dispatch("b");
        assert_eq!(h.editor.lock().unwrap().get_text(), "ab");
    }

    #[test]
    fn submit_clears_editor_and_invokes_callback() {
        let h = Harness::new();
        let submitted = Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = submitted.clone();
        lock_editor(&h.editor).set_on_submit(Some(Box::new(move |text: &str| {
            s.lock().unwrap().push(text.to_string());
        })));
        h.set_text("hello");
        h.dispatch("\r");
        assert_eq!(*submitted.lock().unwrap(), vec!["hello".to_string()]);
        assert_eq!(h.editor.lock().unwrap().get_text(), "");
    }

    // --- CustomEditor prompt history keybindings
    //     (custom-editor-history-keybindings.test.ts @ 4181f66, 16ad96ae8) ---

    #[test]
    fn gives_an_explicit_history_binding_precedence_over_model_cycling() {
        use rpi_tui::keybindings::{
            KeyBindingValue as TuiKeyBindingValue, KeybindingsConfig as TuiKeybindingsConfig,
        };

        let _guard = KEYBINDINGS_LOCK.lock().unwrap();

        // Install the full table with the history actions user-bound
        // (mirror of `install_global_keybindings` with a user config).
        // Re-installable: other test binaries' helpers reinstall the default
        // global, so the dispatch below re-installs right before each key.
        let install_custom = || {
            let definitions: Vec<(String, rpi_tui::keybindings::KeybindingDefinition)> =
                crate::core::keybindings::keybinding_definitions()
                    .iter()
                    .map(|(id, definition)| {
                        (
                            id.clone(),
                            rpi_tui::keybindings::KeybindingDefinition {
                                default_keys: match &definition.default_keys {
                                    crate::core::keybindings::KeyBindingValue::Single(key) => {
                                        TuiKeyBindingValue::Single(key.clone())
                                    }
                                    crate::core::keybindings::KeyBindingValue::Multiple(keys) => {
                                        TuiKeyBindingValue::Multiple(keys.clone())
                                    }
                                },
                                description: Some(definition.description),
                            },
                        )
                    })
                    .collect();
            let mut user_bindings = TuiKeybindingsConfig::new();
            user_bindings.insert(
                "tui.editor.historyPrevious".to_string(),
                TuiKeyBindingValue::Single("ctrl+p".to_string()),
            );
            user_bindings.insert(
                "tui.editor.historyNext".to_string(),
                TuiKeyBindingValue::Single("ctrl+n".to_string()),
            );
            rpi_tui::keybindings::set_keybindings(rpi_tui::keybindings::KeybindingsManager::new(
                definitions,
                user_bindings,
            ));
        };

        install_custom();
        let tui = TuiHandle::from_main(TuiMainScreen::new(Box::new(
            super::super::test_support::TestTerminal::new(),
        )));
        let editor = Arc::new(Mutex::new(CustomEditor::new(
            tui.clone(),
            EditorTheme {
                border_color: Box::new(|text: &str| text.to_string()),
                select_list: Arc::new(rpi_tui::components::select_list::SelectListTheme::identity()),
            },
            EditorOptions::default(),
            false,
        )));
        let model_cycles = Arc::new(AtomicUsize::new(0));
        let cycles = model_cycles.clone();
        lock_editor(&editor).on_action(
            "app.model.cycleForward",
            Box::new(move || {
                cycles.fetch_add(1, Ordering::SeqCst);
            }),
        );
        lock_editor(&editor).add_to_history("previous prompt");
        lock_editor(&editor).set_text("draft");

        install_custom();
        lock_editor(&editor).handle_input("\u{10}"); // Ctrl+P
        assert_eq!(lock_editor(&editor).get_text(), "previous prompt");
        assert_eq!(model_cycles.load(Ordering::SeqCst), 0);

        install_custom();
        lock_editor(&editor).handle_input("\u{e}"); // Ctrl+N
        assert_eq!(lock_editor(&editor).get_text(), "draft");

        // Restore the default table (upstream `afterEach`).
        install_keybindings();
    }
}
