//! SIGTSTP while the TUI owns the terminal (Pi v1.6.0 #12283, follow-up
//! #12339; `TUI.setSuspendSignalHandler()`, tui.ts:1098-1114 @ fb0fe823).
//!
//! `kill -TSTP` from outside rpi used to stop the process without restoring
//! the terminal, which left mouse tracking and the Kitty keyboard protocol
//! on at the shell prompt and turned mouse movement into garbage input.
//! While a TUI owns the terminal — from `start()` until `stop()` — SIGTSTP
//! is caught: the TUI is stopped (terminal restored) and the process is
//! then stopped with the default action, so `fg` brings it back and the
//! SIGCONT path restarts the TUI (`handleCtrlZ`, interactive-mode.ts
//! @ fb0fe823). After `stop()` the listener is gone, so a child that owns
//! the terminal afterwards (external editor, interactive command) is
//! suspended normally.
//!
//! Intentional differences: none in behavior. The signal handler runs in
//! signal context and only writes one byte to a self-pipe
//! (async-signal-safe `write`); a dedicated listener thread reads it and
//! runs the suspend handler off the signal stack. Only real changes touch
//! the disposition: removing the handler restores `SIG_DFL`.

#![cfg(unix)]

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The suspend handler (`suspendSignalHandler`); set through
/// [`set_suspend_signal_handler`].
static HANDLER: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
/// `ownsTerminal` (tui.ts:606): the TUIs currently owning the terminal,
/// from `start()` until `stop()`, keyed by instance address. Unlike a
/// "stopped" flag this is empty before the first start. The terminal is
/// owned while the set is non-empty (a mode switch starts the next renderer
/// before the previous one stops).
static OWNERS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// `suspendSignalListening` (tui.ts:607): whether our disposition is the
/// installed one.
static LISTENING: AtomicBool = AtomicBool::new(false);
/// Self-pipe write end; the read end belongs to the listener thread.
static PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sigtstp(_signal: libc::c_int) {
    // Async-signal-safe: a single write(2) of one byte.
    let fd = PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = b"s";
        // SAFETY: `byte` is a valid one-byte buffer for the call.
        unsafe {
            libc::write(fd, byte.as_ptr() as *const libc::c_void, 1);
        }
    }
}

/// The listener thread's read end, kept open for the process lifetime.
static PIPE_R: AtomicI32 = AtomicI32::new(-1);

fn ensure_pipe_and_listener() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let mut fds = [0i32; 2];
        // SAFETY: `fds` is a valid two-int buffer for pipe(2).
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        PIPE_W.store(fds[1], Ordering::SeqCst);
        PIPE_R.store(fds[0], Ordering::SeqCst);
        // Non-blocking write end so a full pipe never blocks the signal
        // handler (the listener drains it; a dropped byte only means the
        // suspend request coalesced with an earlier one).
        // SAFETY: fcntl on our own descriptor.
        unsafe {
            let flags = libc::fcntl(fds[1], libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        std::thread::Builder::new()
            .name("rpi-sigtstp".to_string())
            .spawn(|| {
                let mut byte = [0u8; 1];
                loop {
                    // SAFETY: reading from our own pipe into a one-byte buffer.
                    let n = unsafe {
                        libc::read(
                            PIPE_R.load(Ordering::SeqCst),
                            byte.as_mut_ptr() as *mut libc::c_void,
                            1,
                        )
                    };
                    if n == 1
                        && let Ok(handler) = HANDLER.lock()
                        && owns_terminal()
                        && let Some(handler) = handler.as_ref()
                    {
                        handler();
                    } else if n < 0 {
                        let errno = std::io::Error::last_os_error()
                            .raw_os_error()
                            .unwrap_or_default();
                        if errno == libc::EINTR {
                            continue;
                        }
                    }
                    std::thread::yield_now();
                }
            })
            .ok();
    });
}

fn update_listener() {
    let listen = owns_terminal() && HANDLER.lock().map(|h| h.is_some()).unwrap_or(false);
    if listen == LISTENING.load(Ordering::SeqCst) {
        return;
    }
    ensure_pipe_and_listener();
    if PIPE_W.load(Ordering::SeqCst) < 0 {
        return;
    }
    // SAFETY: sigaction on SIGTSTP with a plain `extern "C"` handler.
    unsafe {
        if listen {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigtstp as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            // SA_RESTART: the stopped read(2) of the stdin thread resumes.
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGTSTP, &action, std::ptr::null_mut());
        } else {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGTSTP, &action, std::ptr::null_mut());
        }
    }
    LISTENING.store(listen, Ordering::SeqCst);
}

