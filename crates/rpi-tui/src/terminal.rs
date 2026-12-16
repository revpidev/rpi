//! Port of `packages/tui/src/terminal.ts` @ pi 0.82.1 (2efa728).
//!
//! [`Terminal`] trait (upstream `Terminal` interface) + [`ProcessTerminal`]
//! (upstream `ProcessTerminal`): raw mode, stdin reading, Kitty keyboard
//! protocol negotiation with modifyOtherKeys fallback (DA response without a
//! Kitty answer falls back immediately, no startup timeout), bracketed paste,
//! OSC 9;4 taskbar progress, OSC 7501 program status (V17-05, `@ b4afdddf`),
//! and terminal state restore on `stop()`.
//!
//! Intentional differences:
//! - Timed-out CSI fragments are joined with later input (ADR-0053, KI-01).
//!   Upstream v1.7.0 forwards an `ESC[<` mouse-report prefix as soon as its
//!   50ms sequence timeout expires and buffers only the two negotiation
//!   prefixes for 150ms; see [`ProcessTerminal::handle_stdin_data`].
//! - Timers become explicit deadlines, matching `StdinBuffer`
//!   (`stdin_buffer.rs`): the CSI fragment join timer (upstream
//!   `keyboardProtocolBufferFlushTimer`) and the 1s OSC 9;4
//!   progress keepalive (upstream `progressInterval`) are exposed via
//!   [`Terminal::next_flush_deadline`] / [`Terminal::tick`] and driven by the
//!   TUI event loop. [`Terminal::pump`] combines the channel wait, event
//!   dispatch and deadline firing in one call. Deadline semantics match
//!   upstream: `process()`-driven input reschedules, expiry fires once.
//! - Input routing: upstream's `process.stdin.on("data")` /
//!   `process.stdout.on("resize")` wiring becomes a stdin reader thread
//!   (blocking `StdinLock::read` + incremental UTF-8 decode, mirroring Node's
//!   `setEncoding("utf8")` string decoder) that forwards raw chunks over a
//!   `std::sync::mpsc` channel; `pump()` receives them and dispatches to the
//!   `on_input` / `on_resize` callbacks injected into `start()`. A standard
//!   mpsc channel is used instead of `tokio::sync::mpsc` because `pump()` is
//!   synchronous and needs `recv_timeout` keyed to the flush deadlines
//!   (tokio's `blocking_recv` panics inside an async context and has no
//!   timeout variant); tokio is used where the port is genuinely async —
//!   `drain_input()` and the SIGWINCH forwarder.
//! - Resize: on unix, SIGWINCH is forwarded by a tokio task when `start()` is
//!   called inside a tokio runtime; without a runtime no resize events are
//!   delivered. Upstream's Windows console resize events (libuv `resize`)
//!   and the self-SIGWINCH dimension refresh (terminal.ts:44-58 @ 9841914,
//!   `refreshTerminalDimensions`) are not ported — crossterm's
//!   `terminal::size()` queries the ioctl on every call, so dimensions can
//!   never go stale across suspend/resume. Upstream wraps the self-signal in
//!   try/catch because restricted seccomp/LSM policies return EACCES for
//!   `kill(2)` (605a1b038 / #8898) — that crash surface does not exist here
//!   (no self-signal is sent anywhere; the forwarder only *listens* for
//!   SIGWINCH). Preventive clause: if a self-signal refresh is ever
//!   introduced, the send must ignore `Err` returns (EPERM/EACCES), matching
//!   the upstream catch-and-skip semantics (V14-18 FR-D).
//! - Raw mode: the previous state is captured with crossterm's
//!   `is_raw_mode_enabled()` (upstream `process.stdin.isRaw || false`).
//!   Only [`ProcessTerminal::new`] manages the process terminal's raw mode;
//!   the injected-writer constructor ([`ProcessTerminal::with_writer`],
//!   tests/harnesses) never calls `enable_raw_mode`/`disable_raw_mode` —
//!   those resolve the tty through `/dev/tty` (crossterm `tty_fd`) when
//!   stdin is not a tty and could block forever in a non-TTY session with an
//!   accessible controlling tty (observed: the `recovery.rs` panic-hook
//!   tests hung without a pty; `setsid` runs passed instantly).
//!   `process.stdin.pause()` in `stop()` (terminal.ts:446) has no Rust
//!   equivalent: the stdin reader thread is spawned once per process and
//!   lives for the process; `stop()` clears the process-global live sender
//!   slot so bytes read while stopped are discarded. Respawning the reader
//!   per `start()` would leave the previous thread blocked in `read()`,
//!   where it would swallow the first keystroke after a renderer hot-swap
//!   (T32 follow-up fix). The reader is process-global rather than
//!   per-`ProcessTerminal`: per-instance readers leaked one permanently
//!   blocked thread per started terminal (test binaries start dozens), the
//!   first of which also pinned the global `std::io::stdin()` mutex forever,
//!   wedging any later `io::stdin()` consumer in the process — the reader
//!   therefore reads fd 0 directly (see `spawn_stdin_reader`).
//! - Size query: crossterm 0.29's `size()` falls back to spawning
//!   `tput cols`/`tput lines` when the ioctl fails (no controlling tty and
//!   a non-tty stdout) — two PATH-dependent subprocess spawns per `size()`
//!   call, with no timeout, so a broken/stuck `tput` wedges the caller
//!   (observed: the `recovery.rs` panic-hook tests hang forever in no-TTY
//!   environments while PTY runs pass instantly). Upstream has no such
//!   fallback (`process.stdout.columns` is `undefined` off-tty), so the
//!   default query ([`default_query_size`]) only runs the ioctl when stdout
//!   is a terminal and otherwise fails fast into the COLUMNS/LINES/default
//!   chain of `columns()`/`rows()`. The ioctl targets STDOUT itself, like
//!   upstream `process.stdout.columns/rows`, not crossterm's `/dev/tty`
//!   resolution: a stdout pty that is not the controlling terminal (nested
//!   pty harnesses) otherwise sizes the frame for the wrong screen.
//! - Windows `ENABLE_VIRTUAL_TERMINAL_INPUT`: upstream loads a native Node
//!   helper (`win32-console-mode.node`, terminal.ts:338-366); the port
//!   implements the flag itself through the Windows console API
//!   (V17-10 #69; `enable_windows_vt_input`, set after raw mode and
//!   restored on `stop()`), so Shift+Tab reaches the parser as `\x1b[Z`.
//!   Failure stays silent, keeping the helper-unavailable fallback
//!   (plain `\t`).
//! - Native Shift+Enter normalization (Apple Terminal on macOS, all consoles
//!   on Windows — 73dd066ee) is wired exactly like upstream
//!   (`forwardInputSequence`, terminal.ts:317-327 @ 4181f66);
//!   `is_native_modifier_pressed` now queries CoreGraphics on macOS
//!   (V17-10 #69) and keeps the helper-unavailable fallback elsewhere —
//!   Windows uses `GetAsyncKeyState`; other platforms keep the fallback
//!   (see `native_modifiers.rs`; ADR-0004).
//! - `drain_input` observes pending input by consuming and discarding queued
//!   channel events; upstream attaches a side listener that only timestamps
//!   arrivals (terminal.ts:385-389). Both leave the drained bytes unhandled;
//!   the port additionally drops them (the process is exiting).
//! - `drainInput` returns a boxed `Future` (async, tokio sleeps) so the
//!   [`Terminal`] trait stays object-safe.
//! - The write log env var is renamed `RPI_TUI_WRITE_LOG` (ADR-0001; upstream
//!   `PI_TUI_WRITE_LOG`, terminal.ts:112); the timestamped directory filename
//!   uses UTC because no local-timezone crate is a dependency. Internal
//!   protocol writes (negotiation, queries, disable sequences) bypass the
//!   write log exactly like upstream, which calls `process.stdout.write`
//!   directly for them instead of `this.write()`.
//! - Kitty flags parsing saturates at `u32::MAX` instead of using JS doubles;
//!   the only observed property (`flags !== 0`) is preserved.

/// Error codes on stdin, stdout or stderr that mean the terminal is gone
/// (interactive-mode.ts:313-325 @ 23b38e60): EIO (orphaned background
/// process group / writes after hangup), ENOTTY (revoked tty), ENOTCONN and
/// EPIPE (writes after the reader closed; on Windows a dead console host).
fn is_dead_terminal_io_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        if let Some(code) = error.raw_os_error()
            && matches!(
                code,
                libc::EIO | libc::ENOTTY | libc::ENOTCONN | libc::EPIPE
            )
        {
            return true;
        }
    }
    false
}

/// The first dead-terminal I/O error observed on the process terminal, if
/// any. Process-global like the stdin reader thread: the interactive driver
/// takes it and turns it into the bounded `terminal_lost` shutdown.
static TERMINAL_LOST_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn note_slot_error(slot: &std::sync::Mutex<Option<String>>, error: &io::Error) {
    if !is_dead_terminal_io_error(error) {
        return;
    }
    let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if slot.is_none() {
        *slot = Some(error.to_string());
    }
}

/// Record a dead-terminal error from the process-global stdin reader (there is
/// no per-terminal instance on that thread).
fn note_terminal_io_error(error: &io::Error) {
    note_slot_error(&TERMINAL_LOST_ERROR, error);
}

/// Take the recorded dead-terminal I/O error from the process-global stdin
/// reader, if one occurred since the last take.
pub fn take_terminal_lost_error() -> Option<String> {
    TERMINAL_LOST_ERROR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

use std::borrow::Cow;
use std::future::Future;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::mpsc;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::keys::set_kitty_protocol_active;
use crate::native_modifiers::{ModifierKey, is_native_modifier_pressed};
use crate::program_status::{
    PROGRAM_STATUS_QUERY, ProgramStatus, format_program_status, is_program_status_reply,
};
use crate::stdin_buffer::{StdinBuffer, StdinBufferEvent, StdinBufferOptions};

/// `TERMINAL_PROGRESS_KEEPALIVE_MS` (terminal.ts:11).
const TERMINAL_PROGRESS_KEEPALIVE: Duration = Duration::from_millis(1000);
/// `TERMINAL_PROGRESS_ACTIVE_SEQUENCE` (terminal.ts:12).
const TERMINAL_PROGRESS_ACTIVE_SEQUENCE: &str = "\x1b]9;4;3\x07";
/// `TERMINAL_PROGRESS_CLEAR_SEQUENCE` (terminal.ts:13 @ 4181f66, e8a17822d):
/// no parameter separator after the `0` — the trailing `;` form is rejected
/// by strict OSC 9;4 parsers (#7581).
const TERMINAL_PROGRESS_CLEAR_SEQUENCE: &str = "\x1b]9;4;0\x07";
/// `NATIVE_SHIFT_ENTER_SEQUENCE` (terminal.ts:14 @ 4181f66; renamed from
/// `APPLE_TERMINAL_SHIFT_ENTER_SEQUENCE` in 73dd066ee when the Shift+Enter
/// detection generalized to Windows consoles).
const NATIVE_SHIFT_ENTER_SEQUENCE: &str = "\x1b[13;2u";
/// `DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS` (terminal.ts:15):
/// 1 = disambiguate escape codes, 2 = report event types
/// (press/repeat/release), 4 = report alternate keys (shifted key, base
/// layout key).
const DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS: u8 = 7;
/// `KEYBOARD_PROTOCOL_RESPONSE_FRAGMENT_TIMEOUT_MS` (terminal.ts:16): upstream
/// waits 150ms for the rest of a split keyboard-protocol response. ADR-0053
/// (KI-01) keeps one join window for every timed-out CSI fragment; upstream's
/// 150ms is a subset of it, and an orphan fragment is forwarded as input when
/// the window ends instead of after 150ms.
const CSI_FRAGMENT_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
/// ADR-0053: upper bound on a stashed CSI fragment. The longest legitimate
/// CSI (an SGR mouse report, a Kitty key report, a device-attributes reply) is
/// far shorter; a longer tail is forwarded as it is instead of being stashed
/// and grown without bound.
const MAX_CSI_FRAGMENT_BYTES: usize = 64;
/// `PI_TUI_WRITE_LOG` (terminal.ts:112) — Rpi rename (ADR-0001), mirrored
/// from `rpi::core::environment::ENV_TUI_WRITE_LOG` (rpi-tui cannot depend
/// on rpi, coding-standards §2.2).
const ENV_TUI_WRITE_LOG: &str = "RPI_TUI_WRITE_LOG";
/// `PI_PROGRAM_STATUS` (terminal.ts:295) — Rpi rename (ADR-0001): `1` forces
/// OSC 7501 support, `0` disables it, unset probes the terminal.
const ENV_PROGRAM_STATUS: &str = "RPI_PROGRAM_STATUS";

/// `KeyboardProtocolNegotiationSequence` (terminal.ts:19-21).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardProtocolNegotiationSequence {
    /// `{ type: "kitty-flags"; flags: number }`.
    KittyFlags { flags: u32 },
    /// `{ type: "device-attributes" }`.
    DeviceAttributes,
}

/// `parseKeyboardProtocolNegotiationSequence` (terminal.ts:23-34).
pub fn parse_keyboard_protocol_negotiation_sequence(
    sequence: &str,
) -> Option<KeyboardProtocolNegotiationSequence> {
    // /^\x1b\[\?(\d+)u$/ (JS `\d` is ASCII digits). The flags value saturates
    // at u32::MAX for absurdly long digit runs where upstream would produce a
    // large double; only `flags !== 0` is ever observed.
    if let Some(digits) = sequence
        .strip_prefix("\x1b[?")
        .and_then(|rest| rest.strip_suffix('u'))
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        let flags = digits.parse::<u32>().unwrap_or(u32::MAX);
        return Some(KeyboardProtocolNegotiationSequence::KittyFlags { flags });
    }
    // /^\x1b\[\?[\d;]*c$/
    if let Some(middle) = sequence
        .strip_prefix("\x1b[?")
        .and_then(|rest| rest.strip_suffix('c'))
        && middle.bytes().all(|b| b.is_ascii_digit() || b == b';')
    {
        return Some(KeyboardProtocolNegotiationSequence::DeviceAttributes);
    }
    None
}

/// ADR-0053 (KI-01): a CSI sequence that has not reached its final byte —
/// `ESC[` followed only by parameter bytes (0x30-0x3F) and intermediate bytes
/// (0x20-0x2F). Upstream `isKeyboardProtocolNegotiationSequencePrefix`
/// (terminal.ts:36-38) recognizes the two negotiation shapes of this family
/// (`ESC[` and `/^\x1b\[\?[\d;]*$/`); an SGR mouse report's `ESC[<` or
/// `ESC[<4;38;16` is the same kind of incomplete sequence, so every timed-out
/// CSI prefix waits for its tail.
fn is_csi_sequence_fragment(sequence: &str) -> bool {
    sequence
        .strip_prefix("\x1b[")
        .is_some_and(|rest| rest.bytes().all(|byte| (0x20..=0x3f).contains(&byte)))
}

