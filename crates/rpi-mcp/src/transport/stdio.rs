//! stdio transport: child-process management with LF-delimited JSON-RPC
//! framing (port of `packages/mcp/src/transports/stdio.ts` @ 23b38e60,
//! v1.10.0; first ported @ b4afdddf).
//!
//! Shutdown follows the spec: close stdin and let the server exit, then
//! SIGTERM the process group, then SIGKILL after `close_timeout_ms`. The
//! process group covers wrappers like `npx`/`uvx`, so children do not
//! outlive the direct child (G4 red line).

#[cfg(any(unix, windows))]
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(any(unix, windows))]
use std::sync::{Once, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::AbortHandle;

use super::{DEFAULT_MAX_MESSAGE_BYTES, McpTransport, McpTransportError, TransportEvents};

/// `DEFAULT_MAX_STDERR_BYTES` (stdio.ts:7).
const DEFAULT_MAX_STDERR_BYTES: usize = 64 * 1024;
/// `DEFAULT_CLOSE_TIMEOUT_MS` (stdio.ts:8).
const DEFAULT_CLOSE_TIMEOUT_MS: u64 = 2_000;
/// `STDIN_CLOSE_GRACE_MS` (stdio.ts:10): how long a server gets to exit on
/// its own after stdin closes before SIGTERM.
const STDIN_CLOSE_GRACE_MS: u64 = 500;
/// How often the monitor polls for the child's exit. `tokio::process::Child`
/// can be waited on exactly once, and spawn/close race for it, so both paths
/// observe the exit through `try_wait`.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[cfg(unix)]
fn live_process_groups() -> &'static Mutex<BTreeSet<i32>> {
    LIVE_PROCESS_GROUPS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

#[cfg(unix)]
extern "C" fn terminate_live_process_groups() {
    let Some(groups) = LIVE_PROCESS_GROUPS.get() else {
        return;
    };
    for pid in lock(groups).iter().copied() {
        // SAFETY: each tracked id is a process group created by this module.
        // This is an ordinary exit callback, not a signal handler.
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
    }
}

#[cfg(unix)]
static LIVE_PROCESS_GROUPS: OnceLock<Mutex<BTreeSet<i32>>> = OnceLock::new();

#[cfg(unix)]
fn track_process_group(pid: u32) {
    static EXIT_HOOK: Once = Once::new();
    EXIT_HOOK.call_once(|| {
        // SAFETY: the callback remains valid for the life of the process and
        // only signals groups still owned by a live transport.
        unsafe {
            libc::atexit(terminate_live_process_groups);
        }
    });
    lock(live_process_groups()).insert(pid as i32);
}

#[cfg(unix)]
fn untrack_process_group(pid: u32) {
    lock(live_process_groups()).remove(&(pid as i32));
}

#[cfg(windows)]
fn live_windows_pids() -> &'static Mutex<BTreeSet<u32>> {
    LIVE_WINDOWS_PIDS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

#[cfg(windows)]
static LIVE_WINDOWS_PIDS: OnceLock<Mutex<BTreeSet<u32>>> = OnceLock::new();

#[cfg(windows)]
unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

#[cfg(windows)]
fn taskkill_path() -> std::path::PathBuf {
    std::path::Path::new(
        &std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows")),
    )
    .join("System32")
    .join("taskkill.exe")
}

#[cfg(windows)]
fn taskkill_command(pids: &[u32]) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut args: Vec<String> = vec!["/F".to_owned(), "/T".to_owned()];
    for pid in pids {
        args.push("/PID".to_owned());
        args.push(pid.to_string());
    }
    let mut command = std::process::Command::new(taskkill_path());
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// `killLiveServers` (stdio.ts:53) on Windows: exiting kills each direct
/// child (the job object), after which `taskkill /T` no longer finds what a
/// wrapper such as cmd.exe started, so wait for it (bounded to 2s).
#[cfg(windows)]
extern "C" fn terminate_live_windows_pids() {
    let Some(pids) = LIVE_WINDOWS_PIDS.get() else {
        return;
    };
    let pids: Vec<u32> = lock(pids).iter().copied().collect();
    if pids.is_empty() {
        return;
    }
    if let Ok(mut child) = taskkill_command(&pids).spawn() {
        let deadline = std::time::Instant::now() + Duration::from_millis(2_000);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    break;
                }
            }
        }
    }
}

