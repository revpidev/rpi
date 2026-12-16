//! Port of `packages/coding-agent/src/core/tools/bash.ts` @ pi 0.82.1 (2efa728).
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use rpi_agent::error::AgentError;
use rpi_agent::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};
use rpi_ai::types::{TextContent, ToolResultContent};

use crate::tools::output_accumulator::{
    OutputAccumulator, OutputAccumulatorOptions, OutputFileResult, OutputSnapshot,
};
use crate::tools::truncate::{DEFAULT_MAX_BYTES, TruncatedBy, format_size};
use crate::tools::{SessionEnv, ToolContext};

pub const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
pub const MAX_TIMEOUT_SECONDS: f64 = MAX_TIMEOUT_MS as f64 / 1000.0;
const BASH_UPDATE_THROTTLE_MS: u64 = 100;
/// Output limit of `structuredContent.output`, which programmatic callers
/// such as codemode scripts receive (bash.ts:24).
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;
const EXIT_STDIO_GRACE_MS: u64 = 100;
/// P1-2: bounded wait for a killed child to actually exit. The kill is
/// fire-and-forget on every platform (upstream shell.ts:216-240); if the
/// OS-level kill fails or lags (Windows `taskkill` is asynchronous), the
/// loop must still return instead of hanging on `child.wait()` forever.
const KILL_GRACE_MS: u64 = 5_000;

#[derive(Debug, thiserror::Error)]
pub enum BashExecError {
    #[error("aborted")]
    Aborted,
    #[error("timeout:{0}")]
    Timeout(f64),
    #[error("timeout:{timeout}")]
    TimeoutWithShell {
        timeout: f64,
        exit_code: i32,
        after_seconds: f64,
    },
    #[error("{0}")]
    Message(String),
}

pub struct BashExecOptions {
    pub signal: CancellationToken,
    pub timeout: Option<f64>,
    pub env: Option<HashMap<String, String>>,
}

#[async_trait]
pub trait BashOperations: Send + Sync {
    /// Resolves to the exit code. Signal terminations should be reported as
    /// `128 + signal` (bash.ts:64-66, `a8b3dd199`); a `None` exit code is
    /// treated by the bash tool as a failed command.
    async fn exec(
        &self,
        command: &str,
        cwd: &Path,
        options: BashExecOptions,
        on_data: &(dyn Fn(Vec<u8>) + Send + Sync),
    ) -> Result<Option<i32>, BashExecError>;
}

pub struct BashSpawnContext {
    pub command: String,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
}
pub type BashSpawnHook = Arc<dyn Fn(BashSpawnContext) -> BashSpawnContext + Send + Sync>;

pub struct BashToolOptions {
    pub operations: Option<Arc<dyn BashOperations>>,
    pub command_prefix: Option<String>,
    pub shell_path: Option<String>,
    pub expose_session_environment: bool,
    pub spawn_hook: Option<BashSpawnHook>,
    /// Shell tracker of the owning session (#11889); the process-wide
    /// default when `None`.
    pub shell_tracker: Option<ShellTracker>,
}

impl Default for BashToolOptions {
    fn default() -> Self {
        Self {
            operations: None,
            command_prefix: None,
            shell_path: None,
            expose_session_environment: true,
            spawn_hook: None,
            shell_tracker: None,
        }
    }
}

/// Environment variable carrying the command when [`CommandTransport::Env`]
/// is selected (ADR-0001/ADR-0054 decision 4: `RPI_BASH_COMMAND`).
pub const SHELL_COMMAND_ENV_VAR: &str = "RPI_BASH_COMMAND";

/// Runner passed to Windows bash builds (`bash -c <runner>`): the command
/// arrives whole in `RPI_BASH_COMMAND` instead of the Cygwin-truncated
/// command line (#12340). `unset` shares the command's first line so
/// `$LINENO` matches `bash -c`; a missing variable fails explicitly; `--`
/// keeps a command starting with `-` from being read as an `eval` option;
/// child processes do not inherit the variable.
const WINDOWS_ENV_COMMAND_RUNNER: &str = ": \"${RPI_BASH_COMMAND?rpi: the command was not passed in RPI_BASH_COMMAND}\"; eval -- \"unset RPI_BASH_COMMAND; $RPI_BASH_COMMAND\"";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandTransport {
    Argv,
    Stdin,
    Env,
}

#[derive(Debug, Clone)]
struct ShellConfig {
    shell: String,
    args: Vec<String>,
    command_transport: CommandTransport,
}

static WSL_BASH_REGEX: OnceLock<Option<Regex>> = OnceLock::new();

