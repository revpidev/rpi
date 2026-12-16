//! Port of the `TuiBase` abstract class in `packages/tui/src/tui.ts`
//! (tui.ts:331-1256 @ 4181f66): the shared state and behavior of every TUI
//! renderer — child list, focus and overlay stack (incl. the focus-restore
//! state machine), input dispatch, render scheduling, terminal introspection
//! queries (OSC 11 / color scheme / cell size) and the start/stop common
//! segments.
//!
//! Rust has no inheritance, so the base is composed: renderer inner states
//! (currently only [`TuiMainScreenInner`](crate::tui_main_screen::TuiMainScreenInner))
//! hold a `TuiBase` and dereference to it. The upstream template hooks
//! (`do_render`, `reset_render_state`, `before/after_terminal_stop`,
//! tui.ts:372-382) are not virtual methods here; each renderer orchestrates
//! them by hand around the base's common segments.
//!
//! Upstream's `getMountedRoots` indirection (tui.ts:531-534, overridden by
//! the alt-screen renderer) is not ported: the only renderer so far walks
//! `children` directly, matching the pre-split behavior.
//!
//! Intentional differences (in addition to the `tui.rs` header notes):
//! - Upstream `stop()` cancels the pending render timer; here the deadline
//!   deliberately survives `stop` and fires after a restart (see the `tui.rs`
//!   header note on stopped render timers).
//! - `OverlayHandle`'s entry operations live here as `overlay_*` methods; the
//!   public handle type stays in `tui.rs` next to the [`Tui`](crate::tui::Tui)
//!   trait.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::AtomicU16;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::keys::{is_key_release, matches_key};
use crate::terminal::{InputHandler, ResizeHandler, Terminal};
use crate::terminal_colors::{
    OscColorTarget, RgbColor, TerminalColors, parse_osc_color_response,
    parse_terminal_color_scheme_report,
};
use crate::terminal_image::{CellDimensions, get_capabilities, is_image_line, set_cell_dimensions};
use crate::tui::{
    CURSOR_MARKER, Component, FAKE_CURSOR_END, FAKE_CURSOR_START, OverlayAnchor, OverlayBounds,
    OverlayMargin, OverlayMarginSpec, OverlayOptions, OverlayUnfocusOptions, SEGMENT_RESET,
    SharedComponent, SharedTerminal, SizeValue, TerminalColorLateReply,
    TerminalColorSchemeListener, TuiInputListener, composite_tui_line, lock_component, lock_shared,
    parse_size_value, same_component,
};
use crate::utils::{normalize_terminal_output, slice_by_column, visible_width};

/// `OverlayStackEntry` (tui.ts:233-239). The `id` replaces upstream's entry
/// object identity.
pub(crate) struct OverlayStackEntry {
    pub(crate) id: u64,
    pub(crate) component: SharedComponent,
    pub(crate) options: Option<OverlayOptions>,
    pub(crate) pre_focus: Option<SharedComponent>,
    pub(crate) hidden: bool,
    pub(crate) focus_order: u64,
}

/// `OverlayBlockedFocusResume` (tui.ts:241).
#[derive(Clone)]
pub(crate) enum OverlayBlockedFocusResume {
    RestoreOverlay,
    FocusTarget(Option<SharedComponent>),
}

/// `OverlayFocusRestoreState` (tui.ts:242-250). `Eligible` / `Blocked` carry
/// the entry id plus the entry's component (upstream stores the live entry
/// object; the component reference is what `resolve` paths actually read).
#[derive(Clone)]
pub(crate) enum OverlayFocusRestoreState {
    Inactive,
    Eligible {
        overlay_id: u64,
        component: SharedComponent,
    },
    Blocked {
        overlay_id: u64,
        component: SharedComponent,
        blocked_by: SharedComponent,
        resume: OverlayBlockedFocusResume,
    },
}

impl OverlayFocusRestoreState {
    fn overlay_id(&self) -> Option<u64> {
        match self {
            OverlayFocusRestoreState::Inactive => None,
            OverlayFocusRestoreState::Eligible { overlay_id, .. }
            | OverlayFocusRestoreState::Blocked { overlay_id, .. } => Some(*overlay_id),
        }
    }
}

/// `OverlayFocusRestorePolicy` (tui.ts:251).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayFocusRestorePolicy {
    Clear,
    Preserve,
}

/// Number of ANSI palette colors reported through OSC 4.
pub(crate) const TERMINAL_PALETTE_SIZE: usize = 16;
/// OSC 10 and 11 plus OSC 4 for every palette color.
pub(crate) const TERMINAL_COLOR_REPLY_COUNT: usize = 2 + TERMINAL_PALETTE_SIZE;
/// Default colors, palette colors 0-15, and a trailing primary device
/// attributes (DA1) request (tui.ts:160-169). Every terminal answers DA1 and
/// terminals answer in order, so the DA1 reply marks the end of the color
/// replies, including for terminals that ignore the color queries.
pub(crate) const TERMINAL_COLOR_QUERY: &str = "\x1b]10;?\x07\x1b]11;?\x07\
\x1b]4;0;?\x07\x1b]4;1;?\x07\x1b]4;2;?\x07\x1b]4;3;?\x07\
\x1b]4;4;?\x07\x1b]4;5;?\x07\x1b]4;6;?\x07\x1b]4;7;?\x07\
\x1b]4;8;?\x07\x1b]4;9;?\x07\x1b]4;10;?\x07\x1b]4;11;?\x07\
\x1b]4;12;?\x07\x1b]4;13;?\x07\x1b]4;14;?\x07\x1b]4;15;?\x07\x1b[c";

/// Upstream's `deliver` slot: the promise's resolve until the timeout, then
/// `onLateReply`.
pub(crate) enum TerminalColorQueryDelivery {
    Resolve(oneshot::Sender<TerminalColors>),
    Late(TerminalColorLateReply),
}

/// `PendingTerminalColorQuery` (tui.ts:146-159). The `setTimeout` timer is an
/// explicit deadline fired by [`TuiMainScreen::tick`] (see header note); the
/// query stays in the FIFO after completion until its DA1 reply arrives
/// (upstream behavior).
pub(crate) struct PendingTerminalColorQuery {
    pub(crate) foreground: Option<RgbColor>,
    pub(crate) background: Option<RgbColor>,
    pub(crate) palette: [Option<RgbColor>; TERMINAL_PALETTE_SIZE],
    /// Targets that already replied, keyed 0 = foreground, 1 = background,
    /// 2 + index = palette index (upstream's `Set<string>`).
    pub(crate) replied: [bool; TERMINAL_COLOR_REPLY_COUNT],
    pub(crate) replied_count: usize,
    /// A DA1 has been seen. A DA1 arriving before any color reply is not a
    /// reliable terminator (stale reply from a prior process, interleaved
    /// keyboard query, slow SSH): the query stays pending for a grace window
    /// so the OSC replies can still land. Receiving every color pops the entry
    /// early; after a grace timeout, a valid delayed OSC 11 completes the
    /// late-reply delivery immediately, and a later DA1 reaps the entry.
    pub(crate) da1_seen: bool,
    /// Receives the result: the promise's resolve until the timeout, then
    /// `onLateReply`. Unset once the query completed; later replies are
    /// ignored.
    pub(crate) delivery: Option<TerminalColorQueryDelivery>,
    /// Stored until the timeout replaces `delivery` with it.
    pub(crate) on_late_reply: Option<TerminalColorLateReply>,
    pub(crate) deadline: Option<Instant>,
}

/// `terminalColorQueryResult` (tui.ts:1161-1164): the palette is only set when
/// all 16 colors arrived.
fn terminal_color_query_result(query: &PendingTerminalColorQuery) -> TerminalColors {
    let palette = query.palette.iter().all(Option::is_some).then(|| {
        query
            .palette
            .iter()
            .map(|color| color.expect("all palette colors present"))
            .collect()
    });
    TerminalColors {
        foreground: query.foreground,
        background: query.background,
        palette,
    }
}

/// `completeTerminalColorQuery` (tui.ts:1166-1170): delivers the result once
/// through the current `deliver` slot and clears the timeout.
fn complete_terminal_color_query(query: &mut PendingTerminalColorQuery) {
    let colors = terminal_color_query_result(query);
    query.deadline = None;
    match query.delivery.take() {
        Some(TerminalColorQueryDelivery::Resolve(sender)) => {
            let _ = sender.send(colors);
        }
        Some(TerminalColorQueryDelivery::Late(mut callback)) => callback(colors),
        None => {}
    }
}

/// `DEVICE_ATTRIBUTES_RESPONSE_PATTERN` (tui.ts:170): `/^\x1b\[\?[\d;]*c$/`.
fn is_device_attributes_response(data: &str) -> bool {
    let Some(rest) = data.strip_prefix("\x1b[?") else {
        return false;
    };
    let Some(body) = rest.strip_suffix('c') else {
        return false;
    };
    body.bytes().all(|b| b.is_ascii_digit() || b == b';')
}

/// `OverlayLayout` result (tui.ts:906): `{ width, row, col, maxHeight }`.
pub(crate) struct OverlayLayout {
    pub(crate) width: i32,
    pub(crate) row: i32,
    pub(crate) col: i32,
    pub(crate) max_height: Option<i32>,
}

/// Cursor position extracted from [`CURSOR_MARKER`] (upstream
/// `{ row, col }`, tui.ts:1238). Shared by the main-screen and alternate-screen
/// renderers (T31).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorPos {
    pub(crate) row: i32,
    pub(crate) col: i32,
}

// =============================================================================
// Environment / logging helpers
// =============================================================================

/// `TUI.MIN_RENDER_INTERVAL_MS` (tui.ts:309).
const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(16);

/// Adaptive backpressure thresholds (V19-06 FR-D R2, ADR-0049 decision 5).
/// A frame slower than [`SLOW_FRAME_COST`] drops the schedule to 30 fps, one
/// slower than [`VERY_SLOW_FRAME_COST`] to 20 fps; [`RECOVERY_FRAMES`]
/// consecutive frames at or below [`CHEAP_FRAME_COST`] recover one tier.
/// Internal constants — there is no user configuration for them.
const SLOW_FRAME_COST: Duration = Duration::from_millis(16);
const VERY_SLOW_FRAME_COST: Duration = Duration::from_millis(33);
const CHEAP_FRAME_COST: Duration = Duration::from_millis(8);
const RECOVERY_FRAMES: u32 = 30;

/// Development/benchmark switch that pins the schedule to the 60 fps tier
/// (the V19-00 replay harness sets it for the fixed-cadence CPU gate). Not a
/// user setting: the adaptive tiers are always on in normal operation.
const ENV_DISABLE_ADAPTIVE_BACKPRESSURE: &str = "RPI_V19_DISABLE_ADAPTIVE_BACKPRESSURE";

/// Minimum render interval tier, fastest to slowest (ordering by `Ord`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RenderTier {
    Fps60,
    Fps30,
    Fps20,
}

impl RenderTier {
    fn interval(self) -> Duration {
        match self {
            RenderTier::Fps60 => Duration::from_millis(16),
            RenderTier::Fps30 => Duration::from_millis(33),
            RenderTier::Fps20 => Duration::from_millis(50),
        }
    }