#[cfg(windows)]
fn track_windows_pid(pid: u32) {
    static EXIT_HOOK: Once = Once::new();
    EXIT_HOOK.call_once(|| {
        // SAFETY: the callback remains valid for the life of the process and
        // only kills tracked server trees.
        unsafe {
            atexit(terminate_live_windows_pids);
        }
    });
    lock(live_windows_pids()).insert(pid);
}

#[cfg(windows)]
fn untrack_windows_pid(pid: u32) {
    lock(live_windows_pids()).remove(&pid);
}

#[cfg(windows)]
mod windows_job {
    use std::io;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    /// A job object whose last handle closes with this process: when the host
    /// dies, the whole server process tree is terminated with it.
    pub struct KillOnCloseJob(HANDLE);

    // SAFETY: the handle is only used by the owning `StdioTransport` through
    // its `Mutex`; job-object handles may be used from any thread, and the
    // struct owns the handle exclusively (closing it in `Drop`).
    unsafe impl Send for KillOnCloseJob {}

    impl Drop for KillOnCloseJob {
        fn drop(&mut self) {
            // SAFETY: the handle was created by `CreateJobObjectW` and is
            // closed exactly once here.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub fn create() -> Option<KillOnCloseJob> {
        // SAFETY: plain job-object calls; the information struct is a live
        // local of the documented size.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&information).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if set == 0 {
                CloseHandle(job);
                return None;
            }
            Some(KillOnCloseJob(job))
        }
    }

    pub fn assign(job: &KillOnCloseJob, process: HANDLE) -> io::Result<()> {
        // SAFETY: both handles are valid for the duration of the call.
        let assigned = unsafe { AssignProcessToJobObject(job.0, process) };
        if assigned == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// stderr line callback (`onStderr`, stdio.ts:61).
pub type StderrCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// `stderr` option (stdio.ts:59).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StderrMode {
    #[default]
    Pipe,
    Inherit,
}

/// `StdioTransportOptions` (stdio.ts:52).
#[derive(Clone)]
pub struct StdioTransportOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    /// Inherit the process environment under `env` (default true).
    pub inherit_env: bool,
    pub stderr: StderrMode,
    pub on_stderr: Option<StderrCallback>,
    pub max_message_bytes: Option<usize>,
    pub max_stderr_bytes: Option<usize>,
    pub close_timeout_ms: Option<u64>,
}

impl StdioTransportOptions {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            cwd: None,
            env: HashMap::new(),
            inherit_env: true,
            stderr: StderrMode::Pipe,
            on_stderr: None,
            max_message_bytes: None,
            max_stderr_bytes: None,
            close_timeout_ms: None,
        }
    }
}

/// Shared process handles; the monitor task and the transport both need
/// access without borrowing the transport.
struct StdioState {
    child: AsyncMutex<Option<Child>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    disconnected: AtomicBool,
    disconnect: Notify,
    #[cfg(not(unix))]
    exited: AtomicBool,
}

/// stdio transport (`StdioTransport`, stdio.ts:67).
pub struct StdioTransport {
    options: StdioTransportOptions,
    events: Arc<TransportEvents>,
    state: Arc<StdioState>,
    lines: Arc<Mutex<super::lines::JsonRpcLineReader>>,
    started: AtomicBool,
    closed: Arc<AtomicBool>,
    pid: Arc<Mutex<Option<u32>>>,
    /// Reader task abort handles: after the close deadline they are aborted
    /// so a process no kill reaches cannot hold the pipes open forever.
    readers: Arc<Mutex<Vec<AbortHandle>>>,
    #[cfg(windows)]
    windows_job: Mutex<Option<windows_job::KillOnCloseJob>>,
}

