//! `InteractiveUiBridge` — TUI-mode extension UI bridge (T15 W4), port of
//! `createExtensionUIContext` (interactive-mode.ts:2150-2205) and the
//! `showExtension*` dialog helpers (:2207-2400).
//!
//! Dialogs mount in place of the editor via the shared `show_selector` /
//! `hide_selector` region swap and resolve through a oneshot; `timeout` is
//! enforced bridge-side (auto-resolve with the default) and displayed by
//! the components' countdown.
//!
//! Declarative-component v1 notes (candidate deviations):
//! - `custom()` mounts the tree in the editor region with focus and resolves
//!   through the declarative `props.done` interaction form (V17-11 FR-B R1:
//!   top-level children with a `done` prop are selectable; Enter resolves with
//!   the selected value, Escape resolves `undefined`). Overlay positioning
//!   (`OverlayOptions`/`OverlayHandle`) is still not supported by rpi-tui; the
//!   full interactive-channel path is the ADR-0024 `ui.mountComponent` family.
//! - `setEditorComponent` mounts the descriptor tree in the editor region
//!   (V17-11 FR-B R3) until a `None` un-set or a superseding dialog; a
//!   declarative tree cannot handle input.
//! - `addAutocompleteProvider` takes the declarative `{ trigger, items }`
//!   descriptor (V17-11 FR-B R4) and rebuilds the editor's provider.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use rpi_ext_host::api::{
    ExtensionWidgetOptions, NotifyType, SetThemeResult, TerminalInputHandler, TerminalInputResult,
    ThemeInfo, UiBlockedKind, UiBridge, UiDialogOptions, UiOutputError, Unsubscribe, WidgetContent,
    WidgetPlacement, WorkingIndicatorOptions,
};
use rpi_ext_host::interactive_ui::{
    ComponentEvent, ComponentFrame, ComponentHandle, InteractiveUiError, InteractiveUiErrorKind,
    MountOptions,
};
use rpi_ext_host::types::ComponentTree;
use rpi_tui::tui::{Component, Focusable};
use serde_json::Value;
use tokio::sync::oneshot;

use super::{InteractiveUi, lock};
use crate::modes::interactive::component_tree::component_from_tree;
use crate::modes::interactive::components::ExtensionCustomComponent;
use crate::modes::interactive::components::extension_editor::ExtensionEditorComponent;
use crate::modes::interactive::components::extension_input::ExtensionInputComponent;
use crate::modes::interactive::components::extension_selector::{
    ExtensionSelectorComponent, ExtensionSelectorOptions,
};
use crate::modes::interactive::program_status::{BlockedStatus, dialog_blocked_status};
use rpi_tui::program_status::ProgramStatusKind;

fn sanitized_terminal_title(title: &str) -> String {
    rpi_tui::terminal::replace_control_characters(title)
}

/// TUI entry wrapper forwarding component calls and focus (the
/// startup_ui.rs `SelectorRegion` pattern).
struct DialogRegion<C: Component>(Arc<Mutex<C>>);