    fn fps(self) -> u8 {
        match self {
            RenderTier::Fps60 => 60,
            RenderTier::Fps30 => 30,
            RenderTier::Fps20 => 20,
        }
    }
}

/// Snapshot of the render schedule (V19-06 FR-D R5): latest-wins generations,
/// latency-class promotions and the adaptive tier state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderScheduleStats {
    /// Current minimum-interval tier.
    pub tier_fps: u8,
    /// Generations requested since start (one per `requestRender`).
    pub requested_generation: u64,
    /// Generation rendered by the latest frame.
    pub rendered_generation: u64,
    /// Requests that arrived while a frame was already pending and were
    /// folded into it (latest-wins).
    pub superseded_requests: u64,
    /// Pending frames promoted to the latency class by input.
    pub latency_promotions: u64,
    /// Tier changes driven by measured frame costs.
    pub tier_changes: u64,
    /// Cost of the latest rendered frame.
    pub last_frame_cost: Duration,
    /// Whether the adaptive tiers are active.
    pub adaptive: bool,
}

/// Upstream `renderRequested` / `renderTimer` / `lastRenderAt` (tui.ts:306-308)
/// as an explicit deadline driven by [`TuiMainScreen::tick`], extended with the
/// V19-06 latest-wins generations and the adaptive backpressure tier.
pub(crate) struct RenderSchedule {
    pub(crate) requested: bool,
    pub(crate) deadline: Option<Instant>,
    pub(crate) last_render_at: Option<Instant>,
    /// Latest requested state generation: bumped by every request, including
    /// the ones folded into a pending frame.
    requested_generation: u64,
    /// Generation the latest rendered frame covered.
    rendered_generation: u64,
    superseded_requests: u64,
    latency_promotions: u64,
    tier: RenderTier,
    tier_changes: u64,
    last_frame_cost: Duration,
    cheap_streak: u32,
    /// A pending frame promoted to the latency class (input was dispatched
    /// in the current tick): it waits at most the baseline 16 ms interval,
    /// never the 30/20 fps backoff.
    latency_pending: bool,
    adaptive: bool,
}

impl RenderSchedule {
    pub(crate) fn new(adaptive: bool) -> Self {
        RenderSchedule {
            requested: false,
            deadline: None,
            last_render_at: None,
            requested_generation: 0,
            rendered_generation: 0,
            superseded_requests: 0,
            latency_promotions: 0,
            tier: RenderTier::Fps60,
            tier_changes: 0,
            last_frame_cost: Duration::ZERO,
            cheap_streak: 0,
            latency_pending: false,
            adaptive,
        }
    }

    /// Time left until the next render may start under `interval`.
    fn remaining(&self, now: Instant, interval: Duration) -> Duration {
        match self.last_render_at {
            None => Duration::ZERO,
            Some(last) => {
                if now >= last {
                    interval.saturating_sub(now.duration_since(last))
                } else {
                    // A future `last_render_at` (tests drive `tick` with
                    // synthetic times) behaves like a negative JS elapsed:
                    // the delay grows.
                    interval + last.duration_since(now)
                }
            }
        }
    }

    fn set_tier(&mut self, tier: RenderTier) {
        if self.tier != tier {
            self.tier = tier;
            self.tier_changes += 1;
        }
    }
}

impl Default for RenderSchedule {
    fn default() -> Self {
        RenderSchedule::new(!env_flag_is_1(ENV_DISABLE_ADAPTIVE_BACKPRESSURE))
    }
}

/// `RPI_TUI_DEBUG_REDRAW`-style `process.env.X === "1"` checks (the env
/// names themselves live next to their consumers; the only configuration env
/// rpi-tui still reads is its own debug face, see `tui_main_screen.rs`).
pub(crate) fn env_flag_is_1(name: &str) -> bool {
    std::env::var(name).as_deref() == Ok("1")
}

/// Lock-free terminal size cache shared between `Tui` and `TuiInner`.
#[derive(Clone, Default)]
pub(crate) struct TerminalSizeCache {
    pub(crate) rows: Arc<AtomicU16>,
    pub(crate) columns: Arc<AtomicU16>,
}

/// Shared render-schedule update (upstream `requestRender` /
/// `scheduleRender`, tui.ts:765-817 @ 4181f66). The `force` path is upstream
/// `requestRender(true)` = `resetRenderState` (caller's side) +
/// `requestImmediateRender` (29d9f087c): reset happens in
/// `TuiMainScreen::request_render`, the immediate arm is the deadline set
/// here.
///
/// V19-06 latest-wins: every request bumps `requested_generation`; a request
/// that arrives while a frame is pending is counted as superseded — the
/// pending frame renders the newest state when it fires, so stale
/// intermediate frames are never queued or executed. The throttled deadline
/// follows the adaptive tier, except for the latency class (input), which
/// keeps the baseline 16 ms interval.
pub(crate) fn schedule_render(schedule: &Arc<Mutex<RenderSchedule>>, force: bool, now: Instant) {
    let mut schedule = lock_shared(schedule);
    schedule.requested_generation = schedule.requested_generation.wrapping_add(1);
    if force {
        // Upstream `requestImmediateRender` cancels the pending timer and
        // renders on the next tick, bypassing the throttle (tui.ts:776-779).
        schedule.requested = true;
        schedule.deadline = Some(now);
        return;
    }
    if schedule.requested {
        // Latest-wins: the pending frame already owes this state a render.
        schedule.superseded_requests += 1;
        return;
    }
    schedule.requested = true;
    let interval = if schedule.latency_pending || !schedule.adaptive {
        MIN_RENDER_INTERVAL
    } else {
        schedule.tier.interval()
    };
    schedule.deadline = Some(now + schedule.remaining(now, interval));
}

/// Promotes a pending frame to the latency class (V19-06 FR-D R3): input
/// events dispatched in this tick must not wait behind the 30/20 fps
/// backoff, so the pending deadline is re-armed with the baseline interval.
pub(crate) fn promote_pending_render(schedule: &Mutex<RenderSchedule>, now: Instant) {
    let mut schedule = lock_shared(schedule);
    if !schedule.requested || !schedule.adaptive || schedule.latency_pending {
        return;
    }
    schedule.latency_pending = true;
    schedule.latency_promotions += 1;
    let deadline = now + schedule.remaining(now, MIN_RENDER_INTERVAL);
    if schedule.deadline.is_none_or(|current| deadline < current) {
        schedule.deadline = Some(deadline);
    }
}

/// Records the cost of the frame that just rendered (V19-06 FR-D R2) and
/// adjusts the adaptive tier: a slow frame lowers it, a run of cheap frames
/// recovers it one step at a time.
pub(crate) fn record_frame_cost(schedule: &Mutex<RenderSchedule>, cost: Duration) {
    let mut schedule = lock_shared(schedule);
    schedule.last_frame_cost = cost;
    if !schedule.adaptive {
        return;
    }
    if cost > VERY_SLOW_FRAME_COST {
        schedule.set_tier(RenderTier::Fps20);
    } else if cost > SLOW_FRAME_COST && schedule.tier < RenderTier::Fps30 {
        schedule.set_tier(RenderTier::Fps30);
    }
    if cost <= CHEAP_FRAME_COST {
        schedule.cheap_streak = schedule.cheap_streak.saturating_add(1);
        if schedule.cheap_streak >= RECOVERY_FRAMES {
            schedule.cheap_streak = 0;
            match schedule.tier {
                RenderTier::Fps20 => schedule.set_tier(RenderTier::Fps30),
                RenderTier::Fps30 => schedule.set_tier(RenderTier::Fps60),
                RenderTier::Fps60 => {}
            }
        }
    } else {
        schedule.cheap_streak = 0;
    }
}

/// `renderNow` bookkeeping (V19-06): the synchronous frame covers every state
/// requested so far and ends any pending latency-class promotion.
pub(crate) fn take_render_synchronous(schedule: &Mutex<RenderSchedule>, now: Instant) {
    let mut schedule = lock_shared(schedule);
    schedule.requested = false;
    schedule.deadline = None;
    schedule.latency_pending = false;
    schedule.last_render_at = Some(now);
    schedule.rendered_generation = schedule.requested_generation;
}

/// Snapshot of the schedule for tests, the benchmark probe and diagnostics.
pub(crate) fn render_schedule_stats(schedule: &Mutex<RenderSchedule>) -> RenderScheduleStats {
    let schedule = lock_shared(schedule);
    RenderScheduleStats {
        tier_fps: schedule.tier.fps(),
        requested_generation: schedule.requested_generation,
        rendered_generation: schedule.rendered_generation,
        superseded_requests: schedule.superseded_requests,
        latency_promotions: schedule.latency_promotions,
        tier_changes: schedule.tier_changes,
        last_frame_cost: schedule.last_frame_cost,
        adaptive: schedule.adaptive,
    }
}

/// Shared TUI state and behavior (upstream `TuiBase`, tui.ts:331-1256
/// @ 4181f66). Composed by renderer inner states; see the module header.
pub(crate) struct TuiBase {
    pub(crate) terminal: SharedTerminal,
    pub(crate) children: Vec<SharedComponent>,
    pub(crate) focused_component: Option<SharedComponent>,
    /// JS `Set<TuiInputListener>`: insertion-ordered, deduplicated by id.
    pub(crate) input_listeners: Vec<(u64, TuiInputListener)>,
    pub(crate) on_debug: Option<Box<dyn FnMut() + Send>>,
    pub(crate) show_hardware_cursor: bool,
    pub(crate) clear_on_shrink: bool,
    pub(crate) full_redraw_count: u64,
    pub(crate) stopped: bool,
    pub(crate) pending_terminal_color_queries: VecDeque<PendingTerminalColorQuery>,
    pub(crate) terminal_color_scheme_listeners: Vec<(u64, TerminalColorSchemeListener)>,
    pub(crate) terminal_color_scheme_notifications_enabled: bool,
    /// Directory for debug/crash logs. When `None`, debug logging is
    /// disabled and crash dumps fall back to the OS temp directory
    /// (tui.ts:486-487 @ 9841914).
    pub(crate) log_directory: Option<PathBuf>,
    pub(crate) focus_order_counter: u64,
    pub(crate) overlay_stack: Vec<OverlayStackEntry>,
    pub(crate) overlay_focus_restore: OverlayFocusRestoreState,
    /// `renderedOverlayLayouts` (tui.ts:492 @ 9841914): the on-screen
    /// geometry of every composited overlay from the last render,
    /// focusOrder-sorted bottom→top (used by alternate-screen mouse
    /// dispatch, `dispatchMouseToOverlay`). Interior mutability because
    /// `compositeOverlays` runs from `render(&self)`.
    pub(crate) rendered_overlay_layouts: RefCell<Vec<RenderedOverlayLayout>>,
    pub(crate) schedule: Arc<Mutex<RenderSchedule>>,
    pub(crate) size_cache: TerminalSizeCache,
}

