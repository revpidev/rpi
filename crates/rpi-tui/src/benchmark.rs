//! Opt-in frame measurements for the V19-00 replay harness.
//!
//! The probe is inert unless `RPI_V19_BENCHMARK_LOG` names an output JSONL
//! file. Pure compute ends before terminal I/O; `terminal_io_ns` is reported
//! separately so a blocked terminal cannot masquerade as layout/paint cost.
//!
//! Every frame record also carries the five R1.2 counter keys of V110-00
//! ([`COUNT_FIELDS`]). A key the running build does not report stays `null`
//! and the judgment script tells "not yet instrumented" apart from a
//! measured zero. V110-05 reports `active_block_lines`, `parse_line_calls`
//! and `highlight_fallbacks` through the accumulating [`note_parse_lines`] /
//! [`note_highlight_fallback`] / [`note_active_block_lines`] (a frame writes
//! all three once any of them fired); V110-06 reports `rewrapped_lines` and
//! `materialized_line_bytes` through [`note_rewrapped_lines`] /
//! [`note_materialized_line_bytes`] (a frame writes both once either fired).
//! V110-08 adds the process-wide [`note_sse_buffer_copies`]: the SSE decoder
//! runs off the render thread, so a frame writes `sse_buffer_copies` (moves
//! of the remaining decoder buffer since the previous frame) whenever a
//! decoder chunk was fed, absent otherwise.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::tui_base::RenderScheduleStats;

const LOG_ENV: &str = "RPI_V19_BENCHMARK_LOG";

#[derive(Default)]
struct Recorder {
    file: Option<File>,
    sequence: u64,
    last_started: Option<Instant>,
}

fn recorder() -> &'static Mutex<Recorder> {
    static RECORDER: OnceLock<Mutex<Recorder>> = OnceLock::new();
    RECORDER.get_or_init(|| Mutex::new(Recorder::default()))
}

pub fn deterministic_frame_index() -> Option<usize> {
    log_path()?;
    let recorder = recorder().lock().unwrap_or_else(|error| error.into_inner());
    Some(recorder.sequence as usize)
}

fn log_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| std::env::var_os(LOG_ENV).map(PathBuf::from))
        .as_ref()
}

