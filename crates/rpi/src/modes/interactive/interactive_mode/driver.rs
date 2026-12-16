//! The `rpi-tui-driver` thread (KI-28; N-1 of the rc.4 overall review).
//!
//! Upstream has no separate render thread: an uncaught exception in the
//! event loop reaches `uncaughtCrash` (interactive-mode.ts:3613-3639 @
//! fb0fe823), which restores the terminal, prints the error and exits the
//! process. In rpi the render loop is a thread of its own, so a panic inside
//! a component render (KI-25 was one) unwinds that thread only. The
//! process-global panic hook (`rpi_tui::recovery`) still restores the
//! terminal and the default hook still prints the message, but before this
//! boundary the thread simply ended: the run loop kept waiting for input
//! that nothing delivered any more, an in-flight turn kept running unseen,
//! and only Ctrl+C (exit 130, no cleanup) or a signal ended the process.
//!
//! The driver now catches the panic, records it and signals the run loop's
//! shutdown watch — the channel the signal handlers use — so the run loop
//! aborts the in-flight turn and runs the crash path of `shutdown`: no
//! transcript re-render (the component that panicked must not be rendered
//! again), the session finalization of any exit, a crash log under the
//! agent directory, exit code 101.
//!
//! The boundary is scoped to the driver thread on purpose. A panic in any
//! other worker thread still only unwinds that thread (the design note at
//! the top of `rpi-tui/src/recovery.rs`): exiting the process for those was
//! rejected when the hook was written, and a thread that is not the render
//! loop does not leave the UI dead.

use std::any::Any;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rpi_tui::tui_handle::TuiHandle;

use super::{InteractiveUi, lock};

/// The TUI driver thread's maximum pump wait: bounds both render latency for
/// session events and shutdown response time (upstream has no equivalent —
/// the event loop is always awake; here the driver polls with this cap).
pub(super) const DRIVER_PUMP_CAP: Duration = Duration::from_millis(50);

/// The name of the crash log under `<agent dir>/logs/`.
pub(super) const CRASH_LOG_FILE: &str = "rpi-crash.log";

/// How long session cleanup may run after the terminal is lost
/// (interactive-mode.ts:328-330 @ 23b38e60): nobody is left to press Ctrl+C
/// or close the window, so a hung `session_shutdown` handler must not keep a
/// headless process alive.
pub(super) const TERMINAL_LOST_EXIT_TIMEOUT_MS: u64 = 5000;

/// A driver panic as the run loop sees it: the message, and the report the
/// panic hook recorded on the panicking thread (message, location and a
/// backtrace) when a hook is installed — taken right after the catch, so a
/// later panic on another thread cannot be reported under this message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DriverCrash {
    pub(super) message: String,
    pub(super) report: Option<String>,
}

impl DriverCrash {
    /// The text for the crash log: the hook's report, else the message.
    pub(super) fn log_body(&self) -> &str {
        self.report.as_deref().unwrap_or(&self.message)
    }
}

/// The cell the driver thread fills on its crash; the run loop reads it
/// after the shutdown watch fires.
pub(super) type DriverCrashCell = Arc<Mutex<Option<DriverCrash>>>;

/// The message of a panic payload (`&str` or `String`, as `panic!` produces
/// them; `Box<Any>` for anything else).
pub(super) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

/// One pump/drain iteration; `Err(payload)` when either step panics. The
/// panic hook has already run (terminal restored, message printed) by the
/// time the payload arrives here.
fn pump_once(
    ui: &TuiHandle,
    shared: &InteractiveUi,
    timeout: Duration,
) -> Result<(), Box<dyn Any + Send>> {
    catch_unwind(AssertUnwindSafe(|| {
        ui.pump(Some(timeout));
        shared.drain_events();
    }))
}

/// Wait until the next pending deadline, capped at [`DRIVER_PUMP_CAP`].
fn next_wait(ui: &TuiHandle) -> Duration {
    ui.next_deadline()
        .map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(DRIVER_PUMP_CAP)
        })
        .unwrap_or(DRIVER_PUMP_CAP)
}

/// The driver loop, as the thread body: pump and drain until `stop` is set.
/// Returns `false` on an orderly stop and `true` after a panic, which is
/// recorded in `crash` — the loop never resumes after one, because the
/// renderer state it left behind is not trusted. Never panics itself.
pub(super) fn run_driver_loop(
    ui: &TuiHandle,
    shared: &InteractiveUi,
    stop: &AtomicBool,
    crash: &DriverCrashCell,
) -> bool {
    while !stop.load(Ordering::Relaxed) {
        if let Some(message) = rpi_tui::terminal::take_terminal_lost_error() {
            record_terminal_lost_with_timeout(
                shared,
                message,
                Duration::from_millis(TERMINAL_LOST_EXIT_TIMEOUT_MS),
            );
            return false;
        }
        if let Err(payload) = pump_once(ui, shared, next_wait(ui)) {
            *lock(crash) = Some(DriverCrash {
                message: panic_message(payload.as_ref()),
                report: rpi_tui::recovery::take_last_panic_report(),
            });
            return true;
        }
        if let Some(message) = rpi_tui::terminal::take_terminal_lost_error() {
            record_terminal_lost_with_timeout(
                shared,
                message,
                Duration::from_millis(TERMINAL_LOST_EXIT_TIMEOUT_MS),
            );
            return false;
        }
    }
    false
}

