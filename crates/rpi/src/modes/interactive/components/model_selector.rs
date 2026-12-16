//! Model selector — port of
//! `packages/coding-agent/src/modes/interactive/components/model-selector.ts`
//! @ pi 0.82.1 (2efa728).
//!
//! Intentional differences:
//! - The theme, runtime and callbacks are injected explicitly; upstream
//!   reads the global `theme` (theme.ts:799-816) and the
//!   `settingsManager` constructor argument. The upstream
//!   `settingsManager.setDefaultModelAndProvider(model.provider, model.id)`
//!   (model-selector.ts:351-356) becomes the `save_default` callback — the
//!   integration layer owns the settings manager.
//! - The mutable list state (model-selector.ts:48-66) lives behind an
//!   `Arc<Mutex<..>>` shared with the background refresh task: the refresh
//!   completes on a spawned task (upstream mutates the component after
//!   `await modelRuntime.refresh(...)`), and Rust cannot borrow the
//!   component from a spawned future — same pattern as bash-execution's
//!   shared `Loader`.
//! - The 15 s aggregate timeout (model-selector.ts:72/184-192) is enforced
//!   through a `CancellationToken` waiter on `refresh_catalogs_shared`
//!   (V17-08 #63): on timeout the waiter aborts and the cached list stays
//!   (`aborted: true` instead of the upstream AbortError rejection —
//!   §7.3). `close` cancels the waiter on teardown.
//! - Upstream reports per-catalog refresh errors from `result.errors`
//!   (model-selector.ts:197-200); the port reports
//!   `ModelRuntime::get_error()` instead (the local `refresh` returns no
//!   error map).
//! - Provider ordering uses `str::cmp` (code-point order) where upstream
//!   uses `localeCompare` (model-selector.ts:243 @ b4afdddf). The shipping
//!   provider ids are lowercase ASCII and sort identically under the
//!   `en-US`/`zh-CN`/`en`/`de-DE` collations checked for V18-09; a
//!   mixed-case custom provider id can order differently. Kept as a
//!   documented difference (V18-09), not part of the rpi#76 fix.
//! - The `searchInput.onSubmit` handler (model-selector.ts:112-117) is
//!   unreachable: the component intercepts `tui.select.confirm` before the
//!   input ever sees Enter, so the port leaves it unset (the confirm branch
//!   selects the same item).
//! - List rows are truncated to the render width with `...` (same idiom as
//!   config-selector.rs); upstream `Text` children wrap instead.
//! - The current-model marker is a suffix (`id [provider] ✓`) where upstream
//!   prefixes it next to the cursor (`→ ✓ id [provider]`, model-selector.ts:325-329
//!   @ b4afdddf); the selection cursor and the ` · default` badge text match
//!   upstream.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rpi_ai::models::models_are_equal;
use rpi_ai::types::{Model, ModelThinkingLevel};
use rpi_tui::components::input::Input;
use rpi_tui::components::text::Text;
use rpi_tui::fuzzy::fuzzy_filter_with_penalty;
use rpi_tui::keybindings::get_keybindings;
use rpi_tui::tui::{Component, Focusable};
use rpi_tui::tui_handle::TuiHandle;
use rpi_tui::utils::truncate_to_width;
use tokio_util::sync::CancellationToken;

use crate::core::model_runtime::ModelRuntime;
use crate::core::themes::Theme;

use super::dynamic_border::DynamicBorder;
use super::keybinding_hints::{key_hint, key_text};
use super::model_search::{
    ModelSearchItem, get_model_search_penalty, get_model_selector_search_text,
};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `ModelItem` (model-selector.ts:19-23).
#[derive(Clone)]
struct ModelItem {
    provider: String,
    id: String,
    model: Model,
}

/// `ScopedModelItem` (model-selector.ts:25-28).
#[derive(Clone)]
struct ScopedModelItem {
    model: Model,
    thinking_level: Option<ModelThinkingLevel>,
}

/// `ModelScope` (model-selector.ts:30).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelScope {
    All,
    Scoped,
}

/// Mutable selector state, shared with the background refresh task
/// (model-selector.ts:48-66) — see the module docs on the split.
struct SelectorState {
    all_models: Vec<ModelItem>,
    scoped_models: Vec<ScopedModelItem>,
    scoped_model_items: Vec<ModelItem>,
    active_models: Vec<ModelItem>,
    filtered_models: Vec<ModelItem>,
    selected_index: usize,
    error_message: Option<String>,
    refresh_status_message: String,
    refresh_status_success: bool,
    scope: ModelScope,
    /// Mirror of the search input value, read by the refresh task when it
    /// re-filters (model-selector.ts:209 reads `searchInput.getValue()`).
    search_value: String,
    /// Waiter cancellation for the in-flight catalog refresh
    /// (`refreshAbortController`, model-selector.ts:72): the 15 s timeout
    /// cancels it, and `close`/drop cancel it on teardown.
    refresh_cancel: Option<CancellationToken>,
    closed: bool,
}

impl Default for SelectorState {
    fn default() -> Self {
        Self {
            all_models: Vec::new(),
            scoped_models: Vec::new(),
            scoped_model_items: Vec::new(),
            active_models: Vec::new(),
            filtered_models: Vec::new(),
            selected_index: 0,
            error_message: None,
            refresh_status_message: String::new(),
            refresh_status_success: false,
            scope: ModelScope::All,
            search_value: String::new(),
            refresh_cancel: None,
            closed: false,
        }
    }
}

/// `sortModels` (model-selector.ts:231-246 @ b4afdddf): current model
/// first, default model second, then by provider. `sort_by` is stable, so
/// models of the same provider keep the snapshot order (upstream
/// `Array.prototype.sort` is stable).
fn sorted_models(
    mut models: Vec<ModelItem>,
    current_model: &Option<Model>,
    default_model: Option<&(String, String)>,
) -> Vec<ModelItem> {
    let is_default = |model: &Model| {
        default_model.is_some_and(|(provider, id)| *provider == model.provider && *id == model.id)
    };
    models.sort_by(|a, b| {
        let a_is_current = models_are_equal(current_model.as_ref(), Some(&a.model));
        let b_is_current = models_are_equal(current_model.as_ref(), Some(&b.model));
        match (a_is_current, b_is_current) {
            (true, false) => return std::cmp::Ordering::Less,
            (false, true) => return std::cmp::Ordering::Greater,
            _ => {}
        }
        match (is_default(&a.model), is_default(&b.model)) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.provider.cmp(&b.provider),
        }
    });
    models
}

/// `loadModelsFromSnapshot` (model-selector.ts:161-176 @ b4afdddf).
fn load_models_from_snapshot(
    state: &mut SelectorState,
    runtime: &ModelRuntime,
    current_model: &Option<Model>,
    default_model: Option<&(String, String)>,
) {
    state.all_models = sorted_models(
        runtime
            .get_available_snapshot()
            .into_iter()
            .map(|model| ModelItem {
                provider: model.provider.clone(),
                id: model.id.clone(),
                model,
            })
            .collect(),
        current_model,
        default_model,
    );
    // Refresh scoped entries against the catalog; keep the original when the
    // model is gone (model-selector.ts:168-171 @ b4afdddf).
    state.scoped_models = state
        .scoped_models
        .iter()
        .map(
            |scoped| match runtime.get_model(&scoped.model.provider, &scoped.model.id) {
                Some(model) => ScopedModelItem {
                    model,
                    thinking_level: scoped.thinking_level,
                },
                None => scoped.clone(),
            },
        )
        .collect();
    state.scoped_model_items = state
        .scoped_models
        .iter()
        .map(|scoped| ModelItem {
            provider: scoped.model.provider.clone(),
            id: scoped.model.id.clone(),
            model: scoped.model.clone(),
        })
        .collect();
    state.active_models = if state.scope == ModelScope::Scoped {
        state.scoped_model_items.clone()
    } else {
        state.all_models.clone()
    };
    state.filtered_models = state.active_models.clone();
    let current_index = state
        .filtered_models
        .iter()
        .position(|item| models_are_equal(current_model.as_ref(), Some(&item.model)));
    state.selected_index = match current_index {
        Some(index) => index,
        None => state
            .selected_index
            .min(state.filtered_models.len().saturating_sub(1)),
    };
}