/// `setSuspendSignalHandler(handler)` (tui.ts:1098-1102 @ fb0fe823): the
/// handler called when the process receives SIGTSTP while the TUI owns the
/// terminal; `None` clears it. Installing while the terminal is owned
/// takes effect at once; removing restores the default action.
pub fn set_suspend_signal_handler(handler: Option<Arc<dyn Fn() + Send + Sync>>) {
    if let Ok(mut slot) = HANDLER.lock() {
        *slot = handler;
    }
    update_listener();
}

/// `start()` (tui.ts:1055-1056): this TUI owns the terminal from now on.
pub(crate) fn on_terminal_start(owner: usize) {
    if let Ok(mut owners) = OWNERS.lock() {
        owners.push(owner);
    }
    update_listener();
}

/// `stop()` (tui.ts:1139-1140): the listener goes last, so a SIGTSTP during
/// the restore above is caught (and dropped when the listener goes) instead
/// of stopping the process with the terminal half restored.
pub(crate) fn on_terminal_stop(owner: usize) {
    if let Ok(mut owners) = OWNERS.lock() {
        owners.retain(|tracked| *tracked != owner);
    }
    update_listener();
}

/// Whether some TUI currently owns the terminal (diagnostics).
pub fn owns_terminal() -> bool {
    OWNERS
        .lock()
        .map(|owners| !owners.is_empty())
        .unwrap_or(false)
}

/// Stop the process the way the default action would, after the terminal
/// has been restored: the disposition is already `SIG_DFL` here (the TUI
/// stop removed the listener), so a plain `kill(0, SIGTSTP)` suspends the
/// whole process group like upstream `process.kill(0, "SIGTSTP")`.
pub fn suspend_process_group() {
    // SAFETY: kill(0, SIGTSTP) signals the caller's process group; no
    // memory access.
    unsafe {
        libc::kill(0, libc::SIGTSTP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Serializes tests that touch the process-global disposition
    /// (Rust test threads run in parallel).
    static GLOBALS_LOCK: Mutex<()> = Mutex::new(());

    /// A test handler that records the call instead of suspending the test
    /// process (the real handler stops the TUI and calls
    /// [`suspend_process_group`]).
    #[test]
    fn sigtstp_reaches_the_handler_only_while_the_terminal_is_owned() {
        let _lock = GLOBALS_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const OWNER: usize = 0x5117_0001;
        set_suspend_signal_handler(None);
        assert!(
            !LISTENING.load(Ordering::SeqCst),
            "no handler → no listener regardless of other TUIs"
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_handler = Arc::clone(&calls);
        set_suspend_signal_handler(Some(Arc::new(move || {
            calls_for_handler.fetch_add(1, Ordering::SeqCst);
        })));
        on_terminal_start(OWNER);
        assert!(
            LISTENING.load(Ordering::SeqCst),
            "listening while owning the terminal"
        );
        // SAFETY: raising SIGTSTP in-process with our handler installed.
        unsafe {
            libc::raise(libc::SIGTSTP);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the handler ran off the signal stack"
        );

        on_terminal_stop(OWNER);
        if !owns_terminal() {
            assert!(
                !LISTENING.load(Ordering::SeqCst),
                "listener removed on stop()"
            );
            // A child owning the terminal afterwards is suspended normally:
            // the disposition is SIG_DFL again.
            let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigaction(libc::SIGTSTP, std::ptr::null(), &mut current);
            }
            assert_eq!(
                current.sa_sigaction,
                libc::SIG_DFL,
                "SIG_DFL restored for a child that owns the terminal"
            );
        }
        // While another TUI still owns the terminal the listener stays on.
        set_suspend_signal_handler(None);
        on_terminal_start(OWNER);
        assert!(
            !LISTENING.load(Ordering::SeqCst),
            "no handler → no listener even while owning the terminal"
        );
        on_terminal_stop(OWNER);
    }

    #[test]
    fn handler_set_while_owning_the_terminal_installs_at_once() {
        let _lock = GLOBALS_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const OWNER: usize = 0x5117_0002;
        set_suspend_signal_handler(None);
        on_terminal_start(OWNER);
        assert!(!LISTENING.load(Ordering::SeqCst));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_handler = Arc::clone(&calls);
        set_suspend_signal_handler(Some(Arc::new(move || {
            calls_for_handler.fetch_add(1, Ordering::SeqCst);
        })));
        assert!(
            LISTENING.load(Ordering::SeqCst),
            "installed without an off/on pair"
        );
        on_terminal_stop(OWNER);
        set_suspend_signal_handler(None);
    }
}