impl StdioTransport {
    pub fn new(options: StdioTransportOptions) -> Self {
        let events = Arc::new(TransportEvents::default());
        let lines = super::lines::JsonRpcLineReader::new(
            events.clone(),
            options.on_stderr.clone(),
            options
                .max_message_bytes
                .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES),
            options.max_stderr_bytes.unwrap_or(DEFAULT_MAX_STDERR_BYTES),
        );
        Self {
            options,
            events,
            state: Arc::new(StdioState {
                child: AsyncMutex::new(None),
                stdin: AsyncMutex::new(None),
                disconnected: AtomicBool::new(false),
                disconnect: Notify::new(),
                #[cfg(not(unix))]
                exited: AtomicBool::new(false),
            }),
            lines: Arc::new(Mutex::new(lines)),
            started: AtomicBool::new(false),
            closed: Arc::new(AtomicBool::new(false)),
            pid: Arc::new(Mutex::new(None)),
            readers: Arc::new(Mutex::new(Vec::new())),
            #[cfg(windows)]
            windows_job: Mutex::new(None),
        }
    }

    /// `get pid` (stdio.ts:79).
    pub fn pid(&self) -> Option<u32> {
        *lock(&self.pid)
    }

    /// `get stderr` (stdio.ts:83): captured tail of the server's stderr.
    pub fn stderr(&self) -> String {
        lock(&self.lines).stderr()
    }

    fn spawn(&self) -> Result<Child, McpTransportError> {
        let mut command = Command::new(&self.options.command);
        command
            .args(&self.options.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        command.stderr(match self.options.stderr {
            StderrMode::Pipe => Stdio::piped(),
            StderrMode::Inherit => Stdio::inherit(),
        });
        if let Some(cwd) = &self.options.cwd {
            command.current_dir(cwd);
        }
        if self.options.inherit_env {
            // `{...process.env, ...options.env}` (stdio.ts:97).
            let mut env: HashMap<String, String> = std::env::vars_os()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            for (key, value) in &self.options.env {
                env.insert(key.clone(), value.clone());
            }
            command.env_clear().envs(env);
        } else {
            command.env_clear().envs(self.options.env.clone());
        }
        #[cfg(unix)]
        {
            // Own process group so the whole tree can be signaled
            // (`detached: USE_PROCESS_GROUPS`, stdio.ts:20/104).
            command.process_group(0);
        }
        let child = command.spawn().map_err(|error| {
            McpTransportError::Io(format!("failed to spawn {}: {error}", self.options.command))
        })?;
        #[cfg(windows)]
        if let Some(pid) = child.id() {
            let mut slot = lock(&self.windows_job);
            if slot.is_none() {
                *slot = windows_job::create();
            }
            if let Some(job) = slot.as_ref()
                && let Some(handle) = child.raw_handle()
            {
                let _ = windows_job::assign(job, handle.cast());
            }
            track_windows_pid(pid);
        }
        Ok(child)
    }

    /// `killProcessTree` (stdio.ts:24): the process group where possible,
    /// the direct child otherwise.
    fn kill_process_tree(pid: Option<u32>, signal: KillSignal) {
        let Some(pid) = pid else {
            return;
        };
        #[cfg(unix)]
        {
            let signal = match signal {
                KillSignal::Term => libc::SIGTERM,
                KillSignal::Kill => libc::SIGKILL,
            };
            // Negative pid targets the process group. If the group is gone
            // or was never created, upstream falls back to the direct child.
            // SAFETY: both forms target only the child or its owned group.
            unsafe {
                if libc::kill(-(pid as i32), signal) != 0 {
                    libc::kill(pid as i32, signal);
                }
            }
        }
        #[cfg(windows)]
        {
            // Windows has no graceful signals; `taskkill /T /F` reaps the
            // tree (stdio.ts:31). Best effort.
            let _ = signal;
            let _ = taskkill_command(&[pid]).spawn();
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = signal;
            let _ = pid;
        }
    }

    fn start_monitor(&self, readers: [Option<tokio::task::JoinHandle<()>>; 2]) {
        let state = self.state.clone();
        let events = self.events.clone();
        let lines = self.lines.clone();
        let pid_cell = self.pid.clone();
        #[cfg(unix)]
        let closed = self.closed.clone();
        let pid = *lock(&self.pid);
        tokio::spawn(async move {
            loop {
                let status = {
                    let mut guard = state.child.lock().await;
                    match guard.as_mut() {
                        Some(child) => child.try_wait(),
                        None => return,
                    }
                };
                match status {
                    Ok(Some(_)) => break,
                    Ok(None) => tokio::time::sleep(EXIT_POLL_INTERVAL).await,
                    Err(_) => break,
                }
            }
            #[cfg(windows)]
            if let Some(pid) = pid {
                // Remove the pid as soon as the child exits, before Windows
                // can reuse it for another process (stdio.ts:131).
                untrack_windows_pid(pid);
            }
            #[cfg(not(unix))]
            state.exited.store(true, Ordering::SeqCst);
            // A server that ended on its own can leave children behind (a
            // wrapper's server, a helper with pipes of its own); `close()`
            // signals the group only while it knows the child. Signal the
            // group before waiting for the readers, which those children may
            // hold open.
            #[cfg(unix)]
            if !closed.load(Ordering::SeqCst) {
                StdioTransport::kill_process_tree(pid, KillSignal::Term);
            }
            for reader in readers.into_iter().flatten() {
                let _ = reader.await;
            }
            #[cfg(unix)]
            if let Some(pid) = pid {
                untrack_process_group(pid);
            }
            *lock(&pid_cell) = None;
            *state.child.lock().await = None;
            state.disconnected.store(true, Ordering::SeqCst);
            state.disconnect.notify_waiters();
            lock(&lines).end();
            events.emit_close();
        });
    }
}