/// `setScope` (model-selector.ts:267-277 @ b4afdddf).
fn set_scope(
    state: &mut SelectorState,
    scope: ModelScope,
    current_model: &Option<Model>,
    default_model: Option<&(String, String)>,
) {
    if state.scope == scope {
        return;
    }
    state.scope = scope;
    state.active_models = if scope == ModelScope::Scoped {
        state.scoped_model_items.clone()
    } else {
        state.all_models.clone()
    };
    let current_index = state
        .active_models
        .iter()
        .position(|item| models_are_equal(current_model.as_ref(), Some(&item.model)));
    state.selected_index = current_index.unwrap_or(0);
    let query = state.search_value.clone();
    apply_model_filter(state, &query, default_model);
}

/// `filterModels` (model-selector.ts:279-303 @ b4afdddf): the default
/// entry carries a `" default"` search suffix, and a query that
/// is a prefix of `"default"` (trim + lowercase, non-empty) pins it to
/// the top (`isDefaultSearch`, model-selector.ts:262-266). rpi previously
/// ported the older 1d3503fb9 shape (`" default startup"` suffix +
/// whole-word `default`/`startup` match) and missed this upstream fix.
fn apply_model_filter(
    state: &mut SelectorState,
    query: &str,
    default_model: Option<&(String, String)>,
) {
    let is_default = |model: &Model| {
        default_model.is_some_and(|(provider, id)| *provider == model.provider && *id == model.id)
    };
    state.filtered_models = if query.is_empty() {
        state.active_models.clone()
    } else {
        let filtered = fuzzy_filter_with_penalty(
            state.active_models.clone(),
            query,
            |item: &ModelItem| {
                let base = get_model_selector_search_text(&ModelSearchItem {
                    id: item.id.clone(),
                    provider: item.provider.clone(),
                    name: Some(item.model.name.clone()),
                    label: item.model.label.clone(),
                    rank: item.model.rank,
                });
                if is_default(&item.model) {
                    format!("{base} default")
                } else {
                    base
                }
            },
            |item: &ModelItem| get_model_search_penalty(item.model.rank),
        );
        // `isDefaultSearch(query)` (model-selector.ts:262-266): the trimmed,
        // lowercased query is a non-empty prefix of "default" — `d`, `de`,
        // …, `default` pin the default entry; `startup` or any other word
        // does not.
        let normalized = query.trim().to_lowercase();
        let pins_default = !normalized.is_empty() && "default".starts_with(&normalized);
        if pins_default {
            let mut combined: Vec<ModelItem> = state
                .active_models
                .iter()
                .filter(|item| is_default(&item.model))
                .cloned()
                .collect();
            let default_keys: std::collections::HashSet<String> = combined
                .iter()
                .map(|item| format!("{}\0{}", item.model.provider, item.model.id))
                .collect();
            combined.extend(filtered.into_iter().filter(|item| {
                !default_keys.contains(&format!("{}\0{}", item.model.provider, item.model.id))
            }));
            combined
        } else {
            filtered
        }
    };
    // `filterModels` tail (model-selector.ts:298-301 @ b4afdddf): an
    // active query highlights the best match on row 0; clearing it keeps
    // the current numeric position clamped to the restored list instead
    // of restoring the index from before the query.
    state.selected_index = if query.is_empty() {
        state
            .selected_index
            .min(state.filtered_models.len().saturating_sub(1))
    } else {
        0
    };
}

/// `getScopeText` (model-selector.ts:213-217).
fn get_scope_text(theme: &Theme, scope: ModelScope) -> String {
    let all_text = if scope == ModelScope::All {
        theme.fg("accent", "all")
    } else {
        theme.fg("muted", "all")
    };
    let scoped_text = if scope == ModelScope::Scoped {
        theme.fg("accent", "scoped")
    } else {
        theme.fg("muted", "scoped")
    };
    format!(
        "{}{}{}{}",
        theme.fg("muted", "Scope: "),
        all_text,
        theme.fg("muted", " | "),
        scoped_text
    )
}

/// `getScopeHintText` (model-selector.ts:219-221).
fn get_scope_hint_text(theme: &Theme) -> String {
    format!(
        "{}{}",
        key_hint(theme, "tui.input.tab", "scope"),
        theme.fg("muted", " (all/scoped)")
    )
}

/// Component that renders a model selector with search
/// (model-selector.ts:35-361).
pub struct ModelSelectorComponent {
    theme: Arc<Theme>,
    tui: TuiHandle,
    search_input: Input,
    focused: bool,
    current_model: Option<Model>,
    model_runtime: Arc<ModelRuntime>,
    /// `onSelectAsDefaultCallback` (model-selector.ts:61, Ctrl+S path,
    /// 9c8070fbe): persists the selection as the default (session-side
    /// `setModel(model, {persist: true})`).
    on_select_as_default: Box<dyn FnMut(&Model) + Send>,
    on_select: Box<dyn FnMut(Model) + Send>,
    on_cancel: Box<dyn FnMut() + Send>,
    /// `defaultModel` (model-selector.ts:31-34, 1d3503fb9): the persisted
    /// default reference (`provider`, `id`) for the ` · default` badge and
    /// "default"-search matching.
    default_model: Option<(String, String)>,
    state: Arc<Mutex<SelectorState>>,
    top_border: DynamicBorder,
    bottom_border: DynamicBorder,
}