/// Handle a dead-terminal I/O error (interactive-mode.ts:4653-4670 @
/// 23b38e60): record it once, write `rpi-crash.log`, arm the bounded exit
/// timer that clears tracked detached children and exits 129, and signal the
/// run loop's shutdown watch so `session_shutdown` still runs. Writes nothing
/// to the terminal (it is gone). Returns `true` when this was the first
/// detection.
pub(super) fn record_terminal_lost_with_timeout(
    shared: &InteractiveUi,
    message: String,
    timeout: Duration,
) -> bool {
    {
        let mut slot = lock(&shared.terminal_lost);
        if slot.is_some() {
            return false;
        }
        *slot = Some(message.clone());
    }
    let agent_dir = lock(&shared.agent_dir).clone();
    if let Err(error) = write_terminal_lost_log(&agent_dir, crate::config::VERSION, &message) {
        tracing::warn!("terminal_lost crash log could not be written: {error}");
    }
    let session = shared.session();
    let exit_hook = lock(&shared.terminal_lost_exit).clone();
    let spawned = std::thread::Builder::new()
        .name("rpi-terminal-lost-exit".to_string())
        .spawn(move || {
            std::thread::sleep(timeout);
            session.kill_tracked_shell_children();
            exit_hook();
        });
    if spawned.is_err() {
        // Without a timer thread the bounded exit is not armed; the run loop
        // still shuts down and exits 129 through its normal path.
        tracing::warn!("terminal_lost exit timer could not be spawned");
    }
    let _ = shared.shutdown_tx.send(true);
    true
}

/// Handle a dead-terminal error detected outside the driver (for example a
/// failed write during shutdown): first detection records/arms as above.
pub(super) fn record_terminal_lost(shared: &InteractiveUi, message: String) -> bool {
    record_terminal_lost_with_timeout(
        shared,
        message,
        Duration::from_millis(TERMINAL_LOST_EXIT_TIMEOUT_MS),
    )
}

/// Spawn the `rpi-tui-driver` thread. On a panic the thread records it and
/// sends on the run loop's shutdown watch (`InteractiveUi::shutdown_tx`,
/// the channel the signal handlers use), then ends; the run loop's
/// `shutdown` performs the rest.
pub(super) fn spawn_driver(
    ui: TuiHandle,
    shared: Arc<InteractiveUi>,
    stop: Arc<AtomicBool>,
    crash: DriverCrashCell,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("rpi-tui-driver".to_string())
        .spawn(move || {
            if run_driver_loop(&ui, &shared, &stop, &crash) {
                let _ = shared.shutdown_tx.send(true);
            }
        })
        .expect("spawn TUI driver thread")
}

/// Where the crash log goes: `<agent dir>/logs/rpi-crash.log` (the
/// `logs/` directory `rpi.log` is written to, `core/logging.rs`), created on
/// demand.
pub(super) fn crash_log_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("logs").join(CRASH_LOG_FILE)
}

/// Write the crash report, keeping the previous one as `rpi-crash.log.1`
/// when that rotation is possible. Every failure is returned to the caller,
/// which only reports it.
pub(super) fn write_crash_log(
    agent_dir: &Path,
    version: &str,
    crash: &DriverCrash,
    backtrace: &str,
) -> std::io::Result<PathBuf> {
    let path = crash_log_path(agent_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Keep the previous report as `rpi-crash.log.1`. When that rotation is
    // refused (Windows: the `.1` file is open without share-delete), the
    // new report is still written — over the old one, which is better than
    // losing the report of the crash that is being handled (rc.5 review
    // P2-9).
    let previous = path.with_extension("log.1");
    match std::fs::rename(&path, &previous) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) if path.exists() => {}
        Err(error) => return Err(error),
    }
    let mut body = format!(
        "{app} {version}: the TUI driver thread (rpi-tui-driver) panicked at {at}\n\
         panic: {message}\n\
         terminal: restored by the panic hook; the session was finalized before the process exited (code 101)\n\n",
        app = crate::config::APP_NAME,
        version = version,
        at = chrono::Utc::now().to_rfc3339(),
        message = crash.message,
    );
    body.push_str(backtrace);
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let mut file = std::fs::File::create(&path)?;
    file.write_all(body.as_bytes())?;
    Ok(path)
}

