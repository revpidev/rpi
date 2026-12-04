//! Windows console control signals (Pi v1.6.1 #11889 / v1.7.0 #12553, the
//! #12133 family; upstream listens for `SIGHUP` on Windows too — libuv
//! emits it for `CTRL_CLOSE_EVENT`).
//!
//! Closing the console window or terminal tab ends the process about 5 s
//! after `CTRL_CLOSE_EVENT`; without a handler no `session_shutdown` ran
//! and no process tree was killed, leaving `sleep 300 &` running. The
//! handler installed here starts the mode's graceful shutdown (the same
//! path as SIGTERM/SIGHUP on POSIX: `session_shutdown`, terminal restore,
//! tracked shell trees killed) and then blocks until that shutdown
//! completes or the budget runs out, because Windows terminates the process
//! as soon as the handler thread returns.
//!
//! Ctrl+Break (#12553) is left to tokio's `ctrl_break()` stream: a child in
//! the same console can send it too, and the mode shuts down normally on
//! it (the terminal is restored instead of leaving the shell in the
//! alternate screen with mouse reports typed into the prompt).
//!
//! Off Windows every function is a no-op, so the modes can call them
//! unconditionally. Windows-only code follows the existing
//! `SetConsoleCtrlHandler` pattern in `core/windows_update/platform.rs`;
//! it is verified by the maintainer on a Windows machine (no Windows
//! target is available in the implementation environment — see V110-02
//! §7).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// How long the console-close handler waits for the graceful shutdown
/// before it returns (Windows ends the process ~5 s after the event;
/// upstream leaves the same margin implicitly).
pub const CONSOLE_CLOSE_BUDGET_MS: u64 = 4_500;

/// Set once the shutdown triggered by a signal is complete (terminal
/// restored, `session_shutdown` emitted, shell trees killed).
static CONSOLE_SHUTDOWN_COMPLETE: AtomicBool = AtomicBool::new(false);

/// The mode's "start the graceful shutdown now" callback.
type ConsoleCloseCallback = Arc<dyn Fn() + Send + Sync>;
static CONSOLE_CLOSE_CALLBACK: OnceLock<ConsoleCloseCallback> = OnceLock::new();

/// Whether a console close (or any signal) asked for this shutdown — the
/// interactive mode keeps the OSC 7577 resume command in that case (the
/// terminal needs it), and clears it only for an interactive quit
/// (program-resume-reporter.ts:19-20 @ fb0fe823).
static SIGNAL_SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Record that the running shutdown was requested by a signal (SIGTERM,
/// SIGHUP, console close, Ctrl+Break) rather than by the user.
pub fn mark_signal_shutdown() {
    SIGNAL_SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Whether a signal requested the current shutdown.
pub fn signal_shutdown_requested() -> bool {
    SIGNAL_SHUTDOWN.load(Ordering::SeqCst)
}

/// The graceful shutdown finished: a blocking console-close handler returns
/// now instead of waiting for the budget.
pub fn mark_console_shutdown_complete() {
    CONSOLE_SHUTDOWN_COMPLETE.store(true, Ordering::SeqCst);
}

/// Install the console-close handler: `on_close` runs on the handler thread
/// when the window/tab closes (it must only signal the shutdown, never
/// touch the terminal). Returns whether a handler was installed.
pub fn install_console_close_handler(on_close: ConsoleCloseCallback) -> bool {
    let _ = CONSOLE_CLOSE_CALLBACK.set(on_close);
    #[cfg(windows)]
    {
        windows::install_windows_console_close_handler()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        PHANDLER_ROUTINE, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn console_close_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT | CTRL_LOGOFF_EVENT => {
                if let Some(callback) = CONSOLE_CLOSE_CALLBACK.get() {
                    mark_signal_shutdown();
                    callback();
                }
                // Windows ends the process when this returns: give the
                // shutdown its budget.
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(CONSOLE_CLOSE_BUDGET_MS);
                while !CONSOLE_SHUTDOWN_COMPLETE.load(Ordering::SeqCst)
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                1
            }
            // Ctrl+C and Ctrl+Break belong to tokio's streams / the TUI.
            CTRL_C_EVENT | CTRL_BREAK_EVENT => 0,
            _ => 0,
        }
    }

    pub(super) fn install_windows_console_close_handler() -> bool {
        let handler: PHANDLER_ROUTINE = Some(console_close_handler);
        // SAFETY: the handler is a plain `extern "system"` function.
        unsafe { SetConsoleCtrlHandler(handler, 1) != 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_shutdown_flag_round_trips() {
        SIGNAL_SHUTDOWN.store(false, Ordering::SeqCst);
        assert!(!signal_shutdown_requested());
        mark_signal_shutdown();
        assert!(signal_shutdown_requested());
        SIGNAL_SHUTDOWN.store(false, Ordering::SeqCst);
    }

    #[test]
    fn install_is_a_no_op_off_windows() {
        if !cfg!(windows) {
            assert!(!install_console_close_handler(Arc::new(|| {})));
        }
    }
}