impl ModelSelectorComponent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        current_model: Option<Model>,
        model_runtime: Arc<ModelRuntime>,
        scoped_models: Vec<(Model, Option<ModelThinkingLevel>)>,
        theme: Arc<Theme>,
        tui: TuiHandle,
        on_select_as_default: Box<dyn FnMut(&Model) + Send>,
        on_select: Box<dyn FnMut(Model) + Send>,
        on_cancel: Box<dyn FnMut() + Send>,
        initial_search_input: Option<String>,
        default_model: Option<(String, String)>,
    ) -> Self {
        let border_color = {
            let theme = Arc::clone(&theme);
            Box::new(move |text: &str| theme.fg("border", text))
        };
        let scope = if scoped_models.is_empty() {
            ModelScope::All
        } else {
            ModelScope::Scoped
        };
        let mut state = SelectorState {
            scoped_models: scoped_models
                .into_iter()
                .map(|(model, thinking_level)| ScopedModelItem {
                    model,
                    thinking_level,
                })
                .collect(),
            scope,
            search_value: initial_search_input.clone().unwrap_or_default(),
            ..SelectorState::default()
        };
        // Render the current snapshot immediately, then refresh in the
        // background (model-selector.ts:131-137).
        load_models_from_snapshot(
            &mut state,
            &model_runtime,
            &current_model,
            default_model.as_ref(),
        );
        let query = state.search_value.clone();
        apply_model_filter(&mut state, &query, default_model.as_ref());

        let mut search_input = Input::new();
        if let Some(initial) = &initial_search_input {
            search_input.set_value(initial);
        }

        let component = Self {
            theme,
            tui: tui.clone(),
            search_input,
            focused: false,
            current_model,
            model_runtime,
            on_select_as_default,
            on_select,
            on_cancel,
            default_model,
            state: Arc::new(Mutex::new(state)),
            top_border: DynamicBorder::new(border_color.clone()),
            bottom_border: DynamicBorder::new(border_color),
        };
        component.tui.request_render(false);
        component.start_refresh();
        component
    }

    /// `refreshModels` (model-selector.ts:184-192): background catalog
    /// refresh, started from the constructor. The spawned task updates the
    /// shared [`SelectorState`] and requests a re-render when done.
    fn start_refresh(&self) {
        let state = self.state.clone();
        let runtime = self.model_runtime.clone();
        let current_model = self.current_model.clone();
        let default_model = self.default_model.clone();
        let tui = self.tui.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                // 15 s aggregate timeout (`refreshAbortController`,
                // model-selector.ts:72/184-192): the timer cancels the
                // waiter; the shared run keeps going while other waiters
                // remain.
                let cancel = CancellationToken::new();
                let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
                {
                    let mut state = lock(&state);
                    state.refresh_cancel = Some(cancel.clone());
                }
                let timeout_task = {
                    let cancel = cancel.clone();
                    let timed_out = Arc::clone(&timed_out);
                    handle.spawn(async move {
                        tokio::time::sleep(Duration::from_secs(15)).await;
                        timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                        cancel.cancel();
                    })
                };
                handle.spawn(async move {
                    let result = runtime.refresh_catalogs_shared(Some(cancel)).await;
                    timeout_task.abort();
                    let mut state = lock(&state);
                    state.refresh_cancel = None;
                    if state.closed {
                        return;
                    }
                    state.refresh_status_message = String::new();
                    if result.aborted && timed_out.load(std::sync::atomic::Ordering::SeqCst) {
                        // Timeout abort: keep the cached list
                        // (model-selector.ts:195-196); `load_from_snapshot`
                        // below reloads it.
                        state.error_message =
                            Some("Model refresh timed out; showing cached models.".to_string());
                    } else {
                        // Upstream inspects `result.errors` per catalog
                        // (model-selector.ts:197-200); the local refresh
                        // returns no error map, so `get_error` covers
                        // catalog errors.
                        state.error_message = runtime.get_error();
                        if state.error_message.is_none() {
                            state.refresh_status_message = "Model catalogs refreshed.".to_string();
                            state.refresh_status_success = true;
                        }
                    }
                    let selected_model = state
                        .filtered_models
                        .get(state.selected_index)
                        .map(|item| item.model.clone());
                    load_models_from_snapshot(
                        &mut state,
                        &runtime,
                        &current_model,
                        default_model.as_ref(),
                    );
                    let query = state.search_value.clone();
                    apply_model_filter(&mut state, &query, default_model.as_ref());
                    if query.is_empty()
                        && let Some(selected_model) = selected_model
                        && let Some(index) = state.filtered_models.iter().position(|item| {
                            models_are_equal(Some(&selected_model), Some(&item.model))
                        })
                    {
                        state.selected_index = index;
                    }
                    drop(state);
                    tui.request_render(false);
                });
            }
            Err(_) => {
                // No tokio runtime on this thread (unit tests outside
                // #[tokio::test]): the constructor already rendered the
                // snapshot synchronously.
            }
        }
    }

    /// `close` (port-local teardown; upstream `dispose`,
    /// model-selector.ts:224-229): mark closed and abort the in-flight
    /// refresh waiter (upstream clears the timeout and aborts
    /// `refreshAbortController`).
    fn close(&mut self) {
        let mut state = lock(&self.state);
        state.closed = true;
        if let Some(cancel) = state.refresh_cancel.take() {
            cancel.cancel();
        }
    }

    /// `handleSelect` (model-selector.ts:382-385 @ 2ff8ba622 family):
    /// Enter selects for this session only — the persist path is the
    /// separate Ctrl+S branch (`app.models.save`), not an implicit side
    /// effect of selection.
    fn handle_select(&mut self, model: Model) {
        self.close();
        (self.on_select)(model);
    }

    /// `isDefaultModel` (model-selector.ts:248-250 @ 1d3503fb9).
    fn is_default_model(&self, model: &Model) -> bool {
        self.default_model
            .as_ref()
            .is_some_and(|(provider, id)| *provider == model.provider && *id == model.id)
    }

    /// `getSearchInput` (model-selector.ts:358-360).
    pub fn get_search_input(&self) -> &Input {
        &self.search_input
    }
}

/// Upstream `dispose` teardown (model-selector.ts:224-229): superseding the
/// selector without an explicit `close` still aborts the refresh waiter.
impl Drop for ModelSelectorComponent {
    fn drop(&mut self) {
        let mut state = lock(&self.state);
        state.closed = true;
        if let Some(cancel) = state.refresh_cancel.take() {
            cancel.cancel();
        }
    }
}

impl Component for ModelSelectorComponent {
    fn captures_viewport_input(&self) -> bool {
        true
    }

    fn handle_input(&mut self, data: &str) {
        // Keybinding matching runs inside a block so the read guard is
        // dropped before the fall-through forwards to the search input:
        // `Input::handle_input` takes a second read lock on the same global,
        // which can deadlock against a queued writer
        // (`install_global_keybindings`) — std::sync::RwLock is not
        // reentrant.
        {
            let kb = get_keybindings();
            let read = kb.read().unwrap_or_else(|poisoned| poisoned.into_inner());

            // Tab — toggle scope when scoped models are present
            // (model-selector.ts:310-319).
            if read.matches_id(data, "tui.input.tab") {
                let mut state = lock(&self.state);
                if !state.scoped_model_items.is_empty() {
                    let next_scope = if state.scope == ModelScope::All {
                        ModelScope::Scoped
                    } else {
                        ModelScope::All
                    };
                    set_scope(
                        &mut state,
                        next_scope,
                        &self.current_model,
                        self.default_model.as_ref(),
                    );
                }
                return;
            }
            let selected_index = lock(&self.state).selected_index;
            let item_count = lock(&self.state).filtered_models.len();
            if let Some(index) = rpi_tui::keybindings::get_select_page_index(
                &read,
                data,
                selected_index,
                item_count,
                10,
            ) {
                lock(&self.state).selected_index = index;
                return;
            }
            // Up arrow — wrap to bottom when at top (model-selector.ts:321-325).
            if read.matches_id(data, "tui.select.up") {
                let mut state = lock(&self.state);
                if state.filtered_models.is_empty() {
                    return;
                }
                state.selected_index = if state.selected_index == 0 {
                    state.filtered_models.len() - 1
                } else {
                    state.selected_index - 1
                };
                return;
            }
            // Down arrow — wrap to top when at bottom (model-selector.ts:327-331).
            if read.matches_id(data, "tui.select.down") {
                let mut state = lock(&self.state);
                if state.filtered_models.is_empty() {
                    return;
                }
                state.selected_index = if state.selected_index == state.filtered_models.len() - 1 {
                    0
                } else {
                    state.selected_index + 1
                };
                return;
            }
            // Enter (model-selector.ts:333-338).
            if read.matches_id(data, "tui.select.confirm") {
                let selected_model = {
                    let state = lock(&self.state);
                    state
                        .filtered_models
                        .get(state.selected_index)
                        .map(|item| item.model.clone())
                };
                if let Some(model) = selected_model {
                    self.handle_select(model);
                }
                return;
            }
            // Escape or Ctrl+C (model-selector.ts:340-343).
            if read.matches_id(data, "tui.select.cancel") {
                self.close();
                (self.on_cancel)();
                return;
            }
            // Ctrl+S — select and persist as default (model-selector.ts:398-405
            // @ 9c8070fbe + 2ff8ba622).
            if read.matches_id(data, "app.models.save") {
                let selected_model = {
                    let state = lock(&self.state);
                    state
                        .filtered_models
                        .get(state.selected_index)
                        .map(|item| item.model.clone())
                };
                if let Some(model) = selected_model {
                    self.close();
                    (self.on_select_as_default)(&model);
                }
                return;
            }
        }
        // Everything else goes to the search input (model-selector.ts:345-348).
        // The keybinding read guard was already dropped at the end of the
        // matching block above (Input::handle_input takes its own read lock).
        self.search_input.handle_input(data);
        let query = self.search_input.get_value().to_string();
        let mut state = lock(&self.state);
        state.search_value = query.clone();
        apply_model_filter(&mut state, &query, self.default_model.as_ref());
    }