/// `isLegacyWslBashPath` (shell.ts:12-27): the legacy WSL `bash.exe` launcher
/// is recognized relative to `%SystemRoot%` when that is an absolute drive
/// path; otherwise the conventional `C:\\Windows` paths are the fallback.
fn normalize_windows_path(path: &str) -> String {
    let unified = path.replace('/', "\\");
    let mut segments: Vec<&str> = Vec::new();
    for (index, segment) in unified.split('\\').enumerate() {
        match segment {
            "" if index == 0 => segments.push(""),
            "." | "" => {}
            ".." => {
                if segments.len() > 1 {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    segments.join("\\").to_lowercase()
}

fn is_legacy_wsl_bash_path_with(path: &str, system_root: Option<&str>) -> bool {
    let normalized = normalize_windows_path(path);
    if let Some(root) = system_root {
        // `if (!/^[a-z]:[\\/]/i.test(systemRoot)) return false;`
        let absolute_drive = root.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && root.as_bytes().get(1) == Some(&b':')
            && matches!(root.as_bytes().get(2), Some(b'\\') | Some(b'/'));
        if !absolute_drive {
            return false;
        }
        let root = normalize_windows_path(root.trim_end_matches(['\\', '/']));
        return ["system32", "sysnative"].iter().any(|directory| {
            normalized == format!("{root}\\{directory}\\bash.exe").to_lowercase()
        });
    }
    let re = WSL_BASH_REGEX
        .get_or_init(|| Regex::new(r"^[a-z]:\\windows\\(?:system32|sysnative)\\bash\.exe$").ok());
    match re {
        Some(r) => r.is_match(&normalized),
        None => false,
    }
}

/// `shellPathExists` (shell.ts:36-44): on Windows the extra stat check behind
/// `Path::exists` rejects runnable Microsoft Store aliases, so check access
/// directly; on Unix `access(F_OK)` is what `exists` does anyway.
fn shell_path_exists(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let Ok(c_path) = CString::new(path) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated C string for the call.
        unsafe { libc::access(c_path.as_ptr(), libc::F_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new().read(true).open(path).is_ok()
    }
}

/// Git for Windows reports its POSIX shell as `<root>\\usr\\bin\\sh.exe`
/// (`GIT_FOR_WINDOWS_SHELL_SUFFIX`, shell.ts:81 @ fb0fe823).
const GIT_FOR_WINDOWS_SHELL_SUFFIX: &str = "\\usr\\bin\\sh.exe";

/// `findGitBashOfGitOnPath` (shell.ts:90-99 @ fb0fe823, #12408): the Git
/// Bash of the Git for Windows installation whose `git.exe` is on PATH —
/// Git itself reports where it is installed (`git var GIT_SHELL_PATH`, Git
/// 2.47+), so this works for any install directory and PATH layout (`cmd`,
/// `bin`, `mingw64\\bin`, package-manager shims). Windows only in effect;
/// the pure half is [`git_bash_from_git_shell_path`].
fn find_git_bash_of_git_on_path() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let git = find_executable_on_path("git.exe")?;
    let output = std::process::Command::new(&git)
        .args(["var", "GIT_SHELL_PATH"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let git_shell = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let bash = git_bash_from_git_shell_path(&git_shell)?;
    shell_path_exists(&bash).then_some(bash)
}

/// The pure half of [`find_git_bash_of_git_on_path`]: from Git's reported
/// shell path (any separator case) to the `<root>\\bin\\bash.exe` launcher
/// — not the shell Git reports: that launcher sets up MSYSTEM and PATH,
/// without which `usr\\bin\\bash.exe` cannot find tools like `ls`.
/// `None` when the report is not a Git for Windows shell.
fn git_bash_from_git_shell_path(git_shell: &str) -> Option<String> {
    // `result.stdout.trim()` then `win32.normalize`: forward slashes become
    // backslashes, redundant separators collapse, a drive letter keeps its
    // case.
    let normalized = normalize_win32(git_shell.trim());
    if !normalized
        .to_lowercase()
        .ends_with(&GIT_FOR_WINDOWS_SHELL_SUFFIX.to_lowercase())
    {
        return None;
    }
    let root = &normalized[..normalized.len() - GIT_FOR_WINDOWS_SHELL_SUFFIX.len()];
    Some(format!("{root}\\bin\\bash.exe"))
}

/// `win32.normalize` for a plain absolute path (no `.`/`..` resolution
/// needed for Git's report).
fn normalize_win32(path: &str) -> String {
    let unified = path.replace('/', "\\");
    let mut segments: Vec<&str> = Vec::new();
    for segment in unified.split('\\') {
        if !segment.is_empty() {
            segments.push(segment);
        }
    }
    if segments.is_empty() {
        return String::new();
    }
    segments.join("\\")
}

/// Git for Windows install locations (shell.ts:146-155).
fn windows_git_bash_candidates(
    program_files: Option<&str>,
    program_files_x86: Option<&str>,
) -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(program_files) = program_files {
        candidates.push(format!("{program_files}\\Git\\bin\\bash.exe"));
    }
    if let Some(program_files_x86) = program_files_x86 {
        candidates.push(format!("{program_files_x86}\\Git\\bin\\bash.exe"));
    }
    candidates
}

/// `findExecutableOnPath` (shell.ts:46-78): Windows uses `where` and verifies
/// the reported path; Unix trusts `which` (Termux and special filesystems).
fn find_executable_on_path(executable: &str) -> Option<String> {
    let program = if cfg!(windows) { "where" } else { "which" };
    let output = std::process::Command::new(program)
        .arg(executable)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().map(str::trim)?;
    if first.is_empty() {
        return None;
    }
    if cfg!(windows) && !shell_path_exists(first) {
        return None;
    }
    Some(first.to_string())
}

/// `isWindowsBashPath` (shell.ts:46-50 @ 23b38e60): a Windows bash build
/// (Git Bash, MSYS2, Cygwin). Launchers under `WindowsApps` (the `bash.exe`
/// alias and its package directories) start WSL, which does not receive
/// Windows environment variables, so they keep the argv transport.
fn is_windows_bash_path(path: &str) -> bool {
    let normalized = normalize_windows_path(path);
    let segments: Vec<&str> = normalized.split('\\').collect();
    let Some((name, parents)) = segments.split_last() else {
        return false;
    };
    (*name == "bash.exe" || *name == "bash") && !parents.contains(&"windowsapps")
}

fn get_bash_shell_config(shell: &str) -> ShellConfig {
    let system_root = std::env::var("SystemRoot").ok();
    get_bash_shell_config_with(shell, system_root.as_deref())
}

fn get_bash_shell_config_with(shell: &str, system_root: Option<&str>) -> ShellConfig {
    get_bash_shell_config_for_platform(shell, system_root, cfg!(windows))
}

fn get_bash_shell_config_for_platform(
    shell: &str,
    system_root: Option<&str>,
    windows: bool,
) -> ShellConfig {
    if is_legacy_wsl_bash_path_with(shell, system_root) {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-s".into()],
            command_transport: CommandTransport::Stdin,
        }
    } else if windows && is_windows_bash_path(shell) {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-c".into(), WINDOWS_ENV_COMMAND_RUNNER.into()],
            command_transport: CommandTransport::Env,
        }
    } else {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-c".into()],
            command_transport: CommandTransport::Argv,
        }
    }
}

fn get_shell_config(custom: Option<&str>) -> Result<ShellConfig, BashExecError> {
    // 1. User-specified shell path (shell.ts:132-137).
    if let Some(c) = custom {
        if shell_path_exists(c) {
            return Ok(get_bash_shell_config(c));
        }
        return Err(BashExecError::Message(format!(
            "Custom shell path not found: {c}"
        )));
    }

    if cfg!(windows) {
        // 2. Git Bash in the known Program Files locations (shell.ts:141-158).
        let program_files = std::env::var("ProgramFiles").ok();
        let program_files_x86 = std::env::var("ProgramFiles(x86)").ok();
        let candidates =
            windows_git_bash_candidates(program_files.as_deref(), program_files_x86.as_deref());
        for candidate in &candidates {
            if shell_path_exists(candidate) {
                return Ok(get_bash_shell_config(candidate));
            }
        }
        // 3. Git Bash installed elsewhere, found through git on PATH
        // (shell.ts:160-164 @ fb0fe823, #12408). Must precede the generic
        // bash.exe lookup, which usually finds the WSL launcher in
        // System32 first.
        if let Some(git_bash) = find_git_bash_of_git_on_path() {
            return Ok(get_bash_shell_config(&git_bash));
        }
        // 4. bash.exe on PATH (Cygwin, MSYS2, WSL, Microsoft Store alias).
        if let Some(bash) = find_executable_on_path("bash.exe") {
            return Ok(get_bash_shell_config(&bash));
        }
        return Err(BashExecError::Message(format!(
            "No bash shell found. Options:\n               1. Install Git for Windows: https://git-scm.com/download/win\n               2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n               3. Set shellPath in settings.json\n\nSearched Git Bash in:\n{}\n  the Git for Windows installation of git.exe on PATH",
            candidates
                .iter()
                .map(|path| format!("  {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        )));
    }

    // Unix: /bin/bash, then bash on PATH, then sh (shell.ts:161-172).
    if shell_path_exists("/bin/bash") {
        return Ok(get_bash_shell_config("/bin/bash"));
    }
    if let Some(b) = find_executable_on_path("bash") {
        return Ok(get_bash_shell_config(&b));
    }
    Ok(ShellConfig {
        shell: "sh".into(),
        args: vec!["-c".into()],
        command_transport: CommandTransport::Argv,
    })
}

fn get_shell_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    if let Some(home) = std::env::var_os("HOME") {
        let bin = PathBuf::from(&home).join(".rpi").join("bin");
        let bins = bin.to_string_lossy().into_owned();
        let key = env
            .keys()
            .find(|k| k.eq_ignore_ascii_case("path"))
            .cloned()
            .unwrap_or_else(|| "PATH".into());
        let cur = env.get(&key).cloned().unwrap_or_default();
        let has = cur.split(':').filter(|s| !s.is_empty()).any(|e| e == bins);
        if !has {
            let np = if cur.is_empty() {
                bins
            } else {
                format!("{bins}:{cur}")
            };
            env.insert(key, np);
        }
    }
    env
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    let pgid = pid as i32;
    if unsafe { libc::kill(-pgid, libc::SIGKILL) } != 0 {
        let _ = unsafe { libc::kill(pgid, libc::SIGKILL) };
    }
}

/// Windows port of `killProcessTree` (shell.ts:216-240): `taskkill /F /T
/// /PID` from the trusted System32 absolute path so cleanup does not depend
/// on PATH, spawned with output ignored. `taskkill` is asynchronous — the
/// kill takes effect shortly after the spawn returns — so the caller's
/// `child.wait()` arm also gets a bounded grace (`KILL_GRACE_MS`) instead
/// of waiting for the killed child forever.
///
/// The invocation is split into a pure builder (compiled + unit tested on
/// every platform) and the Windows-only spawn below.
#[cfg(any(windows, test))]
fn windows_taskkill_invocation(pid: u32) -> (std::path::PathBuf, [String; 4]) {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = std::path::Path::new(&system_root)
        .join("System32")
        .join("taskkill.exe");
    (
        taskkill,
        ["/F".into(), "/T".into(), "/PID".into(), pid.to_string()],
    )
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    use std::process::{Command, Stdio};
    let (taskkill, args) = windows_taskkill_invocation(pid);
    let _ = Command::new(taskkill)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(not(any(unix, windows)))]
fn kill_process_tree(_pid: u32) {}

// ---------------------------------------------------------------------------
// Tracked detached shells (shell.ts:230-258 @ fb0fe823, #11889 / #12133)
// ---------------------------------------------------------------------------

/// `trackedDetachedChildPids` (shell.ts:230-238 @ fb0fe823): every shell an
/// owner spawned and has not seen exit yet, so a shutdown can kill its tree
/// even after the owning tool call was aborted (abort only starts the kill).
/// One tracker per `AgentSession` (the modes exit through the session), plus
/// a process-wide default for callers that have none.
#[derive(Clone, Default)]
pub struct ShellTracker(std::sync::Arc<Mutex<std::collections::BTreeSet<u32>>>);

impl ShellTracker {
    /// The process-wide tracker (upstream's module-level set).
    pub fn global() -> Self {
        static GLOBAL: std::sync::OnceLock<ShellTracker> = std::sync::OnceLock::new();
        GLOBAL.get_or_init(ShellTracker::default).clone()
    }

    /// The pids currently tracked.
    #[cfg(test)]
    pub fn tracked(&self) -> Vec<u32> {
        let set = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set.iter().copied().collect()
    }

    fn lock<R>(&self, f: impl FnOnce(&mut std::collections::BTreeSet<u32>) -> R) -> R {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut guard)
    }

    /// `killTrackedDetachedChildren` (shell.ts:241-259 @ fb0fe823) for this
    /// tracker: kill every tracked shell tree. On Windows this blocks until
    /// `taskkill` finishes — exiting kills the shell (libuv's job object in
    /// upstream; the console here) and `taskkill /T` then no longer finds
    /// the shell's descendants, so the wait is what keeps `sleep 300 &`
    /// from outliving a `/quit`, a Ctrl+D or an RPC exit (#11889, the
    /// #12133 family). Call after the last `await` of a shutdown so a
    /// shell spawned after the abort is caught too.
    pub fn kill_tracked_children(&self) {
        let pids = self.lock(std::mem::take);
        if pids.is_empty() {
            return;
        }
        #[cfg(windows)]
        {
            use std::process::{Command, Stdio};
            use std::time::{Duration, Instant};
            let pids: Vec<u32> = pids.iter().copied().collect();
            let (taskkill, args) = windows_taskkill_tree_invocation(&pids);
            // `CREATE_NO_WINDOW` stands in for `windowsHide`: a console close
            // (CTRL_CLOSE_EVENT) must not end taskkill too.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut command = Command::new(taskkill);
            command
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
            if let Ok(mut child) = command.spawn() {
                let deadline = Instant::now() + Duration::from_millis(TASKKILL_TREE_BUDGET_MS);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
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
        #[cfg(not(windows))]
        {
            for pid in &pids {
                kill_process_tree(*pid);
            }
        }
    }
}

/// RAII tracker for one spawned shell (`trackDetachedChildPid` /
/// `untrackDetachedChildPid`).
struct TrackedShellPid<'a>(&'a ShellTracker, u32);

impl<'a> TrackedShellPid<'a> {
    fn track(tracker: &'a ShellTracker, pid: u32) -> Self {
        tracker.lock(|set| {
            set.insert(pid);
        });
        TrackedShellPid(tracker, pid)
    }
}

impl Drop for TrackedShellPid<'_> {
    fn drop(&mut self) {
        self.0.lock(|set| {
            set.remove(&self.1);
        });
    }
}

/// `taskkill /F /T /PID a /PID b …` — one call for every tracked tree
/// (`getTaskkillPath`, shell.ts:262-264): the trusted System32 executable,
/// `/T` for the whole tree. Split into a pure builder (tested everywhere)
/// and the Windows-only blocking spawn below.
#[cfg(any(windows, test))]
fn windows_taskkill_tree_invocation(pids: &[u32]) -> (std::path::PathBuf, Vec<String>) {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = std::path::Path::new(&system_root)
        .join("System32")
        .join("taskkill.exe");
    let mut args = vec!["/F".to_owned(), "/T".to_owned()];
    for pid in pids {
        args.push("/PID".to_owned());
        args.push(pid.to_string());
    }
    (taskkill, args)
}

/// Windows `taskkill` budget: callers exit right after this
/// (`timeout: 2000`, shell.ts:250).
#[cfg(windows)]
const TASKKILL_TREE_BUDGET_MS: u64 = 2_000;

/// `killTrackedDetachedChildren` for the process-wide tracker (sessions use
/// their own [`ShellTracker`]; see [`ShellTracker::kill_tracked_children`]).
pub fn kill_tracked_shell_children() {
    ShellTracker::global().kill_tracked_children();
}

fn resolve_timeout_ms(timeout: Option<f64>) -> Result<Option<u64>, BashExecError> {
    let t = match timeout {
        None => return Ok(None),
        Some(t) => t,
    };
    if !t.is_finite() || t <= 0.0 {
        return Err(BashExecError::Message(
            "Invalid timeout: must be a finite number of seconds".into(),
        ));
    }
    let ms = t * 1000.0;
    if ms > MAX_TIMEOUT_MS as f64 {
        return Err(BashExecError::Message(format!(
            "Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"
        )));
    }
    Ok(Some(ms as u64))
}

/// Map a child exit status to the conventional exit code (bash.ts:141-142,
/// `a8b3dd199` / #9577): a signal-killed shell has no exit code, so report
/// `128 + signal` (the standard shell convention — callers must not mistake
/// the termination for success); an exit without a usable code or signal
/// reports `1`.
fn exit_status_to_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    1
}

enum IoMsg {
    Data(Vec<u8>),
    StdoutEof,
    StderrEof,
}

pub struct LocalBashOperations {
    shell_path: Option<String>,
    /// Where spawned shells are tracked for the owner's shutdown.
    tracker: ShellTracker,
}

#[async_trait]
impl BashOperations for LocalBashOperations {
    async fn exec(
        &self,
        command: &str,
        cwd: &Path,
        options: BashExecOptions,
        on_data: &(dyn Fn(Vec<u8>) + Send + Sync),
    ) -> Result<Option<i32>, BashExecError> {
        let timeout_ms = resolve_timeout_ms(options.timeout)?;
        if options.signal.is_cancelled() {
            return Err(BashExecError::Aborted);
        }
        let sc = get_shell_config(self.shell_path.as_deref())?;
        if !cwd.exists() {
            return Err(BashExecError::Message(format!(
                "Working directory does not exist: {}\nCannot execute bash commands.",
                cwd.display()
            )));
        }
        let env = options.env.unwrap_or_else(get_shell_env);
        let from_stdin = sc.command_transport == CommandTransport::Stdin;
        let from_env = sc.command_transport == CommandTransport::Env;
        let mut cmd = tokio::process::Command::new(&sc.shell);
        cmd.args(&sc.args);
        if sc.command_transport == CommandTransport::Argv {
            cmd.arg(command);
        }
        cmd.current_dir(cwd).env_clear();
        for (k, v) in &env {
            cmd.env(k, v);
        }
        if from_env {
            cmd.env(SHELL_COMMAND_ENV_VAR, command);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.stdin(if from_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        // Detached process group on Unix (bash.ts:99 — `detached: true`).
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| BashExecError::Message(format!("Failed to spawn process: {e}")))?;
        let pid = child.id();
        // `trackDetachedChildPid` (shell.ts:232-234 @ fb0fe823, #11889):
        // a detached shell must be killed on shutdown signals; the owning
        // session calls [`ShellTracker::kill_tracked_children`] right before
        // the mode exits.
        let _tracked = pid.map(|pid| TrackedShellPid::track(&self.tracker, pid));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, mut rx) = mpsc::channel::<IoMsg>(64);
        let stdout_task = stdout.map(|mut s| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) => {
                            let _ = tx.send(IoMsg::StdoutEof).await;
                            break;
                        }
                        Ok(n) => {
                            if tx.send(IoMsg::Data(buf[..n].to_vec())).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(IoMsg::StdoutEof).await;
                            break;
                        }
                    }
                }
            })
        });
        let stderr_task = stderr.map(|mut s| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) => {
                            let _ = tx.send(IoMsg::StderrEof).await;
                            break;
                        }
                        Ok(n) => {
                            if tx.send(IoMsg::Data(buf[..n].to_vec())).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(IoMsg::StderrEof).await;
                            break;
                        }
                    }
                }
            })
        });
        drop(tx);
        if from_stdin && let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let _ = stdin.write_all(command.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        let started_at = tokio::time::Instant::now();
        let mut timed_out = false;
        let mut aborted = false;
        let mut exited = false;
        let mut exited_before_deadline_after_ms: Option<u128> = None;
        let mut shell_exited_after_ms: Option<u128> = None;
        let mut exit_code: Option<i32> = None;
        let mut stdout_ended = false;
        let mut stderr_ended = false;
        let mut pending_data: Option<Vec<u8>> = None;
        // Set when the kill was issued; bounds the remaining `child.wait()`
        // with `KILL_GRACE_MS` (P1-2 — Windows taskkill is asynchronous and
        // the wait previously never returned on that platform).
        let mut killed_at: Option<tokio::time::Instant> = None;
        tokio::pin! { let timeout_fut = match timeout_ms { Some(ms) => futures::future::Either::Left(tokio::time::sleep(Duration::from_millis(ms))), None => futures::future::Either::Right(std::future::pending()), }; }
        loop {
            let kill_deadline = killed_at.map(|at| at + Duration::from_millis(KILL_GRACE_MS));
            let kill_grace_fut = async {
                match kill_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(kill_grace_fut);
            tokio::select! {
                biased;
                _ = options.signal.cancelled(), if !aborted && !timed_out => {
                    aborted = true;
                    if let Some(p) = pid { kill_process_tree(p); }
                    if let Some(task) = &stdout_task { task.abort(); }
                    if let Some(task) = &stderr_task { task.abort(); }
                    killed_at = Some(tokio::time::Instant::now());
                }
                _ = &mut timeout_fut, if !timed_out && !aborted => {
                    timed_out = true;
                    exited_before_deadline_after_ms = shell_exited_after_ms;
                    if let Some(p) = pid { kill_process_tree(p); }
                    if let Some(task) = &stdout_task { task.abort(); }
                    if let Some(task) = &stderr_task { task.abort(); }
                    break;
                }
                _ = &mut kill_grace_fut, if killed_at.is_some() && !exited => {
                    if let Some(task) = &stdout_task { task.abort(); }
                    if let Some(task) = &stderr_task { task.abort(); }
                    tracing::warn!(grace_ms = KILL_GRACE_MS, "killed child did not exit within grace; abandoning wait");
                    break;
                }
                result = child.wait(), if !exited => { exited = true; shell_exited_after_ms = Some(started_at.elapsed().as_millis()); exit_code = result.ok().map(|s| exit_status_to_code(&s)); }
                msg = rx.recv() => { match msg { Some(IoMsg::Data(b)) => { pending_data = Some(b); } Some(IoMsg::StdoutEof) => { stdout_ended = true; } Some(IoMsg::StderrEof) => { stderr_ended = true; } None => { stdout_ended = true; stderr_ended = true; } } }
            }
            if let Some(b) = pending_data.take() {
                on_data(b);
            }
            if exited {
                break;
            }
        }
        if !stdout_ended || !stderr_ended {
            let idle = tokio::time::sleep(Duration::from_millis(EXIT_STDIO_GRACE_MS));
            tokio::pin!(idle);
            loop {
                let mut d: Option<Vec<u8>> = None;
                tokio::select! {
                    biased;
                    msg = rx.recv() => { match msg { Some(IoMsg::Data(b)) => { d = Some(b); idle.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(EXIT_STDIO_GRACE_MS)); } Some(IoMsg::StdoutEof) => { stdout_ended = true; if stderr_ended { break; } } Some(IoMsg::StderrEof) => { stderr_ended = true; if stdout_ended { break; } } None => { break; } } }
                    _ = &mut timeout_fut, if !timed_out && !aborted => {
                        timed_out = true;
                        exited_before_deadline_after_ms = shell_exited_after_ms;
                        if let Some(p) = pid { kill_process_tree(p); }
                        if let Some(task) = &stdout_task { task.abort(); }
                        if let Some(task) = &stderr_task { task.abort(); }
                        break;
                    }
                    _ = &mut idle => { break; }
                }
                if let Some(b) = d.take() {
                    on_data(b);
                }
            }
        }
        if aborted {
            return Err(BashExecError::Aborted);
        }
        if timed_out {
            if let (Some(after_ms), Some(code)) = (exited_before_deadline_after_ms, exit_code) {
                return Err(BashExecError::TimeoutWithShell {
                    timeout: options.timeout.unwrap_or(0.0),
                    exit_code: code,
                    after_seconds: (after_ms as f64 / 100.0).round() / 10.0,
                });
            }
            return Err(BashExecError::Timeout(options.timeout.unwrap_or(0.0)));
        }
        Ok(exit_code)
    }
}