impl<C: Component + Send> Component for DialogRegion<C> {
    fn render(&self, width: usize) -> Vec<String> {
        lock(&self.0).render(width)
    }
    fn handle_input(&mut self, data: &str) {
        lock(&self.0).handle_input(data);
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

impl<C: Component + Send> Focusable for DialogRegion<C> {
    fn focused(&self) -> bool {
        true
    }
    fn set_focused(&mut self, _focused: bool) {}
}

/// The interactive bridge. Holds the UI weakly (the UI owns the session,
/// which owns the runner → host → bridge).
pub struct InteractiveUiBridge {
    ui: Weak<InteractiveUi>,
    /// Widget key → (below_editor, child address) for identity removal.
    widgets: Mutex<HashMap<String, (bool, usize)>>,
    /// Widget key → last pushed (content, options) — the replay source for
    /// theme changes (TE11 FR-E.3): pushed widget components bake the
    /// current theme's ANSI codes into their text, so a theme swap has to
    /// rebuild them from the archived trees.
    widget_archive: Mutex<HashMap<String, (WidgetContent, Option<ExtensionWidgetOptions>)>>,
    editor_component: Mutex<Option<ComponentTree>>,
    /// The component currently mounted by `set_editor_component` (the
    /// guarded-close identity for the un-set path, V17-11 FR-B R3).
    editor_component_entry: Mutex<Option<super::SharedComponent>>,
    working_indicator: Mutex<Option<WorkingIndicatorOptions>>,
    next_input_listener: AtomicU64,
}

impl InteractiveUiBridge {
    pub fn new(ui: &Arc<InteractiveUi>) -> Self {
        InteractiveUiBridge {
            ui: Arc::downgrade(ui),
            widgets: Mutex::new(HashMap::new()),
            widget_archive: Mutex::new(HashMap::new()),
            editor_component: Mutex::new(None),
            editor_component_entry: Mutex::new(None),
            working_indicator: Mutex::new(None),
            next_input_listener: AtomicU64::new(0),
        }
    }

    fn ui(&self) -> Option<Arc<InteractiveUi>> {
        self.ui.upgrade()
    }

    /// The live UI or a structured `protocolError` when the bridge outlived
    /// it (extension host teardown) — never a panic (R-U6.2).
    fn detached(&self) -> Result<Arc<InteractiveUi>, InteractiveUiError> {
        self.ui().ok_or_else(|| {
            InteractiveUiError::new(
                InteractiveUiErrorKind::ProtocolError,
                "interactive UI bridge is detached (the TUI is gone)",
            )
        })
    }

    /// The live `InteractiveUi` — the L0 escape hatch for built-in native
    /// extensions (llama.cpp manager mounts its native view).
    pub fn interactive_ui(&self) -> Option<Arc<InteractiveUi>> {
        self.ui()
    }

    /// Mount a dialog in the editor region and await its resolution; a
    /// timeout auto-resolves with `None` and closes the dialog
    /// (interactive-mode.ts:2226-2258).
    async fn mount_dialog(
        &self,
        entry: super::SharedComponent,
        opts: Option<UiDialogOptions>,
        rx: oneshot::Receiver<Option<String>>,
        blocked: BlockedStatus,
    ) -> Option<String> {
        let ui = self.ui()?;
        // ADR-0024 C1 (R-U2.2) / ADR-0041: the dialog joins the selector
        // stack, blurs the active interactive component on the 0→1 dialog
        // transition and restores it when the last dialog closes. The same
        // frame carries the OSC 7501 blocked report
        // (interactive-mode.ts:2729).
        ui.show_dialog(entry.clone(), blocked);
        let result = match opts.and_then(|o| o.timeout) {
            Some(ms) if ms > 0 => {
                match tokio::time::timeout(std::time::Duration::from_millis(ms), rx).await {
                    Ok(received) => received.ok().flatten(),
                    Err(_) => None,
                }
            }
            _ => rx.await.ok().flatten(),
        };
        // M3/ADR-0041: `hide_selector_if_current` removes exactly this
        // frame from the stack. A superseded (non-top) dialog only drops its
        // frame; a top dialog restores the previous frame (or the editor),
        // and the dialog/focus/blocked state is reconciled by the stack.
        if let Some(ui) = self.ui() {
            ui.hide_selector_if_current(&entry);
        }
        result
    }

    /// Shared `showExtensionSelector` body with the blocked report
    /// (interactive-mode.ts:2690-2745).
    async fn show_extension_selector(
        &self,
        title: &str,
        options: &[String],
        opts: Option<UiDialogOptions>,
        blocked: BlockedStatus,
    ) -> Option<String> {
        let ui = self.ui()?;
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let selector = Arc::new(Mutex::new(ExtensionSelectorComponent::new(
            Arc::clone(&lock(&ui.theme)),
            Some(title.to_owned()),
            options.to_vec(),
            {
                let tx = tx.clone();
                Box::new(move |selected: Option<String>| {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(selected);
                    }
                })
            },
            {
                let tx = tx.clone();
                Box::new(move || {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(None);
                    }
                })
            },
            Some(ExtensionSelectorOptions {
                render_handle: Some(ui.render_handle.clone()),
                timeout_ms: opts.and_then(|o| o.timeout),
                on_toggle_tools_expanded: None,
            }),
        )));
        let entry = super::shared_component_from_boxed(Box::new(DialogRegion(selector)));
        self.mount_dialog(entry, opts, rx, blocked).await
    }