/// Whether frames are recorded: a log path is configured, or (tests only)
/// [`enable_probe_for_test`] forced the probe on without a file.
fn probe_enabled() -> bool {
    if log_path().is_some() {
        return true;
    }
    #[cfg(test)]
    {
        FORCE_PROBE.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

#[cfg(test)]
thread_local! {
    /// Test-only probe switch: record frames without a log file.
    static FORCE_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Test-only capture of the last recorded frame event.
    static LAST_FRAME_EVENT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Test-only: force the probe on for the current thread without a log file
/// and reset the captured events.
#[cfg(test)]
pub(crate) fn enable_probe_for_test() {
    FORCE_PROBE.with(|flag| flag.set(true));
    LAST_FRAME_EVENT.with(|slot| *slot.borrow_mut() = None);
}

/// The R1.2 counter keys of each frame record, in report order (design §5.5).
/// `active_block_lines`, `parse_line_calls` and `highlight_fallbacks` are
/// filled by V110-05; `rewrapped_lines` and `materialized_line_bytes` by
/// V110-06 (the preview's re-wrapped lines add to `rewrapped_lines`,
/// V110-07); `sync_traversals` is written by V110-07 on frames where a
/// transcript sync ran (see [`note_sync_traversals`]) and `sse_buffer_copies`
/// by V110-08 on frames preceded by an SSE decoder chunk (see
/// [`note_sse_buffer_copies`]); neither is part of this schema.
pub const COUNT_FIELDS: [&str; 5] = [
    "active_block_lines",
    "parse_line_calls",
    "highlight_fallbacks",
    "rewrapped_lines",
    "materialized_line_bytes",
];

/// Per-frame values of [`COUNT_FIELDS`]. `None` serializes as `null`: the
/// field is defined but not yet instrumented by the running build.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameCounts {
    /// Complete lines of the active (still streaming) block in this frame.
    pub active_block_lines: Option<u64>,
    /// syntect `parse_line` calls made by this frame.
    pub parse_line_calls: Option<u64>,
    /// Whole-block highlight fallbacks taken by this frame.
    pub highlight_fallbacks: Option<u64>,
    /// Complete lines of the active code block this frame wrapped or padded
    /// again although their width/style generation was unchanged (a width or
    /// style change lays every line out again and is not counted), plus
    /// (V110-07) the open line and the completed lines a resumable preview
    /// wrap laid out again after its pause point.
    pub rewrapped_lines: Option<u64>,
    /// Bytes of rendered lines deep-copied on the internal layout path to
    /// assemble frame and block line sets. The one owning copy of the
    /// frozen `Component::render` boundary (`Markdown::render` →
    /// `Vec<String>`) is the R1.2 exception and is not part of this field.
    pub materialized_line_bytes: Option<u64>,
}

/// V110-05 highlighter activity accumulated over one frame by
/// [`note_parse_lines`], [`note_highlight_fallback`] and
/// [`note_active_block_lines`]. Several Markdown components may render in one
/// frame, so the counters add up and the active block line count keeps the
/// largest claim; the three R1.2 fields are written as measured values only
/// when at least one note happened, and stay `null` otherwise.
#[derive(Debug, Default, Clone, Copy)]
struct HighlightActivity {
    parse_line_calls: u64,
    highlight_fallbacks: u64,
    active_block_lines: Option<u64>,
    touched: bool,
}

/// Report syntect `parse_line` calls of the frame being rendered (V110-05).
pub fn note_parse_lines(count: u64) {
    with_frame(|frame, _| {
        frame.highlight.parse_line_calls += count;
        frame.highlight.touched = true;
    });
}

/// Report one whole-block highlight fallback of the frame being rendered
/// (V110-05 R1.2: zero on append-path frames).
pub fn note_highlight_fallback() {
    with_frame(|frame, _| {
        frame.highlight.highlight_fallbacks += 1;
        frame.highlight.touched = true;
    });
}

/// Report the complete line count of the active code block the streaming
/// highlighter served in this frame (V110-05; the judgment script compares
/// it with its own bundle-side derivation).
pub fn note_active_block_lines(lines: u64) {
    with_frame(|frame, _| {
        frame.highlight.active_block_lines = Some(
            frame
                .highlight
                .active_block_lines
                .map_or(lines, |previous| previous.max(lines)),
        );
        frame.highlight.touched = true;
    });
}

/// V110-06 line activity accumulated over one frame by
/// [`note_rewrapped_lines`] and [`note_materialized_line_bytes`]. Several
/// Markdown components may render in one frame, so the counters add up; the
/// two fields are written as measured values only when at least one note
/// happened (a frame with a line cache writes 0, never `null`).
#[derive(Debug, Default, Clone, Copy)]
struct LineActivity {
    rewrapped_lines: u64,
    materialized_line_bytes: u64,
    touched: bool,
}

/// Report complete lines of the active code block that the frame being
/// rendered wrapped or padded again with an unchanged width/style
/// generation (V110-06 R1.2 / R3.2: zero on append frames).
pub fn note_rewrapped_lines(count: u64) {
    with_frame(|frame, _| {
        frame.lines.rewrapped_lines += count;
        frame.lines.touched = true;
    });
}

/// Report bytes of rendered lines the frame being rendered deep-copied on
/// the internal layout path (V110-06 R1.2 / R3.3: the internal path copies
/// none on an append frame).
pub fn note_materialized_line_bytes(bytes: u64) {
    with_frame(|frame, _| {
        frame.lines.materialized_line_bytes += bytes;
        frame.lines.touched = true;
    });
}

/// V110-07 preview activity accumulated over one frame by
/// [`note_preview_rewrapped_lines`]: the resumable wrap of a streaming
/// tool-call preview (`Text::new_with_wrap_state`) counts the open line plus
/// every line the appended bytes completed. Reported through the
/// `rewrapped_lines` key — bounded by the appended lines plus one, never by
/// the text length — and written as a measured value only when a resumed wrap
/// happened in the frame; `materialized_line_bytes` is left to V110-06.
#[derive(Debug, Default, Clone, Copy)]
struct PreviewActivity {
    rewrapped_lines: u64,
    touched: bool,
}

/// Report lines the resumable preview wrap laid out again in the frame being
/// rendered (V110-07 R4.1.1: the open line plus the lines the appended bytes
/// completed).
pub fn note_preview_rewrapped_lines(count: u64) {
    PREVIEW_REWRAPPED_LINES.with(|total| total.set(total.get() + count));
    with_frame(|frame, _| {
        frame.preview.rewrapped_lines += count;
        frame.preview.touched = true;
    });
}

thread_local! {
    /// Cumulative count of preview lines re-wrapped by resumed wraps on this
    /// thread, read by the renderer count-invariant tests of the `rpi` crate
    /// (the frame probe itself is only active inside a frame).
    static PREVIEW_REWRAPPED_LINES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The preview lines re-wrapped by resumed wraps on this thread since the
/// last call (V110-07 R4.1 count invariant; test support, inert otherwise).
pub fn take_preview_rewrapped_lines() -> u64 {
    PREVIEW_REWRAPPED_LINES.with(std::cell::Cell::take)
}

/// Report how many direct children the transcript height indexes examined
/// in the frame being rendered (V110-07 R4.3.1 / R1.2: the count grows with
/// the children that changed — nested documents and untrusted blocks on
/// every frame, registered blocks only when marked — and is 0 on a frame
/// that changed nothing). Written as `sync_traversals` on frames where a
/// sync ran; absent otherwise.
pub fn note_sync_traversals(count: usize) {
    SYNC_TRAVERSALS.with(|slot| slot.set(slot.get() + count as u64));
    with_frame(|frame, _| frame.sync_ran = true);
}

thread_local! {
    /// Sync traversals since the last probe frame started or the last
    /// [`take_sync_traversals`] (V110-07; the frame probe consumes it at the
    /// end of a frame, the count-invariant tests read it directly).
    static SYNC_TRAVERSALS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The children the transcript height indexes examined on this thread since
/// the last frame or the last call (V110-07 R4.3.1 count invariant; test
/// support, inert otherwise).
pub fn take_sync_traversals() -> u64 {
    SYNC_TRAVERSALS.with(std::cell::Cell::take)
}

/// Moves of the SSE decoder's remaining buffer noted since the previous
/// frame (process-wide: the decoder runs on the stream consumer thread).
static SSE_BUFFER_COPIES: AtomicU64 = AtomicU64::new(0);
/// Whether any [`note_sse_buffer_copies`] happened since the previous frame
/// (so a chunk that moved nothing still writes a measured 0).
static SSE_CHUNK_FED: AtomicBool = AtomicBool::new(false);

/// Report the moves of the remaining decoder buffer of an SSE chunk decoded
/// before the frame being rendered (V110-08 R4.4.1 / R1.2: O(1) per chunk —
/// the cursor decoder moves the tail once per chunk). Several chunks may
/// precede one frame; the counts add up and the frame writes the sum.
pub fn note_sse_buffer_copies(count: u64) {
    SSE_BUFFER_COPIES.fetch_add(count, Ordering::Relaxed);
    SSE_CHUNK_FED.store(true, Ordering::Relaxed);
}

fn take_sse_buffer_copies() -> Option<u64> {
    if SSE_CHUNK_FED.swap(false, Ordering::Relaxed) {
        Some(SSE_BUFFER_COPIES.swap(0, Ordering::Relaxed))
    } else {
        None
    }
}

fn count_fields(counts: &FrameCounts) -> serde_json::Map<String, serde_json::Value> {
    serde_json::Map::from_iter([
        (
            COUNT_FIELDS[0].to_owned(),
            serde_json::json!(counts.active_block_lines),
        ),
        (
            COUNT_FIELDS[1].to_owned(),
            serde_json::json!(counts.parse_line_calls),
        ),
        (
            COUNT_FIELDS[2].to_owned(),
            serde_json::json!(counts.highlight_fallbacks),
        ),
        (
            COUNT_FIELDS[3].to_owned(),
            serde_json::json!(counts.rewrapped_lines),
        ),
        (
            COUNT_FIELDS[4].to_owned(),
            serde_json::json!(counts.materialized_line_bytes),
        ),
    ])
}

#[derive(Debug)]
struct FrameTiming {
    mode: &'static str,
    started: Instant,
    layout: Option<Duration>,
    paint: Option<Duration>,
    write_compute: Option<Duration>,
    terminal_io: Duration,
    output_bytes: usize,
    output_hash: Option<u64>,
    /// Render schedule state when the frame started (V19-06 backpressure
    /// report): tier and latest-wins counters.
    backpressure: Option<RenderScheduleStats>,
    /// R1.2 counters of the frame (V110-00 schema; the replace API
    /// [`note_counts`] is kept for callers that set whole fields).
    counts: FrameCounts,
    /// V110-05 highlighter activity (see [`HighlightActivity`]).
    highlight: HighlightActivity,
    /// V110-06 line-cache and assembly activity (see [`LineActivity`]).
    lines: LineActivity,
    /// V110-07 preview wrap activity (see [`PreviewActivity`]).
    preview: PreviewActivity,
    /// Whether a transcript sync ran in the frame (V110-07).
    sync_ran: bool,
    /// Children the transcript height indexes examined in the frame.
    sync_traversals: Option<u64>,
    /// SSE remaining-buffer moves noted since the previous frame (V110-08).
    sse_buffer_copies: Option<u64>,
}

impl FrameTiming {
    fn new(mode: &'static str, started: Instant) -> Self {
        Self {
            mode,
            started,
            layout: None,
            paint: None,
            write_compute: None,
            terminal_io: Duration::ZERO,
            output_bytes: 0,
            output_hash: None,
            backpressure: None,
            counts: FrameCounts::default(),
            highlight: HighlightActivity::default(),
            lines: LineActivity::default(),
            preview: PreviewActivity::default(),
            sync_ran: false,
            sync_traversals: None,
            sse_buffer_copies: None,
        }
    }
}

/// Records the render schedule state of the frame being laid out (V19-06
/// FR-D R5): adaptive tier and latest-wins counters travel with each frame
/// so the throttled replay report can attribute frames to tiers.
pub fn note_backpressure(stats: RenderScheduleStats) {
    with_frame(|frame, _| frame.backpressure = Some(stats));
}

/// Records the R1.2 counters of the frame being rendered (V110-00 schema).
/// The report replaces an earlier one within the same frame, so a renderer
/// that lays out twice reports the final pass; a counter left `None` is
/// written as `null`, never coerced to zero.
pub fn note_counts(counts: FrameCounts) {
    with_frame(|frame, _| frame.counts = counts);
}

thread_local! {
    static ACTIVE_FRAME: RefCell<Option<FrameTiming>> = const { RefCell::new(None) };
}

/// Marks one renderer frame. Nested probes are ignored rather than replacing
/// the outer frame's timestamps.
pub struct FrameProbe {
    active: bool,
}

impl FrameProbe {
    pub fn new(mode: &'static str) -> Self {
        if !probe_enabled() {
            return Self { active: false };
        }
        let active = ACTIVE_FRAME.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.is_some() {
                false
            } else {
                *slot = Some(FrameTiming::new(mode, Instant::now()));
                true
            }
        });
        Self { active }
    }
}

impl Drop for FrameProbe {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let timing = ACTIVE_FRAME.with(|slot| slot.borrow_mut().take());
        if let Some(mut timing) = timing {
            let traversals = SYNC_TRAVERSALS.with(std::cell::Cell::take);
            if traversals > 0 || timing.sync_ran {
                timing.sync_traversals = Some(traversals);
            }
            timing.sse_buffer_copies = take_sse_buffer_copies();
            record(timing);
        }
    }
}

fn with_frame(update: impl FnOnce(&mut FrameTiming, Instant)) {
    ACTIVE_FRAME.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(frame) = slot.as_mut() {
            let now = Instant::now();
            update(frame, now);
        }
    });
}

