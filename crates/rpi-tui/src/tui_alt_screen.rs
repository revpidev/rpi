//! Port of `packages/tui/src/tui-alt-screen.ts` @ pi 0.84.1+ (4181f66):
//! `TuiAltScreen` — the alternate-screen TUI renderer with a scrollable,
//! application-owned viewport: terminal control (alt-screen enter/exit,
//! autowrap toggling, mouse modes), wheel routing with overscroll chaining,
//! scrollbar hover/drag, application-owned text selection with OSC 52
//! clipboard copy, OSC 8 hyperlink activation, flash notifications, Kitty
//! image management, and the exit-and-redraw-the-document stop sequence.
//!
//! [`TuiAltScreen`] is a clonable handle around `Arc<Mutex<..>>` shared
//! state, composed over [`TuiBase`] exactly like [`TuiMainScreen`] — see the
//! `tui.rs` header notes for the composition-over-inheritance mapping, the
//! re-entrancy queue and the explicit-deadline timer model.
//!
//! Intentional differences (in addition to the `tui.rs` header notes):
//! - The viewport input listener (registered first in the upstream
//!   constructor, tui-alt-screen.ts:182) is emulated as the first dispatch
//!   step of `TuiAltScreenInner::handle_input`: upstream's listener only ever
//!   returns `{ consume: true }` or `undefined` (never replacement `data`),
//!   so running it before the base listener chain is observably identical.
//! - Timers: the selection auto-scroll `setInterval(50)` (tui-alt-screen.ts:
//!   737), flash expiries and scrollbar hide delays are explicit deadlines
//!   fired from [`TuiAltScreen::tick`] (same convention as `scroll_view.rs` /
//!   `alt_screen_flash.rs`, deviation D-082). `next_deadline` /
//!   `has_pending_work` report them like the base's query timeouts.
//! - `process.platform === "win32"` (tui-alt-screen.ts:515) is `cfg!(windows)`
//!   with a test injection point ([`TuiAltScreenOptions::win32_override`]);
//!   upstream's test stubs `process.platform` at runtime.
//! - Mouse parsing, multiplexer detection and the mouse enable/disable
//!   sequences live in `mouse.rs`; the uploaded-Kitty-image cache and
//!   `prepareKittyScreen` live in `kitty_registry.rs`, the cache as a
//!   per-instance `KittyImageCache` field (upstream's `uploadedKittyImages`)
//!   cleared when the alternate screen starts and stops, like upstream. It
//!   was a process-global registry until V110-11 (KI-17).
//! - ScrollView/component identity (`===` upstream) is `Arc::ptr_eq` over
//!   [`SharedComponent`], per the `tui.rs` ownership notes. Mouse coordinates
//!   are `u32` (upstream negative-coordinate edge saturates to 0 — see
//!   `mouse.rs`).
//! - `TuiAltScreenOptions` is not serialized (it holds callbacks), so the
//!   camelCase wire-format rule (coding-standards §4.4) does not apply.
//! - `lastDocument` (tui-alt-screen.ts:133) is kept for parity although
//!   upstream never reads it back.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use tokio::sync::oneshot;

use crate::alt_screen_search::{
    AltScreenSearchComponent, AltScreenSearchIndex, AltScreenSearchMatch, NavigationButtonStyleFn,
    get_alt_screen_search_match_key,
};
use crate::components::alt_screen_flash::{AltScreenFlashContainer, DEFAULT_DURATION_MS};
/// `COPY_ERROR_FLASH_DURATION_MS` (tui-alt-screen.ts:80, #9618
/// `60e7e76bd`): clipboard errors stay on screen longer than the default
/// flash so the platform guidance is readable.
const COPY_ERROR_FLASH_DURATION_MS: u64 = 5000;
use crate::components::scroll_view::{
    Follow, Overscroll, ScrollView, ScrollViewOptions, ScrollViewScrollToOptions, ScrollbarMode,
};
use crate::keybindings::{Keybinding, get_keybindings};
use crate::keys::is_key_release;
use crate::kitty_registry::{KittyImageCache, prepare_kitty_screen};
use crate::layout::ScrollContent;
use crate::layout::with_transcript;
use crate::layout::{
    LayoutBox, LayoutFrame, ScrollbarGeometry, get_layout_boxes_at, get_scroll_view_box,
    get_scroll_views_at, render_layout_frame_cached,
};
use crate::layout_cache::LayoutRenderCache;
use crate::mouse::{
    DISABLE_MOUSE, ENABLE_ALL_MOTION_MOUSE, ENABLE_BUTTON_MOTION_MOUSE, FOCUS_IN, FOCUS_OUT,
    SgrMouseEvent, WheelEvent, is_mouse_sequence, is_multiplexer_env, parse_sgr_mouse_event,
    parse_wheel_event,
};
use crate::terminal::{InputHandler, ResizeHandler, Terminal};
use crate::terminal_colors::TerminalColors;
use crate::terminal_image::{
    ImageProtocol, TerminalCapabilities, delete_all_kitty_images, delete_all_kitty_placements,
    get_capabilities, get_kitty_image_placement_rows, is_image_line, set_capabilities,
};
use crate::transcript::is_osc133_prompt_start;
use crate::tui::{
    CURSOR_MARKER, Component, OverlayAnchor, OverlayBounds, OverlayHandle, OverlayHandleOps,
    OverlayMarginSpec, OverlayOptions, OverlayUnfocusOptions, RenderHandle, SharedComponent,
    SharedTerminal, SizeValue, TerminalColorQueryOptions, TerminalColorSchemeListener, Tui,
    TuiInputListener, TuiInputListenerResult, TuiMode, TuiMouseButton, TuiMouseDispatchResult,
    TuiMouseDispatchTarget, TuiMouseEvent, TuiMouseEventType, TuiMouseHandlerResult,
    TuiStopOptions, ViewportTui, composite_tui_line, dispatch_mouse_event, lock_component,
    lock_shared, retarget_mouse_event, same_component, shared_component,
};
use crate::tui_base::{
    RenderSchedule, RenderScheduleStats, TerminalSizeCache, TuiBase, promote_pending_render,
    record_frame_cost, render_schedule_stats, schedule_render, take_render_synchronous,
};
use crate::utils::{
    extract_ansi_code, get_grapheme_cell_range, get_osc8_link_at_column, get_word_segmenter,
    slice_by_column, strip_terminal_sequences, truncate_to_width, visible_width,
};
use crate::wheel_scroll::{WheelScrollAccelerator, WheelScrollLines};

// =============================================================================
// Constants (tui-alt-screen.ts:44-61)
// =============================================================================

/// `ENTER_ALT_SCREEN` (tui-alt-screen.ts:44).
const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
/// `EXIT_ALT_SCREEN` (tui-alt-screen.ts:45).
const EXIT_ALT_SCREEN: &str = "\x1b[?1049l";
/// `DISABLE_AUTOWRAP` (tui-alt-screen.ts:46).
const DISABLE_AUTOWRAP: &str = "\x1b[?7l";
/// `ENABLE_AUTOWRAP` (tui-alt-screen.ts:47).
const ENABLE_AUTOWRAP: &str = "\x1b[?7h";
/// `BEGIN_SYNCHRONIZED_OUTPUT` (tui-alt-screen.ts:53).
const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
/// `END_SYNCHRONIZED_OUTPUT` (tui-alt-screen.ts:54).
const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";
/// `PAGE_SCROLL_OVERLAP` (tui-alt-screen.ts:57).
const PAGE_SCROLL_OVERLAP: usize = 4;
/// `ALT_WHEEL_SCROLL_MULTIPLIER` (tui-alt-screen.ts:75, #9166
/// `ab9e6f89b`): Alt-modified wheel events scroll this many times the
/// base line count.
const ALT_WHEEL_SCROLL_MULTIPLIER: u64 = 5;
/// `DOUBLE_CLICK_INTERVAL_MS` (tui-alt-screen.ts:61).
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);

/// `TERMINAL_WORD_SELECTION_JOINERS` (tui-alt-screen.ts:81 @ 9841914,
/// `1ac6128e6` #7746): regular mode delegates double-click selection to the
/// terminal emulator. Fullscreen owns mouse selection, so mirror common
/// terminal word-selection behavior by keeping paths and kebab-case tokens
/// whole.
const TERMINAL_WORD_SELECTION_JOINERS: [&str; 7] = ["/", "-", "+", "\\", "~", "_", "."];
/// The selection auto-scroll `setInterval` period (tui-alt-screen.ts:737).
const AUTO_SCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// WezTerm detection for the #9169 clear-before-draw path (`803f0e906`):
/// JS truthiness of `WEZTERM_PANE` or `TERM_PROGRAM` (lowercased) equal to
/// `"wezterm"` — the same conditions as the Kitty capability probe in
/// terminal-image.rs.
fn is_wezterm_env() -> bool {
    std::env::var("WEZTERM_PANE").is_ok_and(|value| !value.is_empty())
        || std::env::var("TERM_PROGRAM").is_ok_and(|value| value.to_lowercase() == "wezterm")
}

/// Strip a leading run of OSC 133 prompt-zone markers (`OSC133_ZONE_PREFIX`,
/// tui-alt-screen.ts:55): `^(?:\x1b\]133;[ABC](?:\x07|\x1b\\))+`. Same
/// hand-rolled loop as `layout.rs`.
fn strip_osc133_zone_prefix(line: &str) -> &str {
    let mut rest = line;
    while let Some(after_prefix) = rest.strip_prefix("\x1b]133;") {
        let Some(&zone) = after_prefix.as_bytes().first() else {
            break;
        };
        if !matches!(zone, b'A' | b'B' | b'C') {
            break;
        }
        let after_zone = &after_prefix[1..];
        if let Some(stripped) = after_zone.strip_prefix('\x07') {
            rest = stripped;
        } else if let Some(stripped) = after_zone.strip_prefix("\x1b\\") {
            rest = stripped;
        } else {
            break;
        }
    }
    rest
}

// `OSC133_PROMPT_START` (tui-alt-screen.ts:56) is
// [`crate::transcript::is_osc133_prompt_start`], shared with the transcript
// prompt index (V19-06) so the row scan and the index recognize the same
// lines.

// =============================================================================
// Types (tui-alt-screen.ts:70-126)
// =============================================================================

/// `SelectionPoint` (tui-alt-screen.ts:70-76). `scrollView` is the
/// [`SharedComponent`] of the scroll view the point belongs to (upstream
/// holds the live object).
#[derive(Clone)]
struct SelectionPoint {
    row: usize,
    col: usize,
    scroll_view: Option<SharedComponent>,
    /// Whether this point lies between terminal cells rather than on a cell.
    boundary: bool,
}

impl SelectionPoint {
    /// `{ ...point, col }` / `{ ...point, col, boundary }` spreads.
    fn with(&self, col: usize, boundary: bool) -> SelectionPoint {
        SelectionPoint {
            row: self.row,
            col,
            scroll_view: self.scroll_view.clone(),
            boundary,
        }
    }
}

/// `SelectionRange` (tui-alt-screen.ts:78-81).
#[derive(Clone)]
struct SelectionRange {
    start: SelectionPoint,
    end: SelectionPoint,
}

/// `SelectionGranularity` (tui-alt-screen.ts:83).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionGranularity {
    Character,
    Word,
    Line,
}

/// `ClickTarget` (tui-alt-screen.ts:85-92).
#[derive(Clone)]
struct ClickTarget {
    timestamp: Instant,
    count: u32,
    row: usize,
    scroll_view: Option<SharedComponent>,
    word_start: usize,
    word_end: usize,
}

/// Result of [`TuiAltScreenInner::dispatch_mouse_to_overlay`] (upstream
/// `{ hit: boolean; result?: TuiMouseDispatchResult }`, tui.ts:824).
struct OverlayMouseDispatch {
    hit: bool,
    result: Option<TuiMouseDispatchResult>,
}

/// `ScrollbarDrag` (tui-alt-screen.ts:107-110).
#[derive(Clone)]
struct ScrollbarDrag {
    scroll_view: SharedComponent,
    grab_offset: isize,
}

/// `lastComponentClick` state (tui-alt-screen.ts:102-104 @ 9841914,
/// 71026970a): component-click counting for the synthesized-click
/// `clickCount` (identity = component + cell; window =
/// [`DOUBLE_CLICK_INTERVAL`]).
#[derive(Clone)]
struct LastComponentClick {
    timestamp: Instant,
    count: u32,
    component: SharedComponent,
    x: u32,
    y: u32,
}

/// `ScrollbarTarget` (tui-alt-screen.ts:112-115).
#[derive(Clone)]
struct ScrollbarTarget {
    scroll_view: SharedComponent,
    geometry: ScrollbarGeometry,
}

/// `ScrollToEndIndicatorRect` (tui-alt-screen.ts:138-141 @ 9841914,
/// 79680533c): the composited label's hit rectangle.
#[derive(Debug, Clone, Copy)]
struct ScrollToEndIndicatorRect {
    row: u32,
    column: u32,
    width: u32,
}

/// `SearchSelectionMode` (tui-alt-screen.ts:144 @ 9841914, 00121ed99).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchSelectionMode {
    Query,
    Retain,
    Next,
    Previous,
}

/// `ActiveSearch` (tui-alt-screen.ts:146-156 @ 9841914). The upstream
/// `overlay?: OverlayHandle` is replaced by the overlay stack `entry_id`
/// (hide / focus checks / bounds all resolve against the inner overlay
/// state without an outer handle).
struct ActiveSearch {
    component: SharedComponent,
    index: AltScreenSearchIndex,
    overlay_entry_id: u64,
    query: String,
    matches: Arc<Vec<AltScreenSearchMatch>>,
    selected_index: i64,
    selected_key: Option<String>,
    anchor_row: usize,
    selection_mode: SearchSelectionMode,
}

/// `SearchHighlightRange` (tui-alt-screen.ts:158-162).
struct SearchHighlightRange {
    start_col: usize,
    end_col: usize,
    current: bool,
}

/// Merge adjacent word segments that consist solely of Hiragana into one
/// (see the D-093 note in `get_word_selection`; upstream `Intl.Segmenter`
/// yields the whole run as one word-like segment).
fn merge_hiragana_runs(
    segments: Vec<(&str, usize, usize, bool, bool)>,
) -> Vec<(&str, usize, usize, bool, bool)> {
    fn all_hiragana(segment: &str) -> bool {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| ('\u{3040}'..='\u{309F}').contains(&c))
    }
    let mut merged: Vec<(&str, usize, usize, bool, bool)> = Vec::with_capacity(segments.len());
    for (text, start, end, selectable, joiner) in segments {
        // All-Hiragana segments are selectable and never joiners; merging
        // only affects the column range (the merged text is never re-read).
        let is_hiragana_run = !joiner && selectable && all_hiragana(text);
        match merged.last_mut() {
            Some(last)
                if is_hiragana_run
                    && !last.4
                    && last.3
                    && last
                        .0
                        .chars()
                        .all(|c| ('\u{3040}'..='\u{309F}').contains(&c)) =>
            {
                last.2 = end;
            }
            _ => merged.push((text, start, end, selectable, joiner)),
        }
        let _ = is_hiragana_run;
    }
    merged
}

/// Upstream `scrollViewA === scrollViewB` for optional scroll views
/// (`undefined === undefined` is true).
fn same_optional_scroll_view(a: &Option<SharedComponent>, b: &Option<SharedComponent>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same_component(a, b),
        _ => false,
    }
}

/// Lock `shared` and run `f` against its [`ScrollView`]
/// (`Component::as_scroll_view`, the T30 downcast-style accessor).
fn with_scroll_view<R>(shared: &SharedComponent, f: impl FnOnce(&ScrollView) -> R) -> Option<R> {
    let guard = lock_component(shared);
    guard.as_scroll_view().map(f)
}

/// Drain the shared pending-op queue into a locked inner guard (callback
/// variant of [`TuiAltScreen::drain_pending_ops`]).
fn drain_pending_into(inner: &Arc<Mutex<TuiAltScreenInner>>, pending: &Arc<Mutex<Vec<PendingOp>>>) {
    loop {
        let ops: Vec<PendingOp> = std::mem::take(&mut *lock_shared(pending));
        if ops.is_empty() {
            return;
        }
        let mut guard = lock_shared(inner);
        for op in ops {
            op(&mut guard);
        }
    }
}

/// `openUrl` callback (tui-alt-screen.ts:123).
pub type OpenUrlCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// `onRightClickPaste` callback (tui-alt-screen.ts:125).
pub type RightClickPasteCallback = Arc<dyn Fn() + Send + Sync>;

/// `searchMatchStyle` / `searchCurrentMatchStyle` callbacks
/// (tui-alt-screen.ts:170-172 @ 9841914, 00121ed99).
pub type SearchTextStyleFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// `scrollToEndIndicator` callback (tui-alt-screen.ts:177-180 @ 9841914,
/// 79680533c): the label text composited on the last row.
pub type ScrollToEndIndicatorFn = Arc<dyn Fn() -> String + Send + Sync>;

/// `copySelection?: (text: string) => Promise<boolean | string>`
/// (tui-alt-screen.ts:188-192 @ 9841914, 4caa3c440 + #9618 `60e7e76bd`):
/// copy selected text to the system clipboard, returning success, an
/// error message to display, or `false` for a generic failure. Upstream's
/// hook is async; the rpi render loop is synchronous, so the seam runs the
/// clipboard write inline and returns a [`CopySelectionOutcome`] — same
/// terminal bytes, same flash timing (established async-flattening
/// convention, cf. the V13 host_call synchronization).
pub type CopySelectionFn = Arc<dyn Fn(&str) -> CopySelectionOutcome + Send + Sync>;

/// The `true | string | false` result of upstream `copySelection`
/// (#9618 `60e7e76bd`): `true` → "Copied!"; a message → the platform
/// guidance from the clipboard chain; `false` → generic "Copy failed".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopySelectionOutcome {
    Copied,
    Failed,
    Error(String),
}

/// `TuiAltScreenOptions` (tui-alt-screen.ts:117-126). Not serialized (holds
/// callbacks); see the header note.
#[derive(Default)]
pub struct TuiAltScreenOptions {
    /// `wheelScrollLines`: lines per wheel event. `None` defaults to one
    /// line; [`WheelScrollLines::Auto`] accelerates with wheel velocity
    /// (tui-alt-screen.ts:172, 270).
    pub wheel_scroll_lines: Option<WheelScrollLines>,
    /// `mouse` (default true): capture mouse events for viewport scrolling
    /// and application-owned text selection.
    pub mouse: Option<bool>,
    /// `searchMatchStyle`: style a non-current transcript search match
    /// (default underline, tui-alt-screen.ts:265).
    pub search_match_style: Option<SearchTextStyleFn>,
    /// `searchCurrentMatchStyle`: style the current transcript search match
    /// (default bold + inverse, tui-alt-screen.ts:266).
    pub search_current_match_style: Option<SearchTextStyleFn>,
    /// `searchNavigationButtonStyle`: style a transcript search navigation
    /// button (tui-alt-screen.ts:267).
    pub search_navigation_button_style: Option<NavigationButtonStyleFn>,
    /// `scrollToEndIndicator`: render a clickable jump-to-end label, centered
    /// on the last row of a follow-end primary scroll view while that view is
    /// scrolled away from its end (79680533c #9080).
    pub scroll_to_end_indicator: Option<ScrollToEndIndicatorFn>,
    /// `openUrl`: open an OSC 8 hyperlink activated with a primary click.
    pub open_url: Option<OpenUrlCallback>,
    /// `onRightClickPaste`: handle an unmodified secondary-button press for
    /// clipboard paste. Enabled on Windows only upstream.
    pub on_right_click_paste: Option<RightClickPasteCallback>,
    /// `copyOnSelect` (default true): automatically copy selected text to
    /// the clipboard on mouse release (tui-alt-screen.ts:185 @ 9841914,
    /// 4e4949299).
    pub copy_on_select: Option<bool>,
    /// `copySelection`: verified clipboard write hook
    /// (4caa3c440 #8110). When omitted, selections copy via a bare OSC 52
    /// write that is assumed successful (upstream default).
    pub copy_selection: Option<CopySelectionFn>,
    /// Test injection for upstream's `process.platform === "win32"` check
    /// (tui-alt-screen.test.ts stubs `process.platform`); production uses
    /// `cfg!(windows)`.
    #[doc(hidden)]
    pub win32_override: Option<bool>,
    /// Test injection for upstream's `process.env.TERM_PROGRAM` read in the
    /// right-click-paste exclusion (`374e56e55`): `None` reads the real
    /// environment; `Some(None)` models an unset variable and
    /// `Some(Some(value))` a fixed value.
    #[doc(hidden)]
    pub term_program_override: Option<Option<String>>,
}