    /// Build the component for a widget content against the CURRENT theme
    /// and mount it into its placement container, replacing any existing
    /// entry under the same key.
    ///
    /// V13-05 (FR-A): the swap is atomic per container — the component tree
    /// is built BEFORE touching any container lock, and the swap happens
    /// inside one critical section, so no render deadline can capture a
    /// frame with the widget missing. Cross-container placement changes go
    /// **add-then-remove** (the widget appears in the new container before
    /// it leaves the old one): a duplicate for one frame is imperceptible,
    /// a missing frame is not. A same-container re-mount replaces the old
    /// child **in place** (rpi#27): upstream `Map.set` on an existing key
    /// keeps its insertion position, so the widget's render order among
    /// the container's children must not change — remove+append made two
    /// belowEditor widgets swap order on every re-mount (the last setter
    /// sank below the others). `remove_child_by_address` is a retain-filter
    /// and `child_index_by_address` returns `None` for an already-vacated
    /// address — both no-ops for stale entries.
    /// Lock order: `widgets` (address book) take → container lock(s) →
    /// `widgets` write; the two are never held simultaneously.
    fn mount_widget(
        &self,
        ui: &Arc<InteractiveUi>,
        key: &str,
        content: Option<&WidgetContent>,
        options: Option<&ExtensionWidgetOptions>,
    ) {
        // FR-A R1: build the component (theme baking) before any container
        // lock — the build is millisecond-grade and must not extend a
        // critical section.
        // V110-04 R110-TE59 (rpiv-mono v2.16.0 #323): a widget that asked
        // for heading clicks reports a plain left click on its first row on
        // the extension bus; the extension toggles itself.
        let heading_click = options.is_some_and(|options| options.on_heading_click);
        let heading_bus = heading_click
            .then(|| lock(&ui.extension_event_bus).clone())
            .flatten();
        let heading_key = heading_click.then(|| key.to_owned());
        let built = content.map(|content| match content {
            WidgetContent::Lines(lines) => {
                let mut column = rpi_tui::components::r#box::Box::new(0, 0, None);
                for line in lines {
                    // A blank widget line must still occupy a row: `Text`
                    // renders whitespace-only input as zero lines
                    // ("Don't render anything if there's no actual text"),
                    // which silently drops the row. Most visibly, the todo
                    // overlay's trailing spacer (`withTrailingSpacer`)
                    // exists to keep the panel off the editor's top
                    // border; mounting it as `Text` glued the last "└─"
                    // row straight onto the input box. Blank lines mount
                    // as `Spacer(1)` so every array entry renders exactly
                    // one row.
                    if line.trim().is_empty() {
                        column.add_child(Box::new(rpi_tui::components::spacer::Spacer::new(1)));
                    } else {
                        column.add_child(Box::new(rpi_tui::components::text::Text::new(
                            line.clone(),
                            0,
                            0,
                            None,
                        )));
                    }
                }
                let boxed: Box<dyn rpi_tui::tui::Component> =
                    match (heading_bus.clone(), heading_key.clone()) {
                        (Some(bus), Some(key)) => {
                            Box::new(rpi_tui::components::mouse_region::MouseRegion::new(
                                super::shared_component_from_boxed(Box::new(column)),
                                Box::new(move |event: &rpi_tui::tui::TuiMouseEvent| {
                                    // Only an unmodified left click on the heading row
                                    // (row 0) counts; task rows, modified clicks,
                                    // drags, wheels and press/release stay with the
                                    // transcript's selection, scrolling and bindings.
                                    if event.event_type != rpi_tui::tui::TuiMouseEventType::Click
                                        || event.button != rpi_tui::tui::TuiMouseButton::Left
                                        || event.shift
                                        || event.alt
                                        || event.ctrl
                                        || event.y != 0
                                    {
                                        return None;
                                    }
                                    bus.emit(
                                        rpi_ext_host::api::EVENT_WIDGET_HEADING_CLICK,
                                        serde_json::json!({ "key": key }),
                                    );
                                    Some(rpi_tui::tui::TuiMouseEventResult {
                                        handled: true,
                                        ..Default::default()
                                    })
                                }),
                            ))
                        }
                        _ => Box::new(column),
                    };
                boxed
            }
            WidgetContent::Component(tree) => {
                component_from_tree(tree, &Arc::clone(&lock(&ui.theme)))
            }
        });
        let below = matches!(
            options.and_then(|o| o.placement),
            Some(WidgetPlacement::BelowEditor)
        );

        // Take the previous address-book entry: container operations below
        // run against this taken entry (R4: address book update happens
        // around the container swap, never while a container lock is held).
        let previous = lock(&self.widgets).remove(key);

        let Some(built) = built else {
            // Removal (`set_widget(key, None)`): drop the old entry from its
            // container in one critical section.
            if let Some((old_below, address)) = previous {
                let container = if old_below {
                    &ui.widgets_below
                } else {
                    &ui.widgets_above
                };
                let mut container = lock(container);
                super::remove_child_by_address(&mut container, address);
            }
            ui.render_handle.request_render();
            return;
        };

        let same_placement = previous
            .as_ref()
            .map(|(old_below, _)| *old_below == below)
            .unwrap_or(false);
        let new_address = match (previous, same_placement) {
            // Same-container path — STRICT atomicity (FR-A R2) + position
            // preservation (rpi#27): swap the old child out at ITS index
            // inside ONE container lock scope, so no render deadline can
            // capture a frame with the widget missing, and a same-key
            // re-mount does not sink to the container end (upstream
            // `Map.set` keeps the key's insertion position). A stale
            // address (concurrently vacated) falls back to append —
            // identical to a first mount.
            (Some((_old_below, address)), true) => {
                let container = if below {
                    &ui.widgets_below
                } else {
                    &ui.widgets_above
                };
                let mut container = lock(container);
                let new_address = match super::child_index_by_address(&container, address) {
                    Some(index) => {
                        container.children.replace(index, built);
                        super::child_address(&*container.children[index])
                    }
                    // Stale address (vacated by a concurrent removal):
                    // fall back to append — identical to a first mount.
                    None => {
                        container.add_child(built);
                        super::child_address(&**container.children.last().expect("just pushed"))
                    }
                };
                (below, new_address)
            }
            // Cross-container placement change — ADD-THEN-REMOVE (FR-A R3):
            // the widget lands in the new container before it leaves the
            // old one. A duplicate frame is imperceptible; add-then-remove
            // guarantees there is never a MISSING frame (remove-then-add
            // would show one).
            (Some((old_below, old_address)), false) => {
                debug_assert_ne!(old_below, below);
                let new_container = if below {
                    &ui.widgets_below
                } else {
                    &ui.widgets_above
                };
                // M1: the new child's address is read INSIDE the add's
                // critical section. A separate re-lock of the container
                // could observe another writer's child (a concurrent
                // `set_widget` for a different key, or `retheme_widgets`
                // on the driver thread) — recording THEIR address in the
                // book would make a later swap remove the wrong widget and
                // leak ours. The same-container and first-mount arms above
                // already read the address under the add's guard.
                let address = {
                    let mut container = lock(new_container);
                    container.add_child(built);
                    super::child_address(&**container.children.last().expect("just pushed"))
                };
                let old_container = if old_below {
                    &ui.widgets_below
                } else {
                    &ui.widgets_above
                };
                {
                    let mut container = lock(old_container);
                    // retain() is a no-op when the address is already gone.
                    super::remove_child_by_address(&mut container, old_address);
                }
                (below, address)
            }
            // No previous entry — plain first mount.
            (None, _) => {
                let container = if below {
                    &ui.widgets_below
                } else {
                    &ui.widgets_above
                };
                let mut container = lock(container);
                container.add_child(built);
                let address =
                    super::child_address(&**container.children.last().expect("just pushed"));
                (below, address)
            }
        };
        // R4: address book update after the container swap; the two are
        // never held simultaneously.
        lock(&self.widgets).insert(key.to_owned(), new_address);
        ui.render_handle.request_render();
    }