/// Write the `terminal_lost` report (interactive-mode.ts:4668 @ 23b38e60):
/// the terminal went away, so nothing is printed to stderr; the next start
/// can read the record from the crash log.
pub(super) fn write_terminal_lost_log(
    agent_dir: &Path,
    version: &str,
    message: &str,
) -> std::io::Result<PathBuf> {
    let path = crash_log_path(agent_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let previous = path.with_extension("log.1");
    match std::fs::rename(&path, &previous) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) if path.exists() => {}
        Err(error) => return Err(error),
    }
    let body = format!(
        "{app} {version}: terminal_lost at {at}\n\
         error: {message}\n\
         terminal: the terminal went away; no restore sequence was written, the session was finalized before the process exited (code 129)\n",
        app = crate::config::APP_NAME,
        at = chrono::Utc::now().to_rfc3339(),
    );
    let mut file = std::fs::File::create(&path)?;
    file.write_all(body.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panic_message_reads_both_payload_kinds() {
        let text: Box<dyn Any + Send> = Box::new("start byte index 3 is not a char boundary");
        assert_eq!(
            panic_message(text.as_ref()),
            "start byte index 3 is not a char boundary"
        );
        let owned: Box<dyn Any + Send> = Box::new(String::from("owned"));
        assert_eq!(panic_message(owned.as_ref()), "owned");
        let other: Box<dyn Any + Send> = Box::new(7_u32);
        assert_eq!(panic_message(other.as_ref()), "unknown panic payload");
    }

    /// rc.5 review P2-9: when the rotation to `.log.1` is refused, the new
    /// report is still written (over the old one) instead of being lost.
    #[test]
    fn crash_log_is_written_even_when_the_rotation_is_refused() {
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let path = crash_log_path(tmp.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A previous report exists, and a directory sits where it would be
        // renamed: the rotation is refused on every platform (EISDIR on
        // Unix, ERROR_ACCESS_DENIED on Windows), not merely skipped.
        std::fs::write(&path, "previous report\n").unwrap();
        let refused = path.with_extension("log.1");
        std::fs::create_dir_all(&refused).unwrap();
        write_crash_log(
            tmp.path(),
            "0.1.10-rc.5",
            &DriverCrash {
                message: "kept".into(),
                report: None,
            },
            "bt",
        )
        .expect("written despite the refused rotation");
        assert!(refused.is_dir(), "the refusing directory is untouched");
        let latest = std::fs::read_to_string(&path).unwrap();
        assert!(
            latest.contains("panic: kept") && !latest.contains("previous report"),
            "{latest}"
        );
    }

    #[test]
    fn crash_log_keeps_the_previous_report_and_names_the_agent_logs_dir() {
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let agent_dir = tmp.path();
        let first = write_crash_log(
            agent_dir,
            "0.1.10-rc.5",
            &DriverCrash {
                message: "one".into(),
                report: None,
            },
            "bt-1",
        )
        .expect("first log");
        assert_eq!(first, crash_log_path(agent_dir));
        assert!(first.ends_with("logs/rpi-crash.log"), "{}", first.display());
        let second = write_crash_log(
            agent_dir,
            "0.1.10-rc.5",
            &DriverCrash {
                message: "two".into(),
                report: None,
            },
            "bt-2",
        )
        .expect("second log");
        assert_eq!(second, first);
        let kept = std::fs::read_to_string(first.with_extension("log.1")).expect("previous");
        assert!(
            kept.contains("panic: one") && kept.contains("bt-1"),
            "{kept}"
        );
        let latest = std::fs::read_to_string(&first).expect("latest");
        assert!(
            latest.contains("0.1.10-rc.5") && latest.contains("rpi-tui-driver"),
            "{latest}"
        );
        assert!(
            latest.contains("panic: two") && latest.contains("bt-2"),
            "{latest}"
        );
    }

    #[test]
    fn terminal_lost_log_records_kind_and_rotates() {
        let tmp = crate::modes::interactive::test_support::TempDir::new();
        let path = write_terminal_lost_log(tmp.path(), "0.1.11", "write EPIPE")
            .expect("terminal lost log");
        assert_eq!(path, crash_log_path(tmp.path()));
        let body = std::fs::read_to_string(&path).expect("read log");
        assert!(body.contains("terminal_lost"), "{body}");
        assert!(body.contains("error: write EPIPE"), "{body}");
        assert!(body.contains("code 129"), "{body}");
        let second = write_terminal_lost_log(tmp.path(), "0.1.11", "write EIO").expect("rotate");
        assert_eq!(second, path);
        let previous = std::fs::read_to_string(path.with_extension("log.1")).expect("previous");
        assert!(previous.contains("write EPIPE"), "{previous}");
    }
}