/// ADR-0053: the longest prefix of `data` that can continue a stashed CSI
/// fragment — parameter/intermediate bytes (0x20-0x3F) and, once they end, one
/// final byte (0x40-0x7E). Input that starts with anything else (ESC, another
/// control byte, a non-ASCII byte) cannot continue the fragment.
fn csi_continuation(data: &str) -> &str {
    let bytes = data.as_bytes();
    let mut len = 0;
    while len < bytes.len() && (0x20..=0x3f).contains(&bytes[len]) {
        len += 1;
    }
    if len < bytes.len() && (0x40..=0x7e).contains(&bytes[len]) {
        len += 1;
    }
    &data[..len]
}

/// ADR-0053: whether a complete CSI sequence is one the TUI handles as a
/// unit — a key, a mouse or focus report, a bracketed-paste marker or a
/// keyboard-protocol negotiation reply. Anything else is not joined onto a
/// timed-out fragment: `ESC[` followed by `x` is not a sequence anyone
/// parses, so the fragment goes out first and the keystroke survives.
fn is_recognized_csi_sequence(sequence: &str) -> bool {
    crate::keys::parse_key(sequence).is_some()
        || crate::mouse::is_mouse_sequence(sequence)
        || sequence == crate::mouse::FOCUS_IN
        || sequence == crate::mouse::FOCUS_OUT
        || sequence == crate::stdin_buffer::BRACKETED_PASTE_START
        || sequence == crate::stdin_buffer::BRACKETED_PASTE_END
        || parse_keyboard_protocol_negotiation_sequence(sequence).is_some()
}

/// `isAppleTerminalSession` (terminal.ts:40-42).
pub fn is_apple_terminal_session() -> bool {
    cfg!(target_os = "macos") && std::env::var("TERM_PROGRAM").as_deref() == Ok("Apple_Terminal")
}

/// `DEFAULT_ESCAPE_TIMEOUT_MS` (terminal.ts:118 @ 9841914).
const DEFAULT_ESCAPE_TIMEOUT: Duration = Duration::from_millis(10);
/// `DEFAULT_SSH_ESCAPE_TIMEOUT_MS` (terminal.ts:119 @ 9841914): legacy
/// Alt+key input is ESC plus another byte; high-latency transports need a
/// longer reassembly window.
const DEFAULT_SSH_ESCAPE_TIMEOUT: Duration = Duration::from_millis(100);

/// `resolveEscapeTimeoutMs` (terminal.ts:117-135 @ 9841914, 06ed87167 +
/// 2a95ef70d / #7899): how long to wait for the rest of an escape sequence
/// before dispatching a lone ESC as the Escape key. `RPI_TUI_ESC_TIMEOUT`
/// (ADR-0001 rename of `PI_TUI_ESC_TIMEOUT`) wins when it parses as a finite
/// positive number of milliseconds (JS `Number()` semantics: whitespace is
/// trimmed, garbage is `NaN`); otherwise an SSH session
/// (`SSH_CONNECTION`/`SSH_TTY`) gets 100ms, everything else 10ms.
///
/// The `getenv` seam mirrors upstream's `env` parameter for tests.
pub fn resolve_escape_timeout_ms_with(getenv: impl Fn(&str) -> Option<String>) -> Duration {
    let configured =
        getenv("RPI_TUI_ESC_TIMEOUT").and_then(|value| value.trim().parse::<f64>().ok());
    if let Some(configured) = configured
        && configured.is_finite()
        && configured > 0.0
    {
        // Fractional milliseconds round-trip through `Duration`
        // (`Number("12.5")` stays 12.5 upstream); absurd magnitudes
        // saturate instead of panicking (a JS `setTimeout` of 1e30 simply
        // never fires).
        return Duration::try_from_secs_f64(configured / 1000.0).unwrap_or(Duration::MAX);
    }
    if getenv("SSH_CONNECTION").is_some() || getenv("SSH_TTY").is_some() {
        return DEFAULT_SSH_ESCAPE_TIMEOUT;
    }
    DEFAULT_ESCAPE_TIMEOUT
}

/// `resolveEscapeTimeoutMs()` with the real environment (terminal.ts:235).
pub fn resolve_escape_timeout_ms() -> Duration {
    resolve_escape_timeout_ms_with(|key| std::env::var(key).ok())
}

/// Default terminal-color query timeout for local terminals
/// (theme-controller.ts:25 `TERMINAL_QUERY_TIMEOUT_MS`).
const DEFAULT_COLOR_TIMEOUT: Duration = Duration::from_millis(100);
/// SSH color-query timeout: the same high-latency transport that needs the
/// 100ms SSH escape window also needs a longer OSC 10/11/4 + DA1 round trip
/// (issue #77: a 100ms deadline on a slow pty committed the empty report and
/// dropped every panel background for the whole session).
const DEFAULT_SSH_COLOR_TIMEOUT: Duration = Duration::from_millis(500);
/// Bounds for the environment override: the deadline is added to `Instant`,
/// so an absurd JavaScript-style magnitude must not overflow it.
const MIN_COLOR_TIMEOUT: Duration = Duration::from_millis(10);
const MAX_COLOR_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait for the terminal's color report before treating it as
/// absent. `RPI_TUI_COLOR_TIMEOUT` (milliseconds, JS `Number()` semantics,
/// clamped to 10..5000ms) wins; otherwise SSH (`SSH_CONNECTION`/`SSH_TTY`)
/// gets 500ms and local terminals 100ms.
///
/// The default query timeout is a deliberate rpi extension: upstream
/// (`theme-controller.ts:25 @ b4afdddf`) uses 100ms everywhere, which is too
/// short for a high-latency SSH pty. See ADR-0045.
pub fn resolve_terminal_color_timeout_ms_with(getenv: impl Fn(&str) -> Option<String>) -> Duration {
    let configured =
        getenv("RPI_TUI_COLOR_TIMEOUT").and_then(|value| value.trim().parse::<f64>().ok());
    if let Some(configured) = configured
        && configured.is_finite()
        && configured > 0.0
    {
        let parsed = Duration::try_from_secs_f64(configured / 1000.0)
            .unwrap_or(MAX_COLOR_TIMEOUT)
            .clamp(MIN_COLOR_TIMEOUT, MAX_COLOR_TIMEOUT);
        return parsed;
    }
    if getenv("SSH_CONNECTION").is_some() || getenv("SSH_TTY").is_some() {
        return DEFAULT_SSH_COLOR_TIMEOUT;
    }
    DEFAULT_COLOR_TIMEOUT
}

/// [`resolve_terminal_color_timeout_ms_with`] using the real environment.
pub fn resolve_terminal_color_timeout_ms() -> Duration {
    resolve_terminal_color_timeout_ms_with(|key| std::env::var(key).ok())
}

/// `normalizeNativeShiftEnterInput` (terminal.ts:44-51 @ 4181f66, 73dd066ee).
pub fn normalize_native_shift_enter_input<'a>(
    data: &'a str,
    should_detect_native_shift_enter: bool,
    is_shift_pressed: bool,
) -> Cow<'a, str> {
    if should_detect_native_shift_enter && matches!(data, "\r" | "\x1b\r") && is_shift_pressed {
        return Cow::Borrowed(NATIVE_SHIFT_ENTER_SEQUENCE);
    }
    Cow::Borrowed(data)
}

/// `normalizeAppleTerminalInput` (terminal.ts:53-55 @ 4181f66, 73dd066ee):
/// upstream keeps it as a thin wrapper over `normalizeNativeShiftEnterInput`.
pub fn normalize_apple_terminal_input<'a>(
    data: &'a str,
    is_apple_terminal: bool,
    is_shift_pressed: bool,
) -> Cow<'a, str> {
    normalize_native_shift_enter_input(data, is_apple_terminal, is_shift_pressed)
}

/// Input handler injected into [`Terminal::start`] (upstream `onInput`).
pub type InputHandler = Box<dyn FnMut(&str) + Send>;

/// Resize handler injected into [`Terminal::start`] (upstream `onResize`).
pub type ResizeHandler = Box<dyn FnMut() + Send>;

/// Minimal terminal interface for the TUI (upstream `Terminal`,
/// terminal.ts:52-94).
/// Replace each run of C0/C1 control characters with one space
/// (upstream `replaceControlCharacters`, tui/utils.ts:372-377).
pub fn replace_control_characters(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut in_run = false;
    for character in value.chars() {
        if character.is_control() {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(character);
            in_run = false;
        }
    }
    out
}

pub trait Terminal {
    /// Start the terminal with input and resize handlers (upstream
    /// `start(onInput, onResize)`).
    fn start(&mut self, on_input: InputHandler, on_resize: ResizeHandler);

    /// Stop the terminal and restore state (upstream `stop()`).
    fn stop(&mut self);

    /// Drain stdin before exiting to prevent Kitty key release events from
    /// leaking to the parent shell over slow SSH connections (upstream
    /// `drainInput(maxMs?, idleMs?)`).
    ///
    /// - `max_ms` - maximum time to drain (default: 1000ms)
    /// - `idle_ms` - exit early if no input arrives within this time (default: 50ms)
    ///
    /// The returned future must be polled inside a Tokio runtime context:
    /// the implementation awaits `tokio::time::sleep`, which panics without
    /// one.
    ///
    /// Boxed future so the trait stays object-safe.
    fn drain_input(
        &mut self,
        max_ms: Option<u64>,
        idle_ms: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    /// Blocking [`Terminal::drain_input`] for shutdown paths that cannot
    /// await a future while holding the terminal lock (the interactive
    /// mode calls this before `stop` to discard stale DA/Kitty replies).
    ///
    /// Default no-op for test terminals; the process terminal implements the
    /// same loop with `std::thread::sleep`.
    fn drain_input_blocking(&mut self, _max_ms: Option<u64>, _idle_ms: Option<u64>) {}

    /// Write output to the terminal (upstream `write(data)`).
    fn write(&mut self, data: &str);

    /// Take the dead-terminal I/O error observed by this terminal, if any
    /// (interactive-mode.ts:313-325 @ 23b38e60). Default `None` for test
    /// terminals.
    fn take_terminal_lost_error(&mut self) -> Option<String> {
        None
    }

    /// Terminal dimensions (upstream `get columns()` / `get rows()`).
    fn columns(&self) -> u16;
    fn rows(&self) -> u16;

    /// Whether the Kitty keyboard protocol is active (upstream
    /// `get kittyProtocolActive()`).
    fn kitty_protocol_active(&self) -> bool;

    /// Move cursor up (negative) or down (positive) by N lines (upstream
    /// `moveBy(lines)`).
    fn move_by(&mut self, lines: i32);

    /// Hide the cursor (upstream `hideCursor()`).
    fn hide_cursor(&mut self);
    /// Show the cursor (upstream `showCursor()`).
    fn show_cursor(&mut self);

    /// Clear the current line (upstream `clearLine()`).
    fn clear_line(&mut self);
    /// Clear from cursor to end of screen (upstream `clearFromCursor()`).
    fn clear_from_cursor(&mut self);
    /// Clear the entire screen and move cursor to (0,0) (upstream
    /// `clearScreen()`).
    fn clear_screen(&mut self);

    /// Set the terminal window title (upstream `setTitle(title)`).
    fn set_title(&mut self, title: &str);

    /// Progress indicator (OSC 9;4) (upstream `setProgress(active)`).
    fn set_progress(&mut self, active: bool);

    /// Report what the program is doing (OSC 7501). Sent only to terminals
    /// that support it; the latest status is re-sent when support is
    /// confirmed or the terminal restarts (upstream `setProgramStatus(status)`,
    /// terminal.ts:122-125).
    ///
    /// Additive default no-op: the upstream `Terminal` interface makes the
    /// member mandatory ([BREAKING] for TS implementors), Rust trait objects
    /// keep existing implementations source-compatible; terminals without
    /// OSC 7501 support stay silent exactly like the upstream contract.
    fn set_program_status(&mut self, _status: &ProgramStatus) {}

    /// Rust addition (explicit-deadline replacement for the upstream timers,
    /// see header note): the next instant at which [`Terminal::tick`] has
    /// work to do — StdinBuffer tail flush, CSI fragment join window or
    /// progress keepalive. `None` when no deadline is pending.
    fn next_flush_deadline(&self) -> Option<Instant> {
        None
    }

    /// Rust addition: fire every deadline that has expired by `now`
    /// (StdinBuffer flush routed through negotiation, an expired CSI
    /// fragment window forwarded as plain input, progress keepalive rewrite).
    /// Called by [`Terminal::pump`]; also usable standalone.
    fn tick(&mut self, _now: Instant) {}

    /// Rust addition: wait up to `timeout` (`None` = indefinitely) for a
    /// terminal event, dispatch pending events to the `start()` handlers,
    /// then fire expired deadlines via [`Terminal::tick`]. Returns `true` if
    /// at least one event was dispatched.
    fn pump(&mut self, _timeout: Option<Duration>) -> bool {
        false
    }

    /// Lock-free wait handle for the terminal's event stream, available
    /// after `start`. Lets [`TuiMainScreen::pump`](crate::tui_main_screen::TuiMainScreen::pump) block on
    /// input WITHOUT holding the terminal lock, so the driver's parked wait
    /// cannot starve blocking lockers on other threads (see the
    /// `SharedTerminal` note in tui.rs). `None` for terminals without a
    /// channel-backed event stream (e.g. the virtual test terminal).
    #[doc(hidden)]
    fn event_source(&self) -> Option<TerminalEventSource> {
        None
    }

    /// Dispatch an event previously obtained from the [`Terminal::event_source`]
    /// stream (the [`TuiMainScreen::pump`](crate::tui_main_screen::TuiMainScreen::pump) path).
    #[doc(hidden)]
    fn dispatch_terminal_event(&mut self, event: TerminalEvent) {
        let _ = event;
    }
}

/// Raw events produced by the stdin reader thread / SIGWINCH forwarder and
/// dispatched by [`ProcessTerminal::pump`]. `pub` only so [`TuiMainScreen::pump`]
/// (tui.rs) can wait on the event stream without holding the terminal lock;
/// not part of the supported API.
///
/// [`TuiMainScreen::pump`]: crate::tui_main_screen::TuiMainScreen::pump
#[doc(hidden)]
#[derive(Debug)]
pub enum TerminalEvent {
    /// A chunk of stdin decoded as UTF-8 (upstream `data` event string).
    Input(String),
    /// SIGWINCH (upstream `resize` event).
    Resize,
}

/// Cloneable wait handle for a terminal's event stream (the receiving end of
/// the channel fed by the stdin reader thread / SIGWINCH forwarder). Lets
/// the TUI's driver block on input WITHOUT holding the terminal lock: the
/// driver parks here between frames, and holding a lock across that wait
/// starves blocking lockers on other threads (`std::sync::Mutex` is not
/// FIFO-fair; see the `SharedTerminal` note in tui.rs).
///
/// `pub` only as part of the [`TerminalEvent`] plumbing; not supported API.
#[doc(hidden)]
#[derive(Clone)]
pub struct TerminalEventSource {
    // `Mutex` because `mpsc::Receiver` is `Send` but not `Sync`; the source
    // lives inside `ProcessTerminal`, which must stay `Send` for
    // `drain_input`'s boxed future.
    rx: std::sync::Arc<std::sync::Mutex<mpsc::Receiver<TerminalEvent>>>,
}

impl TerminalEventSource {
    fn new(rx: mpsc::Receiver<TerminalEvent>) -> Self {
        TerminalEventSource {
            rx: std::sync::Arc::new(std::sync::Mutex::new(rx)),
        }
    }