    /// Rebuild every mounted widget against the current theme (TE11
    /// FR-E.3). Widget components bake theme ANSI codes into their text at
    /// mount time, so a theme switch leaves them stale; replaying the
    /// archived pushes rebuilds them without the extensions' involvement.
    /// Called from [`crate::modes::interactive::InteractiveUi::apply_theme`].
    pub(crate) fn retheme_widgets(&self) {
        let Some(ui) = self.ui() else {
            return;
        };
        let archived: Vec<(String, WidgetContent, Option<ExtensionWidgetOptions>)> =
            lock(&self.widget_archive)
                .iter()
                .map(|(key, (content, options))| (key.clone(), content.clone(), *options))
                .collect();
        for (key, content, options) in archived {
            self.mount_widget(&ui, &key, Some(&content), options.as_ref());
        }
    }
}

/// `opts?.blockedKind ?? <default>` (interactive-mode.ts:2976/2990/3036 @
/// fb0fe823): the extension's kind, else the per-method default.
fn blocked_kind_or(
    opts: Option<&UiDialogOptions>,
    default: ProgramStatusKind,
) -> ProgramStatusKind {
    match opts.and_then(|opts| opts.blocked_kind) {
        Some(UiBlockedKind::Permission) => ProgramStatusKind::Permission,
        Some(UiBlockedKind::Question) => ProgramStatusKind::Question,
        Some(UiBlockedKind::Auth) => ProgramStatusKind::Auth,
        None => default,
    }
}

#[async_trait]
impl UiBridge for InteractiveUiBridge {
    /// `showExtensionSelector` (interactive-mode.ts:2207-2260).
    async fn select(
        &self,
        title: &str,
        options: &[String],
        opts: Option<UiDialogOptions>,
    ) -> Option<String> {
        // `dialogBlockedStatus(opts?.blockedKind ?? "question", title)`
        // (interactive-mode.ts:2976 @ fb0fe823).
        let kind = blocked_kind_or(opts.as_ref(), ProgramStatusKind::Question);
        self.show_extension_selector(title, options, opts, dialog_blocked_status(kind, title))
            .await
    }

    /// `showExtensionConfirm` (interactive-mode.ts:2262-2269): a Yes/No
    /// selector over `"{title}\n{message}"`; the blocked report is
    /// `permission` with just the title.
    async fn confirm(&self, title: &str, message: &str, opts: Option<UiDialogOptions>) -> bool {
        let combined = format!("{title}\n{message}");
        let kind = blocked_kind_or(opts.as_ref(), ProgramStatusKind::Permission);
        self.show_extension_selector(
            &combined,
            &["Yes".to_owned(), "No".to_owned()],
            opts,
            dialog_blocked_status(kind, title),
        )
        .await
        .as_deref()
            == Some("Yes")
    }