    fn render(&self, width: usize) -> Vec<String> {
        let state = lock(&self.state);
        let mut lines: Vec<String> = Vec::new();

        // Container children (model-selector.ts:91-129): DynamicBorder,
        // Spacer(1), scope/hint (or warning hint), Spacer(1), search input,
        // Spacer(1), list, Spacer(1), DynamicBorder.
        lines.extend(self.top_border.render(width));
        lines.push(String::new());

        if state.scoped_models.is_empty() {
            // No scoped models: warning hint (model-selector.ts:102-104).
            // Text wraps it like the upstream `Text` child.
            lines.extend(
                Text::new(
                    self.theme.fg(
                        "warning",
                        "Only showing models from configured providers. Use /login to add providers.",
                    ),
                    0,
                    0,
                    None,
                )
                .render(width),
            );
        } else {
            lines.extend(
                Text::new(get_scope_text(&self.theme, state.scope), 0, 0, None).render(width),
            );
            lines.extend(Text::new(get_scope_hint_text(&self.theme), 0, 0, None).render(width));
        }
        lines.push(String::new());

        lines.extend(self.search_input.render(width));
        lines.push(String::new());

        // List container (`updateList`, model-selector.ts:245-306).
        const MAX_VISIBLE: usize = 10;
        let len = state.filtered_models.len();
        let start_index = len
            .saturating_sub(MAX_VISIBLE)
            .min(state.selected_index.saturating_sub(MAX_VISIBLE / 2));
        let end_index = (start_index + MAX_VISIBLE).min(len);
        for i in start_index..end_index {
            let item = &state.filtered_models[i];
            let is_selected = i == state.selected_index;
            let is_current = models_are_equal(self.current_model.as_ref(), Some(&item.model));
            // ` · default` badge (model-selector.ts:306-309 @ 1d3503fb9).
            let default_badge = if self.is_default_model(&item.model) {
                self.theme.fg("muted", " · default")
            } else {
                String::new()
            };
            let label_text = item
                .model
                .label
                .as_deref()
                .map(|label| self.theme.fg("muted", &format!(" · {label}")))
                .unwrap_or_default();
            let line = if is_selected {
                let prefix = self.theme.fg("accent", "→ ");
                let model_text = self.theme.fg("accent", &item.id);
                let provider_badge = self.theme.fg("muted", &format!("[{}]", item.provider));
                let checkmark = if is_current {
                    self.theme.fg("success", " ✓")
                } else {
                    String::new()
                };
                format!(
                    "{prefix}{model_text}{label_text} {provider_badge}{default_badge}{checkmark}"
                )
            } else {
                let model_text = format!("  {}", item.id);
                let provider_badge = self.theme.fg("muted", &format!("[{}]", item.provider));
                let checkmark = if is_current {
                    self.theme.fg("success", " ✓")
                } else {
                    String::new()
                };
                format!("{model_text}{label_text} {provider_badge}{default_badge}{checkmark}")
            };
            lines.push(truncate_to_width(&line, width, "...", false));
        }

        // Scroll indicator (model-selector.ts:281-284).
        if start_index > 0 || end_index < len {
            let scroll_info = self.theme.fg(
                "muted",
                &format!("  ({}/{})", state.selected_index + 1, len),
            );
            lines.push(truncate_to_width(&scroll_info, width, "", false));
        }

        // Error message or "no results" or selected model name
        // (model-selector.ts:287-299). Error lines wrap like the upstream
        // `Text` children.
        if let Some(error) = &state.error_message {
            for line in error.split('\n') {
                lines.extend(Text::new(self.theme.fg("error", line), 0, 0, None).render(width));
            }
        } else if state.filtered_models.is_empty() {
            lines.push(self.theme.fg("muted", "  No matching models"));
        } else {
            let selected = &state.filtered_models[state.selected_index];
            lines.push(String::new());
            lines.push(truncate_to_width(
                &self
                    .theme
                    .fg("muted", &format!("  Model Name: {}", selected.model.name)),
                width,
                "...",
                false,
            ));
        }

        // Refresh status line (model-selector.ts:300-305).
        if !state.refresh_status_message.is_empty() {
            lines.push(String::new());
            let color = if state.refresh_status_success {
                "success"
            } else {
                "muted"
            };
            lines.push(
                self.theme
                    .fg(color, &format!("  {}", state.refresh_status_message)),
            );
        }

        // Hint (model-selector.ts:137-147 @ 9c8070fbe):
        // `  {confirm} to select · {app.models.save} to set as default ·
        // {cancel} to cancel` — key names resolved through the live
        // keybinding manager (keyDisplayText), never hardcoded.
        lines.push(String::new());
        lines.push(self.theme.fg(
            "dim",
            &format!(
                "  {} to select · {} to set as default · {} to cancel",
                key_text("tui.select.confirm"),
                key_text("app.models.save"),
                key_text("tui.select.cancel"),
            ),
        ));

        lines.push(String::new());
        lines.extend(self.bottom_border.render(width));
        lines
    }

    fn invalidate(&mut self) {
        self.search_input.invalidate();
    }

    fn as_focusable(&self) -> Option<&dyn Focusable> {
        Some(self)
    }

    fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
        Some(self)
    }
}