/// One entry of `TuiBase::rendered_overlay_layouts` (upstream
/// `RenderedOverlayLayout`, tui.ts:296-299 @ 9841914). The `entry_id`
/// replaces upstream's live `entry` reference (ADR-style identity
/// substitution, same as the overlay stack itself).
#[derive(Clone)]
pub(crate) struct RenderedOverlayLayout {
    pub(crate) entry_id: u64,
    pub(crate) component: SharedComponent,
    pub(crate) row: i32,
    pub(crate) col: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// `FOCUSED_FAKE_CURSOR` (tui.ts:202, first match only, dotall): remove the
/// marker pair that follows a [`CURSOR_MARKER`], keeping the text (the
/// hardware cursor is positioned there). A truncated line (no end marker)
/// resolves to the end of the line.
fn strip_focused_fake_cursor(line: &str) -> String {
    let Some(marker_index) = line.find(CURSOR_MARKER) else {
        return line.to_string();
    };
    let after_marker = marker_index + CURSOR_MARKER.len();
    if !line[after_marker..].starts_with(FAKE_CURSOR_START) {
        return line.to_string();
    }
    let content_start = after_marker + FAKE_CURSOR_START.len();
    let content_end = line[content_start..]
        .find(FAKE_CURSOR_END)
        .map(|offset| content_start + offset)
        .unwrap_or(line.len());
    let mut result = String::with_capacity(line.len());
    result.push_str(&line[..after_marker]);
    result.push_str(&line[content_start..content_end]);
    if content_end < line.len() {
        result.push_str(&line[content_end + FAKE_CURSOR_END.len()..]);
    }
    result
}

/// `resolveFakeCursors` line body (tui.ts:1504-1510).
fn resolve_fake_cursor_line(line: String, show_hardware_cursor: bool) -> String {
    if !line.contains(FAKE_CURSOR_START) {
        return line;
    }
    let resolved = if show_hardware_cursor {
        strip_focused_fake_cursor(&line)
    } else {
        line
    };
    resolved
        .replace(FAKE_CURSOR_START, "\x1b[7m")
        .replace(FAKE_CURSOR_END, "\x1b[27m")
}

impl TuiBase {
    /// Upstream `TuiBase` constructor (tui.ts:363-370 → 478-502 @ 9841914,
    /// c505f4c19 / #8699): the library no longer reads configuration env —
    /// `showHardwareCursor` defaults to a hardcoded `false` when not passed
    /// (same for `clearOnShrink`), and `logDirectory` has no fallback
    /// (`undefined` stays `undefined`; the app layer injects it explicitly).
    /// `terminal`, `schedule` and `size_cache` are created by the renderer
    /// handle first (they are shared with it) and passed in here.
    pub(crate) fn new(
        terminal: SharedTerminal,
        show_hardware_cursor: Option<bool>,
        log_directory: Option<PathBuf>,
        schedule: Arc<Mutex<RenderSchedule>>,
        size_cache: TerminalSizeCache,
    ) -> TuiBase {
        TuiBase {
            terminal,
            children: Vec::new(),
            focused_component: None,
            input_listeners: Vec::new(),
            on_debug: None,
            show_hardware_cursor: show_hardware_cursor.unwrap_or(false),
            clear_on_shrink: false,
            full_redraw_count: 0,
            stopped: false,
            pending_terminal_color_queries: VecDeque::new(),
            terminal_color_scheme_listeners: Vec::new(),
            terminal_color_scheme_notifications_enabled: false,
            log_directory,
            focus_order_counter: 0,
            overlay_stack: Vec::new(),
            overlay_focus_restore: OverlayFocusRestoreState::Inactive,
            rendered_overlay_layouts: RefCell::new(Vec::new()),
            schedule,
            size_cache,
        }
    }
    /// Lock the shared terminal. Never held across a blocking wait; see
    /// [`SharedTerminal`] for the lock-ordering rules.
    pub(crate) fn terminal(&self) -> MutexGuard<'_, Box<dyn Terminal + Send>> {
        lock_shared(&self.terminal)
    }

    /// `requestRender` from inside the engine (tui.ts:716).
    pub(crate) fn request_render(&self, force: bool) {
        schedule_render(&self.schedule, force, Instant::now());
    }

    /// `requestImmediateRender` (tui.ts:776-791 @ 4181f66, 29d9f087c): cancel
    /// any queued throttled deadline and arm the render for the current tick.
    /// The upstream `process.nextTick` dedup/preemption details
    /// (`immediateRenderScheduled`, the second `cancelRenderTimer` inside the
    /// callback) are covered by the tick model: a tick drains all queued input
    /// before firing deadlines, so several inputs in one tick share this single
    /// render, and `deadline = now` preempts a previously queued throttled
    /// frame (tui.ts:784-786).
    fn request_immediate_render(&self) {
        let mut schedule = lock_shared(&self.schedule);
        // Overwriting the deadline doubles as upstream `cancelRenderTimer`
        // (tui.ts:777): a queued throttled frame is preempted by `now`.
        schedule.requested = true;
        schedule.deadline = Some(Instant::now());
    }

    /// `setFocus` (tui.ts:368-370).
    pub(crate) fn set_focus(&mut self, component: Option<SharedComponent>) {
        self.set_focus_internal(component, OverlayFocusRestorePolicy::Clear);
    }

    /// `setFocusInternal` (tui.ts:372-435).
    pub(crate) fn set_focus_internal(
        &mut self,
        component: Option<SharedComponent>,
        overlay_focus_restore: OverlayFocusRestorePolicy,
    ) {
        let previous_focus = self.focused_component.clone();
        let mut next_focus = component;
        let previous_focused_overlay = previous_focus.as_ref().and_then(|previous| {
            self.overlay_stack
                .iter()
                .find(|entry| {
                    same_component(&entry.component, previous) && self.is_overlay_visible(entry)
                })
                .map(|entry| entry.id)
        });
        let next_focus_is_overlay = next_focus.as_ref().is_some_and(|next| {
            self.overlay_stack
                .iter()
                .any(|entry| same_component(&entry.component, next))
        });
        let restore_state = self.get_visible_overlay_focus_restore();

        if next_focus.is_some() && !next_focus_is_overlay {
            match &restore_state {
                OverlayFocusRestoreState::Blocked {
                    overlay_id,
                    component: overlay_component,
                    blocked_by,
                    resume,
                } if previous_focus
                    .as_ref()
                    .is_some_and(|previous| same_component(blocked_by, previous)) =>
                {
                    if matches!(resume, OverlayBlockedFocusResume::FocusTarget(_))
                        || !self.is_component_mounted(blocked_by)
                    {
                        next_focus = self.resolve_blocked_overlay_focus_resume(&restore_state);
                    } else {
                        if let Some(next) = next_focus.clone() {
                            self.overlay_focus_restore = OverlayFocusRestoreState::Blocked {
                                overlay_id: *overlay_id,
                                component: overlay_component.clone(),
                                blocked_by: next,
                                resume: resume.clone(),
                            };
                        }
                    }
                }
                _ => {
                    let restore_overlay_id = restore_state.overlay_id();
                    if let (Some(prev_overlay_id), Some(next)) =
                        (previous_focused_overlay, next_focus.clone())
                        && restore_overlay_id == Some(prev_overlay_id)
                        && !self.is_overlay_focus_ancestor(prev_overlay_id, &next)
                        && let Some(overlay_component) = self
                            .overlay_stack
                            .iter()
                            .find(|entry| entry.id == prev_overlay_id)
                            .map(|entry| entry.component.clone())
                    {
                        self.overlay_focus_restore = OverlayFocusRestoreState::Blocked {
                            overlay_id: prev_overlay_id,
                            component: overlay_component,
                            blocked_by: next,
                            resume: OverlayBlockedFocusResume::RestoreOverlay,
                        };
                    }
                }
            }
        } else if next_focus.is_none() {
            let blocked_resume = match &restore_state {
                OverlayFocusRestoreState::Blocked { blocked_by, .. }
                    if previous_focus
                        .as_ref()
                        .is_some_and(|previous| same_component(blocked_by, previous)) =>
                {
                    Some(self.resolve_blocked_overlay_focus_resume(&restore_state))
                }
                _ => None,
            };
            match blocked_resume {
                Some(target) => next_focus = target,
                None => {
                    if matches!(overlay_focus_restore, OverlayFocusRestorePolicy::Clear) {
                        self.clear_overlay_focus_restore();
                    }
                }
            }
        }

        if let Some(previous) = &self.focused_component
            && let Some(focusable) = lock_component(previous).as_focusable_mut()
        {
            focusable.set_focused(false);
        }

        self.focused_component = next_focus;

        if let Some(next) = &self.focused_component
            && let Some(focusable) = lock_component(next).as_focusable_mut()
        {
            focusable.set_focused(true);
        }

        let focused_overlay = self.focused_component.clone().and_then(|focused| {
            self.overlay_stack
                .iter()
                .find(|entry| {
                    same_component(&entry.component, &focused) && self.is_overlay_visible(entry)
                })
                .map(|entry| (entry.id, entry.component.clone()))
        });
        if let Some((overlay_id, component)) = focused_overlay {
            self.overlay_focus_restore = OverlayFocusRestoreState::Eligible {
                overlay_id,
                component,
            };
        }
    }

    /// `clearOverlayFocusRestore` (tui.ts:437-439).
    pub(crate) fn clear_overlay_focus_restore(&mut self) {
        self.overlay_focus_restore = OverlayFocusRestoreState::Inactive;
    }

    /// `clearOverlayFocusRestoreFor` (tui.ts:441-445).
    pub(crate) fn clear_overlay_focus_restore_for(&mut self, overlay_id: u64) {
        if self.overlay_focus_restore.overlay_id() == Some(overlay_id) {
            self.clear_overlay_focus_restore();
        }
    }

    /// `resolveBlockedOverlayFocusResume` (tui.ts:447-451).
    pub(crate) fn resolve_blocked_overlay_focus_resume(
        &mut self,
        restore_state: &OverlayFocusRestoreState,
    ) -> Option<SharedComponent> {
        if let OverlayFocusRestoreState::Blocked {
            component, resume, ..
        } = restore_state
        {
            match resume {
                OverlayBlockedFocusResume::RestoreOverlay => return Some(component.clone()),
                OverlayBlockedFocusResume::FocusTarget(target) => {
                    self.clear_overlay_focus_restore();
                    return target.clone();
                }
            }
        }
        None
    }

    /// `getVisibleOverlayFocusRestore` (tui.ts:453-460).
    pub(crate) fn get_visible_overlay_focus_restore(&self) -> OverlayFocusRestoreState {
        let Some(overlay_id) = self.overlay_focus_restore.overlay_id() else {
            return OverlayFocusRestoreState::Inactive;
        };
        match self
            .overlay_stack
            .iter()
            .find(|entry| entry.id == overlay_id)
        {
            Some(entry) if self.is_overlay_visible(entry) => self.overlay_focus_restore.clone(),
            _ => OverlayFocusRestoreState::Inactive,
        }
    }

