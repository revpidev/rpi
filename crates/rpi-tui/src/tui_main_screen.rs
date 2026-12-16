//! Port of `packages/tui/src/tui-main-screen.ts` @ 4181f66: the main-screen
//! TUI renderer (upstream `TuiMainScreen`, tui-main-screen.ts:57) — the
//! differential render pipeline moved out of the pre-split `Tui`
//! (`do_render` / `full_render` / `composite_overlays` /
//! `position_hardware_cursor` / `render_children`, moved line-by-line), the
//! render-state capture/restore (tui-main-screen.ts:68-89) and the
//! `preserve_screen` stop hook (tui-main-screen.ts:101-109).
//!
//! [`TuiMainScreen`] is the clonable handle (the pre-split `Tui` struct); it
//! takes the stable-reference role of upstream's renderer `Proxy` (b103937d3).
//! The fullscreen alternate-screen renderer is `TuiAltScreen` (T31,
//! tui_alt_screen.rs). If T32's runtime mode switch needs `dyn Tui`
//! forwarding, that lands with T32. The shared engine state and behavior live
//! in `TuiBase` (tui_base.rs; see its module header for the
//! composition-over-inheritance mapping).
//!
//! Intentional differences: see the `tui.rs` header notes; this file adds
//! none of its own. The kitty image line helpers live here like upstream
//! (tui-main-screen.ts:7-40). T31 moved `composite_overlays` /
//! `apply_line_resets` / `extract_cursor_position` (and `CursorPos`) into
//! `tui_base.rs` as shared renderer helpers — the alternate-screen renderer
//! (`tui-alt-screen.ts`) uses the same three upstream functions; call sites
//! here are unchanged behavior.