// =============================================================================
// Implicit document (tui-alt-screen.ts:170-175)
// =============================================================================

/// `implicitDocument` (tui-alt-screen.ts:170-175): renders the TUI's child
/// list (`super.render(width)`) and invalidates all children. The child list
/// is a mirror of `TuiBase::children` (the mirror is what this component can
/// lock while the renderer's inner lock is held mid-render).
struct ImplicitDocument {
    children: Arc<Mutex<Vec<SharedComponent>>>,
    /// `Container.prototype` `mouseLayout` (tui.ts:321 @ 9841914): per-child
    /// rendered heights at the width of the last render, for the
    /// `handle_mouse` hit-test (the upstream implicit document is a plain
    /// `Container`, tui-alt-screen.ts:170).
    mouse_layout: RefCell<Option<(usize, Vec<usize>)>>,
}

impl Component for ImplicitDocument {
    fn render(&self, width: usize) -> Vec<String> {
        let children = lock_shared(&self.children).clone();
        let mut lines = Vec::new();
        let mut heights = Vec::with_capacity(children.len());
        for child in &children {
            let child_lines = lock_component(child).render(width);
            heights.push(child_lines.len());
            lines.extend(child_lines);
        }
        *self.mouse_layout.borrow_mut() = Some((width, heights));
        lines
    }

    fn invalidate(&mut self) {
        let children = lock_shared(&self.children).clone();
        for child in &children {
            lock_component(child).invalidate();
        }
    }

    /// The implicit document is a plain `Container` upstream
    /// (tui-alt-screen.ts:170); its `Container.prototype.handleMouse`
    /// (tui.ts:344-365 @ 9841914) hit-tests the shared children and
    /// dispatches with child-local coordinates — this is how layout-box
    /// dispatch reaches the TUI children (the layout engine does not
    /// descend into the implicit document).
    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseHandlerResult> {
        if event.y < 0 || event.y >= event.height {
            return None;
        }
        let width = event.width.max(1) as usize;
        let children = lock_shared(&self.children).clone();
        let cached_heights = self
            .mouse_layout
            .borrow()
            .as_ref()
            .filter(|(cached_width, _)| *cached_width == width)
            .map(|(_, heights)| heights.clone());
        let heights = match cached_heights {
            Some(heights) => heights,
            None => children
                .iter()
                .map(|child| lock_component(child).render(width).len())
                .collect::<Vec<_>>(),
        };
        // Stale-cache guard (rc.12 review nit): a children count change
        // since the cached render must re-measure — zipping new children
        // with old heights would dispatch to the wrong child.
        let heights = if heights.len() != children.len() {
            children
                .iter()
                .map(|child| lock_component(child).render(width).len())
                .collect::<Vec<_>>()
        } else {
            heights
        };
        let mut child_y: isize = 0;
        for (child, child_height) in children.iter().zip(heights) {
            let child_height = child_height as isize;
            if event.y >= child_y && event.y < child_y + child_height {
                let child_event =
                    event.with_local(event.x, event.y - child_y, event.width, child_height);
                // The child IS the dispatch target (upstream: the implicit
                // document is a plain Container returning the child's
                // dispatchMouseEvent result verbatim).
                return dispatch_mouse_event(child, &child_event)
                    .map(TuiMouseHandlerResult::Forwarded);
            }
            child_y += child_height;
        }
        None
    }
}

// =============================================================================
// TuiAltScreen (upstream `TuiAltScreen`, tui-alt-screen.ts:129)
// =============================================================================

/// Raw terminal events queued by the `Terminal::start` callbacks and drained
/// by [`TuiAltScreen::tick`] (same input-delivery model as `TuiMainScreen`).
enum InboxEvent {
    Input(String),
    Resize,
}

/// Mutation queued while the inner lock is held (see the `tui.rs` header
/// note on re-entrancy).
type PendingOp = Box<dyn FnOnce(&mut TuiAltScreenInner) + Send>;

/// Alternate-screen TUI with a scrollable, application-owned viewport
/// (upstream `TuiAltScreen`, tui-alt-screen.ts:129 @ 4181f66).
///
/// Clonable handle around shared state; all clones refer to the same TUI.
/// Drive rendering with [`TuiAltScreen::tick`] / [`TuiAltScreen::pump`] from
/// the loop thread, like [`TuiMainScreen`].
#[derive(Clone)]
pub struct TuiAltScreen {
    inner: Arc<Mutex<TuiAltScreenInner>>,
    /// Shared with `TuiBase::terminal`; see [`SharedTerminal`] for the
    /// lock-ordering rules.
    terminal: SharedTerminal,
    schedule: Arc<Mutex<RenderSchedule>>,
    pending: Arc<Mutex<Vec<PendingOp>>>,
    inbox: Arc<Mutex<VecDeque<InboxEvent>>>,
    /// Mirror of `TuiAltScreenInner::implicit_scroll_view` for lock-free
    /// fallback reads (e.g. `get_primary_scroll_view` on lock contention).
    implicit_scroll_view: SharedComponent,
    next_listener_id: Arc<AtomicU64>,
    next_overlay_id: Arc<AtomicU64>,
    /// Cached terminal dimensions for lock-free reads (refreshed per frame).
    size_cache: TerminalSizeCache,
}

/// Alternate-screen renderer state: the upstream `TuiAltScreen` private
/// fields (tui-alt-screen.ts:132-161) plus the composed [`TuiBase`].
pub(crate) struct TuiAltScreenInner {
    base: TuiBase,
    previous_screen: Vec<String>,
    last_document: Vec<String>,
    previous_screen_width: usize,
    previous_screen_height: usize,
    layout_root: Option<SharedComponent>,
    current_layout: Option<LayoutFrame>,
    /// Cross-frame layout render cache (V19-06 FR-A); owned by this renderer
    /// and cleared on invalidation, layout-root swaps and restarts.
    render_cache: LayoutRenderCache,
    /// Mirror of `TuiBase::children` feeding the implicit document
    /// (tui-alt-screen.ts:170-172).
    implicit_children: Arc<Mutex<Vec<SharedComponent>>>,
    implicit_scroll_view: SharedComponent,
    flashes: AltScreenFlashContainer,
    alt_screen_active: bool,
    image_protocol: Option<ImageProtocol>,
    /// `uploadedKittyImages`: this instance's uploaded-image cache, cleared
    /// when the alternate screen starts or stops (per instance like
    /// upstream; it was process-global until V110-11, KI-17).
    kitty_image_cache: KittyImageCache,
    saved_capabilities: Option<TerminalCapabilities>,
    selection_anchor: Option<SelectionPoint>,
    selection_focus: Option<SelectionPoint>,
    selection_granularity: SelectionGranularity,
    selection_initial_range: Option<SelectionRange>,
    last_click: Option<ClickTarget>,
    selection_drag_pointer: Option<(u32, u32)>,
    selection_auto_scroll_direction: i32,
    /// Replaces upstream's `selectionAutoScrollTimer` (`setInterval`,
    /// tui-alt-screen.ts:737): the next auto-scroll fire instant.
    selection_auto_scroll_next: Option<Instant>,
    selection_press_active: bool,
    scrollbar_drag: Option<ScrollbarDrag>,
    scrollbar_hover: Option<SharedComponent>,
    /// `scrollToEndIndicatorRect` (tui-alt-screen.ts:221 @ 9841914,
    /// 79680533c).
    scroll_to_end_indicator_rect: Option<ScrollToEndIndicatorRect>,
    /// `activeSearch` (tui-alt-screen.ts:222 @ 9841914, 00121ed99).
    active_search: Option<ActiveSearch>,
    pressed_url: Option<String>,
    selection_dragged: bool,
    wheel_scroll: WheelScrollAccelerator,
    /// Monotonic origin for the wheel accelerator's `performance.now()`
    /// (captured when the renderer is created; tui-alt-screen.ts:698).
    wheel_scroll_start: Instant,
    mouse_enabled: bool,
    /// `mouseCapture` (tui-alt-screen.ts:96 @ 9841914, 71026970a): the
    /// component that requested drag/release routing via a `capture` result.
    mouse_capture: Option<TuiMouseDispatchTarget>,
    /// `mousePressTarget` (:97): the component that handled the press, for
    /// gesture re-dispatch and synthesized-click routing.
    mouse_press_target: Option<TuiMouseDispatchTarget>,
    /// `mousePressPoint` (:98): the raw cell of the press.
    mouse_press_point: Option<(u32, u32)>,
    /// `mousePressMoved` (:99): whether the pointer moved cells during the
    /// press (suppresses the synthesized click).
    mouse_press_moved: bool,
    /// `lastComponentClick` (:102-104): double/triple-click counting for
    /// component clicks (mirrors `ClickTarget` for the selection path).
    last_component_click: Option<LastComponentClick>,
    open_url: Option<OpenUrlCallback>,
    on_right_click_paste: Option<RightClickPasteCallback>,
    /// `copyOnSelect` (tui-alt-screen.ts:152 @ 9841914, 4e4949299);
    /// mutable via [`TuiAltScreen::set_copy_on_select`].
    copy_on_select: bool,
    /// `copySelection` injection (tui-alt-screen.ts:155 @ 9841914,
    /// 4caa3c440).
    copy_selection: Option<CopySelectionFn>,
    /// `searchMatchStyle` (default underline, tui-alt-screen.ts:265).
    search_match_style: SearchTextStyleFn,
    /// `searchCurrentMatchStyle` (default bold + inverse, :266).
    search_current_match_style: SearchTextStyleFn,
    /// `searchNavigationButtonStyle` (default identity, :267).
    search_navigation_button_style: NavigationButtonStyleFn,
    /// `scrollToEndIndicator` (:268).
    scroll_to_end_indicator: Option<ScrollToEndIndicatorFn>,
    /// `process.platform === "win32"` (see header note).
    win32: bool,
    /// `process.env.TERM_PROGRAM` for the VS Code right-click exclusion
    /// (tui-alt-screen.ts:996 @ 9841914, 374e56e55). `None` reads the real
    /// environment; `Some(None)` models an unset variable and
    /// `Some(Some(value))` a fixed value (test injection, same pattern as
    /// `win32_override`).
    term_program: Option<Option<String>>,
    /// Render handle handed to the layout engine and the flash container
    /// (upstream `() => this.requestRender()`).
    render_handle: RenderHandle,
    /// Weak self-reference for component callbacks that must mutate the
    /// inner state while the inner lock is held (search query changes;
    /// upstream closures capture the live TUI object, JS GC semantics).
    /// Set right after construction in [`TuiAltScreen::build`].
    self_handle: Weak<Mutex<TuiAltScreenInner>>,
    /// Shared with the outer handle's `pending` queue (the callback-side
    /// equivalent of [`TuiAltScreen::run_or_queue`]).
    pending_ops: Arc<Mutex<Vec<PendingOp>>>,
    /// Shared with the outer handle's overlay-id counter (search overlays
    /// are created from input handlers that already hold the inner lock).
    next_overlay_id: Arc<AtomicU64>,
}

impl Deref for TuiAltScreenInner {
    type Target = TuiBase;

    fn deref(&self) -> &TuiBase {
        &self.base
    }
}

impl DerefMut for TuiAltScreenInner {
    fn deref_mut(&mut self) -> &mut TuiBase {
        &mut self.base
    }
}

impl TuiAltScreen {
    /// Upstream `new TuiAltScreen(terminal)` (tui-alt-screen.ts:163).
    pub fn new(terminal: Box<dyn Terminal + Send>) -> TuiAltScreen {
        Self::with_options(terminal, None, None, TuiAltScreenOptions::default())
    }

    /// Upstream `new TuiAltScreen(terminal, showHardwareCursor?, logDirectory?, options?)`
    /// (tui-alt-screen.ts:163-183).
    pub fn with_options(
        terminal: Box<dyn Terminal + Send>,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
        options: TuiAltScreenOptions,
    ) -> TuiAltScreen {
        let size_cache = TerminalSizeCache {
            rows: Arc::new(AtomicU16::new(terminal.rows())),
            columns: Arc::new(AtomicU16::new(terminal.columns())),
        };
        let terminal: SharedTerminal = Arc::new(Mutex::new(terminal));
        Self::build(
            terminal,
            show_hardware_cursor,
            log_directory,
            options,
            size_cache,
        )
    }

    /// T32 variant of [`TuiAltScreen::with_options`] that takes an existing
    /// [`SharedTerminal`] instead of `Box<dyn Terminal>`, so `switch_tui_mode`
    /// (interactive-mode.ts:808-814 @ b103937d3) can reuse the same terminal.
    pub fn with_shared_terminal(
        terminal: SharedTerminal,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
        options: TuiAltScreenOptions,
    ) -> TuiAltScreen {
        let (rows, columns) = {
            let t = lock_shared(&terminal);
            (t.rows(), t.columns())
        };
        let size_cache = TerminalSizeCache {
            rows: Arc::new(AtomicU16::new(rows)),
            columns: Arc::new(AtomicU16::new(columns)),
        };
        Self::build(
            terminal,
            show_hardware_cursor,
            log_directory,
            options,
            size_cache,
        )
    }

    /// Shared body of [`with_options`] / [`with_shared_terminal`].
    fn build(
        terminal: SharedTerminal,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
        options: TuiAltScreenOptions,
        size_cache: TerminalSizeCache,
    ) -> TuiAltScreen {
        let schedule = Arc::new(Mutex::new(RenderSchedule::default()));
        let base = TuiBase::new(
            Arc::clone(&terminal),
            show_hardware_cursor,
            log_directory,
            Arc::clone(&schedule),
            size_cache.clone(),
        );
        let render_handle = {
            let schedule = Arc::downgrade(&schedule);
            RenderHandle::new(move || {
                if let Some(schedule) = schedule.upgrade() {
                    schedule_render(&schedule, false, Instant::now());
                }
            })
        };
        let implicit_children = Arc::new(Mutex::new(Vec::new()));
        let pending: Arc<Mutex<Vec<PendingOp>>> = Arc::new(Mutex::new(Vec::new()));
        let next_overlay_id: Arc<AtomicU64> = Arc::new(AtomicU64::new(1));
        let implicit_document = shared_component(ImplicitDocument {
            children: Arc::clone(&implicit_children),
            mouse_layout: RefCell::new(None),
        });
        // `new ScrollView(this.implicitDocument, { follow: "end", primary: true })`
        // (tui-alt-screen.ts:176).
        let implicit_scroll_view = shared_component(ScrollView::new(
            implicit_document,
            ScrollViewOptions {
                follow: Follow::End,
                primary: true,
                ..ScrollViewOptions::default()
            },
        ));
        let inner = TuiAltScreenInner {
            base,
            previous_screen: Vec::new(),
            last_document: Vec::new(),
            previous_screen_width: 0,
            previous_screen_height: 0,
            layout_root: None,
            current_layout: None,
            render_cache: LayoutRenderCache::new(),
            implicit_children,
            implicit_scroll_view: implicit_scroll_view.clone(),
            flashes: AltScreenFlashContainer::new(render_handle.clone()),
            alt_screen_active: false,
            image_protocol: None,
            kitty_image_cache: KittyImageCache::new(),
            saved_capabilities: None,
            selection_anchor: None,
            selection_focus: None,
            selection_granularity: SelectionGranularity::Character,
            selection_initial_range: None,
            last_click: None,
            selection_drag_pointer: None,
            selection_auto_scroll_direction: 0,
            selection_auto_scroll_next: None,
            selection_press_active: false,
            scrollbar_drag: None,
            scrollbar_hover: None,
            scroll_to_end_indicator_rect: None,
            active_search: None,
            pressed_url: None,
            selection_dragged: false,
            // `new WheelScrollAccelerator(options.wheelScrollLines ?? 1)`
            // (tui-alt-screen.ts:270); `Lines` is already floor/max(1) by
            // construction (`u64`).
            wheel_scroll: WheelScrollAccelerator::new_with_platform_acceleration(
                options
                    .wheel_scroll_lines
                    .unwrap_or(WheelScrollLines::Lines(1)),
            ),
            wheel_scroll_start: Instant::now(),
            mouse_enabled: options.mouse.unwrap_or(true),
            mouse_capture: None,
            mouse_press_target: None,
            mouse_press_point: None,
            mouse_press_moved: false,
            last_component_click: None,
            open_url: options.open_url,
            on_right_click_paste: options.on_right_click_paste,
            // `this.copyOnSelect = options.copyOnSelect ?? true`
            // (tui-alt-screen.ts:271).
            copy_on_select: options.copy_on_select.unwrap_or(true),
            copy_selection: options.copy_selection,
            search_match_style: options
                .search_match_style
                .unwrap_or_else(|| Arc::new(|text: &str| format!("\x1b[4m{text}\x1b[24m"))),
            search_current_match_style: options
                .search_current_match_style
                .unwrap_or_else(|| Arc::new(|text: &str| format!("\x1b[1;7m{text}\x1b[22;27m"))),
            search_navigation_button_style: options
                .search_navigation_button_style
                .unwrap_or_else(|| Arc::new(|text: &str, _hovered: bool| text.to_string())),
            scroll_to_end_indicator: options.scroll_to_end_indicator,
            win32: options.win32_override.unwrap_or(cfg!(windows)),
            term_program: options.term_program_override,
            render_handle,
            self_handle: Weak::new(),
            pending_ops: Arc::clone(&pending),
            next_overlay_id: Arc::clone(&next_overlay_id),
        };
        let inner = Arc::new(Mutex::new(inner));
        {
            let mut guard = lock_shared(&inner);
            guard.self_handle = Arc::downgrade(&inner);
        }
        TuiAltScreen {
            inner,
            terminal,
            schedule,
            pending,
            inbox: Arc::new(Mutex::new(VecDeque::new())),
            implicit_scroll_view,
            next_listener_id: Arc::new(AtomicU64::new(1)),
            next_overlay_id,
            size_cache,
        }
    }

    // --- lock helpers -----------------------------------------------------