    /// `isOverlayFocusAncestor` (tui.ts:462-471): walk the preFocus chain,
    /// cycle-safe.
    pub(crate) fn is_overlay_focus_ancestor(
        &self,
        entry_id: u64,
        component: &SharedComponent,
    ) -> bool {
        let mut visited: Vec<*const Mutex<Box<dyn Component>>> = Vec::new();
        let mut current = self
            .overlay_stack
            .iter()
            .find(|entry| entry.id == entry_id)
            .and_then(|entry| entry.pre_focus.clone());
        while let Some(current_component) = current {
            let ptr = Arc::as_ptr(&current_component);
            if visited.contains(&ptr) {
                return false;
            }
            visited.push(ptr);
            if same_component(&current_component, component) {
                return true;
            }
            current = self
                .overlay_stack
                .iter()
                .find(|entry| same_component(&entry.component, &current_component))
                .and_then(|entry| entry.pre_focus.clone());
        }
        false
    }

    /// `retargetOverlayPreFocus` (tui.ts:473-479).
    pub(crate) fn retarget_overlay_pre_focus(&mut self, removed_id: u64) {
        let Some(removed) = self
            .overlay_stack
            .iter()
            .find(|entry| entry.id == removed_id)
            .map(|entry| (entry.component.clone(), entry.pre_focus.clone()))
        else {
            return;
        };
        for entry in &mut self.overlay_stack {
            if entry.id != removed_id
                && entry
                    .pre_focus
                    .as_ref()
                    .is_some_and(|pre_focus| same_component(pre_focus, &removed.0))
            {
                entry.pre_focus = removed.1.clone();
            }
        }
    }

    /// `isComponentMounted` (tui.ts:481-483).
    pub(crate) fn is_component_mounted(&self, component: &SharedComponent) -> bool {
        self.children
            .iter()
            .any(|child| Self::contains_component(child, component))
    }

    /// `containsComponent` (tui.ts:485-489); the container walk goes through
    /// [`Component::shared_children`] (see header note). Cycle-safe like
    /// [`TuiInner::is_overlay_focus_ancestor`]: shared-child graphs can cycle.
    pub(crate) fn contains_component(root: &SharedComponent, target: &SharedComponent) -> bool {
        let mut visited: Vec<*const Mutex<Box<dyn Component>>> = Vec::new();
        Self::contains_component_walk(root, target, &mut visited)
    }

    pub(crate) fn contains_component_walk(
        root: &SharedComponent,
        target: &SharedComponent,
        visited: &mut Vec<*const Mutex<Box<dyn Component>>>,
    ) -> bool {
        if same_component(root, target) {
            return true;
        }
        let ptr = Arc::as_ptr(root);
        if visited.contains(&ptr) {
            return false;
        }
        visited.push(ptr);
        // Collect the children and release the component lock before
        // recursing: on a cyclic graph, recursing with the guard held would
        // re-lock the same component's Mutex and deadlock.
        let Some(children) = lock_component(root).shared_children() else {
            return false;
        };
        children
            .iter()
            .any(|child| Self::contains_component_walk(child, target, visited))
    }

    /// `showOverlay` body (tui.ts:496-510); the returned handle is built by
    /// the caller.
    pub(crate) fn show_overlay(
        &mut self,
        entry_id: u64,
        component: SharedComponent,
        options: Option<OverlayOptions>,
    ) {
        self.focus_order_counter += 1;
        let focus_order = self.focus_order_counter;
        let entry = OverlayStackEntry {
            id: entry_id,
            component: component.clone(),
            options,
            pre_focus: self.focused_component.clone(),
            hidden: false,
            focus_order,
        };
        self.overlay_stack.push(entry);
        // Only focus if overlay is actually visible.
        let entry = self.overlay_stack.last();
        let captures = entry.is_some_and(|entry| {
            !entry
                .options
                .as_ref()
                .is_some_and(|options| options.non_capturing)
                && self.is_overlay_visible(entry)
        });
        if captures {
            self.set_focus(Some(component));
        }
        self.hide_terminal_cursor();
        self.request_render(false);
    }

    /// `OverlayHandle.hide` body (tui.ts:513-527).
    pub(crate) fn overlay_hide(&mut self, entry_id: u64) {
        let Some(index) = self
            .overlay_stack
            .iter()
            .position(|entry| entry.id == entry_id)
        else {
            return;
        };
        self.clear_overlay_focus_restore_for(entry_id);
        self.retarget_overlay_pre_focus(entry_id);
        let entry = self.overlay_stack.remove(index);
        // Restore focus if this overlay had focus.
        if self
            .focused_component
            .as_ref()
            .is_some_and(|focused| same_component(focused, &entry.component))
        {
            let top_visible = self
                .get_topmost_visible_overlay()
                .map(|index| self.overlay_stack[index].component.clone());
            self.set_focus(top_visible.or(entry.pre_focus.clone()));
        }
        if self.overlay_stack.is_empty() {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    /// `OverlayHandle.setHidden` body (tui.ts:528-547).
    pub(crate) fn overlay_set_hidden(&mut self, entry_id: u64, hidden: bool) {
        let Some(index) = self
            .overlay_stack
            .iter()
            .position(|entry| entry.id == entry_id)
        else {
            // Upstream mutates the detached entry (kept alive by the closure)
            // and still requests a render; the only observable effect is the
            // render request.
            self.request_render(false);
            return;
        };
        if self.overlay_stack[index].hidden == hidden {
            return;
        }
        self.overlay_stack[index].hidden = hidden;
        let (component, pre_focus, non_capturing) = {
            let entry = &self.overlay_stack[index];
            (
                entry.component.clone(),
                entry.pre_focus.clone(),
                entry
                    .options
                    .as_ref()
                    .is_some_and(|options| options.non_capturing),
            )
        };
        if hidden {
            self.clear_overlay_focus_restore_for(entry_id);
            // If this overlay had focus, move focus to next visible or preFocus.
            if self
                .focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, &component))
            {
                let top_visible = self
                    .get_topmost_visible_overlay()
                    .map(|index| self.overlay_stack[index].component.clone());
                self.set_focus(top_visible.or(pre_focus));
            }
        } else {
            // Restore focus to this overlay when showing (if actually visible).
            let visible = self.is_overlay_visible(&self.overlay_stack[index]);
            if !non_capturing && visible {
                self.focus_order_counter += 1;
                self.overlay_stack[index].focus_order = self.focus_order_counter;
                self.set_focus(Some(component));
            }
        }
        self.request_render(false);
    }

    /// `OverlayHandle.focus` body (tui.ts:549-554).
    pub(crate) fn overlay_focus(&mut self, entry_id: u64) {
        let Some(index) = self
            .overlay_stack
            .iter()
            .position(|entry| entry.id == entry_id)
        else {
            return;
        };
        if !self.is_overlay_visible(&self.overlay_stack[index]) {
            return;
        }
        self.focus_order_counter += 1;
        self.overlay_stack[index].focus_order = self.focus_order_counter;
        let component = self.overlay_stack[index].component.clone();
        self.set_focus(Some(component));
        self.request_render(false);
    }