pub fn create_local_bash_operations(shell_path: Option<String>) -> Arc<dyn BashOperations> {
    create_local_bash_operations_with_tracker(shell_path, ShellTracker::global())
}

/// [`create_local_bash_operations`] with an explicit shell tracker (the
/// owning session's, so a shutdown kills only its own shells).
pub fn create_local_bash_operations_with_tracker(
    shell_path: Option<String>,
    tracker: ShellTracker,
) -> Arc<dyn BashOperations> {
    Arc::new(LocalBashOperations {
        shell_path,
        tracker,
    })
}

struct BashTool {
    cwd: PathBuf,
    session_env: Option<std::sync::Arc<std::sync::RwLock<SessionEnv>>>,
    ops: Arc<dyn BashOperations>,
    command_prefix: Option<String>,
    expose_session_environment: bool,
    spawn_hook: Option<BashSpawnHook>,
    parameters_value: Value,
    description_str: String,
}

fn make_details(snapshot: &OutputSnapshot) -> Value {
    let mut map = serde_json::Map::new();
    if snapshot.truncation.truncated
        && let Ok(v) = serde_json::to_value(&snapshot.truncation)
    {
        map.insert("truncation".into(), v);
    }
    // `outputFileDetails` (bash.ts:465-469 @ fb0fe823): the file, or why it
    // could not be saved.
    match &snapshot.full_output_file {
        Some(OutputFileResult::Saved { path }) => {
            map.insert(
                "fullOutputPath".into(),
                Value::String(path.to_string_lossy().into_owned()),
            );
        }
        Some(OutputFileResult::Failed { error }) => {
            map.insert("fullOutputError".into(), Value::String(error.clone()));
        }
        None => {
            if let Some(ref p) = snapshot.full_output_path {
                map.insert(
                    "fullOutputPath".into(),
                    Value::String(p.to_string_lossy().into_owned()),
                );
            }
        }
    }
    Value::Object(map)
}