use std::collections::{HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::oneshot;

use crate::terminal::{InputHandler, ResizeHandler, Terminal};
use crate::terminal_colors::TerminalColors;
use crate::terminal_image::{delete_kitty_image, get_max_kitty_image_rows, is_image_line};
use crate::tui::{
    OverlayHandle, OverlayOptions, RenderHandle, SEGMENT_RESET, SharedComponent, SharedTerminal,
    TerminalColorQueryOptions, TerminalColorSchemeListener, Tui, TuiInputListener, TuiMode,
    TuiStopOptions, lock_component, lock_shared, same_component,
};
use crate::tui_base::{
    CursorPos, RenderSchedule, RenderScheduleStats, TerminalSizeCache, TuiBase, env_flag_is_1,
    promote_pending_render, record_frame_cost, render_schedule_stats, schedule_render,
    take_render_synchronous,
};
use crate::utils::{
    slice_by_column, strip_osc133_zone_prefix, visible_width, width_divergence_extra,
};

// =============================================================================
// Kitty image line helpers (tui.ts:21-58)
// =============================================================================

/// `KITTY_SEQUENCE_PREFIX` (tui.ts:21).
const KITTY_SEQUENCE_PREFIX: &str = "\x1b_G";

/// `KittyImageHeader` (tui.ts:23-26).
#[derive(Debug, Clone, PartialEq, Eq)]
struct KittyImageHeader {
    ids: Vec<u32>,
    rows: usize,
}

/// JS `Number(value)` for Kitty parameter values: optional surrounding
/// whitespace is tolerated, anything else fails to parse.
fn parse_kitty_param_number(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

/// `parseKittyImageHeader` (tui.ts:28-51).
fn parse_kitty_image_header(line: &str) -> Option<KittyImageHeader> {
    let sequence_start = line.find(KITTY_SEQUENCE_PREFIX)?;
    let params_start = sequence_start + KITTY_SEQUENCE_PREFIX.len();
    let params_end = line[params_start..]
        .find(';')
        .map(|pos| pos + params_start)?;

    let mut ids = Vec::new();
    let mut rows = 1;
    for param in line[params_start..params_end].split(',') {
        let mut parts = param.splitn(2, '=');
        let key = parts.next();
        let Some(value) = parts.next() else { continue };
        let Some(number_value) = parse_kitty_param_number(value) else {
            continue;
        };
        if number_value == 0 || number_value > 0xffffffff {
            continue;
        }
        match key {
            Some("i") => ids.push(number_value as u32),
            Some("r") => rows = number_value as usize,
            _ => {}
        }
    }
    Some(KittyImageHeader { ids, rows })
}

/// `extractKittyImageIds` (tui.ts:53-55).
fn extract_kitty_image_ids(line: &str) -> Vec<u32> {
    parse_kitty_image_header(line)
        .map(|header| header.ids)
        .unwrap_or_default()
}

/// `extractKittyImageRows` (tui.ts:57-59).
fn extract_kitty_image_rows(line: &str) -> usize {
    parse_kitty_image_header(line)
        .map(|header| header.rows)
        .unwrap_or(1)
}

/// `RPI_TUI_DEBUG_REDRAW` (ADR-0001 rename of `PI_TUI_DEBUG_REDRAW`,
/// tui-main-screen.ts:321 @ 9841914; upstream renamed `PI_DEBUG_REDRAW` in
/// c505f4c19 / #8699 — pi-tui no longer reads coding-agent env).
const ENV_DEBUG_REDRAW: &str = "RPI_TUI_DEBUG_REDRAW";
/// `RPI_TUI_DEBUG` (ADR-0001 rename of `PI_TUI_DEBUG`, tui.ts:1577).
const ENV_TUI_DEBUG: &str = "RPI_TUI_DEBUG";

/// `new Date().toISOString()` for log lines: `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC).
fn iso_timestamp_now() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let secs = millis / 1000;
    let ms = millis % 1000;
    let days = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let (hour, minute, second) = (
        secs_of_day / 3600,
        secs_of_day % 3600 / 60,
        secs_of_day % 60,
    );
    // Howard Hinnant's civil-from-days algorithm (same as terminal.rs).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// `isTermuxSession` (tui.ts:163-165). `Boolean(process.env.TERMUX_VERSION)`:
/// an empty value is falsy in JS.
fn is_termux_session() -> bool {
    std::env::var("TERMUX_VERSION").is_ok_and(|value| !value.is_empty())
}

/// Screen row diff between the current hardware cursor and a target buffer
/// row (upstream `computeLineDiff`, tui.ts:1268-1272).
fn compute_line_diff(
    target_row: i32,
    hardware_cursor_row: i32,
    prev_viewport_top: i32,
    viewport_top: i32,
) -> i32 {
    let current_screen_row = hardware_cursor_row - prev_viewport_top;
    let target_screen_row = target_row - viewport_top;
    target_screen_row - current_screen_row
}

// Stands for a row whose terminal content is unknown: no rendered line equals
// it, so the next frame redraws the row (tui-main-screen.ts:116 @ 23b38e60).
const REDRAW_LINE: &str = "\x1b_pi:redraw\x07";

/// The lines of a frame, ready for the terminal except for the
/// [`SEGMENT_RESET`] written after each text line (`PreparedFrame`,
/// tui-main-screen.ts:119-131 @ 23b38e60).
struct PreparedFrame {
    /// Component output the lines were made from.
    raw_lines: Vec<String>,
    lines: Vec<String>,
    /// Rows below this index were made from their component line alone;
    /// [`TuiMainScreenInner::prepare_frame`] may reuse them.
    pure_rows: usize,
    /// Rows whose line may hold a Kitty image.
    kitty_rows: HashSet<usize>,
    cursor_pos: Option<CursorPos>,
}

/// Raw terminal events queued by the `Terminal::start` callbacks and drained
/// by [`TuiMainScreen::tick`] (see header note on input delivery).
enum InboxEvent {
    Input(String),
    Resize,
}

// =============================================================================
// TuiMainScreen (upstream `TuiMainScreen`, tui-main-screen.ts:57)
// =============================================================================

/// Main-screen TUI renderer with differential rendering (upstream
/// `TuiMainScreen`, tui-main-screen.ts:57 @ 4181f66; the pre-split `Tui`
/// struct, upstream `TUI` tui.ts:295 @ 2efa728).
///
/// Clonable handle around shared state; all clones refer to the same TUI.
/// Single-threaded event-loop semantics mirror upstream: drive rendering with
/// [`TuiMainScreen::tick`] / [`TuiMainScreen::pump`] from the loop thread.
#[derive(Clone)]
pub struct TuiMainScreen {
    inner: Arc<Mutex<TuiMainScreenInner>>,
    /// Shared with `TuiBase::terminal`; used directly by `pump` /
    /// `with_terminal` so blocking terminal waits never hold the inner lock.
    terminal: SharedTerminal,
    schedule: Arc<Mutex<RenderSchedule>>,
    pending: Arc<Mutex<Vec<PendingOp>>>,
    inbox: Arc<Mutex<VecDeque<InboxEvent>>>,
    next_listener_id: Arc<AtomicU64>,
    next_overlay_id: Arc<AtomicU64>,
    /// Cached terminal dimensions for lock-free reads from component
    /// methods (the inner lock is held while components render).
    size_cache: TerminalSizeCache,
}

/// Mutation queued while the inner lock is held (see the `tui.rs` header
/// note on re-entrancy).
type PendingOp = Box<dyn FnOnce(&mut TuiMainScreenInner) + Send>;

/// Main-screen renderer state: the upstream `TuiMainScreen` private fields
/// (tui-main-screen.ts:59-66) plus the composed [`TuiBase`]. Rust has no
/// inheritance; the `Deref`/`DerefMut` to the base keeps the moved render
/// pipeline's base-field accesses (`self.overlay_stack`, `self.terminal()`,
/// ...) spelled exactly as they were on the pre-split `TuiInner`.
pub(crate) struct TuiMainScreenInner {
    base: TuiBase,
    previous_lines: Vec<String>,
    /// The frame `previous_lines` was made from; `prepare_frame` reuses its
    /// rows.
    previous_raw_lines: Vec<String>,
    previous_pure_rows: usize,
    previous_kitty_rows: HashSet<usize>,
    /// JS `Set<number>`: deduplicated, first-seen insertion order.
    previous_kitty_image_ids: Vec<u32>,
    /// 0 = no previous render; -1 after `requestRender(true)` (tui.ts:719).
    previous_width: i32,
    previous_height: i32,
    cursor_row: i32,
    hardware_cursor_row: i32,
    max_lines_rendered: usize,
    previous_viewport_top: i32,
    /// ADR-0020: content of the last overwide line logged to `rpi-tui-crash.log`;
    /// deduplicates the diagnostic snapshot while a persistent overwide line
    /// streams (render no longer stops on the first offense).
    last_overwide_log_line: Option<String>,
    /// V111-05 test instrumentation: lines made ready for the terminal this
    /// frame (the Rust counterpart of upstream's `CountingTuiMainScreen`).
    #[cfg(test)]
    prepared_text_lines: usize,
}

impl Deref for TuiMainScreenInner {
    type Target = TuiBase;

    fn deref(&self) -> &TuiBase {
        &self.base
    }
}

impl DerefMut for TuiMainScreenInner {
    fn deref_mut(&mut self) -> &mut TuiBase {
        &mut self.base
    }
}

/// `TuiMainScreenRenderState` (tui-main-screen.ts:46-54 @ 4181f66): the seven
/// main-screen render-state fields captured/restored across a renderer swap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TuiMainScreenRenderState {
    pub previous_lines: Vec<String>,
    pub previous_width: i32,
    pub previous_height: i32,
    pub cursor_row: i32,
    pub hardware_cursor_row: i32,
    pub max_lines_rendered: usize,
    pub previous_viewport_top: i32,
}

impl TuiMainScreen {
    /// Upstream `new TUI(terminal)` (tui.ts:329).
    pub fn new(terminal: Box<dyn Terminal + Send>) -> TuiMainScreen {
        Self::with_options(terminal, None, None)
    }

    /// Upstream `new TUI(terminal, showHardwareCursor?, logDirectory?)`
    /// (tui.ts:329-336).
    pub fn with_options(
        terminal: Box<dyn Terminal + Send>,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
    ) -> TuiMainScreen {
        let size_cache = TerminalSizeCache {
            rows: Arc::new(AtomicU16::new(terminal.rows())),
            columns: Arc::new(AtomicU16::new(terminal.columns())),
        };
        let terminal: SharedTerminal = Arc::new(Mutex::new(terminal));
        Self::build(terminal, show_hardware_cursor, log_directory, size_cache)
    }

    /// T32 variant of [`TuiMainScreen::with_options`] that takes an existing
    /// [`SharedTerminal`] instead of a `Box<dyn Terminal>`, so `switch_tui_mode`
    /// (interactive-mode.ts:808-814 @ b103937d3) can reuse the same terminal
    /// across renderer swaps. The size cache is seeded from the terminal's
    /// current dimensions.
    pub fn with_shared_terminal(
        terminal: SharedTerminal,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
    ) -> TuiMainScreen {
        let (rows, columns) = {
            let t = lock_shared(&terminal);
            (t.rows(), t.columns())
        };
        let size_cache = TerminalSizeCache {
            rows: Arc::new(AtomicU16::new(rows)),
            columns: Arc::new(AtomicU16::new(columns)),
        };
        Self::build(terminal, show_hardware_cursor, log_directory, size_cache)
    }

    /// Shared body of [`with_options`] / [`with_shared_terminal`].
    fn build(
        terminal: SharedTerminal,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
        size_cache: TerminalSizeCache,
    ) -> TuiMainScreen {
        let schedule = Arc::new(Mutex::new(RenderSchedule::default()));
        let base = TuiBase::new(
            Arc::clone(&terminal),
            show_hardware_cursor,
            log_directory,
            Arc::clone(&schedule),
            size_cache.clone(),
        );
        let inner = TuiMainScreenInner {
            base,
            previous_lines: Vec::new(),
            previous_raw_lines: Vec::new(),
            previous_pure_rows: 0,
            previous_kitty_rows: HashSet::new(),
            previous_kitty_image_ids: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            cursor_row: 0,
            hardware_cursor_row: 0,
            max_lines_rendered: 0,
            previous_viewport_top: 0,
            last_overwide_log_line: None,
            #[cfg(test)]
            prepared_text_lines: 0,
        };
        TuiMainScreen {
            inner: Arc::new(Mutex::new(inner)),
            terminal,
            schedule,
            pending: Arc::new(Mutex::new(Vec::new())),
            inbox: Arc::new(Mutex::new(VecDeque::new())),
            next_listener_id: Arc::new(AtomicU64::new(1)),
            next_overlay_id: Arc::new(AtomicU64::new(1)),
            size_cache,
        }
    }

    // --- lock helpers -----------------------------------------------------

    fn lock_inner(&self) -> MutexGuard<'_, TuiMainScreenInner> {
        lock_shared(&self.inner)
    }

    /// Run `op` against the inner state. When the inner lock is already held
    /// (re-entrant call from a component mid-dispatch, or from another
    /// thread), the op is queued and runs after the in-progress work
    /// completes (see header note on re-entrancy).
    pub(crate) fn run_or_queue(&self, op: impl FnOnce(&mut TuiMainScreenInner) + Send + 'static) {
        match self.inner.try_lock() {
            Ok(mut inner) => {
                op(&mut inner);
                drop(inner);
                self.drain_pending_ops();
            }
            Err(_) => lock_shared(&self.pending).push(Box::new(op)),
        }
    }

    /// Read from the inner state; returns `None` on lock contention
    /// (re-entrant read from a component mid-dispatch).
    pub(crate) fn try_read<R>(&self, read: impl FnOnce(&TuiMainScreenInner) -> R) -> Option<R> {
        self.inner.try_lock().ok().map(|inner| read(&inner))
    }

    fn drain_pending_ops(&self) {
        loop {
            let ops: Vec<PendingOp> = std::mem::take(&mut *lock_shared(&self.pending));
            if ops.is_empty() {
                return;
            }
            let mut inner = self.lock_inner();
            for op in ops {
                op(&mut inner);
            }
        }
    }

    // --- container API (upstream `TUI extends Container`) -----------------

    /// Upstream `addChild` (container.ts via `Container`, tui.ts:259).
    pub fn add_child(&self, component: SharedComponent) {
        self.run_or_queue(move |inner| inner.children.push(component));
    }

    /// Upstream `removeChild` (identity comparison, tui.ts:263).
    pub fn remove_child(&self, component: &SharedComponent) {
        let component = Arc::clone(component);
        self.run_or_queue(move |inner| {
            if let Some(index) = inner
                .children
                .iter()
                .position(|child| same_component(child, &component))
            {
                inner.children.remove(index);
            }
        });
    }

    /// Rust addition (T12-S5a `showSelector`): insert a child at a specific
    /// position. Upstream swaps `editorContainer` contents in place; the port
    /// swaps the editor child in the TUI's child list, so position-preserving
    /// replacement needs an insert. Out-of-range indexes append.
    pub fn insert_child_at(&self, index: usize, component: SharedComponent) {
        self.run_or_queue(move |inner| {
            let index = index.min(inner.children.len());
            inner.children.insert(index, component);
        });
    }

    /// Rust addition: atomically swap `old` for `new` in the child list,
    /// preserving `old`'s position. Unlike a `child_position` +
    /// `remove_child` + `insert_child_at` sequence, the position lookup runs
    /// inside the same locked op, so it is safe to call mid-dispatch (when
    /// the inner lock is already held, `child_position` would fail and the
    /// fallback would append at the end). If `old` is not mounted, `new` is
    /// appended unless it is already mounted.
    pub fn swap_child(&self, old: &SharedComponent, new: &SharedComponent) {
        let old = Arc::clone(old);
        let new = Arc::clone(new);
        self.run_or_queue(move |inner| {
            if let Some(index) = inner
                .children
                .iter()
                .position(|child| same_component(child, &old))
            {
                inner.children[index] = new;
            } else if !inner
                .children
                .iter()
                .any(|child| same_component(child, &new))
            {
                inner.children.push(new);
            }
        });
    }

    /// Rust addition (T12-S5a `showSelector`): the position of a child in
    /// the TUI's child list (identity comparison). `None` on lock contention
    /// or when not mounted.
    pub fn child_position(&self, component: &SharedComponent) -> Option<usize> {
        self.try_read(|inner| {
            inner
                .children
                .iter()
                .position(|child| same_component(child, component))
        })
        .flatten()
    }

    /// Rust addition (T12-S5a `showSelector`): the number of top-level
    /// children. 0 on lock contention.
    pub fn children_len(&self) -> usize {
        self.try_read(|inner| inner.children.len()).unwrap_or(0)
    }

    /// Rust addition (T32 `switch_tui_mode`): snapshot the child list for
    /// re-mounting after a renderer swap (interactive-mode.ts:793 @ b103937d3).
    /// Empty on lock contention.
    pub fn children(&self) -> Vec<SharedComponent> {
        self.try_read(|inner| inner.children.clone())
            .unwrap_or_default()
    }

    /// Upstream `clear` (tui.ts:270).
    pub fn clear(&self) {
        self.run_or_queue(|inner| inner.children.clear());
    }

    // --- focus ------------------------------------------------------------

    /// Upstream `setFocus` (tui.ts:368).
    pub fn set_focus(&self, component: Option<SharedComponent>) {
        self.run_or_queue(move |inner| inner.set_focus(component));
    }

    /// `setFocus` variant that NEVER blocks on the inner lock's drain path
    /// (V13-05 FR-B R1, M2): `run_or_queue` executes the op under a
    /// try_lock, but its uncontended branch then calls
    /// `drain_pending_ops`, which acquires `inner` with a BLOCKING lock.
    /// Calling that while a caller-held component-container lock is held
    /// opens an ABBA window (the render path holds `inner` and takes
    /// container locks through `SharedChild::render`), so this variant
    /// simply skips the drain: on contention the op stays queued and is
    /// drained by the event loop's many existing drain sites (tick /
    /// render_now / after input), exactly like `run_or_queue`'s contended
    /// branch. Used by `swap_editor_region`, which must issue the focus
    /// change INSIDE the editor-container critical section so no render
    /// deadline can observe the swapped container with the previous
    /// focus.
    pub fn set_focus_nonblocking(&self, component: Option<SharedComponent>) {
        match self.inner.try_lock() {
            Ok(mut inner) => {
                inner.set_focus(component);
            }
            Err(_) => {
                lock_shared(&self.pending).push(Box::new(move |inner| inner.set_focus(component)))
            }
        }
    }

    // --- overlay API ------------------------------------------------------

    /// Upstream `showOverlay` (tui.ts:495). Returns a handle to control the
    /// overlay's visibility and focus.
    pub fn show_overlay(
        &self,
        component: SharedComponent,
        options: Option<OverlayOptions>,
    ) -> OverlayHandle {
        let entry_id = self.next_overlay_id.fetch_add(1, Ordering::Relaxed);
        self.run_or_queue(move |inner| inner.show_overlay(entry_id, component, options));
        OverlayHandle::new(Arc::new(self.clone()), entry_id)
    }

    /// Upstream `hideOverlay`: hide the topmost overlay and restore previous
    /// focus (tui.ts:591).
    pub fn hide_overlay(&self) {
        self.run_or_queue(|inner| inner.hide_overlay());
    }

    /// Upstream `hasOverlay` (tui.ts:607). Returns false on lock contention.
    pub fn has_overlay(&self) -> bool {
        self.try_read(|inner| inner.has_overlay()).unwrap_or(false)
    }

    /// Upstream `get hasOverlayEntries` (tui.ts:358-360 @ 4181f66, made
    /// public in b103937d3): any overlay entries, visible or not. Returns
    /// false on lock contention.
    pub fn has_overlay_entries(&self) -> bool {
        self.try_read(|inner| inner.has_overlay_entries())
            .unwrap_or(false)
    }

    /// Upstream `getFocusedComponent` (tui.ts:414-416 @ 4181f66, made public
    /// in b103937d3). Returns `None` on lock contention.
    pub fn get_focused_component(&self) -> Option<SharedComponent> {
        self.try_read(|inner| inner.focused_component.clone())
            .flatten()
    }

    /// Access the terminal (upstream `public terminal`, tui.ts:296). Blocks on
    /// the terminal lock only (never the inner lock, so it cannot starve
    /// behind the driver's pump loop) — event-loop / setup code only, never
    /// from within a component's `handle_input` / `render`.
    pub fn with_terminal<R>(&self, f: impl FnOnce(&mut dyn Terminal) -> R) -> R {
        f(&mut **lock_shared(&self.terminal))
    }

    // --- listeners --------------------------------------------------------

    /// Upstream `addInputListener` (tui.ts:651). Returns an id for
    /// [`TuiMainScreen::remove_input_listener`] (upstream returns an unsubscribe
    /// closure).
    pub fn add_input_listener(&self, listener: TuiInputListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.run_or_queue(move |inner| inner.input_listeners.push((id, listener)));
        id
    }

    /// Upstream `removeInputListener` (tui.ts:658).
    pub fn remove_input_listener(&self, id: u64) {
        self.run_or_queue(move |inner| inner.input_listeners.retain(|(lid, _)| *lid != id));
    }

    /// Global callback for the debug key (Shift+Ctrl+D), invoked before input
    /// is forwarded to the focused component (upstream `onDebug`, tui.ts:305).
    pub fn set_on_debug(&self, on_debug: Option<Box<dyn FnMut() + Send>>) {
        self.run_or_queue(move |inner| inner.on_debug = on_debug);
    }

    /// Take the debug callback so `switch_tui_mode` can move it to the new
    /// renderer (interactive-mode.ts:798, 816). `None` on lock contention
    /// (same fallback discipline as [`TuiMainScreen::children`]).
    pub fn take_on_debug(&self) -> Option<Box<dyn FnMut() + Send>> {
        self.inner
            .try_lock()
            .ok()
            .and_then(|mut inner| inner.on_debug.take())
    }

    /// Upstream `onTerminalColorSchemeChange` (tui.ts:662). Returns an id for
    /// [`TuiMainScreen::remove_terminal_color_scheme_listener`].
    pub fn on_terminal_color_scheme_change(&self, listener: TerminalColorSchemeListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.run_or_queue(move |inner| inner.terminal_color_scheme_listeners.push((id, listener)));
        id
    }

    /// Remove a color scheme listener registered with
    /// [`TuiMainScreen::on_terminal_color_scheme_change`].
    pub fn remove_terminal_color_scheme_listener(&self, id: u64) {
        self.run_or_queue(move |inner| {
            inner
                .terminal_color_scheme_listeners
                .retain(|(lid, _)| *lid != id);
        });
    }

    /// Upstream `setTerminalColorSchemeNotifications` (tui.ts:669).
    pub fn set_terminal_color_scheme_notifications(&self, enabled: bool) {
        self.run_or_queue(move |inner| inner.set_terminal_color_scheme_notifications(enabled));
    }

    /// Number of registered terminal color-scheme listeners (observability
    /// for the `switch_tui_mode` theme-listener rebind,
    /// interactive-mode.ts:827).
    pub fn terminal_color_scheme_listener_count(&self) -> usize {
        self.try_read(|inner| inner.terminal_color_scheme_listeners.len())
            .unwrap_or(0)
    }

    // --- terminal introspection queries -----------------------------------

    /// Upstream `queryTerminalColors` (tui.ts:1470): the OSC 10/11/4 + DA1
    /// single-pass query. The timeout is fired by [`TuiMainScreen::tick`].
    pub fn query_terminal_colors(
        &self,
        options: TerminalColorQueryOptions,
    ) -> oneshot::Receiver<TerminalColors> {
        let (sender, receiver) = oneshot::channel();
        let deadline = Instant::now() + options.timeout;
        self.run_or_queue(move |inner| {
            inner.start_terminal_color_query(deadline, options.on_late_reply, sender)
        });
        receiver
    }

    /// Rust addition (issue #77 retry): cancel in-flight color queries before
    /// a retry so the fresh query owns the next replies.
    pub fn cancel_terminal_color_queries(&self) {
        self.run_or_queue(|inner| inner.cancel_terminal_color_queries());
    }

    // --- settings ---------------------------------------------------------

    /// Upstream `get fullRedraws` (tui.ts:338). Returns 0 on lock contention.
    pub fn full_redraws(&self) -> u64 {
        self.try_read(|inner| inner.full_redraw_count).unwrap_or(0)
    }

    /// Upstream `getShowHardwareCursor` (tui.ts:342).
    pub fn get_show_hardware_cursor(&self) -> bool {
        self.try_read(|inner| inner.show_hardware_cursor)
            .unwrap_or(false)
    }

    /// Upstream `setShowHardwareCursor` (tui.ts:346).
    pub fn set_show_hardware_cursor(&self, enabled: bool) {
        self.run_or_queue(move |inner| inner.set_show_hardware_cursor(enabled));
    }

    /// Upstream `getClearOnShrink` (tui.ts:355).
    pub fn get_clear_on_shrink(&self) -> bool {
        self.try_read(|inner| inner.clear_on_shrink)
            .unwrap_or(false)
    }

    /// Upstream `setClearOnShrink` (tui.ts:364).
    pub fn set_clear_on_shrink(&self, enabled: bool) {
        self.run_or_queue(move |inner| inner.clear_on_shrink = enabled);
    }

    /// Upstream `invalidate` override (tui.ts:686-689): children plus
    /// overlays.
    pub fn invalidate(&self) {
        self.run_or_queue(|inner| inner.invalidate());
    }

    /// Cloneable capability handle for timer-driven components (upstream
    /// passes the whole `TUI`; see frozen-contract note on [`RenderHandle`]).
    /// The closure captures the shared render schedule weakly — storing
    /// components are owned by the TUI's child list, so a strong capture
    /// would cycle. A `force = false` request touches only that schedule, so
    /// semantics are unchanged while the TUI is alive; the call is a no-op
    /// after the TUI is dropped.
    pub fn render_handle(&self) -> RenderHandle {
        let schedule = Arc::downgrade(&self.schedule);
        RenderHandle::new(move || {
            if let Some(schedule) = schedule.upgrade() {
                schedule_render(&schedule, false, Instant::now());
            }
        })
    }

    /// Terminal row count (upstream `terminal.rows`), cached for lock-free
    /// reads. Components read this from `render`/`handle_input` while the
    /// inner lock is held, so the cache is refreshed on every render frame
    /// and initialized at construction.
    pub fn terminal_rows(&self) -> u16 {
        self.size_cache.rows.load(Ordering::Relaxed)
    }

    /// Full-render access (upstream `ui.render(width)`, tui-main-screen.ts):
    /// every child rendered as one frame. The main-screen painter itself
    /// renders incrementally, so this exists for callers that need the whole
    /// document (the `/debug` "all rendered lines" section). Empty on lock
    /// contention — mirrors [`TuiAltScreen::render`].
    pub fn render(&self, width: usize) -> Vec<String> {
        self.try_read(|inner| inner.render_children(width as i32))
            .unwrap_or_default()
    }

    // --- lifecycle and driving --------------------------------------------

    /// Upstream `start` (tui.ts:691-705 @ 4181f66); the terminal callbacks
    /// queue into the inbox (see the `tui.rs` header note on input delivery),
    /// the base runs the common start segment.
    pub fn start(&self) {
        let mut inner = self.lock_inner();
        let input_inbox = Arc::clone(&self.inbox);
        let on_input: InputHandler = Box::new(move |data: &str| {
            lock_shared(&input_inbox).push_back(InboxEvent::Input(data.to_string()));
        });
        let resize_inbox = Arc::clone(&self.inbox);
        let on_resize: ResizeHandler = Box::new(move || {
            lock_shared(&resize_inbox).push_back(InboxEvent::Resize);
        });
        inner.start_common(on_input, on_resize);
    }

    /// Upstream `stop(options)` (tui.ts:745-755 @ 4181f66).
    /// `options.preserve_screen` skips the cursor-to-content-end sequence
    /// (upstream `beforeTerminalStop`, tui-main-screen.ts:101-109); the
    /// default path is unchanged.
    pub fn stop(&self, options: TuiStopOptions) {
        self.lock_inner().stop_internal(options);
    }

    /// Non-blocking [`TuiMainScreen::stop`] for the panic/signal recovery path
    /// (`recovery.rs`): returns `false` without restoring when the inner lock
    /// is held (e.g. the panicking thread holds it mid-render), so the caller
    /// can fall back to a fixed restore sequence instead of deadlocking.
    /// Poisoning is recovered the same way as [`lock_shared`].
    pub(crate) fn try_stop(&self, options: TuiStopOptions) -> bool {
        use std::sync::TryLockError;
        let mut inner = match self.inner.try_lock() {
            Ok(inner) => inner,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        inner.stop_internal(options);
        true
    }

    /// Enqueue a full [`TuiMainScreen::stop`] for the recovery fallback (`recovery.rs`)
    /// used when the inner lock cannot be taken: the op runs on the next
    /// [`TuiMainScreen::tick`] pending-op drain, writing the complete restore sequence
    /// and setting `stopped` so later renders short-circuit. When the panic
    /// happened on the event-loop thread itself nothing drains the op — no
    /// renders follow either, so the minimal fallback sequence stands.
    pub(crate) fn queue_stop(&self, options: TuiStopOptions) {
        lock_shared(&self.pending).push(Box::new(move |inner| inner.stop_internal(options)));
    }

    /// Upstream `requestRender(force)` (tui.ts:765-774 @ 4181f66, 29d9f087c).
    ///
    /// Records render intent; the actual render happens on [`TuiMainScreen::tick`] once
    /// the deadline is reached (immediate for `force`, 16ms-throttled
    /// otherwise). With `force`, the previous frame state is reset so the
    /// next render takes the full-clear path — upstream `resetRenderState` +
    /// `requestImmediateRender` (tui.ts:766-770); the immediate arm is the
    /// `deadline = now` set by the force branch of `schedule_render`.
    pub fn request_render(&self, force: bool) {
        if force {
            self.run_or_queue(TuiMainScreenInner::reset_render_state);
        }
        schedule_render(&self.schedule, force, Instant::now());
    }

    /// Upstream `renderNow` (tui.ts:757-763 @ 4181f66): render synchronously,
    /// bypassing the throttle. `force` resets the render state first so the
    /// render takes the full-clear path. While stopped, `do_render`
    /// short-circuits (the render is a no-op), matching upstream.
    pub fn render_now(&self, force: bool) {
        let mut inner = self.lock_inner();
        if force {
            inner.reset_render_state();
        }
        take_render_synchronous(&self.schedule, Instant::now());
        let started = Instant::now();
        inner.do_render();
        let frame_cost = started.elapsed();
        drop(inner);
        record_frame_cost(&self.schedule, frame_cost);
        self.drain_pending_ops();
    }

    /// Render schedule snapshot (V19-06): latest-wins generations, the
    /// adaptive backpressure tier and the latest frame cost.
    pub fn render_schedule_stats(&self) -> RenderScheduleStats {
        render_schedule_stats(&self.schedule)
    }

    /// `captureRenderState` (tui-main-screen.ts:68-78): shallow-copy the
    /// seven render-state fields for a later
    /// [`TuiMainScreen::restore_render_state`] (renderer swap). Takes the
    /// inner lock directly — event-loop code only, never from within a
    /// component's `handle_input` / `render` (same constraint as
    /// [`TuiMainScreen::with_terminal`]).
    pub fn capture_render_state(&self) -> TuiMainScreenRenderState {
        let inner = self.lock_inner();
        TuiMainScreenRenderState {
            previous_lines: inner.previous_lines.clone(),
            previous_width: inner.previous_width,
            previous_height: inner.previous_height,
            cursor_row: inner.cursor_row,
            hardware_cursor_row: inner.hardware_cursor_row,
            max_lines_rendered: inner.max_lines_rendered,
            previous_viewport_top: inner.previous_viewport_top,
        }
    }

    /// `restoreRenderState` (tui-main-screen.ts:80-89): image lines are
    /// filtered to `""` and the kitty image id set cleared — the images they
    /// referenced were deleted with the previous renderer's output.
    pub fn restore_render_state(&self, state: TuiMainScreenRenderState) {
        self.run_or_queue(move |inner| inner.restore_render_state(state));
    }

    /// The next instant at which [`TuiMainScreen::tick`] has work to do: a pending
    /// render deadline, the earliest unsettled introspection query timeout,
    /// or a terminal-side flush deadline (for event-loop timeout
    /// computation; Rust addition replacing upstream's implicit timers).
    /// While stopped, a pending render is deferred until the restart and not
    /// reported here (see header note); query timeouts fire regardless of
    /// stopped, like upstream's `setTimeout`.
    pub fn next_deadline(&self) -> Option<Instant> {
        let render_deadline = {
            let schedule = lock_shared(&self.schedule);
            if schedule.requested {
                schedule.deadline
            } else {
                None
            }
        };
        let inner = self.lock_inner();
        let query_deadline = inner.next_query_deadline();
        let terminal_deadline = inner.terminal().next_flush_deadline();
        let render_deadline = if inner.stopped { None } else { render_deadline };
        [render_deadline, query_deadline, terminal_deadline]
            .into_iter()
            .flatten()
            .min()
    }

    /// Whether unprocessed input events, queued mutations, a pending render
    /// or an expired introspection query timeout exist (event loops can use
    /// this to tick without waiting). While stopped, a pending render is
    /// deferred until the restart and does not count (see header note);
    /// unexpired query timeouts do not count either — [`TuiMainScreen::next_deadline`]
    /// covers them.
    pub fn has_pending_work(&self) -> bool {
        if !lock_shared(&self.inbox).is_empty() || !lock_shared(&self.pending).is_empty() {
            return true;
        }
        let render_requested = lock_shared(&self.schedule).requested;
        let inner = self.lock_inner();
        if render_requested && !inner.stopped {
            return true;
        }
        inner.has_expired_query(Instant::now())
    }

    /// Drive the TUI: drain queued input events through the upstream
    /// `handleInput` flow, run queued mutations, then fire the render
    /// deadline and introspection query timeouts that expired by `now`.
    pub fn tick(&self, now: Instant) {
        let mut dispatched_input = false;
        loop {
            let event = lock_shared(&self.inbox).pop_front();
            match event {
                Some(InboxEvent::Input(data)) => {
                    dispatched_input = true;
                    self.lock_inner().handle_input(&data);
                    self.drain_pending_ops();
                }
                Some(InboxEvent::Resize) => {
                    dispatched_input = true;
                    self.request_render(false);
                }
                None => break,
            }
        }
        self.drain_pending_ops();
        // V19-06 FR-D R3: a frame owed to keyboard/mouse/paste/resize input
        // is latency-class and never waits behind the 30/20 fps backoff.
        if dispatched_input {
            promote_pending_render(&self.schedule, now);
        }
        self.lock_inner().tick(now);
        self.drain_pending_ops();
    }

    /// Wait up to `timeout` (`None` = indefinitely) for a terminal event,
    /// then drive the TUI like [`TuiMainScreen::tick`]. Mirrors the upstream event
    /// loop: terminal events arrive on the terminal's event source during the
    /// wait and are dispatched (to the `start` callbacks, which queue them
    /// into the inbox) right after. Returns whether the terminal dispatched
    /// at least one event.
    /// Take a dead-terminal I/O error observed by this screen's terminal or
    /// the process-global stdin reader.
    pub fn take_terminal_lost_error(&self) -> Option<String> {
        crate::terminal::take_terminal_lost_error()
            .or_else(|| lock_shared(&self.terminal).take_terminal_lost_error())
    }

    pub fn pump(&self, timeout: Option<Duration>) -> bool {
        // The blocking wait happens on the terminal's event source WITHOUT
        // holding any lock: the driver parks here between frames, and
        // `std::sync::Mutex` is not FIFO-fair, so a lock held across the wait
        // starves blocking lockers on other threads for an unbounded time
        // (see `SharedTerminal`).
        let source = lock_shared(&self.terminal).event_source();
        let Some(source) = source else {
            // No lock-free event source (virtual test terminals, or before
            // `start` / after `stop`): legacy behavior, the wait happens
            // inside the terminal lock.
            let dispatched = lock_shared(&self.terminal).pump(timeout);
            self.tick(Instant::now());
            return dispatched;
        };
        let first = source.wait(timeout);
        let mut dispatched = false;
        {
            let mut terminal = lock_shared(&self.terminal);
            if let Some(event) = first {
                terminal.dispatch_terminal_event(event);
                dispatched = true;
            }
            // Drain events that queued up behind the first one.
            while let Some(event) = source.try_recv() {
                terminal.dispatch_terminal_event(event);
                dispatched = true;
            }
            terminal.tick(Instant::now());
        }
        self.tick(Instant::now());
        dispatched
    }
}

impl TuiMainScreenInner {
    /// `resetRenderState` (tui-main-screen.ts:91-99 @ 4181f66), called by
    /// `request_render(true)` and `render_now(force)`; -1 sentinels
    /// trigger `widthChanged` / `heightChanged`, forcing a full clear.
    fn reset_render_state(&mut self) {
        self.previous_lines = Vec::new();
        self.previous_raw_lines = Vec::new();
        self.previous_pure_rows = 0;
        self.previous_kitty_rows = HashSet::new();
        self.previous_width = -1;
        self.previous_height = -1;
        self.cursor_row = 0;
        self.hardware_cursor_row = 0;
        self.max_lines_rendered = 0;
        self.previous_viewport_top = 0;
    }

    /// `stop` (tui.ts:745-755 @ 4181f66) with the main-screen
    /// `beforeTerminalStop` hook orchestrated by hand (Rust has no
    /// inheritance). A pending render deadline deliberately survives
    /// (upstream leaks it as `renderRequested`; see the `tui.rs` header note)
    /// and fires on the first `tick` after `start()`.
    fn stop_internal(&mut self, options: TuiStopOptions) {
        self.begin_stop();
        self.before_terminal_stop(options);
        self.end_stop();
    }

    /// `beforeTerminalStop` (tui-main-screen.ts:101-109): move the cursor to
    /// the end of the content to prevent overwriting/artifacts on exit.
    /// Skipped when the screen is preserved for a taking-over TUI, or when
    /// nothing was rendered.
    fn before_terminal_stop(&mut self, options: TuiStopOptions) {
        if options.preserve_screen || self.previous_lines.is_empty() {
            return;
        }
        // Overwrite the inverted cursor with a normal space to clear the artifact.
        self.terminal().write(" ");
        let target_row = self.previous_lines.len() as i32; // line after the last content
        let line_diff = target_row - self.hardware_cursor_row;
        if line_diff > 0 {
            self.terminal().write(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            self.terminal().write(&format!("\x1b[{}A", -line_diff));
        }
        self.terminal().write("\r\n");
    }

    /// Render the components and make their lines ready for the terminal
    /// (`prepareFrame`, tui-main-screen.ts:210-265 @ 23b38e60).
    ///
    /// Rows above the bottom screen depend only on their component line:
    /// overlays and the hardware cursor work on the bottom screen. The
    /// exceptions, images an overlay hides and a change of the hardware
    /// cursor setting, are handled below and in
    /// [`Self::set_show_hardware_cursor`]. Components return the same string
    /// values while their output is unchanged, so a row above the screen
    /// whose line equals last frame's takes last frame's result (ADR-0054
    /// decision 5: rpi compares by value because `Component::render` returns
    /// owned `Vec<String>`). A frame of a long transcript then does real work
    /// only for changed lines and the bottom screen.
    ///
    /// The [`SEGMENT_RESET`] ending each text line is written with it, not
    /// stored: most lines then need no change and are kept without a second
    /// copy.
    fn prepare_frame(&mut self, width: i32, height: i32) -> PreparedFrame {
        let raw_lines = self.render_children(width);
        crate::benchmark::mark_layout();
        let mut pure_rows = raw_lines.len().saturating_sub(height.max(0) as usize);
        let reuse_end = self.previous_pure_rows.min(pure_rows);
        let mut lines: Vec<String> = vec![String::new(); raw_lines.len()];
        let mut kitty_rows: HashSet<usize> = HashSet::new();
        for i in 0..raw_lines.len() {
            let raw = &raw_lines[i];
            if i < reuse_end && *raw == self.previous_raw_lines[i] {
                lines[i] = self.previous_lines[i].clone();
                if self.previous_kitty_rows.contains(&i) {
                    kitty_rows.insert(i);
                }
                continue;
            }
            // Resolve fake cursors before compositing so overlays and line
            // slicing see plain SGR codes. Drop OSC 133 markers: the terminal
            // reads 133;A as a new shell prompt, which ends program status
            // (OSC 7501).
            let stripped = strip_osc133_zone_prefix(raw);
            lines[i] = self.base.resolve_fake_cursor(stripped);
            if i < pure_rows {
                let line = std::mem::take(&mut lines[i]);
                lines[i] = self.prepare_line(line, i, &mut kitty_rows);
            }
        }

        // Composite overlays into the rendered lines (before differential
        // compare). An overlay hides the images that reach into it, also
        // those whose line is above the screen. Such a row is not pure this
        // frame: prepare it again below (preparing is idempotent), so it is
        // not reused.
        if self.has_overlay_entries() {
            let composited = self.base.composite_overlays(&lines, width, height);
            // An overlay hides the images that reach into it, also those
            // whose line is above the screen. Such a row is not pure this
            // frame: prepare it again below (preparing is idempotent), so it
            // is not reused. `get_max_kitty_image_rows()` is read after
            // compositing because rendering an overlay can register a taller
            // image (tui-main-screen.ts:245-253 @ 23b38e60).
            let scan_start = pure_rows.saturating_sub(get_max_kitty_image_rows());
            for i in scan_start..pure_rows {
                if composited.get(i) != lines.get(i) {
                    pure_rows = i;
                    break;
                }
            }
            lines = composited;
        }

        // Extract cursor position before preparing the lines, which drops the
        // markers.
        let cursor_pos = TuiBase::extract_cursor_position(&mut lines, height);

        for (i, line) in lines.iter_mut().enumerate().skip(pure_rows) {
            let taken = std::mem::take(line);
            *line = self.prepare_line(taken, i, &mut kitty_rows);
        }
        PreparedFrame {
            raw_lines,
            lines,
            pure_rows,
            kitty_rows,
            cursor_pos,
        }
    }

    /// Prepare one line and note its row in `kitty_rows` if it may hold a
    /// Kitty image (`prepareLine`, tui-main-screen.ts:267-273 @ 23b38e60).
    fn prepare_line(
        &mut self,
        line: String,
        row: usize,
        kitty_rows: &mut HashSet<usize>,
    ) -> String {
        if !is_image_line(&line) {
            #[cfg(test)]
            {
                self.prepared_text_lines += 1;
            }
            return TuiBase::prepare_text_line(&line);
        }
        if line.contains(KITTY_SEQUENCE_PREFIX) {
            kitty_rows.insert(row);
        }
        line
    }

    /// The hardware cursor setting changes how fake cursors resolve, so no
    /// row's last result stays valid (`setShowHardwareCursor`,
    /// tui-main-screen.ts:275-279 @ 23b38e60).
    fn set_show_hardware_cursor(&mut self, enabled: bool) {
        if enabled != self.base.show_hardware_cursor {
            self.previous_pure_rows = 0;
        }
        self.base.set_show_hardware_cursor(enabled);
    }

    /// Keep a frame's lines as the terminal's content, for the next frame's
    /// diff and reuse (`commitFrame`, tui-main-screen.ts:281-288 @ 23b38e60).
    fn commit_frame(&mut self, frame: PreparedFrame) {
        self.previous_kitty_image_ids =
            Self::collect_kitty_image_ids(&frame.lines, &frame.kitty_rows);
        self.previous_lines = frame.lines;
        self.previous_raw_lines = frame.raw_lines;
        self.previous_pure_rows = frame.pure_rows;
        self.previous_kitty_rows = frame.kitty_rows;
    }

    /// `collectKittyImageIds` (tui-main-screen.ts:281-290 @ 23b38e60);
    /// iterates `kittyRows` instead of scanning every line. Rows are visited
    /// in ascending order so deletion order stays deterministic; Vec keeps
    /// the JS Set's first-seen insertion order.
    fn collect_kitty_image_ids(lines: &[String], kitty_rows: &HashSet<usize>) -> Vec<u32> {
        let mut rows: Vec<usize> = kitty_rows.iter().copied().collect();
        rows.sort_unstable();
        let mut ids = Vec::new();
        for row in rows {
            let Some(line) = lines.get(row) else {
                continue;
            };
            for id in extract_kitty_image_ids(line) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// `deleteKittyImages` (tui.ts:1120-1126).
    fn delete_kitty_images(ids: &[u32]) -> String {
        let mut buffer = String::new();
        for id in ids {
            buffer.push_str(&delete_kitty_image(*id));
        }
        buffer
    }

    /// `getKittyImageReservedRows` (tui.ts:1128-1140).
    fn get_kitty_image_reserved_rows(lines: &[String], index: usize, max_index: usize) -> usize {
        let rows = extract_kitty_image_rows(lines.get(index).map_or("", String::as_str));
        if rows <= 1 {
            return 1;
        }

        let max_rows = rows.min(max_index - index + 1).min(lines.len() - index);
        let mut reserved_rows = 1;
        while reserved_rows < max_rows {
            let line = lines.get(index + reserved_rows).map_or("", String::as_str);
            if is_image_line(line) || visible_width(line) > 0 {
                break;
            }
            reserved_rows += 1;
        }
        reserved_rows
    }

    /// `expandChangedRangeForKittyImages` (tui-main-screen.ts:314-337
    /// @ 23b38e60): only the `kittyRows` sets are scanned.
    fn expand_changed_range_for_kitty_images(
        &self,
        first_changed: i32,
        last_changed: i32,
        new_lines: &[String],
        new_kitty_rows: &HashSet<usize>,
    ) -> (i32, i32) {
        let mut expanded_first = first_changed;
        let mut expanded_last = last_changed;
        let mut expand_for_lines = |lines: &[String], kitty_rows: &HashSet<usize>| {
            for &i in kitty_rows {
                let Some(line) = lines.get(i) else {
                    continue;
                };
                if extract_kitty_image_ids(line).is_empty() {
                    continue;
                }
                let block_end =
                    i + Self::get_kitty_image_reserved_rows(lines, i, lines.len() - 1) - 1;
                if i as i32 >= first_changed
                    || (i as i32 <= last_changed && block_end as i32 >= first_changed)
                {
                    expanded_first = expanded_first.min(i as i32);
                    expanded_last = expanded_last.max(block_end as i32);
                }
            }
        };

        expand_for_lines(&self.previous_lines, &self.previous_kitty_rows);
        expand_for_lines(new_lines, new_kitty_rows);
        (expanded_first, expanded_last)
    }

    /// `deleteChangedKittyImages` (tui.ts:1165-1177).
    fn delete_changed_kitty_images(&self, first_changed: i32, last_changed: i32) -> String {
        if first_changed < 0 || last_changed < first_changed {
            return String::new();
        }

        let mut ids = Vec::new();
        let max_line = (last_changed as usize).min(self.previous_lines.len().saturating_sub(1));
        for i in first_changed as usize..=max_line {
            for id in extract_kitty_image_ids(self.previous_lines.get(i).map_or("", String::as_str))
            {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }

        Self::delete_kitty_images(&ids)
    }

    /// Full render helper (upstream `fullRender` closure, tui-main-screen.ts:364-420
    /// @ 23b38e60): optionally clear scrollback and viewport, then render all
    /// new lines wrapped in synchronized output. Text lines get their
    /// [`SEGMENT_RESET`] only when written to the terminal.
    fn full_render(&mut self, clear: bool, frame: PreparedFrame, width: i32, height: i32) {
        crate::benchmark::mark_paint();
        self.full_redraw_count += 1;
        let cursor_pos = frame.cursor_pos;
        let new_lines_len = frame.lines.len();
        {
            let new_lines = &frame.lines;
            let mut buffer = String::from("\x1b[?2026h"); // begin synchronized output
            if clear {
                buffer.push_str(&Self::delete_kitty_images(&self.previous_kitty_image_ids));
                // Clear screen, home, then clear scrollback.
                buffer.push_str("\x1b[2J\x1b[H\x1b[3J");
            }
            let mut i = 0;
            while i < new_lines.len() {
                if i > 0 {
                    buffer.push_str("\r\n");
                }
                let line = &new_lines[i];
                let is_image = is_image_line(line);
                let image_reserved_rows = if is_image {
                    Self::get_kitty_image_reserved_rows(new_lines, i, new_lines.len() - 1)
                } else {
                    1
                };
                if image_reserved_rows > 1 && image_reserved_rows as i32 <= height {
                    for _ in 1..image_reserved_rows {
                        buffer.push_str("\r\n");
                    }
                    buffer.push_str(&format!("\x1b[{}A", image_reserved_rows - 1));
                    buffer.push_str(line);
                    buffer.push_str(&format!("\x1b[{}B", image_reserved_rows - 1));
                    i += image_reserved_rows;
                    continue;
                }
                let guarded = self.guard_line_width(line, i, width, new_lines);
                buffer.push_str(&guarded);
                if !is_image {
                    buffer.push_str(SEGMENT_RESET);
                }
                i += 1;
            }
            buffer.push_str("\x1b[?2026l"); // end synchronized output
            crate::benchmark::terminal_write(&buffer, || self.terminal().write(&buffer));
        }
        self.cursor_row = 0.max(new_lines_len as i32 - 1);
        self.hardware_cursor_row = self.cursor_row;
        // Reset max lines when clearing, otherwise track growth.
        if clear {
            self.max_lines_rendered = new_lines_len;
        } else {
            self.max_lines_rendered = self.max_lines_rendered.max(new_lines_len);
        }
        let buffer_length = height.max(new_lines_len as i32);
        self.previous_viewport_top = 0.max(buffer_length - height);
        self.position_hardware_cursor(cursor_pos, new_lines_len as i32);
        self.previous_width = width;
        self.previous_height = height;
        self.commit_frame(frame);
    }

    /// Width guard applied to every line before it is written to the terminal
    /// (ADR-0020, deviation D-086; rpi addition diverging from upstream, which
    /// stops the TUI and throws on overwide lines — tui-main-screen.ts:455-479
    /// @ 4181f66). Two rules:
    ///
    /// 1. Overwide lines (`visible_width > width`) are truncated with
    ///    `slice_by_column`, like the alt-screen renderer does
    ///    (`tui_alt_screen.rs`), so a component bug cannot kill the session; a
    ///    diagnostic snapshot is still written to `rpi-tui-crash.log`.
    /// 2. Lines whose pessimistic width (`visible_width` +
    ///    `width_divergence_extra`) exceeds the terminal width are truncated
    ///    until they fit pessimistically, so a terminal that renders
    ///    divergence-risk characters (emoji-property / East Asian Ambiguous)
    ///    wider than `unicode-width` measures cannot auto-wrap early and
    ///    desync the tracked cursor row.
    fn guard_line_width(
        &mut self,
        line: &str,
        index: usize,
        width: i32,
        new_lines: &[String],
    ) -> String {
        let width = width.max(0) as usize;
        let measured = visible_width(line);
        if measured > width {
            self.log_overwide_truncation(line, index, width, new_lines);
            return slice_by_column(line, 0, width, true);
        }
        let extra = width_divergence_extra(line);
        if extra > 0 && measured + extra > width {
            return slice_by_column(line, 0, width - extra, true);
        }
        line.to_string()
    }

    /// Diagnostic snapshot for a truncated overwide line: same file and
    /// payload shape as upstream's pre-throw crash log, but the header records
    /// that rendering continued. Written once per distinct offending line —
    /// unlike upstream, rendering no longer stops on the first offense, so a
    /// persistent overwide line would otherwise rewrite the file every frame.
    fn log_overwide_truncation(
        &mut self,
        line: &str,
        index: usize,
        width: usize,
        new_lines: &[String],
    ) {
        if self.last_overwide_log_line.as_deref() == Some(line) {
            return;
        }
        // Upstream crash dump: `path.join(this.logDirectory ?? os.tmpdir(),
        // "pi-tui-crash.log")` (tui-main-screen.ts:519 @ 9841914); without a
        // log directory the dump goes to the OS temp dir. This rpi-side
        // width-guard variant (ADR-0020/D-086) shares the same file.
        let crash_log_path = self
            .log_directory
            .clone()
            .unwrap_or_else(std::env::temp_dir)
            .join("rpi-tui-crash.log");
        let mut crash_data = format!(
            "Overwide rendered line truncated at {} (render continued; not a crash)\nTerminal width: {}\nLine {} visible width: {}\n\n=== All rendered lines ===\n",
            iso_timestamp_now(),
            width,
            index,
            visible_width(line)
        );
        for (i, rendered) in new_lines.iter().enumerate() {
            crash_data.push_str(&format!(
                "[{i}] (w={}) {rendered}\n",
                visible_width(rendered)
            ));
        }
        crash_data.push('\n');
        if let Some(parent) = crash_log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(&crash_log_path, crash_data).is_ok() {
            self.last_overwide_log_line = Some(line.to_string());
        }
    }

    /// `logRedraw` (tui-main-screen.ts:321-330 @ 9841914); env var renamed
    /// `PI_DEBUG_REDRAW` → `PI_TUI_DEBUG_REDRAW` (ADR-0001: `RPI_TUI_DEBUG_REDRAW`)
    /// and the log file `pi-debug.log` → `pi-tui-debug.log` (`rpi-tui-debug.log`)
    /// by c505f4c19 / #8699. With no `logDirectory` the redraw log is fully
    /// disabled even when the env is set (upstream: `PI_TUI_DEBUG_REDRAW === "1"
    /// ? this.logDirectory : undefined`, `redrawLogDirectory === undefined`
    /// returns early).
    fn log_redraw(&self, reason: &str, new_lines_len: usize, height: i32) {
        if !env_flag_is_1(ENV_DEBUG_REDRAW) {
            return;
        }
        let Some(log_directory) = &self.log_directory else {
            return;
        };
        let log_path = log_directory.join("rpi-tui-debug.log");
        let message = format!(
            "[{}] fullRender: {} (prev={}, new={}, height={})\n",
            iso_timestamp_now(),
            reason,
            self.previous_lines.len(),
            new_lines_len,
            height
        );
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .and_then(|mut file| {
                use std::io::Write;
                file.write_all(message.as_bytes())
            });
    }

    /// `doRender` (tui-main-screen.ts:340-715 @ 23b38e60).
    fn do_render(&mut self) {
        if self.stopped {
            return;
        }
        let _frame_probe = crate::benchmark::FrameProbe::new("regular");
        crate::benchmark::note_backpressure(self.schedule_stats());
        // V13-07 S5: read the terminal size ONCE per frame (upstream reads a
        // cached property, tui-main-screen.ts:182-183; each `columns()`/
        // `rows()` here is an ioctl — the old code called them four times,
        // re-acquiring the non-reentrant terminal mutex each time) and
        // reuse the locals for width/height and the lock-free size cache.
        // Resize detection still uses this per-frame read — this only
        // removes the duplicate syscalls, not the check. Both reads happen
        // under a SINGLE guard: two `terminal()` temporaries in one tuple
        // would self-deadlock (the first MutexGuard is still alive when the
        // second acquisition locks the same mutex).
        let (cols, rows) = {
            let terminal = self.terminal();
            (terminal.columns(), terminal.rows())
        };
        let width = i32::from(cols);
        let height = i32::from(rows);
        // Refresh the lock-free size cache (read by components, e.g. the
        // Editor's `terminal_rows`, which cannot take the inner lock).
        self.size_cache.rows.store(rows, Ordering::Relaxed);
        self.size_cache.columns.store(cols, Ordering::Relaxed);
        let width_changed = self.previous_width != 0 && self.previous_width != width;
        let height_changed = self.previous_height != 0 && self.previous_height != height;
        let previous_buffer_length = if self.previous_height > 0 {
            self.previous_viewport_top + self.previous_height
        } else {
            height
        };
        let mut prev_viewport_top = if height_changed {
            0.max(previous_buffer_length - height)
        } else {
            self.previous_viewport_top
        };
        let mut viewport_top = prev_viewport_top;
        let mut hardware_cursor_row = self.hardware_cursor_row;

        // Render the components and make the lines ready for the terminal
        // (tui-main-screen.ts:265-345).
        let frame = self.prepare_frame(width, height);
        let cursor_pos = frame.cursor_pos;
        let new_lines_len = frame.lines.len();

        // First render - just output everything without clearing (assumes a
        // clean screen).
        if self.previous_lines.is_empty() && !width_changed && !height_changed {
            self.log_redraw("first render", new_lines_len, height);
            self.full_render(false, frame, width, height);
            return;
        }

        // Width changes always need a full re-render because wrapping changes.
        if width_changed {
            self.log_redraw(
                &format!(
                    "terminal width changed ({} -> {})",
                    self.previous_width, width
                ),
                new_lines_len,
                height,
            );
            self.full_render(true, frame, width, height);
            return;
        }

        // Height changes normally need a full re-render to keep the visible
        // viewport aligned, but Termux changes height when the software
        // keyboard shows or hides. In that environment, a full redraw causes
        // the entire history to replay on every toggle.
        if height_changed && !is_termux_session() {
            self.log_redraw(
                &format!(
                    "terminal height changed ({} -> {})",
                    self.previous_height, height
                ),
                new_lines_len,
                height,
            );
            self.full_render(true, frame, width, height);
            return;
        }

        // Content shrunk below the working area and no overlays - re-render to
        // clear empty rows (overlays need the padding, so only do this when no
        // overlays are active).
        if self.clear_on_shrink
            && new_lines_len < self.max_lines_rendered
            && self.overlay_stack.is_empty()
        {
            self.log_redraw(
                &format!(
                    "clearOnShrink (maxLinesRendered={})",
                    self.max_lines_rendered
                ),
                new_lines_len,
                height,
            );
            self.full_render(true, frame, width, height);
            return;
        }

        // Find first and last changed lines. A missing row differs from every
        // line, also from an empty one, so added and removed rows count as
        // changed (tui-main-screen.ts:458-466 @ 23b38e60).
        let mut first_changed: i32 = -1;
        let mut last_changed: i32 = -1;
        let max_lines = new_lines_len.max(self.previous_lines.len());
        for i in 0..max_lines {
            let old_line = self.previous_lines.get(i).map(String::as_str);
            let new_line = frame.lines.get(i).map(String::as_str);
            if old_line != new_line {
                if first_changed == -1 {
                    first_changed = i as i32;
                }
                last_changed = i as i32;
            }
        }
        let appended_lines = new_lines_len > self.previous_lines.len();
        if first_changed != -1 {
            let (expanded_first, expanded_last) = self.expand_changed_range_for_kitty_images(
                first_changed,
                last_changed,
                &frame.lines,
                &frame.kitty_rows,
            );
            first_changed = expanded_first;
            last_changed = expanded_last;
        }
        let append_start = appended_lines
            && first_changed == self.previous_lines.len() as i32
            && first_changed > 0;

        // No changes - but still need to update the hardware cursor position
        // if it moved.
        if first_changed == -1 {
            crate::benchmark::mark_paint();
            self.position_hardware_cursor(cursor_pos, new_lines_len as i32);
            self.commit_frame(frame);
            self.previous_viewport_top = prev_viewport_top;
            self.previous_height = height;
            return;
        }

        // All changes are in deleted lines (nothing to render, just clear).
        if first_changed >= new_lines_len as i32 {
            if self.previous_lines.len() > new_lines_len {
                crate::benchmark::mark_paint();
                let mut buffer = String::from("\x1b[?2026h");
                buffer.push_str(&self.delete_changed_kitty_images(first_changed, last_changed));
                // Move to the end of new content (clamp to 0 for empty content).
                let target_row = 0.max(new_lines_len as i32 - 1);
                if target_row < prev_viewport_top {
                    self.log_redraw(
                        &format!(
                            "deleted lines moved viewport up ({target_row} < {prev_viewport_top})"
                        ),
                        new_lines_len,
                        height,
                    );
                    self.full_render(true, frame, width, height);
                    return;
                }
                let line_diff = compute_line_diff(
                    target_row,
                    hardware_cursor_row,
                    prev_viewport_top,
                    viewport_top,
                );
                if line_diff > 0 {
                    buffer.push_str(&format!("\x1b[{line_diff}B"));
                } else if line_diff < 0 {
                    buffer.push_str(&format!("\x1b[{}A", -line_diff));
                }
                buffer.push('\r');
                // Clear extra lines without scrolling.
                let extra_lines = self.previous_lines.len() - new_lines_len;
                if extra_lines > height.max(0) as usize {
                    self.log_redraw(
                        &format!("extraLines > height ({extra_lines} > {height})"),
                        new_lines_len,
                        height,
                    );
                    self.full_render(true, frame, width, height);
                    return;
                }
                let clear_start_offset: i32 = if new_lines_len == 0 { 0 } else { 1 };
                if extra_lines > 0 && clear_start_offset > 0 {
                    buffer.push_str(&format!("\x1b[{clear_start_offset}B"));
                }
                for i in 0..extra_lines {
                    buffer.push_str("\r\x1b[2K");
                    if i < extra_lines - 1 {
                        buffer.push_str("\x1b[1B");
                    }
                }
                let move_back = 0.max(extra_lines as i32 - 1 + clear_start_offset);
                if move_back > 0 {
                    buffer.push_str(&format!("\x1b[{move_back}A"));
                }
                buffer.push_str("\x1b[?2026l");
                crate::benchmark::terminal_write(&buffer, || self.terminal().write(&buffer));
                self.cursor_row = target_row;
                self.hardware_cursor_row = target_row;
            }
            self.position_hardware_cursor(cursor_pos, new_lines_len as i32);
            self.previous_width = width;
            self.previous_height = height;
            self.previous_viewport_top = prev_viewport_top;
            self.commit_frame(frame);
            return;
        }

        // Differential rendering can only touch what was actually visible. If
        // the first changed line is above the previous viewport, we need a
        // full redraw.
        if first_changed < prev_viewport_top {
            self.log_redraw(
                &format!("firstChanged < viewportTop ({first_changed} < {prev_viewport_top})"),
                new_lines_len,
                height,
            );
            self.full_render(true, frame, width, height);
            return;
        }

        // Render from the first changed line to the end; all updates are
        // wrapped in synchronized output.
        crate::benchmark::mark_paint();
        let mut buffer = String::from("\x1b[?2026h");
        buffer.push_str(&self.delete_changed_kitty_images(first_changed, last_changed));
        let prev_viewport_bottom = prev_viewport_top + height - 1;
        let move_target_row = if append_start {
            first_changed - 1
        } else {
            first_changed
        };
        if move_target_row > prev_viewport_bottom {
            let current_screen_row =
                0.max((height - 1).min(hardware_cursor_row - prev_viewport_top));
            let move_to_bottom = height - 1 - current_screen_row;
            if move_to_bottom > 0 {
                buffer.push_str(&format!("\x1b[{move_to_bottom}B"));
            }
            let scroll = move_target_row - prev_viewport_bottom;
            for _ in 0..scroll {
                buffer.push_str("\r\n");
            }
            prev_viewport_top += scroll;
            viewport_top += scroll;
            hardware_cursor_row = move_target_row;
        }

        // Move cursor to the first changed line (use hardwareCursorRow for the
        // actual position).
        let line_diff = compute_line_diff(
            move_target_row,
            hardware_cursor_row,
            prev_viewport_top,
            viewport_top,
        );
        if line_diff > 0 {
            buffer.push_str(&format!("\x1b[{line_diff}B"));
        } else if line_diff < 0 {
            buffer.push_str(&format!("\x1b[{}A", -line_diff));
        }

        // Move to column 0.
        buffer.push_str(if append_start { "\r\n" } else { "\r" });

        // Only render changed lines (firstChanged to lastChanged), not all
        // lines to end. This reduces flicker when only a single line changes
        // (e.g., spinner animation).
        let render_end = last_changed.min(new_lines_len as i32 - 1);
        let mut i = first_changed;
        let mut fallback_full_render = false;
        while i <= render_end {
            if i > first_changed {
                buffer.push_str("\r\n");
            }
            let line = frame.lines[i as usize].clone();
            let is_image = is_image_line(&line);
            let image_reserved_rows = if is_image {
                Self::get_kitty_image_reserved_rows(
                    &frame.lines,
                    i as usize,
                    render_end.max(0) as usize,
                )
            } else {
                1
            };
            if image_reserved_rows > 1 {
                // #12548 / #12597 (tui-main-screen.ts:500-507 @ fb0fe823):
                // pre-clearing may scroll the screen when the image is
                // appended at the bottom, like any appended line. Moving
                // back up to the image's first row only fails when the image
                // is taller than the screen — the same condition the full
                // redraw uses for its own row reservation. The former
                // "would scroll" fallback cleared the screen and scrollback
                // on practically every image append.
                if image_reserved_rows > height as usize {
                    self.log_redraw(
                        &format!(
                            "kitty image taller than screen ({image_reserved_rows} > {height})"
                        ),
                        new_lines_len,
                        height,
                    );
                    fallback_full_render = true;
                    break;
                }

                buffer.push_str("\x1b[2K");
                for _ in 1..image_reserved_rows {
                    buffer.push_str("\r\n\x1b[2K");
                }
                buffer.push_str(&format!("\x1b[{}A", image_reserved_rows - 1));
                buffer.push_str(&line);
                buffer.push_str(&format!("\x1b[{}B", image_reserved_rows - 1));
                i += image_reserved_rows as i32;
                continue;
            }

            // ADR-0020 (deviation D-086): overwide lines are truncated via
            // `guard_line_width` instead of upstream's stop + throw, so a
            // component bug cannot kill the session.
            buffer.push_str("\x1b[2K"); // clear current line
            let line = match is_image {
                true => line,
                false => self.guard_line_width(&line, i as usize, width, &frame.lines),
            };
            buffer.push_str(&line);
            if !is_image {
                buffer.push_str(SEGMENT_RESET);
            }
            i += 1;
        }
        if fallback_full_render {
            self.full_render(true, frame, width, height);
            return;
        }

        // Track where the cursor ended up after rendering.
        let mut final_cursor_row = render_end;

        // If we had more lines before, clear them and move the cursor back.
        if self.previous_lines.len() > new_lines_len {
            // Move to the end of new content first if we stopped before it.
            if render_end < new_lines_len as i32 - 1 {
                let move_down = new_lines_len as i32 - 1 - render_end;
                buffer.push_str(&format!("\x1b[{move_down}B"));
                final_cursor_row = new_lines_len as i32 - 1;
            }
            let extra_lines = self.previous_lines.len() - new_lines_len;
            for _ in 0..extra_lines {
                buffer.push_str("\r\n\x1b[2K");
            }
            // Move cursor back to the end of new content.
            buffer.push_str(&format!("\x1b[{extra_lines}A"));
        }

        buffer.push_str("\x1b[?2026l"); // end synchronized output

        if env_flag_is_1(ENV_TUI_DEBUG) {
            static DEBUG_DUMP_COUNTER: AtomicU64 = AtomicU64::new(0);
            let debug_dir = PathBuf::from("/tmp/rpi-tui");
            let _ = std::fs::create_dir_all(&debug_dir);
            let millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0);
            let debug_path = debug_dir.join(format!(
                "render-{}-{}.log",
                millis,
                DEBUG_DUMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let mut debug_data = format!(
                "firstChanged: {first_changed}\nviewportTop: {viewport_top}\ncursorRow: {}\nheight: {height}\nlineDiff: {line_diff}\nhardwareCursorRow: {hardware_cursor_row}\nrenderEnd: {render_end}\nfinalCursorRow: {final_cursor_row}\ncursorPos: {cursor_pos:?}\nnewLines.length: {}\npreviousLines.length: {}\n\n=== newLines ===\n{:#?}\n\n=== previousLines ===\n{:#?}\n\n=== buffer ===\n{:?}\n",
                self.cursor_row,
                new_lines_len,
                self.previous_lines.len(),
                frame.lines,
                self.previous_lines,
                buffer
            );
            debug_data.push('\n');
            let _ = std::fs::write(debug_path, debug_data);
        }

        // Write the entire buffer at once.
        crate::benchmark::terminal_write(&buffer, || self.terminal().write(&buffer));

        // Track cursor position for the next render. cursorRow tracks the end
        // of content (for viewport calculation); hardwareCursorRow tracks the
        // actual terminal cursor position (for movement).
        self.cursor_row = 0.max(new_lines_len as i32 - 1);
        self.hardware_cursor_row = final_cursor_row;
        // Track the terminal's working area (grows but doesn't shrink unless cleared).
        self.max_lines_rendered = self.max_lines_rendered.max(new_lines_len);
        self.previous_viewport_top = prev_viewport_top.max(final_cursor_row - height + 1);

        // Position the hardware cursor for IME.
        self.position_hardware_cursor(cursor_pos, new_lines_len as i32);

        self.previous_width = width;
        self.previous_height = height;
        self.commit_frame(frame);
    }

    /// Render all children (upstream `Container.render` on the TUI itself,
    /// tui.ts:280-289).
    fn render_children(&self, width: i32) -> Vec<String> {
        let mut lines = Vec::new();
        for child in &self.children {
            lines.extend(lock_component(child).render(width.max(0) as usize));
        }
        lines
    }

    /// `positionHardwareCursor` (tui.ts:1632-1663): position the hardware
    /// cursor for the IME candidate window.
    fn position_hardware_cursor(&mut self, cursor_pos: Option<CursorPos>, total_lines: i32) {
        let Some(cursor_pos) = cursor_pos.filter(|_| total_lines > 0) else {
            self.terminal().hide_cursor();
            return;
        };

        // Clamp cursor position to valid range.
        let target_row = cursor_pos.row.clamp(0, total_lines - 1);
        let target_col = cursor_pos.col.max(0);

        // Move cursor from the current position to the target.
        let row_delta = target_row - self.hardware_cursor_row;
        let mut buffer = String::new();
        if row_delta > 0 {
            buffer.push_str(&format!("\x1b[{row_delta}B"));
        } else if row_delta < 0 {
            buffer.push_str(&format!("\x1b[{}A", -row_delta));
        }
        // Move to absolute column (1-indexed).
        buffer.push_str(&format!("\x1b[{}G", target_col + 1));

        if !buffer.is_empty() {
            crate::benchmark::terminal_write(&buffer, || self.terminal().write(&buffer));
        }

        self.hardware_cursor_row = target_row;
        if self.show_hardware_cursor {
            self.terminal().show_cursor();
        } else {
            self.terminal().hide_cursor();
        }
    }

    /// Fire expired deadlines (render throttle via the base, then the
    /// subclass `do_render` hook; introspection query timeouts). Called by
    /// [`TuiMainScreen::tick`].
    fn tick(&mut self, now: Instant) {
        if self.take_render_due(now) {
            let started = Instant::now();
            self.do_render();
            record_frame_cost(&self.schedule, started.elapsed());
        }
        self.fire_expired_queries(now);
    }

    /// `restoreRenderState` body (tui-main-screen.ts:169-177 @ 23b38e60):
    /// image lines are replaced with [`REDRAW_LINE`] (their pixels do not
    /// survive a renderer swap, and the unknown sentinel differs from every
    /// next line so the row is redrawn) and the reuse caches plus the kitty
    /// image id set are cleared.
    fn restore_render_state(&mut self, state: TuiMainScreenRenderState) {
        self.previous_lines = state
            .previous_lines
            .into_iter()
            .map(|line| {
                if is_image_line(&line) {
                    REDRAW_LINE.to_string()
                } else {
                    line
                }
            })
            .collect();
        self.previous_raw_lines = Vec::new();
        self.previous_pure_rows = 0;
        self.previous_kitty_rows = HashSet::new();
        self.previous_kitty_image_ids = Vec::new();
        self.previous_width = state.previous_width;
        self.previous_height = state.previous_height;
        self.cursor_row = state.cursor_row;
        self.hardware_cursor_row = state.hardware_cursor_row;
        self.max_lines_rendered = state.max_lines_rendered;
        self.previous_viewport_top = state.previous_viewport_top;
    }
}

impl Tui for TuiMainScreen {
    fn mode(&self) -> TuiMode {
        TuiMode::Regular
    }

    fn terminal(&self) -> SharedTerminal {
        Arc::clone(&self.terminal)
    }

    fn full_redraws(&self) -> u64 {
        TuiMainScreen::full_redraws(self)
    }

    fn add_child(&self, component: SharedComponent) {
        TuiMainScreen::add_child(self, component);
    }

    fn remove_child(&self, component: &SharedComponent) {
        TuiMainScreen::remove_child(self, component);
    }

    fn clear(&self) {
        TuiMainScreen::clear(self);
    }

    fn get_show_hardware_cursor(&self) -> bool {
        TuiMainScreen::get_show_hardware_cursor(self)
    }

    fn set_show_hardware_cursor(&self, enabled: bool) {
        TuiMainScreen::set_show_hardware_cursor(self, enabled);
    }

    fn get_clear_on_shrink(&self) -> bool {
        TuiMainScreen::get_clear_on_shrink(self)
    }

    fn set_clear_on_shrink(&self, enabled: bool) {
        TuiMainScreen::set_clear_on_shrink(self, enabled);
    }

    fn set_focus(&self, component: Option<SharedComponent>) {
        TuiMainScreen::set_focus(self, component);
    }

    fn get_focused_component(&self) -> Option<SharedComponent> {
        TuiMainScreen::get_focused_component(self)
    }

    fn show_overlay(
        &self,
        component: SharedComponent,
        options: Option<OverlayOptions>,
    ) -> OverlayHandle {
        TuiMainScreen::show_overlay(self, component, options)
    }

    fn hide_overlay(&self) {
        TuiMainScreen::hide_overlay(self);
    }

    fn has_overlay(&self) -> bool {
        TuiMainScreen::has_overlay(self)
    }

    fn has_overlay_entries(&self) -> bool {
        TuiMainScreen::has_overlay_entries(self)
    }

    fn start(&self) {
        TuiMainScreen::start(self);
    }

    fn stop(&self, options: TuiStopOptions) {
        TuiMainScreen::stop(self, options);
    }

    fn render_now(&self, force: bool) {
        TuiMainScreen::render_now(self, force);
    }

    fn request_render(&self, force: bool) {
        TuiMainScreen::request_render(self, force);
    }

    fn add_input_listener(&self, listener: TuiInputListener) -> u64 {
        TuiMainScreen::add_input_listener(self, listener)
    }

    fn remove_input_listener(&self, id: u64) {
        TuiMainScreen::remove_input_listener(self, id);
    }

    fn on_terminal_color_scheme_change(&self, listener: TerminalColorSchemeListener) -> u64 {
        TuiMainScreen::on_terminal_color_scheme_change(self, listener)
    }

    fn set_terminal_color_scheme_notifications(&self, enabled: bool) {
        TuiMainScreen::set_terminal_color_scheme_notifications(self, enabled);
    }

    fn query_terminal_colors(
        &self,
        options: TerminalColorQueryOptions,
    ) -> oneshot::Receiver<TerminalColors> {
        TuiMainScreen::query_terminal_colors(self, options)
    }

    fn invalidate(&self) {
        TuiMainScreen::invalidate(self);
    }
}

#[cfg(test)]
mod tests {
    //! Ports of the upstream test files (intent, not line-by-line):
    //! `test/tui-render.test.ts`, `test/overlay-options.test.ts`,
    //! `test/overlay-non-capturing.test.ts`, `test/overlay-short-content.test.ts`,
    //! `test/tui-shrink.test.ts`, `test/tui-cell-size-input.test.ts`,
    //! `test/tui-overlay-style-leak.test.ts`, `test/viewport-overwrite-repro.ts`
    //! (automated), the TUI-level cases of `test/tab-width.test.ts` and
    //! `test/regression-overlay-cjk-boundary.test.ts`, and the
    //! `TUI.queryTerminalBackgroundColor` cases of `test/terminal-colors.test.ts`.
    //!
    //! The test terminal and drive helpers (`VirtualTerminal`, `settle`,
    //! `render_and_flush`, `send_input`, `state_lock`, `EnvGuard`) live in
    //! `crate::test_vt` (port of `test/virtual-terminal.ts` plus the T31
    //! extensions; see its module header). Async timing (`waitForRender` =
    //! nextTick + 20ms settle + flush) becomes the explicit `settle` helper
    //! driving `TuiMainScreen::tick` with synthetic instants.

    use super::*;
    use crate::keys::{is_key_release, matches_key};
    use crate::terminal_colors::RgbColor;
    use crate::test_vt::{
        EnvGuard, TestTui, VirtualTerminal, render_and_flush, send_input, settle, state_lock,
    };
    use crate::tui::{
        CURSOR_MARKER, Component, FAKE_CURSOR_START, Focusable, OverlayAnchor, OverlayMargin,
        OverlayMarginSpec, OverlayOptions, OverlayUnfocusOptions, SizeValue,
        TuiInputListenerResult, composite_tui_line, render_fake_cursor, shared_component,
    };
    use crate::tui_base::TuiBase;
    use crate::utils::slice_by_column;
    use std::sync::atomic::AtomicBool;

    use crate::terminal_image::{
        CellDimensions, TerminalCapabilities, reset_capabilities_cache, set_capabilities,
        set_cell_dimensions,
    };

    /// `TestTui` drive impl backing the shared settle/render helpers.
    impl TestTui for TuiMainScreen {
        fn tick(&self, now: Instant) {
            TuiMainScreen::tick(self, now);
        }

        fn has_pending_work(&self) -> bool {
            TuiMainScreen::has_pending_work(self)
        }
    }

    const KITTY_CAPS: TerminalCapabilities = TerminalCapabilities {
        images: Some(crate::terminal_image::ImageProtocol::Kitty),
        true_color: true,
        hyperlinks: true,
    };

    // -------------------------------------------------------------------------
    // Test helpers (TUI-agnostic drive helpers live in crate::test_vt)
    // -------------------------------------------------------------------------

    /// `TestComponent` (tui-render.test.ts:18-24): render returns shared lines.
    struct TestComponent {
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl Component for TestComponent {
        fn render(&self, _width: usize) -> Vec<String> {
            lock_shared(&self.lines).clone()
        }
    }

    fn test_component(lines: &[&str]) -> (SharedComponent, Arc<Mutex<Vec<String>>>) {
        let shared = Arc::new(Mutex::new(
            lines
                .iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>(),
        ));
        (
            shared_component(TestComponent {
                lines: Arc::clone(&shared),
            }),
            shared,
        )
    }

    fn set_lines(handle: &Arc<Mutex<Vec<String>>>, lines: &[&str]) {
        *lock_shared(handle) = lines.iter().map(|line| line.to_string()).collect();
    }

    /// `EmptyContent` (overlay tests): renders nothing.
    struct EmptyContent;

    impl Component for EmptyContent {
        fn render(&self, _width: usize) -> Vec<String> {
            Vec::new()
        }
    }

    fn empty_content() -> SharedComponent {
        shared_component(EmptyContent)
    }

    /// `FocusableOverlay` (overlay-non-capturing.test.ts:28-46): records
    /// inputs, tracks focus, and supports replacing `handleInput` with a
    /// custom handler (as upstream tests do).
    type TestInputHandler = Box<dyn FnMut(&str) + Send>;

    struct FocusableState {
        focused: bool,
        inputs: Vec<String>,
        handler: Option<TestInputHandler>,
    }

    /// Test-side handle to a `FocusableOverlay`'s state.
    #[derive(Clone)]
    struct FocusableHandle(Arc<Mutex<FocusableState>>);

    impl FocusableHandle {
        fn focused(&self) -> bool {
            lock_shared(&self.0).focused
        }

        fn inputs(&self) -> Vec<String> {
            lock_shared(&self.0).inputs.clone()
        }

        fn set_handler(&self, handler: TestInputHandler) {
            lock_shared(&self.0).handler = Some(handler);
        }
    }

    struct FocusableOverlay {
        lines: Vec<String>,
        state: Arc<Mutex<FocusableState>>,
        wants_key_release: bool,
    }

    impl Component for FocusableOverlay {
        fn render(&self, _width: usize) -> Vec<String> {
            self.lines.clone()
        }

        fn handle_input(&mut self, data: &str) {
            let handler = {
                let mut state = lock_shared(&self.state);
                state.inputs.push(data.to_string());
                state.handler.take()
            };
            if let Some(mut handler) = handler {
                handler(data);
                let mut state = lock_shared(&self.state);
                if state.handler.is_none() {
                    state.handler = Some(handler);
                }
            }
        }

        fn wants_key_release(&self) -> bool {
            self.wants_key_release
        }

        fn as_focusable(&self) -> Option<&dyn Focusable> {
            Some(self)
        }

        fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
            Some(self)
        }
    }

    impl Focusable for FocusableOverlay {
        fn focused(&self) -> bool {
            lock_shared(&self.state).focused
        }

        fn set_focused(&mut self, focused: bool) {
            lock_shared(&self.state).focused = focused;
        }
    }

    fn focusable_overlay(lines: &[&str]) -> (SharedComponent, FocusableHandle) {
        focusable_overlay_with(lines, false)
    }

    fn focusable_overlay_with(
        lines: &[&str],
        wants_key_release: bool,
    ) -> (SharedComponent, FocusableHandle) {
        let state = Arc::new(Mutex::new(FocusableState {
            focused: false,
            inputs: Vec::new(),
            handler: None,
        }));
        (
            shared_component(FocusableOverlay {
                lines: lines.iter().map(|line| line.to_string()).collect(),
                state: Arc::clone(&state),
                wants_key_release,
            }),
            FocusableHandle(state),
        )
    }

    /// `StaticOverlay` (overlay-options.test.ts:7-23): records the width it
    /// was rendered at.
    struct StaticOverlay {
        lines: Vec<String>,
        requested_width: Arc<Mutex<Option<usize>>>,
    }

    impl Component for StaticOverlay {
        fn render(&self, width: usize) -> Vec<String> {
            *lock_shared(&self.requested_width) = Some(width);
            self.lines.clone()
        }
    }

    fn static_overlay(lines: &[&str]) -> (SharedComponent, Arc<Mutex<Option<usize>>>) {
        let requested_width = Arc::new(Mutex::new(None));
        (
            shared_component(StaticOverlay {
                lines: lines.iter().map(|line| line.to_string()).collect(),
                requested_width: Arc::clone(&requested_width),
            }),
            requested_width,
        )
    }

    fn static_overlay_simple(lines: &[&str]) -> SharedComponent {
        static_overlay(lines).0
    }

    /// Container with shared children (upstream tests use `Container` with
    /// `addChild`/`clear`; here children are shared references so the TUI can
    /// still address them individually).
    struct SharedContainer {
        children: Arc<Mutex<Vec<SharedComponent>>>,
    }

    impl Component for SharedContainer {
        fn render(&self, width: usize) -> Vec<String> {
            // Clone the child list first: never hold the children lock while
            // locking child components (lock order is component → children
            // on the dispatch path).
            let children = lock_shared(&self.children).clone();
            let mut lines = Vec::new();
            for child in &children {
                lines.extend(lock_component(child).render(width));
            }
            lines
        }

        fn shared_children(&self) -> Option<Vec<SharedComponent>> {
            Some(lock_shared(&self.children).clone())
        }
    }

    #[derive(Clone)]
    struct ContainerHandle(Arc<Mutex<Vec<SharedComponent>>>);

    impl ContainerHandle {
        fn add_child(&self, component: SharedComponent) {
            lock_shared(&self.0).push(component);
        }

        fn clear(&self) {
            lock_shared(&self.0).clear();
        }
    }

    fn shared_container(children: Vec<SharedComponent>) -> (SharedComponent, ContainerHandle) {
        let shared = Arc::new(Mutex::new(children));
        (
            shared_component(SharedContainer {
                children: Arc::clone(&shared),
            }),
            ContainerHandle(shared),
        )
    }

    // -------------------------------------------------------------------------
    // Env / global-state guards
    // -------------------------------------------------------------------------

    /// Unique temp log directory per TUI instance so debug-log writes never
    /// touch the real `~/.rpi/agent`, even if an env flag leaks across tests.
    fn temp_log_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "rpi-tui-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn new_tui(terminal: &VirtualTerminal) -> TuiMainScreen {
        TuiMainScreen::with_options(Box::new(terminal.clone()), None, Some(temp_log_dir()))
    }

    /// Sets Kitty image capabilities + cell dimensions, restores on drop
    /// (tui-render.test.ts try/finally blocks). Holds the shared caps lock so
    /// concurrent markdown/image/alt-screen tests cannot overwrite them.
    struct CapsGuard {
        _caps: std::sync::MutexGuard<'static, ()>,
    }

    impl CapsGuard {
        fn kitty(cell_px: f64) -> CapsGuard {
            let caps = crate::terminal_image::TEST_CAPS_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            set_capabilities(KITTY_CAPS);
            set_cell_dimensions(CellDimensions {
                width_px: cell_px,
                height_px: cell_px,
            });
            CapsGuard { _caps: caps }
        }
    }

    impl Drop for CapsGuard {
        fn drop(&mut self) {
            reset_capabilities_cache();
            set_cell_dimensions(CellDimensions::default());
        }
    }

    use crate::terminal_image::{KittyEncodeOptions, allocate_image_id, encode_kitty};

    /// Kitty image lines like the upstream `Image` component produces
    /// (image.ts:90-98): the placement sequence followed by `rows - 1`
    /// empty reservation lines.
    fn kitty_image_lines(columns: u32, rows: u32) -> Vec<String> {
        let sequence = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(columns),
                rows: Some(rows),
                image_id: Some(allocate_image_id()),
                move_cursor: Some(false),
            },
        );
        let mut lines = vec![sequence];
        for _ in 1..rows {
            lines.push(String::new());
        }
        lines
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI debug logging"
    // -------------------------------------------------------------------------

    /// c505f4c19 / #8699 (V14-18 FR-A R1): the library hardcodes `false`
    /// defaults for `show_hardware_cursor` / `clear_on_shrink` and no longer
    /// reads `RPI_HARDWARE_CURSOR` / `RPI_CLEAR_ON_SHRINK` (the app layer
    /// reads them and injects explicitly; tui.ts:478-502 @ 9841914). Explicit
    /// construction parameters still pass through.
    #[test]
    fn constructor_defaults_ignore_capability_env() {
        let _lock = state_lock();
        let _env_a = EnvGuard::set("RPI_HARDWARE_CURSOR", Some("1"));
        let _env_b = EnvGuard::set("RPI_CLEAR_ON_SHRINK", Some("1"));
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::new(Box::new(terminal));
        assert!(
            !tui.get_show_hardware_cursor(),
            "library must not read RPI_HARDWARE_CURSOR"
        );
        assert!(
            !tui.get_clear_on_shrink(),
            "library must not read RPI_CLEAR_ON_SHRINK"
        );

        // Explicit injection still works (upstream `if (showHardwareCursor !==
        // undefined)` pass-through).
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(Box::new(terminal), Some(true), None);
        assert!(tui.get_show_hardware_cursor());
        tui.set_clear_on_shrink(true);
        assert!(tui.get_clear_on_shrink());
    }

    #[test]
    fn debug_logging_writes_redraw_logs_to_the_provided_directory() {
        let _lock = state_lock();
        let _env = EnvGuard::set(ENV_DEBUG_REDRAW, Some("1"));
        let log_dir = temp_log_dir();
        let terminal = VirtualTerminal::new(40, 10);
        let tui =
            TuiMainScreen::with_options(Box::new(terminal.clone()), None, Some(log_dir.clone()));
        let (component, lines) = test_component(&["test"]);
        let _ = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let log = std::fs::read_to_string(log_dir.join("rpi-tui-debug.log"))
            .unwrap_or_else(|err| panic!("missing rpi-tui-debug.log: {err}"));
        assert!(
            log.contains("fullRender: first render"),
            "expected redraw log, got: {log}"
        );
        tui.stop(TuiStopOptions::default());
        let _ = std::fs::remove_dir_all(&log_dir);
    }

    /// c505f4c19 / #8699 (V14-18 FR-A R2/R3): without a log directory the
    /// redraw log is fully disabled even when `RPI_TUI_DEBUG_REDRAW=1`
    /// (upstream `redrawLogDirectory === undefined` early return), and no
    /// directory fallback applies.
    #[test]
    fn debug_logging_without_log_directory_is_disabled() {
        let _lock = state_lock();
        let scratch = temp_log_dir();
        std::fs::create_dir_all(&scratch).expect("create scratch dir");
        // No log directory on purpose; the `RPI_CODING_AGENT_DIR` fallback was
        // removed together with the env reads (FR-A R1). Point the legacy
        // fallback env at the scratch dir so a stray write is observable.
        let _env_dir = EnvGuard::set("RPI_CODING_AGENT_DIR", Some(scratch.to_str().unwrap()));
        let _env = EnvGuard::set("RPI_TUI_DEBUG_REDRAW", Some("1"));
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(Box::new(terminal.clone()), None, None);
        let (component, lines) = test_component(&["test"]);
        let _ = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);
        tui.stop(TuiStopOptions::default());

        assert!(
            std::fs::read_dir(&scratch).unwrap().next().is_none(),
            "no redraw log may be written without a log directory"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// c505f4c19 / #8699 (V14-18 FR-A R2): the pre-rename env
    /// `RPI_DEBUG_REDRAW` no longer enables redraw logging even when a log
    /// directory is given.
    #[test]
    fn debug_logging_ignores_pre_rename_env() {
        let _lock = state_lock();
        let log_dir = temp_log_dir();
        let _env_old = EnvGuard::set("RPI_DEBUG_REDRAW", Some("1"));
        let _env = EnvGuard::set(ENV_DEBUG_REDRAW, None);
        let terminal = VirtualTerminal::new(40, 10);
        let tui =
            TuiMainScreen::with_options(Box::new(terminal.clone()), None, Some(log_dir.clone()));
        let (component, lines) = test_component(&["test"]);
        let _ = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);
        tui.stop(TuiStopOptions::default());

        assert!(!log_dir.join("rpi-tui-debug.log").exists());
        assert!(!log_dir.join("rpi-debug.log").exists());
        let _ = std::fs::remove_dir_all(&log_dir);
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI Kitty image cleanup"
    // -------------------------------------------------------------------------

    #[test]
    fn kitty_clears_reserved_rows_before_drawing_appended_image_placements() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["before"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        let image_lines = kitty_image_lines(2, 2);
        let image_sequence = image_lines[0].clone();
        let mut new_lines = vec!["before".to_string()];
        new_lines.extend(image_lines);
        new_lines.push("after".to_string());
        *lock_shared(&lines) = new_lines;
        tui.request_render(false);
        settle(&tui);

        let writes = terminal.get_writes();
        assert!(
            writes.contains(&format!("\x1b[2K\r\n\x1b[2K\x1b[1A{image_sequence}\x1b[1B")),
            "reserved rows should be cleared before the image placement is drawn"
        );
        assert!(
            !writes.contains(&format!("{image_sequence}\r\n\x1b[2K")),
            "reserved row clears must not run after the image placement is drawn"
        );
        tui.stop(TuiStopOptions::default());
    }

    /// #12548 / #12597 (tui-render.test.ts "appends Kitty images that
    /// scroll the screen without a full redraw" @ fb0fe823): an appended
    /// image that reaches past the bottom of the screen scrolls like any
    /// appended line — the differential render reserves its rows, writes
    /// neither `\x1b[2J` nor `\x1b[3J`, and keeps later output differential.
    #[test]
    fn kitty_appends_images_that_scroll_the_screen_without_a_full_redraw() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["l0", "l1", "l2", "l3", "l4"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        let redraws_before_image = tui.full_redraws();
        terminal.clear_writes();

        let image_lines = kitty_image_lines(3, 3);
        let image_sequence = image_lines[0].clone();
        let mut new_lines = vec![
            "l0".to_string(),
            "l1".to_string(),
            "l2".to_string(),
            "l3".to_string(),
            "l4".to_string(),
        ];
        new_lines.extend(image_lines);
        new_lines.push("after".to_string());
        *lock_shared(&lines) = new_lines;
        tui.request_render(false);
        settle(&tui);

        let writes = terminal.get_writes();
        assert_eq!(
            tui.full_redraws(),
            redraws_before_image,
            "appended image stays differential"
        );
        assert!(
            !writes.contains("\x1b[2J") && !writes.contains("\x1b[3J"),
            "no screen/scrollback clear: {writes:?}"
        );
        assert!(
            writes.contains(&format!(
                "\x1b[2K\r\n\x1b[2K\r\n\x1b[2K\x1b[2A{image_sequence}\x1b[2B"
            )),
            "reserved rows scroll into view before the image placement: {writes:?}"
        );
        tui.stop(TuiStopOptions::default());
    }

    /// The fallback stays for an image taller than the screen.
    #[test]
    fn kitty_falls_back_to_full_redraw_when_the_image_is_taller_than_the_screen() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 2);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["before"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        let redraws_before_image = tui.full_redraws();
        terminal.clear_writes();

        let image_lines = kitty_image_lines(3, 3);
        let mut new_lines = vec!["before".to_string()];
        new_lines.extend(image_lines);
        new_lines.push("after".to_string());
        *lock_shared(&lines) = new_lines;
        tui.request_render(false);
        settle(&tui);

        assert!(
            tui.full_redraws() > redraws_before_image,
            "an image taller than the screen forces a full redraw"
        );
        assert!(
            terminal.get_writes().contains("\x1b[2J"),
            "fallback should clear and fully redraw"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn kitty_reserves_rows_before_drawing_during_full_redraw_fallbacks() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["l0", "l1", "l2", "l3", "l4"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        let redraws_before_image = tui.full_redraws();
        terminal.clear_writes();

        let image_lines = kitty_image_lines(3, 3);
        let image_sequence = image_lines[0].clone();
        let mut new_lines: Vec<String> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|line| line.to_string())
            .collect();
        new_lines.extend(image_lines);
        new_lines.push("after".to_string());
        *lock_shared(&lines) = new_lines;
        // #12597: the scrolling append itself stays differential; the full
        // redraw is forced here (as upstream's test does) to exercise its
        // own row reservation.
        tui.request_render(true);
        settle(&tui);

        let writes = terminal.get_writes();
        assert!(
            tui.full_redraws() > redraws_before_image,
            "forced render should be a full redraw"
        );
        assert!(
            writes.contains(&format!("\r\n\r\n\x1b[2A{image_sequence}\x1b[2B")),
            "full redraw should reserve visible image rows before drawing the placement"
        );
        assert!(
            !writes.contains(&format!("{image_sequence}\r\n\x1b[0m")),
            "full redraw must not write reserved padding rows after drawing the placement"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn kitty_does_not_use_cursor_up_placement_for_images_taller_than_viewport() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["before"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        let image_lines = kitty_image_lines(6, 6);
        let image_sequence = image_lines[0].clone();
        assert!(
            image_lines.len() > terminal.rows(),
            "test image should exceed the viewport height"
        );
        let mut new_lines = vec!["before".to_string()];
        new_lines.extend(image_lines.clone());
        new_lines.push("after".to_string());
        *lock_shared(&lines) = new_lines;
        tui.request_render(true);
        settle(&tui);

        let writes = terminal.get_writes();
        assert!(
            writes.contains(&image_sequence),
            "image placement should be drawn"
        );
        assert!(
            !writes.contains(&format!("\x1b[{}A{image_sequence}", image_lines.len() - 1)),
            "taller-than-viewport images must keep the first-row placement path"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn kitty_deletes_changed_image_ids_before_drawing_moved_placements() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);

        let old_image = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(2),
                image_id: Some(42),
                move_cursor: Some(false),
            },
        );
        set_lines(&lines, &["top", &old_image]);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        let new_image = encode_kitty(
            "BBBB",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(1),
                image_id: Some(42),
                move_cursor: Some(false),
            },
        );
        set_lines(&lines, &[&new_image, ""]);
        tui.request_render(false);
        settle(&tui);

        let writes = terminal.get_writes();
        let delete_index = writes.find(&delete_kitty_image(42));
        let draw_index = writes.find(&new_image);
        assert!(
            delete_index.is_some(),
            "changed old image should be deleted"
        );
        assert!(draw_index.is_some(), "new image should be drawn");
        assert!(
            delete_index < draw_index,
            "old image must be deleted before the new placement is drawn"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn kitty_redraws_image_lines_when_an_earlier_reserved_row_changes() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);

        let image = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(2),
                image_id: Some(88),
                move_cursor: Some(false),
            },
        );
        set_lines(&lines, &["", &image]);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        set_lines(&lines, &["covered", &image]);
        tui.request_render(false);
        settle(&tui);

        let writes = terminal.get_writes();
        let delete_index = writes.find(&delete_kitty_image(88));
        let draw_index = writes.find(&image);
        assert!(
            delete_index.is_some(),
            "image should be deleted when a reserved row changes"
        );
        assert!(
            draw_index.is_some(),
            "unchanged image line should be redrawn after deleting the placement"
        );
        assert!(
            delete_index < draw_index,
            "old placement must be deleted before the image line is redrawn"
        );
        assert!(
            !writes.contains("\x1b[2J"),
            "reserved row changes should not force a full redraw"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn kitty_deletes_previously_rendered_image_ids_during_full_redraws() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);

        set_lines(
            &lines,
            &[&encode_kitty(
                "AAAA",
                &KittyEncodeOptions {
                    columns: Some(2),
                    rows: Some(2),
                    image_id: Some(77),
                    move_cursor: Some(false),
                },
            )],
        );
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        set_lines(&lines, &["plain text"]);
        tui.request_render(true);
        settle(&tui);

        let writes = terminal.get_writes();
        let delete_index = writes.find(&delete_kitty_image(77));
        let clear_index = writes.find("\x1b[2J");
        assert!(
            delete_index.is_some(),
            "previous image should be deleted during full redraw"
        );
        assert!(clear_index.is_some(), "full redraw should clear the screen");
        assert!(
            delete_index < clear_index,
            "old image should be deleted before the screen is cleared"
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI resize handling"
    // -------------------------------------------------------------------------

    #[test]
    fn resize_triggers_full_rerender_when_terminal_height_changes() {
        let _lock = state_lock();
        let _env = EnvGuard::set("TERMUX_VERSION", None);
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["Line 0", "Line 1", "Line 2"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let initial_redraws = tui.full_redraws();
        terminal.resize(40, 15);
        settle(&tui);

        assert!(
            tui.full_redraws() > initial_redraws,
            "height change should trigger full redraw"
        );
        let viewport = terminal.get_viewport();
        assert!(
            viewport[0].contains("Line 0"),
            "content preserved after height change"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn resize_skips_full_rerender_on_height_changes_in_termux() {
        let _lock = state_lock();
        let _env = EnvGuard::set("TERMUX_VERSION", Some("1"));
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let lines: Vec<String> = (0..20).map(|i| format!("Line {i}")).collect();
        let (component, shared) = test_component(&[]);
        *lock_shared(&shared) = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        let initial_redraws = tui.full_redraws();
        for height in [15usize, 8, 14, 11] {
            terminal.resize(40, height);
            settle(&tui);
        }

        assert_eq!(
            tui.full_redraws(),
            initial_redraws,
            "height change should not trigger full redraw"
        );
        let writes = terminal.get_writes();
        assert!(
            !writes.contains("\x1b[2J"),
            "height change should not clear the screen"
        );
        assert!(
            !writes.contains("\x1b[3J"),
            "height change should not clear scrollback"
        );

        let viewport = terminal.get_viewport();
        assert!(
            viewport.join("\n").contains("Line 19"),
            "latest content remains visible after resize"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn resize_triggers_full_rerender_when_terminal_width_changes() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["Line 0", "Line 1", "Line 2"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let initial_redraws = tui.full_redraws();
        terminal.resize(60, 10);
        settle(&tui);

        assert!(
            tui.full_redraws() > initial_redraws,
            "width change should trigger full redraw"
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI content shrinkage"
    // -------------------------------------------------------------------------

    #[test]
    fn shrink_clears_empty_rows_when_content_shrinks_significantly() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        tui.set_clear_on_shrink(true);
        let (component, lines) =
            test_component(&["Line 0", "Line 1", "Line 2", "Line 3", "Line 4", "Line 5"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let initial_redraws = tui.full_redraws();
        set_lines(&lines, &["Line 0", "Line 1"]);
        tui.request_render(false);
        settle(&tui);

        assert!(
            tui.full_redraws() > initial_redraws,
            "content shrinkage should trigger full redraw"
        );
        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("Line 0"), "first line preserved");
        assert!(viewport[1].contains("Line 1"), "second line preserved");
        assert_eq!(viewport[2].trim(), "", "line 2 should be cleared");
        assert_eq!(viewport[3].trim(), "", "line 3 should be cleared");
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn shrink_handles_shrink_to_single_line() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        tui.set_clear_on_shrink(true);
        let (component, lines) = test_component(&["Line 0", "Line 1", "Line 2", "Line 3"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &["Only line"]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("Only line"), "single line rendered");
        assert_eq!(viewport[1].trim(), "", "line 1 should be cleared");
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn shrink_handles_shrink_to_empty() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        tui.set_clear_on_shrink(true);
        let (component, lines) = test_component(&["Line 0", "Line 1", "Line 2"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &[]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert_eq!(viewport[0].trim(), "", "line 0 should be cleared");
        assert_eq!(viewport[1].trim(), "", "line 1 should be cleared");
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI differential rendering"
    // -------------------------------------------------------------------------

    #[test]
    fn diff_tracks_cursor_when_content_shrinks_with_unchanged_remaining_lines() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) =
            test_component(&["Line 0", "Line 1", "Line 2", "Line 3", "Line 4"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &["Line 0", "Line 1", "Line 2"]);
        tui.request_render(false);
        settle(&tui);

        set_lines(&lines, &["Line 0", "CHANGED", "Line 2"]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(
            viewport[1].contains("CHANGED"),
            "expected CHANGED on line 1, got: {}",
            viewport[1]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_renders_correctly_when_only_a_middle_line_changes_spinner_case() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["Header", "Working...", "Footer"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        for frame in ["|", "/", "-", "\\"] {
            set_lines(&lines, &["Header", &format!("Working {frame}"), "Footer"]);
            tui.request_render(false);
            settle(&tui);

            let viewport = terminal.get_viewport();
            assert!(
                viewport[0].contains("Header"),
                "header preserved: {}",
                viewport[0]
            );
            assert!(
                viewport[1].contains(&format!("Working {frame}")),
                "spinner updated: {}",
                viewport[1]
            );
            assert!(
                viewport[2].contains("Footer"),
                "footer preserved: {}",
                viewport[2]
            );
        }
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_resets_styles_after_each_rendered_line() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["\x1b[3mItalic", "Plain"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        assert!(!terminal.cell_italic(1, 0));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_renders_correctly_when_first_line_changes_but_rest_stays_same() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["Line 0", "Line 1", "Line 2", "Line 3"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &["CHANGED", "Line 1", "Line 2", "Line 3"]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("CHANGED"));
        assert!(viewport[1].contains("Line 1"));
        assert!(viewport[2].contains("Line 2"));
        assert!(viewport[3].contains("Line 3"));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_renders_correctly_when_last_line_changes_but_rest_stays_same() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["Line 0", "Line 1", "Line 2", "Line 3"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &["Line 0", "Line 1", "Line 2", "CHANGED"]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("Line 0"));
        assert!(viewport[1].contains("Line 1"));
        assert!(viewport[2].contains("Line 2"));
        assert!(viewport[3].contains("CHANGED"));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_renders_correctly_when_multiple_non_adjacent_lines_change() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) =
            test_component(&["Line 0", "Line 1", "Line 2", "Line 3", "Line 4"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(
            &lines,
            &["Line 0", "CHANGED 1", "Line 2", "CHANGED 3", "Line 4"],
        );
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("Line 0"));
        assert!(viewport[1].contains("CHANGED 1"));
        assert!(viewport[2].contains("Line 2"));
        assert!(viewport[3].contains("CHANGED 3"));
        assert!(viewport[4].contains("Line 4"));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_handles_transition_from_content_to_empty_and_back_to_content() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["Line 0", "Line 1", "Line 2"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("Line 0"), "initial content rendered");

        set_lines(&lines, &[]);
        tui.request_render(false);
        settle(&tui);

        set_lines(&lines, &["New Line 0", "New Line 1"]);
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(
            viewport[0].contains("New Line 0"),
            "new content rendered: {}",
            viewport[0]
        );
        assert!(
            viewport[1].contains("New Line 1"),
            "new content line 1: {}",
            viewport[1]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_full_rerenders_when_deleted_lines_move_the_viewport_upward() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let lines: Vec<String> = (0..12).map(|i| format!("Line {i}")).collect();
        let (component, shared) = test_component(&[]);
        *lock_shared(&shared) = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let initial_redraws = tui.full_redraws();
        *lock_shared(&shared) = (0..7).map(|i| format!("Line {i}")).collect();
        tui.request_render(false);
        settle(&tui);

        assert!(
            tui.full_redraws() > initial_redraws,
            "shrink should trigger a full redraw"
        );
        assert_eq!(
            terminal.get_viewport(),
            vec!["Line 2", "Line 3", "Line 4", "Line 5", "Line 6"]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_appends_after_a_shrink_without_another_full_redraw() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let lines: Vec<String> = (0..8).map(|i| format!("Line {i}")).collect();
        let (component, shared) = test_component(&[]);
        *lock_shared(&shared) = lines;
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let initial_redraws = tui.full_redraws();
        set_lines(&shared, &["Line 0", "Line 1"]);
        tui.request_render(false);
        settle(&tui);

        assert!(
            tui.full_redraws() > initial_redraws,
            "shrink should reset the viewport with a full redraw"
        );
        let redraws_after_shrink = tui.full_redraws();

        set_lines(&shared, &["Line 0", "Line 1", "Line 2"]);
        tui.request_render(false);
        settle(&tui);

        assert_eq!(
            tui.full_redraws(),
            redraws_after_shrink,
            "append should stay on the differential path"
        );
        assert_eq!(
            terminal.get_viewport(),
            vec!["Line 0", "Line 1", "Line 2", "", ""]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn diff_clears_stale_content_when_max_lines_rendered_was_inflated() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (chat, chat_lines) = test_component(&[]);
        let (editor, editor_lines) = test_component(&[]);
        tui.add_child(chat);
        tui.add_child(editor);

        let editor_content = ["Editor 0", "Editor 1", "Editor 2"];
        *lock_shared(&chat_lines) = (0..15).map(|i| format!("Chat {i}")).collect();
        set_lines(&editor_lines, &editor_content);
        tui.start();
        settle(&tui);

        *lock_shared(&editor_lines) = (0..8).map(|i| format!("Selector {i}")).collect();
        tui.request_render(false);
        settle(&tui);

        set_lines(&editor_lines, &editor_content);
        tui.request_render(false);
        settle(&tui);

        let redraws_before_switch = tui.full_redraws();
        *lock_shared(&chat_lines) = (0..12).map(|i| format!("Chat {i}")).collect();
        tui.request_render(false);
        settle(&tui);

        assert!(
            tui.full_redraws() > redraws_before_switch,
            "branch switch should trigger a full redraw"
        );

        let viewport = terminal.get_viewport();
        for (i, line) in viewport.iter().enumerate().take(10) {
            assert!(
                !line.contains("Chat 12"),
                "stale Chat 12 at viewport row {i}"
            );
            assert!(
                !line.contains("Chat 13"),
                "stale Chat 13 at viewport row {i}"
            );
            assert!(
                !line.contains("Chat 14"),
                "stale Chat 14 at viewport row {i}"
            );
        }
        assert_eq!(
            viewport,
            vec![
                "Chat 5", "Chat 6", "Chat 7", "Chat 8", "Chat 9", "Chat 10", "Chat 11", "Editor 0",
                "Editor 1", "Editor 2",
            ]
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-render.test.ts: "TUI line reuse" (#6665 / #12991, V111-05 R2-C02)
    // -------------------------------------------------------------------------

    fn prepared_text_lines(tui: &TuiMainScreen) -> usize {
        lock_shared(&tui.inner).prepared_text_lines
    }

    #[test]
    fn v111_prepares_only_changed_rows_and_the_bottom_screen() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);
        *lock_shared(&lines) = (0..30).map(|i| format!("Line {i}")).collect();
        tui.start();
        settle(&tui);

        lock_shared(&tui.inner).prepared_text_lines = 0;
        let mut updated: Vec<String> = (0..29).map(|i| format!("Line {i}")).collect();
        updated.push("Status".to_string());
        *lock_shared(&lines) = updated;
        tui.request_render(false);
        settle(&tui);
        assert_eq!(prepared_text_lines(&tui), 5);
        assert_eq!(
            terminal.get_viewport(),
            vec!["Line 25", "Line 26", "Line 27", "Line 28", "Status"]
        );

        // A changed line above the screen is prepared again and redrawn.
        lock_shared(&tui.inner).prepared_text_lines = 0;
        terminal.clear_writes();
        let mut changed = vec!["Changed 0".to_string()];
        changed.extend((1..29).map(|i| format!("Line {i}")));
        changed.push("Status".to_string());
        *lock_shared(&lines) = changed;
        tui.request_render(false);
        settle(&tui);
        assert_eq!(prepared_text_lines(&tui), 6);
        assert!(
            terminal.get_writes().contains("Changed 0"),
            "changed top row redrawn: {:?}",
            terminal.get_writes()
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_clears_a_removed_trailing_empty_line_and_appends_after_it() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["top", "a", ""]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        // The removed row stores "" (lines are kept without their reset), so
        // it must still count as changed.
        terminal.clear_writes();
        set_lines(&lines, &["top", "a"]);
        tui.request_render(false);
        settle(&tui);
        assert!(
            terminal.get_writes().contains("\x1b[2K"),
            "the removed row is cleared: {:?}",
            terminal.get_writes()
        );

        set_lines(&lines, &["top", "a", "b"]);
        tui.request_render(false);
        settle(&tui);
        assert_eq!(terminal.get_viewport(), vec!["top", "a", "b", "", ""]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_resolves_fake_cursors_above_the_screen_when_hardware_cursor_changes() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let mut input = crate::components::input::Input::new();
        input.set_value("abc");
        input.handle_input("\x01"); // Ctrl+A: the cursor on "a"
        let input_component = shared_component(input);
        let (filler, filler_lines) = test_component(&[]);
        *lock_shared(&filler_lines) = (0..10).map(|i| format!("Line {i}")).collect();
        tui.add_child(input_component.clone());
        tui.add_child(filler);
        tui.set_focus(Some(input_component));
        tui.start();
        settle(&tui);
        tui.request_render(false);
        settle(&tui);

        terminal.clear_writes();
        tui.set_show_hardware_cursor(true);
        settle(&tui);
        let writes = terminal.get_writes();
        assert!(
            writes.contains("> abc"),
            "the input row is drawn again without its fake cursor: {writes:?}"
        );
        assert!(
            !writes.contains("\x1b[7m"),
            "no reverse-video cursor with the hardware cursor: {writes:?}"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_restores_the_rows_an_overlay_covered_once_it_closes() {
        let terminal = VirtualTerminal::new(20, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);
        *lock_shared(&lines) = (0..30).map(|i| format!("Line {i}")).collect();
        tui.start();
        settle(&tui);

        let (overlay, _) = test_component(&["OVERLAY"]);
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(10)),
                anchor: Some(OverlayAnchor::TopLeft),
                ..Default::default()
            }),
        );
        settle(&tui);
        assert!(terminal.get_viewport()[0].starts_with("OVERLAY"));

        handle.hide();
        settle(&tui);
        assert_eq!(
            terminal.get_viewport(),
            vec!["Line 25", "Line 26", "Line 27", "Line 28", "Line 29"]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_draws_an_image_above_the_screen_again_after_an_overlay_hid_it() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(40, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);
        // The image starts above the screen and reaches its first row. Its
        // rows are not registered yet, so the tallest registered image does
        // not yet cover the distance from its line to the screen.
        let reach = crate::terminal_image::get_max_kitty_image_rows() + 3;
        let image = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(reach as u32),
                image_id: Some(93),
                move_cursor: Some(false),
            },
        );
        let filler_len = 30usize.max(reach + 10);
        let filler: Vec<String> = (0..filler_len).map(|i| format!("Line {i}")).collect();
        let image_row = filler_len - 5 - (reach - 1);
        let mut content = filler.clone();
        content[image_row] = image.clone();
        *lock_shared(&lines) = content;
        tui.start();
        settle(&tui);

        // Rendering the overlay registers an image as tall as the reach, so
        // the overlay hides the image.
        struct RegisteringOverlay {
            reach: u32,
        }
        impl Component for RegisteringOverlay {
            fn render(&self, _width: usize) -> Vec<String> {
                crate::terminal_image::register_kitty_image_metadata(
                    crate::terminal_image::KittyImageMetadata {
                        image_id: 94,
                        columns: 2,
                        rows: self.reach,
                        width_px: 20.0,
                        height_px: 20.0,
                    },
                );
                vec!["OVERLAY".to_string()]
            }
        }
        let handle = tui.show_overlay(
            shared_component(RegisteringOverlay {
                reach: reach as u32,
            }),
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(10)),
                anchor: Some(OverlayAnchor::TopLeft),
                ..Default::default()
            }),
        );
        settle(&tui);

        terminal.clear_writes();
        handle.hide();
        settle(&tui);
        assert!(
            terminal.get_writes().contains(&image),
            "the image line is drawn again once the overlay closes: {:?}",
            terminal.get_writes()
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_redraws_former_image_rows_after_restoring_render_state() {
        let terminal = VirtualTerminal::new(40, 5);
        let (component, lines) = test_component(&[]);
        *lock_shared(&lines) = vec![
            "top".to_string(),
            encode_kitty(
                "AAAA",
                &KittyEncodeOptions {
                    columns: Some(2),
                    rows: Some(1),
                    image_id: Some(95),
                    move_cursor: Some(false),
                },
            ),
        ];
        let first = new_tui(&terminal);
        first.add_child(component.clone());
        first.start();
        settle(&first);
        let state = first.capture_render_state();
        first.stop(TuiStopOptions {
            preserve_screen: true,
        });

        let second = new_tui(&terminal);
        second.add_child(component);
        second.restore_render_state(state);
        set_lines(&lines, &["top", ""]);
        terminal.clear_writes();
        second.start();
        settle(&second);
        assert!(
            terminal.get_writes().contains("\x1b[2K"),
            "the former image row is cleared: {:?}",
            terminal.get_writes()
        );
        second.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_deletes_images_of_reused_rows_above_the_screen_during_full_redraws() {
        let terminal = VirtualTerminal::new(40, 5);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);
        let image = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(2),
                rows: Some(1),
                image_id: Some(91),
                move_cursor: Some(false),
            },
        );
        let mut content = vec![image];
        content.extend((0..10).map(|i| format!("Line {i}")));
        *lock_shared(&lines) = content.clone();
        tui.start();
        settle(&tui);

        let mut updated: Vec<String> = content[..10].to_vec();
        updated.push("Status".to_string());
        *lock_shared(&lines) = updated;
        tui.request_render(false);
        settle(&tui);

        terminal.clear_writes();
        terminal.resize(50, 5);
        settle(&tui);
        assert!(
            terminal.get_writes().contains(&delete_kitty_image(91)),
            "reused row image id deleted on full redraw: {:?}",
            terminal.get_writes()
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn v111_keeps_lines_without_segment_reset_and_strips_cursor_markers() {
        let terminal = VirtualTerminal::new(20, 2);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&[]);
        tui.add_child(component);
        *lock_shared(&lines) = vec![
            format!("offscreen{CURSOR_MARKER}"),
            format!("a{CURSOR_MARKER}"),
            format!("visible-b{CURSOR_MARKER}"),
        ];
        tui.start();
        settle(&tui);

        let writes = terminal.get_writes();
        assert!(
            !writes.contains(CURSOR_MARKER),
            "internal cursor markers must not reach the terminal: {writes:?}"
        );
        assert!(
            writes.contains(SEGMENT_RESET),
            "text lines are reset on output"
        );
        let inner = lock_shared(&tui.inner);
        assert!(
            inner
                .previous_lines
                .iter()
                .all(|line| !line.ends_with(SEGMENT_RESET)),
            "previous_lines must not accumulate trailing resets: {:?}",
            inner.previous_lines
        );
        assert_eq!(inner.previous_lines.len(), 3);
        assert_eq!(inner.previous_lines[0], "offscreen");
        drop(inner);
        let state = tui.capture_render_state();
        assert!(
            state
                .previous_lines
                .iter()
                .all(|line| !line.ends_with(SEGMENT_RESET))
        );
        assert_eq!(terminal.get_cursor_position(), (9, 1));
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // overlay-options.test.ts
    // -------------------------------------------------------------------------

    fn overlay_viewport(terminal: &VirtualTerminal, tui: &TuiMainScreen) -> Vec<String> {
        tui.start();
        render_and_flush(tui);
        terminal.get_viewport()
    }

    // ---- "width overflow protection" ----

    // https://github.com/earendil-works/pi/issues/10026 (`b3487650f`): the
    // terminal cursor stays visible after stop, even when an overlay closes
    // during shutdown.
    #[test]
    fn hiding_an_overlay_after_stop_keeps_the_cursor_visible() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.start();
        tui.show_overlay(
            static_overlay_simple(&["OVERLAY"]),
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        tui.stop(TuiStopOptions::default());
        tui.hide_overlay();
        assert!(
            !terminal.cursor_hidden(),
            "the shell owns the cursor after stop"
        );
    }

    #[test]
    fn hiding_an_overlay_handle_after_stop_keeps_the_cursor_visible() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.start();
        let handle = tui.show_overlay(
            static_overlay_simple(&["OVERLAY"]),
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        tui.stop(TuiStopOptions::default());
        handle.hide();
        assert!(
            !terminal.cursor_hidden(),
            "the shell owns the cursor after stop"
        );
    }

    #[test]
    fn overlay_truncates_lines_that_exceed_declared_width() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let long_line = "X".repeat(100);
        let (overlay, _w) = static_overlay(&[&long_line]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(20)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        // Must not crash; no viewport line may exceed the terminal width.
        assert_eq!(viewport.len(), 24);
        for line in &viewport {
            assert!(
                visible_width(line) <= 80,
                "line exceeds terminal width: {line:?}"
            );
        }
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_complex_ansi_sequences_without_crashing() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let complex_line = format!(
            "\x1b[48;2;40;50;40m \x1b[38;2;128;128;128mSome styled content\x1b[39m\x1b[49m\x1b]8;;http://example.com\x07link\x1b]8;;\x07{}",
            " more content ".repeat(10)
        );
        let (overlay, _w) = static_overlay(&[&complex_line, &complex_line, &complex_line]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(60)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(!viewport.is_empty());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_compositing_on_styled_base_content() {
        struct StyledContent;
        impl Component for StyledContent {
            fn render(&self, width: usize) -> Vec<String> {
                (0..3)
                    .map(|_| format!("\x1b[1m\x1b[38;2;255;0;0m{}\x1b[0m", "X".repeat(width)))
                    .collect()
            }
        }

        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(shared_component(StyledContent));
        let (overlay, _w) = static_overlay(&["OVERLAY"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(20)),
                anchor: Some(OverlayAnchor::Center),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport.iter().any(|line| line.contains("OVERLAY")),
            "overlay should be visible"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_wide_characters_at_boundary() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["中文日本語한글テスト漢字"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                // Odd width to potentially hit a boundary.
                width: Some(SizeValue::Absolute(15)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(!viewport.is_empty());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_positioning_at_terminal_edge() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let long_line = "X".repeat(50);
        let (overlay, _w) = static_overlay(&[&long_line]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                col: Some(SizeValue::Absolute(60)),
                width: Some(SizeValue::Absolute(20)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(!viewport.is_empty());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_base_content_with_osc_sequences() {
        struct HyperlinkContent;
        impl Component for HyperlinkContent {
            fn render(&self, width: usize) -> Vec<String> {
                let link = "\x1b]8;;file:///path/to/file.ts\x07file.ts\x1b]8;;\x07";
                let line = format!("See {link} for details {}", "X".repeat(width - 30));
                (0..3).map(|_| line.clone()).collect()
            }
        }

        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(shared_component(HyperlinkContent));
        let (overlay, _w) = static_overlay(&["OVERLAY-TEXT"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::Center),
                width: Some(SizeValue::Absolute(20)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(!viewport.is_empty());
        tui.stop(TuiStopOptions::default());
    }

    // ---- "width percentage" ----

    #[test]
    fn overlay_renders_at_percentage_of_terminal_width() {
        let terminal = VirtualTerminal::new(100, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, requested_width) = static_overlay(&["test"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Percent(50.0)),
                ..Default::default()
            }),
        );
        overlay_viewport(&terminal, &tui);
        assert_eq!(*lock_shared(&requested_width), Some(50));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_respects_min_width_when_percentage_results_in_smaller_width() {
        let terminal = VirtualTerminal::new(100, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, requested_width) = static_overlay(&["test"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Percent(10.0)),
                min_width: Some(30),
                ..Default::default()
            }),
        );
        overlay_viewport(&terminal, &tui);
        assert_eq!(*lock_shared(&requested_width), Some(30));
        tui.stop(TuiStopOptions::default());
    }

    // ---- "anchor positioning" ----

    #[test]
    fn overlay_positions_at_top_left() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["TOP-LEFT"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport[0].starts_with("TOP-LEFT"),
            "expected TOP-LEFT at start, got: {}",
            viewport[0]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_positions_at_bottom_right() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["BTM-RIGHT"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::BottomRight),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        let last_row = &viewport[23];
        assert!(
            last_row.contains("BTM-RIGHT"),
            "expected BTM-RIGHT on last row: {last_row}"
        );
        assert!(
            last_row.trim_end().ends_with("BTM-RIGHT"),
            "expected BTM-RIGHT at end of last row: {last_row}"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_positions_at_top_center() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["CENTERED"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopCenter),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        let first_row = &viewport[0];
        assert!(first_row.contains("CENTERED"));
        let col_index = first_row.find("CENTERED").map(|i| i as i32).unwrap_or(-1);
        assert!(
            (30..=40).contains(&col_index),
            "expected centered, got col {col_index}"
        );
        tui.stop(TuiStopOptions::default());
    }

    // ---- "margin" ----

    #[test]
    fn overlay_clamps_negative_margins_to_zero() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["NEG-MARGIN"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(12)),
                margin: Some(OverlayMarginSpec::Edges(OverlayMargin {
                    top: Some(-5),
                    left: Some(-10),
                    right: Some(0),
                    bottom: Some(0),
                })),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport[0].starts_with("NEG-MARGIN"),
            "expected NEG-MARGIN at start of row 0, got: {}",
            viewport[0]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_respects_margin_as_number() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["MARGIN"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                margin: Some(OverlayMarginSpec::Uniform(5)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(!viewport[0].contains("MARGIN"), "should not be on row 0");
        assert!(!viewport[4].contains("MARGIN"), "should not be on row 4");
        assert!(
            viewport[5].contains("MARGIN"),
            "expected MARGIN on row 5, got: {}",
            viewport[5]
        );
        assert_eq!(
            viewport[5].find("MARGIN").map(|i| i as i32).unwrap_or(-1),
            5,
            "expected col 5"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_respects_margin_object() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["MARGIN"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                margin: Some(OverlayMarginSpec::Edges(OverlayMargin {
                    top: Some(2),
                    left: Some(3),
                    right: Some(0),
                    bottom: Some(0),
                })),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(viewport[2].contains("MARGIN"));
        assert_eq!(
            viewport[2].find("MARGIN").map(|i| i as i32).unwrap_or(-1),
            3,
            "expected col 3"
        );
        tui.stop(TuiStopOptions::default());
    }

    // ---- "offset" ----

    #[test]
    fn overlay_applies_offset_x_and_offset_y_from_anchor_position() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["OFFSET"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                offset_x: Some(10),
                offset_y: Some(5),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(viewport[5].contains("OFFSET"));
        assert_eq!(
            viewport[5].find("OFFSET").map(|i| i as i32).unwrap_or(-1),
            10,
            "expected col 10"
        );
        tui.stop(TuiStopOptions::default());
    }

    // ---- "percentage positioning" ----

    #[test]
    fn overlay_positions_with_row_and_col_percent() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["PCT"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(10)),
                row: Some(SizeValue::Percent(50.0)),
                col: Some(SizeValue::Percent(50.0)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        let found_row = viewport
            .iter()
            .position(|line| line.contains("PCT"))
            .map(|i| i as i32)
            .unwrap_or(-1);
        assert!(
            (10..=13).contains(&found_row),
            "expected centered row, got {found_row}"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_row_percent_0_positions_at_top() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["TOP"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(10)),
                row: Some(SizeValue::Percent(0.0)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport[0].contains("TOP"),
            "expected TOP on row 0, got: {}",
            viewport[0]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_row_percent_100_positions_at_bottom() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["BOTTOM"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(10)),
                row: Some(SizeValue::Percent(100.0)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport[23].contains("BOTTOM"),
            "expected BOTTOM on last row, got: {}",
            viewport[23]
        );
        tui.stop(TuiStopOptions::default());
    }

    // ---- "maxHeight" ----

    #[test]
    fn overlay_truncates_to_max_height() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["Line 1", "Line 2", "Line 3", "Line 4", "Line 5"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                max_height: Some(SizeValue::Absolute(3)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        let content = viewport.join("\n");
        assert!(content.contains("Line 1"), "should include Line 1");
        assert!(content.contains("Line 2"), "should include Line 2");
        assert!(content.contains("Line 3"), "should include Line 3");
        assert!(!content.contains("Line 4"), "should NOT include Line 4");
        assert!(!content.contains("Line 5"), "should NOT include Line 5");
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_truncates_to_max_height_percent() {
        let terminal = VirtualTerminal::new(80, 10);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) =
            static_overlay(&["L1", "L2", "L3", "L4", "L5", "L6", "L7", "L8", "L9", "L10"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                max_height: Some(SizeValue::Percent(50.0)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        let content = viewport.join("\n");
        assert!(content.contains("L1"), "should include L1");
        assert!(content.contains("L5"), "should include L5");
        assert!(!content.contains("L6"), "should NOT include L6");
        tui.stop(TuiStopOptions::default());
    }

    // ---- "absolute positioning" ----

    #[test]
    fn overlay_row_and_col_override_anchor() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay, _w) = static_overlay(&["ABSOLUTE"]);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::BottomRight),
                row: Some(SizeValue::Absolute(3)),
                col: Some(SizeValue::Absolute(5)),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(viewport[3].contains("ABSOLUTE"));
        assert_eq!(
            viewport[3].find("ABSOLUTE").map(|i| i as i32).unwrap_or(-1),
            5,
            "expected col 5"
        );
        tui.stop(TuiStopOptions::default());
    }

    // ---- "stacked overlays" ----

    #[test]
    fn overlay_renders_multiple_with_later_ones_on_top() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay1, _w) = static_overlay(&["FIRST-OVERLAY"]);
        tui.show_overlay(
            overlay1,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(20)),
                ..Default::default()
            }),
        );
        let (overlay2, _w) = static_overlay(&["SECOND"]);
        tui.show_overlay(
            overlay2,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(
            viewport[0].contains("SECOND"),
            "expected SECOND on row 0, got: {}",
            viewport[0]
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handles_different_positions_without_interference() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay1, _w) = static_overlay(&["TOP-LEFT"]);
        tui.show_overlay(
            overlay1,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(15)),
                ..Default::default()
            }),
        );
        let (overlay2, _w) = static_overlay(&["BTM-RIGHT"]);
        tui.show_overlay(
            overlay2,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::BottomRight),
                width: Some(SizeValue::Absolute(15)),
                ..Default::default()
            }),
        );
        let viewport = overlay_viewport(&terminal, &tui);
        assert!(viewport[0].contains("TOP-LEFT"));
        assert!(viewport[23].contains("BTM-RIGHT"));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_hides_in_stack_order() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (overlay1, _w) = static_overlay(&["FIRST"]);
        tui.show_overlay(
            overlay1,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let (overlay2, _w) = static_overlay(&["SECOND"]);
        tui.show_overlay(
            overlay2,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopLeft),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );

        tui.start();
        render_and_flush(&tui);
        assert!(
            terminal.get_viewport()[0].contains("SECOND"),
            "SECOND should be visible initially"
        );

        tui.hide_overlay();
        render_and_flush(&tui);
        assert!(
            terminal.get_viewport()[0].contains("FIRST"),
            "FIRST should be visible after hiding SECOND"
        );
        tui.stop(TuiStopOptions::default());
    }

    /// #10648/#10999: an extension overlay's own `done()` closes its own
    /// entry, not the topmost one; a lower overlay's handle must leave the
    /// upper overlay visible and focused.
    #[test]
    fn lower_overlay_handle_hides_only_its_own_entry() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let (first, _) = static_overlay(&["FIRST"]);
        let first_handle = tui.show_overlay(
            first,
            Some(OverlayOptions {
                row: Some(SizeValue::Absolute(0)),
                col: Some(SizeValue::Absolute(0)),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        let (second, _) = static_overlay(&["SECOND"]);
        let second_component = second.clone();
        let second_handle = tui.show_overlay(
            second,
            Some(OverlayOptions {
                row: Some(SizeValue::Absolute(2)),
                col: Some(SizeValue::Absolute(0)),
                width: Some(SizeValue::Absolute(10)),
                ..Default::default()
            }),
        );
        tui.start();
        render_and_flush(&tui);
        assert!(terminal.get_viewport()[0].contains("FIRST"));
        assert!(terminal.get_viewport()[2].contains("SECOND"));

        // The lower overlay finishes first: the upper one stays on screen
        // and keeps focus.
        first_handle.hide();
        render_and_flush(&tui);
        let viewport = terminal.get_viewport();
        assert!(!viewport.join("\n").contains("FIRST"), "{viewport:?}");
        assert!(viewport[2].contains("SECOND"), "{viewport:?}");
        let focused = tui.lock_inner().base.focused_component.clone();
        assert!(
            focused
                .as_ref()
                .is_some_and(|focused| same_component(focused, &second_component)),
            "upper overlay keeps focus"
        );

        second_handle.hide();
        render_and_flush(&tui);
        assert!(!terminal.get_viewport().join("\n").contains("SECOND"));
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // V13-05 FR-B R1 (M2): set_focus under a component-container lock must
    // never block on the inner lock's drain path.
    // -------------------------------------------------------------------------

    #[test]
    fn set_focus_nonblocking_returns_while_inner_lock_is_held() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);

        // Simulate the render path: `inner` is held by the driver (do_render
        // holds it across component rendering, where it takes container
        // locks). The nonblocking focus path must complete while `inner` is
        // held — it try-locks and queues instead of blocking on the drain
        // (`run_or_queue`'s uncontended branch drains with a blocking
        // `lock_inner`, which under a container lock is the ABBA the
        // swap_editor_region comment warns about). A recv timeout converts
        // a regression into a failure instead of a hung suite; dropping the
        // guard first lets a regressed worker finish so the process can
        // exit cleanly.
        let inner = tui.inner.lock().unwrap();
        let tui_c = tui.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tui_c.set_focus_nonblocking(Some(editor));
            let _ = tx.send(());
        });
        if rx.recv_timeout(std::time::Duration::from_secs(2)).is_err() {
            drop(inner);
            panic!("set_focus_nonblocking blocked while the inner lock was held");
        }
        // The op is queued (inner held): not applied yet.
        assert!(
            !editor_h.focused(),
            "queued focus op must not be applied yet"
        );
        drop(inner);

        // The event loop's drain sites (tick) apply the queued focus op.
        tui.tick(std::time::Instant::now());
        assert!(editor_h.focused(), "drained focus op applied");
    }

    // -------------------------------------------------------------------------
    // overlay-non-capturing.test.ts: "focus management"
    // -------------------------------------------------------------------------

    #[test]
    fn non_capturing_overlay_preserves_focus_on_creation() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handle_focus_transfers_focus_to_the_overlay() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.focus();
        render_and_flush(&tui);
        assert!(!editor_h.focused());
        assert!(overlay_h.focused());
        assert!(handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn overlay_handle_unfocus_restores_previous_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.focus();
        handle.unfocus(None);
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!overlay_h.focused());
        assert!(!handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn set_hidden_false_on_non_capturing_overlay_does_not_auto_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.set_hidden(true);
        handle.set_hidden(false);
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn hide_when_overlay_is_not_focused_does_not_change_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, _overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.hide();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn hide_when_focused_restores_focus_correctly() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.focus();
        handle.hide();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn capturing_overlay_removed_with_non_capturing_below_restores_focus_to_editor() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (non_capturing, non_capturing_h) = focusable_overlay(&["NC"]);
        let (capturing, capturing_h) = focusable_overlay(&["CAP"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(
            non_capturing,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        let handle = tui.show_overlay(capturing, None);
        assert!(capturing_h.focused());
        handle.hide();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!non_capturing_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn sub_overlay_cleanup_then_hide_overlay_restores_focus_and_input_to_editor() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (timer, timer_h) = focusable_overlay(&["TIMER"]);
        let (controller, controller_h) = focusable_overlay(&["CONTROLLER"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let timer_handle = tui.show_overlay(
            timer,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        tui.show_overlay(controller, None);
        assert!(controller_h.focused());
        assert!(!editor_h.focused());
        timer_handle.hide();
        tui.hide_overlay();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!controller_h.focused());
        assert!(!timer_h.focused());
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(controller_h.inputs(), Vec::<String>::new());
        assert_eq!(timer_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn removed_focused_child_overlay_does_not_become_parent_overlay_fallback() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (child, child_h) = focusable_overlay(&["CHILD"]);
        let (parent, parent_h) = focusable_overlay(&["PARENT"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let child_handle = tui.show_overlay(
            child,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        child_handle.focus();
        let parent_handle = tui.show_overlay(parent, None);
        assert!(parent_h.focused());
        child_handle.hide();
        parent_handle.hide();
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(child_h.inputs(), Vec::<String>::new());
        assert_eq!(parent_h.inputs(), Vec::<String>::new());
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn microtask_deferred_sub_overlay_pattern_restores_focus() {
        // Simulates showExtensionCustom: the factory creates the timer
        // synchronously, then a microtask pushes the controller overlay.
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (timer, timer_h) = focusable_overlay(&["TIMER"]);
        let (controller, controller_h) = focusable_overlay(&["CONTROLLER"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let timer_handle = tui.show_overlay(
            timer,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        // Upstream runs this in a `.then()` microtask; sequential here.
        tui.show_overlay(controller, None);
        render_and_flush(&tui);
        assert!(controller_h.focused());
        assert!(!editor_h.focused());
        // Simulate Esc: cleanup + close (from inside handleInput upstream).
        timer_handle.hide();
        tui.hide_overlay();
        render_and_flush(&tui);
        assert!(editor_h.focused(), "editor should regain focus");
        assert!(!controller_h.focused());
        assert!(!timer_h.focused());
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(
            editor_h.inputs(),
            vec!["x"],
            "editor should receive input after close"
        );
        assert_eq!(controller_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn handle_input_redirection_skips_non_capturing_overlays_when_focused_becomes_invisible() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (fallback_capturing, fallback_h) = focusable_overlay(&["FALLBACK"]);
        let (non_capturing, non_capturing_h) = focusable_overlay(&["NC"]);
        let (primary, primary_h) = focusable_overlay(&["PRIMARY"]);
        let is_visible = Arc::new(AtomicBool::new(true));
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(fallback_capturing, None);
        tui.show_overlay(
            non_capturing,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        let visible_flag = Arc::clone(&is_visible);
        tui.show_overlay(
            primary,
            Some(OverlayOptions {
                visible: Some(Box::new(move |_, _| visible_flag.load(Ordering::Relaxed))),
                ..Default::default()
            }),
        );
        assert!(primary_h.focused());
        is_visible.store(false, Ordering::Relaxed);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(primary_h.inputs(), Vec::<String>::new());
        assert_eq!(non_capturing_h.inputs(), Vec::<String>::new());
        assert_eq!(fallback_h.inputs(), vec!["x"]);
        assert!(fallback_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn active_base_focus_replacement_receives_close_input_before_overlay_restore() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (replacement, replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        {
            let tui = tui.clone();
            let replacement = replacement.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(replacement.clone()));
                }
            }));
        }
        {
            let tui = tui.clone();
            replacement_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    tui.set_focus(Some(editor.clone()));
                }
            }));
        }
        tui.show_overlay(overlay, None);
        assert!(overlay_h.focused());
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        assert!(replacement_h.focused());
        send_input(&terminal, &tui, "\r");
        render_and_flush(&tui);
        assert_eq!(replacement_h.inputs(), vec!["\r"]);
        assert_eq!(overlay_h.inputs(), vec!["b"]);
        assert!(overlay_h.focused());
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["b", "x"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn active_replacement_still_receives_input_when_it_is_another_overlay_pre_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (replacement, replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (passive, _passive_h) = focusable_overlay(&["PASSIVE"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        {
            let tui = tui.clone();
            let replacement = replacement.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(replacement.clone()));
                }
            }));
        }
        {
            let tui = tui.clone();
            let editor = editor.clone();
            replacement_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    tui.set_focus(Some(editor.clone()));
                }
            }));
        }
        // Pre-show dance: make the replacement another overlay's preFocus.
        tui.set_focus(Some(replacement.clone()));
        tui.show_overlay(
            passive,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        tui.set_focus(Some(editor.clone()));
        tui.show_overlay(overlay, None);
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        assert!(replacement_h.focused());
        send_input(&terminal, &tui, "1");
        send_input(&terminal, &tui, "\r");
        render_and_flush(&tui);
        assert_eq!(replacement_h.inputs(), vec!["1", "\r"]);
        assert_eq!(overlay_h.inputs(), vec!["b"]);
        assert!(overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn blocked_replacement_can_move_focus_internally_before_overlay_restore() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (first_replacement, first_h) = focusable_overlay(&["FIRST"]);
        let (second_replacement, second_h) = focusable_overlay(&["SECOND"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        let (base, base_h) = shared_container(vec![
            editor.clone(),
            first_replacement.clone(),
            second_replacement.clone(),
        ]);
        tui.add_child(base);
        tui.set_focus(Some(editor.clone()));
        tui.start();
        {
            let tui = tui.clone();
            let first = first_replacement.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(first.clone()));
                }
            }));
        }
        {
            let tui = tui.clone();
            let second = second_replacement.clone();
            first_h.set_handler(Box::new(move |data| {
                if data == "n" {
                    tui.set_focus(Some(second.clone()));
                }
            }));
        }
        {
            let tui = tui.clone();
            let base_h = base_h.clone();
            second_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    base_h.clear();
                    base_h.add_child(editor.clone());
                    tui.set_focus(Some(editor.clone()));
                }
            }));
        }
        tui.show_overlay(overlay, None);
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        send_input(&terminal, &tui, "n");
        render_and_flush(&tui);
        send_input(&terminal, &tui, "2");
        send_input(&terminal, &tui, "\r");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["b"]);
        assert_eq!(first_h.inputs(), vec!["n"]);
        assert_eq!(second_h.inputs(), vec!["2", "\r"]);
        assert!(overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn removed_replacement_restores_overlay_even_when_pre_focus_differs_from_next_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (palette, _palette_h) = focusable_overlay(&["PALETTE"]);
        let (replacement, replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        let (base, base_h) =
            shared_container(vec![editor.clone(), palette.clone(), replacement.clone()]);
        tui.add_child(base);
        tui.set_focus(Some(palette));
        tui.start();
        {
            let tui = tui.clone();
            let replacement = replacement.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(replacement.clone()));
                }
            }));
        }
        {
            let tui = tui.clone();
            replacement_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    base_h.clear();
                    base_h.add_child(editor.clone());
                    tui.set_focus(Some(editor.clone()));
                }
            }));
        }
        tui.show_overlay(overlay, None);
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        send_input(&terminal, &tui, "\r");
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["b", "x"]);
        assert_eq!(replacement_h.inputs(), vec!["\r"]);
        assert_eq!(editor_h.inputs(), Vec::<String>::new());
        assert!(overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn unfocus_target_releases_a_blocked_overlay_while_replacement_remains_focused() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (fallback, fallback_h) = focusable_overlay(&["FALLBACK"]);
        let (target, target_h) = focusable_overlay(&["TARGET"]);
        let (replacement, replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.start();
        {
            let tui = tui.clone();
            let fallback = fallback.clone();
            replacement_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    tui.set_focus(Some(fallback.clone()));
                }
            }));
        }
        let overlay_handle = tui.show_overlay(overlay, None);
        {
            let tui = tui.clone();
            let replacement = replacement.clone();
            let overlay_handle = overlay_handle.clone();
            let target = target.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(replacement.clone()));
                    overlay_handle.unfocus(Some(OverlayUnfocusOptions {
                        target: Some(target.clone()),
                    }));
                }
            }));
        }
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        assert!(replacement_h.focused());
        send_input(&terminal, &tui, "\r");
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["b"]);
        assert_eq!(replacement_h.inputs(), vec!["\r"]);
        assert_eq!(fallback_h.inputs(), Vec::<String>::new());
        assert_eq!(target_h.inputs(), vec!["x"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn handle_input_restores_focus_to_visible_focused_overlay_after_base_focus_steal() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (replacement, _replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(overlay, None);
        assert!(overlay_h.focused());
        tui.set_focus(Some(replacement));
        tui.set_focus(Some(editor.clone()));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["x"]);
        assert_eq!(editor_h.inputs(), Vec::<String>::new());
        assert!(overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn handle_input_restores_focus_to_explicitly_focused_raw_sub_overlay_after_base_focus_steal() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (controller, controller_h) = focusable_overlay(&["CONTROLLER"]);
        let (sub_overlay, sub_overlay_h) = focusable_overlay(&["SUB"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(controller, None);
        let sub_handle = tui.show_overlay(
            sub_overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        sub_handle.focus();
        tui.set_focus(Some(editor.clone()));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(sub_overlay_h.inputs(), vec!["x"]);
        assert_eq!(controller_h.inputs(), Vec::<String>::new());
        assert_eq!(editor_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn passive_non_capturing_overlay_does_not_regain_input_after_base_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (passive, passive_h) = focusable_overlay(&["PASSIVE"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(
            passive,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(passive_h.inputs(), Vec::<String>::new());
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn explicitly_focused_non_capturing_overlay_regains_input_after_base_focus_steal() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.focus();
        tui.set_focus(Some(editor.clone()));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["x"]);
        assert_eq!(editor_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn unfocus_prevents_visible_overlay_from_regaining_input() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(overlay, None);
        handle.unfocus(None);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn set_focus_null_explicitly_clears_visible_overlay_restore() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.start();
        tui.show_overlay(overlay, None);
        tui.set_focus(None);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        assert!(!overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn blocked_replacement_set_focus_null_resumes_the_visible_overlay() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (replacement, replacement_h) = focusable_overlay(&["REPLACEMENT"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.start();
        {
            let tui = tui.clone();
            replacement_h.set_handler(Box::new(move |data| {
                if data == "\r" {
                    tui.set_focus(None);
                }
            }));
        }
        {
            let tui = tui.clone();
            let replacement = replacement.clone();
            overlay_h.set_handler(Box::new(move |data| {
                if data == "b" {
                    tui.set_focus(Some(replacement.clone()));
                }
            }));
        }
        tui.show_overlay(overlay, None);
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        send_input(&terminal, &tui, "\r");
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(replacement_h.inputs(), vec!["\r"]);
        assert_eq!(overlay_h.inputs(), vec!["b", "x"]);
        assert!(overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn temporarily_invisible_focused_overlay_falls_back_without_losing_restore_eligibility() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        let visible = Arc::new(AtomicBool::new(true));
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let visible_flag = Arc::clone(&visible);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                visible: Some(Box::new(move |_, _| visible_flag.load(Ordering::Relaxed))),
                ..Default::default()
            }),
        );
        // Base focus steal.
        tui.set_focus(Some(editor.clone()));
        visible.store(false, Ordering::Relaxed);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        visible.store(true, Ordering::Relaxed);
        send_input(&terminal, &tui, "y");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(overlay_h.inputs(), vec!["y"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn temporarily_invisible_focused_overlay_with_null_pre_focus_restores_when_visible_again() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        let visible = Arc::new(AtomicBool::new(true));
        tui.add_child(empty_content());
        tui.start();
        let visible_flag = Arc::clone(&visible);
        tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                visible: Some(Box::new(move |_, _| visible_flag.load(Ordering::Relaxed))),
                ..Default::default()
            }),
        );
        visible.store(false, Ordering::Relaxed);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        visible.store(true, Ordering::Relaxed);
        send_input(&terminal, &tui, "y");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), vec!["y"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn cyclic_overlay_pre_focus_ancestry_does_not_hang_focus_changes() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        // The overlay's own preFocus becomes itself.
        tui.set_focus(Some(overlay.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.focus();
        tui.set_focus(Some(editor.clone()));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["x"]);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn handle_input_restores_the_focus_order_top_overlay_after_base_focus_steal() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (lower, lower_h) = focusable_overlay(&["LOWER"]);
        let (upper, upper_h) = focusable_overlay(&["UPPER"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let lower_handle = tui.show_overlay(lower, None);
        tui.show_overlay(upper, None);
        lower_handle.focus();
        tui.set_focus(Some(editor.clone()));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(lower_h.inputs(), vec!["x"]);
        assert_eq!(upper_h.inputs(), Vec::<String>::new());
        assert_eq!(editor_h.inputs(), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn hide_overlay_does_not_reassign_focus_when_topmost_overlay_is_non_capturing() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (capturing, capturing_h) = focusable_overlay(&["CAP"]);
        let (non_capturing, _nc_h) = focusable_overlay(&["NC"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        tui.show_overlay(capturing, None);
        tui.show_overlay(
            non_capturing,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        assert!(capturing_h.focused());
        tui.hide_overlay();
        render_and_flush(&tui);
        assert!(capturing_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn multiple_capturing_and_non_capturing_overlays_restore_focus_through_removals() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (c1, c1_h) = focusable_overlay(&["C1"]);
        let (n1, _n1_h) = focusable_overlay(&["N1"]);
        let (c2, c2_h) = focusable_overlay(&["C2"]);
        let (n2, _n2_h) = focusable_overlay(&["N2"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let c1_handle = tui.show_overlay(c1, None);
        tui.show_overlay(
            n1,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        let c2_handle = tui.show_overlay(c2, None);
        tui.show_overlay(
            n2,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        assert!(c2_h.focused());
        c2_handle.hide();
        render_and_flush(&tui);
        assert!(c1_h.focused());
        c1_handle.hide();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn capturing_overlay_unfocus_on_topmost_falls_back_to_pre_focus() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (capturing, capturing_h) = focusable_overlay(&["CAP"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(capturing, None);
        assert!(capturing_h.focused());
        handle.unfocus(None);
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!capturing_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // overlay-non-capturing.test.ts: "no-op guards"
    // -------------------------------------------------------------------------

    #[test]
    fn focus_on_hidden_overlay_is_a_no_op() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, _overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.set_hidden(true);
        handle.focus();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn focus_after_hide_is_a_no_op() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, _overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.hide();
        handle.focus();
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn unfocus_when_overlay_does_not_have_focus_is_a_no_op() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let handle = tui.show_overlay(
            overlay,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        handle.unfocus(None);
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!overlay_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn unfocus_with_null_pre_focus_clears_focus_and_does_not_route_input_back() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.start();
        let handle = tui.show_overlay(overlay, None);
        assert!(overlay_h.focused());
        handle.unfocus(None);
        assert!(!overlay_h.focused());
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        assert!(!handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // overlay-non-capturing.test.ts: "focus cycle prevention"
    // -------------------------------------------------------------------------

    #[test]
    fn toggle_focus_between_non_capturing_overlays_then_unfocus_returns_to_editor() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (a, a_h) = focusable_overlay(&["A"]);
        let (b, b_h) = focusable_overlay(&["B"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let a_handle = tui.show_overlay(
            a,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        let b_handle = tui.show_overlay(
            b,
            Some(OverlayOptions {
                non_capturing: true,
                ..Default::default()
            }),
        );
        a_handle.focus();
        b_handle.focus();
        a_handle.focus();
        a_handle.unfocus(None);
        render_and_flush(&tui);
        assert!(editor_h.focused());
        assert!(!a_h.focused());
        assert!(!b_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn explicit_unfocus_target_supports_cycling_between_three_overlays_and_editor() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, editor_h) = focusable_overlay(&["EDITOR"]);
        let (a, a_h) = focusable_overlay(&["A"]);
        let (b, b_h) = focusable_overlay(&["B"]);
        let (c, c_h) = focusable_overlay(&["C"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let a_handle = tui.show_overlay(a, None);
        let b_handle = tui.show_overlay(b, None);
        let c_handle = tui.show_overlay(c, None);

        a_handle.focus();
        send_input(&terminal, &tui, "a");
        render_and_flush(&tui);
        assert_eq!(a_h.inputs(), vec!["a"]);

        b_handle.focus();
        send_input(&terminal, &tui, "b");
        render_and_flush(&tui);
        assert_eq!(b_h.inputs(), vec!["b"]);

        c_handle.focus();
        send_input(&terminal, &tui, "c");
        render_and_flush(&tui);
        assert_eq!(c_h.inputs(), vec!["c"]);

        c_handle.unfocus(Some(OverlayUnfocusOptions {
            target: Some(editor.clone()),
        }));
        send_input(&terminal, &tui, "e");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["e"]);

        a_handle.focus();
        send_input(&terminal, &tui, "A");
        render_and_flush(&tui);
        assert_eq!(a_h.inputs(), vec!["a", "A"]);

        a_handle.unfocus(Some(OverlayUnfocusOptions {
            target: Some(editor.clone()),
        }));
        send_input(&terminal, &tui, "E");
        render_and_flush(&tui);
        assert_eq!(editor_h.inputs(), vec!["e", "E"]);

        assert_eq!(a_h.inputs(), vec!["a", "A"]);
        assert_eq!(b_h.inputs(), vec!["b"]);
        assert_eq!(c_h.inputs(), vec!["c"]);
        assert_eq!(editor_h.inputs(), vec!["e", "E"]);
        assert!(editor_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn explicit_null_unfocus_target_clears_focus_without_restoring_overlays() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (overlay, overlay_h) = focusable_overlay(&["OVERLAY"]);
        tui.add_child(empty_content());
        tui.start();
        let handle = tui.show_overlay(overlay, None);
        handle.unfocus(Some(OverlayUnfocusOptions { target: None }));
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(overlay_h.inputs(), Vec::<String>::new());
        assert!(!handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn hiding_focused_overlay_falls_back_to_next_visual_frontmost_overlay() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        let (a, a_h) = focusable_overlay(&["A"]);
        let (b, b_h) = focusable_overlay(&["B"]);
        let (c, c_h) = focusable_overlay(&["C"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let a_handle = tui.show_overlay(a, None);
        let b_handle = tui.show_overlay(b, None);
        tui.show_overlay(c, None);
        a_handle.focus();
        b_handle.focus();
        b_handle.set_hidden(true);
        send_input(&terminal, &tui, "x");
        render_and_flush(&tui);
        assert_eq!(a_h.inputs(), vec!["x"]);
        assert_eq!(c_h.inputs(), Vec::<String>::new());
        assert!(a_h.focused());
        assert!(!b_h.focused());
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // overlay-non-capturing.test.ts: "rendering order"
    // -------------------------------------------------------------------------

    fn pinned_overlay_options() -> OverlayOptions {
        OverlayOptions {
            row: Some(SizeValue::Absolute(0)),
            col: Some(SizeValue::Absolute(0)),
            width: Some(SizeValue::Absolute(1)),
            non_capturing: true,
            ..Default::default()
        }
    }

    fn first_viewport_char(terminal: &VirtualTerminal) -> Option<char> {
        terminal.get_viewport()[0].chars().next()
    }

    #[test]
    fn focus_on_already_focused_overlay_bumps_visual_order() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let a_handle = tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(pinned_overlay_options()),
        );
        a_handle.focus();
        tui.show_overlay(
            static_overlay_simple(&["C"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('C'));
        a_handle.focus();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('A'));
        assert!(a_handle.is_focused());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn default_rendering_order_for_overlapping_overlays_follows_creation_order() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn focus_on_lower_overlay_renders_it_on_top() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        let lower = tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        lower.focus();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('A'));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn focusing_middle_overlay_places_it_on_top_while_preserving_others_relative_order() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        let middle = tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(pinned_overlay_options()),
        );
        let top = tui.show_overlay(
            static_overlay_simple(&["C"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('C'));
        middle.focus();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        middle.hide();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('C'));
        top.hide();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('A'));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn capturing_overlay_hidden_and_shown_again_renders_on_top_after_unhide() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        tui.add_child(empty_content());
        tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        let capturing = tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(OverlayOptions {
                row: Some(SizeValue::Absolute(0)),
                col: Some(SizeValue::Absolute(0)),
                width: Some(SizeValue::Absolute(1)),
                ..Default::default()
            }),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        capturing.set_hidden(true);
        tui.show_overlay(
            static_overlay_simple(&["C"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('C'));
        capturing.set_hidden(false);
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn unfocus_does_not_change_visual_order_until_another_overlay_is_focused() {
        let terminal = VirtualTerminal::new(20, 6);
        let tui = new_tui(&terminal);
        let (editor, _editor_h) = focusable_overlay(&["EDITOR"]);
        tui.add_child(empty_content());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        let a = tui.show_overlay(
            static_overlay_simple(&["A"]),
            Some(pinned_overlay_options()),
        );
        let b = tui.show_overlay(
            static_overlay_simple(&["B"]),
            Some(pinned_overlay_options()),
        );
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        a.focus();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('A'));
        a.unfocus(None);
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('A'));
        b.focus();
        render_and_flush(&tui);
        assert_eq!(first_viewport_char(&terminal), Some('B'));
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // overlay-short-content.test.ts
    // -------------------------------------------------------------------------

    #[test]
    fn overlay_renders_when_content_is_shorter_than_terminal_height() {
        // Terminal has 24 rows, but content only has 3 lines.
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (content, _lines) = test_component(&["Line 1", "Line 2", "Line 3"]);
        tui.add_child(content);

        struct SimpleOverlay;
        impl Component for SimpleOverlay {
            fn render(&self, _width: usize) -> Vec<String> {
                vec![
                    "OVERLAY_TOP".into(),
                    "OVERLAY_MID".into(),
                    "OVERLAY_BOT".into(),
                ]
            }
        }
        tui.show_overlay(shared_component(SimpleOverlay), None);

        tui.start();
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(
            viewport.iter().any(|line| line.contains("OVERLAY")),
            "overlay should be visible when content is shorter than terminal"
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-shrink.test.ts
    // -------------------------------------------------------------------------

    #[test]
    fn shrink_clears_all_rendered_lines_when_content_shrinks_to_zero() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (content, _lines) = test_component(&["first", "second", "third"]);
        tui.add_child(content);
        tui.start();
        settle(&tui);

        assert!(
            terminal
                .get_viewport()
                .iter()
                .any(|line| line.contains("first"))
        );
        assert!(
            terminal
                .get_viewport()
                .iter()
                .any(|line| line.contains("second"))
        );
        assert!(
            terminal
                .get_viewport()
                .iter()
                .any(|line| line.contains("third"))
        );

        tui.clear();
        tui.request_render(false);
        settle(&tui);

        let viewport = terminal.get_viewport();
        assert!(
            !viewport.iter().any(|line| line.contains("first")),
            "first line should be cleared"
        );
        assert!(
            !viewport.iter().any(|line| line.contains("second")),
            "second line should be cleared"
        );
        assert!(
            !viewport.iter().any(|line| line.contains("third")),
            "third line should be cleared"
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-cell-size-input.test.ts
    // -------------------------------------------------------------------------

    /// `InputRecorder` (tui-cell-size-input.test.ts:7-19).
    fn input_recorder() -> (SharedComponent, FocusableHandle) {
        focusable_overlay(&[""])
    }

    #[test]
    fn cell_size_forwards_bare_escape_even_when_query_was_sent_at_startup() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (recorder, recorder_h) = input_recorder();
        tui.set_focus(Some(recorder));
        tui.start();

        send_input(&terminal, &tui, "\x1b");
        assert_eq!(recorder_h.inputs(), vec!["\x1b"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn cell_size_consumes_responses_and_still_forwards_later_user_input() {
        let _lock = state_lock();
        let _caps = CapsGuard::kitty(10.0);
        set_cell_dimensions(CellDimensions {
            width_px: 9.0,
            height_px: 18.0,
        });
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (recorder, recorder_h) = input_recorder();
        tui.set_focus(Some(recorder));
        tui.start();

        send_input(&terminal, &tui, "\x1b[6;20;10t");
        assert_eq!(recorder_h.inputs(), Vec::<String>::new());
        let dims = crate::terminal_image::get_cell_dimensions();
        assert_eq!(dims.width_px, 10.0);
        assert_eq!(dims.height_px, 20.0);

        send_input(&terminal, &tui, "q");
        assert_eq!(recorder_h.inputs(), vec!["q"]);
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // tui-overlay-style-leak.test.ts
    // -------------------------------------------------------------------------

    #[test]
    fn style_leak_trailing_reset_beyond_last_visible_column_no_overlay() {
        let width = 20;
        let base_line = format!("\x1b[3m{}\x1b[23m", "X".repeat(width));

        let terminal = VirtualTerminal::new(width, 6);
        let tui = new_tui(&terminal);
        let (content, _lines) = test_component(&[&base_line, "INPUT"]);
        tui.add_child(content);
        tui.start();
        render_and_flush(&tui);
        assert!(!terminal.cell_italic(1, 0));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn style_leak_when_overlay_slicing_drops_trailing_sgr_resets() {
        let width = 20;
        let base_line = format!("\x1b[3m{}\x1b[23m", "X".repeat(width));

        let terminal = VirtualTerminal::new(width, 6);
        let tui = new_tui(&terminal);
        let (content, _lines) = test_component(&[&base_line, "INPUT"]);
        tui.add_child(content);

        tui.show_overlay(
            static_overlay_simple(&["OVR"]),
            Some(OverlayOptions {
                row: Some(SizeValue::Absolute(0)),
                col: Some(SizeValue::Absolute(5)),
                width: Some(SizeValue::Absolute(3)),
                ..Default::default()
            }),
        );
        tui.start();
        render_and_flush(&tui);
        assert!(!terminal.cell_italic(1, 0));
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // viewport-overwrite-repro.ts (manual repro script; automated here)
    // -------------------------------------------------------------------------

    #[test]
    fn viewport_overwrite_repro_streamed_lines_do_not_overwrite_earlier_content() {
        let terminal = VirtualTerminal::new(80, 12);
        let tui = new_tui(&terminal);
        let (buffer, lines) = test_component(&[]);
        tui.add_child(buffer);
        tui.start();

        let height = 12usize;
        let pre_count = height + 8;
        let tool_count = height + 12;
        let post_count = 6;

        let append = |lines: &Arc<Mutex<Vec<String>>>, new: &[String]| {
            lock_shared(lines).extend(new.iter().cloned());
            tui.request_render(false);
            settle(&tui);
        };

        append(
            &lines,
            &[
                "TUI viewport overwrite repro".to_string(),
                format!("Viewport rows detected: {height}"),
                "".to_string(),
                "=== PRE-TOOL STREAM ===".to_string(),
            ],
        );
        // Phase 1: stream pre-tool text until the viewport is exceeded.
        for i in 1..=pre_count {
            append(&lines, &[format!("PRE-TOOL LINE {i:02}")]);
        }
        // Phase 2: tool call pause and tool output.
        append(
            &lines,
            &[
                "".to_string(),
                "--- TOOL CALL START ---".to_string(),
                "(pause...)".to_string(),
                "".to_string(),
            ],
        );
        for i in 1..=tool_count {
            append(&lines, &[format!("TOOL OUT {i:02}")]);
        }
        // Phase 3: post-tool streaming.
        append(
            &lines,
            &["".to_string(), "=== POST-TOOL STREAM ===".to_string()],
        );
        for i in 1..=post_count {
            append(&lines, &[format!("POST-TOOL LINE {i:02}")]);
        }

        let buffer_text = terminal.get_scroll_buffer().join("\n");
        let pre_first = buffer_text.find("PRE-TOOL LINE 01");
        let tool_start = buffer_text.find("--- TOOL CALL START ---");
        let post_last = buffer_text.find("POST-TOOL LINE 06");
        assert!(
            pre_first.is_some(),
            "PRE-TOOL lines remain in the scrollback"
        );
        assert!(tool_start.is_some(), "tool output present");
        assert!(post_last.is_some(), "post-tool lines appended");
        assert!(
            pre_first < tool_start && tool_start < post_last,
            "content order preserved: pre-tool before tool output before post-tool"
        );
        // No line is overwritten: every streamed line appears exactly once.
        assert_eq!(buffer_text.matches("PRE-TOOL LINE 08").count(), 1);
        assert_eq!(buffer_text.matches("TOOL OUT 05").count(), 1);
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // regression-overlay-cjk-boundary.test.ts (TUI-level composite cases; the
    // extract_segments cases live in utils.rs tests)
    // -------------------------------------------------------------------------

    #[test]
    fn cjk_boundary_composites_overlay_at_requested_column_starting_inside_wide_grapheme() {
        let out = composite_tui_line("abcd让EFGH", "│XX│", 5, 4, 20);
        let prefix = slice_by_column(&out, 0, 5, true);
        let overlay = slice_by_column(&out, 5, 4, true);

        assert!(!out.contains('让'));
        assert_eq!(visible_width(&out), 20);
        assert_eq!(visible_width(&prefix), 5);
        assert_eq!(visible_width(&overlay), 4);
        assert!(overlay.contains("│XX│"));
    }

    #[test]
    fn cjk_boundary_composites_overlay_at_wide_grapheme_boundary() {
        let out = composite_tui_line("abcd让EFGH", "│XX│", 4, 4, 20);
        let overlay = slice_by_column(&out, 4, 4, true);

        assert!(!out.contains('让'));
        assert_eq!(visible_width(&out), 20);
        assert_eq!(visible_width(&overlay), 4);
        assert!(overlay.contains("│XX│"));
    }

    // -------------------------------------------------------------------------
    // tab-width.test.ts: TUI-level integration case
    // -------------------------------------------------------------------------

    #[test]
    fn tab_containing_overlays_stay_on_one_physical_terminal_row() {
        struct FullViewportContent;
        impl Component for FullViewportContent {
            fn render(&self, width: usize) -> Vec<String> {
                ["base 0", "base 1", "base 2"]
                    .map(|line| format!("{line:width$}", width = width))
                    .to_vec()
            }
        }
        struct TabStatusOverlay;
        impl Component for TabStatusOverlay {
            fn render(&self, _width: usize) -> Vec<String> {
                vec!["\tX".to_string()]
            }
        }

        let terminal = VirtualTerminal::new(16, 3);
        let tui = new_tui(&terminal);
        tui.add_child(shared_component(FullViewportContent));
        tui.show_overlay(
            shared_component(TabStatusOverlay),
            Some(OverlayOptions {
                width: Some(SizeValue::Absolute(4)),
                row: Some(SizeValue::Absolute(1)),
                col: Some(SizeValue::Absolute(4)),
                ..Default::default()
            }),
        );
        tui.start();
        settle(&tui);

        assert_eq!(
            terminal.get_viewport(),
            vec!["base 0          ", "base   X        ", "base 2          ",]
        );
        assert!(!terminal.get_writes().contains('\t'));
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // terminal-colors.test.ts: "TUI.queryTerminalColors"
    // -------------------------------------------------------------------------

    fn colors_test_setup() -> (
        VirtualTerminal,
        TuiMainScreen,
        FocusableHandle,
        Arc<Mutex<Vec<String>>>,
    ) {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = input_recorder();
        let listener_inputs = Arc::new(Mutex::new(Vec::new()));
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        let listener_inputs_clone = Arc::clone(&listener_inputs);
        tui.add_input_listener(Box::new(move |data: &str| {
            lock_shared(&listener_inputs_clone).push(data.to_string());
            None
        }));
        tui.start();
        (terminal, tui, component_h, listener_inputs)
    }

    fn palette_replies() -> Vec<String> {
        (0..16)
            .map(|index| format!("\x1b]4;{};#000000\x07", index))
            .collect()
    }

    /// The upstream `wait(5)` for the late-reply test: fire the explicit
    /// deadline instead (the Rust port has no JS timers; see tui.rs header).
    fn query_colors(
        tui: &TuiMainScreen,
        timeout: Duration,
    ) -> tokio::sync::oneshot::Receiver<TerminalColors> {
        tui.query_terminal_colors(crate::tui::TerminalColorQueryOptions {
            timeout,
            on_late_reply: None,
        })
    }

    #[test]
    fn terminal_colors_query_writes_all_colors_in_one_write_and_consumes_replies() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let query = query_colors(&tui, Duration::from_millis(1000));
        let written = terminal.get_writes();
        let query_at = written
            .rfind("\x1b]10;?\x07\x1b]11;?\x07\x1b]4;0;?\x07")
            .expect("query written");
        let written = &written[query_at..];
        assert!(
            written.starts_with("\x1b]10;?\x07\x1b]11;?\x07\x1b]4;0;?\x07"),
            "single-pass query starts with OSC 10/11/4, got {written:?}"
        );
        assert!(
            written.ends_with("\x1b[c"),
            "single-pass query ends with DA1, got {written:?}"
        );

        send_input(&terminal, &tui, "x");
        send_input(&terminal, &tui, "\x1b]10;#ffffff\x07");
        send_input(&terminal, &tui, "\x1b]11;rgb:0000/0000/0000\x1b\\");
        for reply in palette_replies() {
            send_input(&terminal, &tui, &reply);
        }
        // Resolves once every reply arrived, without waiting for DA1.
        let colors = query.blocking_recv().expect("query sender");
        assert_eq!(
            colors.foreground,
            Some(RgbColor {
                r: 255,
                g: 255,
                b: 255
            })
        );
        assert_eq!(colors.background, Some(RgbColor { r: 0, g: 0, b: 0 }));
        assert_eq!(colors.palette.map(|palette| palette.len()), Some(16));
        // The trailing DA1 is consumed; only "x" reached the component.
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert_eq!(component_h.inputs(), vec!["x"]);
        assert_eq!(*lock_shared(&listeners), vec!["x"]);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn terminal_colors_query_resolves_on_da1_with_replies_in_query_order() {
        let (terminal, tui, _component, _listeners) = colors_test_setup();
        let first = query_colors(&tui, Duration::from_millis(1000));
        let mut second = query_colors(&tui, Duration::from_millis(1000));

        send_input(&terminal, &tui, "\x1b]11;#000000\x07");
        // An incomplete palette is dropped.
        for reply in palette_replies().into_iter().take(8) {
            send_input(&terminal, &tui, &reply);
        }
        send_input(&terminal, &tui, "\x1b[?62;22c");

        let first = first.blocking_recv().expect("first query sender");
        assert_eq!(first.foreground, None);
        assert_eq!(first.background, Some(RgbColor { r: 0, g: 0, b: 0 }));
        assert_eq!(first.palette, None);

        // A DA1 before any color reply is a stale/early sentinel (issue
        // #77): it must not resolve the second query with an empty report.
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(
            second.try_recv().is_err(),
            "zero-reply DA1 must leave the query pending"
        );
        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        send_input(&terminal, &tui, "\x1b[?62;22c");
        let second = second.blocking_recv().expect("second query sender");
        assert_eq!(second.foreground, None);
        assert_eq!(
            second.background,
            Some(RgbColor {
                r: 255,
                g: 255,
                b: 255
            })
        );
        assert_eq!(second.palette, None);
        tui.stop(TuiStopOptions::default());
    }

    /// Issue #77: a DA1 that arrives before every OSC reply (stale reply
    /// from the previous process, forwarded keyboard sentinel, slow SSH pty)
    /// is kept as an early terminator rather than closing the query empty.
    /// The color replies still attach and the query completes with them.
    #[test]
    fn terminal_colors_query_keeps_late_colors_after_an_early_da1() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let mut query = query_colors(&tui, Duration::from_millis(1000));
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(
            query.try_recv().is_err(),
            "an early DA1 must not resolve the query empty"
        );
        send_input(&terminal, &tui, "\x1b]11;rgb:1010/1111/2222\x07");
        for reply in palette_replies() {
            send_input(&terminal, &tui, &reply);
        }
        // The terminal's real trailing DA1 (the first one was the early
        // sentinel) closes the query with the colors that arrived.
        send_input(&terminal, &tui, "\x1b[?62;22c");
        let colors = query.blocking_recv().expect("query sender");
        assert_eq!(
            colors.background,
            Some(RgbColor {
                r: 0x10,
                g: 0x11,
                b: 0x22
            })
        );
        assert_eq!(colors.palette.map(|palette| palette.len()), Some(16));
        // The early DA1 was consumed, no color reply leaked as keyboard input.
        assert_eq!(component_h.inputs(), Vec::<String>::new());
        assert_eq!(*lock_shared(&listeners), Vec::<String>::new());
        // The completed query was popped without waiting for a second DA1.
        assert!(
            tui.lock_inner()
                .base
                .pending_terminal_color_queries
                .is_empty()
        );
        tui.stop(TuiStopOptions::default());
    }

    /// A terminal that answers only DA1 (no OSC support) still settles after
    /// the grace deadline. The entry remains only to finish late delivery and
    /// is reaped by the next DA1 without leaking it into keyboard input.
    #[test]
    fn terminal_colors_query_da1_only_settles_at_the_grace_deadline() {
        let (terminal, tui, component_h, _listeners) = colors_test_setup();
        let mut query = query_colors(&tui, Duration::from_millis(1000));
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(query.try_recv().is_err(), "early DA1 keeps it pending");
        tui.tick(Instant::now() + Duration::from_secs(10));
        let colors = query.try_recv().expect("grace deadline resolves it");
        assert_eq!(colors, crate::terminal_colors::TerminalColors::default());
        assert_eq!(
            tui.lock_inner().base.pending_terminal_color_queries.len(),
            1,
            "the late-delivery entry remains until a later DA1"
        );
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(component_h.inputs().is_empty());
        assert!(
            tui.lock_inner()
                .base
                .pending_terminal_color_queries
                .is_empty()
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn terminal_colors_query_reports_late_replies_after_timeout_and_consumes_until_da1() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let late: Arc<Mutex<Vec<crate::terminal_colors::TerminalColors>>> =
            Arc::new(Mutex::new(Vec::new()));
        let late_clone = Arc::clone(&late);
        let query = tui.query_terminal_colors(crate::tui::TerminalColorQueryOptions {
            timeout: Duration::from_millis(1),
            on_late_reply: Some(Box::new(move |colors| {
                lock_shared(&late_clone).push(colors);
            })),
        });
        // Fire the explicit deadline (upstream waits 5ms of real time).
        tui.tick(Instant::now() + Duration::from_millis(5));
        assert!(
            query
                .blocking_recv()
                .expect("query sender")
                .background
                .is_none()
        );

        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        assert!(
            lock_shared(&late).is_empty(),
            "an ordinary timeout still waits for DA1"
        );
        send_input(&terminal, &tui, "\x1b[?62;22c");
        let late = lock_shared(&late);
        assert_eq!(
            late.as_slice(),
            &[crate::terminal_colors::TerminalColors {
                foreground: None,
                background: Some(RgbColor {
                    r: 255,
                    g: 255,
                    b: 255
                }),
                palette: None,
            }]
        );
        drop(late);
        assert_eq!(component_h.inputs(), Vec::<String>::new());
        assert_eq!(*lock_shared(&listeners), Vec::<String>::new());

        // With no query pending, color replies are ordinary input again.
        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        assert_eq!(component_h.inputs(), vec!["\x1b]11;#ffffff\x07"]);
        tui.stop(TuiStopOptions::default());
    }

    /// Issue #77: an early DA1 followed by a grace-deadline expiry must not
    /// discard the late-reply subscription. A delayed OSC 11 restores the
    /// system theme's panel backgrounds without requiring a second DA1. The
    /// remaining replies still count toward full-report cleanup afterward.
    #[test]
    fn terminal_colors_query_early_da1_timeout_still_delivers_late_colors() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let late: Arc<Mutex<Vec<crate::terminal_colors::TerminalColors>>> =
            Arc::new(Mutex::new(Vec::new()));
        let late_clone = Arc::clone(&late);
        let mut query = tui.query_terminal_colors(crate::tui::TerminalColorQueryOptions {
            timeout: Duration::from_millis(1),
            on_late_reply: Some(Box::new(move |colors| {
                lock_shared(&late_clone).push(colors);
            })),
        });
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(query.try_recv().is_err(), "early DA1 keeps it pending");
        tui.tick(Instant::now() + Duration::from_secs(10));
        assert_eq!(
            query.try_recv(),
            Ok(crate::terminal_colors::TerminalColors::default())
        );

        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        assert_eq!(
            lock_shared(&late).as_slice(),
            &[crate::terminal_colors::TerminalColors {
                foreground: None,
                background: Some(RgbColor {
                    r: 255,
                    g: 255,
                    b: 255
                }),
                palette: None,
            }]
        );
        assert_eq!(
            tui.lock_inner().base.pending_terminal_color_queries.len(),
            1,
            "the delivered entry stays to consume the remaining replies"
        );

        send_input(&terminal, &tui, "\x1b]10;#000000\x07");
        for reply in palette_replies() {
            send_input(&terminal, &tui, &reply);
        }
        assert!(
            tui.lock_inner()
                .base
                .pending_terminal_color_queries
                .is_empty(),
            "a complete color report reaps the already-delivered query"
        );
        assert_eq!(lock_shared(&late).len(), 1, "no duplicate late callback");
        assert_eq!(component_h.inputs(), Vec::<String>::new());
        assert_eq!(*lock_shared(&listeners), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn terminal_colors_query_late_background_then_da1_reaps_without_duplicate_callback() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let late: Arc<Mutex<Vec<crate::terminal_colors::TerminalColors>>> =
            Arc::new(Mutex::new(Vec::new()));
        let late_clone = Arc::clone(&late);
        let mut query = tui.query_terminal_colors(crate::tui::TerminalColorQueryOptions {
            timeout: Duration::from_millis(1),
            on_late_reply: Some(Box::new(move |colors| {
                lock_shared(&late_clone).push(colors);
            })),
        });
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(query.try_recv().is_err(), "early DA1 keeps it pending");
        tui.tick(Instant::now() + Duration::from_secs(10));
        assert_eq!(
            query.try_recv(),
            Ok(crate::terminal_colors::TerminalColors::default())
        );
        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        assert_eq!(lock_shared(&late).len(), 1);

        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert!(
            tui.lock_inner()
                .base
                .pending_terminal_color_queries
                .is_empty()
        );
        assert_eq!(lock_shared(&late).len(), 1, "no duplicate late callback");
        assert_eq!(component_h.inputs(), Vec::<String>::new());
        assert_eq!(*lock_shared(&listeners), Vec::<String>::new());
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn terminal_colors_query_dispatches_non_matching_input_normally_while_waiting() {
        let (terminal, tui, component_h, listeners) = colors_test_setup();
        let mut query = query_colors(&tui, Duration::from_millis(1000));

        send_input(&terminal, &tui, "x");
        assert!(query.try_recv().is_err(), "query should still be pending");
        assert_eq!(*lock_shared(&listeners), vec!["x"]);
        assert_eq!(component_h.inputs(), vec!["x"]);

        send_input(&terminal, &tui, "\x1b]11;#ffffff\x07");
        send_input(&terminal, &tui, "\x1b[?62;22c");
        assert_eq!(
            query.blocking_recv().expect("query sender").background,
            Some(RgbColor {
                r: 255,
                g: 255,
                b: 255
            })
        );
        tui.stop(TuiStopOptions::default());
    }

    // -------------------------------------------------------------------------
    // Engine-level additions (T11 self-test checklist; no direct upstream test)
    // -------------------------------------------------------------------------

    #[test]
    fn render_requests_are_throttled_to_16ms() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["a"]);
        tui.add_child(component);
        tui.start();
        let rendered_at = settle(&tui);
        terminal.clear_writes();

        set_lines(&lines, &["b"]);
        tui.request_render(false);
        // 8ms after the last render: below the 16ms interval, no render.
        tui.tick(rendered_at + Duration::from_millis(8));
        assert!(
            !terminal.get_writes().contains('b'),
            "render should be throttled below 16ms"
        );
        // 20ms after the last render: the deadline has passed.
        tui.tick(rendered_at + Duration::from_millis(20));
        assert!(
            terminal.get_writes().contains('b'),
            "render should fire once 16ms elapsed"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn stopped_tui_defers_render_deadline_but_keeps_query_timeouts() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["a"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        set_lines(&lines, &["b"]);
        tui.request_render(false);
        assert!(
            tui.next_deadline().is_some(),
            "pending render sets a deadline"
        );
        // A live introspection query keeps its timeout in next_deadline even
        // while stopped (tick fires it regardless of stopped).
        let _query = query_colors(&tui, Duration::from_millis(500));
        tui.stop(TuiStopOptions::default());
        let stopped_deadline = tui
            .next_deadline()
            .expect("query timeout is still reported while stopped");
        assert!(
            stopped_deadline >= Instant::now() + Duration::from_millis(400),
            "the deferred render deadline is not reported while stopped, got {stopped_deadline:?}"
        );
        assert!(
            !tui.has_pending_work(),
            "deferred render and unexpired query are not pending work"
        );
        tui.start();
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn next_deadline_includes_pending_query_timeouts() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["a"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        assert_eq!(tui.next_deadline(), None, "idle TUI has no deadline");

        // No render pending: the query timeout becomes the next deadline.
        let requested_at = Instant::now();
        let _query = query_colors(&tui, Duration::from_millis(500));
        let deadline = tui
            .next_deadline()
            .expect("query timeout must contribute a deadline");
        assert!(
            deadline >= requested_at + Duration::from_millis(500),
            "deadline is the query timeout"
        );
        assert!(
            !tui.has_pending_work(),
            "an unexpired query timeout is not pending work"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn expired_query_timeout_is_pending_work() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["a"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let _query = query_colors(&tui, Duration::ZERO);
        assert!(
            tui.has_pending_work(),
            "an expired query timeout is pending work"
        );
        tui.tick(Instant::now() + Duration::from_millis(1));
        assert!(
            !tui.has_pending_work(),
            "the fired timeout is no longer pending work"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn timed_out_queries_are_completed_and_popped_by_da1() {
        let (terminal, tui, _component, _listeners) = colors_test_setup();
        let mut query = query_colors(&tui, Duration::ZERO);
        tui.tick(Instant::now() + Duration::from_millis(1));
        // The timeout completed the query (sender delivered), but the entry
        // stays until DA1 so later replies keep attaching to the right query.
        assert!(query.try_recv().is_ok(), "timeout resolves the query");
        // DA1 pops the completed entry; without a query pending, a DA1 reply
        // is ordinary input again.
        send_input(&terminal, &tui, "\x1b[?62;22c");
        let inner = tui.lock_inner();
        assert!(
            inner.base.pending_terminal_color_queries.is_empty(),
            "DA1 pops the completed query"
        );
        drop(inner);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn render_handle_does_not_keep_the_tui_alive() {
        // Loader-shaped holder: the component stores its RenderHandle while
        // the TUI owns the component (components/loader.rs's pattern).
        struct HandleHolder {
            #[allow(dead_code)]
            handle: RenderHandle,
        }

        impl Component for HandleHolder {
            fn render(&self, _width: usize) -> Vec<String> {
                vec!["x".to_string()]
            }
        }

        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let handle = tui.render_handle();
        let component = shared_component(HandleHolder {
            handle: handle.clone(),
        });
        tui.add_child(component);

        // While the TUI is alive the handle requests a throttled render.
        handle.request_render();
        assert!(
            lock_shared(&tui.schedule).requested,
            "handle behaves like request_render(false) while alive"
        );

        let weak_inner = Arc::downgrade(&tui.inner);
        drop(tui);
        drop(handle);
        assert!(
            weak_inner.upgrade().is_none(),
            "RenderHandle must not close a TuiMainScreen -> children -> component -> TuiMainScreen cycle"
        );
    }

    #[test]
    fn contains_component_terminates_on_cyclic_shared_children() {
        // Shared-child cycle: A lists B, B lists A.
        struct CyclicContainer {
            children: Arc<Mutex<Vec<SharedComponent>>>,
        }

        impl Component for CyclicContainer {
            fn render(&self, _width: usize) -> Vec<String> {
                Vec::new()
            }

            fn shared_children(&self) -> Option<Vec<SharedComponent>> {
                Some(lock_shared(&self.children).clone())
            }
        }

        let children_a = Arc::new(Mutex::new(Vec::new()));
        let children_b = Arc::new(Mutex::new(Vec::new()));
        let a = shared_component(CyclicContainer {
            children: Arc::clone(&children_a),
        });
        let b = shared_component(CyclicContainer {
            children: Arc::clone(&children_b),
        });
        lock_shared(&children_a).push(Arc::clone(&b));
        lock_shared(&children_b).push(Arc::clone(&a));

        let (target, _lines) = test_component(&["t"]);
        assert!(TuiBase::contains_component(&a, &a));
        assert!(
            !TuiBase::contains_component(&a, &target),
            "cyclic shared children must terminate, not hang"
        );
    }

    /// The `recovery.rs` fallback (`try_stop` fails with the inner lock
    /// held) must queue a full stop so the event loop writes the complete
    /// restore sequence and stops rendering. Tested here because driving
    /// input through the lock-holding dispatch needs the virtual terminal.
    #[test]
    fn recovery_fallback_queues_full_stop_when_lock_held() {
        struct RecoveryComponent {
            tui: TuiMainScreen,
        }

        impl Component for RecoveryComponent {
            fn render(&self, _width: usize) -> Vec<String> {
                vec!["x".to_string()]
            }

            // handle_input runs with the inner lock held, so the recovery
            // path takes its locked-TuiMainScreen fallback.
            fn handle_input(&mut self, _data: &str) {
                crate::recovery::restore_terminal(&self.tui);
            }
        }

        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let component = shared_component(RecoveryComponent { tui: tui.clone() });
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        send_input(&terminal, &tui, "a");

        // The fallback itself writes only the minimal sequence to stdout; the
        // queued stop op must have run on the same tick's pending-op drain,
        // writing the full restore (cursor shown) through the terminal.
        assert!(
            terminal.get_writes().contains("\x1b[?25h"),
            "queued stop op wrote the full restore sequence"
        );
        // Stopped: later renders short-circuit instead of clobbering the
        // restore sequence.
        terminal.clear_writes();
        tui.request_render(true);
        tui.tick(Instant::now());
        assert!(
            !terminal.get_writes().contains('x'),
            "stopped TUI must not render over the restore sequence"
        );
    }

    #[test]
    fn key_release_events_are_filtered_unless_component_opts_in() {
        // Kitty release event for 'a' (97): CSI 97;1:3u.
        let release = "\x1b[97;1:3u";
        assert!(is_key_release(release));

        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = input_recorder();
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.start();
        send_input(&terminal, &tui, release);
        assert_eq!(
            component_h.inputs(),
            Vec::<String>::new(),
            "release events are filtered by default"
        );
        tui.stop(TuiStopOptions::default());

        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = focusable_overlay_with(&[""], true);
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.start();
        send_input(&terminal, &tui, release);
        assert_eq!(
            component_h.inputs(),
            vec![release],
            "opted-in component receives release events"
        );
        tui.stop(TuiStopOptions::default());
    }

    /// v1.2.0: `showHardwareCursor` uses only the terminal cursor — the
    /// focused fake cursor is dropped, while an unfocused component keeps its
    /// reverse-video cursor (tui.ts:1504-1510).
    #[test]
    fn hardware_cursor_suppresses_the_focused_fake_cursor() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(
            Box::new(terminal.clone()),
            Some(true),
            Some(temp_log_dir()),
        );
        let (component, lines) = test_component(&[""]);
        *lock_shared(&lines) = vec![format!(
            "left{}right",
            format_args!("{}{}{}", CURSOR_MARKER, render_fake_cursor("Z"), "")
        )];
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.start();
        settle(&tui);

        let writes = terminal.get_writes();
        assert!(
            !writes.contains(FAKE_CURSOR_START),
            "markers resolved: {writes:?}"
        );
        assert!(
            !writes.contains("\x1b[7mZ"),
            "no fake cursor for the focused component"
        );
        assert!(
            writes.contains("leftZright"),
            "cursor text stays: {writes:?}"
        );
        assert_eq!(
            terminal.get_cursor_position(),
            (4, 0),
            "hardware cursor on Z"
        );
        tui.stop(TuiStopOptions::default());

        // Without the hardware cursor the same line renders reverse video.
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(
            Box::new(terminal.clone()),
            Some(false),
            Some(temp_log_dir()),
        );
        let (component, lines) = test_component(&[""]);
        *lock_shared(&lines) = vec![format!("left{}right", render_fake_cursor("Z"))];
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.start();
        settle(&tui);
        let writes = terminal.get_writes();
        assert!(
            writes.contains("\x1b[7mZ\x1b[27m"),
            "reverse-video fake cursor: {writes:?}"
        );
        assert!(!writes.contains(FAKE_CURSOR_START));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn cursor_marker_positions_hardware_cursor_and_is_stripped() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (editor, marker_col) = cursor_editor();
        tui.add_child(editor.clone());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        settle(&tui);

        assert!(
            !terminal.get_writes().contains(CURSOR_MARKER),
            "marker must be stripped from the output"
        );
        assert_eq!(terminal.get_viewport()[0], "abcd");
        assert_eq!(
            terminal.get_cursor_position(),
            (1, 0),
            "hardware cursor at the marker position"
        );
        assert!(terminal.cursor_hidden(), "cursor hidden by default");

        // Moving only the marker keeps the rendered line identical: the
        // no-change path must still move the hardware cursor.
        terminal.clear_writes();
        *lock_shared(&marker_col) = 3;
        tui.request_render(false);
        settle(&tui);
        assert_eq!(terminal.get_cursor_position(), (3, 0));
        assert!(
            !terminal.get_writes().contains("abcd"),
            "identical content must not be re-rendered"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn show_hardware_cursor_makes_cursor_visible() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(
            Box::new(terminal.clone()),
            Some(true),
            Some(temp_log_dir()),
        );
        let (editor, _marker_col) = cursor_editor();
        tui.add_child(editor.clone());
        tui.set_focus(Some(editor.clone()));
        tui.start();
        settle(&tui);

        assert!(!terminal.cursor_hidden(), "cursor visible when enabled");
        assert!(terminal.get_writes().contains("\x1b[?25h"));
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn every_rendered_line_ends_with_sgr_and_osc8_reset() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["abc"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        assert!(
            terminal.get_writes().contains("abc\x1b[0m\x1b]8;;\x07"),
            "line ends with SGR + OSC 8 reset"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn input_listeners_can_consume_and_rewrite_input_in_order() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = input_recorder();
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        // First listener rewrites, second observes the rewritten data
        // (insertion order, upstream Set semantics).
        tui.add_input_listener(Box::new(|data: &str| {
            if data == "a" {
                Some(TuiInputListenerResult {
                    consume: false,
                    data: Some("b".to_string()),
                })
            } else {
                None
            }
        }));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        tui.add_input_listener(Box::new(move |data: &str| {
            lock_shared(&seen_clone).push(data.to_string());
            if data == "q" {
                Some(TuiInputListenerResult {
                    consume: true,
                    data: None,
                })
            } else {
                None
            }
        }));
        tui.start();

        send_input(&terminal, &tui, "a");
        assert_eq!(
            *lock_shared(&seen),
            vec!["b"],
            "second listener sees rewritten data"
        );
        assert_eq!(
            component_h.inputs(),
            vec!["b"],
            "focused component gets rewritten data"
        );

        send_input(&terminal, &tui, "q");
        assert_eq!(
            component_h.inputs(),
            vec!["b"],
            "consumed input is not dispatched"
        );

        // A listener rewriting to the empty string swallows the input.
        send_input(&terminal, &tui, "z");
        tui.stop(TuiStopOptions::default());

        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = input_recorder();
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        tui.add_input_listener(Box::new(|_data: &str| {
            Some(TuiInputListenerResult {
                consume: false,
                data: Some(String::new()),
            })
        }));
        tui.start();
        send_input(&terminal, &tui, "z");
        assert_eq!(
            component_h.inputs(),
            Vec::<String>::new(),
            "empty rewritten data is swallowed"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn debug_key_invokes_on_debug_before_focused_dispatch() {
        let terminal = VirtualTerminal::new(80, 24);
        let tui = new_tui(&terminal);
        let (component, component_h) = input_recorder();
        tui.add_child(component.clone());
        tui.set_focus(Some(component));
        let debug_calls = Arc::new(AtomicU64::new(0));
        let debug_calls_clone = Arc::clone(&debug_calls);
        tui.set_on_debug(Some(Box::new(move || {
            debug_calls_clone.fetch_add(1, Ordering::Relaxed);
        })));
        tui.start();

        // Kitty shift+ctrl+d: CSI 100;6u ('d' = 100, shift|ctrl = 1+4, +1).
        let debug_sequence = "\x1b[100;6u";
        assert!(matches_key(debug_sequence, "shift+ctrl+d"));
        send_input(&terminal, &tui, debug_sequence);
        assert_eq!(debug_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            component_h.inputs(),
            Vec::<String>::new(),
            "debug key is not forwarded to the focused component"
        );
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn stop_moves_cursor_below_content_and_shows_it() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["one", "two"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        tui.stop(TuiStopOptions::default());
        assert!(!terminal.cursor_hidden(), "stop shows the cursor");
        let (_col, row) = terminal.get_cursor_position();
        assert!(row >= 2, "cursor moved below the content, got row {row}");
        // Content stays on screen.
        let viewport = terminal.get_viewport();
        assert!(viewport[0].contains("one"));
        assert!(viewport[1].contains("two"));
    }

    /// Focusable component emitting [`CURSOR_MARKER`] at a configurable column
    /// when focused (IME cursor positioning tests).
    struct CursorEditor {
        marker_col: Arc<Mutex<usize>>,
        focused: Arc<Mutex<bool>>,
    }

    impl Component for CursorEditor {
        fn render(&self, _width: usize) -> Vec<String> {
            if !*lock_shared(&self.focused) {
                return vec!["abcd".to_string()];
            }
            let col = *lock_shared(&self.marker_col);
            let mut line = String::from("abcd");
            line.insert_str(col, CURSOR_MARKER);
            vec![line]
        }

        fn as_focusable(&self) -> Option<&dyn Focusable> {
            Some(self)
        }

        fn as_focusable_mut(&mut self) -> Option<&mut dyn Focusable> {
            Some(self)
        }
    }

    impl Focusable for CursorEditor {
        fn focused(&self) -> bool {
            *lock_shared(&self.focused)
        }

        fn set_focused(&mut self, focused: bool) {
            *lock_shared(&self.focused) = focused;
        }
    }

    fn cursor_editor() -> (SharedComponent, Arc<Mutex<usize>>) {
        let marker_col = Arc::new(Mutex::new(1usize));
        (
            shared_component(CursorEditor {
                marker_col: Arc::clone(&marker_col),
                focused: Arc::new(Mutex::new(false)),
            }),
            marker_col,
        )
    }
    // -------------------------------------------------------------------------
    // T28 additions: stop(options) / capture+restore / render_now / trait
    // surface (new API; upstream tui-main-screen.ts:68-89, 101-109 and
    // tui.ts:757-763 @ 4181f66)
    // -------------------------------------------------------------------------

    /// `stop({ preserveScreen: true })` skips the cursor-to-content-end
    /// sequence (upstream `beforeTerminalStop`, tui-main-screen.ts:101-109);
    /// the default path keeps writing it.
    #[test]
    fn stop_preserve_screen_skips_cursor_to_content_end() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["hello"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        tui.stop(TuiStopOptions {
            preserve_screen: true,
        });
        assert_eq!(
            terminal.get_writes(),
            "\x1b[?25h\x1b[?2004l",
            "preserve_screen: only show-cursor + terminal stop are written"
        );

        // Contrast: the default options keep the pre-split stop bytes.
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["hello"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        tui.stop(TuiStopOptions::default());
        let writes = terminal.get_writes();
        assert!(
            writes.starts_with(" \x1b[1B\r\n"),
            "default stop moves the cursor past the content: {writes:?}"
        );
    }

    /// `captureRenderState` / `restoreRenderState` (tui-main-screen.ts:68-89):
    /// round-trip of the seven render-state fields; restore filters image
    /// lines to `""` and clears the kitty image id set.
    #[test]
    fn capture_and_restore_render_state_roundtrip() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&["one", "two"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);

        let state = tui.capture_render_state();
        assert_eq!(state.previous_lines.len(), 2);
        assert!(state.previous_lines[0].contains("one"));
        assert_eq!(state.previous_width, 40);
        assert_eq!(state.previous_height, 10);
        assert_eq!(state.cursor_row, 1);
        assert_eq!(state.hardware_cursor_row, 1);
        assert_eq!(state.max_lines_rendered, 2);
        assert_eq!(state.previous_viewport_top, 0);

        tui.restore_render_state(TuiMainScreenRenderState::default());
        assert_eq!(
            tui.capture_render_state(),
            TuiMainScreenRenderState::default()
        );

        tui.restore_render_state(state.clone());
        assert_eq!(tui.capture_render_state(), state);
        tui.stop(TuiStopOptions::default());
    }

    #[test]
    fn restore_render_state_filters_image_lines_and_clears_kitty_ids() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let image_line = "\x1b_Gi=7,a=T;AAAA".to_string();
        assert!(is_image_line(&image_line));
        tui.restore_render_state(TuiMainScreenRenderState {
            previous_lines: vec![image_line, "plain".to_string()],
            previous_width: 40,
            previous_height: 10,
            ..TuiMainScreenRenderState::default()
        });
        let restored = tui.capture_render_state();
        assert_eq!(
            restored.previous_lines,
            vec![REDRAW_LINE.to_string(), "plain".to_string()]
        );
        let inner = lock_shared(&tui.inner);
        assert!(inner.previous_kitty_image_ids.is_empty());
        assert!(inner.previous_raw_lines.is_empty());
        assert_eq!(inner.previous_pure_rows, 0);
        assert!(inner.previous_kitty_rows.is_empty());
        drop(inner);
        tui.stop(TuiStopOptions::default());
    }

    /// `renderNow` (tui.ts:757-763): synchronous render bypassing the
    /// throttle; `force` resets the render state (full-clear path); stopped
    /// is a no-op.
    #[test]
    fn render_now_renders_synchronously_and_force_resets_state() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["a"]);
        tui.add_child(component);
        tui.start();
        settle(&tui);
        terminal.clear_writes();

        // Non-force: differential render happens without a tick, and no
        // throttled render remains pending afterwards.
        lock_shared(&lines).push("b".to_string());
        tui.render_now(false);
        assert!(
            terminal.get_writes().contains("b\x1b[0m"),
            "render_now renders synchronously: {:?}",
            terminal.get_writes()
        );
        assert!(!tui.has_pending_work());

        // Force: render state reset takes the full-clear path.
        let redraws = tui.full_redraws();
        terminal.clear_writes();
        tui.render_now(true);
        assert!(
            terminal.get_writes().contains("\x1b[2J"),
            "force resets render state → full clear: {:?}",
            terminal.get_writes()
        );
        assert_eq!(tui.full_redraws(), redraws + 1);

        // Stopped: the render short-circuits (upstream `doRender` early
        // return), no bytes are written.
        tui.stop(TuiStopOptions::default());
        terminal.clear_writes();
        tui.render_now(true);
        assert!(
            !terminal.get_writes().contains("\x1b[?2026h"),
            "stopped render_now must not render: {:?}",
            terminal.get_writes()
        );
    }

    /// The `Tui` trait is object-safe and `TuiMainScreen` reports
    /// `TuiMode::Regular` (upstream `readonly mode = "regular"`,
    /// tui-main-screen.ts:58).
    #[test]
    fn tui_trait_is_object_safe_and_reports_regular_mode() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let as_trait: &dyn Tui = &tui;
        assert_eq!(as_trait.mode(), TuiMode::Regular);
        assert_eq!(as_trait.full_redraws(), 0);
        tui.stop(TuiStopOptions::default());
    }

    /// `TuiMode` serde shape (tui.ts:284 @ 4181f66): `"regular" |
    /// "fullscreen"`, matching the ext-sdk placeholder naming.
    #[test]
    fn tui_mode_serializes_lowercase_like_upstream() {
        assert_eq!(
            serde_json::to_string(&TuiMode::Regular).unwrap(),
            "\"regular\""
        );
        assert_eq!(
            serde_json::to_string(&TuiMode::Fullscreen).unwrap(),
            "\"fullscreen\""
        );
        assert_eq!(
            serde_json::from_str::<TuiMode>("\"fullscreen\"").unwrap(),
            TuiMode::Fullscreen
        );
    }

    // -------------------------------------------------------------------------
    // T33: overwide-line truncation and the full-width divergence guard
    // (ADR-0020, deviation D-086; no upstream equivalent — upstream stops the
    // TUI and throws on overwide lines)
    // -------------------------------------------------------------------------

    /// An overwide line no longer panics: it is truncated to the terminal
    /// width, rendering continues, and a diagnostic snapshot is written to
    /// `rpi-tui-crash.log` (once per distinct offending line).
    #[test]
    fn overwide_line_is_truncated_and_render_continues() {
        let terminal = VirtualTerminal::new(40, 10);
        let log_dir = temp_log_dir();
        let crash_log = log_dir.join("rpi-tui-crash.log");
        let tui =
            TuiMainScreen::with_options(Box::new(terminal.clone()), None, Some(log_dir.clone()));
        let (component, lines) = test_component(&["short", &"x".repeat(50)]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);

        // No panic; the overwide line is truncated to the terminal width.
        assert_eq!(terminal.get_viewport()[1], "x".repeat(40));

        // Rendering continues: later updates still land.
        set_lines(&lines, &["short", "recovered"]);
        render_and_flush(&tui);
        assert_eq!(terminal.get_viewport()[1], "recovered");

        // Diagnostic snapshot records the truncation (and that render
        // continued), with the same payload shape as upstream's crash log.
        let log = std::fs::read_to_string(&crash_log).expect("crash log written");
        assert!(
            log.starts_with("Overwide rendered line truncated at "),
            "header: {log}"
        );
        assert!(
            log.contains("(render continued; not a crash)"),
            "note: {log}"
        );
        assert!(log.contains("Terminal width: 40"), "width: {log}");
        assert!(log.contains("Line 1 visible width: 50"), "line info: {log}");

        // The same offending line again is deduplicated (no rewrite).
        std::fs::remove_file(&crash_log).expect("remove crash log");
        set_lines(&lines, &["changed", &"x".repeat(50)]);
        render_and_flush(&tui);
        assert!(
            !crash_log.exists(),
            "same overwide line must not rewrite the log"
        );

        // A different overwide line logs a fresh snapshot.
        set_lines(&lines, &["changed", &"y".repeat(60)]);
        render_and_flush(&tui);
        let log = std::fs::read_to_string(&crash_log).expect("crash log rewritten");
        assert!(log.contains("Line 1 visible width: 60"), "new line: {log}");
        tui.stop(TuiStopOptions::default());
    }

    /// c505f4c19 / #8699 (V14-18 FR-A R3): with no log directory the crash
    /// dump falls back to the OS temp dir (`os.tmpdir()`, tui-main-screen.ts:519)
    /// and the file is named `rpi-tui-crash.log` (`pi-tui-crash.log` upstream).
    #[test]
    fn overwide_crash_dump_without_log_directory_goes_to_temp_dir() {
        // Distinct offending line per run: the dedup only tracks within one
        // renderer instance, but a leftover file from an earlier run must not
        // satisfy the assertion.
        let offending = format!("{}-{}", "z".repeat(50), std::process::id());
        let crash_path = std::env::temp_dir().join("rpi-tui-crash.log");
        let _ = std::fs::remove_file(&crash_path);

        let terminal = VirtualTerminal::new(40, 10);
        let tui = TuiMainScreen::with_options(Box::new(terminal.clone()), None, None);
        let (component, _lines) = test_component(&["short", &offending]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);
        tui.stop(TuiStopOptions::default());

        let log = std::fs::read_to_string(&crash_path)
            .expect("crash dump in temp dir without a log directory");
        assert!(
            log.starts_with("Overwide rendered line truncated at "),
            "header: {log}"
        );
        let _ = std::fs::remove_file(&crash_path);
    }

    /// #10585 (tui-render.test.ts @ fb0fe823): a crash-log write that fails
    /// (an unwritable log directory, a full disk) neither replaces the
    /// overwide-line handling nor leaves the terminal in raw mode — the
    /// render continues truncated and `stop()` restores the terminal.
    #[test]
    fn overwide_crash_log_write_failure_keeps_rendering_and_restores_terminal() {
        let _lock = state_lock();
        // A FILE as the log directory: `create_dir_all` fails and the write
        // fails with ENOTDIR — without touching the real temp dir.
        let blocker =
            std::env::temp_dir().join(format!("rpi-crash-log-blocker-{}", std::process::id()));
        std::fs::write(&blocker, "not a directory").expect("blocker file");
        let offending = format!("{}-{}", "q".repeat(50), std::process::id());
        let terminal = VirtualTerminal::new(40, 6);
        let tui =
            TuiMainScreen::with_options(Box::new(terminal.clone()), None, Some(blocker.clone()));
        let (component, _lines) = test_component(&["short", &offending, "after"]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);
        let viewport = terminal.get_viewport();
        assert!(viewport[1].starts_with(&"q".repeat(39)), "{viewport:?}");
        assert_eq!(
            viewport[2], "after",
            "rendering continued past the offending line"
        );
        // Dedup is skipped when the write failed, so the line is retried
        // next frame — harmless (the write fails again silently).
        render_and_flush(&tui);
        tui.stop(TuiStopOptions::default());
        let writes = terminal.get_writes();
        assert!(
            writes.contains("\x1b[?1049l") || writes.contains("\x1b[?25h"),
            "terminal restored on stop: {writes:?}"
        );
        let _ = std::fs::remove_file(&blocker);
    }

    /// A line measured exactly the terminal width that contains
    /// divergence-risk characters is truncated pessimistically (by the number
    /// of risk chars), so a terminal rendering them wider cannot auto-wrap
    /// early. Pure-ASCII full-width lines are left untouched.
    #[test]
    fn full_width_line_with_divergence_risk_is_truncated_pessimistically() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let one_risk = format!("{}✓", "a".repeat(39)); // measured 40, extra 1
        let three_risk = format!("{}✓★✓", "b".repeat(37)); // measured 40, extra 3
        let ascii_full = "c".repeat(40); // measured 40, extra 0
        let (component, _lines) = test_component(&[&one_risk, &three_risk, &ascii_full, "next"]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);

        let viewport = terminal.get_viewport();
        assert_eq!(viewport[0], "a".repeat(39), "one risk char: drop 1 column");
        assert_eq!(viewport[1], "b".repeat(37), "three risk chars: drop 3");
        assert_eq!(viewport[2], ascii_full, "pure ASCII full width stays");
        assert_eq!(viewport[3], "next");
        tui.stop(TuiStopOptions::default());
    }

    /// The incident reproduction (2026-08-17 "Working..." corruption): a
    /// spinner line, a growing stream, and a full-width line with a
    /// divergence-risk char, on a terminal that renders that char wider than
    /// `unicode-width` measures. The tracked cursor must not desync: the final
    /// frame appears exactly, row for row, with no stale or shifted rows.
    #[test]
    fn streaming_full_width_divergent_lines_do_not_desync_tracked_cursor() {
        let terminal = VirtualTerminal::new(40, 12);
        terminal.set_divergence_wide_chars(&['✓']);
        let tui = new_tui(&terminal);
        let (component, lines) = test_component(&["start"]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);

        let spinner = ["⠋", "⠙", "⠹"];
        for frame in 0..6usize {
            let mut frame_lines = vec![format!("{} Working...", spinner[frame % 3])];
            for n in 0..frame {
                frame_lines.push(format!("row {n}"));
            }
            // Measured exactly the terminal width, one divergence-risk char.
            frame_lines.push(format!("{}✓", "a".repeat(39)));
            frame_lines.push(format!("tail {frame}"));
            let refs: Vec<&str> = frame_lines.iter().map(String::as_str).collect();
            set_lines(&lines, &refs);
            render_and_flush(&tui);
        }

        let viewport = terminal.get_viewport();
        let mut expected = vec!["⠹ Working...".to_string()];
        for n in 0..5 {
            expected.push(format!("row {n}"));
        }
        expected.push("a".repeat(39)); // conservatively truncated: ✓ dropped
        expected.push("tail 5".to_string());
        for (i, want) in expected.iter().enumerate() {
            assert_eq!(&viewport[i], want, "viewport row {i}");
        }
        tui.stop(TuiStopOptions::default());
    }

    /// Regression (post-T33 report): full-width box-drawing lines — the
    /// Editor's `─`.repeat(width) borders — are not divergence risks and must
    /// render in full. `─` is eaw=Neutral and not emoji-capable, so no
    /// terminal renders it wider than measured.
    #[test]
    fn full_width_box_drawing_border_lines_are_not_truncated() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let border = "─".repeat(40);
        let (component, _lines) = test_component(&[&border, "input", &border]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);

        let viewport = terminal.get_viewport();
        assert_eq!(viewport[0], border, "top border must render in full");
        assert_eq!(viewport[1], "input");
        assert_eq!(viewport[2], border, "bottom border must render in full");
        tui.stop(TuiStopOptions::default());
    }

    /// The `full_render` path (here: terminal width change) applies the same
    /// width guard, so an overwide line cannot wrap during a full redraw.
    #[test]
    fn overwide_line_is_truncated_on_full_render_after_resize() {
        let terminal = VirtualTerminal::new(40, 10);
        let tui = new_tui(&terminal);
        let (component, _lines) = test_component(&[&"x".repeat(50), "end"]);
        tui.add_child(component);
        tui.start();
        render_and_flush(&tui);
        assert_eq!(terminal.get_viewport()[0], "x".repeat(40));

        terminal.resize(30, 10);
        render_and_flush(&tui);
        let viewport = terminal.get_viewport();
        assert_eq!(viewport[0], "x".repeat(30), "truncated to the new width");
        assert_eq!(viewport[1], "end", "no wrapped tail pushing content down");
        tui.stop(TuiStopOptions::default());
    }

    // ---------------------------------------------------------------------
    // V13-07 S5: do_render reads the terminal size ONCE per frame
    // ---------------------------------------------------------------------

    /// Counting terminal wrapper: delegates to a VirtualTerminal but counts
    /// `columns()`/`rows()` calls (each is an ioctl in production; upstream
    /// reads a cached property).
    struct CountingTerminal {
        inner: VirtualTerminal,
        columns_calls: Arc<AtomicU64>,
        rows_calls: Arc<AtomicU64>,
    }

    impl Terminal for CountingTerminal {
        fn start(&mut self, on_input: InputHandler, on_resize: ResizeHandler) {
            self.inner.start(on_input, on_resize)
        }
        fn stop(&mut self) {
            self.inner.stop()
        }
        fn drain_input(
            &mut self,
            max_ms: Option<u64>,
            idle_ms: Option<u64>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            self.inner.drain_input(max_ms, idle_ms)
        }
        fn write(&mut self, data: &str) {
            self.inner.write(data)
        }
        fn columns(&self) -> u16 {
            self.columns_calls.fetch_add(1, Ordering::Relaxed);
            Terminal::columns(&self.inner)
        }
        fn rows(&self) -> u16 {
            self.rows_calls.fetch_add(1, Ordering::Relaxed);
            Terminal::rows(&self.inner)
        }
        fn kitty_protocol_active(&self) -> bool {
            self.inner.kitty_protocol_active()
        }
        fn move_by(&mut self, lines: i32) {
            self.inner.move_by(lines)
        }
        fn hide_cursor(&mut self) {
            self.inner.hide_cursor()
        }
        fn show_cursor(&mut self) {
            self.inner.show_cursor()
        }
        fn clear_line(&mut self) {
            self.inner.clear_line()
        }
        fn clear_from_cursor(&mut self) {
            self.inner.clear_from_cursor()
        }
        fn clear_screen(&mut self) {
            self.inner.clear_screen()
        }
        fn set_title(&mut self, title: &str) {
            self.inner.set_title(title)
        }
        fn set_progress(&mut self, active: bool) {
            self.inner.set_progress(active)
        }
    }

    #[test]
    fn v1307_do_render_reads_terminal_size_once() {
        let _lock = state_lock();
        let vt = VirtualTerminal::new(80, 24);
        let columns_calls = Arc::new(AtomicU64::new(0));
        let rows_calls = Arc::new(AtomicU64::new(0));
        let counting = CountingTerminal {
            inner: vt.clone(),
            columns_calls: Arc::clone(&columns_calls),
            rows_calls: Arc::clone(&rows_calls),
        };
        let tui = TuiMainScreen::with_options(Box::new(counting), None, Some(temp_log_dir()));
        // Construction seeds the size cache (reading the size once) — reset
        // the counters so the render itself is measured in isolation.
        columns_calls.store(0, Ordering::Relaxed);
        rows_calls.store(0, Ordering::Relaxed);
        // No start(): without the render-scheduler timer armed, each
        // render_now triggers exactly one do_render synchronously.
        tui.render_now(false);

        // First rendered frame: exactly ONE columns()/rows() read each (the
        // pre-V13-07 do_render called them two times per property per frame
        // — width/height plus the size-cache stores — i.e. 4 terminal-mutex
        // acquisitions).
        assert_eq!(
            columns_calls.load(Ordering::Relaxed),
            1,
            "one columns() read per frame (was 2)"
        );
        assert_eq!(
            rows_calls.load(Ordering::Relaxed),
            1,
            "one rows() read per frame"
        );

        // A second synchronous render keeps the per-frame cost at one read.
        tui.render_now(false);
        assert_eq!(
            columns_calls.load(Ordering::Relaxed),
            2,
            "exactly one columns() read on the second frame too"
        );
        assert_eq!(rows_calls.load(Ordering::Relaxed), 2);

        tui.stop(TuiStopOptions::default());
    }
}