    /// `OverlayHandle.unfocus` body (tui.ts:555-585).
    pub(crate) fn overlay_unfocus(
        &mut self,
        entry_id: u64,
        options: Option<OverlayUnfocusOptions>,
    ) {
        let Some(entry_index) = self
            .overlay_stack
            .iter()
            .position(|entry| entry.id == entry_id)
        else {
            return;
        };
        let component = self.overlay_stack[entry_index].component.clone();
        let is_focused = self
            .focused_component
            .as_ref()
            .is_some_and(|focused| same_component(focused, &component));
        // Upstream reads the raw (unvalidated) restore state here.
        let restore_state = self.overlay_focus_restore.clone();
        let has_pending_restore = restore_state.overlay_id() == Some(entry_id);
        if !is_focused && !has_pending_restore {
            return;
        }
        if let OverlayFocusRestoreState::Blocked {
            overlay_id,
            component: overlay_component,
            blocked_by,
            ..
        } = &restore_state
            && *overlay_id == entry_id
            && self
                .focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, blocked_by))
        {
            if let Some(options) = options {
                self.overlay_focus_restore = OverlayFocusRestoreState::Blocked {
                    overlay_id: entry_id,
                    component: overlay_component.clone(),
                    blocked_by: blocked_by.clone(),
                    resume: OverlayBlockedFocusResume::FocusTarget(options.target),
                };
            } else {
                self.clear_overlay_focus_restore();
            }
            self.request_render(false);
            return;
        }
        self.clear_overlay_focus_restore_for(entry_id);
        if is_focused || options.is_some() {
            let top_visible = self.get_topmost_visible_overlay();
            let fallback_target = match top_visible {
                Some(index) if self.overlay_stack[index].id != entry_id => {
                    Some(self.overlay_stack[index].component.clone())
                }
                _ => self.overlay_stack[entry_index].pre_focus.clone(),
            };
            let target = match options {
                Some(options) => options.target,
                None => fallback_target,
            };
            self.set_focus(target);
        }
        self.request_render(false);
    }

    /// `hideOverlay` (tui.ts:590-604): hide the topmost overlay and restore
    /// previous focus.
    pub(crate) fn hide_overlay(&mut self) {
        let Some(entry_id) = self.overlay_stack.last().map(|entry| entry.id) else {
            return;
        };
        self.clear_overlay_focus_restore_for(entry_id);
        self.retarget_overlay_pre_focus(entry_id);
        let entry = self.overlay_stack.pop();
        let Some(entry) = entry else { return };
        if self
            .focused_component
            .as_ref()
            .is_some_and(|focused| same_component(focused, &entry.component))
        {
            let top_visible = self
                .get_topmost_visible_overlay()
                .map(|index| self.overlay_stack[index].component.clone());
            self.set_focus(top_visible.or(entry.pre_focus.clone()));
        }
        if self.overlay_stack.is_empty() {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    /// `hasOverlay` (tui.ts:607-609).
    pub(crate) fn has_overlay(&self) -> bool {
        self.overlay_stack
            .iter()
            .any(|entry| self.is_overlay_visible(entry))
    }

    /// `isOverlayFocused` (tui.ts:806-811 @ 9841914, 2e4d23959): the focused
    /// component is a visible overlay. Used by alternate-screen input
    /// routing to defer viewport scrolling to the overlay.
    pub(crate) fn is_overlay_focused(&self) -> bool {
        self.overlay_stack.iter().any(|entry| {
            self.focused_component
                .as_ref()
                .is_some_and(|focused| same_component(focused, &entry.component))
                && self.is_overlay_visible(entry)
        })
    }

    /// `resolveMouseFocusTarget` (tui.ts:813-821 @ 9841914, 71026970a): keep
    /// overlay containers as keyboard focus owners when a nested control is
    /// clicked — the topmost visible overlay containing the component wins.
    pub(crate) fn resolve_mouse_focus_target(
        &self,
        component: &SharedComponent,
    ) -> SharedComponent {
        for entry in self.overlay_stack.iter().rev() {
            if self.is_overlay_visible(entry)
                && TuiBase::contains_component(&entry.component, component)
            {
                return Arc::clone(&entry.component);
            }
        }
        Arc::clone(component)
    }

    /// `isOverlayVisible` (tui.ts:612-618).
    pub(crate) fn is_overlay_visible(&self, entry: &OverlayStackEntry) -> bool {
        if entry.hidden {
            return false;
        }
        if let Some(visible) = entry
            .options
            .as_ref()
            .and_then(|options| options.visible.as_ref())
        {
            // Separate statements: each `terminal()` guard must drop before
            // the next acquisition (std::sync::Mutex is not reentrant).
            let columns = i32::from(self.terminal().columns());
            let rows = i32::from(self.terminal().rows());
            return visible(columns, rows);
        }
        true
    }

    /// `getTopmostVisibleOverlay` (tui.ts:621-630): the visual-frontmost
    /// visible capturing overlay, if any.
    pub(crate) fn get_topmost_visible_overlay(&self) -> Option<usize> {
        let mut topmost: Option<usize> = None;
        for (index, overlay) in self.overlay_stack.iter().enumerate() {
            if overlay
                .options
                .as_ref()
                .is_some_and(|options| options.non_capturing)
                || !self.is_overlay_visible(overlay)
            {
                continue;
            }
            if topmost.is_none_or(|top| overlay.focus_order > self.overlay_stack[top].focus_order) {
                topmost = Some(index);
            }
        }
        topmost
    }

    /// `invalidate` override (tui.ts:632-635).
    pub(crate) fn invalidate(&mut self) {
        for child in &self.children {
            lock_component(child).invalidate();
        }
        for overlay in &self.overlay_stack {
            lock_component(&overlay.component).invalidate();
        }
    }

    /// `setShowHardwareCursor` (tui.ts:346-353).
    pub(crate) fn set_show_hardware_cursor(&mut self, enabled: bool) {
        if self.show_hardware_cursor == enabled {
            return;
        }
        self.show_hardware_cursor = enabled;
        if !enabled {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    /// `setTerminalColorSchemeNotifications` (tui.ts:669-677).
    pub(crate) fn set_terminal_color_scheme_notifications(&mut self, enabled: bool) {
        if self.terminal_color_scheme_notifications_enabled == enabled {
            return;
        }
        self.terminal_color_scheme_notifications_enabled = enabled;
        if !self.stopped {
            self.terminal().write(if enabled {
                "\x1b[?2031h"
            } else {
                "\x1b[?2031l"
            });
        }
    }

    /// `queryCellSize` (tui.ts:679-687): only queried when the terminal
    /// supports images (cell size is only used for image rendering).
    pub(crate) fn query_cell_size(&mut self) {
        if get_capabilities().images.is_none() {
            return;
        }
        self.terminal().write("\x1b[16t");
    }

    /// `get hasOverlayEntries` (tui.ts:358-360 @ 4181f66; made public in
    /// b103937d3): any overlay entries, visible or not.
    pub(crate) fn has_overlay_entries(&self) -> bool {
        !self.overlay_stack.is_empty()
    }

    /// `OverlayHandle.getBounds` body (tui.ts:777-779 @ 9841914): the most
    /// recent rendered bounds for a visible overlay. Rendered layouts only
    /// include on-stack visible overlays and reset every composite — the
    /// same liveness as upstream's entry/bounds check.
    pub(crate) fn overlay_get_bounds(&self, entry_id: u64) -> Option<OverlayBounds> {
        self.rendered_overlay_layouts
            .borrow()
            .iter()
            .find(|layout| layout.entry_id == entry_id)
            .map(|layout| OverlayBounds {
                row: layout.row,
                col: layout.col,
                width: layout.width,
                height: layout.height,
            })
    }

    /// `compositeOverlays` (tui.ts:1036-1095): composite all overlays into
    /// content lines (sorted by focusOrder, higher = on top). Shared by the
    /// main-screen (`doRender`, tui.ts:1291) and alternate-screen
    /// (`doRender`, tui-alt-screen.ts:990) renderers (T31).
    pub(crate) fn composite_overlays(
        &self,
        lines: &[String],
        term_width: i32,
        term_height: i32,
    ) -> Vec<String> {
        if self.overlay_stack.is_empty() {
            // `this.renderedOverlayLayouts = []` (tui.ts:1281 @ 9841914).
            self.rendered_overlay_layouts.borrow_mut().clear();
            return lines.to_vec();
        }
        let mut result = lines.to_vec();

        // Pre-render all visible overlays and calculate positions.
        struct Rendered {
            entry_id: u64,
            component: SharedComponent,
            overlay_lines: Vec<String>,
            row: i32,
            col: i32,
            width: i32,
        }
        let mut rendered: Vec<Rendered> = Vec::new();
        let mut min_lines_needed = result.len() as i32;

        let mut visible_entries: Vec<&OverlayStackEntry> = self
            .overlay_stack
            .iter()
            .filter(|entry| self.is_overlay_visible(entry))
            .collect();
        visible_entries.sort_by_key(|entry| entry.focus_order);
        for entry in visible_entries {
            // Get layout with height=0 first to determine width and maxHeight
            // (width and maxHeight don't depend on overlay height).
            let initial =
                TuiBase::resolve_overlay_layout(entry.options.as_ref(), 0, term_width, term_height);

            // Render component at calculated width; overlays resolve their
            // own fake cursors (tui.ts:1399).
            let mut overlay_lines = self.resolve_fake_cursors(
                lock_component(&entry.component).render(initial.width.max(0) as usize),
            );

            // Apply maxHeight if specified.
            if let Some(max_height) = initial.max_height
                && overlay_lines.len() as i32 > max_height
            {
                overlay_lines.truncate(max_height.max(0) as usize);
            }

            // Get final row/col with the actual overlay height.
            let layout = TuiBase::resolve_overlay_layout(
                entry.options.as_ref(),
                overlay_lines.len() as i32,
                term_width,
                term_height,
            );
            min_lines_needed = min_lines_needed.max(layout.row + overlay_lines.len() as i32);
            rendered.push(Rendered {
                entry_id: entry.id,
                component: Arc::clone(&entry.component),
                overlay_lines,
                row: layout.row,
                col: layout.col,
                width: initial.width,
            });
        }

        // `this.renderedOverlayLayouts = rendered.map(...)` (tui.ts:1316-1322
        // @ 9841914) — focusOrder-sorted bottom→top, consumed back-to-front by
        // mouse dispatch (`dispatchMouseToOverlay`, tui.ts:824-848).
        *self.rendered_overlay_layouts.borrow_mut() = rendered
            .iter()
            .map(|overlay| RenderedOverlayLayout {
                entry_id: overlay.entry_id,
                component: Arc::clone(&overlay.component),
                row: overlay.row,
                col: overlay.col,
                width: overlay.width,
                height: overlay.overlay_lines.len() as i32,
            })
            .collect();

        // Pad to at least terminal height so overlays have screen-relative
        // positions. Excludes maxLinesRendered: the historical high-water mark
        // caused self-reinforcing inflation that pushed content into scrollback
        // on terminal widen.
        let working_height = (result.len() as i32).max(term_height).max(min_lines_needed);
        while (result.len() as i32) < working_height {
            result.push(String::new());
        }

        let viewport_start = 0.max(working_height - term_height);

        // Composite each overlay, back to front (#11584: hiding images per
        // overlay also hides images drawn by overlays below it).
        for rendered_overlay in &rendered {
            hide_images_under_overlay(
                &mut result,
                rendered_overlay.row,
                rendered_overlay.col,
                rendered_overlay.width,
                rendered_overlay.overlay_lines.len() as i32,
                viewport_start,
            );
            for (i, overlay_line) in rendered_overlay.overlay_lines.iter().enumerate() {
                let index = viewport_start + rendered_overlay.row + i as i32;
                if index >= 0 && (index as usize) < result.len() {
                    // Defensive: truncate overlay line to declared width before
                    // compositing (components should already respect width, but
                    // this ensures it).
                    let truncated = if visible_width(overlay_line) as i32 > rendered_overlay.width {
                        slice_by_column(
                            overlay_line,
                            0,
                            rendered_overlay.width.max(0) as usize,
                            true,
                        )
                    } else {
                        overlay_line.clone()
                    };
                    result[index as usize] = composite_tui_line(
                        &result[index as usize],
                        &truncated,
                        rendered_overlay.col,
                        rendered_overlay.width,
                        term_width,
                    );
                }
            }
        }

        result
    }

    /// Make a text line ready for the terminal, except for the
    /// [`SEGMENT_RESET`] that ends it: drop cursor markers and normalize it
    /// (`prepareTextLine`, tui.ts:1587-1597 @ 23b38e60).
    pub(crate) fn prepare_text_line(line: &str) -> String {
        // Cursor markers are internal render metadata and must never reach
        // terminal output.
        if line.contains(CURSOR_MARKER) {
            normalize_terminal_output(&line.replace(CURSOR_MARKER, ""))
        } else {
            normalize_terminal_output(line)
        }
    }

    /// `applyLineResets` (tui.ts:1581-1588 @ 23b38e60): normalize terminal
    /// output and append SGR + OSC 8 reset to every non-image line. Shared by
    /// both renderers (T31).
    pub(crate) fn apply_line_resets(lines: &mut [String]) {
        for line in lines {
            if !is_image_line(line) {
                *line = Self::prepare_text_line(line) + SEGMENT_RESET;
            }
        }
    }

    /// `resolveFakeCursor` (tui.ts:1643-1647 @ 23b38e60): resolve the fake
    /// cursor markers of one line.
    pub(crate) fn resolve_fake_cursor(&self, line: String) -> String {
        resolve_fake_cursor_line(line, self.show_hardware_cursor)
    }

    /// `resolveFakeCursors` (tui.ts:1504-1510): turn fake-cursor markers into
    /// reverse video. With `showHardwareCursor` the focused component's fake
    /// cursor (`CURSOR_MARKER` immediately followed by the marker pair) is
    /// dropped so only the terminal's hardware cursor is drawn (no double
    /// cursor, v1.2.0); unfocused components keep their reverse-video cursor.
    pub(crate) fn resolve_fake_cursors(&self, lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .map(|line| self.resolve_fake_cursor(line))
            .collect()
    }

    /// `extractCursorPosition` (tui.ts:1238-1256): find CURSOR_MARKER in the
    /// visible viewport, strip it, and return its position. Shared by both
    /// renderers (T31).
    pub(crate) fn extract_cursor_position(lines: &mut [String], height: i32) -> Option<CursorPos> {
        // Only scan the bottom `height` lines (visible viewport).
        let viewport_top = 0.max(lines.len() as i32 - height);
        for row in (viewport_top..lines.len() as i32).rev() {
            let line = &lines[row as usize];
            if let Some(marker_index) = line.find(CURSOR_MARKER) {
                // Visual column = width of text before the marker.
                let col = visible_width(&line[..marker_index]) as i32;
                lines[row as usize] = format!(
                    "{}{}",
                    &line[..marker_index],
                    &line[marker_index + CURSOR_MARKER.len()..]
                );
                return Some(CursorPos { row, col });
            }
        }
        None
    }

    /// `TuiBase.start` (tui.ts:691-705 @ 4181f66). The subclass hooks
    /// `beforeTerminalStart` / `afterTerminalStart` (tui.ts:376-378) are
    /// no-ops for the main screen, so the handle calls this directly after
    /// building the terminal callbacks.
    pub(crate) fn start_common(&mut self, on_input: InputHandler, on_resize: ResizeHandler) {
        self.stopped = false;
        // `this.ownsTerminal = true; this.updateSuspendSignalListener()`
        // (tui.ts:1055-1056 @ fb0fe823, #12283): an external SIGTSTP while
        // the TUI owns the terminal runs the suspend handler instead of
        // stopping the process with the terminal in raw mode.
        #[cfg(unix)]
        crate::suspend_signal::on_terminal_start(self as *mut Self as usize);
        self.terminal().start(on_input, on_resize);
        self.terminal().hide_cursor();
        if self.terminal_color_scheme_notifications_enabled {
            self.terminal().write("\x1b[?2031h");
        }
        self.query_cell_size();
        self.request_render(false);
    }

    /// Hide the cursor while running. After `stop()`, the shell owns the
    /// cursor and it must stay visible (`hideTerminalCursor`,
    /// tui.ts:834-836 (definition) / 829 (call) @ b3487650f): an extension can close an overlay during
    /// shutdown, after `stop()` already restored the cursor.
    fn hide_terminal_cursor(&mut self) {
        if !self.stopped {
            self.terminal().hide_cursor();
        }
    }

    /// `TuiBase.stop` common prefix (tui.ts:746-750 @ 4181f66): mark stopped
    /// and disable color scheme notifications. Upstream also cancels the
    /// render timer here; the pending deadline deliberately survives `stop`
    /// instead (see the `tui.rs` header note on stopped render timers).
    pub(crate) fn begin_stop(&mut self) {
        self.stopped = true;
        if self.terminal_color_scheme_notifications_enabled {
            self.terminal().write("\x1b[?2031l");
        }
        // The SIGTSTP listener goes last (tui.ts:1139-1140 @ fb0fe823): a
        // SIGTSTP during the restore above is caught and dropped with the
        // listener, and a child that owns the terminal afterwards is
        // suspended normally.
        #[cfg(unix)]
        crate::suspend_signal::on_terminal_stop(self as *mut Self as usize);
    }

    /// `TuiBase.stop` common tail (tui.ts:752-753 @ 4181f66), run after the
    /// subclass `beforeTerminalStop` hook. The upstream `afterTerminalStop`
    /// hook (tui.ts:382) is a no-op for the main screen.
    pub(crate) fn end_stop(&mut self) {
        self.terminal().show_cursor();
        self.terminal().stop();
    }

    /// Render-deadline check of the throttle schedule (upstream
    /// `scheduleRender` timer body, tui.ts:805-812 @ 4181f66). The caller
    /// runs its `do_render` when this returns true.
    pub(crate) fn take_render_due(&mut self, now: Instant) -> bool {
        let mut schedule = lock_shared(&self.schedule);
        if schedule.requested && schedule.deadline.is_some_and(|deadline| now >= deadline) {
            if self.stopped {
                // Upstream leaves renderRequested set when the timer fires
                // after stop() (tui.ts:753); the deadline persists here and
                // fires after a restart instead (see header note).
                false
            } else {
                schedule.requested = false;
                schedule.deadline = None;
                schedule.latency_pending = false;
                schedule.last_render_at = Some(now);
                // The frame covers every state requested so far (V19-06
                // latest-wins); requests arriving during the render keep
                // their own generation and stay pending.
                schedule.rendered_generation = schedule.requested_generation;
                true
            }
        } else {
            false
        }
    }

    /// Current schedule snapshot (V19-06).
    pub(crate) fn schedule_stats(&self) -> RenderScheduleStats {
        render_schedule_stats(&self.schedule)
    }

    /// Fire expired introspection query timeouts and reap settled entries.
    /// Timeouts fire regardless of stopped, like upstream's `setTimeout`
    /// (tui.ts:1678-1686, 1715).
    pub(crate) fn fire_expired_queries(&mut self, now: Instant) {
        let mut index = 0;
        while index < self.pending_terminal_color_queries.len() {
            let expired = self.pending_terminal_color_queries[index]
                .deadline
                .is_some_and(|deadline| now >= deadline);
            if !expired {
                index += 1;
                continue;
            }
            self.pending_terminal_color_queries[index].deadline = None;
            // Resolve the promise with the replies so far, and keep
            // collecting late replies for `onLateReply` (tui.ts:1481-1484).
            // This also applies after an early DA1: expiring its grace window
            // must not discard a delayed OSC background report (issue #77).
            let colors = terminal_color_query_result(&self.pending_terminal_color_queries[index]);
            if let Some(TerminalColorQueryDelivery::Resolve(sender)) =
                self.pending_terminal_color_queries[index].delivery.take()
            {
                let _ = sender.send(colors);
            }
            self.pending_terminal_color_queries[index].delivery = self
                .pending_terminal_color_queries[index]
                .on_late_reply
                .take()
                .map(TerminalColorQueryDelivery::Late);
            index += 1;
        }
    }

    /// `handleInput` (tui.ts:765-839).
    pub(crate) fn handle_input(&mut self, data: &str) {
        if self.consume_terminal_color_response(data) {
            return;
        }
        if self.consume_terminal_color_scheme_report(data) {
            return;
        }
        self.handle_input_dispatch(data);
    }

    /// The `handleInput` segment after the introspection-query consumption
    /// (tui.ts:827-895): input listeners, cell-size response, debug key, the
    /// overlay focus-restore checks and the focused-component dispatch.
    /// `TuiAltScreen` calls this after its first-position viewport listener
    /// (upstream registers `handleViewportInput` as the first input listener
    /// in its constructor, tui-alt-screen.ts:182).
    pub(crate) fn handle_input_dispatch(&mut self, data: &str) {
        let listener_data;
        let mut data = data;
        if !self.input_listeners.is_empty() {
            let mut current = data.to_string();
            for (_, listener) in &mut self.input_listeners {
                if let Some(result) = listener(&current) {
                    if result.consume {
                        return;
                    }
                    if let Some(replacement) = result.data {
                        current = replacement;
                    }
                }
            }
            if current.is_empty() {
                return;
            }
            listener_data = current;
            data = &listener_data;
        }

        // Consume terminal cell size responses without blocking unrelated input.
        if self.consume_cell_size_response(data) {
            return;
        }

        // Global debug key handler (Shift+Ctrl+D).
        if matches_key(data, "shift+ctrl+d") && self.on_debug.is_some() {
            if let Some(on_debug) = self.on_debug.as_mut() {
                on_debug();
            }
            return;
        }

        // If the focused component is an overlay, verify it's still visible
        // (visibility can change due to terminal resize or visible() callback).
        let focused_overlay_index = self.focused_component.as_ref().and_then(|focused| {
            self.overlay_stack
                .iter()
                .position(|entry| same_component(&entry.component, focused))
        });
        if let Some(index) = focused_overlay_index
            && !self.is_overlay_visible(&self.overlay_stack[index])
        {
            // Focused overlay is no longer visible, redirect to the
            // topmost visible overlay.
            let top_visible = self.get_topmost_visible_overlay();
            if let Some(top_index) = top_visible {
                let component = self.overlay_stack[top_index].component.clone();
                self.set_focus(Some(component));
            } else {
                let pre_focus = self.overlay_stack[index].pre_focus.clone();
                self.set_focus_internal(pre_focus, OverlayFocusRestorePolicy::Preserve);
            }
        }

        let focus_is_overlay = self.focused_component.as_ref().is_some_and(|focused| {
            self.overlay_stack
                .iter()
                .any(|entry| same_component(&entry.component, focused))
        });
        if !focus_is_overlay {
            match self.get_visible_overlay_focus_restore() {
                OverlayFocusRestoreState::Eligible { component, .. } => {
                    self.set_focus(Some(component));
                }
                OverlayFocusRestoreState::Blocked {
                    component,
                    blocked_by,
                    resume,
                    ..
                } if self
                    .focused_component
                    .as_ref()
                    .is_none_or(|focused| !same_component(&blocked_by, focused)) =>
                {
                    match resume {
                        OverlayBlockedFocusResume::RestoreOverlay => {
                            self.set_focus(Some(component));
                        }
                        OverlayBlockedFocusResume::FocusTarget(target) => {
                            self.clear_overlay_focus_restore();
                            self.set_focus(target);
                        }
                    }
                }
                _ => {}
            }
        }

        // Pass input to the focused component (including Ctrl+C); the focused
        // component decides how to handle it. Upstream skips components
        // without a `handleInput` method; here the defaulted trait method is
        // always present (see header note).
        let Some(focused) = self.focused_component.clone() else {
            return;
        };
        // Filter out key release events unless the component opts in.
        let wants_release = lock_component(&focused).wants_key_release();
        if is_key_release(data) && !wants_release {
            return;
        }
        lock_component(&focused).handle_input(data);
        // Keyboard input is latency-sensitive. Avoid the throttled path,
        // where even a zero delay can take a full 16ms tick on Windows
        // (tui.ts:891-893 @ 4181f66, 29d9f087c).
        self.request_immediate_render();
    }

    /// `consumeTerminalColorResponse` (tui.ts:1128-1160). Returns whether the
    /// input belonged to the pending color query (and was consumed).
    pub(crate) fn consume_terminal_color_response(&mut self, data: &str) -> bool {
        if !self.pending_terminal_color_queries.front().is_some() {
            return false;
        }
        if is_device_attributes_response(data) {
            // Terminals answer in order; the DA1 reply closes the oldest
            // query (tui.ts:1133-1136). A DA1 before ANY color reply is not a
            // reliable terminator on a slow/stale pty (issue #77): it can be
            // a leftover reply from the previous process, or the keyboard
            // query's sentinel forwarded after its own counter hit zero. Keep
            // the query pending for a fresh grace window so the OSC replies
            // still reach it; a later DA1 (or the grace deadline) closes it.
            let early_da1 = self
                .pending_terminal_color_queries
                .front()
                .is_some_and(|query| query.replied_count == 0 && query.deadline.is_some());
            if early_da1 {
                if let Some(query) = self.pending_terminal_color_queries.front_mut()
                    && !query.da1_seen
                {
                    query.da1_seen = true;
                    let grace =
                        Instant::now() + crate::terminal::resolve_terminal_color_timeout_ms();
                    query.deadline =
                        Some(query.deadline.map_or(grace, |deadline| deadline.max(grace)));
                }
                return true;
            }
            let Some(mut query) = self.pending_terminal_color_queries.pop_front() else {
                return false;
            };
            complete_terminal_color_query(&mut query);
            return true;
        }

        let Some(response) = parse_osc_color_response(data) else {
            return false;
        };
        let index = match response.target {
            OscColorTarget::Foreground => 0,
            OscColorTarget::Background => 1,
            OscColorTarget::Palette(index) => {
                let index = index as usize;
                if index >= TERMINAL_PALETTE_SIZE {
                    // Out-of-range palette index: parsed, but not part of the
                    // 16-color report (upstream's `target < SIZE` guard).
                    return true;
                }
                2 + index
            }
        };
        let Some(query) = self.pending_terminal_color_queries.front_mut() else {
            return false;
        };
        if query.replied[index] {
            return true;
        }
        let settled_after_early_da1 = query.da1_seen && query.deadline.is_none();
        if query.delivery.is_none() && !settled_after_early_da1 {
            return true;
        }
        // After an early-DA1 grace expiry, delivery and collection have
        // separate lifetimes: an OSC 11 callback must not stop the remaining
        // replies from completing the report and reaping this entry.
        let complete_late_background = query.da1_seen
            && query.deadline.is_none()
            && response.target == OscColorTarget::Background
            && response.rgb.is_some()
            && matches!(query.delivery, Some(TerminalColorQueryDelivery::Late(_)));
        query.replied[index] = true;
        query.replied_count += 1;
        match response.target {
            OscColorTarget::Foreground => query.foreground = response.rgb,
            OscColorTarget::Background => query.background = response.rgb,
            OscColorTarget::Palette(index) => query.palette[index as usize] = response.rgb,
        }
        if complete_late_background {
            // The early DA1 may have been the only terminator. Once its grace
            // window has expired, deliver a delayed background immediately
            // instead of depending on a second DA1 that may never arrive.
            complete_terminal_color_query(query);
        }
        let mut pop_after_complete = false;
        if query.replied_count == TERMINAL_COLOR_REPLY_COUNT {
            // All colors arrived: complete, but normally keep the entry so
            // the trailing DA1 reply still pops the right query
            // (tui.ts:1152-1154). With an early DA1 already consumed there
            // is no trailing reply, so pop immediately.
            complete_terminal_color_query(query);
            pop_after_complete = query.da1_seen;
        }
        if pop_after_complete {
            self.pending_terminal_color_queries.pop_front();
        }
        true
    }

    /// `consumeTerminalColorSchemeReport` (tui.ts:1162-1173).
    pub(crate) fn consume_terminal_color_scheme_report(&mut self, data: &str) -> bool {
        let Some(scheme) = parse_terminal_color_scheme_report(data) else {
            return false;
        };
        for (_, listener) in &mut self.terminal_color_scheme_listeners {
            listener(scheme);
        }
        true
    }

    /// `consumeCellSizeResponse` (tui.ts:877-895). Response format:
    /// `ESC [ 6 ; height ; width t`.
    pub(crate) fn consume_cell_size_response(&mut self, data: &str) -> bool {
        let Some(middle) = data
            .strip_prefix("\x1b[6;")
            .and_then(|rest| rest.strip_suffix('t'))
        else {
            return false;
        };
        let mut parts = middle.split(';');
        let (Some(height), Some(width), None) = (parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        let (Ok(height_px), Ok(width_px)) = (height.parse::<u32>(), width.parse::<u32>()) else {
            return false;
        };
        if height_px == 0 || width_px == 0 {
            return true;
        }

        set_cell_dimensions(CellDimensions {
            width_px: f64::from(width_px),
            height_px: f64::from(height_px),
        });
        // Invalidate all components so images re-render with correct dimensions.
        self.invalidate();
        self.request_render(false);
        true
    }

    /// `resolveOverlayLayout` (tui.ts:901-999).
    pub(crate) fn resolve_overlay_layout(
        options: Option<&OverlayOptions>,
        overlay_height: i32,
        term_width: i32,
        term_height: i32,
    ) -> OverlayLayout {
        // Parse margin (clamp to non-negative).
        let margin = match options.and_then(|options| options.margin) {
            Some(OverlayMarginSpec::Uniform(uniform)) => OverlayMargin {
                top: Some(uniform),
                right: Some(uniform),
                bottom: Some(uniform),
                left: Some(uniform),
            },
            Some(OverlayMarginSpec::Edges(edges)) => edges,
            None => OverlayMargin::default(),
        };
        let margin_top = margin.top.unwrap_or(0).max(0);
        let margin_right = margin.right.unwrap_or(0).max(0);
        let margin_bottom = margin.bottom.unwrap_or(0).max(0);
        let margin_left = margin.left.unwrap_or(0).max(0);

        // Available space after margins.
        let avail_width = 1.max(term_width - margin_left - margin_right);
        let avail_height = 1.max(term_height - margin_top - margin_bottom);

        // === Resolve width ===
        let mut width = parse_size_value(
            options.and_then(|options| options.width.as_ref()),
            term_width,
        )
        .unwrap_or(80.min(avail_width));
        if let Some(min_width) = options.and_then(|options| options.min_width) {
            width = width.max(min_width);
        }
        width = 1.max(width.min(avail_width));

        // === Resolve maxHeight ===
        let mut max_height = parse_size_value(
            options.and_then(|options| options.max_height.as_ref()),
            term_height,
        );
        if let Some(max_height_value) = max_height.as_mut() {
            *max_height_value = 1.max((*max_height_value).min(avail_height));
        }

        // Effective overlay height (may be clamped by maxHeight).
        let effective_height = match max_height {
            Some(max_height) => overlay_height.min(max_height),
            None => overlay_height,
        };

        // === Resolve position ===
        let anchor = options
            .and_then(|options| options.anchor)
            .unwrap_or_default();
        let row = match options.and_then(|options| options.row.as_ref()) {
            // Percentage: 0% = top, 100% = bottom (overlay stays within bounds).
            Some(SizeValue::Percent(percent)) if *percent >= 0.0 && percent.is_finite() => {
                let max_row = 0.max(avail_height - effective_height);
                margin_top + (max_row as f64 * (*percent / 100.0)).floor() as i32
            }
            // Absolute row position.
            Some(SizeValue::Absolute(row)) => *row,
            // Invalid percentage (upstream regex mismatch) falls back to center.
            Some(SizeValue::Percent(_)) => Self::resolve_anchor_row(
                OverlayAnchor::Center,
                effective_height,
                avail_height,
                margin_top,
            ),
            // Anchor-based (default: center).
            None => Self::resolve_anchor_row(anchor, effective_height, avail_height, margin_top),
        };
        let col = match options.and_then(|options| options.col.as_ref()) {
            // Percentage: 0% = left, 100% = right (overlay stays within bounds).
            Some(SizeValue::Percent(percent)) if *percent >= 0.0 && percent.is_finite() => {
                let max_col = 0.max(avail_width - width);
                margin_left + (max_col as f64 * (*percent / 100.0)).floor() as i32
            }
            // Absolute column position.
            Some(SizeValue::Absolute(col)) => *col,
            // Invalid percentage (upstream regex mismatch) falls back to center.
            Some(SizeValue::Percent(_)) => {
                Self::resolve_anchor_col(OverlayAnchor::Center, width, avail_width, margin_left)
            }
            // Anchor-based (default: center).
            None => Self::resolve_anchor_col(anchor, width, avail_width, margin_left),
        };

        // Apply offsets.
        let mut row = row;
        let mut col = col;
        if let Some(offset_y) = options.and_then(|options| options.offset_y) {
            row += offset_y;
        }
        if let Some(offset_x) = options.and_then(|options| options.offset_x) {
            col += offset_x;
        }

        // Clamp to terminal bounds (respecting margins).
        let row = margin_top.max(row.min(term_height - margin_bottom - effective_height));
        let col = margin_left.max(col.min(term_width - margin_right - width));

        OverlayLayout {
            width,
            row,
            col,
            max_height,
        }
    }

    /// `resolveAnchorRow` (tui.ts:1001-1016). `div_euclid` matches JS
    /// `Math.floor((availHeight - height) / 2)` for negative numerators.
    pub(crate) fn resolve_anchor_row(
        anchor: OverlayAnchor,
        height: i32,
        avail_height: i32,
        margin_top: i32,
    ) -> i32 {
        match anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::TopCenter | OverlayAnchor::TopRight => {
                margin_top
            }
            OverlayAnchor::BottomLeft
            | OverlayAnchor::BottomCenter
            | OverlayAnchor::BottomRight => margin_top + avail_height - height,
            OverlayAnchor::LeftCenter | OverlayAnchor::Center | OverlayAnchor::RightCenter => {
                margin_top + (avail_height - height).div_euclid(2)
            }
        }
    }

    /// `resolveAnchorCol` (tui.ts:1018-1033).
    pub(crate) fn resolve_anchor_col(
        anchor: OverlayAnchor,
        width: i32,
        avail_width: i32,
        margin_left: i32,
    ) -> i32 {
        match anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::LeftCenter | OverlayAnchor::BottomLeft => {
                margin_left
            }
            OverlayAnchor::TopRight | OverlayAnchor::RightCenter | OverlayAnchor::BottomRight => {
                margin_left + avail_width - width
            }
            OverlayAnchor::TopCenter | OverlayAnchor::Center | OverlayAnchor::BottomCenter => {
                margin_left + (avail_width - width).div_euclid(2)
            }
        }
    }

    /// Start a single-pass terminal color query (tui.ts:1470-1516): pushes the
    /// pending entry and writes the OSC 10/11/4 + DA1 request.
    pub(crate) fn start_terminal_color_query(
        &mut self,
        deadline: Instant,
        on_late_reply: Option<TerminalColorLateReply>,
        sender: oneshot::Sender<TerminalColors>,
    ) {
        self.pending_terminal_color_queries
            .push_back(PendingTerminalColorQuery {
                foreground: None,
                background: None,
                palette: [None; TERMINAL_PALETTE_SIZE],
                replied: [false; TERMINAL_COLOR_REPLY_COUNT],
                replied_count: 0,
                da1_seen: false,
                delivery: Some(TerminalColorQueryDelivery::Resolve(sender)),
                on_late_reply,
                deadline: Some(deadline),
            });
        self.terminal().write(TERMINAL_COLOR_QUERY);
    }

    /// Rust addition (issue #77 retry): drop in-flight color queries before
    /// submitting a fresh one. A terminal that never answered (no DA1, no
    /// colors) would otherwise leave the old entry at the FIFO head and
    /// steal the retry query's replies.
    pub(crate) fn cancel_terminal_color_queries(&mut self) {
        self.pending_terminal_color_queries.clear();
    }

    /// Earliest deadline among unsettled introspection queries. Their
    /// timeouts fire from [`TuiInner::tick`] regardless of stopped, like
    /// upstream's `setTimeout` (tui.ts:1678-1686, 1715).
    pub(crate) fn next_query_deadline(&self) -> Option<Instant> {
        self.pending_terminal_color_queries
            .iter()
            .filter_map(|query| query.deadline)
            .min()
    }

    /// Whether any unsettled introspection query's deadline expired by `now`
    /// (an expired timeout is pending work; future deadlines are not).
    pub(crate) fn has_expired_query(&self, now: Instant) -> bool {
        self.pending_terminal_color_queries
            .iter()
            .any(|query| query.deadline.is_some_and(|deadline| now >= deadline))
    }
}

#[cfg(test)]
mod schedule_tests {
    //! V19-06 FR-D: latest-wins generations, latency-class promotion and the
    //! adaptive 60/30/20 fps tiers of the render schedule.

    use super::*;

    fn schedule(adaptive: bool) -> Arc<Mutex<RenderSchedule>> {
        Arc::new(Mutex::new(RenderSchedule::new(adaptive)))
    }

    fn advance_to(schedule: &Arc<Mutex<RenderSchedule>>, instant: Instant) {
        lock_shared(schedule).last_render_at = Some(instant);
    }

    #[test]
    fn requests_arriving_while_a_frame_is_pending_are_folded_into_it() {
        let schedule = schedule(true);
        let start = Instant::now();
        schedule_render(&schedule, false, start);
        for _ in 0..499 {
            schedule_render(&schedule, false, start);
        }
        let stats = render_schedule_stats(&schedule);
        assert_eq!(stats.requested_generation, 500);
        assert_eq!(stats.superseded_requests, 499);
        assert_eq!(stats.rendered_generation, 0, "nothing rendered yet");
        // One frame covers the latest state.
        assert!(lock_shared(&schedule).deadline.is_some());
        advance_to(&schedule, start);
        let stats = render_schedule_stats(&schedule);
        assert_eq!(stats.tier_fps, 60, "starts at the baseline tier");
    }

    #[test]
    fn slow_frames_drop_the_tier_and_cheap_frames_recover_it_step_by_step() {
        let schedule = schedule(true);
        record_frame_cost(&schedule, Duration::from_millis(5));
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 60);
        record_frame_cost(&schedule, Duration::from_millis(20));
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 30);
        record_frame_cost(&schedule, Duration::from_millis(40));
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 20);
        record_frame_cost(&schedule, Duration::from_millis(20));
        assert_eq!(
            render_schedule_stats(&schedule).tier_fps,
            20,
            "never jumps back up on a slow frame"
        );
        for _ in 0..RECOVERY_FRAMES {
            record_frame_cost(&schedule, Duration::from_millis(5));
        }
        assert_eq!(
            render_schedule_stats(&schedule).tier_fps,
            30,
            "one tier per recovery run"
        );
        for _ in 0..RECOVERY_FRAMES {
            record_frame_cost(&schedule, Duration::from_millis(5));
        }
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 60);
        assert_eq!(render_schedule_stats(&schedule).tier_changes, 4);
        assert_eq!(
            render_schedule_stats(&schedule).last_frame_cost,
            Duration::from_millis(5)
        );
    }

    #[test]
    fn a_moderately_slow_frame_only_drops_to_30_fps() {
        let schedule = schedule(true);
        record_frame_cost(&schedule, Duration::from_millis(17));
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 30);
        record_frame_cost(&schedule, Duration::from_millis(16));
        assert_eq!(render_schedule_stats(&schedule).tier_fps, 30);
    }

    #[test]
    fn the_disabled_switch_pins_the_baseline_tier() {
        let schedule = schedule(false);
        for _ in 0..10 {
            record_frame_cost(&schedule, Duration::from_millis(40));
        }
        let stats = render_schedule_stats(&schedule);
        assert_eq!(stats.tier_fps, 60);
        assert!(!stats.adaptive);
        assert_eq!(stats.tier_changes, 0);
    }

    #[test]
    fn input_promotion_re_arms_a_pending_frame_with_the_baseline_interval() {
        let schedule = schedule(true);
        record_frame_cost(&schedule, Duration::from_millis(40));
        let start = Instant::now();
        advance_to(&schedule, start);
        schedule_render(&schedule, false, start + Duration::from_millis(1));
        let throttled = lock_shared(&schedule).deadline;
        assert_eq!(
            throttled,
            Some(start + Duration::from_millis(50)),
            "a streaming request waits for the 20 fps interval"
        );
        promote_pending_render(&schedule, start + Duration::from_millis(2));
        let promoted = lock_shared(&schedule).deadline;
        assert_eq!(
            promoted,
            Some(start + Duration::from_millis(16)),
            "an input frame keeps the 16 ms interval"
        );
        assert_eq!(render_schedule_stats(&schedule).latency_promotions, 1);
        // Promotion is idempotent while the frame stays pending.
        promote_pending_render(&schedule, start + Duration::from_millis(3));
        assert_eq!(render_schedule_stats(&schedule).latency_promotions, 1);
        // A later request in the same pending window still gets the baseline.
        schedule_render(&schedule, false, start + Duration::from_millis(4));
        assert_eq!(
            lock_shared(&schedule).deadline,
            Some(start + Duration::from_millis(16))
        );
    }

    #[test]
    fn forced_requests_are_immediate_in_every_tier() {
        let schedule = schedule(true);
        record_frame_cost(&schedule, Duration::from_millis(40));
        let start = Instant::now();
        advance_to(&schedule, start);
        schedule_render(&schedule, true, start + Duration::from_millis(1));
        assert_eq!(
            lock_shared(&schedule).deadline,
            Some(start + Duration::from_millis(1)),
            "message_end/resize/theme/final renders never wait for a tier"
        );
    }
}