fn format_output(
    snapshot: &OutputSnapshot,
    last_line_bytes: usize,
    empty_text: &str,
) -> (String, Value) {
    let tr = &snapshot.truncation;
    let base = if snapshot.text.is_empty() {
        empty_text.to_string()
    } else {
        snapshot.text.clone()
    };
    if !tr.truncated {
        return (base, Value::Null);
    }
    let details = make_details(snapshot);
    let start = tr.total_lines - tr.output_lines + 1;
    let end = tr.total_lines;
    // The file, or why it could not be saved (bash.ts:374-381 @ fb0fe823,
    // #10585): truncated output without a saved file says so in the model
    // context.
    let full = match &snapshot.full_output_file {
        Some(OutputFileResult::Failed { error }) => {
            format!("Could not save the full output: {error}")
        }
        _ => format!(
            "Full output: {}",
            snapshot
                .full_output_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
    };
    let suffix = if tr.last_line_partial {
        format!(
            "\n\n[Showing last {} of line {} (line is {}). {full}]",
            format_size(tr.output_bytes),
            end,
            format_size(last_line_bytes)
        )
    } else if tr.truncated_by == Some(TruncatedBy::Lines) {
        format!(
            "\n\n[Showing lines {}-{} of {}. {full}]",
            start, end, tr.total_lines
        )
    } else {
        format!(
            "\n\n[Showing lines {}-{} of {} ({} limit). {full}]",
            start,
            end,
            tr.total_lines,
            format_size(DEFAULT_MAX_BYTES)
        )
    };
    (format!("{base}{suffix}"), details)
}

fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_string()
    } else {
        format!("{text}\n\n{status}")
    }
}