#[cfg(unix)]
impl Drop for StdioTransport {
    fn drop(&mut self) {
        let pid = lock(&self.pid).take();
        if let Some(pid) = pid {
            // No caller remains to run the graceful close ladder.
            Self::kill_process_tree(Some(pid), KillSignal::Kill);
            untrack_process_group(pid);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum KillSignal {
    Term,
    Kill,
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(McpTransportError::Other(
                "MCP stdio transport already started".to_owned(),
            ));
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(McpTransportError::ConnectionClosed);
        }
        let mut child = self.spawn()?;
        *lock(&self.pid) = child.id();
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            track_process_group(pid);
        }
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        *self.state.stdin.lock().await = child.stdin.take();
        *self.state.child.lock().await = Some(child);

        let lines = self.lines.clone();
        let stdout_handle = stdout.map(|stdout| {
            let lines = lines.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stdout);
                let mut buffer = [0u8; 8192];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => lock(&lines).read_stdout(&buffer[..read]),
                    }
                }
            })
        });
        let stderr_handle = stderr.map(|stderr| {
            tokio::spawn(async move {
                let mut stream = BufReader::new(stderr);
                let mut buffer = [0u8; 4096];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => lock(&lines).read_stderr(&buffer[..read]),
                    }
                }
            })
        });
        *lock(&self.readers) = stdout_handle
            .iter()
            .chain(stderr_handle.iter())
            .map(tokio::task::JoinHandle::abort_handle)
            .collect();
        self.start_monitor([stdout_handle, stderr_handle]);
        Ok(())
    }

    async fn send(&self, message: serde_json::Value) -> Result<(), McpTransportError> {
        if !self.started.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
            return Err(McpTransportError::ConnectionClosed);
        }
        let payload = format!("{message}\n");
        let mut guard = self.state.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpTransportError::ConnectionClosed);
        };
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|error| McpTransportError::Io(error.to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|error| McpTransportError::Io(error.to_string()))
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // Close stdin and let the server exit.
        drop(self.state.stdin.lock().await.take());
        let pid = *lock(&self.pid);
        if pid.is_none() {
            self.events.emit_close();
            return Ok(());
        }
        #[cfg(not(unix))]
        if self.state.exited.load(Ordering::SeqCst) {
            return Ok(());
        }
        let close_timeout = Duration::from_millis(
            self.options
                .close_timeout_ms
                .unwrap_or(DEFAULT_CLOSE_TIMEOUT_MS),
        );
        let grace = Duration::from_millis(STDIN_CLOSE_GRACE_MS).min(close_timeout);
        if !wait_for_disconnect(&self.state, grace).await {
            StdioTransport::kill_process_tree(pid, KillSignal::Term);
            if !wait_for_disconnect(&self.state, close_timeout).await {
                StdioTransport::kill_process_tree(pid, KillSignal::Kill);
                // A process no kill reaches (another process group; on
                // Windows, the child of a server that already exited) can
                // hold the pipes open forever, and the close event waits for
                // them. Abort the reader tasks and finish at the deadline
                // (#12749).
                for reader in lock(&self.readers).drain(..) {
                    reader.abort();
                }
                #[cfg(unix)]
                if let Some(pid) = pid {
                    untrack_process_group(pid);
                }
                #[cfg(windows)]
                if let Some(pid) = pid {
                    untrack_windows_pid(pid);
                }
                *lock(&self.pid) = None;
                *self.state.child.lock().await = None;
                self.state.disconnected.store(true, Ordering::SeqCst);
                self.state.disconnect.notify_waiters();
                lock(&self.lines).end();
                self.events.emit_close();
                return Ok(());
            }
        }
        *self.state.child.lock().await = None;
        Ok(())
    }

    fn stderr_tail(&self) -> Option<String> {
        Some(self.stderr())
    }

    fn events(&self) -> Arc<TransportEvents> {
        self.events.clone()
    }
}