#[cfg(test)]
mod fake_cursor_tests {
    use super::*;

    fn focused_line(content: &str) -> String {
        format!(
            "a{CURSOR_MARKER}{}b",
            crate::tui::render_fake_cursor(content)
        )
    }

    #[test]
    fn hardware_cursor_drops_only_the_focused_pair() {
        assert_eq!(
            resolve_fake_cursor_line(focused_line("Z"), true),
            format!("a{CURSOR_MARKER}Zb")
        );
        assert_eq!(
            resolve_fake_cursor_line(focused_line("Z"), false),
            format!("a{CURSOR_MARKER}\x1b[7mZ\x1b[27mb")
        );
    }

    #[test]
    fn unfocused_markers_become_reverse_video_with_hardware_cursor() {
        assert_eq!(
            resolve_fake_cursor_line(crate::tui::render_fake_cursor("Q"), true),
            "\x1b[7mQ\x1b[27m"
        );
    }

    #[test]
    fn truncated_focused_pair_keeps_the_content_until_end_of_line() {
        let truncated = format!("a{CURSOR_MARKER}\x1b_pi:fc\x07Z");
        assert_eq!(
            resolve_fake_cursor_line(truncated, true),
            format!("a{CURSOR_MARKER}Z")
        );
    }

    #[test]
    fn marker_without_fake_pair_is_untouched() {
        let line = format!("a{CURSOR_MARKER}b");
        assert_eq!(resolve_fake_cursor_line(line.clone(), true), line);
    }
}