impl BashTool {
    fn resolve_spawn_context(&self, command: &str) -> BashSpawnContext {
        let cwd = self.cwd.clone();
        let mut env = get_shell_env();
        for k in &[
            "RPI_SESSION_ID",
            "RPI_SESSION_FILE",
            "RPI_PROVIDER",
            "RPI_MODEL",
            "RPI_REASONING_LEVEL",
        ] {
            env.remove(*k);
        }
        if self.expose_session_environment
            && let Some(ref cell) = self.session_env
        {
            let s = cell.read().unwrap_or_else(|e| e.into_inner());
            env.insert("RPI_SESSION_ID".into(), s.session_id.clone());
            if let Some(ref f) = s.session_file {
                env.insert("RPI_SESSION_FILE".into(), f.to_string_lossy().into_owned());
            }
            if let Some(ref p) = s.provider {
                env.insert("RPI_PROVIDER".into(), p.clone());
            }
            if let Some(ref m) = s.model {
                env.insert("RPI_MODEL".into(), m.clone());
            }
            if let Some(ref l) = s.reasoning_level {
                env.insert("RPI_REASONING_LEVEL".into(), l.clone());
            }
        }
        let ctx = BashSpawnContext {
            command: command.to_string(),
            cwd,
            env,
        };
        match &self.spawn_hook {
            Some(h) => h(ctx),
            None => ctx,
        }
    }
}