    /// `showExtensionInput` (interactive-mode.ts:2282-2330).
    async fn input(
        &self,
        title: &str,
        placeholder: Option<&str>,
        opts: Option<UiDialogOptions>,
    ) -> Option<String> {
        let ui = self.ui()?;
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let input = Arc::new(Mutex::new(ExtensionInputComponent::new(
            Arc::clone(&lock(&ui.theme)),
            title.to_owned(),
            placeholder.map(str::to_owned),
            {
                let tx = tx.clone();
                Box::new(move |value: &str| {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(Some(value.to_owned()));
                    }
                })
            },
            {
                let tx = tx.clone();
                Box::new(move || {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(None);
                    }
                })
            },
            None,
        )));
        let entry = super::shared_component_from_boxed(Box::new(DialogRegion(input)));
        let kind = blocked_kind_or(opts.as_ref(), ProgramStatusKind::Question);
        self.mount_dialog(entry, opts, rx, dialog_blocked_status(kind, title))
            .await
    }

    /// `showExtensionEditor` (interactive-mode.ts:2332-2400).
    async fn editor(&self, title: &str, prefill: Option<&str>) -> Option<String> {
        let ui = self.ui()?;
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let editor = Arc::new(Mutex::new(ExtensionEditorComponent::new(
            ui.ui.clone(),
            Arc::clone(&lock(&ui.theme)),
            title.to_owned(),
            prefill.map(str::to_owned),
            {
                let tx = tx.clone();
                Box::new(move |value: &str| {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(Some(value.to_owned()));
                    }
                })
            },
            {
                let tx = tx.clone();
                Box::new(move || {
                    if let Some(tx) = lock(&tx).take() {
                        let _ = tx.send(None);
                    }
                })
            },
            None,
        )));
        let entry = super::shared_component_from_boxed(Box::new(DialogRegion(editor)));
        self.mount_dialog(
            entry,
            None,
            rx,
            dialog_blocked_status(ProgramStatusKind::Question, title),
        )
        .await
    }

    /// `notify` (interactive-mode.ts:2177-2185 area): non-blocking status
    /// lines — info → status, warning/error → their styled variants.
    fn notify(&self, message: &str, kind: NotifyType) {
        if let Some(ui) = self.ui() {
            match kind {
                NotifyType::Info => ui.show_status(message),
                NotifyType::Warning => ui.show_warning(message),
                NotifyType::Error => ui.show_error(message),
            }
        }
    }

    /// `ui.emitText` (rpi additive, ADR-0040 / V18-02): TUI command text
    /// output goes through the same notification surface. `validate_only`
    /// reports the channel without producing output.
    fn emit_text(&self, text: &str, validate_only: bool) -> Result<(), UiOutputError> {
        if validate_only {
            return Ok(());
        }
        self.notify(text, NotifyType::Info);
        Ok(())
    }

    /// `ui.emitStructured` (rpi additive, ADR-0039 / V18-10): TUI command
    /// output stays on the notification surface. `usageText` is shown as is;
    /// `usageReport` is pretty-printed into the notification body. The
    /// notification is not a machine channel; RPC/json/print carry the
    /// structured frame.
    fn emit_structured(
        &self,
        method: &str,
        data: &Value,
        validate_only: bool,
    ) -> Result<(), UiOutputError> {
        if validate_only {
            return Ok(());
        }
        match method {
            "usageText" => {
                let text = data.as_str().ok_or(UiOutputError::InvalidRequest)?;
                self.notify(text, NotifyType::Info);
            }
            "usageReport" => {
                let text = serde_json::to_string_pretty(data)
                    .map_err(|_| UiOutputError::InvalidRequest)?;
                self.notify(&text, NotifyType::Info);
            }
            _ => return Err(UiOutputError::InvalidRequest),
        }
        Ok(())
    }

    /// `ui.hasOverlay` (ADR-0041 / V18-02): the real session overlay stack.
    fn has_overlay(&self) -> rpi_ext_host::api::HasOverlayState {
        self.ui()
            .map_or_else(rpi_ext_host::api::HasOverlayState::default, |ui| {
                ui.has_overlay()
            })
    }

    /// `onTerminalInput` (interactive-mode.ts:2187-2205 area) via the Tui
    /// input-listener registry (tui.ts:651-658). The handler is also stored
    /// in `extension_input_listeners` for re-registration during
    /// `switch_tui_mode` (interactive-mode.ts:2303-2318).
    fn on_terminal_input(&self, handler: TerminalInputHandler) -> Unsubscribe {
        let Some(ui) = self.ui() else {
            return Box::new(|| {});
        };
        let _ = self.next_input_listener.fetch_add(1, Ordering::Relaxed);
        let handler_arc: Arc<dyn Fn(String) -> Option<TerminalInputResult> + Send + Sync> =
            Arc::clone(&handler);
        let id = ui.ui.add_input_listener(Box::new(move |data: &str| {
            handler(data.to_owned()).map(|result: TerminalInputResult| {
                rpi_tui::tui::TuiInputListenerResult {
                    consume: result.consume.unwrap_or(false),
                    data: result.data,
                }
            })
        }));
        // Track for rebind on switch_tui_mode (interactive-mode.ts:2306-2307).
        lock(&ui.extension_input_listeners).push((id, handler_arc));
        let ui_weak = Arc::downgrade(&ui);
        let tui = ui.ui.clone();
        Box::new(move || {
            tui.remove_input_listener(id);
            if let Some(ui) = ui_weak.upgrade() {
                lock(&ui.extension_input_listeners).retain(|(lid, _)| *lid != id);
            }
        })
    }

    /// `setStatus` — footer extension status; `None` clears.
    fn set_status(&self, key: &str, text: Option<&str>) {
        if let Some(ui) = self.ui() {
            match text {
                Some(text) => ui.footer_data.set_extension_status(key, text),
                None => ui.footer_data.remove_extension_status(key),
            }
            lock(&ui.footer).invalidate();
            ui.render_handle.request_render();
        }
    }

    /// `setWorkingMessage`; `None` restores the default
    /// (interactive-mode.ts:347, 1181-1186).
    fn set_working_message(&self, message: Option<&str>) {
        if let Some(ui) = self.ui() {
            *lock(&ui.working_message) = message.map(str::to_owned);
            ui.refresh_working_indicator(lock(&self.working_indicator).clone());
        }
    }

    fn set_working_visible(&self, visible: bool) {
        if let Some(ui) = self.ui() {
            ui.working_visible
                .store(visible, std::sync::atomic::Ordering::Relaxed);
            ui.refresh_working_indicator(lock(&self.working_indicator).clone());
        }
    }

    /// `setWorkingIndicator`; `None` restores the default spinner
    /// (types.ts:155-163).
    fn set_working_indicator(&self, options: Option<WorkingIndicatorOptions>) {
        if let Some(ui) = self.ui() {
            *lock(&self.working_indicator) = options.clone();
            ui.refresh_working_indicator(options);
        }
    }

    fn set_hidden_thinking_label(&self, label: Option<&str>) {
        if let Some(ui) = self.ui() {
            *lock(&ui.hidden_thinking_label) = label
                .map(str::to_owned)
                .unwrap_or_else(|| "Thinking...".to_owned());
        }
    }

    /// `setWidget` (interactive-mode.ts:2190s): keyed entries above/below
    /// the editor; `None` removes.
    fn set_widget(
        &self,
        key: &str,
        content: Option<WidgetContent>,
        options: Option<ExtensionWidgetOptions>,
    ) {
        let Some(ui) = self.ui() else {
            return;
        };
        self.mount_widget(&ui, key, content.as_ref(), options.as_ref());
        // Archive the push (or forget the removal) for theme replay
        // (TE11 FR-E.3).
        let mut archive = lock(&self.widget_archive);
        match content {
            Some(content) => {
                archive.insert(key.to_owned(), (content, options));
            }
            None => {
                archive.remove(key);
            }
        }
    }

    /// `setFooter` — declarative tree replaces the built-in footer region;
    /// `None` restores it.
    fn set_footer(&self, component: Option<ComponentTree>) {
        if let Some(ui) = self.ui() {
            let region = lock(&ui.footer_region).clone();
            if let Some(region) = region {
                ui.swap_region_component(&region, component, &ui.custom_footer);
            }
        }
    }

    /// `setHeader` — same swap against the header region.
    fn set_header(&self, component: Option<ComponentTree>) {
        if let Some(ui) = self.ui() {
            let region = lock(&ui.header_region).clone();
            if let Some(region) = region {
                ui.swap_region_component(&region, component, &ui.custom_header);
            }
        }
    }

    /// `setTitle` — terminal window/tab title.
    fn set_title(&self, title: &str) {
        if let Some(ui) = self.ui() {
            let title = sanitized_terminal_title(title);
            ui.ui.with_terminal(|terminal| terminal.set_title(&title));
        }
    }

    /// `custom` (interactive-mode.ts:2966 `showExtensionCustom`): mount the
    /// declarative tree with keyboard focus and resolve through the
    /// `props.done` interaction form (V17-11 FR-B R1). A tree without
    /// selectable rows stays mounted until Escape; the caller's `done` value
    /// is the JSON carried by the selected row's `done` prop.
    async fn custom(&self, component: ComponentTree, options: Option<Value>) -> Option<Value> {
        let ui = self.ui()?;
        let options = options.unwrap_or(Value::Null);
        let overlay = options
            .get("overlay")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let blocked = options.get("blocked").map(|blocked| BlockedStatus {
            kind: match blocked
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("question")
            {
                "permission" => ProgramStatusKind::Permission,
                "auth" => ProgramStatusKind::Auth,
                _ => ProgramStatusKind::Question,
            },
            message: blocked
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        });
        let (tx, rx) = oneshot::channel();
        let dialog = Arc::new(Mutex::new(ExtensionCustomComponent::new(
            Arc::clone(&lock(&ui.theme)),
            &component,
            tx,
        )));
        let entry = super::shared_component_from_boxed(Box::new(DialogRegion(dialog)));
        let overlay_id = if overlay {
            let handle = ui.ui.show_overlay(entry.clone(), None);
            Some(ui.register_extension_overlay(handle, blocked))
        } else {
            ui.show_dialog_with_blocked(entry.clone(), blocked);
            None
        };
        let result = rx.await.ok().flatten();
        if let Some(ui) = self.ui() {
            if let Some(id) = overlay_id {
                ui.close_extension_overlay(id);
            } else {
                // `done()`/dispose closes only this frame; a superseded
                // dialog drops its frame without closing the replacement.
                ui.hide_selector_if_current(&entry);
            }
        }
        result
    }

    /// `pasteToEditor` — full paste handling (large-content collapse).
    fn paste_to_editor(&self, text: &str) {
        if let Some(ui) = self.ui() {
            lock(&ui.editor).paste_text(text);
            ui.render_handle.request_render();
        }
    }

    fn set_editor_text(&self, text: &str) {
        if let Some(ui) = self.ui() {
            lock(&ui.editor).set_text(text);
            ui.render_handle.request_render();
        }
    }

    fn get_editor_text(&self) -> String {
        self.ui()
            .map(|ui| lock(&ui.editor).get_text())
            .unwrap_or_default()
    }

    /// `addAutocompleteProvider` (types.ts:224, interactive-mode.ts:2659-2662):
    /// V17-11 FR-B R4 — the opaque descriptor is the declarative
    /// `{ trigger, items }` source; registering it rebuilds the editor's
    /// autocomplete provider (upstream `setupAutocompleteProvider()`).
    fn add_autocomplete_provider(&self, provider: Value) {
        let Some(ui) = self.ui() else {
            return;
        };
        match serde_json::from_value::<rpi_ext_host::types::AutocompleteProviderDescriptor>(
            provider,
        ) {
            Ok(descriptor) if !descriptor.trigger.is_empty() => {
                lock(&ui.autocomplete_providers).push(descriptor);
                super::super::autocomplete::setup_autocomplete(&ui);
            }
            // A descriptor without a trigger character cannot ever match;
            // extensions must be able to detect the no-op (ADR-0007: gaps
            // are not silent).
            Ok(_) => tracing::warn!(
                "extension addAutocompleteProvider: descriptor needs a non-empty trigger; ignored"
            ),
            Err(error) => tracing::warn!(
                "extension addAutocompleteProvider: invalid declarative descriptor: {error}"
            ),
        }
    }

    /// `setEditorComponent` (types.ts:259-262, interactive-mode.ts:2663 →
    /// :2875 `setCustomEditorComponent`): mount the descriptor tree in the
    /// editor region until un-set (V17-11 FR-B R3). The declarative tree does
    /// not handle input; extensions that need a functional editor use the
    /// ADR-0024 interactive UI ABI.
    fn set_editor_component(&self, component: Option<ComponentTree>) {
        let Some(ui) = self.ui() else {
            return;
        };
        *lock(&self.editor_component) = component.clone();
        let previous = lock(&self.editor_component_entry).take();
        // The component is an inline editor-region mount, not a dialog: it
        // must not count for `ui.hasOverlay` (ADR-0041). Replace the
        // previous inline frame instead of stacking another one.
        if let Some(previous) = previous {
            ui.hide_selector_if_current(&previous);
        }
        if let Some(tree) = component {
            let built = component_from_tree(&tree, &Arc::clone(&lock(&ui.theme)));
            let entry = super::shared_component_from_boxed(built);
            if ui.has_open_extension_dialog() {
                ui.defer_inline_selector(entry.clone());
            } else {
                ui.show_inline_selector(entry.clone());
            }
            *lock(&self.editor_component_entry) = Some(entry);
        }
    }

    fn get_editor_component(&self) -> Option<ComponentTree> {
        lock(&self.editor_component).clone()
    }

    /// `theme` getter — the current theme JSON.
    fn theme(&self) -> Value {
        self.ui()
            .map(|ui| {
                let theme = lock(&ui.theme);
                crate::core::themes::theme_json_value(theme.name.as_deref().unwrap_or("dark"))
                    .unwrap_or_else(crate::core::themes::default_theme_json)
            })
            .unwrap_or_else(crate::core::themes::default_theme_json)
    }

    /// `getAllThemes` (themes.ts:880s): built-ins + discovered customs.
    fn get_all_themes(&self) -> Vec<ThemeInfo> {
        crate::core::themes::get_available_themes()
            .into_iter()
            .map(|info| ThemeInfo {
                name: info.name,
                path: info.path.map(|p| p.to_string_lossy().into_owned()),
            })
            .collect()
    }

    fn get_theme(&self, name: &str) -> Option<Value> {
        crate::core::themes::get_theme_by_name(name).map(|theme| {
            crate::core::themes::theme_json_value(theme.name.as_deref().unwrap_or("dark"))
                .unwrap_or_else(crate::core::themes::default_theme_json)
        })
    }

    /// `setTheme` by name or theme JSON object (types.ts:274).
    fn set_theme(&self, theme: Value) -> SetThemeResult {
        let Some(ui) = self.ui() else {
            return SetThemeResult {
                success: false,
                error: Some("UI not available".to_owned()),
            };
        };
        let name = match &theme {
            Value::String(name) => name.clone(),
            Value::Object(_) => theme
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        };
        let resolved = if name.is_empty() {
            None
        } else {
            crate::core::themes::get_theme_by_name(&name)
        };
        match resolved {
            Some(resolved) => {
                ui.apply_theme(Arc::new(resolved));
                // Persist like `/theme` (theme-selector flow).
                if let Some(session) = Some(ui.session()) {
                    session
                        .resource_loader()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .settings_manager_mut()
                        .set_theme(&name);
                }
                SetThemeResult {
                    success: true,
                    error: None,
                }
            }
            None => SetThemeResult {
                success: false,
                error: Some(format!("Theme not found: {name}")),
            },
        }
    }

    fn get_tools_expanded(&self) -> bool {
        self.ui()
            .map(|ui| *lock(&ui.tool_output_expanded))
            .unwrap_or(false)
    }

    fn set_tools_expanded(&self, expanded: bool) {
        if let Some(ui) = self.ui() {
            ui.set_tools_expanded(expanded);
        }
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    // -- Interactive custom UI ABI (ADR-0024; V14-21 C1 native) -----------

    fn supports_interactive_ui(&self) -> bool {
        true
    }

    async fn mount_component(
        &self,
        owner: &str,
        options: MountOptions,
    ) -> Result<ComponentHandle, InteractiveUiError> {
        let ui = self.detached()?;
        let mount: Arc<dyn super::component_registry::ComponentMountPoint> =
            Arc::new(super::UiMountPoint::new(&ui));
        ui.component_registry.mount(owner, options, mount)
    }

    async fn poll_component(
        &self,
        owner: &str,
        handle: ComponentHandle,
    ) -> Result<ComponentEvent, InteractiveUiError> {
        let ui = self.detached()?;
        ui.component_registry.poll(owner, handle).await
    }

    fn render_component(
        &self,
        owner: &str,
        handle: ComponentHandle,
        frame: ComponentFrame,
    ) -> Result<(), InteractiveUiError> {
        self.detached()?
            .component_registry
            .render(owner, handle, frame)
    }

    fn set_component_hidden(
        &self,
        owner: &str,
        handle: ComponentHandle,
        hidden: bool,
    ) -> Result<(), InteractiveUiError> {
        self.detached()?
            .component_registry
            .set_hidden(owner, handle, hidden)
    }

    fn wake_component(
        &self,
        owner: &str,
        handle: ComponentHandle,
    ) -> Result<(), InteractiveUiError> {
        // V14-22 C2 (R-U5.2): queue a `render` event for a parked poll. The
        // registry queue + `Notify` are thread-safe, so a native guest may
        // call this from any thread; wasm guests use `tickMs` instead
        // (design §4.4, enforced at the dispatch layer).
        self.detached()?.component_registry.wake(owner, handle)
    }

    fn abort_active_component(
        &self,
        owner: &str,
        reason: rpi_ext_host::interactive_ui::DisposeReason,
    ) -> Option<ComponentHandle> {
        // C2 carrier-failure seam (R-U6.2): the wasm guest died mid-component
        // (fuel/trap); force-unmount without protocol delivery. Weak UI keeps
        // this safe during teardown.
        self.ui()
            .and_then(|ui| ui.component_registry.abort_owner(owner, reason))
    }

    fn begin_forced_dispose(
        &self,
        owner: Option<&str>,
        reason: rpi_ext_host::interactive_ui::DisposeReason,
    ) -> Option<ComponentHandle> {
        // C3 host-forced dispose seam (R-U1.5): deliver `dispose{reason}`
        // plus the grace window (tool abort is owner-scoped; session
        // shutdown / extension unload dispose the active component).
        let ui = self.ui()?;
        match owner {
            Some(owner) => ui.component_registry.dispose_owner(owner, reason),
            None => ui.component_registry.dispose_active(reason),
        }
    }

    fn dispose_component(
        &self,
        owner: &str,
        handle: ComponentHandle,
    ) -> Result<(), InteractiveUiError> {
        self.detached()?.component_registry.dispose(owner, handle)
    }

    async fn edit_external(
        &self,
        _owner: &str,
        text: &str,
        language: Option<&str>,
    ) -> Result<Option<String>, InteractiveUiError> {
        // R-U11 (V14-23 C3): host external editor. Reuses the `Ctrl+G` flow
        // (settings chain, TUI stop/start); failures are structured errors
        // that never block the TUI (R-U11.2).
        let ui = self.detached()?;
        ui.edit_text_external(text, language).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_title_cannot_inject_control_sequences() {
        assert_eq!(sanitized_terminal_title("plain"), "plain");
        assert_eq!(sanitized_terminal_title("bad\nname\u{7}"), "bad name ");
        assert_eq!(
            sanitized_terminal_title("\u{1b}]0;other\u{7}"),
            " ]0;other "
        );
        assert_eq!(sanitized_terminal_title("\u{1b}[<0;31mred"), " [<0;31mred");
        assert_eq!(sanitized_terminal_title("a\n\u{7}\u{85}b"), "a b");
    }
}