/// `hideImagesUnderOverlay` (tui.ts @ fb0fe823, #11584): drop image
/// placements that intersect an overlay rectangle (`row` is viewport
/// relative). Terminals draw images above text, so an overlay cannot paint
/// over them. The renderers delete a placement once its line changes and
/// draw it again when the overlay no longer covers it. Images beside the
/// overlay stay; on the row holding such an image's sequence the overlay is
/// not drawn, because `composite_tui_line` passes image lines through.
pub(crate) fn hide_images_under_overlay(
    lines: &mut [String],
    overlay_row: i32,
    overlay_col: i32,
    overlay_width: i32,
    overlay_height: i32,
    viewport_start: i32,
) {
    use crate::terminal_image::{
        get_image_line_extent, get_max_kitty_image_rows, strip_image_sequences,
    };
    if overlay_height == 0 {
        return;
    }
    // Kitty images extend downward, so an image line above the viewport can
    // still reach into it.
    let max_rows = get_max_kitty_image_rows() as i32;
    let start = (viewport_start - max_rows).max(0);
    for index in start..lines.len() as i32 {
        let Some(extent) = get_image_line_extent(&lines[index as usize]) else {
            continue;
        };
        let first_row = index + extent.first_row - viewport_start;
        let last_row = index + extent.last_row - viewport_start;
        let start_col = extent.start_col as i32;
        let end_col = extent.end_col.map(|col| col as i32).unwrap_or(i32::MAX);
        if first_row < overlay_row + overlay_height
            && last_row >= overlay_row
            && start_col < overlay_col + overlay_width
            && end_col > overlay_col
        {
            lines[index as usize] = strip_image_sequences(&lines[index as usize]);
        }
    }
}