#[async_trait]
impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn label(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        &self.description_str
    }
    fn parameters(&self) -> &Value {
        &self.parameters_value
    }

    /// `bashOutputSchema` (bash.ts:54-63): the programmatic result shape
    /// scripts receive (V16-07 FR-D R2).
    fn output_schema(&self) -> Option<&Value> {
        static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        Some(SCHEMA.get_or_init(|| {
            json!({
                "type": "object",
                "properties": {
                    "output": { "type": "string", "description": "Combined stdout and stderr, possibly truncated" },
                    "truncated": { "type": "boolean" },
                    "full_output_path": { "type": "string", "description": "Full output, when truncated" },
                    "full_output_error": { "type": "string", "description": "Why the full output could not be saved, when truncated and saving failed" },
                    "exit_code": { "type": "number" },
                    "wall_time_seconds": { "type": "number" },
                },
                "required": ["output", "truncated", "exit_code", "wall_time_seconds"],
                "additionalProperties": false,
            })
        }))
    }

    fn constrained_sampling(&self) -> Option<rpi_ai::types::ConstrainedSampling> {
        // bash.ts:243 (`fcff255b0`): strict-prefer by default, no gate.
        crate::tools::builtin_strict_prefer_sampling()
    }

    async fn execute(
        &self,
        _id: &str,
        params: Value,
        signal: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, AgentError> {
        let command = params.get("command").and_then(|v| v.as_str()).unwrap_or("");
        let timeout = params.get("timeout").and_then(|v| v.as_f64());
        let started = std::time::Instant::now();
        let resolved = match &self.command_prefix {
            Some(p) => format!("{p}\n{command}"),
            None => command.to_string(),
        };
        let spawn_ctx = self.resolve_spawn_context(&resolved);
        let accumulator: Arc<Mutex<OutputAccumulator>> = Arc::new(Mutex::new(
            OutputAccumulator::new(OutputAccumulatorOptions {
                temp_file_prefix: "rpi-bash".into(),
                ..Default::default()
            }),
        ));
        if let Some(ref cb) = on_update {
            cb(AgentToolResult::default());
        }
        let (update_tx, update_handle) = match on_update {
            Some(cb) => {
                let (tx, mut rx) = mpsc::unbounded_channel::<()>();
                let acc = Arc::clone(&accumulator);
                let h = tokio::spawn(async move {
                    let throttle = Duration::from_millis(BASH_UPDATE_THROTTLE_MS);
                    let mut last = std::time::Instant::now() - throttle - throttle;
                    while rx.recv().await.is_some() {
                        // Drain any already-queued notifications so we only emit
                        // one update per throttle window (coalescing, bash.ts:369-382).
                        while rx.try_recv().is_ok() {}
                        let el = last.elapsed();
                        if el < throttle {
                            tokio::time::sleep(throttle - el).await;
                        }
                        // Drain again after sleeping — new data may have arrived.
                        while rx.try_recv().is_ok() {}
                        let snap = {
                            let mut a = acc.lock().unwrap_or_else(|e| e.into_inner());
                            a.snapshot(true)
                        };
                        let det = make_details(&snap);
                        cb(AgentToolResult {
                            content: vec![ToolResultContent::Text(TextContent {
                                text: snap.text,
                                text_signature: None,
                            })],
                            details: det,
                            ..Default::default()
                        });
                        last = std::time::Instant::now();
                    }
                });
                (Some(tx), Some(h))
            }
            None => (None, None),
        };
        let acc2 = Arc::clone(&accumulator);
        let tx2 = update_tx.clone();
        let on_data = move |data: Vec<u8>| {
            let mut a = acc2.lock().unwrap_or_else(|e| e.into_inner());
            a.append(&data);
            if let Some(ref tx) = tx2 {
                let _ = tx.send(());
            }
        };
        let exec_result = self
            .ops
            .exec(
                &spawn_ctx.command,
                &spawn_ctx.cwd,
                BashExecOptions {
                    signal,
                    timeout,
                    env: Some(spawn_ctx.env),
                },
                &on_data,
            )
            .await;
        // Drop on_data (which holds tx2, a clone of update_tx) so the update
        // task's rx.recv() returns None and the task terminates.
        drop(on_data);
        drop(update_tx);
        if let Some(h) = update_handle {
            let _ = h.await;
        }
        let (snapshot, last_lb, details, full_output) = {
            let mut a = accumulator.lock().unwrap_or_else(|e| e.into_inner());
            a.finish();
            // The file path is only final after closing: a write can still
            // fail while the file flushes (bash.ts:361-368 @ fb0fe823).
            a.close_temp_file();
            let lb = a.last_line_bytes();
            let snap = a.snapshot(true);
            let full = a.read_full_output(STRUCTURED_OUTPUT_MAX_BYTES);
            let det = if snap.truncation.truncated {
                make_details(&snap)
            } else {
                Value::Null
            };
            (snap, lb, det, full)
        };
        let wall_time_seconds = ((started.elapsed().as_millis() as f64 / 100.0).round()) / 10.0;
        match exec_result {
            Ok(exit_code) => {
                let (text, _) = format_output(&snapshot, last_lb, "(no output)");
                // bash.ts:368-372 (`a8b3dd199` / #9577): a missing exit code
                // (signal-terminated custom operations, exotic wait
                // failures) fails the command with the partial output
                // instead of reporting success.
                let Some(code) = exit_code else {
                    return Err(AgentError::Message(append_status(
                        &text,
                        "Command terminated without an exit code",
                    )));
                };
                // bash.ts:386-407: the structured result is returned for
                // programmatic callers (codemode scripts) on every exit code;
                // a non-zero code is an error result for the model.
                let mut structured = json!({
                    "output": full_output.content,
                    "truncated": full_output.truncated,
                    "exit_code": code,
                    "wall_time_seconds": wall_time_seconds,
                });
                if full_output.truncated {
                    // The file, or why it could not be saved (bash.ts:391
                    // @ fb0fe823, #10585).
                    if let Some(path) = &snapshot.full_output_path {
                        structured["full_output_path"] =
                            Value::String(path.to_string_lossy().into_owned());
                    }
                    if let Some(OutputFileResult::Failed { error }) = &snapshot.full_output_file {
                        structured["full_output_error"] = Value::String(error.clone());
                    }
                }
                if code != 0 {
                    let text = append_status(&text, &format!("Command exited with code {code}"));
                    return Ok(AgentToolResult {
                        content: vec![ToolResultContent::Text(TextContent {
                            text,
                            text_signature: None,
                        })],
                        details,
                        structured_content: Some(structured),
                        usage: None,
                        is_error: Some(true),
                        terminate: None,
                    });
                }
                Ok(AgentToolResult {
                    content: vec![ToolResultContent::Text(TextContent {
                        text,
                        text_signature: None,
                    })],
                    details,
                    structured_content: Some(structured),
                    usage: None,
                    is_error: None,
                    terminate: None,
                })
            }
            Err(e) => {
                let (text, _) = format_output(&snapshot, last_lb, "");
                match e {
                    BashExecError::Aborted => {
                        Err(AgentError::Message(append_status(&text, "Command aborted")))
                    }
                    BashExecError::Timeout(secs) => Err(AgentError::Message(append_status(
                        &text,
                        &format!("Command timed out after {secs} seconds"),
                    ))),
                    BashExecError::TimeoutWithShell {
                        timeout,
                        exit_code,
                        after_seconds,
                    } => Err(AgentError::Message(append_status(
                        &text,
                        &format!(
                            "Command timed out after {timeout} seconds. The shell exited with code {exit_code} after {after_seconds} seconds, but background processes it started kept writing output until the timeout."
                        ),
                    ))),
                    BashExecError::Message(m) => Err(AgentError::Message(m)),
                }
            }
        }
    }
}

pub fn create_bash_tool(ctx: &ToolContext, options: BashToolOptions) -> Arc<dyn AgentTool> {
    let ops = options.operations.clone().unwrap_or_else(|| {
        create_local_bash_operations_with_tracker(
            options.shell_path.clone(),
            options
                .shell_tracker
                .clone()
                .unwrap_or_else(ShellTracker::global),
        )
    });
    let desc = "Execute a bash command in the current working directory. Returns stdout and stderr. Output is truncated to last 2000 lines or 50KB (whichever is hit first). If truncated, full output is saved to a temp file. Optionally provide a timeout in seconds.";
    let params = json!({ "type": "object", "properties": { "command": { "type": "string", "description": "Bash command to execute" }, "timeout": { "type": "number", "description": "Timeout in seconds (optional, no default timeout)" } }, "required": ["command"] });
    Arc::new(BashTool {
        cwd: ctx.cwd.clone(),
        session_env: ctx.session_env.clone(),
        ops,
        command_prefix: options.command_prefix.clone(),
        expose_session_environment: options.expose_session_environment,
        spawn_hook: options.spawn_hook.clone(),
        parameters_value: params,
        description_str: desc.to_string(),
    })
}

#[cfg(test)]
mod kill_tests {
    use super::*;

    /// P1-2: the Windows kill must use the trusted System32 absolute path
    /// (never PATH) with force/tree/pid flags, mirroring upstream
    /// `killProcessTree` (shell.ts:216-240). The builder is pure and unit
    /// tested on every platform; only the spawn is `cfg(windows)`.
    #[test]
    fn windows_taskkill_invocation_uses_system32_and_force_tree_flags() {
        let (taskkill, args) = windows_taskkill_invocation(4242);
        // Component-wise: on Windows `Path::join` emits `\` separators; the
        // Linux unit test sees `/` — the trusted absolute System32 prefix and
        // the exe name are what matter.
        let components: Vec<_> = taskkill
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        assert!(
            components.contains(&"System32".to_string()),
            "System32 dir: {taskkill:?}"
        );
        assert!(taskkill.ends_with("taskkill.exe"), "exe name: {taskkill:?}");
        assert_eq!(
            args,
            [
                "/F".to_string(),
                "/T".to_string(),
                "/PID".to_string(),
                "4242".to_string()
            ],
            "force + tree + pid"
        );
    }
}