async fn wait_until_disconnected(state: &StdioState) {
    loop {
        let notified = state.disconnect.notified();
        tokio::pin!(notified);
        // Register before re-checking: notify_waiters stores no permit.
        notified.as_mut().enable();
        if state.disconnected.load(Ordering::SeqCst) {
            break;
        }
        notified.await;
    }
}

async fn wait_for_disconnect(state: &StdioState, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, wait_until_disconnected(state))
        .await
        .is_ok()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn process_group_failure_falls_back_to_the_direct_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn direct child");
        StdioTransport::kill_process_tree(Some(child.id()), KillSignal::Term);
        let mut exited = false;
        for _ in 0..100 {
            if child.try_wait().expect("child status").is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
            panic!("direct child was not signaled after the process-group miss");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn disconnect_waiters_observe_the_final_notification() {
        let state = Arc::new(StdioState {
            child: AsyncMutex::new(None),
            stdin: AsyncMutex::new(None),
            disconnected: AtomicBool::new(false),
            disconnect: Notify::new(),
            #[cfg(not(unix))]
            exited: AtomicBool::new(false),
        });
        let waiters: Vec<_> = (0..32)
            .map(|_| {
                let state = state.clone();
                tokio::spawn(async move { wait_until_disconnected(&state).await })
            })
            .collect();
        tokio::task::yield_now().await;
        state.disconnected.store(true, Ordering::SeqCst);
        state.disconnect.notify_waiters();
        let results =
            tokio::time::timeout(Duration::from_secs(1), futures::future::join_all(waiters))
                .await
                .expect("all waiters observe disconnect");
        assert!(results.into_iter().all(|result| result.is_ok()));
    }
}