#[cfg(test)]
mod overlay_image_tests {
    use super::hide_images_under_overlay;
    use crate::terminal_image::{
        KittyEncodeOptions, KittyImageMetadata, allocate_image_id, encode_kitty,
        register_kitty_image_metadata,
    };

    fn kitty_line(columns: u32, rows: u32) -> String {
        let image_id = allocate_image_id();
        let line = encode_kitty(
            "AAAA",
            &KittyEncodeOptions {
                columns: Some(columns),
                rows: Some(rows),
                image_id: Some(image_id),
                move_cursor: Some(false),
            },
        );
        register_kitty_image_metadata(KittyImageMetadata {
            image_id,
            columns,
            rows,
            width_px: 100.0,
            height_px: 100.0,
        });
        line
    }

    /// #11584 (overlay-terminal-image.test.ts @ fb0fe823): an image an
    /// overlay overlaps by row and column is removed while the overlay is
    /// open (the overlay would otherwise draw under it); an image beside
    /// the overlay — a sidebar — stays visible.
    #[test]
    fn overlay_hides_intersecting_images_and_keeps_beside_ones() {
        let covered = kitty_line(10, 2);
        let beside = kitty_line(4, 2);
        let mut lines = vec![
            format!("text {covered}"),
            String::new(),
            beside.clone(),
            "plain".to_string(),
        ];
        // Overlay at viewport row 0, col 0, 20 wide, 1 tall.
        hide_images_under_overlay(&mut lines, 0, 0, 20, 1, 0);
        assert_eq!(lines[0], "text ", "the covered placement is stripped");
        assert_eq!(lines[2], beside, "the image below the overlay stays");

        // A sidebar overlay on the right (col 30) hides nothing on the left.
        let mut lines = vec![kitty_line(10, 2), beside.clone()];
        hide_images_under_overlay(&mut lines, 0, 30, 10, 2, 0);
        assert!(lines[0].contains("\x1b_G"), "left image stays: {lines:?}");
        assert_eq!(lines[1], beside);

        // A zero-height overlay hides nothing.
        let mut lines = vec![kitty_line(10, 2)];
        hide_images_under_overlay(&mut lines, 0, 0, 80, 0, 0);
        assert!(lines[0].contains("\x1b_G"));
    }

    /// The extent reader and the sequence stripper behind the overlay rule.
    #[test]
    fn image_line_extent_and_strip_cover_kitty_and_iterm2() {
        use crate::terminal_image::{get_image_line_extent, strip_image_sequences};
        let kitty = kitty_line(10, 3);
        let extent = get_image_line_extent(&format!("ab{kitty}")).expect("kitty extent");
        assert_eq!((extent.first_row, extent.last_row), (0, 2));
        assert_eq!((extent.start_col, extent.end_col), (2, Some(12)));
        assert_eq!(strip_image_sequences(&format!("ab{kitty}cd")), "abcd");
        let iterm2 = "\x1b]1337;File=inline=1;width=6;height=2:AAAA\x07";
        let line = format!("x\x1b[2A{iterm2}");
        let extent = get_image_line_extent(&line).expect("iterm2 extent");
        assert_eq!((extent.first_row, extent.last_row), (-2, 0));
        assert_eq!(extent.start_col, 1, "the cursor-up prefix is not text");
        assert_eq!(extent.end_col, Some(7));
        assert_eq!(strip_image_sequences(&line), "x");
    }
}