    fn lock_inner(&self) -> MutexGuard<'_, TuiAltScreenInner> {
        lock_shared(&self.inner)
    }

    /// Run `op` against the inner state; queued when the lock is held
    /// (same re-entrancy contract as [`TuiMainScreen::run_or_queue`]).
    pub(crate) fn run_or_queue(&self, op: impl FnOnce(&mut TuiAltScreenInner) + Send + 'static) {
        match self.inner.try_lock() {
            Ok(mut inner) => {
                op(&mut inner);
                drop(inner);
                self.drain_pending_ops();
            }
            Err(_) => lock_shared(&self.pending).push(Box::new(op)),
        }
    }

    /// Read from the inner state; returns `None` on lock contention.
    pub(crate) fn try_read<R>(&self, read: impl FnOnce(&TuiAltScreenInner) -> R) -> Option<R> {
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

    /// Upstream `addChild`.
    pub fn add_child(&self, component: SharedComponent) {
        self.run_or_queue(move |inner| {
            inner.children.push(component.clone());
            lock_shared(&inner.implicit_children).push(component);
        });
    }

    /// Upstream `removeChild` (identity comparison).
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
            inner.render_cache.remove_component(&component);
            let mut mirror = lock_shared(&inner.implicit_children);
            if let Some(index) = mirror
                .iter()
                .position(|child| same_component(child, &component))
            {
                mirror.remove(index);
            }
        });
    }

    /// Upstream `clear`.
    pub fn clear(&self) {
        self.run_or_queue(|inner| {
            let removed: Vec<SharedComponent> = std::mem::take(&mut inner.children);
            for component in &removed {
                inner.render_cache.remove_component(component);
            }
            lock_shared(&inner.implicit_children).clear();
        });
    }

    // --- Rust additions: container list ops (mirror TuiMainScreen) ---------
    // These mirror the TuiMainScreen Rust-specific methods so a TuiHandle
    // proxy can forward them uniformly (T12-S5a showSelector region swap +
    // T32 switch_tui_mode child snapshot).

    /// Rust addition: insert a child at a specific position. Out-of-range
    /// indexes append. Mirrors [`TuiMainScreen::insert_child_at`].
    pub fn insert_child_at(&self, index: usize, component: SharedComponent) {
        self.run_or_queue(move |inner| {
            let index = index.min(inner.children.len());
            inner.children.insert(index, component.clone());
            lock_shared(&inner.implicit_children).insert(index, component);
        });
    }

    /// Rust addition: atomically swap `old` for `new`, preserving position.
    /// Mirrors [`TuiMainScreen::swap_child`].
    pub fn swap_child(&self, old: &SharedComponent, new: &SharedComponent) {
        let old = Arc::clone(old);
        let new = Arc::clone(new);
        self.run_or_queue(move |inner| {
            if let Some(index) = inner
                .children
                .iter()
                .position(|child| same_component(child, &old))
            {
                inner.children[index] = new.clone();
                inner.render_cache.remove_component(&old);
                lock_shared(&inner.implicit_children)[index] = new;
            } else if !inner
                .children
                .iter()
                .any(|child| same_component(child, &new))
            {
                inner.children.push(new.clone());
                lock_shared(&inner.implicit_children).push(new);
            }
        });
    }

    /// Rust addition: position of a child (identity comparison). `None` on
    /// lock contention or when not mounted.
    pub fn child_position(&self, component: &SharedComponent) -> Option<usize> {
        self.try_read(|inner| {
            inner
                .children
                .iter()
                .position(|child| same_component(child, component))
        })
        .flatten()
    }

    /// Rust addition: the number of top-level children. 0 on lock contention.
    pub fn children_len(&self) -> usize {
        self.try_read(|inner| inner.children.len()).unwrap_or(0)
    }

    /// Rust addition (T32 `switch_tui_mode`): snapshot the child list for
    /// re-mounting after a renderer swap. Empty on lock contention.
    pub fn children(&self) -> Vec<SharedComponent> {
        self.try_read(|inner| inner.children.clone())
            .unwrap_or_default()
    }

    // --- viewport API (tui-alt-screen.ts:185-210, 351-383) -----------------

    /// `get viewportTop` (tui-alt-screen.ts:185-187). 0 on lock contention.
    pub fn viewport_top(&self) -> usize {
        self.try_read(TuiAltScreenInner::viewport_top_inner)
            .unwrap_or(0)
    }

    /// `get isFollowingOutput` (tui-alt-screen.ts:189-191). `false` on lock
    /// contention.
    pub fn is_following_output(&self) -> bool {
        self.try_read(TuiAltScreenInner::is_following_output_inner)
            .unwrap_or(false)
    }

    /// `setWheelScrollLines` (tui-alt-screen.ts:291-293): set the lines moved
    /// per wheel event and reset the velocity state.
    pub fn set_wheel_scroll_lines(&self, lines: WheelScrollLines) {
        self.run_or_queue(move |inner| inner.wheel_scroll.set_lines(lines));
    }

    /// `getScreenLines` (tui-alt-screen.ts:316-318): the lines of the last
    /// rendered frame, one per terminal row, as written to the terminal.
    /// Empty on lock contention or before the first frame.
    pub fn get_screen_lines(&self) -> Vec<String> {
        self.try_read(|inner| inner.previous_screen.clone())
            .unwrap_or_default()
    }

    /// `setLayoutRoot` (tui-alt-screen.ts:193-198).
    pub fn set_layout_root(&self, root: Option<SharedComponent>) {
        self.run_or_queue(move |inner| {
            let unchanged = match (&inner.layout_root, &root) {
                (None, None) => true,
                (Some(current), Some(next)) => same_component(current, next),
                _ => false,
            };
            if unchanged {
                return;
            }
            inner.layout_root = root;
            inner.current_layout = None;
            // Renderer swap: the previous tree's lines are not reusable.
            inner.render_cache.invalidate();
            inner.request_render(false);
        });
    }

    /// `render` override (tui-alt-screen.ts:200-202): the layout root when
    /// set, else the child list. 0 lines on lock contention.
    pub fn render(&self, width: usize) -> Vec<String> {
        self.try_read(|inner| inner.render_document(width))
            .unwrap_or_default()
    }

    /// `getMountedRoots` (tui-alt-screen.ts:204-206).
    pub fn get_mounted_roots(&self) -> Vec<SharedComponent> {
        self.try_read(|inner| match &inner.layout_root {
            Some(root) => vec![root.clone()],
            None => inner.children.clone(),
        })
        .unwrap_or_default()
    }

    /// `getPrimaryScrollView` (tui-alt-screen.ts:208-210): the layout's
    /// primary scroll view, or the implicit one before the first frame (and
    /// on lock contention).
    pub fn get_primary_scroll_view(&self) -> SharedComponent {
        self.try_read(TuiAltScreenInner::get_primary_scroll_view)
            .unwrap_or_else(|| self.implicit_scroll_view.clone())
    }

    /// `scrollBy` (tui-alt-screen.ts:351-354); the unconsumed overscroll
    /// delta is dropped, like upstream.
    pub fn scroll_by(&self, lines: i64) {
        self.run_or_queue(move |inner| inner.scroll_by_inner(lines));
    }

    /// `scrollToTop` (tui-alt-screen.ts:356-359).
    pub fn scroll_to_top(&self) {
        self.run_or_queue(|inner| {
            let scroll_view = inner.get_primary_scroll_view();
            with_scroll_view(&scroll_view, ScrollView::scroll_to_start);
            inner.request_render(false);
        });
    }

    /// `scrollToBottom` (tui-alt-screen.ts:361-364).
    pub fn scroll_to_bottom(&self) {
        self.run_or_queue(|inner| {
            let scroll_view = inner.get_primary_scroll_view();
            with_scroll_view(&scroll_view, ScrollView::scroll_to_end);
            inner.request_render(false);
        });
    }

    /// `resetTextSelection()` (tui-alt-screen.ts:317-320 @ 83c9e2645,
    /// #10567): drop the selection AND the multi-click state before a
    /// transcript rebuild, so stale coordinates cannot highlight unrelated
    /// text after a session switch.
    pub fn reset_text_selection(&self) {
        self.run_or_queue(|inner| {
            inner.clear_text_selection();
            inner.last_click = None;
        });
    }

    /// `flash` (tui-alt-screen.ts:380-383): show a transient message in the
    /// alternate-screen flash stack. `None` uses the upstream default
    /// duration ([`DEFAULT_DURATION_MS`]).
    pub fn flash(&self, message: &str, duration_ms: Option<u64>) {
        let message = message.to_string();
        self.run_or_queue(move |inner| {
            inner
                .flashes
                .flash(message, duration_ms.unwrap_or(DEFAULT_DURATION_MS));
        });
    }

    // --- focus / overlay / listener API (same surface as TuiMainScreen) ----

    /// Upstream `setFocus` (tui.ts:368).
    pub fn set_focus(&self, component: Option<SharedComponent>) {
        self.run_or_queue(move |inner| inner.set_focus(component));
    }

    /// Never-blocking `setFocus` variant for callers that hold a
    /// component-container lock (see `TuiMainScreen::set_focus_nonblocking`
    /// for the ABBA rationale; same shape here for the fullscreen
    /// renderer).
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

    /// Upstream `getFocusedComponent` (tui.ts:414-416). `None` on lock
    /// contention.
    pub fn get_focused_component(&self) -> Option<SharedComponent> {
        self.try_read(|inner| inner.focused_component.clone())
            .flatten()
    }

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

    /// Upstream `hideOverlay` (tui.ts:591).
    pub fn hide_overlay(&self) {
        self.run_or_queue(|inner| inner.hide_overlay());
    }

    /// Upstream `hasOverlay` (tui.ts:607). `false` on lock contention.
    pub fn has_overlay(&self) -> bool {
        self.try_read(|inner| inner.has_overlay()).unwrap_or(false)
    }

    /// Upstream `get hasOverlayEntries` (tui.ts:358-360). `false` on lock
    /// contention.
    pub fn has_overlay_entries(&self) -> bool {
        self.try_read(|inner| inner.has_overlay_entries())
            .unwrap_or(false)
    }

    /// Upstream `addInputListener` (tui.ts:651). Returns an id for
    /// [`TuiAltScreen::remove_input_listener`].
    pub fn add_input_listener(&self, listener: TuiInputListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.run_or_queue(move |inner| inner.input_listeners.push((id, listener)));
        id
    }

    /// Upstream `removeInputListener` (tui.ts:658); by id.
    pub fn remove_input_listener(&self, id: u64) {
        self.run_or_queue(move |inner| inner.input_listeners.retain(|(lid, _)| *lid != id));
    }

    /// Global callback for the debug key (Shift+Ctrl+D) (upstream `onDebug`,
    /// tui.ts:305).
    pub fn set_on_debug(&self, on_debug: Option<Box<dyn FnMut() + Send>>) {
        self.run_or_queue(move |inner| inner.on_debug = on_debug);
    }

    /// Take the debug callback so `switch_tui_mode` can move it to the new
    /// renderer (interactive-mode.ts:798, 816). `None` on lock contention
    /// (same fallback discipline as [`TuiAltScreen::children`]).
    pub fn take_on_debug(&self) -> Option<Box<dyn FnMut() + Send>> {
        self.inner
            .try_lock()
            .ok()
            .and_then(|mut inner| inner.on_debug.take())
    }

    /// Upstream `onTerminalColorSchemeChange` (tui.ts:662).
    pub fn on_terminal_color_scheme_change(&self, listener: TerminalColorSchemeListener) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.run_or_queue(move |inner| inner.terminal_color_scheme_listeners.push((id, listener)));
        id
    }

    /// Remove a color scheme listener registered with
    /// [`TuiAltScreen::on_terminal_color_scheme_change`].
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

    /// Upstream `queryTerminalColors` (tui.ts:1470); the timeout is fired by
    /// [`TuiAltScreen::tick`].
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

    /// Upstream `get fullRedraws` (tui.ts:338). 0 on lock contention.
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

    /// Upstream `invalidate` override (tui.ts:686-689 via `getMountedRoots`):
    /// mounted roots plus overlays.
    pub fn invalidate(&self) {
        self.run_or_queue(TuiAltScreenInner::invalidate_mounted);
    }

    /// Apply the fullscreen scrollbar setting to the primary scroll view
    /// (interactive-mode.ts:1894-1896 @ 6129a353b). Rust addition for T32.
    pub fn set_fullscreen_scrollbar(&self, mode: ScrollbarMode) {
        let scroll_view = self.get_primary_scroll_view();
        with_scroll_view(&scroll_view, |sv| sv.set_scrollbar(mode));
    }

    /// `getCopyOnSelect` (tui-alt-screen.ts:284-286 @ 9841914, 4e4949299).
    /// `true` on lock contention (the default).
    pub fn get_copy_on_select(&self) -> bool {
        self.try_read(|inner| inner.copy_on_select).unwrap_or(true)
    }

    /// `setCopyOnSelect` (tui-alt-screen.ts:288-290): runtime toggle.
    pub fn set_copy_on_select(&self, enabled: bool) {
        self.run_or_queue(move |inner| inner.copy_on_select = enabled);
    }

    /// `hasActiveSelection` (tui-alt-screen.ts:293-295): whether the
    /// fullscreen viewport has a non-empty active text selection. `false`
    /// on lock contention.
    pub fn has_active_selection(&self) -> bool {
        self.try_read(|inner| inner.get_active_selection_text().is_some())
            .unwrap_or(false)
    }

    /// `copyActiveSelectionToClipboard` (tui-alt-screen.ts:298-302): copy
    /// the active selection through the configured clipboard path; `false`
    /// when there is nothing to copy. Uses `try_lock`: callers inside the
    /// inner-lock-held input dispatch must defer via the interactive-mode
    /// event drain (blocking here would self-deadlock the non-reentrant
    /// mutex; `false` models "nothing copied synchronously").
    pub fn copy_active_selection_to_clipboard(&self) -> bool {
        let Ok(mut inner) = self.inner.try_lock() else {
            return false;
        };
        inner.copy_active_selection_to_clipboard()
    }

    /// Access the terminal (upstream `public terminal`, tui.ts:296). Same
    /// lock-ordering rules as [`TuiMainScreen::with_terminal`].
    pub fn with_terminal<R>(&self, f: impl FnOnce(&mut dyn Terminal) -> R) -> R {
        f(&mut **lock_shared(&self.terminal))
    }

    /// Cloneable capability handle for timer-driven components (same as
    /// [`TuiMainScreen::render_handle`]).
    pub fn render_handle(&self) -> RenderHandle {
        let schedule = Arc::downgrade(&self.schedule);
        RenderHandle::new(move || {
            if let Some(schedule) = schedule.upgrade() {
                schedule_render(&schedule, false, Instant::now());
            }
        })
    }

    /// Terminal row count, cached for lock-free reads (see
    /// [`TuiMainScreen::terminal_rows`]).
    pub fn terminal_rows(&self) -> u16 {
        self.size_cache.rows.load(Ordering::Relaxed)
    }

    /// Runtime flip of the win32 flag for the right-click-paste test
    /// (upstream stubs `process.platform` mid-test,
    /// tui-alt-screen.test.ts:223-229).
    #[cfg(test)]
    pub(crate) fn set_win32_for_test(&self, win32: bool) {
        self.run_or_queue(move |inner| inner.win32 = win32);
    }

    // --- lifecycle and driving --------------------------------------------

    /// Upstream `start` (tui.ts:691-705 @ 4181f66) with the alt-screen
    /// `beforeTerminalStart` hook (tui-alt-screen.ts:212-250) orchestrated
    /// before `terminal.start` (the enter sequence must be written first —
    /// tui-alt-screen.test.ts:1051).
    pub fn start(&self) {
        let mut inner = self.lock_inner();
        inner.before_terminal_start();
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
    pub fn stop(&self, options: TuiStopOptions) {
        self.lock_inner().stop_internal(options);
    }

    /// Non-blocking [`TuiAltScreen::stop`] for the panic/signal recovery path
    /// (`recovery.rs`): returns `false` without restoring when the inner lock
    /// is held (e.g. the panicking thread holds it mid-render), so the caller
    /// can fall back to a fixed restore sequence instead of deadlocking.
    /// Mirrors [`TuiMainScreen::try_stop`]; poisoning recovers like
    /// [`lock_shared`].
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

    /// Enqueue a full [`TuiAltScreen::stop`] for the recovery fallback
    /// (`recovery.rs`), mirroring [`TuiMainScreen::queue_stop`]: the op runs
    /// on the next pending-op drain, writing the complete restore sequence
    /// and short-circuiting later renders.
    pub(crate) fn queue_stop(&self, options: TuiStopOptions) {
        lock_shared(&self.pending).push(Box::new(move |inner| inner.stop_internal(options)));
    }

    /// Upstream `requestRender(force)` (tui.ts:765-774 @ 4181f66); `force`
    /// resets the render state first (tui-alt-screen.ts:344-349).
    pub fn request_render(&self, force: bool) {
        if force {
            self.run_or_queue(TuiAltScreenInner::reset_render_state);
        }
        schedule_render(&self.schedule, force, Instant::now());
    }

    /// Upstream `renderNow` (tui.ts:757-763 @ 4181f66): render synchronously,
    /// bypassing the throttle.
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

    /// The next instant at which [`TuiAltScreen::tick`] has work to do: a
    /// pending render deadline, the earliest unsettled introspection query
    /// timeout, a terminal-side flush deadline, a flash expiry, the selection
    /// auto-scroll, or a scrollbar hide deadline. While stopped, a pending
    /// render is deferred until the restart and not reported here (same
    /// convention as [`TuiMainScreen::next_deadline`]).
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
        let flash_deadline = inner.flashes.next_deadline();
        let auto_scroll_deadline = inner.selection_auto_scroll_next;
        let scrollbar_deadline = inner.next_scrollbar_deadline();
        [
            render_deadline,
            query_deadline,
            terminal_deadline,
            flash_deadline,
            auto_scroll_deadline,
            scrollbar_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether unprocessed input events, queued mutations, a pending render
    /// or an expired deadline (query timeout / flash expiry / auto-scroll /
    /// scrollbar hide) exist. While stopped, a pending render is deferred and
    /// does not count (same convention as [`TuiMainScreen::has_pending_work`]).
    pub fn has_pending_work(&self) -> bool {
        if !lock_shared(&self.inbox).is_empty() || !lock_shared(&self.pending).is_empty() {
            return true;
        }
        let render_requested = lock_shared(&self.schedule).requested;
        let inner = self.lock_inner();
        if render_requested && !inner.stopped {
            return true;
        }
        let now = Instant::now();
        if inner.has_expired_query(now) {
            return true;
        }
        if inner
            .flashes
            .next_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            return true;
        }
        if inner
            .selection_auto_scroll_next
            .is_some_and(|deadline| now >= deadline)
        {
            return true;
        }
        inner.has_expired_scrollbar_deadline(now)
    }

    /// Drive the TUI: drain queued input events through the `handleInput`
    /// flow (viewport listener first), run queued mutations, then fire the
    /// expired deadlines and the render deadline (see
    /// [`TuiAltScreenInner::tick`]).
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
    /// then drive the TUI like [`TuiAltScreen::tick`]. Same wait strategy as
    /// [`TuiMainScreen::pump`].
    /// Take a dead-terminal I/O error observed by this screen's terminal or
    /// the process-global stdin reader.
    pub fn take_terminal_lost_error(&self) -> Option<String> {
        crate::terminal::take_terminal_lost_error()
            .or_else(|| lock_shared(&self.terminal).take_terminal_lost_error())
    }

    pub fn pump(&self, timeout: Option<Duration>) -> bool {
        let source = lock_shared(&self.terminal).event_source();
        let Some(source) = source else {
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

impl TuiAltScreenInner {
    /// `resetRenderState` (tui-alt-screen.ts:344-349), called by
    /// `request_render(true)` / `render_now(force)` / `before_terminal_start`.
    fn reset_render_state(&mut self) {
        self.previous_screen = Vec::new();
        self.previous_screen_width = 0;
        self.previous_screen_height = 0;
        self.current_layout = None;
    }

    /// `stop` (tui.ts:745-755 @ 4181f66) with the alt-screen
    /// `beforeTerminalStop` / `afterTerminalStop` hooks orchestrated by hand.
    fn stop_internal(&mut self, options: TuiStopOptions) {
        self.begin_stop();
        self.before_terminal_stop(options);
        self.end_stop();
        self.after_terminal_stop(options);
    }

    /// `beforeTerminalStart` (tui-alt-screen.ts:212-250): reset all
    /// interaction state, snapshot the image protocol (iTerm2 is demoted to
    /// no-images for the alt screen), pick the mouse sequence for
    /// multiplexers, and write the one-shot enter sequence BEFORE
    /// `terminal.start`.
    fn before_terminal_start(&mut self) {
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.stop_scrollbar_hover();
        self.stop_scrollbar_drag();
        self.flashes.dispose();
        self.alt_screen_active = true;
        // Restart: the terminal capability snapshot below may differ from
        // the previous session's generation.
        self.render_cache.invalidate();
        let capabilities = get_capabilities();
        self.image_protocol = capabilities.images;
        // `uploadedKittyImages.clear()` (tui-alt-screen.ts:365): the cache is
        // this instance's own, so the clear touches nothing else (it was a
        // process-global registry once, and every TUI start wiped every
        // other instance's uploads — KI-17).
        self.kitty_image_cache.clear();
        if capabilities.images == Some(ImageProtocol::ITerm2) {
            self.saved_capabilities = Some(capabilities);
            set_capabilities(TerminalCapabilities {
                images: None,
                ..capabilities
            });
            self.invalidate_mounted();
        }
        self.last_document = Vec::new();
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.last_click = None;
        self.pressed_url = None;
        self.selection_dragged = false;
        self.reset_render_state();
        // Multiplexers can lag when every pointer movement is forwarded.
        // Button-motion tracking preserves clicks, wheel events, selections,
        // and scrollbar dragging (tui-alt-screen.ts:237-238).
        let mouse_sequence = if is_multiplexer_env() {
            ENABLE_BUTTON_MOTION_MOUSE
        } else {
            ENABLE_ALL_MOTION_MOUSE
        };
        let mouse = if self.mouse_enabled {
            mouse_sequence
        } else {
            ""
        };
        self.terminal().write(&format!(
            "{ENTER_ALT_SCREEN}{DISABLE_AUTOWRAP}{mouse}\x1b[2J\x1b[H\x1b[?25l"
        ));
    }

    /// `beforeTerminalStop` (tui-alt-screen.ts:252-263): write the
    /// mouse-disable + autowrap-restore sequence (wrapped in synchronized
    /// output) BEFORE `terminal.stop`; the alt screen is exited in
    /// [`TuiAltScreenInner::after_terminal_stop`].
    fn before_terminal_stop(&mut self, _options: TuiStopOptions) {
        // `this.closeSearch()` (tui-alt-screen.ts:366 @ 9841914, 00121ed99).
        self.close_search();
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.stop_scrollbar_hover();
        self.stop_scrollbar_drag();
        self.flashes.dispose();
        if !self.alt_screen_active {
            return;
        }
        let delete_images = self.delete_kitty_images();
        let disable_mouse = if self.mouse_enabled {
            DISABLE_MOUSE
        } else {
            ""
        };
        self.terminal().write(&format!(
            "{BEGIN_SYNCHRONIZED_OUTPUT}{delete_images}{disable_mouse}{ENABLE_AUTOWRAP}{END_SYNCHRONIZED_OUTPUT}"
        ));
        // `uploadedKittyImages.clear()` (tui-alt-screen.ts:410); see the
        // note in `before_terminal_start`.
        self.kitty_image_cache.clear();
    }

    /// `afterTerminalStop` (tui-alt-screen.ts:265-288): with `preserve_screen`
    /// only exit the alt screen; otherwise reprint the whole document on the
    /// main screen (OSC 133 prefixes stripped, cursor markers removed, line
    /// resets applied, overlong lines truncated), then restore autowrap and
    /// the cursor. Restores the capabilities saved for iTerm2.
    fn after_terminal_stop(&mut self, options: TuiStopOptions) {
        if !self.alt_screen_active {
            return;
        }
        self.alt_screen_active = false;
        if options.preserve_screen {
            self.terminal().write(&format!(
                "{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
            ));
        } else {
            let width = usize::from(self.terminal().columns()).max(1);
            let document_lines: Vec<String> = self
                .render_document(width)
                .iter()
                .map(|line| strip_osc133_zone_prefix(line).to_string())
                .collect();
            let document_lines = self.resolve_fake_cursors(document_lines);
            let mut processed: Vec<String> = document_lines
                .iter()
                .map(|line| line.replace(CURSOR_MARKER, ""))
                .collect();
            TuiBase::apply_line_resets(&mut processed);
            self.last_document = processed
                .into_iter()
                .map(|line| {
                    if is_image_line(&line) || visible_width(&line) <= width {
                        line
                    } else {
                        slice_by_column(&line, 0, width, true)
                    }
                })
                .collect();
            let mut buffer =
                format!("{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}{DISABLE_AUTOWRAP}");
            for (row, line) in self.last_document.iter().enumerate() {
                if row > 0 {
                    buffer.push_str("\r\n");
                }
                buffer.push_str("\r\x1b[2K");
                buffer.push_str(line);
            }
            buffer.push_str(&format!(
                "\x1b[0m{ENABLE_AUTOWRAP}\r\n\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
            ));
            self.terminal().write(&buffer);
        }
        if let Some(saved) = self.saved_capabilities.take() {
            set_capabilities(saved);
        }
    }

    /// `deleteKittyImages` (tui-alt-screen.ts:290-292).
    fn delete_kitty_images(&self) -> String {
        if self.image_protocol == Some(ImageProtocol::Kitty) {
            delete_all_kitty_images()
        } else {
            String::new()
        }
    }

    /// `render` override body (tui-alt-screen.ts:200-202): the layout root
    /// when set, else the child list (`Container.render`).
    fn render_document(&self, width: usize) -> Vec<String> {
        if let Some(root) = &self.layout_root {
            return lock_component(root).render(width);
        }
        let mut lines = Vec::new();
        for child in &self.children {
            lines.extend(lock_component(child).render(width));
        }
        lines
    }

    /// `invalidate` override body (tui.ts:686-689 via `getMountedRoots`,
    /// tui-alt-screen.ts:204-206): the layout root (or the children) plus the
    /// overlay stack.
    fn invalidate_mounted(&mut self) {
        // Theme/transform/capability invalidation: every retained layout line
        // belongs to the previous generation (V19-06 FR-A R2).
        self.render_cache.invalidate();
        match &self.layout_root {
            Some(root) => lock_component(root).invalidate(),
            None => {
                for child in &self.children {
                    lock_component(child).invalidate();
                }
            }
        }
        for overlay in &self.overlay_stack {
            lock_component(&overlay.component).invalidate();
        }
    }

    /// `getPrimaryScrollView` (tui-alt-screen.ts:208-210).
    fn get_primary_scroll_view(&self) -> SharedComponent {
        self.current_layout
            .as_ref()
            .and_then(|layout| layout.primary_scroll_view.clone())
            .unwrap_or_else(|| self.implicit_scroll_view.clone())
    }

    fn viewport_top_inner(&self) -> usize {
        with_scroll_view(&self.get_primary_scroll_view(), ScrollView::scroll_top).unwrap_or(0)
    }

    fn is_following_output_inner(&self) -> bool {
        with_scroll_view(
            &self.get_primary_scroll_view(),
            ScrollView::is_following_end,
        )
        .unwrap_or(false)
    }

    /// `scrollBy` body (tui-alt-screen.ts:351-354).
    fn scroll_by_inner(&mut self, lines: i64) {
        let scroll_view = self.get_primary_scroll_view();
        with_scroll_view(&scroll_view, |view| {
            view.scroll_by(lines);
        });
        self.request_render(false);
    }

    /// `scrollToPrompt` (tui-alt-screen.ts:366-378): scan the primary scroll
    /// view's content lines for the next/previous OSC 133 prompt-start zone.
    fn scroll_to_prompt(&mut self, direction: i64) {
        let Some(content) = self.current_layout.as_ref().and_then(|layout| {
            let scroll_view = self.get_primary_scroll_view();
            get_scroll_view_box(layout, &scroll_view)
                .and_then(|layout_box| layout_box.scroll_content())
        }) else {
            return;
        };
        let scroll_view = self.get_primary_scroll_view();
        let Some(scroll_top) = with_scroll_view(&scroll_view, ScrollView::scroll_top) else {
            return;
        };
        // V19-06 FR-C R3: a transcript document answers from its OSC 133
        // prompt index (kept with the height index) instead of a row scan.
        if let ScrollContent::Virtual { document, .. } = &content {
            let prompts =
                with_transcript(document, |document| document.prompt_rows()).unwrap_or_default();
            let target = if direction >= 0 {
                prompts.iter().find(|row| **row > scroll_top)
            } else {
                prompts.iter().rev().find(|row| **row < scroll_top)
            };
            if let Some(&row) = target {
                with_scroll_view(&scroll_view, |view| view.scroll_to(row as i64));
                self.request_render(false);
            }
            return;
        }
        let mut row = scroll_top as i64 + direction;
        while row >= 0 && (row as usize) < content.len() {
            if let Some(line) = content.line(row as usize)
                && is_osc133_prompt_start(&line)
            {
                with_scroll_view(&scroll_view, |view| view.scroll_to(row));
                self.request_render(false);
                return;
            }
            row += direction;
        }
    }

    // --- transcript search (tui-alt-screen.ts:494-638 @ 9841914,
    //     00121ed99 / 7d399e7be / 2d4116333) ------------------------------

    /// Callback-side `run_or_queue`: search-component callbacks fire while
    /// the inner lock is held (input dispatch), so mutations queue into the
    /// shared pending list and drain at the end of the current input event
    /// ([`TuiAltScreen::tick`], same ordering as upstream's synchronous
    /// closure call — the op runs before the next render).
    fn queue_or_run(
        weak: &Weak<Mutex<TuiAltScreenInner>>,
        pending: &Arc<Mutex<Vec<PendingOp>>>,
        op: impl FnOnce(&mut TuiAltScreenInner) + Send + 'static,
    ) {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let mut op: Option<PendingOp> = Some(Box::new(op));
        let direct = match inner.try_lock() {
            Ok(mut guard) => {
                if let Some(op) = op.take() {
                    op(&mut guard);
                }
                drop(guard);
                op.is_none()
            }
            Err(_) => false,
        };
        if direct {
            drain_pending_into(&inner, pending);
        } else {
            if let Some(op) = op.take() {
                lock_shared(pending).push(op);
            }
        }
    }

    /// `toggleSearch` (tui-alt-screen.ts:495-520): open the search overlay
    /// anchored top-right at 40% width (min 32, margin 1), or close an
    /// active search.
    fn toggle_search(&mut self) {
        if self.active_search.is_some() {
            self.close_search();
            return;
        }
        let weak = self.self_handle.clone();
        let pending = Arc::clone(&self.pending_ops);
        let on_query_change: crate::alt_screen_search::SearchQueryChangeFn =
            Arc::new(move |query: &str| {
                let query = query.to_string();
                Self::queue_or_run(&weak, &pending, move |inner| {
                    inner.update_search_query(&query);
                });
            });
        let component = shared_component(AltScreenSearchComponent::new(
            on_query_change,
            Some(Arc::clone(&self.search_navigation_button_style)),
        ));
        let entry_id = self.next_overlay_id.fetch_add(1, Ordering::Relaxed);
        self.active_search = Some(ActiveSearch {
            component: component.clone(),
            index: AltScreenSearchIndex::new(),
            overlay_entry_id: entry_id,
            query: String::new(),
            matches: Arc::new(Vec::new()),
            selected_index: -1,
            selected_key: None,
            anchor_row: with_scroll_view(&self.get_primary_scroll_view(), ScrollView::scroll_top)
                .unwrap_or(0),
            selection_mode: SearchSelectionMode::Query,
        });
        self.show_overlay(
            entry_id,
            component,
            Some(OverlayOptions {
                anchor: Some(OverlayAnchor::TopRight),
                width: Some(SizeValue::Percent(40.0)),
                min_width: Some(32),
                margin: Some(OverlayMarginSpec::Uniform(1)),
                ..OverlayOptions::default()
            }),
        );
    }

    /// `closeSearch` (tui-alt-screen.ts:522-528).
    fn close_search(&mut self) {
        let Some(search) = self.active_search.take() else {
            return;
        };
        self.overlay_hide(search.overlay_entry_id);
        self.request_render(false);
    }

    /// `updateSearchQuery` (tui-alt-screen.ts:530-539): re-anchor on the
    /// current selection (or the current scroll position), then re-run the
    /// query-mode selection on the next refresh.
    fn update_search_query(&mut self, query: &str) {
        let anchor_row = match self.active_search.as_ref() {
            None => return,
            Some(search) if query == search.query => return,
            Some(search) => search
                .matches
                .get(search.selected_index.max(0) as usize)
                .and_then(|selected| selected.segments.first())
                .map(|segment| segment.row)
                .or_else(|| {
                    with_scroll_view(&self.get_primary_scroll_view(), ScrollView::scroll_top)
                })
                .unwrap_or(0),
        };
        let Some(search) = self.active_search.as_mut() else {
            return;
        };
        search.anchor_row = anchor_row;
        search.query = query.to_string();
        search.selection_mode = SearchSelectionMode::Query;
        let component = Arc::clone(&search.component);
        let mut guard = lock_component(&component);
        if let Some(component) = guard.as_search_component_mut() {
            component.set_result(-1, 0);
        }
        drop(guard);
        self.request_render(false);
    }

    /// `navigateSearch` (tui-alt-screen.ts:541-546).
    fn navigate_search(&mut self, direction: i64) {
        let Some(search) = self.active_search.as_mut() else {
            return;
        };
        if search.query.is_empty() {
            return;
        }
        search.selection_mode = if direction < 0 {
            SearchSelectionMode::Previous
        } else {
            SearchSelectionMode::Next
        };
        self.request_render(false);
    }

    /// `getSearchNavigationDirectionAt` (tui-alt-screen.ts:548-555).
    fn get_search_navigation_direction_at(&self, x: u32, y: u32) -> Option<i32> {
        let search = self.active_search.as_ref()?;
        let bounds = self.overlay_get_bounds(search.overlay_entry_id)?;
        if (x as isize) < bounds.col as isize
            || (x as isize) >= bounds.col as isize + bounds.width as isize
            || (y as isize) < bounds.row as isize
            || (y as isize) >= bounds.row as isize + bounds.height as isize
        {
            return None;
        }
        let component = lock_component(&search.component);
        let search_component = component.as_search_component()?;
        search_component.get_navigation_direction_at(
            (y as isize - bounds.row as isize) as i32,
            (x as isize - bounds.col as isize) as i32,
        )
    }

    /// `handleSearchMouseEvent` (tui-alt-screen.ts:558-569): hover tracking
    /// for the ↑/↓ buttons and press-activated navigation.
    fn handle_search_mouse_event(&mut self, event: &SgrMouseEvent) -> bool {
        let Some(search) = self.active_search.as_ref() else {
            return false;
        };
        let component = Arc::clone(&search.component);
        let direction = self.get_search_navigation_direction_at(event.x, event.y);
        let changed = {
            let mut guard = lock_component(&component);
            match guard.as_search_component_mut() {
                Some(component) => component.set_hovered_navigation_direction(direction),
                None => false,
            }
        };
        if changed {
            self.request_render(false);
        }
        if direction.is_none()
            || event.release
            || (event.button & 32) != 0
            || (event.button & 3) != 0
        {
            return false;
        }
        self.navigate_search(direction.expect("checked above") as i64);
        true
    }

    /// `refreshSearch` (tui-alt-screen.ts:570-638): re-run the index, apply
    /// the selection-mode state machine, and reveal the selection. Returns
    /// whether the scroll position changed (the caller re-renders the
    /// layout).
    fn refresh_search(&mut self, layout: &LayoutFrame) -> bool {
        let Some(search) = self.active_search.as_mut() else {
            return false;
        };
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view.clone());
        let content = get_scroll_view_box(layout, &scroll_view)
            .and_then(|layout_box| layout_box.scroll_content());
        // (upstream `!lines || !search.query.trim()` — both arms share the
        // same reset)
        let bail_no_query = |search: &mut ActiveSearch| {
            search.matches = Arc::new(Vec::new());
            search.selected_index = -1;
            search.selected_key = None;
            search.selection_mode = SearchSelectionMode::Retain;
            let component = Arc::clone(&search.component);
            let mut guard = lock_component(&component);
            if let Some(component) = guard.as_search_component_mut() {
                component.set_result(-1, 0);
            }
        };
        let Some(content) = content else {
            bail_no_query(search);
            return false;
        };
        if search.query.trim().is_empty() {
            bail_no_query(search);
            return false;
        }
        // V19-06 FR-C R2: a transcript document serves its lazy full-text
        // corpus (cached per content stamp); `Arc<[String]>` derefs to the
        // slice — no per-frame copy.
        let lines = content.to_lines();

        let should_reveal_selection = search.selection_mode != SearchSelectionMode::Retain;
        let query = search.query.clone();
        // `Arc<[String]>` derefs to the slice — no per-frame copy.
        let result = search.index.search(&lines, &query);
        let matches = Arc::clone(&result.matches);
        search.matches = Arc::clone(&matches);
        if !result.changed && search.selection_mode == SearchSelectionMode::Retain {
            return false;
        }

        let exact_index: i64 = if result.changed {
            match &search.selected_key {
                Some(key) => matches
                    .iter()
                    .position(|search_match| &get_alt_screen_search_match_key(search_match) == key)
                    .map(|index| index as i64)
                    .unwrap_or(-1),
                None => -1,
            }
        } else {
            search.selected_index
        };
        let mut selected_index: i64 = -1;
        if !matches.is_empty() {
            let last = matches.len() as i64 - 1;
            match search.selection_mode {
                SearchSelectionMode::Query => {
                    // Binary search for the first match at or after the
                    // anchor row (tui-alt-screen.ts:598-603).
                    let mut low: i64 = 0;
                    let mut high: i64 = matches.len() as i64;
                    while low < high {
                        let middle = low + (high - low) / 2;
                        let row = matches[middle as usize]
                            .segments
                            .first()
                            .map(|segment| segment.row as i64)
                            .unwrap_or(0);
                        if row < search.anchor_row as i64 {
                            low = middle + 1;
                        } else {
                            high = middle;
                        }
                    }
                    selected_index = if low < matches.len() as i64 { low } else { 0 };
                }
                SearchSelectionMode::Next => {
                    let base = if exact_index >= 0 {
                        exact_index
                    } else {
                        search.selected_index.min(last)
                    };
                    selected_index = if base < 0 {
                        0
                    } else {
                        (base + 1) % matches.len() as i64
                    };
                }
                SearchSelectionMode::Previous => {
                    let base = if exact_index >= 0 {
                        exact_index
                    } else {
                        search.selected_index.min(last)
                    };
                    selected_index = if base < 0 {
                        matches.len() as i64 - 1
                    } else {
                        (base - 1 + matches.len() as i64) % matches.len() as i64
                    };
                }
                SearchSelectionMode::Retain => {
                    selected_index = if exact_index >= 0 {
                        exact_index
                    } else {
                        search.selected_index.max(0).min(last)
                    };
                }
            }
        }

        search.selected_index = selected_index;
        search.selected_key = if selected_index >= 0 {
            matches
                .get(selected_index as usize)
                .map(get_alt_screen_search_match_key)
        } else {
            None
        };
        search.selection_mode = SearchSelectionMode::Retain;
        {
            let component = Arc::clone(&search.component);
            let mut guard = lock_component(&component);
            if let Some(component) = guard.as_search_component_mut() {
                component.set_result(selected_index, matches.len());
            }
        }
        if !should_reveal_selection {
            return false;
        }

        let selected = matches.get(selected_index.max(0) as usize);
        let (first_segment, last_segment) =
            match selected.map(|selected| (selected.segments.first(), selected.segments.last())) {
                Some((Some(first), Some(last))) => (first, last),
                _ => return false,
            };
        let viewport_height =
            with_scroll_view(&scroll_view, ScrollView::viewport_height).unwrap_or(0);
        let box_ = get_scroll_view_box(layout, &scroll_view);
        if box_.is_none() || viewport_height == 0 {
            return false;
        }
        let before = with_scroll_view(&scroll_view, ScrollView::scroll_top).unwrap_or(0) as i64;
        let visible_bottom = before + viewport_height as i64 - 1;
        let mut target = before;
        if (first_segment.row as i64) < before || (last_segment.row as i64) > visible_bottom {
            target = first_segment.row as i64 - (viewport_height as i64 / 3);
        }
        with_scroll_view(&scroll_view, |view| {
            view.scroll_to_with_options(
                target,
                ScrollViewScrollToOptions {
                    disable_follow: true,
                },
            )
        });
        let after = with_scroll_view(&scroll_view, ScrollView::scroll_top).unwrap_or(0) as i64;
        after != before
    }

    // --- input routing (tui-alt-screen.ts:385-460) -------------------------

    /// `handleInput` with the upstream first-position viewport listener
    /// emulated as a pre-dispatch step (see the header note).
    fn handle_input(&mut self, data: &str) {
        if self.consume_terminal_color_response(data) {
            return;
        }
        if self.consume_terminal_color_scheme_report(data) {
            return;
        }
        if let Some(result) = self.handle_viewport_input(data)
            && result.consume
        {
            return;
        }
        self.handle_input_dispatch(data);
    }

    /// `handleViewportInput` (tui-alt-screen.ts:385-460 @ 9841914): the
    /// first input listener — focus events, mouse (component dispatch /
    /// paste / scrollbar / selection), the mouse-sequence catch-all, and the
    /// eight `tui.altScreen.*` keybinding actions. Returns `Some(consume)`
    /// when the input is swallowed. Mouse dispatch and the overlay-input
    /// deferral (`2e4d23959`) are part of the V14-14 port of
    /// `71026970a`.
    fn handle_viewport_input(&mut self, data: &str) -> Option<TuiInputListenerResult> {
        let consume = || TuiInputListenerResult {
            consume: true,
            data: None,
        };

        if data == FOCUS_OUT {
            // `4a879dd75` (#7892): a lost focus clears the selection/gesture
            // state as before, but a re-render is only requested when a
            // non-empty active selection was actually cleared — an empty
            // selection must not wipe the screen state on every focus loss.
            let had_active_selection = self.selection_press_active;
            let had_non_empty_active_selection =
                had_active_selection && self.get_selection_bounds().is_some();
            self.selection_press_active = false;
            self.stop_selection_auto_scroll();
            self.stop_scrollbar_hover();
            if self.active_search.as_ref().is_some_and(|search| {
                let component = Arc::clone(&search.component);
                let mut guard = lock_component(&component);
                guard
                    .as_search_component_mut()
                    .is_some_and(|component| component.set_hovered_navigation_direction(None))
            }) {
                self.request_render(false);
            }
            self.stop_scrollbar_drag();
            self.pressed_url = None;
            self.selection_dragged = false;
            self.clear_component_mouse_gesture();
            self.last_component_click = None;
            if had_active_selection {
                self.selection_anchor = None;
                self.selection_focus = None;
                self.selection_granularity = SelectionGranularity::Character;
                self.selection_initial_range = None;
                if had_non_empty_active_selection {
                    self.request_render(false);
                }
            }
            self.last_click = None;
            return Some(consume());
        }
        if data == FOCUS_IN {
            return Some(consume());
        }

        if let Some(wheel_event) = parse_wheel_event(data) {
            // Wheel events reach components first (`71026970a`); the
            // viewport scroll only runs when no component consumed them and
            // no overlay holds focus (`2e4d23959`, FR-G).
            let now_ms = self.wheel_scroll_start.elapsed().as_secs_f64() * 1000.0;
            let lines = self.wheel_scroll.next(wheel_event.direction as i8, now_ms);
            // SGR mouse button codes use bit 3 (value 8) for the Alt modifier.
            let wheel_delta = i64::from(wheel_event.direction)
                * if wheel_event.button & 8 != 0 {
                    (lines * ALT_WHEEL_SCROLL_MULTIPLIER) as i64
                } else {
                    lines as i64
                };
            let event = self.create_mouse_event(
                TuiMouseEventType::Wheel,
                wheel_event.button,
                wheel_event.x,
                wheel_event.y,
                Some(wheel_delta),
                None,
            );
            let overlay = self.dispatch_mouse_to_overlay(&event);
            let result = overlay.result.clone().or_else(|| {
                if overlay.hit {
                    None
                } else {
                    self.dispatch_mouse_to_layout(&event)
                }
            });
            if let Some(result) = result {
                if self.apply_mouse_dispatch_result(&event, result) {
                    self.request_render(false);
                }
                return Some(consume());
            }
            // A focused fullscreen overlay does not block transcript wheel
            // scrolling (tui-alt-screen.ts:729, #10769); it only gets the
            // event when its dispatch consumed it above.
            self.route_wheel(wheel_event, wheel_delta);
            return Some(consume());
        }
        if let Some(mouse_event) = parse_sgr_mouse_event(data) {
            self.handle_mouse_event(mouse_event);
            return Some(consume());
        }
        if is_mouse_sequence(data) {
            return Some(consume());
        }

        let is_release = is_key_release(data);
        let keybindings = get_keybindings()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Search toggle runs before the overlay-input deferral
        // (tui-alt-screen.ts:704-707 @ 9841914, 00121ed99).
        if keybindings.matches(data, Keybinding::AltScreenSearch) {
            if !is_release {
                self.toggle_search();
            }
            return Some(consume());
        }
        // While the search overlay holds focus, its navigation/close keys are
        // consumed here and never reach the search input
        // (tui-alt-screen.ts:708-719).
        if self.search_overlay_is_focused() {
            if keybindings.matches(data, Keybinding::AltScreenSearchNext) {
                if !is_release {
                    self.navigate_search(1);
                }
                return Some(consume());
            }
            if keybindings.matches(data, Keybinding::AltScreenSearchPrevious) {
                if !is_release {
                    self.navigate_search(-1);
                }
                return Some(consume());
            }
            if keybindings.matches(data, Keybinding::AltScreenSearchClose) {
                if !is_release {
                    self.close_search();
                }
                return Some(consume());
            }
        }
        let is_viewport_key = keybindings.matches(data, Keybinding::AltScreenPageUp)
            || keybindings.matches(data, Keybinding::AltScreenPageDown)
            || keybindings.matches(data, Keybinding::AltScreenHalfPageUp)
            || keybindings.matches(data, Keybinding::AltScreenHalfPageDown);
        if is_viewport_key
            && self
                .base
                .focused_component
                .as_ref()
                .is_some_and(|component| lock_component(component).captures_viewport_input())
        {
            return None;
        }
        // The active-search overlay exception (tui-alt-screen.ts:644-645
        // second conjunct, V14-15): a focused search overlay still lets
        // wheel/page keys control the transcript.
        if self.should_defer_viewport_input_to_overlay() {
            return None;
        }
        let primary = self.get_primary_scroll_view();
        let viewport_height = with_scroll_view(&primary, ScrollView::viewport_height).unwrap_or(0);
        if keybindings.matches(data, Keybinding::AltScreenPageUp) {
            if !is_release {
                self.scroll_by_inner(
                    -(viewport_height.saturating_sub(PAGE_SCROLL_OVERLAP).max(1) as i64),
                );
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenPageDown) {
            if !is_release {
                self.scroll_by_inner(
                    viewport_height.saturating_sub(PAGE_SCROLL_OVERLAP).max(1) as i64
                );
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenHalfPageUp) {
            if !is_release {
                self.scroll_by_inner(-((viewport_height / 2).max(1) as i64));
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenHalfPageDown) {
            if !is_release {
                self.scroll_by_inner((viewport_height / 2).max(1) as i64);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenLineUp) {
            if !is_release {
                self.scroll_by_inner(-1);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenLineDown) {
            if !is_release {
                self.scroll_by_inner(1);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenPreviousPrompt) {
            if !is_release {
                self.scroll_to_prompt(-1);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenNextPrompt) {
            if !is_release {
                self.scroll_to_prompt(1);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenTop) {
            if !is_release {
                let scroll_view = self.get_primary_scroll_view();
                with_scroll_view(&scroll_view, ScrollView::scroll_to_start);
                self.request_render(false);
            }
            return Some(consume());
        }
        if keybindings.matches(data, Keybinding::AltScreenBottom) {
            if !is_release {
                let scroll_view = self.get_primary_scroll_view();
                with_scroll_view(&scroll_view, ScrollView::scroll_to_end);
                self.request_render(false);
            }
            return Some(consume());
        }
        None
    }

    // --- component mouse dispatch (tui-alt-screen.ts:642-939 @ 9841914,
    //     introduced by 71026970a) -----------------------------------------

    /// `shouldDeferViewportInputToOverlay` (tui-alt-screen.ts:644-645 @
    /// 9841914, 2e4d23959 + 00121ed99): while an overlay holds keyboard
    /// focus, viewport scrolling keys and unconsumed wheel events let the
    /// overlay handle the input instead — except the active search overlay,
    /// which only takes the keys it consumes above and lets wheel/page keys
    /// keep controlling the transcript (second conjunct).
    fn should_defer_viewport_input_to_overlay(&self) -> bool {
        self.base.is_overlay_focused() && !self.search_overlay_is_focused()
    }

    /// `this.activeSearch?.overlay?.isFocused() === true`
    /// (tui-alt-screen.ts:708, 645): the search overlay's component holds
    /// keyboard focus.
    fn search_overlay_is_focused(&self) -> bool {
        self.active_search.as_ref().is_some_and(|search| {
            self.focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, &search.component))
        })
    }

    /// `clearComponentMouseGesture` (tui-alt-screen.ts:647-653 @ 9841914):
    /// drop the component press/capture gesture state (focus loss, gesture
    /// end).
    fn clear_component_mouse_gesture(&mut self) {
        self.mouse_capture = None;
        self.mouse_press_target = None;
        self.mouse_press_point = None;
        self.mouse_press_moved = false;
    }

    /// `decodeMouseButton` (tui-alt-screen.ts:770-783 @ 9841914).
    fn decode_mouse_button(button: u32) -> TuiMouseButton {
        match button & 3 {
            0 => TuiMouseButton::Left,
            1 => TuiMouseButton::Middle,
            2 => TuiMouseButton::Right,
            _ => TuiMouseButton::None,
        }
    }

    /// `createMouseEvent` (tui-alt-screen.ts:785-806 @ 9841914): the raw SGR
    /// fields become a normalized event — screen == local coordinates at the
    /// top level, bounds clamped to at least one cell, modifiers from the
    /// SGR modifier bits, `button: "none"` for wheel events.
    fn create_mouse_event(
        &self,
        event_type: TuiMouseEventType,
        button: u32,
        x: u32,
        y: u32,
        wheel_delta: Option<i64>,
        click_count: Option<u32>,
    ) -> TuiMouseEvent {
        let rows = self.terminal().rows();
        let columns = self.terminal().columns();
        TuiMouseEvent {
            event_type,
            button: if event_type == TuiMouseEventType::Wheel {
                TuiMouseButton::None
            } else {
                Self::decode_mouse_button(button)
            },
            x: x as isize,
            y: y as isize,
            screen_x: x as isize,
            screen_y: y as isize,
            width: 1.max(usize::from(columns)) as isize,
            height: 1.max(usize::from(rows)) as isize,
            shift: button & 4 != 0,
            alt: button & 8 != 0,
            ctrl: button & 16 != 0,
            wheel_delta: wheel_delta.map(|delta| delta as isize),
            click_count,
        }
    }

    /// `dispatchMouseToOverlay` (tui.ts:824-848 @ 9841914): dispatch to the
    /// visually topmost rendered overlay under the pointer; a hit without a
    /// result suppresses the layout dispatch below it.
    fn dispatch_mouse_to_overlay(&self, event: &TuiMouseEvent) -> OverlayMouseDispatch {
        let layouts = self.base.rendered_overlay_layouts.borrow();
        for layout in layouts.iter().rev() {
            if event.screen_x < layout.col as isize
                || event.screen_x >= layout.col as isize + layout.width as isize
                || event.screen_y < layout.row as isize
                || event.screen_y >= layout.row as isize + layout.height as isize
            {
                continue;
            }
            let overlay_event = event.with_local(
                event.screen_x - layout.col as isize,
                event.screen_y - layout.row as isize,
                layout.width as isize,
                layout.height as isize,
            );
            let result =
                dispatch_mouse_event(&layout.component, &overlay_event).map(|mut result| {
                    // `result.focus ? { ...result, focusTarget:
                    // layout.entry.component } : result` — the overlay entry
                    // stays the keyboard focus owner for nested hits.
                    if result.focus {
                        result.focus_target = Some(Arc::clone(&layout.component));
                    }
                    result
                });
            return OverlayMouseDispatch { hit: true, result };
        }
        OverlayMouseDispatch {
            hit: false,
            result: None,
        }
    }

    /// `dispatchMouseToLayout` (tui-alt-screen.ts:808-827 @ 9841914):
    /// deepest-first walk over the layout boxes containing the point.
    /// Layout containers (stacks / scroll views) are skipped like upstream's
    /// `getLayoutNode && handleMouse === Container.prototype.handleMouse`
    /// check — rpi layout containers never override `handle_mouse`.
    fn dispatch_mouse_to_layout(&self, event: &TuiMouseEvent) -> Option<TuiMouseDispatchResult> {
        let layout = self.current_layout.as_ref()?;
        let mut visited: Vec<*const Mutex<Box<dyn Component>>> = Vec::new();
        let boxes = get_layout_boxes_at(layout, event.screen_x, event.screen_y);
        for layout_box in boxes {
            let pointer = Arc::as_ptr(&layout_box.component);
            if visited.contains(&pointer) {
                continue;
            }
            if lock_component(&layout_box.component)
                .layout_node()
                .is_some()
            {
                continue;
            }
            visited.push(pointer);
            let child_event = event.with_local(
                event.screen_x - layout_box.rect.x,
                event.screen_y - layout_box.rect.y,
                layout_box.rect.width as isize,
                layout_box.rect.height as isize,
            );
            if let Some(result) = dispatch_mouse_event(&layout_box.component, &child_event) {
                return Some(result);
            }
        }
        None
    }

    /// `applyMouseDispatchResult` (tui-alt-screen.ts:829-841 @ 9841914):
    /// move keyboard focus, record pointer capture, and decide whether a
    /// render is needed (`render ?? focusChanged || press/click/drag/wheel`).
    fn apply_mouse_dispatch_result(
        &mut self,
        event: &TuiMouseEvent,
        result: TuiMouseDispatchResult,
    ) -> bool {
        let focus_target = self.base.resolve_mouse_focus_target(
            result
                .focus_target
                .as_ref()
                .unwrap_or(&result.target.component),
        );
        let focus_changed = result.focus
            && !self
                .base
                .focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, &focus_target));
        if result.focus {
            self.base.set_focus(Some(focus_target));
        }
        if result.capture {
            self.mouse_capture = Some(result.target.clone());
        }
        result.render.unwrap_or(
            focus_changed
                || event.event_type == TuiMouseEventType::Press
                || event.event_type == TuiMouseEventType::Click
                || event.event_type == TuiMouseEventType::Drag
                || event.event_type == TuiMouseEventType::Wheel,
        )
    }

    /// `dispatchMouseToTarget` (tui-alt-screen.ts:843-847 @ 9841914):
    /// re-dispatch to a saved press/capture target with rebuilt local
    /// coordinates.
    fn dispatch_mouse_to_target(
        &self,
        event: &TuiMouseEvent,
        target: &TuiMouseDispatchTarget,
    ) -> Option<TuiMouseDispatchResult> {
        let retargeted = retarget_mouse_event(event, target);
        dispatch_mouse_event(&target.component, &retargeted)
    }

    /// `getComponentClickCount` (tui-alt-screen.ts:855-868 @ 9841914):
    /// consecutive clicks on the same component cell count up within
    /// [`DOUBLE_CLICK_INTERVAL`], cycling 1 → 2 → 3 → 1.
    fn get_component_click_count(
        &mut self,
        target: &TuiMouseDispatchTarget,
        x: u32,
        y: u32,
    ) -> u32 {
        let now = Instant::now();
        let count = match &self.last_component_click {
            Some(previous)
                if now.saturating_duration_since(previous.timestamp) <= DOUBLE_CLICK_INTERVAL
                    && same_component(&previous.component, &target.component)
                    && previous.x == x
                    && previous.y == y =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_component_click = Some(LastComponentClick {
            timestamp: now,
            count,
            component: Arc::clone(&target.component),
            x,
            y,
        });
        count
    }

    /// `clearTextSelection` (tui-alt-screen.ts:869-880 @ 9841914): drop all
    /// selection state (press consumed by a component, URL activation, …).
    fn clear_text_selection(&mut self) {
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.pressed_url = None;
        self.selection_dragged = false;
    }

    /// `handleMouseEvent` (tui-alt-screen.ts:870-909 @ 9841914): the SGR
    /// event state machine. Active component gestures (capture or press
    /// target) receive move/drag/release directly, with a click synthesized
    /// on a same-cell release; otherwise the event goes to the search
    /// overlay (V14-15), the topmost overlay, the layout, and finally the
    /// screen-level selection / right-click paste fallbacks.
    fn handle_mouse_event(&mut self, raw: SgrMouseEvent) {
        let is_motion = raw.button & 32 != 0;
        let event_type = if raw.release {
            TuiMouseEventType::Release
        } else if is_motion {
            if Self::decode_mouse_button(raw.button) == TuiMouseButton::None {
                TuiMouseEventType::Move
            } else {
                TuiMouseEventType::Drag
            }
        } else {
            TuiMouseEventType::Press
        };
        let event = self.create_mouse_event(event_type, raw.button, raw.x, raw.y, None, None);

        // `if (this.mouseCapture || this.mousePressTarget)` — an active
        // component gesture re-dispatches directly to its target.
        if let Some(target) = self
            .mouse_capture
            .clone()
            .or_else(|| self.mouse_press_target.clone())
        {
            if let Some((press_x, press_y)) = self.mouse_press_point
                && (raw.x != press_x || raw.y != press_y)
            {
                self.mouse_press_moved = true;
                self.last_component_click = None;
            }
            let mut render = false;
            if let Some(target_result) = self.dispatch_mouse_to_target(&event, &target) {
                render = self.apply_mouse_dispatch_result(&event, target_result);
            }
            if raw.release {
                let same_cell = !self.mouse_press_moved
                    && self
                        .mouse_press_point
                        .is_some_and(|(press_x, press_y)| press_x == raw.x && press_y == raw.y);
                if same_cell {
                    let click_count = self.get_component_click_count(&target, raw.x, raw.y);
                    let click_event = self.create_mouse_event(
                        TuiMouseEventType::Click,
                        raw.button,
                        raw.x,
                        raw.y,
                        None,
                        Some(click_count),
                    );
                    if let Some(click_result) = self.dispatch_mouse_to_target(&click_event, &target)
                    {
                        render =
                            self.apply_mouse_dispatch_result(&click_event, click_result) || render;
                    }
                }
                self.clear_component_mouse_gesture();
            }
            if render {
                self.request_render(false);
            }
            return;
        }

        // `handleSearchMouseEvent` (tui-alt-screen.ts:908 @ 9841914,
        // 00121ed99): hover tracking + button-press navigation.
        if self.handle_search_mouse_event(&raw) {
            return;
        }

        let overlay = self.dispatch_mouse_to_overlay(&event);
        if !overlay.hit {
            // `handleScrollToEndIndicatorMouseEvent` (tui-alt-screen.ts:913
            // @ 9841914, 79680533c).
            if self.handle_scroll_to_end_indicator_mouse_event(&raw) {
                return;
            }
            let handled = self.handle_scrollbar_mouse_event(raw);
            if self.scrollbar_drag.is_none() {
                self.update_scrollbar_hover(raw.x, raw.y);
            }
            if handled {
                return;
            }
        } else {
            self.stop_scrollbar_hover();
        }

        let result = overlay.result.or_else(|| {
            if overlay.hit {
                None
            } else {
                self.dispatch_mouse_to_layout(&event)
            }
        });
        if let Some(result) = result {
            let render = self.apply_mouse_dispatch_result(&event, result.clone());
            if event_type == TuiMouseEventType::Press {
                self.clear_text_selection();
                self.mouse_press_target = Some(result.target);
                self.mouse_press_point = Some((raw.x, raw.y));
                self.mouse_press_moved = false;
            }
            if render {
                self.request_render(false);
            }
            return;
        }

        if self.handle_right_click_paste(raw) {
            return;
        }
        self.handle_selection_mouse_event(raw);
    }

    /// `routeWheel` (tui-alt-screen.ts:985-996): deepest scroll view under
    /// the pointer first, chaining the unconsumed delta; the primary scroll
    /// view is the fallback. `overscroll: "contain"` stops the chain. The
    /// `delta` is the wheel line delta already computed by the accelerator
    /// (tui-alt-screen.ts:710).
    fn route_wheel(&mut self, event: WheelEvent, delta: i64) {
        let mut remaining = delta;
        let mut seen: Vec<*const Mutex<Box<dyn Component>>> = Vec::new();
        let scroll_views = self
            .current_layout
            .as_ref()
            .map(|layout| get_scroll_views_at(layout, event.x as isize, event.y as isize))
            .unwrap_or_default();
        for scroll_view in scroll_views {
            seen.push(Arc::as_ptr(&scroll_view));
            remaining = with_scroll_view(&scroll_view, |view| view.scroll_by(remaining))
                .unwrap_or(remaining);
            let overscroll = with_scroll_view(&scroll_view, ScrollView::overscroll);
            if remaining == 0 || overscroll == Some(Overscroll::Contain) {
                break;
            }
        }
        let primary = self.get_primary_scroll_view();
        if remaining != 0 && !seen.contains(&Arc::as_ptr(&primary)) {
            with_scroll_view(&primary, |view| {
                view.scroll_by(remaining);
            });
        }
        self.update_scrollbar_hover(event.x, event.y);
        self.request_render(false);
    }

    /// `handleRightClickPaste` (tui-alt-screen.ts:992-1010 @ 9841914):
    /// unmodified secondary-button press on Windows, except in terminals
    /// that paste on right click themselves — VS Code's integrated
    /// terminal (`374e56e55`, #8186) and Tabby (#12406: its default
    /// `terminal.rightClick: 'clipboard'` pastes too, so rpi's synthetic
    /// paste inserted the text twice). Clipboard paste is best-effort.
    /// `handleScrollToEndIndicatorMouseEvent` (tui-alt-screen.ts:1010-1017
    /// @ 9841914, 79680533c): a primary-button press (no motion bit) on the
    /// composited jump-to-end label scrolls to the bottom.
    fn handle_scroll_to_end_indicator_mouse_event(&mut self, event: &SgrMouseEvent) -> bool {
        let Some(rect) = self.scroll_to_end_indicator_rect else {
            return false;
        };
        if event.release || (event.button & 32) != 0 || (event.button & 3) != 0 {
            return false;
        }
        if event.y != rect.row || event.x < rect.column || event.x >= rect.column + rect.width {
            return false;
        }
        let scroll_view = self.get_primary_scroll_view();
        with_scroll_view(&scroll_view, ScrollView::scroll_to_end);
        self.request_render(false);
        true
    }

    fn handle_right_click_paste(&mut self, event: SgrMouseEvent) -> bool {
        if self.on_right_click_paste.is_none()
            || !self.win32
            || self.terminal_pastes_on_right_click()
            || event.release
            || event.button != 2
        {
            return false;
        }
        if let Some(callback) = &self.on_right_click_paste {
            callback();
        }
        true
    }

    /// `terminalPastesOnRightClick()` (tui-alt-screen.ts @ fb0fe823,
    /// #12406): terminals that forward the right-click to mouse-tracking
    /// apps AND paste the clipboard themselves — VS Code and Tabby — where
    /// rpi's synthetic paste would duplicate theirs.
    fn terminal_pastes_on_right_click(&self) -> bool {
        const RIGHT_CLICK_PASTING_TERMINALS: [&str; 2] = ["vscode", "tabby"];
        self.term_program_name()
            .is_some_and(|program| RIGHT_CLICK_PASTING_TERMINALS.contains(&program.as_str()))
    }

    fn term_program_name(&self) -> Option<String> {
        let term_program: Option<String> = match &self.term_program {
            Some(injected) => injected.clone(),
            None => std::env::var("TERM_PROGRAM").ok(),
        };
        term_program.map(|program| program.to_lowercase())
    }

    // --- scrollbar (tui-alt-screen.ts:1018-1108 @ 9841914) -------------

    /// `getScrollbarTargetAt` (tui-alt-screen.ts:1018-1037): the first
    /// (deepest) scroll view whose scrollbar TRACK covers the point.
    /// `include_hidden_auto` reveals a hidden `auto` track (the hover
    /// hit-test wakes it as the pointer enters, 457ae8c79).
    fn get_scrollbar_target_at(
        &self,
        x: isize,
        y: isize,
        include_hidden_auto: bool,
    ) -> Option<ScrollbarTarget> {
        if self.has_overlay() {
            return None;
        }
        let layout = self.current_layout.as_ref()?;
        for scroll_view in get_scroll_views_at(layout, x, y) {
            let geometry = get_scroll_view_box(layout, &scroll_view)
                .and_then(|box_| crate::layout::get_scrollbar_geometry(box_, include_hidden_auto));
            if let Some(geometry) = geometry
                && x == geometry.column
                && y >= geometry.track_top
                && y < geometry.track_top + geometry.track_height as isize
            {
                return Some(ScrollbarTarget {
                    scroll_view,
                    geometry,
                });
            }
        }
        None
    }

    /// `setScrollbarHover` (tui-alt-screen.ts:1039-1041).
    fn set_scrollbar_hover(&mut self, scroll_view: Option<SharedComponent>) {
        let unchanged = match (&self.scrollbar_hover, &scroll_view) {
            (None, None) => true,
            (Some(current), Some(next)) => same_component(current, next),
            _ => false,
        };
        if unchanged {
            return;
        }
        if let Some(previous) = self.scrollbar_hover.take() {
            with_scroll_view(&previous, |view| view.set_scrollbar_active(false));
        }
        self.scrollbar_hover = scroll_view;
        if let Some(current) = &self.scrollbar_hover {
            with_scroll_view(current, |view| view.set_scrollbar_active(true));
        }
    }

    /// `updateScrollbarHover` (tui-alt-screen.ts:1042-1048): hover hit-test
    /// with `includeHiddenAuto` so a pointer entering a hidden `auto` track
    /// reveals it.
    fn update_scrollbar_hover(&mut self, x: u32, y: u32) {
        let target = self
            .get_scrollbar_target_at(x as isize, y as isize, true)
            .map(|target| target.scroll_view);
        self.set_scrollbar_hover(target);
    }

    /// `stopScrollbarHover` (tui-alt-screen.ts:1050-1052).
    fn stop_scrollbar_hover(&mut self) {
        self.set_scrollbar_hover(None);
    }

    /// `scrollScrollbarToPointer` (tui-alt-screen.ts:1054-1061): map the
    /// pointer row back to a scroll offset, keeping the thumb's grab point
    /// under the pointer.
    fn scroll_scrollbar_to_pointer(
        scroll_view: &SharedComponent,
        geometry: &ScrollbarGeometry,
        pointer_y: u32,
        grab_offset: isize,
    ) {
        let max_thumb_offset = geometry.track_height - geometry.thumb_height;
        let thumb_offset = (pointer_y as isize - geometry.track_top - grab_offset)
            .clamp(0, max_thumb_offset as isize);
        let scroll_top = if max_thumb_offset == 0 {
            0
        } else {
            ((thumb_offset as f64 / max_thumb_offset as f64) * geometry.max_scroll_top as f64)
                .round() as i64
        };
        with_scroll_view(scroll_view, |view| view.scroll_to(scroll_top));
    }

    /// `handleScrollbarMouseEvent` (tui-alt-screen.ts:1062-1108 @ 9841914,
    /// 457ae8c79): thumb drag AND track clicks — a press off the thumb
    /// jumps the thumb center to the pointer (`grabOffset =
    /// floor(thumbHeight / 2)`) and continues dragging from there; a press
    /// on the thumb keeps the grab point under the pointer.
    fn handle_scrollbar_mouse_event(&mut self, event: SgrMouseEvent) -> bool {
        if let Some(drag) = self.scrollbar_drag.clone() {
            if event.release {
                self.stop_scrollbar_drag();
                return true;
            }
            let geometry = self.current_layout.as_ref().and_then(|layout| {
                get_scroll_view_box(layout, &drag.scroll_view)
                    .and_then(|box_| crate::layout::get_scrollbar_geometry(box_, false))
            });
            if let Some(geometry) = geometry {
                Self::scroll_scrollbar_to_pointer(
                    &drag.scroll_view,
                    &geometry,
                    event.y,
                    drag.grab_offset,
                );
            }
            return true;
        }

        if event.release || (event.button & 32) != 0 || (event.button & 3) != 0 {
            return false;
        }
        let Some(target) = self.get_scrollbar_target_at(event.x as isize, event.y as isize, false)
        else {
            return false;
        };
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.last_click = None;
        self.pressed_url = None;
        self.selection_dragged = false;
        self.set_scrollbar_hover(Some(target.scroll_view.clone()));
        let pointer_y = event.y as isize;
        let on_thumb = pointer_y >= target.geometry.thumb_top
            && pointer_y < target.geometry.thumb_top + target.geometry.thumb_height as isize;
        let grab_offset = if on_thumb {
            event.y as isize - target.geometry.thumb_top
        } else {
            (target.geometry.thumb_height / 2) as isize
        };
        if !on_thumb {
            Self::scroll_scrollbar_to_pointer(
                &target.scroll_view,
                &target.geometry,
                event.y,
                grab_offset,
            );
        }
        self.scrollbar_drag = Some(ScrollbarDrag {
            scroll_view: target.scroll_view,
            grab_offset,
        });
        true
    }

    /// `stopScrollbarDrag` (tui-alt-screen.ts:601-603).
    fn stop_scrollbar_drag(&mut self) {
        self.scrollbar_drag = None;
    }

    // --- selection (tui-alt-screen.ts:605-963) -----------------------------

    /// `getScrollSelectionPoint` (tui-alt-screen.ts:605-623): a selection
    /// point in scroll-view content coordinates, clamped to the visible rows
    /// and the box's column range.
    fn get_scroll_selection_point(
        &self,
        scroll_view: &SharedComponent,
        x: u32,
        y: u32,
    ) -> Option<SelectionPoint> {
        let layout = self.current_layout.as_ref()?;
        let layout_box = get_scroll_view_box(layout, scroll_view)?;
        if layout_box.rect.height == 0 || layout_box.clip.height == 0 {
            return None;
        }
        let visible_top = 0.max(layout_box.rect.y).max(layout_box.clip.y);
        let visible_bottom = (self.terminal().rows() as isize - 1)
            .min(layout_box.rect.y + layout_box.rect.height as isize - 1)
            .min(layout_box.clip.y + layout_box.clip.height as isize - 1);
        if visible_bottom < visible_top {
            return None;
        }
        let pointer_row = (y as isize).clamp(visible_top, visible_bottom);
        let max_content_row = layout_box
            .scroll_content()
            .map_or(1, |content| content.len())
            .saturating_sub(1);
        let scroll_top = with_scroll_view(scroll_view, ScrollView::scroll_top).unwrap_or(0);
        let row = (scroll_top as isize + pointer_row - layout_box.rect.y)
            .clamp(0, max_content_row as isize) as usize;
        let col =
            (x as isize - layout_box.rect.x).clamp(0, layout_box.rect.width as isize - 1) as usize;
        Some(SelectionPoint {
            row,
            col,
            scroll_view: Some(scroll_view.clone()),
            boundary: false,
        })
    }

    /// `getSelectionPoint` (tui-alt-screen.ts:625-634): scroll-view content
    /// coordinates when a scroll view is hit, else screen coordinates clamped
    /// to the terminal.
    fn get_selection_point(
        &self,
        event: SgrMouseEvent,
        scroll_view: Option<&SharedComponent>,
    ) -> SelectionPoint {
        if let Some(scroll_view) = scroll_view
            && let Some(point) = self.get_scroll_selection_point(scroll_view, event.x, event.y)
        {
            return point;
        }
        // Separate statements: each `terminal()` guard must drop before the
        // next acquisition (std::sync::Mutex is not reentrant).
        let rows = self.terminal().rows();
        let columns = self.terminal().columns();
        SelectionPoint {
            row: (event.y as usize).min(usize::from(rows).saturating_sub(1)),
            col: (event.x as usize).min(usize::from(columns).saturating_sub(1)),
            scroll_view: None,
            boundary: false,
        }
    }

    /// `getSelectionSourceLine` (tui-alt-screen.ts:636-642): the raw content
    /// line a selection point refers to.
    fn get_selection_source_line(&self, point: &SelectionPoint) -> String {
        if let (Some(scroll_view), Some(layout)) = (&point.scroll_view, &self.current_layout)
            && let Some(content) = get_scroll_view_box(layout, scroll_view)
                .and_then(|layout_box| layout_box.scroll_content())
        {
            return content.line(point.row).unwrap_or_default();
        }
        self.previous_screen
            .get(point.row)
            .cloned()
            .unwrap_or_default()
    }

    /// `getWordSelection` (tui-alt-screen.ts:1150-1185 @ 9841914,
    /// `1ac6128e6` #7746): the word segment covering the point's column,
    /// with `"/"`/`"-"` joiner segments gluing adjacent word-like segments
    /// into one range (paths and kebab-case tokens stay whole — fullscreen
    /// owns mouse selection and mirrors common terminal word-selection
    /// behavior). Joining is bidirectional: a joiner extends through any
    /// neighboring selectable segment whose far side is also a joiner.
    fn get_word_selection(&self, point: &SelectionPoint) -> Option<SelectionRange> {
        let line = strip_terminal_sequences(&self.get_selection_source_line(point));
        let segmenter = get_word_segmenter();
        // `TERMINAL_WORD_SELECTION_JOINERS` (tui-alt-screen.ts:81).
        let is_joiner = |segment: &str| TERMINAL_WORD_SELECTION_JOINERS.contains(&segment);
        // Segments with their text, column ranges, and the
        // selectable/joiner flags (tui-alt-screen.ts:1152-1160 @ 9841914).
        let mut word_segments: Vec<(&str, usize, usize, bool, bool)> = segmenter
            .segment(&line)
            .fold((Vec::new(), 0usize), |(mut acc, start), segment: &str| {
                let end = start + visible_width(segment);
                let joiner = is_joiner(segment);
                let selectable = segmenter.is_word_like(segment) || joiner;
                acc.push((segment, start, end, selectable, joiner));
                (acc, end)
            })
            .0;
        // D-093 refinement (calibrated against Node 24 / ICU 78):
        // `Intl.Segmenter` keeps Hiragana runs as one word-like segment,
        // while plain UAX #29 (`split_word_bounds`) breaks between every
        // Hiragana character. Merge adjacent all-Hiragana segments so the
        // double-click word selection over Japanese text matches upstream
        // (Katakana runs are already joined by UAX #29 WB13; the
        // Katakana/Hiragana and Hiragana/Han boundaries stay breaks, like
        // ICU).
        word_segments = merge_hiragana_runs(word_segments);
        let segments: Vec<(usize, usize, bool, bool)> = word_segments
            .iter()
            .map(|&(_, start, end, selectable, joiner)| (start, end, selectable, joiner))
            .collect();
        let clicked_segment_index = segments
            .iter()
            .position(|(start, end, _, _)| point.col >= *start && point.col < *end)?;

        // `canJoin` (tui-alt-screen.ts:1167-1169): both sides selectable and
        // at least one a joiner.
        let can_join = |left: &(usize, usize, bool, bool), right: &(usize, usize, bool, bool)| {
            left.2 && right.2 && (left.3 || right.3)
        };
        let mut selection_start = segments[clicked_segment_index].0;
        let mut selection_end = segments[clicked_segment_index].1;
        let mut index = clicked_segment_index;
        while index > 0 && can_join(&segments[index - 1], &segments[index]) {
            selection_start = segments[index - 1].0;
            index -= 1;
        }
        let mut index = clicked_segment_index;
        while index + 1 < segments.len() && can_join(&segments[index], &segments[index + 1]) {
            selection_end = segments[index + 1].1;
            index += 1;
        }
        Some(SelectionRange {
            start: point.with(selection_start, false),
            end: point.with(selection_end, true),
        })
    }

    /// `getLineSelection` (tui-alt-screen.ts:660-665).
    fn get_line_selection(&self, point: &SelectionPoint) -> SelectionRange {
        SelectionRange {
            start: point.with(0, false),
            end: point.with(visible_width(&self.get_selection_source_line(point)), true),
        }
    }

    /// `updateSelectionFocus` (tui-alt-screen.ts:667-685): character
    /// granularity tracks the pointer directly; word/line granularity expands
    /// both ends to whole segments around the initial range.
    fn update_selection_focus(&mut self, point: SelectionPoint) {
        if self.selection_granularity == SelectionGranularity::Character
            || self.selection_initial_range.is_none()
        {
            self.selection_focus = Some(point);
            return;
        }
        let range = if self.selection_granularity == SelectionGranularity::Word {
            self.get_word_selection(&point)
        } else {
            Some(self.get_line_selection(&point))
        };
        let Some(range) = range else { return };
        let Some(initial) = self.selection_initial_range.clone() else {
            return;
        };
        let target_before_initial = range.start.row < initial.start.row
            || (range.start.row == initial.start.row && range.start.col < initial.start.col);
        if target_before_initial {
            self.selection_anchor = Some(initial.end);
            self.selection_focus = Some(range.start);
        } else {
            self.selection_anchor = Some(initial.start);
            self.selection_focus = Some(range.end);
        }
    }

    /// `getClickCount` (tui-alt-screen.ts:687-711): multi-click detection —
    /// same word, same row, same scroll view, within
    /// [`DOUBLE_CLICK_INTERVAL`]; the count cycles 1 → 2 → 3 → 1 (`% 3`).
    fn get_click_count(&mut self, point: &SelectionPoint, word: Option<&SelectionRange>) -> u32 {
        let now = Instant::now();
        let count = match (word, &self.last_click) {
            (Some(word), Some(previous))
                if now.saturating_duration_since(previous.timestamp) <= DOUBLE_CLICK_INTERVAL
                    && previous.row == point.row
                    && same_optional_scroll_view(&previous.scroll_view, &point.scroll_view)
                    && previous.word_start == word.start.col
                    && previous.word_end == word.end.col =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = word.map(|word| ClickTarget {
            timestamp: now,
            count,
            row: point.row,
            scroll_view: point.scroll_view.clone(),
            word_start: word.start.col,
            word_end: word.end.col,
        });
        count
    }

    /// `updateSelectionAutoScroll` (tui-alt-screen.ts:713-739): a drag held at
    /// the anchor scroll view's top/bottom edge starts the auto-scroll
    /// "interval" (an explicit deadline here; see the header note).
    fn update_selection_auto_scroll(&mut self, event: SgrMouseEvent) {
        let Some(scroll_view) = self
            .selection_anchor
            .as_ref()
            .and_then(|anchor| anchor.scroll_view.clone())
        else {
            self.stop_selection_auto_scroll();
            return;
        };
        let geometry = self.current_layout.as_ref().and_then(|layout| {
            let layout_box = get_scroll_view_box(layout, &scroll_view)?;
            if layout_box.rect.height == 0 || layout_box.clip.height == 0 {
                return None;
            }
            let visible_top = 0.max(layout_box.rect.y).max(layout_box.clip.y);
            let visible_bottom = (self.terminal().rows() as isize - 1)
                .min(layout_box.rect.y + layout_box.rect.height as isize - 1)
                .min(layout_box.clip.y + layout_box.clip.height as isize - 1);
            Some((visible_top, visible_bottom))
        });
        let Some((visible_top, visible_bottom)) = geometry else {
            self.stop_selection_auto_scroll();
            return;
        };
        self.selection_drag_pointer = Some((event.x, event.y));
        self.selection_auto_scroll_direction = if (event.y as isize) <= visible_top {
            -1
        } else if (event.y as isize) >= visible_bottom {
            1
        } else {
            0
        };
        if self.selection_auto_scroll_direction == 0 {
            self.stop_selection_auto_scroll();
            return;
        }
        if self.selection_auto_scroll_next.is_some() {
            return;
        }
        self.selection_auto_scroll_next = Some(Instant::now() + AUTO_SCROLL_INTERVAL);
    }

    /// `autoScrollSelection` (tui-alt-screen.ts:741-757): one interval tick —
    /// scroll the anchor's scroll view by one line and extend the selection
    /// to the pointer row. Stops when the scroll consumes nothing.
    fn auto_scroll_selection(&mut self) {
        let (Some(scroll_view), Some(pointer), direction) = (
            self.selection_anchor
                .as_ref()
                .and_then(|anchor| anchor.scroll_view.clone()),
            self.selection_drag_pointer,
            self.selection_auto_scroll_direction,
        ) else {
            self.stop_selection_auto_scroll();
            return;
        };
        if direction == 0 {
            self.stop_selection_auto_scroll();
            return;
        }
        let remaining = with_scroll_view(&scroll_view, |view| view.scroll_by(i64::from(direction)))
            .unwrap_or(i64::from(direction));
        if remaining == i64::from(direction) {
            self.stop_selection_auto_scroll();
            return;
        }
        if let Some(point) = self.get_scroll_selection_point(&scroll_view, pointer.0, pointer.1) {
            self.update_selection_focus(point);
        }
        self.request_render(false);
    }

    /// `stopSelectionAutoScroll` (tui-alt-screen.ts:759-766).
    fn stop_selection_auto_scroll(&mut self) {
        self.selection_auto_scroll_next = None;
        self.selection_auto_scroll_direction = 0;
        self.selection_drag_pointer = None;
    }

    /// `handleSelectionMouseEvent` (tui-alt-screen.ts:1292-1362 @ 9841914):
    /// the primary button's press / drag-motion / release state machine.
    /// Orphan events (release or motion without an active press) are
    /// swallowed. Release accepts the SGR button code 3 (the generic
    /// "no button" release many terminals send, `83aed2ba5` #7963), and a
    /// press+release on the same cell without movement synthesizes a
    /// component click before the selection/copy fallbacks run
    /// (`71026970a`).
    fn handle_selection_mouse_event(&mut self, event: SgrMouseEvent) {
        let button = event.button & 3;
        if button != 0 && !(event.release && button == 3) {
            return;
        }
        let anchor_scroll_view = self
            .selection_anchor
            .as_ref()
            .and_then(|anchor| anchor.scroll_view.clone());
        let point = self.get_selection_point(event, anchor_scroll_view.as_ref());
        if event.release {
            if !self.selection_press_active {
                return;
            }
            self.selection_press_active = false;
            self.stop_selection_auto_scroll();
            let Some(anchor) = self.selection_anchor.clone() else {
                return;
            };
            self.update_selection_focus(point.clone());
            let is_click = !self.selection_dragged
                && same_optional_scroll_view(&anchor.scroll_view, &point.scroll_view)
                && anchor.row == point.row
                && anchor.col == point.col;
            let clicked_url = if is_click {
                self.pressed_url.clone()
            } else {
                None
            };
            self.pressed_url = None;
            if let (Some(url), Some(open_url)) = (clicked_url, self.open_url.clone()) {
                self.selection_anchor = None;
                self.selection_focus = None;
                open_url(&url);
                self.request_render(false);
                return;
            }
            if is_click {
                // Synthesized click (tui-alt-screen.ts:1324-1336 @ 9841914,
                // 71026970a): offer the click to the overlay/layout
                // component tree before the selection fallbacks run.
                let click_count = self
                    .last_click
                    .as_ref()
                    .map(|click| click.count)
                    .unwrap_or(1);
                let click_event = self.create_mouse_event(
                    TuiMouseEventType::Click,
                    event.button,
                    event.x,
                    event.y,
                    None,
                    Some(click_count),
                );
                let overlay = self.dispatch_mouse_to_overlay(&click_event);
                let result = overlay.result.or_else(|| {
                    if overlay.hit {
                        None
                    } else {
                        self.dispatch_mouse_to_layout(&click_event)
                    }
                });
                if let Some(result) = result {
                    let render = self.apply_mouse_dispatch_result(&click_event, result);
                    self.clear_text_selection();
                    if render {
                        self.request_render(false);
                    }
                    return;
                }
            }
            // `if (this.copyOnSelect) void this.copySelectionToClipboard();`
            // (tui-alt-screen.ts:1337 @ 9841914, 4e4949299): selections
            // only copy on release while copyOnSelect is enabled; with it
            // off the selection stays visible for the Ctrl+X fork.
            if self.copy_on_select {
                self.copy_selection_to_clipboard();
            }
            self.request_render(false);
            return;
        }
        if (event.button & 32) != 0 {
            if !self.selection_press_active || self.selection_anchor.is_none() {
                return;
            }
            self.selection_dragged = true;
            self.last_click = None;
            self.pressed_url = None;
            self.update_selection_focus(point);
            self.update_selection_auto_scroll(event);
            self.request_render(false);
            return;
        }
        self.stop_selection_auto_scroll();
        self.selection_press_active = true;
        let scroll_view = if !self.has_overlay() {
            self.current_layout.as_ref().and_then(|layout| {
                get_scroll_views_at(layout, event.x as isize, event.y as isize)
                    .into_iter()
                    .next()
            })
        } else {
            None
        };
        let anchor = self.get_selection_point(event, scroll_view.as_ref());
        let word = self.get_word_selection(&anchor);
        let click_count = self.get_click_count(&anchor, word.as_ref());
        let range = match click_count {
            2 => word,
            3 => Some(self.get_line_selection(&anchor)),
            _ => None,
        };
        self.selection_granularity = match (&range, click_count) {
            (Some(_), 2) => SelectionGranularity::Word,
            (Some(_), _) => SelectionGranularity::Line,
            (None, _) => SelectionGranularity::Character,
        };
        self.selection_initial_range = range.clone();
        self.selection_anchor = Some(
            range
                .as_ref()
                .map(|range| range.start.clone())
                .unwrap_or_else(|| anchor.clone()),
        );
        self.selection_focus = Some(
            range
                .map(|range| range.end)
                .unwrap_or_else(|| anchor.clone()),
        );
        self.selection_dragged = false;
        self.pressed_url = if self.selection_initial_range.is_some() {
            None
        } else {
            let row = (event.y as usize).min(usize::from(self.terminal().rows()).saturating_sub(1));
            let col =
                (event.x as usize).min(usize::from(self.terminal().columns()).saturating_sub(1));
            self.previous_screen
                .get(row)
                .and_then(|line| get_osc8_link_at_column(line, col))
        };
        self.request_render(false);
    }

    /// `getSelectionBounds` (tui-alt-screen.ts:835-850): the ordered
    /// (start, end) pair, or `None` for empty/cross-scroll-view selections.
    fn get_selection_bounds(&self) -> Option<SelectionRange> {
        let anchor = self.selection_anchor.as_ref()?;
        let focus = self.selection_focus.as_ref()?;
        if !same_optional_scroll_view(&anchor.scroll_view, &focus.scroll_view) {
            return None;
        }
        if anchor.row == focus.row && anchor.col == focus.col {
            return None;
        }
        let anchor_before_focus =
            anchor.row < focus.row || (anchor.row == focus.row && anchor.col < focus.col);
        if anchor_before_focus {
            Some(SelectionRange {
                start: anchor.clone(),
                end: focus.clone(),
            })
        } else {
            Some(SelectionRange {
                start: focus.clone(),
                end: anchor.clone(),
            })
        }
    }

    /// Screen-space selection used by the highlight/copy paths: rows and
    /// columns are `i64` because the scroll-view coordinate transform
    /// (tui-alt-screen.ts:932-943) can produce off-screen (negative) rows,
    /// which then simply match no screen row.
    fn screen_selection(
        &self,
        selection: &SelectionRange,
        layout: Option<&LayoutFrame>,
    ) -> Option<ScreenSelection> {
        let mut screen_selection = ScreenSelection {
            start_row: selection.start.row as i64,
            start_col: selection.start.col as i64,
            end_row: selection.end.row as i64,
            end_col: selection.end.col as i64,
            end_boundary: selection.end.boundary,
            min_row: 0,
            max_row: i64::MAX,
            min_column: 0,
            max_column: i64::MAX,
        };
        if let Some(scroll_view) = &selection.start.scroll_view {
            let layout_box = layout.and_then(|layout| get_scroll_view_box(layout, scroll_view))?;
            screen_selection.min_row = 0
                .max(layout_box.rect.y as i64)
                .max(layout_box.clip.y as i64);
            screen_selection.max_row = (layout_box.rect.y as i64 + layout_box.rect.height as i64
                - 1)
            .min(layout_box.clip.y as i64 + layout_box.clip.height as i64 - 1);
            screen_selection.min_column = 0
                .max(layout_box.rect.x as i64)
                .max(layout_box.clip.x as i64);
            screen_selection.max_column = (layout_box.rect.x as i64 + layout_box.rect.width as i64)
                .min(layout_box.clip.x as i64 + layout_box.clip.width as i64);
            let scroll_top = with_scroll_view(scroll_view, ScrollView::scroll_top).unwrap_or(0);
            screen_selection.start_row =
                layout_box.rect.y as i64 + selection.start.row as i64 - scroll_top as i64;
            screen_selection.start_col = layout_box.rect.x as i64 + selection.start.col as i64;
            screen_selection.end_row =
                layout_box.rect.y as i64 + selection.end.row as i64 - scroll_top as i64;
            screen_selection.end_col = layout_box.rect.x as i64 + selection.end.col as i64;
        }
        Some(screen_selection)
    }

    /// `getActiveSelectionText` (tui-alt-screen.ts:1413-1435 @ 9841914):
    /// the selected text, or `None` for an empty/absent selection. The
    /// highlight transform does not apply to the copy path (upstream reads
    /// rows/cols in source coordinates here).
    fn get_active_selection_text(&self) -> Option<String> {
        let selection = self.get_selection_bounds()?;
        // The scroll-content-lines source (tui-alt-screen.ts:1417-1422).
        // A transcript document materializes the selected rows on demand
        // (V19-06 FR-C R1): the copied text is the same source line the
        // full array would hold.
        let source: Option<ScrollContent> = match &selection.start.scroll_view {
            Some(scroll_view) => {
                let layout = self.current_layout.as_ref()?;
                let content = get_scroll_view_box(layout, scroll_view)
                    .and_then(|layout_box| layout_box.scroll_content())?;
                Some(content)
            }
            None => None,
        };
        let mut lines: Vec<String> = Vec::new();
        for row in selection.start.row..=selection.end.row {
            let line = match &source {
                Some(source) => source.line(row).unwrap_or_default(),
                None => self.previous_screen.get(row).cloned().unwrap_or_default(),
            };
            let columns = selection_columns(
                &line,
                row as i64,
                &ScreenSelection {
                    start_row: selection.start.row as i64,
                    start_col: selection.start.col as i64,
                    end_row: selection.end.row as i64,
                    end_col: selection.end.col as i64,
                    end_boundary: selection.end.boundary,
                    min_row: 0,
                    max_row: i64::MAX,
                    min_column: 0,
                    max_column: visible_width(&line) as i64,
                },
            );
            lines.push(
                strip_terminal_sequences(&slice_by_column(
                    &line,
                    columns.0,
                    columns.1.saturating_sub(columns.0),
                    true,
                ))
                .trim_end()
                .to_string(),
            );
        }
        let text = lines.join("\n");
        if text.is_empty() { None } else { Some(text) }
    }

    /// `copySelectionToClipboard` (tui-alt-screen.ts:1437-1440): the
    /// release-path copy (flash reflects the outcome).
    fn copy_selection_to_clipboard(&mut self) -> bool {
        let Some(text) = self.get_active_selection_text() else {
            return false;
        };
        self.copy_text_to_clipboard(&text)
    }

    /// `copyActiveSelectionToClipboard` (tui-alt-screen.ts:298-302).
    fn copy_active_selection_to_clipboard(&mut self) -> bool {
        let Some(text) = self.get_active_selection_text() else {
            return false;
        };
        self.copy_text_to_clipboard(&text)
    }

    /// `copyTextToClipboard` (tui-alt-screen.ts:1443-1456 @ 9841914,
    /// 4caa3c440): prefer an injected clipboard implementation (native
    /// clipboard + platform tools with a verified success path) when the
    /// host app provides one. A bare OSC 52 write can show "Copied!" while
    /// leaving the system clipboard untouched (e.g. macOS Terminal.app,
    /// tmux without OSC 52 clipboard passthrough), so the flash reflects
    /// the verified outcome of the injected hook; the default OSC 52 path
    /// keeps the historical unconditional success.
    fn copy_text_to_clipboard(&mut self, text: &str) -> bool {
        if let Some(copy_selection) = &self.copy_selection {
            let result = copy_selection(text);
            // #9618 (`60e7e76bd`): surface the chain's error message (or
            // the generic failure) with the longer error flash.
            let ok = result == CopySelectionOutcome::Copied;
            let (message, duration) = match &result {
                CopySelectionOutcome::Copied => ("Copied!", DEFAULT_DURATION_MS),
                CopySelectionOutcome::Error(message) => {
                    (message.as_str(), COPY_ERROR_FLASH_DURATION_MS)
                }
                CopySelectionOutcome::Failed => ("Copy failed", COPY_ERROR_FLASH_DURATION_MS),
            };
            self.flashes.flash(message, duration);
            return ok;
        }
        let payload = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        self.terminal().write(&format!("\x1b]52;c;{payload}\x07"));
        self.flashes.flash("Copied!", DEFAULT_DURATION_MS);
        true
    }

    /// `applySearchTextHighlight` (tui-alt-screen.ts:1458-1476 @ 9841914,
    /// 00121ed99): style every plain-text run of the slice, re-emitting
    /// inner SGR codes verbatim between runs.
    fn apply_search_text_highlight(&self, text: &str, current: bool) -> String {
        let style = if current {
            &self.search_current_match_style
        } else {
            &self.search_match_style
        };
        let mut result = String::new();
        let mut plain_start = 0;
        let mut index = 0;
        while index < text.len() {
            let Some(ansi) = extract_ansi_code(text, index) else {
                index += 1;
                continue;
            };
            if index > plain_start {
                result.push_str(&style(&text[plain_start..index]));
            }
            result.push_str(ansi.code);
            index += ansi.length;
            plain_start = index;
        }
        if plain_start < text.len() {
            result.push_str(&style(&text[plain_start..]));
        }
        result
    }

    /// `applySearchHighlights` (tui-alt-screen.ts:1478-1537 @ 9841914,
    /// 00121ed99 / 2d4116333): highlight only the matches intersecting the
    /// visible viewport — binary search to the first candidate, clamp each
    /// segment to the scroll-view box and scrollbar column, and restyle the
    /// plain runs of each hit slice (current match distinct from the rest).
    fn apply_search_highlights(&self, screen: Vec<String>, layout: &LayoutFrame) -> Vec<String> {
        let Some(search) = self.active_search.as_ref() else {
            return screen;
        };
        if search.selected_index < 0 || search.matches.is_empty() {
            return screen;
        }
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view.clone());
        let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
            return screen;
        };

        let scroll_top = with_scroll_view(&scroll_view, ScrollView::scroll_top).unwrap_or(0);
        let mut ranges_by_row: std::collections::HashMap<usize, Vec<SearchHighlightRange>> =
            std::collections::HashMap::new();
        let scrollbar_column = crate::layout::get_scrollbar_geometry(box_, false)
            .map(|geometry| geometry.column)
            .unwrap_or(isize::MAX);
        let min_row = box_.rect.y.max(box_.clip.y).max(0) as usize;
        let max_row = screen
            .len()
            .min((box_.rect.y + box_.rect.height as isize).max(0) as usize)
            .min((box_.clip.y + box_.clip.height as isize).max(0) as usize);
        let min_column = box_.rect.x.max(box_.clip.x).max(0) as usize;
        let terminal_columns = self.terminal().columns() as isize;
        let max_column = terminal_columns
            .min((box_.rect.x + box_.rect.width as isize).max(0))
            .min((box_.clip.x + box_.clip.width as isize).max(0))
            .min(scrollbar_column)
            .max(0) as usize;
        let min_content_row = scroll_top + min_row - box_.rect.y.max(0) as usize;
        let max_content_row = scroll_top + max_row - box_.rect.y.max(0) as usize - 1;

        let matches = &search.matches;
        let mut low = 0usize;
        let mut high = matches.len();
        while low < high {
            let middle = low + (high - low) / 2;
            let last_row = matches[middle]
                .segments
                .last()
                .map(|segment| segment.row)
                .unwrap_or(0);
            if last_row < min_content_row {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        for match_index in low..matches.len() {
            let search_match = &matches[match_index];
            let first_row = search_match
                .segments
                .first()
                .map(|segment| segment.row)
                .unwrap_or(0);
            if first_row > max_content_row {
                break;
            }
            for segment in &search_match.segments {
                let row = box_.rect.y + segment.row as isize - scroll_top as isize;
                if row < min_row as isize || row >= max_row as isize {
                    continue;
                }
                let start_col =
                    min_column.max((box_.rect.x + segment.start_col as isize).max(0) as usize);
                let end_col =
                    max_column.min((box_.rect.x + segment.end_col as isize).max(0) as usize);
                if end_col <= start_col {
                    continue;
                }
                ranges_by_row
                    .entry(row.max(0) as usize)
                    .or_default()
                    .push(SearchHighlightRange {
                        start_col,
                        end_col,
                        current: match_index as i64 == search.selected_index,
                    });
            }
        }

        let mut result = screen;
        for (row, mut ranges) in ranges_by_row {
            let Some(line) = result.get_mut(row) else {
                continue;
            };
            if is_image_line(line) {
                continue;
            }
            let line_width = visible_width(line);
            ranges.sort_by_key(|range| std::cmp::Reverse(range.start_col));
            for range in ranges {
                let start_col = range.start_col.min(line_width);
                let end_col = range.end_col.min(line_width);
                if end_col <= start_col {
                    continue;
                }
                let before = slice_by_column(line, 0, start_col, true);
                let highlighted = slice_by_column(line, start_col, end_col - start_col, true);
                let after = slice_by_column(line, end_col, line_width - end_col, true);
                *line = format!(
                    "{before}{}{after}",
                    self.apply_search_text_highlight(&highlighted, range.current)
                );
            }
        }
        result
    }

    /// `compositeScrollToEndIndicator` (tui-alt-screen.ts:1611-1648 @
    /// b4afdddf; 79680533c, #9842 8c7279378): center the jump-to-end label
    /// on the last row of a follow-end primary scroll view scrolled away
    /// from its end, independently of scrollbar visibility, and record its
    /// hit rectangle.
    fn composite_scroll_to_end_indicator(
        &mut self,
        screen: Vec<String>,
        layout: &LayoutFrame,
        width: usize,
    ) -> Vec<String> {
        self.scroll_to_end_indicator_rect = None;
        let Some(indicator) = self.scroll_to_end_indicator.clone() else {
            return screen;
        };
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view.clone());
        let follows_and_scrolled_away = with_scroll_view(&scroll_view, |view| {
            view.follows_end() && !view.is_following_end()
        });
        if !follows_and_scrolled_away.unwrap_or(false) {
            return screen;
        }
        let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
            return screen;
        };
        let clip = &box_.clip;
        if clip.width == 0 || clip.height == 0 {
            return screen;
        }
        let row = clip.y + clip.height as isize - 1;
        if row < 0 || row as usize >= screen.len() {
            return screen;
        }
        if is_image_line(&screen[row as usize]) {
            return screen;
        }
        let scrollbar_column = crate::layout::get_scrollbar_geometry(box_, false)
            .map(|geometry| geometry.column)
            .unwrap_or(clip.x + clip.width as isize);
        // #9842 (8c7279378, tui-alt-screen.ts:1630-1641 @ b4afdddf): center
        // the label on the clip independently of scrollbar visibility, then
        // clip drawing/click bounds before the scrollbar column.
        let label = truncate_to_width(&indicator(), clip.width, "", false);
        let label_width = visible_width(&label) as isize;
        let column = clip.x + (clip.width as isize - label_width) / 2;
        let available_width = (scrollbar_column - column).max(0) as usize;
        let text = truncate_to_width(&label, available_width, "", false);
        let text_width = visible_width(&text);
        if text_width == 0 {
            return screen;
        }
        let mut result = screen;
        let composited = composite_tui_line(
            &result[row as usize],
            &text,
            column as i32,
            text_width as i32,
            width as i32,
        );
        result[row as usize] = composited;
        self.scroll_to_end_indicator_rect = Some(ScrollToEndIndicatorRect {
            row: row.max(0) as u32,
            column: column.max(0) as u32,
            width: text_width as u32,
        });
        result
    }

    /// `applySelectionHighlight` (tui-alt-screen.ts:899-914): wrap the
    /// selected text in reverse video, re-applying `\x1b[7m` after every SGR
    /// sequence inside the selection (resets would otherwise cancel it).
    fn apply_selection_highlight(text: &str) -> String {
        let mut result = String::from("\x1b[7m");
        let mut index = 0;
        while index < text.len() {
            let Some(ansi) = extract_ansi_code(text, index) else {
                // Whole characters instead of UTF-16 code units (JS iterates
                // code units; astral chars come out whole either way).
                let ch = text[index..].chars().next().unwrap_or('\u{fffd}');
                result.push(ch);
                index += ch.len_utf8();
                continue;
            };
            result.push_str(ansi.code);
            if ansi.code.ends_with('m') {
                result.push_str("\x1b[7m");
            }
            index += ansi.length;
        }
        format!("{result}\x1b[27m")
    }

    /// `applySelection` (tui-alt-screen.ts:916-963): paint the active
    /// selection onto the rendered screen (scroll-view selections are
    /// transformed into screen coordinates first).
    fn apply_selection(&self, screen: Vec<String>, layout: Option<&LayoutFrame>) -> Vec<String> {
        let Some(selection) = self.get_selection_bounds() else {
            return screen;
        };
        let Some(screen_selection) = self.screen_selection(&selection, layout) else {
            return screen;
        };
        let max_row = (screen.len() as i64 - 1).min(screen_selection.max_row);
        let max_column = (i64::from(self.terminal().columns())).min(screen_selection.max_column);
        screen
            .into_iter()
            .enumerate()
            .map(|(row, line)| {
                let row = row as i64;
                if row < screen_selection.min_row
                    || row > max_row
                    || row < screen_selection.start_row
                    || row > screen_selection.end_row
                    || is_image_line(&line)
                {
                    return line;
                }
                let line_width = visible_width(&line);
                let columns = selection_columns(
                    &line,
                    row,
                    &ScreenSelection {
                        min_column: screen_selection.min_column,
                        max_column,
                        ..screen_selection
                    },
                );
                if columns.1 <= columns.0 {
                    return line;
                }
                let before = slice_by_column(&line, 0, columns.0, true);
                let selected = slice_by_column(&line, columns.0, columns.1 - columns.0, true);
                let after =
                    slice_by_column(&line, columns.1, line_width.saturating_sub(columns.1), true);
                format!(
                    "{before}{}{after}",
                    Self::apply_selection_highlight(&selected)
                )
            })
            .collect()
    }

    // --- flash compositing (tui-alt-screen.ts:969-981) ----------------------

    /// `compositeFlashes` (tui-alt-screen.ts:969-981): right-align the flash
    /// stack over the top rows of the screen.
    fn composite_flashes(&self, screen: Vec<String>, width: usize, height: usize) -> Vec<String> {
        let flash_lines = self.flashes.render(width);
        let flash_lines = if flash_lines.len() > height {
            flash_lines[flash_lines.len() - height..].to_vec()
        } else {
            flash_lines
        };
        if flash_lines.is_empty() {
            return screen;
        }
        let mut result = screen;
        while result.len() < height {
            result.push(String::new());
        }
        for (row, line) in flash_lines.iter().enumerate() {
            let flash_width = visible_width(line);
            if flash_width == 0 {
                continue;
            }
            result[row] = composite_tui_line(
                &result[row],
                line,
                (width - flash_width) as i32,
                flash_width as i32,
                width as i32,
            );
        }
        result
    }

    // --- scroll-view timer helpers (explicit-deadline model) ----------------

    /// All scroll views in the current layout (dedup by identity).
    fn layout_scroll_views(&self) -> Vec<SharedComponent> {
        fn collect(layout_box: &LayoutBox, out: &mut Vec<SharedComponent>) {
            if let Some(scroll_view) = &layout_box.scroll_view
                && !out
                    .iter()
                    .any(|existing| same_component(existing, scroll_view))
            {
                out.push(scroll_view.clone());
            }
            for child in &layout_box.children {
                collect(child, out);
            }
        }
        let mut views = Vec::new();
        if let Some(layout) = &self.current_layout {
            collect(&layout.root, &mut views);
        }
        views
    }

    /// Earliest scrollbar hide deadline across the layout's scroll views.
    fn next_scrollbar_deadline(&self) -> Option<Instant> {
        self.layout_scroll_views()
            .iter()
            .filter_map(|view| with_scroll_view(view, ScrollView::scrollbar_hide_deadline))
            .flatten()
            .min()
    }

    /// Whether any scrollbar hide deadline has expired by `now`.
    fn has_expired_scrollbar_deadline(&self, now: Instant) -> bool {
        self.layout_scroll_views()
            .iter()
            .filter_map(|view| with_scroll_view(view, ScrollView::scrollbar_hide_deadline))
            .flatten()
            .any(|deadline| now >= deadline)
    }

    /// Drive the transient-scrollbar timers of every layout scroll view
    /// (upstream's per-view `scrollbarHideTimer`).
    fn tick_scroll_views(&self, now: Instant) {
        for view in self.layout_scroll_views() {
            with_scroll_view(&view, |scroll_view| scroll_view.tick(now));
        }
    }

    // --- render (tui-alt-screen.ts:983-1046) --------------------------------

    /// `doRender` (tui-alt-screen.ts:983-1046): layout-frame render → OSC 133
    /// strip → overlay composite → height clamp → selection highlight → flash
    /// composite → cursor extraction → line resets + width clamp →
    /// full-redraw / image-redraw decision (Kitty placement-only reuse) →
    /// per-row differential write wrapped in synchronized output.
    fn do_render(&mut self) {
        if self.stopped || !self.alt_screen_active {
            return;
        }
        let _frame_probe = crate::benchmark::FrameProbe::new("fullscreen");
        crate::benchmark::note_backpressure(self.schedule_stats());
        let width = usize::from(self.terminal().columns()).max(1);
        let height = usize::from(self.terminal().rows()).max(1);
        // Refresh the lock-free size cache (same role as TuiMainScreen).
        self.size_cache
            .rows
            .store(self.terminal().rows(), Ordering::Relaxed);
        self.size_cache
            .columns
            .store(self.terminal().columns(), Ordering::Relaxed);
        let root = self
            .layout_root
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view.clone());
        let mut next_layout = render_layout_frame_cached(
            &root,
            width,
            height,
            self.render_handle.clone(),
            &mut self.render_cache,
        );
        // `refreshSearch` (tui-alt-screen.ts:1652-1654 @ 9841914): a
        // selection reveal scrolls the view — re-render the layout so the
        // highlight and indicator composite against the scrolled frame.
        if self.refresh_search(&next_layout) {
            next_layout = render_layout_frame_cached(
                &root,
                width,
                height,
                self.render_handle.clone(),
                &mut self.render_cache,
            );
        }
        crate::benchmark::mark_layout();
        let screen: Vec<String> = next_layout
            .lines
            .iter()
            .map(|line| strip_osc133_zone_prefix(line).to_string())
            .collect();
        // Resolve fake cursors before highlighting and compositing, which only
        // track SGR codes (tui-alt-screen.ts:1699-1700).
        let mut screen = self.resolve_fake_cursors(screen);
        screen = self.apply_search_highlights(screen, &next_layout);
        screen = self.composite_scroll_to_end_indicator(screen, &next_layout, width);
        screen = self.composite_overlays(&screen, width as i32, height as i32);
        if screen.len() > height {
            screen.drain(..screen.len() - height);
        }
        screen = self.apply_selection(screen, Some(&next_layout));
        screen = self.composite_flashes(screen, width, height);

        let cursor_pos = TuiBase::extract_cursor_position(&mut screen, height as i32);
        TuiBase::apply_line_resets(&mut screen);
        for line in &mut screen {
            if !is_image_line(line) && visible_width(line) > width {
                *line = slice_by_column(line, 0, width, true);
            }
        }

        let full_redraw = self.previous_screen.is_empty()
            || self.previous_screen_width != width
            || self.previous_screen_height != height;
        // `changedRows` (tui-alt-screen.ts:1703 @ 672000c80, #10319): a row is
        // changed when its rendered line differs from the previous frame.
        let changed_rows: Vec<bool> = screen
            .iter()
            .enumerate()
            .map(|(row, line)| Some(line) != self.previous_screen.get(row))
            .collect();
        let image_anchors_need_redraw = screen.iter().enumerate().any(|(row, line)| {
            changed_rows.get(row).copied().unwrap_or(false)
                && (is_image_line(line)
                    || is_image_line(self.previous_screen.get(row).map_or("", String::as_str)))
        });
        // WezTerm erases intersecting Kitty image cells when a later write
        // touches a covered row; redraw even when no image anchor itself
        // changed (`imageCellsNeedRedraw`, tui-alt-screen.ts:1708-1720).
        let is_wezterm = is_wezterm_env();
        let image_cells_need_redraw = !image_anchors_need_redraw
            && is_wezterm
            && self.image_protocol == Some(ImageProtocol::Kitty)
            && changed_rows.iter().any(|changed| *changed)
            && screen.iter().enumerate().any(|(row, line)| {
                let Some(placement_rows) = get_kitty_image_placement_rows(line) else {
                    return false;
                };
                (row..row + placement_rows as usize)
                    .any(|covered_row| changed_rows.get(covered_row).copied().unwrap_or(false))
            });
        let images_need_redraw = image_anchors_need_redraw || image_cells_need_redraw;
        let redraw_images = full_redraw || images_need_redraw;
        let had_uploaded_kitty_images = !self.kitty_image_cache.is_empty();
        let prepared = if redraw_images && self.image_protocol == Some(ImageProtocol::Kitty) {
            Some(prepare_kitty_screen(&mut self.kitty_image_cache, &screen))
        } else {
            None
        };
        let out_lines: &[String] = match &prepared {
            Some(prepared) => &prepared.screen,
            None => &screen,
        };

        crate::benchmark::mark_paint();
        let mut buffer = String::from(BEGIN_SYNCHRONIZED_OUTPUT);
        if full_redraw {
            self.full_redraw_count += 1;
            if self.image_protocol == Some(ImageProtocol::Kitty) && had_uploaded_kitty_images {
                // #12010 (tui-alt-screen.ts @ fb0fe823): Kitty frees image
                // data without placements on ED 2, which would break
                // placement-only reuse — fullscreen images disappeared after
                // a resize. Every row is cleared with EL below, so keep the
                // uploads and skip the screen clear.
                buffer.push_str(&delete_all_kitty_placements());
            } else {
                buffer.push_str(&self.delete_kitty_images());
                buffer.push_str("\x1b[2J");
            }
        } else if images_need_redraw {
            match self.image_protocol {
                Some(ImageProtocol::ITerm2) => buffer.push_str("\x1b[2J"),
                Some(ImageProtocol::Kitty) => buffer.push_str(&delete_all_kitty_placements()),
                None => {}
            }
        }
        if let Some(prepared) = &prepared {
            buffer.push_str(&prepared.evicted_image_deletion);
        }

        // WezTerm erases intersecting Kitty image cells when a later row
        // write touches a covered row (`803f0e906`, #9169). Draw image
        // placements after every clear and text write so nothing later
        // intersects them (`drawKittyImagesLast`, tui-alt-screen.ts:1746-1762
        // @ 672000c80, #10319); preserve the existing interleaved output for
        // text-only frames and every other terminal.
        let draw_kitty_images_last = redraw_images
            && self.image_protocol == Some(ImageProtocol::Kitty)
            && screen.iter().any(|line| is_image_line(line))
            && is_wezterm;
        if draw_kitty_images_last {
            for row in 0..height {
                if !full_redraw
                    && !images_need_redraw
                    && screen.get(row) == self.previous_screen.get(row)
                {
                    continue;
                }
                buffer.push_str(&format!("\x1b[{};1H\x1b[2K", row + 1));
            }
            for row in 0..height {
                if !full_redraw
                    && !images_need_redraw
                    && screen.get(row) == self.previous_screen.get(row)
                {
                    continue;
                }
                if out_lines.get(row).is_some_and(|line| is_image_line(line)) {
                    continue;
                }
                buffer.push_str(&format!("\x1b[{};1H", row + 1));
                if let Some(line) = out_lines.get(row) {
                    buffer.push_str(line);
                }
            }
            for row in 0..height {
                if !full_redraw
                    && !images_need_redraw
                    && screen.get(row) == self.previous_screen.get(row)
                {
                    continue;
                }
                if !out_lines.get(row).is_some_and(|line| is_image_line(line)) {
                    continue;
                }
                buffer.push_str(&format!("\x1b[{};1H", row + 1));
                if let Some(line) = out_lines.get(row) {
                    buffer.push_str(line);
                }
            }
        } else {
            for row in 0..height {
                if !full_redraw
                    && !images_need_redraw
                    && screen.get(row) == self.previous_screen.get(row)
                {
                    continue;
                }
                buffer.push_str(&format!("\x1b[{};1H\x1b[2K", row + 1));
                if let Some(line) = out_lines.get(row) {
                    buffer.push_str(line);
                }
            }
        }

        if let Some(cursor_pos) = cursor_pos {
            buffer.push_str(&format!(
                "\x1b[{};{}H",
                cursor_pos.row + 1,
                (width as i32).min(cursor_pos.col) + 1
            ));
            buffer.push_str(if self.show_hardware_cursor {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            });
        } else {
            buffer.push_str("\x1b[?25l");
        }
        buffer.push_str(END_SYNCHRONIZED_OUTPUT);
        crate::benchmark::terminal_write(&buffer, || self.terminal().write(&buffer));

        self.previous_screen = screen;
        self.previous_screen_width = width;
        self.previous_screen_height = height;
        self.current_layout = Some(next_layout);
    }

    /// Fire the expired deadlines in upstream's timer order of effect:
    /// flash expiries, the selection auto-scroll interval, and scrollbar hide
    /// deadlines schedule renders, which the same tick then fires; finally
    /// the introspection query timeouts (same shape as
    /// [`TuiMainScreenInner::tick`]).
    fn tick(&mut self, now: Instant) {
        self.flashes.tick(now);
        if let Some(next) = self.selection_auto_scroll_next
            && now >= next
        {
            self.auto_scroll_selection();
            // `setInterval` re-arm: fire again one period after the fired
            // instant, unless the scroll stopped (which clears it).
            if self.selection_auto_scroll_next.is_some() {
                self.selection_auto_scroll_next = Some(next + AUTO_SCROLL_INTERVAL);
            }
        }
        self.tick_scroll_views(now);
        if self.take_render_due(now) {
            let started = Instant::now();
            self.do_render();
            record_frame_cost(&self.schedule, started.elapsed());
        }
        self.fire_expired_queries(now);
    }
}

/// `getSelectionColumns` (tui-alt-screen.ts:852-871) over a
/// [`ScreenSelection`]: snap the start/end columns to grapheme cell
/// boundaries (the end snaps outward unless it is a between-cells boundary
/// point from a word/line selection).
fn selection_columns(line: &str, row: i64, selection: &ScreenSelection) -> (usize, usize) {
    let line_width = visible_width(line);
    let mut start = 0.max(selection.min_column) as usize;
    let mut end = line_width.min(0.max(selection.max_column) as usize);
    if row == selection.start_row {
        start = get_grapheme_cell_range(line, selection.start_col.max(0) as usize)
            .map(|range| range.start)
            .unwrap_or((selection.start_col.max(0) as usize).min(line_width));
    }
    if row == selection.end_row {
        end = if selection.end_boundary {
            (selection.end_col.max(0) as usize).min(line_width)
        } else {
            get_grapheme_cell_range(line, selection.end_col.max(0) as usize)
                .map(|range| range.end)
                .unwrap_or(((selection.end_col.max(0) as usize) + 1).min(line_width))
        };
    }
    (
        start.max(0.max(selection.min_column) as usize),
        end.min(0.max(selection.max_column) as usize),
    )
}

/// Screen-space selection with box clamps (`i64` — see
/// [`TuiAltScreenInner::screen_selection`]).
#[derive(Debug, Clone, Copy)]
struct ScreenSelection {
    start_row: i64,
    start_col: i64,
    end_row: i64,
    end_col: i64,
    end_boundary: bool,
    min_row: i64,
    max_row: i64,
    min_column: i64,
    max_column: i64,
}

// =============================================================================
// Trait implementations
// =============================================================================

impl Tui for TuiAltScreen {
    fn mode(&self) -> TuiMode {
        TuiMode::Fullscreen
    }

    fn terminal(&self) -> SharedTerminal {
        Arc::clone(&self.terminal)
    }

    fn full_redraws(&self) -> u64 {
        TuiAltScreen::full_redraws(self)
    }

    fn add_child(&self, component: SharedComponent) {
        TuiAltScreen::add_child(self, component);
    }

    fn remove_child(&self, component: &SharedComponent) {
        TuiAltScreen::remove_child(self, component);
    }

    fn clear(&self) {
        TuiAltScreen::clear(self);
    }

    fn get_show_hardware_cursor(&self) -> bool {
        TuiAltScreen::get_show_hardware_cursor(self)
    }

    fn set_show_hardware_cursor(&self, enabled: bool) {
        TuiAltScreen::set_show_hardware_cursor(self, enabled);
    }

    fn get_clear_on_shrink(&self) -> bool {
        TuiAltScreen::get_clear_on_shrink(self)
    }

    fn set_clear_on_shrink(&self, enabled: bool) {
        TuiAltScreen::set_clear_on_shrink(self, enabled);
    }

    fn set_focus(&self, component: Option<SharedComponent>) {
        TuiAltScreen::set_focus(self, component);
    }

    fn get_focused_component(&self) -> Option<SharedComponent> {
        TuiAltScreen::get_focused_component(self)
    }

    fn show_overlay(
        &self,
        component: SharedComponent,
        options: Option<OverlayOptions>,
    ) -> OverlayHandle {
        TuiAltScreen::show_overlay(self, component, options)
    }

    fn hide_overlay(&self) {
        TuiAltScreen::hide_overlay(self);
    }

    fn has_overlay(&self) -> bool {
        TuiAltScreen::has_overlay(self)
    }

    fn has_overlay_entries(&self) -> bool {
        TuiAltScreen::has_overlay_entries(self)
    }

    fn start(&self) {
        TuiAltScreen::start(self);
    }

    fn stop(&self, options: TuiStopOptions) {
        TuiAltScreen::stop(self, options);
    }

    fn render_now(&self, force: bool) {
        TuiAltScreen::render_now(self, force);
    }

    fn request_render(&self, force: bool) {
        TuiAltScreen::request_render(self, force);
    }

    fn add_input_listener(&self, listener: TuiInputListener) -> u64 {
        TuiAltScreen::add_input_listener(self, listener)
    }

    fn remove_input_listener(&self, id: u64) {
        TuiAltScreen::remove_input_listener(self, id);
    }

    fn on_terminal_color_scheme_change(&self, listener: TerminalColorSchemeListener) -> u64 {
        TuiAltScreen::on_terminal_color_scheme_change(self, listener)
    }

    fn set_terminal_color_scheme_notifications(&self, enabled: bool) {
        TuiAltScreen::set_terminal_color_scheme_notifications(self, enabled);
    }

    fn query_terminal_colors(
        &self,
        options: TerminalColorQueryOptions,
    ) -> oneshot::Receiver<TerminalColors> {
        TuiAltScreen::query_terminal_colors(self, options)
    }

    fn invalidate(&self) {
        TuiAltScreen::invalidate(self);
    }
}

impl ViewportTui for TuiAltScreen {
    fn set_layout_root(&self, root: Option<SharedComponent>) {
        TuiAltScreen::set_layout_root(self, root);
    }

    fn viewport_top(&self) -> usize {
        TuiAltScreen::viewport_top(self)
    }

    fn is_following_output(&self) -> bool {
        TuiAltScreen::is_following_output(self)
    }

    fn scroll_by(&self, lines: i64) {
        TuiAltScreen::scroll_by(self, lines);
    }

    fn scroll_to_top(&self) {
        TuiAltScreen::scroll_to_top(self);
    }

    fn scroll_to_bottom(&self) {
        TuiAltScreen::scroll_to_bottom(self);
    }

    fn flash(&self, message: &str, duration_ms: Option<u64>) {
        TuiAltScreen::flash(self, message, duration_ms);
    }
}

impl OverlayHandleOps for TuiAltScreen {
    fn hide(&self, entry_id: u64) {
        self.run_or_queue(move |inner| inner.overlay_hide(entry_id));
    }

    fn set_hidden(&self, entry_id: u64, hidden: bool) {
        self.run_or_queue(move |inner| inner.overlay_set_hidden(entry_id, hidden));
    }

    fn is_hidden(&self, entry_id: u64) -> bool {
        self.try_read(move |inner| {
            inner
                .overlay_stack
                .iter()
                .find(|entry| entry.id == entry_id)
                .is_some_and(|entry| entry.hidden)
        })
        .unwrap_or(false)
    }

    fn focus(&self, entry_id: u64) {
        self.run_or_queue(move |inner| inner.overlay_focus(entry_id));
    }

    fn unfocus(&self, entry_id: u64, options: Option<OverlayUnfocusOptions>) {
        self.run_or_queue(move |inner| inner.overlay_unfocus(entry_id, options));
    }

    fn is_focused(&self, entry_id: u64) -> bool {
        self.try_read(move |inner| {
            let Some(entry) = inner
                .overlay_stack
                .iter()
                .find(|entry| entry.id == entry_id)
            else {
                return false;
            };
            inner
                .focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, &entry.component))
        })
        .unwrap_or(false)
    }

    fn get_bounds(&self, entry_id: u64) -> Option<OverlayBounds> {
        self.try_read(move |inner| inner.overlay_get_bounds(entry_id))
            .flatten()
    }
}

// =============================================================================
// Tests: 1:1 intent ports of `test/tui-alt-screen.test.ts` @ 4181f66 (31 its).
// =============================================================================

#[cfg(test)]
mod tests;