/// End of component layout/render. If a renderer performs a second layout
/// pass, the mark includes both passes and any intervening search work.
pub fn mark_layout() {
    with_frame(|frame, now| frame.layout = Some(now.saturating_duration_since(frame.started)));
}

/// End of screen paint/compositing, before output-buffer construction.
pub fn mark_paint() {
    with_frame(|frame, now| {
        let start = frame
            .layout
            .map_or(frame.started, |end| frame.started + end);
        frame.paint = Some(now.saturating_duration_since(start));
    });
}

/// Write an output buffer while separating buffer construction from terminal
/// I/O. The first write owns the output hash; later cursor writes only add I/O.
pub fn terminal_write(data: &str, write: impl FnOnce()) {
    let active = ACTIVE_FRAME.with(|slot| slot.borrow().is_some());
    if !active {
        write();
        return;
    }
    with_frame(|frame, now| {
        if frame.write_compute.is_none() {
            let start = match (frame.layout, frame.paint) {
                (Some(layout), Some(paint)) => frame.started + layout + paint,
                (Some(layout), None) => frame.started + layout,
                _ => frame.started,
            };
            frame.write_compute = Some(now.saturating_duration_since(start));
            let mut hasher = DefaultHasher::new();
            data.hash(&mut hasher);
            frame.output_hash = Some(hasher.finish());
            frame.output_bytes = data.len();
        }
    });
    let started = Instant::now();
    write();
    let elapsed = started.elapsed();
    with_frame(|frame, _| frame.terminal_io += elapsed);
}