    /// Wait up to `timeout` (`None` = indefinitely) for the next event.
    pub fn wait(&self, timeout: Option<Duration>) -> Option<TerminalEvent> {
        let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        match timeout {
            Some(limit) => rx.recv_timeout(limit).ok(),
            None => rx.recv().ok(),
        }
    }

    /// Take an already-queued event, if any.
    pub fn try_recv(&self) -> Option<TerminalEvent> {
        let rx = self.rx.lock().unwrap_or_else(|e| e.into_inner());
        rx.try_recv().ok()
    }
}

/// Result of [`ProcessTerminal::read_keyboard_protocol_negotiation_sequence`];
/// the upstream `KeyboardProtocolNegotiationSequence | "pending" | undefined`
/// union (terminal.ts:23). `Sequence` carries the full (possibly
/// reassembled) sequence so a not-consumed DA reply can be forwarded whole
/// (terminal.ts:256 `negotiation?.sequence ?? sequence`).
enum NegotiationRead {
    Pending,
    Sequence {
        parsed: KeyboardProtocolNegotiationSequence,
        sequence: String,
    },
    NotNegotiation,
}

/// Process-global live sender slot for the stdin reader thread (see the
/// header note): `start()` installs the starting terminal's channel sender,
/// `stop()` clears it. Global — not per-instance — because the reader is a
/// process singleton; the slot always belongs to the most recently started
/// terminal (production runs exactly one `ProcessTerminal`; the T32 renderer
/// hot-swap reuses it).
static STDIN_SLOT: Mutex<Option<mpsc::Sender<TerminalEvent>>> = Mutex::new(None);

/// Spawns the stdin reader on the first `start()`; later starts reuse it
/// (the reader survives `stop()` so a hot-swap never strands a blocked
/// `read()` that would swallow the first post-swap keystroke).
static STDIN_READER_ONCE: Once = Once::new();

/// The default terminal size query (upstream `get columns()` / `get rows()`
/// read `process.stdout.columns` / `process.stdout.rows`): the winsize of
/// **stdout**, and only when stdout is a terminal. See the header note for
/// why crossterm 0.29's no-tty `tput` subprocess fallback must not run, and
/// why crossterm's own `terminal::size()` is not used here.
fn default_query_size() -> io::Result<(u16, u16)> {
    if io::stdout().is_terminal() {
        stdout_winsize()
    } else {
        Err(io::Error::other("not a tty"))
    }
}

/// `process.stdout.columns/rows` (terminal.ts:553-559): `TIOCGWINSZ` on fd 1.
///
/// Deliberately NOT `crossterm::terminal::size()`: crossterm opens
/// `/dev/tty` first (crossterm 0.29 `terminal/sys/unix.rs:69-76`, falling
/// back to `STDOUT_FILENO` only when `/dev/tty` cannot be opened) and
/// therefore reports the CONTROLLING terminal. When stdout is a pty that is
/// not this process's controlling terminal — a nested pty harness, a wrapper
/// that allocates a pty without `setsid`+`TIOCSCTTY`, some IDE/CI terminals —
/// that is a different screen: the renderer lays out a frame for the wrong
/// height, the transcript eats the dock rows and the editor's content row
/// (where typed characters appear) is pushed off-screen. Upstream reads the
/// stdout tty; this does the same.
#[cfg(unix)]
fn stdout_winsize() -> io::Result<(u16, u16)> {
    winsize_of(libc::STDOUT_FILENO)
}

/// `ioctl(TIOCGWINSZ)` on one descriptor (the shared tail of
/// [`stdout_winsize`], split out so the fd targeting is testable).
#[cfg(unix)]
fn winsize_of(fd: i32) -> io::Result<(u16, u16)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `TIOCGWINSZ` fills the `winsize` struct we own.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) };
    if rc == 0 && size.ws_col > 0 && size.ws_row > 0 {
        Ok((size.ws_col, size.ws_row))
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Windows: crossterm's console query already targets the stdout console
/// buffer (`GetConsoleScreenBufferInfo` on the current output handle), and
/// there is no `/dev/tty` indirection to avoid.
#[cfg(not(unix))]
fn stdout_winsize() -> io::Result<(u16, u16)> {
    crossterm::terminal::size()
}

/// `ENABLE_VIRTUAL_TERMINAL_INPUT` (wincon.h, 0x0200; terminal.ts:420-427
/// @ `b4afdddf`): without it Windows consoles lose modifier state and
/// Shift+Tab arrives as plain `\t` instead of `\x1b[Z`.
#[cfg(any(windows, test))]
const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x0200;

/// Enables [`ENABLE_VIRTUAL_TERMINAL_INPUT`] through the console-mode
/// accessors (upstream `enableWindowsVTInput`, terminal.ts:420-427):
/// returns the previous mode when it was changed, so `stop()` can restore
/// it, and `None` when the flag was already set, the query failed, or the
/// update failed (silent fallback, upstream try/catch). The accessors are
/// injected so the set/restore bookkeeping is testable off-Windows.
#[cfg(any(windows, test))]
fn apply_virtual_terminal_input(
    mut get_mode: impl FnMut() -> Option<u32>,
    mut set_mode: impl FnMut(u32) -> bool,
) -> Option<u32> {
    let previous = get_mode()?;
    let updated = previous | ENABLE_VIRTUAL_TERMINAL_INPUT;
    if updated == previous {
        return None;
    }
    if !set_mode(updated) {
        return None;
    }
    Some(previous)
}

/// Restores a console input mode captured by [`apply_virtual_terminal_input`]
/// (best-effort; a failure leaves the console as-is).
#[cfg(any(windows, test))]
fn restore_virtual_terminal_input(previous: u32, mut set_mode: impl FnMut(u32) -> bool) {
    let _ = set_mode(previous);
}

/// The Windows console API bindings (V17-10 #69): the upstream helper's
/// `enableVirtualTerminalInput` reads and writes the stdin console mode.
#[cfg(windows)]
mod win_console {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    /// The stdin console handle (`None` when detached / invalid).
    fn input_handle() -> Option<HANDLE> {
        // SAFETY: `GetStdHandle` is a trivial accessor with no pointers.
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        Some(handle)
    }

    /// `GetConsoleMode` on the stdin handle.
    pub(super) fn get_input_mode() -> Option<u32> {
        let handle = input_handle()?;
        let mut mode = 0u32;
        // SAFETY: `handle` is a valid console handle and `mode` is a live
        // out-pointer for the call.
        let ok = unsafe { GetConsoleMode(handle, &mut mode) };
        (ok != 0).then_some(mode)
    }

    /// `SetConsoleMode` on the stdin handle.
    pub(super) fn set_input_mode(mode: u32) -> bool {
        let Some(handle) = input_handle() else {
            return false;
        };
        // SAFETY: same as `get_input_mode`.
        unsafe { SetConsoleMode(handle, mode) != 0 }
    }
}

/// Applies the VT-input flag on Windows (upstream
/// `enableWindowsVTInput`, terminal.ts:420-427): silent on failure.
#[cfg(windows)]
fn enable_windows_vt_input() -> Option<u32> {
    apply_virtual_terminal_input(win_console::get_input_mode, win_console::set_input_mode)
}

/// Restores the Windows console input mode (issue #69: "restoring the
/// previous mode on shutdown").
#[cfg(windows)]
fn restore_windows_console_mode(previous: u32) {
    restore_virtual_terminal_input(previous, win_console::set_input_mode);
}

/// Real terminal on process stdin/stdout (upstream `ProcessTerminal`,
/// terminal.ts:99-531), based on crossterm for raw mode and size queries.
///
/// Generic over the output sink so tests can capture the raw byte stream
/// (upstream tests monkey-patch `process.stdout.write` instead); production
/// uses `ProcessTerminal<io::Stdout>` via [`ProcessTerminal::new`].
pub struct ProcessTerminal<W: Write = io::Stdout> {
    out: W,
    write_log_path: Option<PathBuf>,
    /// Whether this instance owns the process terminal's raw-mode state:
    /// `true` for [`ProcessTerminal::new`] (real stdin/stdout), `false` for
    /// [`ProcessTerminal::with_writer`] (test/harness injection). Injected
    /// writers must never call `enable_raw_mode`/`disable_raw_mode`:
    /// crossterm resolves the tty through `/dev/tty` when stdin is not a
    /// tty, which blocks forever in a non-TTY session with an accessible
    /// controlling tty (the `recovery.rs` panic-hook test hang, v0.1.6-rc.5
    /// fix).
    owns_raw_mode: bool,
    was_raw: bool,
    /// Windows console input mode captured before
    /// `ENABLE_VIRTUAL_TERMINAL_INPUT` was added (upstream
    /// `enableWindowsVTInput`, terminal.ts:420-427); restored in `stop()`.
    /// `None` = not Windows / never applied / the flag was already set.
    #[cfg(windows)]
    windows_console_mode: Option<u32>,
    /// Raw mode was toggled by `start()`; guards raw restore in `stop()`
    /// (upstream calls `setRawMode` unconditionally, which is a no-op there
    /// when stdin was never resumed).
    started: bool,
    input_handler: Option<InputHandler>,
    resize_handler: Option<ResizeHandler>,
    kitty_protocol_active: bool,
    modify_other_keys_active: bool,
    keyboard_protocol_pushed: bool,
    /// ADR-0053: the timed-out CSI fragment (`ESC[`, `ESC[?1;2`,
    /// `ESC[<4;38;16`, ...) waiting for the rest of its sequence. Upstream's
    /// `keyboardProtocolNegotiationBuffer` kept only the two negotiation
    /// prefixes; this is the same buffer for every CSI prefix.
    csi_fragment_buffer: String,
    /// When the stashed fragment first timed out: the join window is measured
    /// from there and a continuation does not extend it.
    csi_fragment_since: Option<Instant>,
    /// Explicit-deadline form of the fragment flush timer (upstream
    /// `keyboardProtocolBufferFlushTimer`).
    csi_fragment_flush_deadline: Option<Instant>,
    stdin_buffer: Option<StdinBuffer>,
    /// Explicit-deadline form of `progressInterval`.
    progress_keepalive_deadline: Option<Instant>,
    /// Latest program status, kept across `stop()` so `start()` can report it
    /// again (terminal.ts:165).
    program_status: Option<ProgramStatus>,
    /// Whether the terminal confirmed OSC 7501 support since the last
    /// `start()`, or `RPI_PROGRAM_STATUS=1` (terminal.ts:166-167).
    program_status_supported: bool,
    /// The support query was sent and its DA1 sentinel has not arrived yet
    /// (terminal.ts:169).
    program_status_query_pending: bool,
    /// `RPI_PROGRAM_STATUS` captured at construction (upstream reads
    /// `process.env.PI_PROGRAM_STATUS` at query time; the value cannot change
    /// between construction and `start()` in practice). `None` = probe.
    program_status_env: Option<String>,
    /// DA1 replies owed to keyboard-protocol queries; later DA1 replies
    /// answer other queries and are forwarded (terminal.ts:158).
    pending_keyboard_protocol_device_attributes: u32,
    event_tx: Option<mpsc::Sender<TerminalEvent>>,
    event_rx: Option<TerminalEventSource>,
    resize_task: Option<tokio::task::JoinHandle<()>>,
    /// Terminal size query; injectable so tests can simulate "not a tty"
    /// (upstream tests monkey-patch `process.stdout.columns/rows`).
    /// Defaults to [`default_query_size`]; see the header note for why the
    /// default must not reach crossterm 0.29's no-tty `tput` fallback.
    query_size: fn() -> io::Result<(u16, u16)>,
    /// Dead-terminal write/raw-mode error observed by this terminal instance
    /// (kept per terminal so parallel tests cannot cross-trigger).
    terminal_lost: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl ProcessTerminal<io::Stdout> {
    /// Terminal on process stdin/stdout (upstream `new ProcessTerminal()`).
    pub fn new() -> Self {
        let mut terminal = Self::with_writer(io::stdout());
        terminal.owns_raw_mode = true;
        terminal
    }
}

impl Default for ProcessTerminal<io::Stdout> {
    fn default() -> Self {
        Self::new()
    }
}

impl<W: Write> ProcessTerminal<W> {
    /// Terminal writing to a custom sink (test injection point). The
    /// returned terminal does not manage the process terminal's raw mode
    /// (see `owns_raw_mode`).
    pub fn with_writer(out: W) -> Self {
        Self {
            out,
            write_log_path: resolve_write_log_path(),
            owns_raw_mode: false,
            was_raw: false,
            #[cfg(windows)]
            windows_console_mode: None,
            started: false,
            input_handler: None,
            resize_handler: None,
            kitty_protocol_active: false,
            modify_other_keys_active: false,
            keyboard_protocol_pushed: false,
            csi_fragment_buffer: String::new(),
            csi_fragment_since: None,
            csi_fragment_flush_deadline: None,
            stdin_buffer: None,
            progress_keepalive_deadline: None,
            program_status: None,
            program_status_supported: false,
            program_status_query_pending: false,
            program_status_env: std::env::var(ENV_PROGRAM_STATUS).ok(),
            pending_keyboard_protocol_device_attributes: 0,
            event_tx: None,
            event_rx: None,
            resize_task: None,
            query_size: default_query_size,
            terminal_lost: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Test injection for the size query (upstream tests monkey-patch
    /// `process.stdout.columns/rows`): pins dimensions without touching the
    /// environment, keeping tests off the ioctl / no-tty fallback paths (see
    /// [`default_query_size`]).
    #[cfg(test)]
    pub(crate) fn set_query_size(&mut self, query_size: fn() -> io::Result<(u16, u16)>) {
        self.query_size = query_size;
    }

    /// Upstream `get modifyOtherKeysActive()` (terminal.ts:130-132).
    pub fn modify_other_keys_active(&self) -> bool {
        self.modify_other_keys_active
    }

    /// Query the terminal for Kitty keyboard protocol support and enable it
    /// if available (upstream `queryAndEnableKittyProtocol`,
    /// terminal.ts:299).
    ///
    /// Kitty's progressive enhancement detection requires requesting the
    /// desired flags before querying them. The trailing DA query is a
    /// sentinel supported by terminals that do not know Kitty keyboard
    /// protocol; receiving DA before a Kitty response enables the
    /// modifyOtherKeys fallback without a startup timeout.
    ///
    /// The OSC 7501 program status query shares the DA sentinel: a terminal
    /// that supports it replies before DA. `RPI_PROGRAM_STATUS=1` or `0`
    /// skips the query (terminal.ts:285-299).
    ///
    /// The upstream `process.stdin.on("data", ...)` wiring corresponds to the
    /// reader thread + channel set up in `start()`.
    fn query_and_enable_kitty_protocol(&mut self) {
        // `setupStdinBuffer` (terminal.ts:177-205 → 209-228 @ 9841914):
        // `new StdinBuffer({ escapeTimeout: resolveEscapeTimeoutMs() })`
        // (terminal.ts:235) — only the escape timeout is injected; the
        // sequence timeout stays at the 50ms default (stdin-buffer.ts:23).
        // The upstream `data`/`paste` handlers correspond to
        // `handle_stdin_data` / `route_data_sequence`.
        self.stdin_buffer = Some(StdinBuffer::new(StdinBufferOptions {
            escape_timeout: resolve_escape_timeout_ms(),
            ..StdinBufferOptions::default()
        }));
        self.keyboard_protocol_pushed = true;
        self.pending_keyboard_protocol_device_attributes += 1;
        self.clear_csi_fragment_buffer();
        let program_status_override = self.program_status_env.as_deref();
        self.program_status_supported = program_status_override == Some("1");
        self.program_status_query_pending =
            program_status_override != Some("1") && program_status_override != Some("0");
        let program_status_query = if self.program_status_query_pending {
            PROGRAM_STATUS_QUERY
        } else {
            ""
        };
        // `KITTY_KEYBOARD_PROTOCOL_QUERY` + query + `DEVICE_ATTRIBUTES_QUERY`
        // (terminal.ts:20-21).
        self.write_direct(&format!(
            "\x1b[>{}u\x1b[?u{program_status_query}\x1b[c",
            DESIRED_KITTY_KEYBOARD_PROTOCOL_FLAGS
        ));
        self.write_program_status();
    }

    /// `writeProgramStatus` (terminal.ts:581-584): re-send the latest status
    /// once support is confirmed or the terminal restarts.
    fn write_program_status(&mut self) {
        if self.program_status_supported
            && let Some(status) = self.program_status.clone()
        {
            self.write_direct(&format_program_status(&status));
        }
    }

    /// Blocking stdin reader thread: raw bytes → incremental UTF-8 decode →
    /// the live sender slot (upstream `process.stdin` `data` events after
    /// `setEncoding("utf8")` + `resume()`).
    ///
    /// Spawned once per process on the first `start()` and kept for the
    /// process lifetime. Bytes read while the slot is empty (terminal
    /// stopped) or whose send fails (stale receiver) are discarded — the
    /// reader never exits just because the terminal was stopped, so a later
    /// `start()` (renderer hot-swap) does not leave a zombie thread racing
    /// the live one for stdin.
    ///
    /// Process-global rather than per-`ProcessTerminal`: per-instance
    /// readers leaked one permanently blocked thread per started terminal
    /// (test binaries start dozens), the first of which also pinned the
    /// global `std::io::stdin()` mutex for the process lifetime — wedging
    /// any later `io::stdin()` consumer. On unix the reader therefore reads
    /// fd 0 directly, bypassing that mutex.
    fn spawn_stdin_reader() {
        STDIN_READER_ONCE.call_once(|| {
            let spawned = std::thread::Builder::new()
                .name("rpi-tui-stdin".to_string())
                .spawn(move || {
                    #[cfg(unix)]
                    let mut input = {
                        use std::os::unix::io::FromRawFd;
                        // SAFETY: fd 0 (stdin) is a valid, process-owned
                        // descriptor that outlives this thread; ManuallyDrop
                        // keeps the `File` from closing it on drop. Reading
                        // the fd directly bypasses the global
                        // `std::io::stdin()` mutex, which a process-lifetime
                        // blocking reader must not hold.
                        std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(0) })
                    };
                    #[cfg(not(unix))]
                    let mut input = io::stdin();
                    let mut buf = [0u8; 65_536];
                    let mut pending: Vec<u8> = Vec::new();
                    loop {
                        match input.read(&mut buf) {
                            Ok(0) => break, // EOF
                            Ok(n) => {
                                pending.extend_from_slice(&buf[..n]);
                                let (text, rest) = decode_utf8_incremental(&pending);
                                pending = rest;
                                if !text.is_empty() {
                                    let tx = STDIN_SLOT
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .clone();
                                    if let Some(tx) = tx {
                                        // A send failure means the receiver was
                                        // dropped by `stop()`; discard the bytes.
                                        let _ = tx.send(TerminalEvent::Input(text));
                                    }
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) => {
                                note_terminal_io_error(&error);
                                break;
                            }
                        }
                    }
                });
            // Detach: the thread exits on EOF or read error, and idles (bytes
            // discarded) while the terminal is stopped.
            drop(spawned);
        });
    }

    /// SIGWINCH → channel forwarder (upstream
    /// `process.stdout.on("resize", ...)`). Requires a tokio runtime at
    /// `start()` time; without one, resize events are not delivered (see
    /// header note).
    #[cfg(unix)]
    fn spawn_resize_forwarder(&mut self) {
        let Some(tx) = self.event_tx.clone() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.resize_task = Some(runtime.spawn(async move {
            let Ok(mut sigwinch) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
            else {
                return;
            };
            while sigwinch.recv().await.is_some() {
                if tx.send(TerminalEvent::Resize).is_err() {
                    break;
                }
            }
        }));
    }

    /// Upstream relies on libuv console `resize` events on Windows; no
    /// equivalent is wired in this port (see header note).
    #[cfg(not(unix))]
    fn spawn_resize_forwarder(&mut self) {}

    /// Dispatch one channel event to the registered handlers.
    fn dispatch_event(&mut self, event: TerminalEvent) {
        match event {
            TerminalEvent::Input(data) => self.handle_stdin_data(&data),
            TerminalEvent::Resize => {
                if let Some(handler) = self.resize_handler.as_mut() {
                    handler();
                }
            }
        }
    }

    /// Upstream `stdinDataHandler` (terminal.ts:202-204): pipe stdin data
    /// through the StdinBuffer, then route the emitted events.
    ///
    /// ADR-0053 (KI-01): a stashed CSI fragment is joined with the start of
    /// the new input when that input continues it — parameter/intermediate
    /// bytes and, once they end, one final byte — and the completed sequence
    /// is one the TUI handles as a unit (a key, a mouse or focus report, a
    /// bracketed-paste marker, a negotiation reply). The joined text goes
    /// through the StdinBuffer first, so the report parses exactly as it
    /// would have in one read. Anything else does not continue the fragment:
    /// it goes to the input handler as it is, as before the fix, and the new
    /// input is processed on its own — a keystroke that follows an orphan
    /// fragment is never swallowed into it. A tail that is still incomplete
    /// times out in the StdinBuffer again and is re-stashed under the window
    /// it started.
    fn handle_stdin_data(&mut self, data: &str) {
        let stashed = std::mem::take(&mut self.csi_fragment_buffer);
        self.csi_fragment_flush_deadline = None;
        let input = match Self::join_stashed_fragment(&stashed, data) {
            Some(joined) => joined,
            None => {
                if !stashed.is_empty() {
                    self.flush_stashed_fragment(&stashed);
                }
                data.to_owned()
            }
        };
        let events = match self.stdin_buffer.as_mut() {
            Some(buffer) => buffer.process(&input),
            None => return,
        };
        let emitted = !events.is_empty();
        for event in events {
            match event {
                StdinBufferEvent::Data(sequence) => self.route_data_sequence(&sequence),
                // Re-wrap paste content with bracketed paste markers for the
                // existing editor handling (terminal.ts:195-199).
                StdinBufferEvent::Paste(content) => {
                    if let Some(handler) = self.input_handler.as_mut() {
                        handler(&format!("\x1b[200~{content}\x1b[201~"));
                    }
                }
            }
        }
        // The window stays open only while the fragment is still the one
        // being continued: the StdinBuffer holds a CSI tail and nothing came
        // out of the join. A read that completed the fragment (anything was
        // emitted) ends its window — a tail left behind is a new sequence's
        // prefix and gets a window of its own when it times out.
        let still_continuing = stashed.is_empty()
            || (!emitted
                && self
                    .stdin_buffer
                    .as_ref()
                    .is_some_and(|buffer| is_csi_sequence_fragment(buffer.get_buffer())));
        if !still_continuing {
            self.csi_fragment_since = None;
        }
    }

    /// ADR-0053: the text to hand to the StdinBuffer when `stashed` is a
    /// timed-out CSI fragment and `data` the new input. `None` when there is
    /// nothing to join: no fragment, or input that does not continue it.
    fn join_stashed_fragment(stashed: &str, data: &str) -> Option<String> {
        if stashed.is_empty() {
            return None;
        }
        let continuation = csi_continuation(data);
        if continuation.is_empty() {
            return None;
        }
        // A tail longer than any legitimate CSI is not a fragment to keep:
        // joining it would leave a stash that can only be forwarded whole,
        // under a window that is already over.
        if stashed.len() + continuation.len() > MAX_CSI_FRAGMENT_BYTES {
            return None;
        }
        let complete = (0x40..=0x7e).contains(&continuation.as_bytes()[continuation.len() - 1]);
        if complete && !is_recognized_csi_sequence(&format!("{stashed}{continuation}")) {
            return None;
        }
        Some(format!("{stashed}{data}"))
    }

    /// ADR-0053: the fragment `fragment` cannot be continued by the input at
    /// hand — it reaches the input handler as it is, as before the fix.
    fn flush_stashed_fragment(&mut self, fragment: &str) {
        self.csi_fragment_since = None;
        self.forward_input_sequence(fragment);
    }

    /// Upstream StdinBuffer `data` handler (terminal.ts:238-250): watch for
    /// the OSC 7501 reply and the Kitty protocol response, and forward
    /// everything else as input.
    fn route_data_sequence(&mut self, sequence: &str) {
        if is_program_status_reply(sequence) {
            if self.program_status_query_pending {
                self.program_status_query_pending = false;
                self.program_status_supported = true;
                self.write_program_status();
            }
            return;
        }
        match self.read_keyboard_protocol_negotiation_sequence(sequence) {
            // The rest of a timed-out CSI sequence is stashed for its join
            // window (ADR-0053); the deadline was set when it was stashed.
            NegotiationRead::Pending => {}
            NegotiationRead::Sequence { parsed, sequence } => {
                if !self.handle_keyboard_protocol_negotiation_sequence(parsed) {
                    // `negotiation?.sequence ?? sequence` (terminal.ts:256): a
                    // DA reply that no pending query owes is forwarded whole.
                    self.forward_input_sequence(&sequence);
                }
            }
            NegotiationRead::NotNegotiation => self.forward_input_sequence(sequence),
        }
    }

    /// Upstream `handleKeyboardProtocolNegotiationSequence`
    /// (terminal.ts:228-250); the upstream `undefined → false` case
    /// corresponds to [`NegotiationRead::NotNegotiation`]. Returns whether
    /// the sequence was consumed.
    fn handle_keyboard_protocol_negotiation_sequence(
        &mut self,
        negotiation_sequence: KeyboardProtocolNegotiationSequence,
    ) -> bool {
        self.clear_csi_fragment_buffer();
        if negotiation_sequence == KeyboardProtocolNegotiationSequence::DeviceAttributes {
            if self.pending_keyboard_protocol_device_attributes == 0 {
                return false;
            }
            self.pending_keyboard_protocol_device_attributes -= 1;
            // The last owed DA answers the latest query, which got no program
            // status reply first. Earlier DA replies belong to queries from
            // before a restart (terminal.ts:307-311).
            if self.pending_keyboard_protocol_device_attributes == 0 {
                self.program_status_query_pending = false;
            }
        }
        if let KeyboardProtocolNegotiationSequence::KittyFlags { flags } = negotiation_sequence {
            if flags != 0 {
                self.disable_modify_other_keys();
                if !self.kitty_protocol_active {
                    self.kitty_protocol_active = true;
                    set_kitty_protocol_active(true);
                }
            } else {
                self.enable_modify_other_keys();
            }
            return true;
        }
        if !self.kitty_protocol_active {
            self.enable_modify_other_keys();
        }
        true
    }

    /// Upstream `readKeyboardProtocolNegotiationSequence`
    /// (terminal.ts:252-276), generalized by ADR-0053: every timed-out CSI
    /// prefix waits for its tail, not only the two negotiation prefixes.
    /// [`Self::handle_stdin_data`] joins a stashed fragment with the next
    /// input before anything is routed, so the buffer is normally empty here;
    /// a sequence routed while a fragment is still stashed is not joined —
    /// the fragment goes out first, as before the fix.
    fn read_keyboard_protocol_negotiation_sequence(&mut self, sequence: &str) -> NegotiationRead {
        self.flush_csi_fragment_as_input();

        if let Some(parsed) = parse_keyboard_protocol_negotiation_sequence(sequence) {
            return NegotiationRead::Sequence {
                parsed,
                sequence: sequence.to_string(),
            };
        }
        if is_csi_sequence_fragment(sequence) && sequence.len() <= MAX_CSI_FRAGMENT_BYTES {
            self.stash_csi_fragment(sequence.to_owned());
            return NegotiationRead::Pending;
        }
        // Forwarded as it is (not a CSI prefix, or longer than the cap): no
        // window stays open for it.
        self.csi_fragment_since = None;
        NegotiationRead::NotNegotiation
    }

    /// ADR-0053, upstream `setKeyboardProtocolNegotiationBuffer` +
    /// `scheduleKeyboardProtocolNegotiationBufferFlush` (terminal.ts:278-281,
    /// 376): keep a timed-out CSI fragment until the end of its join window.
    /// A continuation that times out again keeps the window it started with.
    fn stash_csi_fragment(&mut self, fragment: String) {
        let since = self.csi_fragment_since.unwrap_or_else(Instant::now);
        self.csi_fragment_since = Some(since);
        self.csi_fragment_flush_deadline = Some(since + CSI_FRAGMENT_JOIN_TIMEOUT);
        self.csi_fragment_buffer = fragment;
    }

    /// Upstream `clearKeyboardProtocolNegotiationBuffer` (terminal.ts:283-286):
    /// forget the fragment without forwarding it.
    fn clear_csi_fragment_buffer(&mut self) {
        self.csi_fragment_since = None;
        self.csi_fragment_flush_deadline = None;
        self.csi_fragment_buffer.clear();
    }

    /// Upstream `flushKeyboardProtocolNegotiationBufferAsInput`
    /// (terminal.ts:288-293): the window ended, or a newer sequence is routed
    /// while a fragment is stashed — the fragment reaches the input handler
    /// as it is.
    fn flush_csi_fragment_as_input(&mut self) {
        if self.csi_fragment_buffer.is_empty() {
            return;
        }
        let fragment = std::mem::take(&mut self.csi_fragment_buffer);
        self.csi_fragment_since = None;
        self.csi_fragment_flush_deadline = None;
        self.forward_input_sequence(&fragment);
    }

    /// Upstream `forwardInputSequence` (terminal.ts:317-327 @ 4181f66,
    /// 73dd066ee): native Shift+Enter detection applies on Apple Terminal and
    /// on Windows (`process.platform === "win32"` → `cfg!(windows)`).
    fn forward_input_sequence(&mut self, sequence: &str) {
        let Some(handler) = self.input_handler.as_mut() else {
            return;
        };
        let should_detect_native_shift_enter =
            sequence == "\r" && (is_apple_terminal_session() || cfg!(windows));
        let input = normalize_native_shift_enter_input(
            sequence,
            should_detect_native_shift_enter,
            should_detect_native_shift_enter && is_native_modifier_pressed(ModifierKey::Shift),
        );
        handler(&input);
    }

    /// Upstream `enableModifyOtherKeys` (terminal.ts:320-324).
    fn enable_modify_other_keys(&mut self) {
        if self.kitty_protocol_active || self.modify_other_keys_active {
            return;
        }
        self.write_direct("\x1b[>4;2m");
        self.modify_other_keys_active = true;
    }

    /// Upstream `disableModifyOtherKeys` (terminal.ts:326-330).
    fn disable_modify_other_keys(&mut self) {
        if !self.modify_other_keys_active {
            return;
        }
        self.write_direct("\x1b[>4;0m");
        self.modify_other_keys_active = false;
    }

    /// Upstream `clearProgressInterval` (terminal.ts:525-530): returns
    /// whether a keepalive was active.
    fn clear_progress_keepalive(&mut self) -> bool {
        self.progress_keepalive_deadline.take().is_some()
    }

    /// Write to the output sink without touching the write log. Upstream
    /// internal writes call `process.stdout.write` directly; only the public
    /// `write()` appends to the log (terminal.ts:454-463).
    fn write_direct(&mut self, data: &str) {
        if let Err(error) = self.out.write_all(data.as_bytes()) {
            note_slot_error(&self.terminal_lost, &error);
        }
        // Rust's Stdout is line-buffered; escape sequences carry no newline,
        // so flush every write to match Node's immediate stdout writes.
        if let Err(error) = self.out.flush() {
            note_slot_error(&self.terminal_lost, &error);
        }
    }
}

impl<W: Write + Send> Terminal for ProcessTerminal<W> {
    fn start(&mut self, on_input: InputHandler, on_resize: ResizeHandler) {
        self.input_handler = Some(on_input);
        self.resize_handler = Some(on_resize);

        // Save previous state and enable raw mode — process terminals only:
        // an injected writer never mutates the real terminal's mode (see
        // `owns_raw_mode`).
        if self.owns_raw_mode {
            self.was_raw = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
            if let Err(error) = crossterm::terminal::enable_raw_mode() {
                note_slot_error(&self.terminal_lost, &error);
            }
        }
        self.started = true;

        // Enable bracketed paste mode - terminal will wrap pastes in
        // \x1b[200~ ... \x1b[201~.
        self.write_direct("\x1b[?2004h");

        let (tx, rx) = mpsc::channel();
        self.event_tx = Some(tx);
        self.event_rx = Some(TerminalEventSource::new(rx));
        // Publish the new sender to the persistent stdin reader (spawned
        // once per process below); input read before this point is discarded.
        *STDIN_SLOT.lock().unwrap_or_else(|e| e.into_inner()) = self.event_tx.clone();

        // Resize handler wiring (upstream `process.stdout.on("resize")`).
        self.spawn_resize_forwarder();

        // Upstream re-sends SIGWINCH to itself to refresh stale dimensions
        // after suspend/resume (terminal.ts:152-156); crossterm queries the
        // ioctl on every `size()` call, so there is no stale cache to
        // refresh.
        //
        // Upstream `enableWindowsVTInput` (terminal.ts:215-219/420-427):
        // must run AFTER `setRawMode(true)` — raw mode resets the console
        // mode flags. Process terminals only, like raw mode itself.
        #[cfg(windows)]
        if self.owns_raw_mode && self.windows_console_mode.is_none() {
            self.windows_console_mode = enable_windows_vt_input();
        }

        self.query_and_enable_kitty_protocol();
        Self::spawn_stdin_reader();
    }

    fn stop(&mut self) {
        if self.clear_progress_keepalive() {
            self.write_direct(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }

        // Remove the status while stopped, for example after exit or while
        // suspended. start() reports it again (terminal.ts:467-477).
        if self.program_status_supported && self.program_status.is_some() {
            self.write_direct(&format_program_status(&ProgramStatus::clear()));
        }
        self.program_status_supported = false;
        self.program_status_query_pending = false;

        // Disable bracketed paste mode.
        self.write_direct("\x1b[?2004l");

        let should_disable_kitty_protocol =
            self.keyboard_protocol_pushed || self.kitty_protocol_active;
        self.clear_csi_fragment_buffer();

        // Disable Kitty keyboard protocol if not already done by drain_input().
        if should_disable_kitty_protocol {
            self.write_direct("\x1b[<u");
            self.keyboard_protocol_pushed = false;
            self.kitty_protocol_active = false;
            set_kitty_protocol_active(false);
        }
        self.disable_modify_other_keys();

        // Clean up the StdinBuffer (upstream `destroy()`).
        if let Some(mut buffer) = self.stdin_buffer.take() {
            buffer.destroy();
        }

        // Remove event handlers / event sources. The process-global stdin
        // reader slot is cleared FIRST so the persistent reader discards
        // bytes from here on; its in-flight send to the old channel may
        // fail, which it treats as discard.
        *STDIN_SLOT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.input_handler = None;
        self.resize_handler = None;
        if let Some(task) = self.resize_task.take() {
            task.abort();
        }
        self.event_rx = None;
        self.event_tx = None;

        // Upstream pauses stdin to prevent buffered input (e.g. Ctrl+D) from
        // being re-interpreted after raw mode is disabled (terminal.ts:443-446).
        // The persistent reader's cleared slot approximates this: bytes read
        // while stopped are discarded instead of buffered.

        // Restore raw mode state (process terminals only; an injected writer
        // never changed it, see `owns_raw_mode`).
        if self.started {
            if self.owns_raw_mode {
                let raw_result = if self.was_raw {
                    crossterm::terminal::enable_raw_mode()
                } else {
                    crossterm::terminal::disable_raw_mode()
                };
                if let Err(error) = raw_result {
                    note_slot_error(&self.terminal_lost, &error);
                }
            }
            self.started = false;
        }

        // Restore the Windows console input mode AFTER the raw-mode
        // restore (crossterm rewrites the console mode, which would clear
        // the captured flag again) — issue #69.
        #[cfg(windows)]
        if let Some(previous) = self.windows_console_mode.take() {
            restore_windows_console_mode(previous);
        }
    }

    fn drain_input(
        &mut self,
        max_ms: Option<u64>,
        idle_ms: Option<u64>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        // Upstream defaults: `drainInput(maxMs = 1000, idleMs = 50)`.
        let max = Duration::from_millis(max_ms.unwrap_or(1000));
        let idle = Duration::from_millis(idle_ms.unwrap_or(50));
        Box::pin(async move {
            let should_disable_kitty_protocol =
                self.keyboard_protocol_pushed || self.kitty_protocol_active;
            self.clear_csi_fragment_buffer();
            if should_disable_kitty_protocol {
                // Disable Kitty keyboard protocol first so any late key
                // releases do not generate new Kitty escape sequences.
                self.write_direct("\x1b[<u");
                self.keyboard_protocol_pushed = false;
                self.kitty_protocol_active = false;
                set_kitty_protocol_active(false);
            }
            self.disable_modify_other_keys();

            let previous_handler = self.input_handler.take();

            // Upstream attaches a `data` listener that only timestamps
            // arrivals; here queued channel events are consumed and discarded
            // instead (see header note).
            let mut last_data_time = Instant::now();
            let end_time = Instant::now() + max;

            loop {
                if let Some(rx) = &self.event_rx {
                    while rx.try_recv().is_some() {
                        last_data_time = Instant::now();
                    }
                }
                let now = Instant::now();
                let time_left = end_time.saturating_duration_since(now);
                if time_left.is_zero() {
                    break;
                }
                if now.duration_since(last_data_time) >= idle {
                    break;
                }
                tokio::time::sleep(time_left.min(idle)).await;
            }

            self.input_handler = previous_handler;
        })
    }

    fn drain_input_blocking(&mut self, max_ms: Option<u64>, idle_ms: Option<u64>) {
        // Upstream defaults: `drainInput(maxMs = 1000, idleMs = 50)`.
        let max = Duration::from_millis(max_ms.unwrap_or(1000));
        let idle = Duration::from_millis(idle_ms.unwrap_or(50));
        let should_disable_kitty_protocol =
            self.keyboard_protocol_pushed || self.kitty_protocol_active;
        self.clear_csi_fragment_buffer();
        if should_disable_kitty_protocol {
            self.write_direct("\x1b[<u");
            self.keyboard_protocol_pushed = false;
            self.kitty_protocol_active = false;
            set_kitty_protocol_active(false);
        }
        self.disable_modify_other_keys();

        let previous_handler = self.input_handler.take();
        let mut last_data_time = Instant::now();
        let end_time = Instant::now() + max;
        loop {
            if let Some(rx) = &self.event_rx {
                while rx.try_recv().is_some() {
                    last_data_time = Instant::now();
                }
            }
            let now = Instant::now();
            let time_left = end_time.saturating_duration_since(now);
            if time_left.is_zero() || now.duration_since(last_data_time) >= idle {
                break;
            }
            std::thread::sleep(time_left.min(idle));
        }
        self.input_handler = previous_handler;
    }

    fn take_terminal_lost_error(&mut self) -> Option<String> {
        self.terminal_lost
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn write(&mut self, data: &str) {
        self.write_direct(data);
        if let Some(path) = &self.write_log_path {
            // `fs.appendFileSync(writeLogPath, data)`; logging errors ignored.
            let result = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut file| file.write_all(data.as_bytes()));
            let _ = result;
        }
    }

    fn columns(&self) -> u16 {
        // `process.stdout.columns || Number(process.env.COLUMNS) || 80`.
        (self.query_size)()
            .ok()
            .map(|size| size.0)
            .filter(|&columns| columns > 0)
            .or_else(|| env_dimension("COLUMNS"))
            .unwrap_or(80)
    }

    fn rows(&self) -> u16 {
        // `process.stdout.rows || Number(process.env.LINES) || 24`.
        (self.query_size)()
            .ok()
            .map(|size| size.1)
            .filter(|&rows| rows > 0)
            .or_else(|| env_dimension("LINES"))
            .unwrap_or(24)
    }

    fn kitty_protocol_active(&self) -> bool {
        self.kitty_protocol_active
    }

    fn move_by(&mut self, lines: i32) {
        if lines > 0 {
            // Move down.
            self.write_direct(&format!("\x1b[{lines}B"));
        } else if lines < 0 {
            // Move up.
            self.write_direct(&format!("\x1b[{}A", lines.unsigned_abs()));
        }
        // lines == 0: no movement.
    }

    fn hide_cursor(&mut self) {
        self.write_direct("\x1b[?25l");
    }

    fn show_cursor(&mut self) {
        self.write_direct("\x1b[?25h");
    }

    fn clear_line(&mut self) {
        self.write_direct("\x1b[K");
    }

    fn clear_from_cursor(&mut self) {
        self.write_direct("\x1b[J");
    }

    fn clear_screen(&mut self) {
        // Clear screen and move to home (1,1).
        self.write_direct("\x1b[2J\x1b[H");
    }

    fn set_title(&mut self, title: &str) {
        // OSC 0;title BEL - set terminal window title. A BEL/ESC in the title
        // would end the sequence early and send the rest to the terminal as
        // escape sequences (session names come from session files), so each
        // run of C0/C1 controls becomes one space (terminal.ts:600-604).
        self.write_direct(&format!("\x1b]0;{}\x07", replace_control_characters(title)));
    }

    fn set_progress(&mut self, active: bool) {
        if active {
            // OSC 9;4;3 - indeterminate progress.
            self.write_direct(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            if self.progress_keepalive_deadline.is_none() {
                // The upstream `setInterval` keepalive becomes an explicit
                // deadline fired by `tick()`.
                self.progress_keepalive_deadline =
                    Some(Instant::now() + TERMINAL_PROGRESS_KEEPALIVE);
            }
        } else {
            self.clear_progress_keepalive();
            // OSC 9;4;0 - clear progress.
            self.write_direct(TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        }
    }

    fn set_program_status(&mut self, status: &ProgramStatus) {
        // `this.programStatus = status.state === "clear" ? undefined : status`
        // (terminal.ts:576-578).
        self.program_status = if status.state == crate::program_status::ProgramStatusState::Clear {
            None
        } else {
            Some(status.clone())
        };
        if self.program_status_supported {
            self.write_direct(&format_program_status(status));
        }
    }

    fn next_flush_deadline(&self) -> Option<Instant> {
        [
            self.stdin_buffer
                .as_ref()
                .and_then(StdinBuffer::flush_deadline),
            self.csi_fragment_flush_deadline,
            self.progress_keepalive_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn tick(&mut self, now: Instant) {
        // StdinBuffer tail flush: the flushed sequences go through the same
        // negotiation + forwarding path as freshly processed data (upstream
        // stdin-buffer `data` handler, terminal.ts:238-250).
        let flushed = match self.stdin_buffer.as_mut() {
            Some(buffer) => buffer.flush_expired(now),
            None => Vec::new(),
        };
        for sequence in flushed {
            self.route_data_sequence(&sequence);
        }

        // CSI fragment join window ended without a completion (upstream's
        // keyboard-protocol fragment timer callback, terminal.ts:376).
        if self
            .csi_fragment_flush_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.flush_csi_fragment_as_input();
        }

        // OSC 9;4 progress keepalive (upstream `setInterval`,
        // terminal.ts:513-517).
        if self
            .progress_keepalive_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.write_direct(TERMINAL_PROGRESS_ACTIVE_SEQUENCE);
            self.progress_keepalive_deadline = Some(now + TERMINAL_PROGRESS_KEEPALIVE);
        }
    }

    fn pump(&mut self, timeout: Option<Duration>) -> bool {
        let first = match (&self.event_rx, timeout) {
            (Some(rx), Some(limit)) => rx.wait(Some(limit)),
            (Some(rx), None) => rx.wait(None),
            (None, Some(limit)) => {
                // No input source (start() never ran or stop() already ran):
                // still honor the wait so deadline-driven flushing works.
                std::thread::sleep(limit);
                None
            }
            (None, None) => None,
        };

        let mut dispatched = false;
        if let Some(event) = first {
            self.dispatch_event(event);
            dispatched = true;
        }

        // Drain events that queued up behind the first one.
        let mut queued = Vec::new();
        if let Some(rx) = &self.event_rx {
            while let Some(event) = rx.try_recv() {
                queued.push(event);
            }
        }
        for event in queued {
            self.dispatch_event(event);
            dispatched = true;
        }

        self.tick(Instant::now());
        dispatched
    }

    fn event_source(&self) -> Option<TerminalEventSource> {
        self.event_rx.clone()
    }

    fn dispatch_terminal_event(&mut self, event: TerminalEvent) {
        self.dispatch_event(event);
    }
}

/// `Number(process.env.<name>) || undefined` for terminal dimension
/// fallbacks: unparseable/empty (NaN) and zero are falsy upstream and fall
/// through to the default.
fn env_dimension(name: &str) -> Option<u16> {
    std::env::var(name)
        .ok()?
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|&value| value > 0)
}

/// Incremental UTF-8 decode matching Node's `setEncoding("utf8")` string
/// decoder: complete input is appended verbatim, invalid byte sequences
/// become U+FFFD, and an incomplete trailing sequence is held back for the
/// next chunk (second tuple element).
fn decode_utf8_incremental(bytes: &[u8]) -> (String, Vec<u8>) {
    let mut out = String::new();
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                return (out, Vec::new());
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    // The prefix up to `valid_up_to` is valid UTF-8 by
                    // construction.
                    if let Ok(prefix) = std::str::from_utf8(&rest[..valid_up_to]) {
                        out.push_str(prefix);
                    }
                }
                match error.error_len() {
                    Some(len) => {
                        out.push('\u{FFFD}');
                        rest = &rest[valid_up_to + len..];
                    }
                    // Incomplete trailing sequence: hold it for the next chunk.
                    None => return (out, rest[valid_up_to..].to_vec()),
                }
            }
        }
    }
}

/// Upstream `writeLogPath` initializer IIFE (terminal.ts:111-124): unset or
/// empty env disables the log; an existing directory gets a timestamped file
/// inside; anything else (including stat errors) is used as the file path.
fn resolve_write_log_path() -> Option<PathBuf> {
    let env = std::env::var(ENV_TUI_WRITE_LOG)
        .ok()
        .filter(|value| !value.is_empty())?;
    let path = PathBuf::from(env);
    if path.is_dir() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        Some(path.join(format!(
            "tui-{}-{}.log",
            utc_timestamp(secs),
            std::process::id()
        )))
    } else {
        Some(path)
    }
}

/// `YYYY-MM-DD_HH-MM-SS` in UTC (upstream uses local time components; no
/// local-timezone crate is a dependency — see header note).
fn utc_timestamp(secs_since_epoch: u64) -> String {
    let days = (secs_since_epoch / 86_400) as i64;
    let secs_of_day = secs_since_epoch % 86_400;
    let (hour, minute, second) = (
        secs_of_day / 3600,
        secs_of_day % 3600 / 60,
        secs_of_day % 60,
    );
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097) as u64; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1; // [1, 31]
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }; // [1, 12]
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Upstream tests monkey-patch `process.stdout.write` to capture chunks;
    /// here the writer is injected. Each `write` call is one captured entry,
    /// mirroring the upstream `writes: string[]`.
    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<String>>>);

    impl SharedWriter {
        fn writes(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // --- normalizeNativeShiftEnterInput (upstream describe
    //     "normalizeNativeShiftEnterInput", terminal.test.ts @ 4181f66, 73dd066ee) ---

    // --- resolveEscapeTimeoutMs (terminal.ts:117-135 @ 9841914, 06ed87167 +
    //     2a95ef70d / #7899; V14-18 FR-E R1) ---

    fn env_map<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        }
    }
    #[test]
    fn resolve_escape_timeout_defaults_to_10ms() {
        assert_eq!(
            resolve_escape_timeout_ms_with(|_| None),
            Duration::from_millis(10)
        );
    }

    #[test]
    fn resolve_escape_timeout_env_wins_when_finite_positive() {
        let env = env_map(&[("RPI_TUI_ESC_TIMEOUT", "100")]);
        assert_eq!(
            resolve_escape_timeout_ms_with(env),
            Duration::from_millis(100)
        );
        // Fractional and whitespace-padded values pass through JS `Number()`.
        let env = env_map(&[("RPI_TUI_ESC_TIMEOUT", " 12.5 ")]);
        assert_eq!(
            resolve_escape_timeout_ms_with(env),
            Duration::from_micros(12_500)
        );
        // The env override beats the SSH detection.
        let env = env_map(&[
            ("RPI_TUI_ESC_TIMEOUT", "25"),
            ("SSH_CONNECTION", "10.0.0.1 5555 10.0.0.2 22"),
        ]);
        assert_eq!(
            resolve_escape_timeout_ms_with(env),
            Duration::from_millis(25)
        );
    }

    #[test]
    fn resolve_escape_timeout_ignores_invalid_values() {
        // 0 / negative / garbage / non-finite are not finite positives.
        for value in ["0", "-5", "", "abc", "1e999", "NaN"] {
            let pairs = [("RPI_TUI_ESC_TIMEOUT", value)];
            let env = env_map(&pairs);
            assert_eq!(
                resolve_escape_timeout_ms_with(env),
                Duration::from_millis(10),
                "value {value:?} must fall through to the default"
            );
        }
    }

    #[test]
    fn resolve_escape_timeout_ssh_gets_100ms() {
        for key in ["SSH_CONNECTION", "SSH_TTY"] {
            let pairs = [(key, "/dev/pts/3")];
            let env = env_map(&pairs);
            assert_eq!(
                resolve_escape_timeout_ms_with(env),
                Duration::from_millis(100),
                "SSH indicator {key} must raise the timeout"
            );
        }
    }

    // --- resolveTerminalColorTimeoutMs (rpi extension, ADR-0045) ---

    #[test]
    fn resolve_terminal_color_timeout_defaults_by_transport() {
        assert_eq!(
            resolve_terminal_color_timeout_ms_with(|_| None),
            Duration::from_millis(100)
        );
        for key in ["SSH_CONNECTION", "SSH_TTY"] {
            let pairs = [(key, "value")];
            let env = env_map(&pairs);
            assert_eq!(
                resolve_terminal_color_timeout_ms_with(env),
                Duration::from_millis(500),
                "SSH indicator {key} must raise the color timeout"
            );
        }
    }

    #[test]
    fn resolve_terminal_color_timeout_env_wins() {
        let pairs = [
            ("RPI_TUI_COLOR_TIMEOUT", " 250.5 "),
            ("SSH_CONNECTION", "10.0.0.1 5555 10.0.0.2 22"),
        ];
        let env = env_map(&pairs);
        assert_eq!(
            resolve_terminal_color_timeout_ms_with(env),
            Duration::from_micros(250_500)
        );
        for value in ["", "0", "-5", "soon"] {
            let pairs = [("RPI_TUI_COLOR_TIMEOUT", value)];
            let env = env_map(&pairs);
            assert_eq!(
                resolve_terminal_color_timeout_ms_with(env),
                Duration::from_millis(100),
                "{value:?}"
            );
        }
        // The deadline is added to `Instant`: clamp absurd/fractional values
        // instead of overflowing.
        for (value, expected) in [
            ("0.1", Duration::from_millis(10)),
            ("1e30", Duration::from_secs(5)),
        ] {
            let pairs = [("RPI_TUI_COLOR_TIMEOUT", value)];
            let env = env_map(&pairs);
            assert_eq!(resolve_terminal_color_timeout_ms_with(env), expected);
        }
    }

    #[test]
    fn rewrites_return_to_csi_u_shift_enter_when_native_detection_enabled_and_shift_pressed() {
        assert_eq!(
            normalize_native_shift_enter_input("\r", true, true),
            "\x1b[13;2u"
        );
    }

    #[test]
    fn leaves_return_unchanged_when_native_shift_detection_is_disabled() {
        assert_eq!(normalize_native_shift_enter_input("\r", false, true), "\r");
    }

    #[test]
    fn leaves_return_unchanged_when_shift_is_not_pressed() {
        assert_eq!(normalize_native_shift_enter_input("\r", true, false), "\r");
    }

    #[test]
    fn leaves_non_return_input_unchanged_for_native_detection() {
        assert_eq!(
            normalize_native_shift_enter_input("\x1b[13;2u", true, true),
            "\x1b[13;2u"
        );
        assert_eq!(normalize_native_shift_enter_input("a", true, true), "a");
    }

    // --- normalizeAppleTerminalInput (upstream describe "normalizeAppleTerminalInput") ---

    #[test]
    fn rewrites_apple_terminal_return_to_csi_u_shift_enter_when_shift_pressed() {
        for input in ["\r", "\x1b\r"] {
            assert_eq!(
                normalize_apple_terminal_input(input, true, true),
                "\x1b[13;2u"
            );
        }
    }

    #[test]
    fn leaves_apple_terminal_return_unchanged_when_shift_not_pressed() {
        assert_eq!(normalize_apple_terminal_input("\r", true, false), "\r");
    }

    #[test]
    fn leaves_non_apple_terminal_return_unchanged_when_shift_pressed() {
        assert_eq!(normalize_apple_terminal_input("\r", false, true), "\r");
    }

    #[test]
    fn leaves_non_return_input_unchanged() {
        assert_eq!(
            normalize_apple_terminal_input("\x1b[13;2u", true, true),
            "\x1b[13;2u"
        );
        assert_eq!(normalize_apple_terminal_input("a", true, true), "a");
    }

    // --- ProcessTerminal progress (upstream describe "ProcessTerminal progress",
    //     terminal.test.ts:212-230 @ 4181f66, e8a17822d) ---

    #[test]
    fn writes_a_valid_osc_9_4_clear_sequence() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());
        Terminal::set_progress(&mut terminal, false);
        assert_eq!(writer.writes(), vec!["\x1b]9;4;0\x07".to_string()]);
    }

    // --- Kitty keyboard protocol negotiation (upstream describe "ProcessTerminal
    //     Kitty keyboard protocol negotiation") ---

    /// Upstream `NegotiationHarness` (terminal.test.ts:26-83).
    struct NegotiationHarness {
        terminal: ProcessTerminal<SharedWriter>,
        writer: SharedWriter,
        input: Arc<Mutex<Option<String>>>,
    }

    fn setup_negotiation() -> NegotiationHarness {
        setup_negotiation_with_program_status(None)
    }

    /// `setupNegotiation` with an explicit `RPI_PROGRAM_STATUS` value (the
    /// upstream `withOverride` helper): `None` = probe path.
    fn setup_negotiation_with_program_status(program_status: Option<&str>) -> NegotiationHarness {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());
        terminal.program_status_env = program_status.map(str::to_owned);
        let input = Arc::new(Mutex::new(None));
        let input_sink = Arc::clone(&input);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            *input_sink.lock().unwrap() = Some(data.to_string());
        }));
        terminal.query_and_enable_kitty_protocol();
        NegotiationHarness {
            terminal,
            writer,
            input,
        }
    }

    impl NegotiationHarness {
        /// Upstream `send(data)`: invoke the captured stdin `data` listener.
        fn send(&mut self, data: &str) {
            self.terminal.handle_stdin_data(data);
        }

        fn writes(&self) -> Vec<String> {
            self.writer.writes()
        }

        fn input(&self) -> Option<String> {
            self.input.lock().unwrap().clone()
        }

        /// Upstream `cleanup()`: `terminal.stop()` + reset the global Kitty
        /// protocol state; returns the captured writes for post-stop
        /// assertions.
        fn cleanup(mut self) -> Vec<String> {
            self.terminal.stop();
            set_kitty_protocol_active(false);
            self.writes()
        }
    }

    /// A terminal whose input handler records every forwarded sequence
    /// (ADR-0053 tests).
    struct InputRecorder {
        terminal: ProcessTerminal<SharedWriter>,
        inputs: Arc<Mutex<Vec<String>>>,
    }

    impl InputRecorder {
        fn new() -> Self {
            let mut terminal = ProcessTerminal::with_writer(SharedWriter::default());
            let inputs = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&inputs);
            terminal.input_handler = Some(Box::new(move |data: &str| {
                sink.lock().unwrap().push(data.to_string());
            }));
            terminal.query_and_enable_kitty_protocol();
            Self { terminal, inputs }
        }

        fn inputs(&self) -> Vec<String> {
            self.inputs.lock().unwrap().clone()
        }

        /// Fires the StdinBuffer sequence timeout the way `tick()` does —
        /// flush, then route each flushed piece — without advancing the
        /// fragment join window.
        fn flush_stdin_timeout(&mut self) {
            let flushed = self
                .terminal
                .stdin_buffer
                .as_mut()
                .expect("stdin buffer")
                .flush_expired(Instant::now() + Duration::from_secs(60));
            for sequence in flushed {
                self.terminal.route_data_sequence(&sequence);
            }
        }

        fn cleanup(mut self) {
            self.terminal.stop();
            set_kitty_protocol_active(false);
        }
    }

    /// ADR-0053 (KI-01): an SGR mouse report the transport split across two
    /// reads — the prefix times out in the StdinBuffer, the tail arrives
    /// later — reaches the input handler as one sequence, exactly as in a
    /// single read. Before the fix the handler got the prefix and then the
    /// tail's characters one by one (`4`, `;`, `3`, `8`, `;`, `1`, `6`, `M`),
    /// which the editor inserted as text. Every split point is covered,
    /// including the one right after the negotiation prefix `ESC[` (the
    /// `<4;38;16M` variant of the KI-01 report).
    #[test]
    fn ki01_split_mouse_report_reaches_the_input_handler_whole() {
        let report = "\x1b[<4;38;16M";
        for split in 2..report.len() {
            let (prefix, tail) = report.split_at(split);
            let mut harness = InputRecorder::new();
            harness.terminal.handle_stdin_data(prefix);
            assert!(harness.inputs().is_empty(), "incomplete: buffered");
            harness.flush_stdin_timeout();
            assert!(
                harness.inputs().is_empty(),
                "the timed-out prefix waits for its tail: {prefix:?}"
            );
            harness.terminal.handle_stdin_data(tail);
            assert_eq!(harness.inputs(), [report.to_string()], "split at {split}");
            harness.cleanup();
        }
        // The joined delivery is what a single read delivers.
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data(report);
        assert_eq!(harness.inputs(), [report.to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a fragment whose tail never arrives is forwarded as it is
    /// when the join window ends — nothing is lost, only delayed (upstream
    /// forwards a buffered negotiation prefix after 150ms).
    #[test]
    fn ki01_orphan_csi_fragment_is_forwarded_when_the_join_window_expires() {
        let base = Instant::now();
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[<");
        harness.flush_stdin_timeout();
        assert!(harness.inputs().is_empty());
        let deadline = harness
            .terminal
            .next_flush_deadline()
            .expect("join deadline");
        assert!(deadline >= base + CSI_FRAGMENT_JOIN_TIMEOUT);
        harness
            .terminal
            .tick(base + CSI_FRAGMENT_JOIN_TIMEOUT - Duration::from_millis(1));
        assert!(harness.inputs().is_empty(), "still inside the window");
        harness.terminal.tick(base + Duration::from_secs(60));
        assert_eq!(harness.inputs(), ["\x1b[<".to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a continuation that times out again keeps the window its
    /// fragment started with — the deadline does not move out.
    #[test]
    fn csi_fragment_join_window_is_not_extended_by_a_continuation() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[<");
        harness.flush_stdin_timeout();
        let first = harness
            .terminal
            .next_flush_deadline()
            .expect("join deadline");
        harness.terminal.handle_stdin_data("4;38;");
        assert!(harness.inputs().is_empty());
        harness.flush_stdin_timeout();
        assert!(
            harness.inputs().is_empty(),
            "still incomplete: stashed again"
        );
        assert_eq!(harness.terminal.next_flush_deadline(), Some(first));
        harness.terminal.tick(first + Duration::from_millis(1));
        assert_eq!(harness.inputs(), ["\x1b[<4;38;".to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a fragment that times out after the stashed one was
    /// completed by the same read is a new report's prefix, not a
    /// continuation — its window starts at its own timeout (review round 1).
    #[test]
    fn a_new_fragment_after_a_joined_one_gets_its_own_window() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data("<4;38;16M\x1b[<5;");
        assert_eq!(harness.inputs(), ["\x1b[<4;38;16M".to_string()]);
        let base = Instant::now();
        harness.flush_stdin_timeout();
        let deadline = harness
            .terminal
            .next_flush_deadline()
            .expect("join deadline");
        assert!(
            deadline >= base + CSI_FRAGMENT_JOIN_TIMEOUT,
            "the second fragment's window starts at its own timeout: {deadline:?}"
        );
        harness.terminal.handle_stdin_data("3;7M");
        assert_eq!(harness.inputs()[1..], ["\x1b[<5;3;7M".to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: input that does not continue the stashed fragment — a fresh
    /// escape sequence in the same read — gets the fragment out first,
    /// unchanged, then itself.
    #[test]
    fn a_non_continuation_forwards_the_stashed_fragment_first() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data("\x1b[A");
        assert_eq!(
            harness.inputs(),
            ["\x1b[".to_string(), "\x1b[A".to_string()]
        );
        harness.cleanup();
    }

    /// ADR-0053: a completion nobody parses is not a continuation — the
    /// orphan fragment goes out first and the keystroke survives (joining
    /// would turn `x` into the unknown sequence `ESC[x`).
    #[test]
    fn an_unrecognized_completion_keeps_the_keystroke() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data("x");
        assert_eq!(harness.inputs(), ["\x1b[".to_string(), "x".to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a focus report or a bracketed paste that starts right after
    /// an orphan fragment is not glued onto it: the fragment goes out first
    /// and the paste opens as usual.
    #[test]
    fn an_orphan_fragment_does_not_disturb_the_paste_that_follows() {
        let stream = "\x1b[200~pasted text\x1b[201~";
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[<");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data(stream);
        assert_eq!(harness.inputs(), ["\x1b[<".to_string(), stream.to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a continuation too long for any legitimate sequence is not
    /// joined — the prefix goes out first and the long run as it is when it
    /// times out — and it leaves no window behind, so the next fragment still
    /// gets its own full window (review round 2).
    #[test]
    fn an_oversized_continuation_leaves_no_window_behind() {
        let long = "1;".repeat(MAX_CSI_FRAGMENT_BYTES);
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data(&long);
        // Not a continuation worth keeping: the prefix goes out at once and
        // the long run is ordinary input, character by character.
        let inputs = harness.inputs();
        assert_eq!(inputs[0], "\x1b[");
        assert_eq!(inputs[1..].concat(), long);
        assert_eq!(harness.terminal.next_flush_deadline(), None);
        let base = Instant::now();
        harness.terminal.handle_stdin_data("\x1b[<");
        harness.flush_stdin_timeout();
        let deadline = harness
            .terminal
            .next_flush_deadline()
            .expect("join deadline");
        assert!(
            deadline >= base + CSI_FRAGMENT_JOIN_TIMEOUT,
            "the next fragment gets its own window: {deadline:?}"
        );
        harness.cleanup();
    }

    /// ADR-0053: a split device-attributes reply is joined like a Kitty
    /// flags reply and consumed while a query owes it.
    #[test]
    fn joins_a_timed_out_device_attributes_fragment() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[?");
        harness.flush_stdin_timeout();
        assert!(harness.inputs().is_empty());
        harness.terminal.handle_stdin_data("62;4;52c");
        assert!(
            harness.inputs().is_empty(),
            "the reply is consumed, not forwarded"
        );
        harness.cleanup();
    }

    /// ADR-0053: the join hands the fragment back to the StdinBuffer, so a
    /// split bracketed-paste start still opens a paste instead of typing the
    /// marker and the pasted text.
    #[test]
    fn csi_fragment_join_keeps_a_split_bracketed_paste_intact() {
        let stream = "\x1b[200~pasted text\x1b[201~";
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[");
        harness.flush_stdin_timeout();
        harness.terminal.handle_stdin_data(&stream[2..]);
        assert_eq!(harness.inputs(), [stream.to_string()]);
        harness.cleanup();
    }

    /// ADR-0053: a tail longer than any legitimate CSI is forwarded at once
    /// instead of being stashed and grown.
    #[test]
    fn oversized_csi_fragment_is_forwarded_at_once() {
        let fragment = format!("\x1b[{}", "1;".repeat(MAX_CSI_FRAGMENT_BYTES));
        assert!(fragment.len() > MAX_CSI_FRAGMENT_BYTES);
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data(&fragment);
        harness.flush_stdin_timeout();
        assert_eq!(harness.inputs(), [fragment]);
        harness.cleanup();
    }

    /// ADR-0053: a Kitty flags reply that times out mid-sequence is joined
    /// the same way — upstream's negotiation-buffer behaviour is preserved.
    #[test]
    fn joins_a_timed_out_kitty_flags_fragment() {
        let mut harness = InputRecorder::new();
        harness.terminal.handle_stdin_data("\x1b[?7");
        harness.flush_stdin_timeout();
        assert!(harness.inputs().is_empty());
        harness.terminal.handle_stdin_data("u");
        assert!(harness.terminal.kitty_protocol_active());
        assert!(
            harness.inputs().is_empty(),
            "the reply is consumed, not forwarded"
        );
        harness.cleanup();
    }

    /// Upstream "replays buffered CSI prefix input when it is not a Kitty
    /// response": the buffered `ESC[` reaches the input handler as plain
    /// input once its window ends. ADR-0053 widened upstream's 150ms to one
    /// 500ms join window for every timed-out CSI fragment (KI-01).
    #[test]
    fn forwards_a_buffered_csi_prefix_when_its_join_window_ends() {
        let mut harness = setup_negotiation();
        harness.send("\x1b[");
        // Upstream `mock.timers.tick(10)`: StdinBuffer flush routes "\x1b["
        // into the fragment buffer.
        harness
            .terminal
            .tick(Instant::now() + Duration::from_millis(200));

        assert_eq!(harness.input(), None);

        // Upstream `mock.timers.tick(150)`; here the join window is 500ms.
        harness
            .terminal
            .tick(Instant::now() + Duration::from_millis(200));
        assert_eq!(harness.input(), None, "still inside the join window");

        harness
            .terminal
            .tick(Instant::now() + Duration::from_millis(520));
        assert_eq!(harness.input(), Some("\x1b[".to_string()));
        harness.cleanup();
    }

    #[test]
    fn queries_kitty_mode_before_enabling_modify_other_keys_fallback() {
        let harness = setup_negotiation();
        let writes = harness.writes();
        assert_eq!(writes[0], "\x1b[>7u\x1b[?u\x1b]7501;?\x1b\\\x1b[c");
        assert!(!writes.contains(&"\x1b[>4;2m".to_string()));
        assert!(!harness.terminal.kitty_protocol_active());
        harness.cleanup();
    }

    #[test]
    fn activates_kitty_mode_for_non_zero_negotiated_flags() {
        let mut harness = setup_negotiation();
        harness.send("\x1b[?7u");

        assert_eq!(harness.input(), None);
        assert!(harness.terminal.kitty_protocol_active());
        assert!(!harness.writes().contains(&"\x1b[>4;2m".to_string()));
        assert!(!harness.writes().contains(&"\x1b[>4;0m".to_string()));

        let writes = harness.cleanup();
        assert_eq!(
            writes
                .iter()
                .filter(|write| write.as_str() == "\x1b[<u")
                .count(),
            1
        );
        assert!(!writes.contains(&"\x1b[>4;0m".to_string()));
    }

    #[test]
    fn falls_back_to_modify_other_keys_for_zero_kitty_flags() {
        let mut harness = setup_negotiation();
        harness.send("\x1b[?0u");

        assert_eq!(harness.input(), None);
        assert!(!harness.terminal.kitty_protocol_active());
        assert_eq!(
            harness
                .writes()
                .iter()
                .filter(|write| write.as_str() == "\x1b[>4;2m")
                .count(),
            1
        );

        let writes = harness.cleanup();
        assert_eq!(
            writes
                .iter()
                .filter(|write| write.as_str() == "\x1b[>4;0m")
                .count(),
            1
        );
    }

    #[test]
    fn falls_back_to_modify_other_keys_for_device_attributes_without_kitty_flags() {
        let mut harness = setup_negotiation();
        harness.send("\x1b[?62;4;52c");

        assert_eq!(harness.input(), None);
        assert!(!harness.terminal.kitty_protocol_active());
        assert_eq!(
            harness
                .writes()
                .iter()
                .filter(|write| write.as_str() == "\x1b[>4;2m")
                .count(),
            1
        );
        harness.cleanup();
    }

    // terminal.test.ts `program status (OSC 7501)` (#10607)
    mod program_status {
        use super::*;

        const WORKING: &str = "\x1b]7501;state=working:app=rpi\x1b\\";
        const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";

        #[test]
        fn reports_the_latest_status_once_the_terminal_answers_the_query_before_da() {
            let mut harness = setup_negotiation();
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            assert!(!harness.writes().contains(&WORKING.to_string()));

            harness.send("\x1b]7501;?\x1b\\");
            assert_eq!(harness.input(), None);
            assert_eq!(
                harness
                    .writes()
                    .iter()
                    .filter(|write| write.as_str() == WORKING)
                    .count(),
                1
            );
            harness.send("\x1b[?62;4;52c");

            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Done,
                app: None,
                kind: None,
                message: None,
            });
            assert_eq!(
                harness.writes().last().unwrap(),
                "\x1b]7501;state=done\x1b\\"
            );
        }

        #[test]
        fn reports_nothing_when_da_arrives_first_and_swallows_late_replies() {
            let mut harness = setup_negotiation();
            harness.send("\x1b[?62;4;52c");
            harness.send("\x1b]7501;?\x07");
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });

            assert_eq!(harness.input(), None);
            assert!(
                !harness
                    .writes()
                    .iter()
                    .any(|write| write.starts_with("\x1b]7501;state="))
            );
        }

        #[test]
        fn skips_the_query_when_the_override_is_set() {
            let mut harness = setup_negotiation_with_program_status(Some("1"));
            assert_eq!(harness.writes()[0], "\x1b[>7u\x1b[?u\x1b[c");
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            assert_eq!(harness.writes().last().unwrap(), WORKING);

            let mut harness = setup_negotiation_with_program_status(Some("0"));
            assert_eq!(harness.writes()[0], "\x1b[>7u\x1b[?u\x1b[c");
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            assert!(!harness.writes().contains(&WORKING.to_string()));
        }

        #[test]
        fn does_not_let_a_da_reply_from_before_a_restart_end_the_new_query() {
            let mut harness = setup_negotiation();
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            harness.terminal.stop();
            harness.terminal.query_and_enable_kitty_protocol();

            // The first start's replies arrive late: its DA, then the second
            // start's reply and DA.
            harness.send("\x1b[?62;4;52c");
            harness.send("\x1b]7501;?\x1b\\");
            harness.send("\x1b[?62;4;52c");
            assert_eq!(harness.writes().last().unwrap(), WORKING);
            assert_eq!(harness.input(), None);
        }

        #[test]
        fn clears_the_status_on_stop_and_reports_it_again_after_restart() {
            let mut harness = setup_negotiation();
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            harness.send("\x1b]7501;?\x1b\\");
            harness.terminal.stop();
            assert!(harness.writes().contains(&CLEAR.to_string()));

            // Stopped: nothing is written until the restarted terminal
            // confirms support again.
            let writes_before_restart = harness.writes().len();
            harness.terminal.set_program_status(&ProgramStatus {
                state: crate::program_status::ProgramStatusState::Working,
                app: Some("rpi".into()),
                kind: None,
                message: None,
            });
            assert_eq!(harness.writes().len(), writes_before_restart);

            harness.terminal.query_and_enable_kitty_protocol();
            harness.send("\x1b]7501;?\x1b\\");
            assert_eq!(harness.writes().last().unwrap(), WORKING);
        }
    }

    #[test]
    fn forwards_normal_input_while_waiting_for_kitty_response() {
        let mut harness = setup_negotiation();
        harness.send("a");

        assert_eq!(harness.input(), Some("a".to_string()));
        assert!(!harness.terminal.kitty_protocol_active());
        harness.cleanup();
    }

    #[test]
    fn tracks_split_kitty_confirmation() {
        let mut harness = setup_negotiation();
        harness.send("\x1b[?7");
        // Upstream `mock.timers.tick(10)` fires the StdinBuffer flush
        // (10ms timeout), routing the fragment into the negotiation buffer.
        harness
            .terminal
            .tick(Instant::now() + Duration::from_millis(20));

        assert_eq!(harness.input(), None);

        harness.send("u");

        assert!(harness.terminal.kitty_protocol_active());
        assert!(!harness.writes().contains(&"\x1b[>4;2m".to_string()));
        harness.cleanup();
    }

    // --- Dimensions (upstream describe "ProcessTerminal dimensions") ---

    #[test]
    fn falls_back_to_columns_and_lines_env_before_default_dimensions() {
        let previous_columns = std::env::var("COLUMNS").ok();
        let previous_lines = std::env::var("LINES").ok();
        rpi_test_env::set_var("COLUMNS", "123");
        rpi_test_env::set_var("LINES", "45");

        // Upstream sets `process.stdout.columns/rows` to undefined; here the
        // size query is injected to fail ("not a tty").
        let mut terminal = ProcessTerminal::with_writer(SharedWriter::default());
        terminal.query_size = || Err(io::Error::other("not a tty"));

        assert_eq!(terminal.columns(), 123);
        assert_eq!(terminal.rows(), 45);

        match previous_columns {
            Some(value) => rpi_test_env::set_var("COLUMNS", value),
            None => rpi_test_env::remove_var("COLUMNS"),
        }
        match previous_lines {
            Some(value) => rpi_test_env::set_var("LINES", value),
            None => rpi_test_env::remove_var("LINES"),
        }
    }

    /// Regression (no-TTY hang found in the V16-07 G2 run): the default size
    /// query must not reach crossterm 0.29's `tput` subprocess fallback when
    /// stdout is not a terminal — a stuck `tput` in PATH otherwise wedges
    /// every dimension read with no timeout. Red/green: reverting the gate
    /// (`query_size: crossterm::terminal::size`) makes this fail on any
    /// no-TTY machine with `tput` installed (the fallback returns Ok).
    #[test]
    fn default_size_query_does_not_spawn_tput_off_tty() {
        if io::stdout().is_terminal() {
            // PTY runs take the ioctl path; the fallback is not exercised.
            return;
        }
        let terminal = ProcessTerminal::with_writer(SharedWriter::default());
        assert!(
            (terminal.query_size)().is_err(),
            "off-tty size query must fail fast into the COLUMNS/LINES/default chain"
        );
    }

    /// Regression (nested-pty harness): the default query must read STDOUT's
    /// winsize, not `/dev/tty`. crossterm's `terminal::size()` opens
    /// `/dev/tty` first, so a stdout pty that is not the controlling terminal
    /// reports the OUTER terminal's size — the fullscreen frame then lays out
    /// for the wrong height and pushes the editor content row (typed input)
    /// off-screen. Red/green: pointing `default_query_size` back at
    /// `crossterm::terminal::size()` fails this assertion under any pty
    /// harness that did not make the pty the controlling terminal.
    #[cfg(unix)]
    #[test]
    fn default_size_query_reads_stdout_fd_not_dev_tty() {
        if !io::stdout().is_terminal() {
            let terminal = ProcessTerminal::with_writer(SharedWriter::default());
            assert!((terminal.query_size)().is_err());
            return;
        }
        let expected = winsize_of(libc::STDOUT_FILENO).expect("stdout is a tty");
        assert_eq!(
            default_query_size().ok(),
            Some(expected),
            "the size query must resolve through stdout (fd 1)"
        );
    }

    /// `winsize_of` targets the descriptor it is given (the unit under the
    /// stdout assertion above): a pty pair reports the size set on either end.
    #[cfg(unix)]
    #[test]
    fn winsize_of_reads_the_requested_descriptor() {
        // SAFETY: plain libc pty setup; every fd is checked and closed below.
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master >= 0, "posix_openpt failed");
        assert_eq!(unsafe { libc::grantpt(master) }, 0, "grantpt failed");
        assert_eq!(unsafe { libc::unlockpt(master) }, 0, "unlockpt failed");
        let name = unsafe { libc::ptsname(master) };
        assert!(!name.is_null(), "ptsname failed");
        let slave = unsafe { libc::open(name, libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave >= 0, "open(slave) failed");

        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        size.ws_col = 91;
        size.ws_row = 27;
        let rc = unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &size) };
        assert_eq!(rc, 0, "TIOCSWINSZ failed");

        assert_eq!(winsize_of(master).ok(), Some((91, 27)), "master end");
        assert_eq!(winsize_of(slave).ok(), Some((91, 27)), "slave end");

        unsafe {
            libc::close(slave);
            libc::close(master);
        }
    }

    /// Regression (v0.1.6-rc.5): an injected-writer terminal must not manage
    /// the process terminal's raw mode. `start()` used to call
    /// `crossterm::terminal::enable_raw_mode()` unconditionally; crossterm
    /// resolves the tty through `/dev/tty` when stdin is not a tty, and in a
    /// non-TTY session with an accessible controlling tty that call blocked
    /// forever — the `recovery.rs` panic-hook tests wedged the whole suite
    /// off-pty (but passed under `setsid`, where `/dev/tty` cannot be
    /// opened). Red/green: reverting the `owns_raw_mode` gate re-introduces
    /// the hang in exactly that environment, so this test is the
    /// fast-failing canary; the field guard keeps the wiring explicit in
    /// every environment.
    #[test]
    fn injected_writer_terminal_does_not_manage_process_raw_mode() {
        assert!(
            !ProcessTerminal::with_writer(SharedWriter::default()).owns_raw_mode,
            "injected writers must not touch /dev/tty raw-mode state"
        );
        assert!(
            ProcessTerminal::new().owns_raw_mode,
            "the real process terminal keeps managing raw mode"
        );
        let mut terminal = ProcessTerminal::with_writer(SharedWriter::default());
        terminal.set_query_size(|| Ok((80, 24)));
        terminal.start(Box::new(|_| {}), Box::new(|| {}));
        terminal.stop();
    }

    /// V17-10 #69: the Windows VT-input flag is added when absent and the
    /// previous mode is captured for `stop()`; the console accessors are
    /// injected so the bookkeeping is testable off-Windows.
    #[test]
    fn virtual_terminal_input_sets_and_captures_the_previous_mode() {
        let mut set_calls = Vec::new();
        let previous = apply_virtual_terminal_input(
            || Some(0x0080),
            |mode| {
                set_calls.push(mode);
                true
            },
        );
        assert_eq!(previous, Some(0x0080));
        assert_eq!(set_calls, vec![0x0080 | ENABLE_VIRTUAL_TERMINAL_INPUT]);
        let mut restored = Vec::new();
        restore_virtual_terminal_input(0x0080, |mode| {
            restored.push(mode);
            true
        });
        assert_eq!(restored, vec![0x0080], "stop() restores the captured mode");
    }

    #[test]
    fn virtual_terminal_input_is_a_noop_when_already_set() {
        let mut sets = 0;
        let previous = apply_virtual_terminal_input(
            || Some(ENABLE_VIRTUAL_TERMINAL_INPUT),
            |_| {
                sets += 1;
                true
            },
        );
        assert_eq!(previous, None, "nothing to restore");
        assert_eq!(sets, 0, "the flag was already set");
    }

    #[test]
    fn virtual_terminal_input_failures_are_silent() {
        assert_eq!(
            apply_virtual_terminal_input(|| None, |_| true),
            None,
            "a failed console-mode query is a silent fallback"
        );
        let mut sets = 0;
        assert_eq!(
            apply_virtual_terminal_input(
                || Some(0),
                |_| {
                    sets += 1;
                    false
                }
            ),
            None,
            "a failed set is not recorded for restore"
        );
        assert_eq!(sets, 1);
    }

    /// Regression: all started terminals share ONE process-global stdin
    /// reader thread — per-instance readers leaked a permanently blocked
    /// thread per started terminal, and the first pinned the global
    /// `std::io::stdin()` mutex for the process lifetime. Counts threads by
    /// name via /proc; where /proc is unavailable both counts read 0 and the
    /// assertion passes vacuously. Red/green caveat: the revert evidence
    /// needs stdin to block in `read()` (PTY or held-open pipe) — with stdin
    /// at EOF (e.g. `/dev/null`) per-instance readers exit immediately and
    /// the reverted code passes vacuously too.
    #[cfg(unix)]
    #[test]
    fn started_terminals_share_a_single_stdin_reader_thread() {
        fn stdin_reader_threads() -> usize {
            let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
                return 0;
            };
            tasks
                .filter_map(|entry| entry.ok())
                .filter(|entry| {
                    std::fs::read_to_string(entry.path().join("comm"))
                        .is_ok_and(|name| name.trim() == "rpi-tui-stdin")
                })
                .count()
        }

        let before = stdin_reader_threads();
        let mut terminals: Vec<_> = (0..3)
            .map(|_| ProcessTerminal::with_writer(SharedWriter::default()))
            .collect();
        for terminal in &mut terminals {
            terminal.start(Box::new(|_| {}), Box::new(|| {}));
        }
        let after = stdin_reader_threads();
        // Stop LIFO: crossterm tracks raw mode process-globally, so terminals
        // started after the first captured `was_raw=true`; reverse order
        // leaves the real terminal restored on PTY runs.
        for terminal in terminals.iter_mut().rev() {
            terminal.stop();
        }
        assert!(
            after <= before + 1,
            "start() must not spawn a reader per terminal (before={before}, after={after})"
        );
    }

    // --- Port-specific regression tests for behavior the upstream suite only
    //     covers implicitly ---

    #[test]
    fn parse_keyboard_protocol_negotiation_sequence_matches_upstream_regexes() {
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?7u"),
            Some(KeyboardProtocolNegotiationSequence::KittyFlags { flags: 7 })
        );
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?0u"),
            Some(KeyboardProtocolNegotiationSequence::KittyFlags { flags: 0 })
        );
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?62;4;52c"),
            Some(KeyboardProtocolNegotiationSequence::DeviceAttributes)
        );
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?c"),
            Some(KeyboardProtocolNegotiationSequence::DeviceAttributes)
        );
        // Empty digit run does not match `(\d+)u`.
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?u"),
            None
        );
        assert_eq!(
            parse_keyboard_protocol_negotiation_sequence("\x1b[?7"),
            None
        );
        assert_eq!(parse_keyboard_protocol_negotiation_sequence("a"), None);
    }

    #[test]
    fn cursor_and_clear_sequences_match_upstream_bytes() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());

        terminal.move_by(3);
        terminal.move_by(-2);
        terminal.move_by(0);
        terminal.hide_cursor();
        terminal.show_cursor();
        terminal.clear_line();
        terminal.clear_from_cursor();
        terminal.clear_screen();
        terminal.set_title("hi");

        assert_eq!(
            writer.writes(),
            [
                "\x1b[3B",
                "\x1b[2A",
                "\x1b[?25l",
                "\x1b[?25h",
                "\x1b[K",
                "\x1b[J",
                "\x1b[2J\x1b[H",
                "\x1b]0;hi\x07",
            ]
        );
    }

    #[test]
    fn title_replaces_control_character_runs_with_one_space() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());

        terminal.set_title("safe\nname\u{7}");

        assert_eq!(writer.writes(), ["\x1b]0;safe name \x07"]);
        assert_eq!(replace_control_characters("a\u{1b}[31mred"), "a [31mred");
    }

    #[test]
    fn set_progress_writes_active_keepalive_and_stop_clears() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());

        terminal.set_progress(true);
        assert_eq!(writer.writes(), [TERMINAL_PROGRESS_ACTIVE_SEQUENCE]);
        assert!(terminal.next_flush_deadline().is_some());

        // 1s keepalive rewrites the active sequence (upstream setInterval).
        terminal.tick(Instant::now() + Duration::from_millis(1100));
        assert_eq!(
            writer.writes(),
            [
                TERMINAL_PROGRESS_ACTIVE_SEQUENCE,
                TERMINAL_PROGRESS_ACTIVE_SEQUENCE
            ]
        );

        // stop() clears progress first (only because a keepalive was active),
        // then disables bracketed paste.
        terminal.stop();
        let writes = writer.writes();
        assert_eq!(writes[2], TERMINAL_PROGRESS_CLEAR_SEQUENCE);
        assert_eq!(writes[3], "\x1b[?2004l");
    }

    #[test]
    fn set_progress_false_writes_clear_without_keepalive() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());

        terminal.set_progress(false);
        assert_eq!(writer.writes(), [TERMINAL_PROGRESS_CLEAR_SEQUENCE]);
        assert_eq!(terminal.next_flush_deadline(), None);
    }

    #[tokio::test]
    async fn drain_input_disables_kitty_protocol_and_restores_input_handler() {
        let writer = SharedWriter::default();
        let mut terminal = ProcessTerminal::with_writer(writer.clone());
        let input = Arc::new(Mutex::new(None));
        let input_sink = Arc::clone(&input);
        terminal.input_handler = Some(Box::new(move |data: &str| {
            *input_sink.lock().unwrap() = Some(data.to_string());
        }));
        terminal.query_and_enable_kitty_protocol();
        terminal.handle_stdin_data("\x1b[?7u");
        assert!(terminal.kitty_protocol_active());

        terminal.drain_input(Some(100), Some(20)).await;

        assert!(!terminal.kitty_protocol_active());
        assert_eq!(
            writer
                .writes()
                .iter()
                .filter(|write| write.as_str() == "\x1b[<u")
                .count(),
            1
        );
        // The input handler is restored after draining.
        assert!(terminal.input_handler.is_some());
        set_kitty_protocol_active(false);
    }

    #[test]
    fn utc_timestamp_matches_known_dates() {
        assert_eq!(utc_timestamp(0), "1970-01-01_00-00-00");
        assert_eq!(utc_timestamp(86_400), "1970-01-02_00-00-00");
        // 2025-01-01T00:00:00Z
        assert_eq!(utc_timestamp(1_735_689_600), "2025-01-01_00-00-00");
        // 2026-08-05T02:17:56Z
        assert_eq!(utc_timestamp(1_785_896_276), "2026-08-05_02-17-56");
    }

    #[test]
    fn decode_utf8_incremental_holds_incomplete_tail_and_replaces_invalid() {
        let (text, rest) = decode_utf8_incremental("héllo".as_bytes());
        assert_eq!(text, "héllo");
        assert!(rest.is_empty());

        // Split a multi-byte character across chunks.
        let (text, rest) = decode_utf8_incremental(&[0xE4, 0xB8]);
        assert_eq!(text, "");
        assert_eq!(rest, vec![0xE4, 0xB8]);
        let (text, rest) = decode_utf8_incremental(&[&[0xE4, 0xB8][..], &[0x96][..]].concat());
        assert_eq!(text, "世");
        assert!(rest.is_empty());

        // Invalid bytes become U+FFFD.
        let (text, rest) = decode_utf8_incremental(&[0x61, 0xFF, 0x62]);
        assert_eq!(text, "a\u{FFFD}b");
        assert!(rest.is_empty());
    }

    /// V111-04 R2-B10: dead-terminal I/O errors are recognized and recorded
    /// once for the interactive driver; other I/O errors are not.
    #[test]
    fn dead_terminal_io_errors_are_recorded_for_the_driver() {
        #[cfg(unix)]
        for code in [libc::EIO, libc::ENOTTY, libc::ENOTCONN, libc::EPIPE] {
            let error = io::Error::from_raw_os_error(code);
            assert!(is_dead_terminal_io_error(&error), "errno {code}");
        }
        assert!(!is_dead_terminal_io_error(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "not a terminal error"
        )));

        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "EPIPE"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut terminal = ProcessTerminal::with_writer(FailingWriter);
        terminal.write("frame");
        let message = terminal
            .take_terminal_lost_error()
            .expect("recorded terminal error");
        assert!(
            message.contains("EPIPE") || message.contains("broken pipe"),
            "{message}"
        );
        assert_eq!(
            terminal.take_terminal_lost_error(),
            None,
            "taking clears the recorded error"
        );
    }
}