#[cfg(test)]
mod shell_resolver_tests {
    use super::*;

    /// V111-04 R2-B09: Windows bash builds get the environment-variable
    /// transport; `WindowsApps` launchers (WSL aliases) and legacy WSL
    /// launchers keep their existing transports.
    #[test]
    fn windows_git_bash_selects_the_env_transport() {
        assert!(is_windows_bash_path(r"C:\Program Files\Git\bin\bash.exe"));
        assert!(is_windows_bash_path("C:/Program Files/Git/usr/bin/bash"));
        assert!(!is_windows_bash_path(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe"
        ));
        assert!(!is_windows_bash_path(r"C:\Program Files\Git\bin\sh.exe"));

        let git_bash =
            get_bash_shell_config_for_platform(r"C:\Program Files\Git\bin\bash.exe", None, true);
        assert_eq!(git_bash.command_transport, CommandTransport::Env);
        assert_eq!(git_bash.args.len(), 2);
        assert_eq!(git_bash.args[0], "-c");
        assert_eq!(git_bash.args[1], WINDOWS_ENV_COMMAND_RUNNER);
        assert!(
            WINDOWS_ENV_COMMAND_RUNNER.contains("RPI_BASH_COMMAND"),
            "runner uses the RPI_BASH_COMMAND variable"
        );
        assert!(
            WINDOWS_ENV_COMMAND_RUNNER
                .starts_with(": \"${RPI_BASH_COMMAND?rpi: the command was not passed in RPI_BASH_COMMAND}\"; eval -- \"unset RPI_BASH_COMMAND; $RPI_BASH_COMMAND\""),
            "runner shape: {WINDOWS_ENV_COMMAND_RUNNER}"
        );
        // On non-Windows platforms the same path keeps argv transport.
        let unix_style =
            get_bash_shell_config_for_platform(r"C:\Program Files\Git\bin\bash.exe", None, false);
        assert_eq!(unix_style.command_transport, CommandTransport::Argv);
        // Legacy WSL launchers win over the generic Windows bash check.
        let wsl = get_bash_shell_config_for_platform(
            r"C:\Windows\System32\bash.exe",
            Some(r"C:\Windows"),
            true,
        );
        assert_eq!(wsl.command_transport, CommandTransport::Stdin);
        // WindowsApps aliases keep argv (WSL does not receive the env var).
        let windows_apps = get_bash_shell_config_for_platform(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            None,
            true,
        );
        assert_eq!(windows_apps.command_transport, CommandTransport::Argv);
        assert_eq!(windows_apps.args, vec!["-c".to_owned()]);
    }

    #[cfg(unix)]
    fn run_env_runner(command: Option<&str>) -> std::process::Output {
        let mut process = std::process::Command::new("/bin/bash");
        process
            .arg("-c")
            .arg(WINDOWS_ENV_COMMAND_RUNNER)
            .env_remove(SHELL_COMMAND_ENV_VAR);
        if let Some(command) = command {
            process.env(SHELL_COMMAND_ENV_VAR, command);
        }
        process.output().expect("run bash runner")
    }

    /// V111-04 R2-B09 runner behavior: whole commands arrive (including
    /// multi-line and >8KB no-space commands), a missing variable fails
    /// explicitly, `-`-leading commands are protected by `--`, `$LINENO`
    /// matches `bash -c`, and the child cannot see the variable.
    #[cfg(unix)]
    #[test]
    fn env_runner_preserves_commands_and_isolates_the_variable() {
        let output = run_env_runner(Some("printf 'a\\nb\\n'"));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "a\nb\n");