impl Focusable for ModelSelectorComponent {
    fn focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        // Propagate to the search input for IME cursor positioning
        // (model-selector.ts:39-46).
        self.search_input.set_focused(focused);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::themes::load_theme;
    use rpi_tui::tui_main_screen::TuiMainScreen;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "rpi-model-selector-test-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn theme() -> Arc<Theme> {
        Arc::new(load_theme("dark", None).expect("builtin dark theme"))
    }

    /// Install the global 73-entry keybindings table (tui.select.*,
    /// tui.input.tab, ...).
    fn install_keybindings() {
        crate::modes::interactive::interactive_mode::install_global_keybindings();
    }

    /// Strip ANSI escape sequences (shared with config_selector tests).
    fn plain(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .map(|line| {
                let mut out = String::with_capacity(line.len());
                let mut chars = line.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\x1b' && chars.peek() == Some(&'[') {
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
            })
            .collect()
    }

    const ENV_KEY: &str = "RPI_TEST_MODEL_SELECTOR_KEY";

    /// Two providers (alpha, beta), three models; beta/b1 is the current
    /// model in most tests.
    const MODELS_JSON: &str = r#"{"providers": {
        "alpha": {
            "baseUrl": "https://api.example.com/v1",
            "api": "openai-completions",
            "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
            "models": [{"id": "a1", "name": "Alpha One"}]
        },
        "beta": {
            "baseUrl": "https://api.example.com/v1",
            "api": "openai-completions",
            "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
            "models": [
                {"id": "b1", "name": "Beta One"},
                {"id": "b2", "name": "Beta Two"}
            ]
        }
    }}"#;

    async fn runtime_with_models_json(models_json: &str) -> (TempDir, Arc<ModelRuntime>) {
        rpi_test_env::set_var(ENV_KEY, "test-api-key");
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("models.json"), models_json).expect("write models.json");
        let runtime = ModelRuntime::create(crate::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: crate::core::model_runtime::ModelsPathInput::Path(
                agent_dir.join("models.json"),
            ),
            ..Default::default()
        })
        .await;
        (tmp, runtime)
    }

    #[allow(clippy::type_complexity)] // mirrors the upstream callback type
    fn tui() -> TuiHandle {
        TuiHandle::from_main(TuiMainScreen::new(Box::new(
            crate::modes::interactive::test_support::TestTerminal::new(),
        )))
    }

    /// Capture calls through a shared mutex for callback assertions.
    #[allow(clippy::too_many_arguments)] // mirrors the upstream constructor
    #[allow(clippy::type_complexity)] // mirrors the upstream callback type
    fn capture_model() -> (
        Arc<Mutex<Vec<(String, String)>>>,
        Box<dyn FnMut(Model) + Send>,
    ) {
        let calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = calls.clone();
        (
            calls,
            Box::new(move |model: Model| {
                calls_clone.lock().unwrap().push((model.provider, model.id));
            }),
        )
    }

    /// The model rows of a render: lines with a cursor/indent prefix and a
    /// `[provider]` badge (scroll indicator and model-name line excluded).
    fn list_rows(rendered: &[String]) -> Vec<String> {
        plain(rendered.to_vec())
            .into_iter()
            .filter(|line| line.starts_with("→ ") || line.starts_with("  "))
            .filter(|line| line.contains('['))
            .collect()
    }

    /// The catalog snapshot as the selector's list items.
    fn model_items(runtime: &ModelRuntime) -> Vec<ModelItem> {
        runtime
            .get_available_snapshot()
            .into_iter()
            .map(|model| ModelItem {
                provider: model.provider.clone(),
                id: model.id.clone(),
                model,
            })
            .collect()
    }

    fn item_ids(items: &[ModelItem]) -> Vec<&str> {
        items.iter().map(|item| item.id.as_str()).collect()
    }

    #[allow(clippy::too_many_arguments)] // mirrors the upstream constructor
    #[allow(clippy::type_complexity)] // mirrors the upstream callback type
    fn build(
        current: Option<Model>,
        runtime: Arc<ModelRuntime>,
        scoped: Vec<(Model, Option<ModelThinkingLevel>)>,
        initial_search: Option<String>,
        on_cancel: Option<Box<dyn FnMut() + Send>>,
        default: Option<(&str, &str)>,
    ) -> (
        ModelSelectorComponent,
        Arc<Mutex<Vec<(String, String)>>>,
        Arc<Mutex<Vec<(String, String)>>>,
        Arc<Mutex<usize>>,
    ) {
        let (selected_calls, on_select) = capture_model();
        let (saved_calls, _save_default) = capture_model();
        let saved_calls_clone = saved_calls.clone();
        let cancels = Arc::new(Mutex::new(0usize));
        let cancels_clone = cancels.clone();
        let component = ModelSelectorComponent::new(
            current,
            runtime,
            scoped,
            theme(),
            tui(),
            Box::new(move |model: &Model| {
                saved_calls_clone
                    .lock()
                    .unwrap()
                    .push((model.provider.clone(), model.id.clone()));
            }),
            on_select,
            on_cancel.unwrap_or_else(|| {
                Box::new(move || {
                    *cancels_clone.lock().unwrap() += 1;
                })
            }),
            initial_search,
            default.map(|(provider, id)| (provider.to_string(), id.to_string())),
        );
        (component, selected_calls, saved_calls, cancels)
    }

    #[tokio::test]
    async fn current_model_sorted_first_with_checkmark() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let current = runtime.get_model("beta", "b1").expect("b1");
        let (component, _, _, _) = build(Some(current), runtime, Vec::new(), None, None, None);
        let lines = plain(component.render(80));
        // Row order: current (b1) first, then providers alphabetically
        // (alpha before beta).
        let rows: Vec<String> = list_rows(&lines);
        assert_eq!(rows[0], "→ b1 [beta] ✓");
        assert_eq!(rows[1], "  a1 [alpha]");
        assert_eq!(rows[2], "  b2 [beta]");
        // Selected model name line follows the rows.
        assert!(lines.join("\n").contains("Model Name: Beta One"));
    }

    #[tokio::test]
    async fn labels_render_and_rank_penalty_orders_equal_matches() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        let model = |id: &str, name: &str, rank: i32, label: &str| {
            crate::core::model_runtime::ProviderConfigModel {
                id: id.to_owned(),
                name: Some(name.to_owned()),
                model_type: rpi_ai::types::ModelType::Chat,
                api: Some("openai-completions".to_owned()),
                base_url: Some("https://api.example.com/v1".to_owned()),
                reasoning: false,
                input: vec![rpi_ai::types::InputModality::Text],
                context_window: 128_000,
                max_tokens: 8_192,
                rank: Some(rank),
                label: Some(label.to_owned()),
                ..Default::default()
            }
        };
        runtime
            .register_provider(
                "alpha",
                crate::core::model_runtime::ProviderConfigInput {
                    base_url: Some("https://api.example.com/v1".to_owned()),
                    api_key: Some("test-api-key".to_owned()),
                    api: Some("openai-completions".to_owned()),
                    models: Some(vec![
                        model("m1", "Model One", 1, "hf cache"),
                        model("m2", "Model Two", 0, "preset"),
                    ]),
                    ..Default::default()
                },
            )
            .await
            .expect("register provider");
        runtime.get_available(None).await.expect("availability");
        let (mut component, _selected, _saved, _) =
            build(None, runtime, Vec::new(), None, None, None);
        let rows = list_rows(&component.render(80));
        assert!(
            rows.iter().any(|row| row.contains("· hf cache")),
            "label renders next to the model: {rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("· preset")), "{rows:?}");
        // A query matching both ids equally puts the lower rank first.
        component.handle_input("m");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows[0], "→ m2 · preset [alpha]");
        assert_eq!(rows[1], "  m1 · hf cache [alpha]");
    }

    #[tokio::test]
    async fn search_filters_and_enter_selects() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, selected_calls, saved_calls, _) =
            build(None, runtime, Vec::new(), None, None, None);
        // Type "b2" — matches only beta/b2 (getModelSelectorSearchText leads
        // with the provider).
        component.handle_input("b");
        component.handle_input("2");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "→ b2 [beta]");
        // Enter selects the filtered item.
        component.handle_input("\r");
        let selected = selected_calls.lock().unwrap();
        assert_eq!(*selected, vec![("beta".to_string(), "b2".to_string())]);
        // Enter is session-scoped: the persist hook must NOT fire
        // (2ff8ba622 — old expectation "default saved through the
        // save_default hook first" → new: Ctrl+S only; registered per G2).
        assert!(saved_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ctrl_s_selects_as_default() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, selected_calls, saved_calls, _) =
            build(None, runtime, Vec::new(), None, None, None);
        // Ctrl+S (app.models.save) fires the persist hook only
        // (model-selector.ts:398-405 @ 9c8070fbe).
        component.handle_input("\x13");
        assert_eq!(
            *saved_calls.lock().unwrap(),
            vec![("alpha".to_string(), "a1".to_string())]
        );
        assert!(selected_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn default_model_badge_and_default_search() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (component, _selected, _saved, _) =
            build(None, runtime, Vec::new(), None, None, Some(("beta", "b2")));
        let rows = list_rows(&component.render(80));
        // ` · default` badge on the persisted default (1d3503fb9), which
        // sorts first when no model is current (sortModels tiebreak,
        // model-selector.ts:231-246 @ b4afdddf).
        assert_eq!(rows[0], "→ b2 [beta] · default");
        assert!(!rows[1].contains("· default"));
        assert!(!rows[2].contains("· default"));
    }

    #[tokio::test]
    async fn default_model_sorts_after_current() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let current = runtime.get_model("alpha", "a1").expect("a1");
        let (component, _selected, _saved, _) = build(
            Some(current),
            runtime,
            Vec::new(),
            None,
            None,
            Some(("beta", "b2")),
        );
        let rows = list_rows(&component.render(80));
        // current > default > provider: the default sits right after the
        // current model even though beta sorts after alpha.
        assert_eq!(
            rows,
            vec!["→ a1 [alpha] ✓", "  b2 [beta] · default", "  b1 [beta]"]
        );
    }

    #[tokio::test]
    async fn filtered_list_keeps_the_sorted_order() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let current = runtime.get_model("alpha", "a1").expect("a1");
        let (mut component, _, _, _) = build(
            Some(current),
            runtime,
            Vec::new(),
            None,
            None,
            Some(("beta", "b2")),
        );
        // The filter keeps the sorted active-list order (default first),
        // it does not re-sort the filtered rows.
        component.handle_input("b");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows, vec!["→ b2 [beta] · default", "  b1 [beta]"]);
    }

    #[tokio::test]
    async fn scoped_scope_keeps_definition_order() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        // Upstream does not sort scoped items (they keep the user-defined
        // order); only the all-models list goes through sortModels.
        let scoped_b2 = runtime.get_model("beta", "b2").expect("b2");
        let scoped_a1 = runtime.get_model("alpha", "a1").expect("a1");
        let (component, _, _, _) = build(
            None,
            runtime,
            vec![
                (scoped_b2, Some(ModelThinkingLevel::Low)),
                (scoped_a1, Some(ModelThinkingLevel::High)),
            ],
            None,
            None,
            Some(("alpha", "a1")),
        );
        let rows = list_rows(&component.render(80));
        assert_eq!(rows, vec!["→ b2 [beta]", "  a1 [alpha] · default"]);
    }

    /// Gap 1 of rpi#76: while a query is active the highlighted row is the
    /// best match (row 0), so Enter picks it. Upstream `filterModels` tail
    /// (model-selector.ts:298-301 @ b4afdddf).
    #[tokio::test]
    async fn query_selects_best_match_row_zero_and_enter_selects_it() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, selected_calls, _, _) =
            build(None, runtime, Vec::new(), None, None, None);
        // Move off the top row first: Down twice → beta/b2 (index 2).
        component.handle_input("\x1b[B");
        component.handle_input("\x1b[B");
        {
            let state = lock(&component.state);
            assert_eq!(state.selected_index, 2);
        }
        // "b" matches beta/b1 and beta/b2; the highlight moves to row 0.
        component.handle_input("b");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows, vec!["→ b1 [beta]", "  b2 [beta]"]);
        component.handle_input("\r");
        assert_eq!(
            *selected_calls.lock().unwrap(),
            vec![("beta".to_string(), "b1".to_string())]
        );
    }

    /// Clearing the query keeps the current numeric position (0 after the
    /// query rule) instead of restoring the index from before the query
    /// (model-selector.ts:298-301 @ b4afdddf).
    #[tokio::test]
    async fn clearing_query_keeps_position_not_the_pre_query_index() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        // Down once → beta/b1 (index 1).
        component.handle_input("\x1b[B");
        {
            let state = lock(&component.state);
            assert_eq!(state.selected_index, 1);
        }
        component.handle_input("b");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows, vec!["→ b1 [beta]", "  b2 [beta]"]);
        // Clear the query: the kept position is 0, not the pre-query 1.
        component.handle_input("\x7f");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows, vec!["→ a1 [alpha]", "  b1 [beta]", "  b2 [beta]"]);
        // The restored three-row list is navigable from that position.
        component.handle_input("\x1b[B");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows[1], "→ b1 [beta]");
    }

    #[tokio::test]
    async fn query_cleared_char_by_char_stays_on_row_zero() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        component.handle_input("\x1b[B");
        for ch in ["b", "2"] {
            component.handle_input(ch);
        }
        assert_eq!(list_rows(&component.render(80)), vec!["→ b2 [beta]"]);
        for _ in 0..2 {
            component.handle_input("\x7f");
        }
        assert_eq!(
            list_rows(&component.render(80)),
            vec!["→ a1 [alpha]", "  b1 [beta]", "  b2 [beta]"]
        );
    }

    #[tokio::test]
    async fn query_with_no_match_keeps_row_zero_and_enter_is_a_noop() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, selected_calls, _, _) =
            build(None, runtime, Vec::new(), None, None, None);
        for ch in "zzzz".chars() {
            component.handle_input(&ch.to_string());
        }
        {
            let state = lock(&component.state);
            assert!(state.filtered_models.is_empty());
            assert_eq!(state.selected_index, 0);
        }
        let joined = plain(component.render(80)).join("\n");
        assert!(joined.contains("No matching models"));
        component.handle_input("\r");
        assert!(selected_calls.lock().unwrap().is_empty());
    }

    /// A cleared query keeps the numeric position and clamps it to the
    /// restored list length (model-selector.ts:301 @ b4afdddf), including
    /// the empty-list case.
    #[tokio::test]
    async fn cleared_index_clamps_to_the_restored_list() {
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let mut state = SelectorState {
            active_models: model_items(&runtime),
            selected_index: 5,
            ..SelectorState::default()
        };
        apply_model_filter(&mut state, "", None);
        assert_eq!(state.filtered_models.len(), 3);
        assert_eq!(state.selected_index, 2);

        let mut empty = SelectorState {
            selected_index: 4,
            ..SelectorState::default()
        };
        apply_model_filter(&mut empty, "", None);
        assert!(empty.filtered_models.is_empty());
        assert_eq!(empty.selected_index, 0);
    }

    /// FR-A R1: `apply_model_filter` owns both the filter and the cursor;
    /// the query rule sets row 0 and clearing it keeps the kept position.
    #[tokio::test]
    async fn apply_model_filter_owns_the_cursor_rule() {
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let items = model_items(&runtime);
        let mut state = SelectorState {
            active_models: items.clone(),
            filtered_models: items,
            selected_index: 2,
            ..SelectorState::default()
        };
        apply_model_filter(&mut state, "b", None);
        assert_eq!(state.filtered_models.len(), 2);
        assert_eq!(state.selected_index, 0);
        // Clearing keeps the current numeric position (0), not the
        // pre-query 2.
        apply_model_filter(&mut state, "", None);
        assert_eq!(state.filtered_models.len(), 3);
        assert_eq!(state.selected_index, 0);
    }

    /// FR-B R1: current > default > provider, independently testable.
    #[tokio::test]
    async fn sorted_models_orders_current_then_default_then_provider() {
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let items = model_items(&runtime);
        let current = runtime.get_model("alpha", "a1");
        let default = Some(("beta".to_string(), "b2".to_string()));
        let sorted = sorted_models(items, &current, default.as_ref());
        assert_eq!(item_ids(&sorted), vec!["a1", "b2", "b1"]);
    }

    /// current == default does not duplicate the row; it stays at the top.
    #[tokio::test]
    async fn sorted_models_does_not_duplicate_a_current_default() {
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let items = model_items(&runtime);
        let current = runtime.get_model("beta", "b2");
        let default = Some(("beta".to_string(), "b2".to_string()));
        let sorted = sorted_models(items, &current, default.as_ref());
        assert_eq!(item_ids(&sorted), vec!["b2", "a1", "b1"]);
        assert_eq!(sorted.len(), 3);
    }

    /// Missing current/default and same-provider rows keep the stable
    /// provider order; the empty list stays empty.
    #[tokio::test]
    async fn sorted_models_falls_back_to_a_stable_provider_order() {
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let items = model_items(&runtime);
        // No current, no default: provider order, snapshot order within a
        // provider (beta/b1 then beta/b2).
        let sorted = sorted_models(items.clone(), &None, None);
        assert_eq!(item_ids(&sorted), vec!["a1", "b1", "b2"]);
        // A default reference to a model outside the list changes nothing.
        let default = Some(("ghost".to_string(), "g1".to_string()));
        let sorted = sorted_models(items, &None, default.as_ref());
        assert_eq!(item_ids(&sorted), vec!["a1", "b1", "b2"]);
        let sorted = sorted_models(Vec::new(), &None, default.as_ref());
        assert!(sorted.is_empty());
    }

    /// rpi#37 (upstream 768184923, model-selector.ts:262-266/274-292 @
    /// 9841914): a query that is a non-empty prefix of "default"
    /// (trim + lowercase) pins the default entry to the top; the older
    /// whole-word `default`/`startup` shape is gone — `startup` neither
    /// pins nor matches the default entry's search text.
    #[tokio::test]
    async fn default_search_pins_on_prefix_queries_only() {
        install_keybindings();

        async fn rows_for(query: &str) -> Vec<String> {
            // Drive the search input through the component's input path
            // (chars reach the search input, then filterModels runs).
            let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
            let (mut component, _, _, _) =
                build(None, runtime, Vec::new(), None, None, Some(("beta", "b2")));
            for ch in query.chars() {
                component.handle_input(&ch.to_string());
            }
            list_rows(&component.render(80))
        }

        // "d" / "de" / "DEFAULT" / " default " — prefix queries pin the
        // default entry (b2) to the top even though "d" fuzzy-matches
        // other rows too.
        for query in ["d", "de", "DEFAULT", " default "] {
            let rows = rows_for(query).await;
            assert!(
                rows.first().is_some_and(|row| row.contains("b2 [beta]")),
                "query {query:?} must pin the default entry first; rows: {rows:?}"
            );
        }

        // "startup": the default entry's search text no longer carries the
        // word — no match at all (the only rows left, if any, are fuzzy
        // matches on other models), and the default is never pinned.
        let rows = rows_for("startup").await;
        assert!(
            rows.iter().all(|row| !row.contains("b2 [beta]")),
            "query \"startup\" must not match or pin the default entry; rows: {rows:?}"
        );

        // A phrase containing "default" as a whole word is not a prefix
        // query and does NOT pin under the prefix semantics — but the
        // bare "default" query does.
        let rows = rows_for("my default pick").await;
        assert!(
            !rows.first().is_some_and(|row| row.contains("b2 [beta]")),
            "phrase queries are not prefix queries; rows: {rows:?}"
        );
        let rows = rows_for("default").await;
        assert!(
            rows.first().is_some_and(|row| row.contains("b2 [beta]")),
            "the exact \"default\" query pins; rows: {rows:?}"
        );
    }

    #[tokio::test]
    async fn initial_search_input_filters_at_construction() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        // Provider-prefixed query ("alpha/a1" → tokens alpha + a1): only
        // alpha/a1 matches (a bare "a1" also matches beta/b1 through the
        // fuzzy transposition fallback, fuzzy.ts:65-86).
        let (component, _, _, _) = build(
            None,
            runtime,
            Vec::new(),
            Some("alpha/a1".to_string()),
            None,
            None,
        );
        assert_eq!(component.get_search_input().get_value(), "alpha/a1");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "→ a1 [alpha]");
    }

    #[tokio::test]
    async fn up_down_wrap_around() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        // Up at the top wraps to the last row.
        component.handle_input("\x1b[A");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows[2], "→ b2 [beta]");
        // Down wraps back to the first row.
        component.handle_input("\x1b[B");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows[0], "→ a1 [alpha]");
    }

    #[tokio::test]
    async fn tab_toggles_scope_when_scoped_models_present() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let scoped_model = runtime.get_model("alpha", "a1").expect("a1");
        let (mut component, _, _, _) = build(
            None,
            runtime,
            vec![(scoped_model, Some(ModelThinkingLevel::Low))],
            None,
            None,
            None,
        );
        // Default scope is "scoped" when scoped models exist
        // (model-selector.ts:87); only the scoped item is listed.
        let lines = plain(component.render(80));
        assert!(lines.join("\n").contains("(all/scoped)"));
        let rows = list_rows(&lines);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], "→ a1 [alpha]");
        // Tab switches to "all" (full catalog).
        component.handle_input("\t");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows.len(), 3);
        // Tab switches back to "scoped".
        component.handle_input("\t");
        let rows = list_rows(&component.render(80));
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn escape_cancels_and_closes() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(MODELS_JSON).await;
        let (mut component, _, _, cancels) = build(None, runtime, Vec::new(), None, None, None);
        component.handle_input("\x1b");
        assert_eq!(*cancels.lock().unwrap(), 1);
        // The component is closed; the in-flight refresh (if any) no longer
        // applies. There is no public closed flag — the cancel callback is
        // the observable contract.
    }

    #[tokio::test]
    async fn refresh_reloads_catalog_and_reports_status() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "beta": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                    "models": [{"id": "b1", "name": "Beta One"}]
                }
            }}"#,
        )
        .await;
        let (component, _, _, _) = build(None, runtime.clone(), Vec::new(), None, None, None);
        // Add a provider while the background refresh is still queued: the
        // constructor's spawn runs on the next await, so it must observe the
        // new catalog (model-selector.ts:186 `loadModelsFromSnapshot`).
        let agent_dir = _tmp.0.join("agent");
        std::fs::write(agent_dir.join("models.json"), MODELS_JSON).expect("rewrite models.json");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let lines = plain(component.render(80)).join("\n");
            if lines.contains("Model catalogs refreshed.") && lines.contains("a1") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "refresh never applied: {lines}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn refresh_reports_catalog_errors() {
        install_keybindings();
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "alpha": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                    "models": [{"id": "a1", "name": "Alpha One"}]
                },
                "broken": {
                    "baseUrl": "https://api.example.com/v1",
                    "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                    "models": [{"id": "x1"}]
                }
            }}"#,
        )
        .await;
        assert!(runtime.get_error().is_some(), "broken provider must error");
        let (component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let lines = plain(component.render(80)).join("\n");
            // get_error reports the composition error; the success status
            // must not appear.
            if lines.contains("no \"api\" specified") {
                assert!(!lines.contains("Model catalogs refreshed."));
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "error status never applied: {lines}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A provider whose catalog refresh stays pending until the test
    /// releases it, so the refresh-completion → re-filter path is
    /// deterministic.
    struct GatedCatalogProvider {
        id: String,
        auth: rpi_ai::auth::ProviderAuth,
        model: Model,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl rpi_ai::models::Provider for GatedCatalogProvider {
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
            Err("GatedCatalogProvider does not stream".to_owned())
        }

        fn refresh_models(
            &self,
            context: rpi_ai::models::RefreshModelsContext,
        ) -> Option<futures::future::BoxFuture<'_, Result<(), rpi_ai::auth::ModelsError>>> {
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            Some(Box::pin(async move {
                // Phase 1 (cached restore) passes `allow_network = false`,
                // including the fire-and-forget refresh inside
                // `register_native_provider`; only block the network phase
                // the selector's refresh runs.
                if !context.allow_network {
                    return Ok(());
                }
                started.notify_one();
                release.notified().await;
                Ok(())
            }))
        }
    }

    /// FR-A R2 refresh path: a query active across a completed background
    /// catalog refresh re-highlights row 0 instead of keeping the
    /// pre-refresh numeric position (upstream `refreshModels` →
    /// `filterModels`, model-selector.ts:208-209/298-301 @ b4afdddf).
    #[tokio::test]
    async fn query_stays_on_row_zero_across_catalog_refresh() {
        install_keybindings();
        const ENV_KEY: &str = "RPI_TEST_MODEL_SELECTOR_GATED_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "alpha": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                    "models": [{"id": "a1", "name": "Alpha One"}]
                },
                "beta": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                    "models": [
                        {"id": "b1", "name": "Beta One"},
                        {"id": "b2", "name": "Beta Two"},
                        {"id": "b3", "name": "Beta Three"}
                    ]
                }
            }}"#,
        )
        .await;
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        runtime
            .register_native_provider(Arc::new(GatedCatalogProvider {
                id: "gated".to_owned(),
                auth: rpi_ai::auth::ProviderAuth {
                    api_key: Some(Arc::new(rpi_ai::auth::helpers::env_api_key_auth(
                        "Test API key",
                        &[ENV_KEY],
                    ))),
                    oauth: None,
                },
                model: slow_provider_model("gated"),
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }))
            .await
            .expect("register gated provider");
        let (mut component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        // The constructor's refresh is now blocked inside the provider.
        started.notified().await;
        // Query "b" matches the three beta rows; move to row 1 so a stale
        // numeric position survives the refresh under the old rule.
        component.handle_input("b");
        component.handle_input("\x1b[B");
        {
            let state = lock(&component.state);
            assert_eq!(state.filtered_models.len(), 3);
            assert_eq!(state.selected_index, 1);
        }
        release.notify_one();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let lines = plain(component.render(80));
            if lines.join("\n").contains("Model catalogs refreshed.") {
                assert_eq!(list_rows(&lines)[0], "→ b1 [beta]");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "refresh never applied"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// A provider whose catalog refresh parks longer than the selector's
    /// 15 s aggregate timeout (V17-08 #63).
    struct SlowCatalogProvider {
        id: String,
        auth: rpi_ai::auth::ProviderAuth,
        model: Model,
    }

    impl rpi_ai::models::Provider for SlowCatalogProvider {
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
            Err("SlowCatalogProvider does not stream".to_owned())
        }

        fn refresh_models(
            &self,
            _context: rpi_ai::models::RefreshModelsContext,
        ) -> Option<futures::future::BoxFuture<'_, Result<(), rpi_ai::auth::ModelsError>>> {
            Some(Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            }))
        }
    }

    fn slow_provider_model(provider: &str) -> Model {
        Model {
            id: "slow-model".to_owned(),
            name: "Slow Model".to_owned(),
            api: rpi_ai::types::ApiKind::from("openai-completions"),
            provider: provider.to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![rpi_ai::types::InputModality::Text],
            input_limits: None,
            cost: rpi_ai::types::ModelCost::default(),
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        }
    }

    /// #63 test plan: the 15 s aggregate bound aborts the refresh and the
    /// cached catalog list stays (no blank state).
    #[tokio::test(start_paused = true)]
    async fn refresh_times_out_and_keeps_the_cached_catalog() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_SELECTOR_TIMEOUT_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let runtime = ModelRuntime::create(crate::core::model_runtime::CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: crate::core::model_runtime::ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        runtime
            .register_native_provider(Arc::new(SlowCatalogProvider {
                id: "slow-catalog".to_owned(),
                auth: rpi_ai::auth::ProviderAuth {
                    api_key: Some(Arc::new(rpi_ai::auth::helpers::env_api_key_auth(
                        "Test API key",
                        &[ENV_KEY],
                    ))),
                    oauth: None,
                },
                model: slow_provider_model("slow-catalog"),
            }))
            .await
            .expect("register slow provider");

        let (component, _, _, _) = build(None, Arc::clone(&runtime), Vec::new(), None, None, None);
        // Virtual time: the 15 s timeout fires while the provider refresh
        // still has ~45 s to go.
        tokio::time::sleep(Duration::from_secs(20)).await;

        let state = lock(&component.state);
        assert_eq!(
            state.error_message.as_deref(),
            Some("Model refresh timed out; showing cached models.")
        );
        assert!(
            !state.all_models.is_empty(),
            "the cached catalog list must survive the abort"
        );
        assert!(
            state
                .all_models
                .iter()
                .any(|model| model.id == "slow-model"),
            "the slow provider's cached entry stays listed"
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    #[tokio::test]
    async fn scroll_indicator_shows_when_list_overflows() {
        install_keybindings();
        // 11 models — maxVisible 10 — so the scroll indicator appears and
        // the row count is capped at 10.
        let mut models_json = String::new();
        for i in 1..=11 {
            models_json.push_str(&format!(r#"{{"id": "m{i}", "name": "Model {i}"}},"#));
        }
        models_json.pop(); // trailing comma
        let json = format!(
            r#"{{"providers": {{"alpha": {{
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_MODEL_SELECTOR_KEY",
                "models": [{models_json}]
            }}}}}}"#
        );
        let (_tmp, runtime) = runtime_with_models_json(&json).await;
        let (component, _, _, _) = build(None, runtime, Vec::new(), None, None, None);
        let lines = plain(component.render(40));
        let joined = lines.join("\n");
        assert!(joined.contains("(1/11)"));
        let rows = lines
            .iter()
            .filter(|line| line.starts_with("→ ") || line.starts_with("  "))
            .filter(|line| line.contains('['))
            .count();
        assert_eq!(rows, 10);
    }
}