fn record(frame: FrameTiming) {
    let layout = frame.layout.unwrap_or_default();
    let paint = frame.paint.unwrap_or_default();
    let write_compute = frame.write_compute.unwrap_or_default();
    let pure_compute = layout + paint + write_compute;
    let mut recorder = recorder().lock().unwrap_or_else(|error| error.into_inner());
    if recorder.file.is_none()
        && let Some(path) = log_path()
    {
        recorder.file = File::create(path).ok();
    }
    recorder.sequence += 1;
    let sequence = recorder.sequence;
    let interval = recorder
        .last_started
        .map(|last| frame.started.saturating_duration_since(last));
    recorder.last_started = Some(frame.started);
    let output_hash = frame.output_hash.unwrap_or_else(|| {
        let mut hasher = DefaultHasher::new();
        "".hash(&mut hasher);
        hasher.finish()
    });
    let mut event = json!({
        "type": "frame",
        "sequence": sequence,
        "mode": frame.mode,
        "layout_ns": layout.as_nanos(),
        "paint_ns": paint.as_nanos(),
        "write_compute_ns": write_compute.as_nanos(),
        "pure_compute_ns": pure_compute.as_nanos(),
        "terminal_io_ns": frame.terminal_io.as_nanos(),
        "frame_interval_ns": interval.map(|value| value.as_nanos()),
        "output_bytes": frame.output_bytes,
        "output_hash": format!("{output_hash:016x}"),
        "backpressureTier": frame.backpressure.map(|stats| stats.tier_fps),
        "requestedGenerations": frame.backpressure.map(|stats| stats.requested_generation),
        "renderedGenerations": frame.backpressure.map(|stats| stats.rendered_generation),
        "supersededRequests": frame.backpressure.map(|stats| stats.superseded_requests),
        "latencyPromotions": frame.backpressure.map(|stats| stats.latency_promotions),
        "tierChanges": frame.backpressure.map(|stats| stats.tier_changes),
        "lastFrameCostNs": frame
            .backpressure
            .map(|stats| stats.last_frame_cost.as_nanos()),
    });
    if let Some(object) = event.as_object_mut() {
        object.extend(count_fields(&frame.counts));
        if frame.highlight.touched {
            // V110-05 fields are accumulated across every renderer of the
            // frame; a measured frame writes all three, never a coerced zero.
            object.insert(
                "active_block_lines".to_owned(),
                serde_json::json!(frame.highlight.active_block_lines),
            );
            object.insert(
                "parse_line_calls".to_owned(),
                serde_json::json!(frame.highlight.parse_line_calls),
            );
            object.insert(
                "highlight_fallbacks".to_owned(),
                serde_json::json!(frame.highlight.highlight_fallbacks),
            );
        }
        if let Some(traversals) = frame.sync_traversals {
            object.insert("sync_traversals".to_owned(), serde_json::json!(traversals));
        }
        if let Some(copies) = frame.sse_buffer_copies {
            object.insert("sse_buffer_copies".to_owned(), serde_json::json!(copies));
        }
        if frame.lines.touched {
            // V110-06 fields, likewise.
            object.insert(
                "rewrapped_lines".to_owned(),
                serde_json::json!(frame.lines.rewrapped_lines),
            );
            object.insert(
                "materialized_line_bytes".to_owned(),
                serde_json::json!(frame.lines.materialized_line_bytes),
            );
        }
        if frame.preview.touched {
            // V110-07: the preview's re-wrapped lines add to the same key
            // (the code-block and preview paths never meet in one frame of
            // the suite, and a sum stays within the shared budget).
            let rewrapped = object
                .get("rewrapped_lines")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                + frame.preview.rewrapped_lines;
            object.insert("rewrapped_lines".to_owned(), serde_json::json!(rewrapped));
        }
    }
    #[cfg(test)]
    LAST_FRAME_EVENT.with(|slot| *slot.borrow_mut() = Some(event.to_string()));
    let Some(file) = recorder.file.as_mut() else {
        return;
    };
    // A failed/unwritable log produces no usable baseline: the runner checks
    // for a non-empty complete JSONL sequence and fails closed.
    let _ = writeln!(file, "{event}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_or_unconfigured_probes_are_noops() {
        let probe = FrameProbe::new("regular");
        mark_layout();
        mark_paint();
        terminal_write("not-logged", || {});
        note_counts(FrameCounts {
            active_block_lines: Some(4),
            ..FrameCounts::default()
        });
        drop(probe);
    }

    #[test]
    fn count_fields_are_defined_before_they_are_instrumented() {
        // V110-00: every key exists and an uninstrumented frame writes
        // `null`, so the judgment script cannot mistake it for a measured 0.
        let uninstrumented = count_fields(&FrameCounts::default());
        assert_eq!(uninstrumented.len(), COUNT_FIELDS.len());
        for (key, value) in &uninstrumented {
            assert!(COUNT_FIELDS.contains(&key.as_str()), "{key}");
            assert!(value.is_null(), "{key}: {value}");
        }
        let measured = count_fields(&FrameCounts {
            active_block_lines: Some(39),
            parse_line_calls: Some(6),
            highlight_fallbacks: Some(0),
            rewrapped_lines: Some(0),
            materialized_line_bytes: Some(2048),
        });
        assert_eq!(measured["active_block_lines"], serde_json::json!(39));
        assert_eq!(measured["parse_line_calls"], serde_json::json!(6));
        assert_eq!(measured["highlight_fallbacks"], serde_json::json!(0));
        assert_eq!(measured["rewrapped_lines"], serde_json::json!(0));
        assert_eq!(measured["materialized_line_bytes"], serde_json::json!(2048));
    }

    #[test]
    fn highlight_activity_accumulates_across_renderers_of_one_frame() {
        // V110-05: parse calls and fallbacks add up over every Markdown of the
        // frame, the active block keeps the largest claim, and a frame with
        // no highlighter note leaves the three fields `null` (never 0).
        enable_probe_for_test();
        let probe = FrameProbe::new("regular");
        drop(probe);
        let none: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(none["parse_line_calls"], serde_json::Value::Null);
        let probe = FrameProbe::new("regular");
        note_active_block_lines(12);
        note_parse_lines(2);
        note_active_block_lines(7);
        note_parse_lines(1);
        note_highlight_fallback();
        note_highlight_fallback();
        drop(probe);
        let value =
            serde_json::from_str::<serde_json::Value>(&last_frame_event().expect("frame event"))
                .unwrap();
        assert_eq!(value["active_block_lines"], serde_json::json!(12));
        assert_eq!(value["parse_line_calls"], serde_json::json!(3));
        assert_eq!(value["highlight_fallbacks"], serde_json::json!(2));
        assert_eq!(value["rewrapped_lines"], serde_json::Value::Null);
        let probe = FrameProbe::new("regular");
        note_active_block_lines(0);
        drop(probe);
        let value =
            serde_json::from_str::<serde_json::Value>(&last_frame_event().expect("frame event"))
                .unwrap();
        assert_eq!(
            value["parse_line_calls"],
            serde_json::json!(0),
            "a measured frame writes 0, not null"
        );
        assert_eq!(value["active_block_lines"], serde_json::json!(0));
    }

    #[test]
    fn line_activity_accumulates_across_renderers_of_one_frame() {
        // V110-06: rewrapped lines and materialized bytes add up over every
        // Markdown of the frame, a frame with no note leaves both `null`,
        // and a frame with a note writes both (0 included) — never a
        // coerced zero for an unmeasured frame.
        enable_probe_for_test();
        let probe = FrameProbe::new("regular");
        drop(probe);
        let none: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(none["rewrapped_lines"], serde_json::Value::Null);
        assert_eq!(none["materialized_line_bytes"], serde_json::Value::Null);
        let probe = FrameProbe::new("regular");
        note_rewrapped_lines(0);
        drop(probe);
        let value =
            serde_json::from_str::<serde_json::Value>(&last_frame_event().expect("frame event"))
                .unwrap();
        assert_eq!(value["rewrapped_lines"], serde_json::json!(0));
        assert_eq!(value["materialized_line_bytes"], serde_json::json!(0));
        let probe = FrameProbe::new("regular");
        note_materialized_line_bytes(1200);
        note_rewrapped_lines(3);
        note_materialized_line_bytes(64);
        note_rewrapped_lines(1);
        drop(probe);
        let value =
            serde_json::from_str::<serde_json::Value>(&last_frame_event().expect("frame event"))
                .unwrap();
        assert_eq!(value["rewrapped_lines"], serde_json::json!(4));
        assert_eq!(value["materialized_line_bytes"], serde_json::json!(1264));
    }

    #[test]
    fn preview_activity_reports_through_rewrapped_lines() {
        // V110-07: a resumed preview wrap writes `rewrapped_lines` (the
        // open line plus the completed lines) and leaves the V110-06
        // `materialized_line_bytes` field `null` when no Markdown reported.
        enable_probe_for_test();
        let probe = FrameProbe::new("regular");
        note_preview_rewrapped_lines(2);
        drop(probe);
        let value: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(value["rewrapped_lines"], serde_json::json!(2));
        assert_eq!(value["materialized_line_bytes"], serde_json::Value::Null);
        let probe = FrameProbe::new("regular");
        note_rewrapped_lines(1);
        note_preview_rewrapped_lines(4);
        drop(probe);
        let value: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(value["rewrapped_lines"], serde_json::json!(5));
        assert_eq!(value["materialized_line_bytes"], serde_json::json!(0));
    }

    #[test]
    fn sync_traversals_are_reported_on_frames_that_synced() {
        // V110-07: the count of children the transcript indexes examined is
        // written when a sync ran (0 on a frame that examined nothing) and
        // absent on a frame without a sync.
        enable_probe_for_test();
        let probe = FrameProbe::new("regular");
        drop(probe);
        let none: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert!(none.get("sync_traversals").is_none());
        let probe = FrameProbe::new("regular");
        note_sync_traversals(3);
        note_sync_traversals(0);
        drop(probe);
        let value: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(value["sync_traversals"], serde_json::json!(3));
        assert_eq!(take_sync_traversals(), 0, "the frame consumed the count");
        let probe = FrameProbe::new("regular");
        note_sync_traversals(0);
        drop(probe);
        let value: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(
            value["sync_traversals"],
            serde_json::json!(0),
            "a sync that examined nothing writes 0"
        );
    }

    #[test]
    fn sse_buffer_copies_are_reported_on_frames_after_a_decoder_chunk() {
        // V110-08: the SSE decoder's remaining-buffer moves are process-wide
        // (the decoder runs off the render thread); a frame preceded by a
        // chunk writes the sum (0 when the chunk moved nothing) and a frame
        // without a chunk leaves the key absent.
        enable_probe_for_test();
        let probe = FrameProbe::new("regular");
        drop(probe);
        let none: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert!(none.get("sse_buffer_copies").is_none());
        note_sse_buffer_copies(1);
        note_sse_buffer_copies(0);
        let probe = FrameProbe::new("regular");
        drop(probe);
        let value: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(value["sse_buffer_copies"], serde_json::json!(1));
        let probe = FrameProbe::new("regular");
        drop(probe);
        let consumed: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert!(consumed.get("sse_buffer_copies").is_none());
        note_sse_buffer_copies(0);
        let probe = FrameProbe::new("regular");
        drop(probe);
        let zero: serde_json::Value =
            serde_json::from_str(&last_frame_event().expect("frame event")).unwrap();
        assert_eq!(
            zero["sse_buffer_copies"],
            serde_json::json!(0),
            "a chunk that moved nothing writes a measured 0"
        );
    }

    /// Last recorded frame event (test-only capture hook of `record`).
    fn last_frame_event() -> Option<String> {
        LAST_FRAME_EVENT.with(|slot| slot.borrow().clone())
    }
}