        // Long unbroken command (>8KB) arrives whole.
        let payload = "x".repeat(12_000);
        let output = run_env_runner(Some(&format!("printf '%s' '{payload}'")));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).len(), 12_000);

        // Missing variable fails explicitly.
        let output = run_env_runner(None);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("RPI_BASH_COMMAND"), "{stderr}");

        // A command starting with `-` is not parsed as an eval option.
        let output = run_env_runner(Some("-e"));
        assert!(!output.status.success(), "eval -- protects leading -");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("-e"), "{stderr}");

        // `$LINENO` and error line numbers match `bash -c` (unset shares
        // the first command line).
        let output = run_env_runner(Some("echo $LINENO\necho $LINENO"));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n2\n");

        // Child processes do not inherit the variable.
        let output = run_env_runner(Some(
            "sh -c 'if [ \"${RPI_BASH_COMMAND+x}\" = x ]; then echo inherited; else echo isolated; fi'",
        ));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "isolated\n");
    }

    /// #9501: a `%SystemRoot%` anywhere on any drive resolves the legacy WSL
    /// launchers; a relative/unknown root keeps the conventional fallback
    /// and never matches a different drive.
    #[test]
    fn legacy_wsl_bash_uses_system_root_when_absolute() {
        assert!(is_legacy_wsl_bash_path_with(
            r"D:\WinNT\System32\bash.exe",
            Some(r"D:\WinNT")
        ));
        assert!(is_legacy_wsl_bash_path_with(
            "C:/Windows/Sysnative/bash.exe",
            Some(r"C:\Windows")
        ));
        assert!(!is_legacy_wsl_bash_path_with(
            r"D:\WinNT\System32\bash.exe",
            Some("WinNT")
        ));
        assert!(!is_legacy_wsl_bash_path_with(
            r"C:\Windows\System32\bash.exe",
            Some(r"D:\WinNT")
        ));
        // Unknown SystemRoot: conventional `C:\Windows` paths still match.
        assert!(is_legacy_wsl_bash_path_with(
            r"E:\WINDOWS\Sysnative\bash.exe",
            None
        ));
        assert!(!is_legacy_wsl_bash_path_with(r"E:\Other\bash.exe", None));
        // win32.normalize collapses `.`/`..` segments before the match.
        assert!(is_legacy_wsl_bash_path_with(
            r"D:\WinNT\System32\.\bash.exe",
            Some(r"D:\WinNT")
        ));
        assert!(is_legacy_wsl_bash_path_with(
            r"D:\WinNT\System32\temp\..\bash.exe",
            Some(r"D:\WinNT")
        ));
    }

    /// The legacy launcher gets stdin transport; Git Bash gets argv on
    /// non-Windows hosts (the Windows `Env` transport is pinned by
    /// `windows_git_bash_selects_the_env_transport` through the explicit
    /// platform seam, so this test stays host-independent).
    #[test]
    fn shell_config_transport_matches_the_launcher() {
        let legacy = get_bash_shell_config_with(r"D:\WinNT\System32\bash.exe", Some(r"D:\WinNT"));
        assert_eq!(legacy.command_transport, CommandTransport::Stdin);
        assert_eq!(legacy.args, ["-s"]);

        let conventional = get_bash_shell_config_with(r"C:\Windows\System32\bash.exe", None);
        assert_eq!(conventional.command_transport, CommandTransport::Stdin);
        assert_eq!(conventional.args, ["-s"]);

        let git_bash =
            get_bash_shell_config_for_platform(r"C:\Program Files\Git\bin\bash.exe", None, false);
        assert_eq!(git_bash.command_transport, CommandTransport::Argv);
        assert_eq!(git_bash.args, ["-c"]);
    }

    /// #12408 (`findGitBashOfGitOnPath`, shell.ts:90-99 @ fb0fe823): Git's
    /// report maps to the `<root>\bin\bash.exe` launcher for any install
    /// directory, separator case and trailing newline; anything else is not
    /// a Git for Windows shell.
    #[test]
    fn git_bash_of_git_on_path_maps_git_shell_path_to_the_launcher() {
        assert_eq!(
            git_bash_from_git_shell_path("D:\\Tools\\Git\\usr\\bin\\sh.exe\n").as_deref(),
            Some("D:\\Tools\\Git\\bin\\bash.exe")
        );
        assert_eq!(
            git_bash_from_git_shell_path("C:/Program Files/Git/usr/bin/sh.exe").as_deref(),
            Some("C:\\Program Files\\Git\\bin\\bash.exe")
        );
        assert_eq!(
            git_bash_from_git_shell_path(
                "C:\\Users\\me\\scoop\\apps\\git\\current\\usr\\bin\\SH.EXE"
            )
            .as_deref(),
            Some("C:\\Users\\me\\scoop\\apps\\git\\current\\bin\\bash.exe")
        );
        assert_eq!(
            git_bash_from_git_shell_path("/usr/bin/bash.exe"),
            None,
            "not a Git for Windows report"
        );
        assert_eq!(git_bash_from_git_shell_path(""), None);
        // Never a live lookup off Windows.
        if !cfg!(windows) {
            assert_eq!(find_git_bash_of_git_on_path(), None);
        }
    }

    /// #11889 (`killTrackedDetachedChildren`, shell.ts:241-259 @ fb0fe823):
    /// every shell tree an owner tracked is killed on its shutdown — on
    /// Unix the group of a real `sleep` is gone afterwards and the tracker
    /// is empty; another owner's tracker is untouched.
    #[cfg(unix)]
    #[test]
    fn tracked_shell_children_are_killed_on_their_owners_shutdown() {
        use std::os::unix::process::CommandExt;
        let spawn_sleep = || {
            std::process::Command::new("sleep")
                .arg("300")
                .process_group(0)
                .spawn()
                .expect("spawn sleep")
        };
        let owner = ShellTracker::default();
        let other = ShellTracker::default();
        let mut child = spawn_sleep();
        let tracked = TrackedShellPid::track(&owner, child.id());
        let mut other_child = spawn_sleep();
        let other_tracked = TrackedShellPid::track(&other, other_child.id());
        assert_eq!(owner.tracked(), vec![child.id()]);
        // Another owner's shutdown leaves this owner's shell alone.
        other_child.kill().unwrap();
        other_child.wait().unwrap();
        drop(other_tracked);
        ShellTracker::default().kill_tracked_children();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => panic!("an unrelated shutdown must not kill this shell"),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                _ => break,
            }
        }
        // This owner's shutdown kills it.
        owner.kill_tracked_children();
        assert!(owner.tracked().is_empty(), "tracker drained");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(!status.success(), "killed, not exited cleanly: {status}");
                    break;
                }
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                _ => panic!("tracked sleep survived kill_tracked_children"),
            }
        }
        drop(tracked);
        // Empty tracker: nothing to do.
        owner.kill_tracked_children();
    }

    /// #11889: the Windows invocation kills every tracked tree in one call
    /// from the trusted System32 `taskkill.exe`.
    #[test]
    fn windows_taskkill_tree_invocation_lists_every_pid() {
        let (taskkill, args) = windows_taskkill_tree_invocation(&[11, 22]);
        let components: Vec<_> = taskkill
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        assert!(
            components.ends_with(&["System32".to_owned(), "taskkill.exe".to_owned()]),
            "{taskkill:?}"
        );
        assert_eq!(
            args,
            vec!["/F", "/T", "/PID", "11", "/PID", "22"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }

    /// #9501: Git Bash is searched in both Program Files roots.
    #[test]
    fn git_bash_candidates_cover_both_program_files_roots() {
        assert_eq!(
            windows_git_bash_candidates(Some(r"C:\Program Files"), Some(r"C:\Program Files (x86)")),
            vec![
                r"C:\Program Files\Git\bin\bash.exe".to_string(),
                r"C:\Program Files (x86)\Git\bin\bash.exe".to_string(),
            ]
        );
        assert!(windows_git_bash_candidates(None, None).is_empty());
    }

    /// The Unix branch resolves a real shell on this platform.
    #[test]
    fn unix_shell_config_resolves() {
        if cfg!(windows) {
            return;
        }
        let config = get_shell_config(None).expect("a shell is available");
        assert!(!config.shell.is_empty());
        assert_eq!(config.command_transport, CommandTransport::Argv);
    }

    #[test]
    fn missing_custom_shell_is_an_error() {
        let missing = std::env::temp_dir().join("rpi-no-such-shell-xyz");
        let err = get_shell_config(Some(missing.to_str().unwrap())).expect_err("missing shell");
        assert!(format!("{err}").contains("Custom shell path not found"));
    }
}

#[cfg(test)]
mod full_output_tests {
    use super::*;

    fn truncated_snapshot(file: Option<OutputFileResult>) -> OutputSnapshot {
        OutputSnapshot {
            text: "tail\n".to_owned(),
            truncation: crate::tools::truncate::TruncationResult {
                content: "tail\n".to_owned(),
                truncated: true,
                truncated_by: Some(TruncatedBy::Lines),
                total_lines: 3000,
                total_bytes: 30_000,
                output_lines: 10,
                output_bytes: 50,
                last_line_partial: false,
                first_line_exceeds_limit: false,
                max_lines: 2000,
                max_bytes: 50_000,
            },
            full_output_path: match &file {
                Some(OutputFileResult::Saved { path }) => Some(path.clone()),
                _ => None,
            },
            full_output_file: file,
        }
    }

    /// #10585 (bash.ts:374-381 @ fb0fe823): the model context names the
    /// file, or why the full output could not be saved, and the details
    /// carry `fullOutputPath` or `fullOutputError` respectively.
    #[test]
    fn format_output_reports_the_file_or_why_it_could_not_be_saved() {
        let saved = truncated_snapshot(Some(OutputFileResult::Saved {
            path: PathBuf::from("/tmp/rpi-bash-1.log"),
        }));
        let (text, details) = format_output(&saved, 0, "(no output)");
        assert!(
            text.ends_with("[Showing lines 2991-3000 of 3000. Full output: /tmp/rpi-bash-1.log]"),
            "{text}"
        );
        assert_eq!(details["fullOutputPath"], "/tmp/rpi-bash-1.log");
        assert!(details.get("fullOutputError").is_none());

        let failed = truncated_snapshot(Some(OutputFileResult::Failed {
            error: "No space left on device (os error 28)".to_owned(),
        }));
        let (text, details) = format_output(&failed, 0, "(no output)");
        assert!(
            text.ends_with(
                "[Showing lines 2991-3000 of 3000. Could not save the full output: No space left on device (os error 28)]"
            ),
            "{text}"
        );
        assert_eq!(
            details["fullOutputError"],
            "No space left on device (os error 28)"
        );
        assert!(details.get("fullOutputPath").is_none());
        assert!(
            text.starts_with("tail"),
            "the truncated output stays: {text}"
        );
    }
}
