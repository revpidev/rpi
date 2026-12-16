//! Local execution environment (port of `packages/durable/src/env/node.ts`
//! @ `fb0fe823`, v1.7.0; first ported @ `b4afdddf`, v1.5.2).
//!
//! The environment resolves paths against its `cwd`, runs commands through the
//! system shell (or directly from an argv), streams decoded output to the
//! caller, spills large output to a temporary file, and implements the
//! positional readers and the snapshot watcher over the local file system.
//!
//! Rust shape notes (registered V17-15 §7.3): the spill stream is written from
//! the same task that reads child output, so explicit `pause`/`resume` of the
//! child streams is unnecessary (backpressure comes from the awaited write);
//! child-process stdio is read through `tokio::process`; a callback error
//! (`callback_error`) is unreachable in Rust because output callbacks do not
//! throw.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::chord::context::{AbortSignal, Context};
use crate::env::decode::StreamDecoder;
use crate::env::node_watch::{NodeFileWatcher, NodeWatchMode, NodeWatchOptions};
use crate::env::types::{
    BinaryReader, CreateDirOptions, CreateTempFileOptions, DirPage, DirReader, ExecutionError,
    ExecutionErrorCode, FileContent, FileInfo, FileKind, FileListEntry, FileListing, FileSystem,
    FileWatcher, LineScan, ListFilesOptions, OpenBinaryReaderOptions, ReadTextLinesOptions,
    RemoveOptions, ScanLinesOptions, Shell, ShellCommand, ShellExecOptions, ShellExecResult,
    ShellOutputInfo, ShellStream, TextLine, TextLineReader, WatchTarget,
};
use crate::errors::{FileError, FileErrorCode};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

const MAX_TIMEOUT_MS: u64 = 2_147_483_647;
const MAX_TIMEOUT_SECONDS: f64 = MAX_TIMEOUT_MS as f64 / 1000.0;
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(100);
const IDLE_POLL: Duration = Duration::from_millis(50);
/// Largest single read of a [`BinaryReader`], so a huge length allocates only
/// as much as the file yields.
const BINARY_READ_CHUNK: usize = 1024 * 1024;
const STREAM_CHUNK: usize = 64 * 1024;

/// Options of [`NodeExecutionEnv`].
#[derive(Debug, Clone, Default)]
pub struct NodeExecutionEnvOptions {
    /// Working directory for relative paths.
    pub cwd: Option<String>,
    /// Explicit shell program.
    pub shell_path: Option<String>,
    /// Extra environment variables handed to every command.
    pub shell_env: BTreeMap<String, String>,
    /// Watcher options.
    pub watch: NodeWatchOptions,
}

/// Local environment over the Tokio/std file system and process APIs
/// (`NodeExecutionEnv`).
pub struct NodeExecutionEnv {
    cwd: Mutex<String>,
    shell_path: Option<String>,
    shell_env: BTreeMap<String, String>,
    watch_options: NodeWatchOptions,
    active_children: Mutex<HashSet<u32>>,
    /// Whether Windows bash transports apply; `cfg!(windows)` outside tests.
    windows_shell: bool,
}

impl NodeExecutionEnv {
    /// Build an environment rooted at `cwd` (default: the process working
    /// directory).
    pub fn new(options: NodeExecutionEnvOptions) -> Self {
        let cwd = options.cwd.unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        Self {
            cwd: Mutex::new(cwd),
            shell_path: options.shell_path,
            shell_env: options.shell_env,
            watch_options: options.watch,
            active_children: Mutex::new(HashSet::new()),
            windows_shell: cfg!(windows),
        }
    }

    /// Replace the working directory (upstream mutable `cwd`).
    pub fn set_cwd(&self, cwd: impl Into<String>) {
        if let Ok(mut current) = self.cwd.lock() {
            *current = cwd.into();
        }
    }

    /// Test seam for the `list_dir` enumeration race (#11994, upstream
    /// `env-node-list-race.test.ts` mocks `lstat`): run `before_lstat` once,
    /// right before the `symlink_metadata` of the entry at `path` — as
    /// another process would between `read_dir` and `lstat`. Process-wide
    /// and one-shot; tests only.
    #[doc(hidden)]
    pub fn arm_list_dir_race(path: impl Into<String>, before_lstat: Box<dyn FnOnce() + Send>) {
        if let Ok(mut hook) = LIST_DIR_RACE.lock() {
            *hook = Some((path.into(), Some(before_lstat)));
        }
    }

    fn cwd_string(&self) -> String {
        self.cwd.lock().map(|cwd| cwd.clone()).unwrap_or_default()
    }

    fn resolve(&self, path: &str) -> String {
        resolve_path(&self.cwd_string(), path)
    }

    fn register_child(&self, pid: u32) {
        if let Ok(mut children) = self.active_children.lock() {
            children.insert(pid);
        }
    }

    fn unregister_child(&self, pid: u32) {
        if let Ok(mut children) = self.active_children.lock() {
            children.remove(&pid);
        }
    }

    fn kill_active_children(&self) {
        let pids: Vec<u32> = self
            .active_children
            .lock()
            .map(|children| children.iter().copied().collect())
            .unwrap_or_default();
        for pid in pids {
            kill_process_tree(pid);
        }
        if let Ok(mut children) = self.active_children.lock() {
            children.clear();
        }
    }
}

// ---------------------------------------------------------------------------
// Path and error helpers
// ---------------------------------------------------------------------------

/// `~`, `~/`, `file://` and absolute/relative resolution (upstream `resolvePath`).
fn resolve_path(cwd: &str, path: &str) -> String {
    let home = dirs_home();
    let normalized = if path == "~" {
        home.clone()
    } else if let Some(rest) = path.strip_prefix("~/") {
        join_os(&home, rest)
    } else if cfg!(windows) && path.starts_with("~\\") {
        join_os(&home, &path[2..])
    } else if let Some(url) = path.strip_prefix("file://") {
        file_url_to_path(url).unwrap_or_else(|| path.to_string())
    } else {
        path.to_string()
    };
    let candidate = PathBuf::from(&normalized);
    let resolved = if candidate.is_absolute() {
        candidate
    } else {
        PathBuf::from(cwd).join(candidate)
    };
    resolved.to_string_lossy().into_owned()
}

fn dirs_home() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default()
}

fn join_os(base: &str, rest: &str) -> String {
    PathBuf::from(base)
        .join(rest)
        .to_string_lossy()
        .into_owned()
}

fn file_url_to_path(url: &str) -> Option<String> {
    // Accept the common `file:///path` shape; malformed URLs stay ordinary
    // paths upstream and are handled by the caller.
    if url.starts_with('/') {
        Some(percent_decode(url))
    } else {
        None
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(value) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn file_kind_of(metadata: &std::fs::Metadata) -> Option<FileKind> {
    if metadata.is_file() {
        Some(FileKind::File)
    } else if metadata.is_dir() {
        Some(FileKind::Directory)
    } else if metadata.file_type().is_symlink() {
        Some(FileKind::Symlink)
    } else {
        None
    }
}

fn file_info_of(path: &str, metadata: &std::fs::Metadata) -> Result<FileInfo, FileError> {
    let Some(kind) = file_kind_of(metadata) else {
        return Err(FileError::with_path(
            FileErrorCode::Invalid,
            "Unsupported file type",
            path,
        ));
    };
    let mtime_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0);
    Ok(FileInfo {
        name: Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string(),
        kind,
        size: metadata.len(),
        mtime_ms,
    })
}

fn error_code_of(error: &std::io::Error) -> FileErrorCode {
    #[cfg(unix)]
    if let Some(raw) = error.raw_os_error() {
        if raw == libc::ENOENT {
            return FileErrorCode::NotFound;
        }
        if raw == libc::EACCES || raw == libc::EPERM {
            return FileErrorCode::PermissionDenied;
        }
        if raw == libc::ENOTDIR {
            return FileErrorCode::NotDirectory;
        }
        if raw == libc::EISDIR {
            return FileErrorCode::IsDirectory;
        }
        if raw == libc::EINVAL {
            return FileErrorCode::Invalid;
        }
    }
    match error.kind() {
        std::io::ErrorKind::NotFound => FileErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => FileErrorCode::PermissionDenied,
        std::io::ErrorKind::IsADirectory => FileErrorCode::IsDirectory,
        std::io::ErrorKind::NotADirectory => FileErrorCode::NotDirectory,
        _ => FileErrorCode::Unknown,
    }
}

fn to_file_error(error: &std::io::Error, fallback_path: Option<&str>) -> FileError {
    if error.kind() == std::io::ErrorKind::Interrupted {
        return FileError::new(FileErrorCode::Aborted, error.to_string());
    }
    FileError {
        code: error_code_of(error),
        message: error.to_string(),
        path: fallback_path.map(str::to_string),
        cause: None,
    }
}

fn abort_result(context: &Context, path: Option<&str>) -> Result<(), FileError> {
    if crate::env::context_aborted(context) {
        return Err(FileError {
            code: FileErrorCode::Aborted,
            message: crate::env::ABORTED_MESSAGE.to_string(),
            path: path.map(str::to_string),
            cause: None,
        });
    }
    Ok(())
}

fn closed_error(what: &str, path: &str) -> FileError {
    FileError::with_path(FileErrorCode::Invalid, format!("{what} is closed"), path)
}

fn symlink_refused(path: &str, cause: Option<String>) -> FileError {
    FileError {
        code: FileErrorCode::Invalid,
        message: "Refusing to follow a symbolic link".to_string(),
        path: Some(path.to_string()),
        cause,
    }
}

fn invalid(message: &str, path: &str) -> FileError {
    FileError::with_path(FileErrorCode::Invalid, message, path)
}

// ---------------------------------------------------------------------------
// Shell configuration
// ---------------------------------------------------------------------------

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

struct ShellConfig {
    shell: String,
    args: Vec<String>,
    command_transport: CommandTransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandTransport {
    Argv,
    Stdin,
    Env,
}

/// Whether `path` is the legacy WSL `bash.exe` launcher. With `SystemRoot`
/// set, only the System32 and Sysnative launchers under that root match;
/// without it, the conventional Windows directory matches.
fn is_legacy_wsl_bash_path_with_root(path: &str, system_root: Option<&str>) -> bool {
    let normalized = path.replace('/', "\\");
    if let Some(root) = system_root.map(str::trim).filter(|root| !root.is_empty()) {
        if !is_absolute_windows_root(root) {
            return false;
        }
        let root = root.trim_end_matches(['\\', '/']);
        for directory in ["System32", "Sysnative"] {
            let candidate = format!("{root}\\{directory}\\bash.exe");
            if normalized.eq_ignore_ascii_case(&candidate) {
                return true;
            }
        }
        return false;
    }
    let lower = normalized.to_lowercase();
    let mut components = lower.split('\\');
    let drive = components.next().unwrap_or_default();
    let drive = drive.strip_suffix(':').unwrap_or(drive);
    drive.len() == 1
        && drive
            .chars()
            .all(|character| character.is_ascii_alphabetic())
        && matches!(components.next(), Some("windows"))
        && matches!(components.next(), Some("system32" | "sysnative"))
        && matches!(components.next(), Some("bash.exe"))
        && components.next().is_none()
}

/// Whether `root` is a drive-absolute Windows path such as `C:\\Windows`.
fn is_absolute_windows_root(root: &str) -> bool {
    let bytes = root.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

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

/// Whether `path` is a Windows bash build (Git Bash, MSYS2, Cygwin). Launchers
/// under `WindowsApps` (the `bash.exe` alias and its package directories)
/// start WSL, which does not receive Windows environment variables, so they
/// keep the argv transport (`isWindowsBashPath`, node.ts:240-244 @ 23b38e60).
fn is_windows_bash_path(path: &str) -> bool {
    let normalized = normalize_windows_path(path);
    let segments: Vec<&str> = normalized.split('\\').collect();
    let Some((name, parents)) = segments.split_last() else {
        return false;
    };
    (*name == "bash.exe" || *name == "bash") && !parents.contains(&"windowsapps")
}

fn shell_config_with_root(shell: &str, system_root: Option<&str>) -> ShellConfig {
    shell_config_with_root_platform(shell, system_root, cfg!(windows))
}

fn shell_config_with_root_platform(
    shell: &str,
    system_root: Option<&str>,
    windows: bool,
) -> ShellConfig {
    if is_legacy_wsl_bash_path_with_root(shell, system_root) {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-s".to_string()],
            command_transport: CommandTransport::Stdin,
        }
    } else if windows && is_windows_bash_path(shell) {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-c".to_string(), WINDOWS_ENV_COMMAND_RUNNER.to_string()],
            command_transport: CommandTransport::Env,
        }
    } else {
        ShellConfig {
            shell: shell.to_string(),
            args: vec!["-c".to_string()],
            command_transport: CommandTransport::Argv,
        }
    }
}

fn bash_shell_config(shell: &str) -> ShellConfig {
    let system_root = std::env::var("SystemRoot").ok();
    shell_config_with_root(shell, system_root.as_deref())
}

fn path_exists_blocking(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

fn resolve_shell_config(
    custom_shell_path: &Option<String>,
    windows: bool,
) -> Result<ShellConfig, ExecutionError> {
    if let Some(custom) = custom_shell_path {
        if path_exists_blocking(custom) {
            return Ok(shell_config_with_root_platform(
                custom,
                std::env::var("SystemRoot").ok().as_deref(),
                windows,
            ));
        }
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!("Custom shell path not found: {custom}"),
        ));
    }
    if cfg!(windows) {
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(program_files) = std::env::var("ProgramFiles") {
            candidates.push(format!("{program_files}\\Git\\bin\\bash.exe"));
        }
        if let Ok(program_files_x86) = std::env::var("ProgramFiles(x86)") {
            candidates.push(format!("{program_files_x86}\\Git\\bin\\bash.exe"));
        }
        for candidate in &candidates {
            if path_exists_blocking(candidate) {
                return Ok(bash_shell_config(candidate));
            }
        }
        // Must precede the generic bash.exe lookup, which usually finds the
        // WSL launcher in System32 first (node.ts:255-263 @ fb0fe823,
        // #12408).
        if let Some(git_bash) = find_git_bash_of_git_on_path() {
            return Ok(bash_shell_config(&git_bash));
        }
        if let Some(found) = find_on_path("bash.exe") {
            return Ok(bash_shell_config(&found));
        }
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!(
                "No bash shell found. Options:\n  1. Install Git for Windows: https://git-scm.com/download/win\n  2. Add your bash to PATH (Cygwin, MSYS2, etc.)\n  3. Configure an explicit shellPath\n\nSearched Git Bash in:\n{}",
                candidates
                    .iter()
                    .map(|path| format!("  {path}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        ));
    }
    if path_exists_blocking("/bin/bash") {
        return Ok(bash_shell_config("/bin/bash"));
    }
    if let Some(found) = find_on_path("bash") {
        return Ok(bash_shell_config(&found));
    }
    Ok(ShellConfig {
        shell: "sh".to_string(),
        args: vec!["-c".to_string()],
        command_transport: CommandTransport::Argv,
    })
}

/// `findGitBashOfGitOnPath` (node.ts:205-213 @ fb0fe823, #12408): the
/// `<root>\\bin\\bash.exe` launcher of the Git for Windows installation
/// whose `git.exe` is on PATH, from `git var GIT_SHELL_PATH` (Git 2.47+).
/// Windows only in effect; the pure mapping is
/// [`git_bash_from_git_shell_path`]. Kept in sync with
/// `crates/rpi/src/tools/bash.rs`.
fn find_git_bash_of_git_on_path() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let git = find_on_path("git.exe")?;
    let output = std::process::Command::new(&git)
        .args(["var", "GIT_SHELL_PATH"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let git_shell = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let bash = git_bash_from_git_shell_path(&git_shell)?;
    path_exists_blocking(&bash).then_some(bash)
}

/// Git for Windows reports its POSIX shell as `<root>/usr/bin/sh.exe`
/// (node.ts:203-204 @ fb0fe823).
const GIT_FOR_WINDOWS_SHELL_SUFFIX: &str = "\\usr\\bin\\sh.exe";

/// From Git's reported shell path to the `<root>\\bin\\bash.exe` launcher
/// (`win32.normalize` + suffix check); `None` when the report is not a Git
/// for Windows shell.
fn git_bash_from_git_shell_path(git_shell: &str) -> Option<String> {
    let unified = git_shell.trim().replace('/', "\\");
    let segments: Vec<&str> = unified.split('\\').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }
    let normalized = segments.join("\\");
    if !normalized
        .to_lowercase()
        .ends_with(&GIT_FOR_WINDOWS_SHELL_SUFFIX.to_lowercase())
    {
        return None;
    }
    let root = &normalized[..normalized.len() - GIT_FOR_WINDOWS_SHELL_SUFFIX.len()];
    Some(format!("{root}\\bin\\bash.exe"))
}

/// `PATH` lookup (upstream `findBashOnPath`).
fn find_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn shell_env(
    base: &BTreeMap<String, String>,
    extra: &BTreeMap<String, String>,
    inherit: bool,
) -> BTreeMap<String, String> {
    if !inherit {
        return extra.clone();
    }
    let mut environment: BTreeMap<String, String> = std::env::vars().collect();
    environment.extend(base.iter().map(|(key, value)| (key.clone(), value.clone())));
    environment.extend(
        extra
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    environment
}

fn resolve_timeout_ms(timeout: Option<f64>) -> Result<Option<u64>, ExecutionError> {
    let Some(timeout) = timeout else {
        return Ok(None);
    };
    if !timeout.is_finite() || timeout <= 0.0 {
        return Err(ExecutionError::new(
            ExecutionErrorCode::Timeout,
            "Invalid timeout: must be a finite number of seconds",
        ));
    }
    let timeout_ms = timeout * 1000.0;
    if timeout_ms > MAX_TIMEOUT_MS as f64 {
        return Err(ExecutionError::new(
            ExecutionErrorCode::Timeout,
            format!("Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"),
        ));
    }
    Ok(Some(timeout_ms as u64))
}

// ---------------------------------------------------------------------------
// Child processes
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    let pid = pid as i32;
    // SAFETY: `kill` is a POSIX call with no memory effects; a failed call is
    // the process already being gone.
    unsafe {
        if libc::kill(-pid, libc::SIGKILL) != 0 {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let taskkill = Path::new(&system_root)
        .join("System32")
        .join("taskkill.exe");
    let _ = std::process::Command::new(taskkill)
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[cfg(not(any(unix, windows)))]
fn kill_process_tree(_pid: u32) {}

/// One chunk read from a child stream.
struct StreamChunk {
    stream: ShellStream,
    bytes: Vec<u8>,
}

async fn read_stream(
    mut reader: impl AsyncReadExt + Unpin + Send + 'static,
    stream: ShellStream,
    sender: tokio::sync::mpsc::Sender<StreamChunk>,
) {
    let mut buffer = vec![0u8; STREAM_CHUNK];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                if sender
                    .send(StreamChunk {
                        stream,
                        bytes: buffer[..read].to_vec(),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

fn exit_status_code(status: &std::process::ExitStatus) -> i32 {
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

/// A spill file being written while the command runs.
struct SpillState {
    file: tokio::fs::File,
    path: String,
}

/// Spill progress of one command: the open file, or the prefix kept until the
/// thresholds are crossed.
#[derive(Default)]
struct SpillTracker {
    state: Option<SpillState>,
    path: Option<String>,
    prefix: Vec<Vec<u8>>,
    seen_bytes: u64,
    seen_newlines: u64,
}

impl NodeExecutionEnv {
    /// Count or spill one output chunk (upstream `feed`'s spill half).
    async fn spill_chunk(
        &self,
        context: &Context,
        options: crate::env::types::ShellSpillOptions,
        tracker: &mut SpillTracker,
        bytes: &[u8],
    ) -> Result<(), ExecutionError> {
        if let Some(state) = tracker.state.as_mut() {
            state
                .file
                .write_all(bytes)
                .await
                .map_err(|error| spill_write_error(&error, &state.path))?;
            return Ok(());
        }
        tracker.seen_bytes += bytes.len() as u64;
        tracker.seen_newlines += bytes.iter().filter(|byte| **byte == 0x0a).count() as u64;
        let lines = tracker.seen_newlines + u64::from(bytes.last() != Some(&0x0a));
        if tracker.seen_bytes <= options.after_bytes && lines <= options.after_lines {
            tracker.prefix.push(bytes.to_vec());
            return Ok(());
        }
        let path = self
            .create_temp_file(
                Some(CreateTempFileOptions {
                    prefix: Some("rpi-output-".to_string()),
                    suffix: Some(".log".to_string()),
                }),
                context,
            )
            .await
            .map_err(|error| spill_write_error_text(&error.message))?;
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .await
            .map_err(|error| spill_write_error(&error, &path))?;
        for prefix in tracker.prefix.drain(..) {
            file.write_all(&prefix)
                .await
                .map_err(|error| spill_write_error(&error, &path))?;
        }
        file.write_all(bytes)
            .await
            .map_err(|error| spill_write_error(&error, &path))?;
        tracker.path = Some(path.clone());
        tracker.state = Some(SpillState { file, path });
        Ok(())
    }
}

impl NodeExecutionEnv {
    fn spawn_child(
        &self,
        program: &str,
        args: &[String],
        cwd: &str,
        environment: &BTreeMap<String, String>,
        stdin_command: Option<&str>,
    ) -> Result<tokio::process::Child, std::io::Error> {
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(environment)
            .stdin(if stdin_command.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            // Own process group, so one kill reaches the whole tree.
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = command.spawn()?;
        if let Some(stdin_command) = stdin_command
            && let Some(mut stdin) = child.stdin.take()
        {
            let command = stdin_command.to_string();
            tokio::spawn(async move {
                let _ = stdin.write_all(command.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
        Ok(child)
    }

    async fn exec_inner(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions<'_>>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        if crate::env::context_aborted(context) {
            return Err(ExecutionError::new(ExecutionErrorCode::Aborted, "aborted"));
        }
        let options = options.unwrap_or_default();
        let timeout_ms = resolve_timeout_ms(options.timeout)?;
        let cwd = options
            .cwd
            .as_deref()
            .map(|path| self.resolve(path))
            .unwrap_or_else(|| self.cwd_string());

        // A string runs through the shell; an argv runs its program directly,
        // without shell parsing.
        let (program, args, stdin_command, env_command) = match &command {
            ShellCommand::Shell(command) => {
                let config = resolve_shell_config(&self.shell_path, self.windows_shell)?;
                let transport = config.command_transport;
                let mut args = config.args;
                if transport == CommandTransport::Argv {
                    args.push(command.clone());
                }
                (
                    config.shell,
                    args,
                    (transport == CommandTransport::Stdin).then(|| command.clone()),
                    (transport == CommandTransport::Env).then(|| command.clone()),
                )
            }
            ShellCommand::Argv(argv) => {
                let Some(first) = argv.first() else {
                    return Err(ExecutionError::new(
                        ExecutionErrorCode::SpawnError,
                        "Empty argv: no program to run",
                    ));
                };
                (first.clone(), argv[1..].to_vec(), None, None)
            }
        };

        if !Path::new(&cwd).is_dir() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::SpawnError,
                format!("Working directory does not exist: {cwd}\nCannot execute bash commands."),
            ));
        }

        let mut environment = shell_env(&self.shell_env, &options.env, options.inherit_env);
        if let Some(env_command) = env_command {
            environment.insert(SHELL_COMMAND_ENV_VAR.to_string(), env_command);
        }
        let mut child = self
            .spawn_child(
                &program,
                &args,
                &cwd,
                &environment,
                stdin_command.as_deref(),
            )
            .map_err(|error| {
                ExecutionError::new(ExecutionErrorCode::SpawnError, error.to_string())
                    .caused_by(&error)
            })?;
        let pid = child.id();
        if let Some(pid) = pid {
            self.register_child(pid);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<StreamChunk>(64);
        if let Some(stdout) = stdout {
            tokio::spawn(read_stream(stdout, ShellStream::Stdout, sender.clone()));
        }
        if let Some(stderr) = stderr {
            tokio::spawn(read_stream(stderr, ShellStream::Stderr, sender.clone()));
        }
        drop(sender);

        let mut stdout_decoder = StreamDecoder::new();
        let mut stderr_decoder = StreamDecoder::new();
        let mut tracker = SpillTracker::default();
        let mut spill_error: Option<ExecutionError> = None;
        let mut timed_out = false;
        let mut aborted = false;
        let mut exit_done = false;
        let mut exit_code: Option<i32> = None;
        let mut streams_done = false;
        let mut last_data = Instant::now();
        let deadline = timeout_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
        let abort_signal: Option<AbortSignal> = context.abort_signal();

        let emit = |text: &str, stream: ShellStream| {
            if text.is_empty() {
                return;
            }
            if let Some(on_output) = &options.on_output {
                on_output(
                    text,
                    context,
                    ShellOutputInfo {
                        stream,
                        skipped: None,
                    },
                );
            }
        };

        loop {
            if exit_done && streams_done {
                break;
            }
            tokio::select! {
                biased;
                _ = async {
                    match abort_signal.as_ref() {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                }, if !exit_done && !aborted && abort_signal.is_some() => {
                    aborted = true;
                    if let Some(pid) = pid {
                        kill_process_tree(pid);
                    }
                }
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                }, if !exit_done && !timed_out && deadline.is_some() => {
                    timed_out = true;
                    if let Some(pid) = pid {
                        kill_process_tree(pid);
                    }
                }
                chunk = receiver.recv(), if !streams_done => {
                    match chunk {
                        Some(chunk) => {
                            last_data = Instant::now();
                            let text = match chunk.stream {
                                ShellStream::Stdout => stdout_decoder.decode(&chunk.bytes),
                                ShellStream::Stderr => stderr_decoder.decode(&chunk.bytes),
                            };
                            emit(&text, chunk.stream);
                            if spill_error.is_none()
                                && let Some(spill_options) = options.spill
                                && !chunk.bytes.is_empty()
                                && let Err(error) = self
                                    .spill_chunk(context, spill_options, &mut tracker, &chunk.bytes)
                                    .await
                            {
                                spill_error = Some(error);
                                if let Some(pid) = pid {
                                    kill_process_tree(pid);
                                }
                            }
                        }
                        None => {
                            streams_done = true;
                            if exit_done {
                                break;
                            }
                        }
                    }
                }
                status = child.wait(), if !exit_done => {
                    exit_done = true;
                    match status {
                        Ok(status) => exit_code = Some(exit_status_code(&status)),
                        Err(error) => {
                            if let Some(pid) = pid { self.unregister_child(pid); }
                            return Err(ExecutionError::new(ExecutionErrorCode::SpawnError, error.to_string()).caused_by(&error));
                        }
                    }
                }
                _ = tokio::time::sleep(IDLE_POLL), if exit_done && !streams_done => {
                    if last_data.elapsed() >= EXIT_STDIO_GRACE {
                        break;
                    }
                }
            }
        }

        // Flush the decoders' incomplete trailing characters.
        let trailing_stdout = stdout_decoder.finish();
        emit(&trailing_stdout, ShellStream::Stdout);
        let trailing_stderr = stderr_decoder.finish();
        emit(&trailing_stderr, ShellStream::Stderr);

        // Finish the spill file.
        if let Some(mut state) = tracker.state.take()
            && let Err(error) = state.file.flush().await
            && spill_error.is_none()
        {
            spill_error = Some(spill_write_error(&error, &state.path));
        }

        if let Some(pid) = pid {
            self.unregister_child(pid);
        }

        if let Some(error) = spill_error {
            return Err(error);
        }
        if timed_out || aborted {
            let mut error = if timed_out {
                ExecutionError::new(
                    ExecutionErrorCode::Timeout,
                    format!(
                        "timeout:{}",
                        options.timeout.map(number_text).unwrap_or_default()
                    ),
                )
            } else {
                ExecutionError::new(ExecutionErrorCode::Aborted, "aborted")
            };
            error.spill_path = tracker.path.clone();
            return Err(error);
        }
        Ok(ShellExecResult {
            exit_code: exit_code.unwrap_or(1),
            spill_path: tracker.path,
        })
    }
}

fn spill_write_error(error: &std::io::Error, path: &str) -> ExecutionError {
    spill_write_error_text(&format!("{}: {error}", path))
}

fn spill_write_error_text(message: &str) -> ExecutionError {
    ExecutionError::new(
        ExecutionErrorCode::Unknown,
        format!("Failed to preserve complete shell output: {message}"),
    )
}

fn number_text(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

async fn open_binary_file(path: &str, no_follow: bool) -> Result<tokio::fs::File, FileError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Nonblocking, so opening a FIFO does not wait for a writer.
        let mut flags = libc::O_NONBLOCK;
        if no_follow {
            flags |= libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }
    #[cfg(windows)]
    if no_follow {
        let metadata = tokio::fs::symlink_metadata(path)
            .await
            .map_err(|error| to_file_error(&error, Some(path)))?;
        if metadata.file_type().is_symlink() {
            return Err(symlink_refused(path, None));
        }
    }
    match options.open(path).await {
        Ok(file) => Ok(file),
        Err(error) => {
            #[cfg(unix)]
            if no_follow
                && error
                    .raw_os_error()
                    .is_some_and(|raw| raw == libc::ELOOP || raw == libc::EMLINK)
            {
                return Err(symlink_refused(path, Some(error.to_string())));
            }
            Err(to_file_error(&error, Some(path)))
        }
    }
}

fn random_token() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ---------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// Bytes examined by the text line reader's newline search on this thread
    /// since the last [`take_line_search_bytes`] (V110-08 R2-D11 count
    /// invariant; test support, inert otherwise).
    static LINE_SEARCH_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_line_search(bytes: usize) {
    LINE_SEARCH_BYTES.with(|count| count.set(count.get() + bytes as u64));
}

#[cfg(not(test))]
fn note_line_search(_bytes: usize) {}

/// Bytes examined by the text line reader's newline search since the last
/// call (test support for the R2-D11 linearity invariant; inert otherwise).
#[cfg(test)]
pub(crate) fn take_line_search_bytes() -> u64 {
    LINE_SEARCH_BYTES.with(std::cell::Cell::take)
}

/// Strict LF reader (upstream `NodeTextLineReader`).
struct NodeTextLineReader {
    file: tokio::sync::Mutex<tokio::fs::File>,
    path: String,
    decoder: Mutex<StreamDecoder>,
    buffered: Mutex<String>,
    ended: AtomicBool,
    closed: AtomicBool,
}

#[async_trait]
impl TextLineReader for NodeTextLineReader {
    async fn read_line(&self, context: &Context) -> Result<Option<TextLine>, FileError> {
        abort_result(context, Some(&self.path))?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error("Text line reader", &self.path));
        }
        let mut buffer = vec![0u8; STREAM_CHUNK];
        // Position of the newline that ends the next line within `buffered`,
        // located before the text that completes it is appended; `None` while
        // no complete line is buffered. Only the text each read adds is
        // searched (upstream #12451 closes #12224): a line longer than one
        // read is not rescanned per read.
        let mut newline: Option<usize> = {
            let buffered = self
                .buffered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            note_line_search(buffered.len());
            buffered.find('\n')
        };
        loop {
            {
                let mut buffered = self
                    .buffered
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(index) = newline {
                    let mut text = buffered.drain(..index + 1).collect::<String>();
                    text.pop();
                    return Ok(Some(TextLine {
                        text,
                        terminated: true,
                    }));
                }
                if self.ended.load(Ordering::SeqCst) {
                    if buffered.is_empty() {
                        return Ok(None);
                    }
                    let text = std::mem::take(&mut *buffered);
                    return Ok(Some(TextLine {
                        text,
                        terminated: false,
                    }));
                }
            }
            let read = {
                let mut file = self.file.lock().await;
                file.read(&mut buffer).await
            };
            let read = read.map_err(|error| to_file_error(&error, Some(&self.path)))?;
            abort_result(context, Some(&self.path))?;
            let decoded = if read == 0 {
                self.ended.store(true, Ordering::SeqCst);
                self.decoder
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finish()
            } else {
                self.decoder
                    .lock()
                    .expect("decoder")
                    .decode(&buffer[..read])
            };
            let mut buffered = self
                .buffered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            note_line_search(decoded.len());
            if newline.is_none()
                && let Some(found) = decoded.find('\n')
            {
                newline = Some(buffered.len() + found);
            }
            buffered.push_str(&decoded);
        }
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut buffered) = self.buffered.lock() {
            buffered.clear();
        }
    }
}

/// Positional reader over one opened file (upstream `NodeBinaryReader`).
struct NodeBinaryReader {
    file: tokio::sync::Mutex<tokio::fs::File>,
    path: String,
    closed: AtomicBool,
}

impl NodeBinaryReader {
    fn ensure_open(&self) -> Result<(), FileError> {
        if self.closed.load(Ordering::SeqCst) {
            Err(closed_error("Binary reader", &self.path))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl BinaryReader for NodeBinaryReader {
    async fn info(&self, context: &Context) -> Result<FileInfo, FileError> {
        abort_result(context, Some(&self.path))?;
        self.ensure_open()?;
        let metadata = {
            let file = self.file.lock().await;
            file.metadata().await
        };
        let metadata = metadata.map_err(|error| to_file_error(&error, Some(&self.path)))?;
        file_info_of(&self.path, &metadata)
    }

    async fn read(
        &self,
        offset: u64,
        length: u64,
        context: &Context,
    ) -> Result<Vec<u8>, FileError> {
        abort_result(context, Some(&self.path))?;
        self.ensure_open()?;
        let mut remaining = length;
        let mut position = offset;
        let mut out: Vec<u8> = Vec::new();
        {
            let mut file = self.file.lock().await;
            while remaining > 0 {
                let want = remaining.min(BINARY_READ_CHUNK as u64) as usize;
                let mut chunk = vec![0u8; want];
                file.seek(std::io::SeekFrom::Start(position))
                    .await
                    .map_err(|error| to_file_error(&error, Some(&self.path)))?;
                let read = file
                    .read(&mut chunk)
                    .await
                    .map_err(|error| to_file_error(&error, Some(&self.path)))?;
                abort_result(context, Some(&self.path))?;
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..read]);
                position += read as u64;
                remaining -= read as u64;
            }
        }
        Ok(out)
    }

    async fn scan_lines(
        &self,
        options: ScanLinesOptions,
        context: &Context,
    ) -> Result<LineScan, FileError> {
        abort_result(context, Some(&self.path))?;
        self.ensure_open()?;
        let mut scanner =
            crate::env::line_scan::LineScanner::new(options.start_line, options.end_line)
                .map_err(|_| invalid("Invalid line range", &self.path))?;
        let mut buffer = vec![0u8; STREAM_CHUNK];
        let mut position: u64 = 0;
        {
            let mut file = self.file.lock().await;
            loop {
                file.seek(std::io::SeekFrom::Start(position))
                    .await
                    .map_err(|error| to_file_error(&error, Some(&self.path)))?;
                let read = file
                    .read(&mut buffer)
                    .await
                    .map_err(|error| to_file_error(&error, Some(&self.path)))?;
                abort_result(context, Some(&self.path))?;
                if read == 0 {
                    return Ok(scanner.finish());
                }
                scanner.push(&buffer[..read]);
                position += read as u64;
            }
        }
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// Paged directory reader (upstream `NodeDirReader`).
struct NodeDirReader {
    dir: tokio::sync::Mutex<Option<tokio::fs::ReadDir>>,
    path: String,
    done: AtomicBool,
    closed: AtomicBool,
}

#[async_trait]
impl DirReader for NodeDirReader {
    async fn next(&self, max_entries: usize, context: &Context) -> Result<DirPage, FileError> {
        abort_result(context, Some(&self.path))?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(closed_error("Directory reader", &self.path));
        }
        if max_entries == 0 {
            return Err(invalid(
                "maxEntries must be a positive safe integer",
                &self.path,
            ));
        }
        let mut entries = Vec::new();
        {
            let mut guard = self.dir.lock().await;
            let Some(reader) = guard.as_mut() else {
                return Err(closed_error("Directory reader", &self.path));
            };
            while !self.done.load(Ordering::SeqCst) && entries.len() < max_entries {
                let entry = reader
                    .next_entry()
                    .await
                    .map_err(|error| to_file_error(&error, Some(&self.path)))?;
                let Some(entry) = entry else {
                    self.done.store(true, Ordering::SeqCst);
                    break;
                };
                abort_result(context, Some(&self.path))?;
                let entry_path = entry.path().to_string_lossy().into_owned();
                let metadata = match tokio::fs::symlink_metadata(&entry_path).await {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(to_file_error(&error, Some(&entry_path))),
                };
                if let Ok(info) = file_info_of(&entry_path, &metadata) {
                    entries.push(info);
                }
            }
        }
        Ok(DirPage {
            entries,
            done: self.done.load(Ordering::SeqCst),
        })
    }

    async fn close(&self, _context: &Context) {
        self.closed.store(true, Ordering::SeqCst);
        self.dir.lock().await.take();
    }
}

// ---------------------------------------------------------------------------
// FileSystem / Shell
// ---------------------------------------------------------------------------

#[async_trait]
impl FileSystem for NodeExecutionEnv {
    fn id(&self) -> &str {
        "node:local"
    }

    fn cwd(&self) -> String {
        self.cwd_string()
    }

    async fn absolute_path(&self, path: &str, _context: &Context) -> Result<String, FileError> {
        Ok(self.resolve(path))
    }

    async fn join_path(&self, parts: &[&str], _context: &Context) -> Result<String, FileError> {
        let mut path = PathBuf::new();
        for part in parts {
            path.push(part);
        }
        Ok(path.to_string_lossy().into_owned())
    }

    async fn read_text_file(&self, path: &str, context: &Context) -> Result<String, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        tokio::fs::read_to_string(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn open_text_line_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn TextLineReader>, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let file = tokio::fs::File::open(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        Ok(Box::new(NodeTextLineReader {
            file: tokio::sync::Mutex::new(file),
            path: resolved,
            decoder: Mutex::new(StreamDecoder::new()),
            buffered: Mutex::new(String::new()),
            ended: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    async fn read_text_lines(
        &self,
        path: &str,
        options: Option<ReadTextLinesOptions>,
        context: &Context,
    ) -> Result<Vec<String>, FileError> {
        if let Some(max_lines) = options.and_then(|options| options.max_lines)
            && max_lines == 0
        {
            return Ok(Vec::new());
        }
        let reader = self.open_text_line_reader(path, context).await?;
        let mut lines = Vec::new();
        loop {
            if let Some(max_lines) = options.and_then(|options| options.max_lines)
                && lines.len() >= max_lines
            {
                break;
            }
            match reader.read_line(context).await? {
                Some(line) => lines.push(line.text),
                None => break,
            }
        }
        reader.close(context).await;
        Ok(lines)
    }

    async fn read_binary_file(&self, path: &str, context: &Context) -> Result<Vec<u8>, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        tokio::fs::read(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn open_binary_reader(
        &self,
        path: &str,
        options: Option<OpenBinaryReaderOptions>,
        context: &Context,
    ) -> Result<Box<dyn BinaryReader>, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let no_follow = options.map(|options| options.no_follow).unwrap_or(false);
        let file = open_binary_file(&resolved, no_follow).await?;
        let metadata = file
            .metadata()
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        if metadata.is_dir() {
            return Err(FileError::with_path(
                FileErrorCode::IsDirectory,
                "EISDIR: illegal operation on a directory, read",
                resolved,
            ));
        }
        if !metadata.is_file() {
            return Err(invalid("Not a regular file", &resolved));
        }
        abort_result(context, Some(&resolved))?;
        Ok(Box::new(NodeBinaryReader {
            file: tokio::sync::Mutex::new(file),
            path: resolved,
            closed: AtomicBool::new(false),
        }))
    }

    async fn write_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        if let Some(parent) = Path::new(&resolved).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        }
        abort_result(context, Some(&resolved))?;
        tokio::fs::write(&resolved, content.as_bytes())
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn append_file(
        &self,
        path: &str,
        content: FileContent,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        if let Some(parent) = Path::new(&resolved).parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        }
        abort_result(context, Some(&resolved))?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        file.write_all(content.as_bytes())
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn truncate_file(
        &self,
        path: &str,
        size: u64,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        file.set_len(size)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn flush_file(&self, path: &str, context: &Context) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        if file
            .metadata()
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?
            .is_dir()
        {
            return Err(FileError::with_path(
                FileErrorCode::IsDirectory,
                "Is a directory",
                resolved,
            ));
        }
        file.sync_all()
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn flush_dir(&self, path: &str, context: &Context) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let fs = crate::fs::StdFileSystem::new(self.cwd_string());
        crate::fs::FileSystem::flush_dir(&fs, &resolved, context).await
    }

    async fn rename_file(
        &self,
        source_path: &str,
        destination_path: &str,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let source = self.resolve(source_path);
        let destination = self.resolve(destination_path);
        tokio::fs::rename(&source, &destination)
            .await
            .map_err(|error| to_file_error(&error, Some(&source)))
    }

    async fn file_info(&self, path: &str, context: &Context) -> Result<FileInfo, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let metadata = tokio::fs::symlink_metadata(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        file_info_of(&resolved, &metadata)
    }

    async fn list_dir(&self, path: &str, context: &Context) -> Result<Vec<FileInfo>, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let mut reader = tokio::fs::read_dir(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        let mut infos = Vec::new();
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?
        {
            abort_result(context, Some(&resolved))?;
            // #11994 (node.ts listDir @ fb0fe823): names that are not valid
            // UTF-8, which `lstat` also reports as missing, are left out.
            if entry.file_name().into_string().is_err() {
                continue;
            }
            let entry_path = entry.path();
            let path_text = entry_path.to_string_lossy().into_owned();
            run_list_dir_race_hook(&path_text);
            // Removed between enumeration and lstat: not part of the listing
            // any more (a read-only JSONL open beside a live writer no longer
            // rejects with ENOENT when the writer renames a `.reclaim` file
            // over a sidecar during the listing); any other error fails.
            let metadata = match tokio::fs::symlink_metadata(&entry_path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(to_file_error(&error, Some(&path_text))),
            };
            if let Ok(info) = file_info_of(&path_text, &metadata) {
                infos.push(info);
            }
        }
        Ok(infos)
    }

    async fn list_files(
        &self,
        path: &str,
        options: Option<ListFilesOptions>,
        context: &Context,
    ) -> Result<FileListing, FileError> {
        abort_result(context, None)?;
        let resolved = PathBuf::from(self.resolve(path));
        let metadata = tokio::fs::metadata(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved.to_string_lossy())))?;
        if !metadata.is_dir() {
            return Err(FileError::with_path(
                crate::errors::FileErrorCode::NotDirectory,
                "Not a directory",
                resolved.to_string_lossy(),
            ));
        }
        let options = options.unwrap_or_default();
        list_files_in(&resolved, options, context).await
    }

    async fn open_dir_reader(
        &self,
        path: &str,
        context: &Context,
    ) -> Result<Box<dyn DirReader>, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let reader = tokio::fs::read_dir(&resolved)
            .await
            .map_err(|error| to_file_error(&error, Some(&resolved)))?;
        Ok(Box::new(NodeDirReader {
            dir: tokio::sync::Mutex::new(Some(reader)),
            path: resolved,
            done: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }))
    }

    async fn watch(
        &self,
        targets: Vec<WatchTarget>,
        on_change: crate::env::WatchCallback,
        context: &Context,
    ) -> Result<Box<dyn FileWatcher>, FileError> {
        abort_result(context, None)?;
        let cwd = self.cwd_string();
        let watcher = NodeFileWatcher::open(
            targets,
            Arc::new(move |path: &str| resolve_path(&cwd, path)),
            on_change,
            self.watch_options.clone(),
        )
        .await?;
        abort_result(context, None)?;
        Ok(Box::new(watcher))
    }

    async fn canonical_path(&self, path: &str, context: &Context) -> Result<String, FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        tokio::fs::canonicalize(&resolved)
            .await
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn exists(&self, path: &str, context: &Context) -> Result<bool, FileError> {
        match self.file_info(path, context).await {
            Ok(_) => Ok(true),
            Err(error) if error.code == FileErrorCode::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn create_dir(
        &self,
        path: &str,
        options: Option<CreateDirOptions>,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let recursive = options
            .and_then(|options| options.recursive)
            .unwrap_or(true);
        let result = if recursive {
            tokio::fs::create_dir_all(&resolved).await
        } else {
            tokio::fs::create_dir(&resolved).await
        };
        result.map_err(|error| to_file_error(&error, Some(&resolved)))
    }

    async fn remove(
        &self,
        path: &str,
        options: Option<RemoveOptions>,
        context: &Context,
    ) -> Result<(), FileError> {
        abort_result(context, None)?;
        let resolved = self.resolve(path);
        let options = options.unwrap_or_default();
        let result = if options.recursive {
            tokio::fs::remove_dir_all(&resolved).await
        } else {
            tokio::fs::remove_file(&resolved).await
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) if options.force && error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(to_file_error(&error, Some(&resolved))),
        }
    }

    async fn create_temp_dir(
        &self,
        prefix: Option<&str>,
        context: &Context,
    ) -> Result<String, FileError> {
        abort_result(context, None)?;
        let prefix = prefix.unwrap_or("tmp-");
        for _ in 0..8 {
            let path = std::env::temp_dir().join(format!("{prefix}{}", random_token()));
            let mut builder = tokio::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&path).await {
                Ok(()) => return Ok(path.to_string_lossy().into_owned()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(to_file_error(&error, Some(&path.to_string_lossy())));
                }
            }
        }
        Err(to_file_error(
            &std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a unique temp directory",
            ),
            None,
        ))
    }

    async fn create_temp_file(
        &self,
        options: Option<CreateTempFileOptions>,
        context: &Context,
    ) -> Result<String, FileError> {
        let directory = self.create_temp_dir(Some("tmp-"), context).await?;
        let options = options.unwrap_or_default();
        for _ in 0..8 {
            let path = Path::new(&directory).join(format!(
                "{}{}{}",
                options.prefix.as_deref().unwrap_or_default(),
                random_token(),
                options.suffix.as_deref().unwrap_or_default()
            ));
            let mut open = tokio::fs::OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            open.mode(0o600);
            match open.open(&path).await {
                Ok(_) => return Ok(path.to_string_lossy().into_owned()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(to_file_error(&error, Some(&path.to_string_lossy())));
                }
            }
        }
        Err(to_file_error(
            &std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a unique temp file",
            ),
            None,
        ))
    }

    async fn cleanup(&self, _context: &Context) {
        self.kill_active_children();
    }
}

#[async_trait]
impl Shell for NodeExecutionEnv {
    async fn exec(
        &self,
        command: ShellCommand,
        options: Option<ShellExecOptions<'_>>,
        context: &Context,
    ) -> Result<ShellExecResult, ExecutionError> {
        self.exec_inner(command, options, context).await
    }

    async fn cleanup(&self, _context: &Context) {
        self.kill_active_children();
    }
}

/// Mode forced by configuration (default: native unless the host requires
/// polling).
pub fn default_watch_mode() -> NodeWatchMode {
    if cfg!(windows) {
        NodeWatchMode::Polling
    } else {
        NodeWatchMode::Native
    }
}

// ---------------------------------------------------------------------------
// list_files
// ---------------------------------------------------------------------------

const DEFAULT_LIST_MAX_ENTRIES: usize = 50_000;
const DEFAULT_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Upstream's `MAX_PAYLOAD` (`16 MiB` minus the `64 KiB` frame reserve).
const MAX_LIST_MAX_BYTES: usize = 16 * 1024 * 1024 - 64 * 1024;
const DEFAULT_LIST_TIMEOUT_MS: u64 = 10_000;

/// The ignore matchers that apply to one path, shallowest first. Replaying
/// them in reverse makes a deeper `.gitignore` override a higher one.
#[derive(Debug, Clone, Default)]
struct IgnoreChain(Arc<Vec<Gitignore>>);

impl IgnoreChain {
    fn push(&self, matcher: Gitignore) -> Self {
        let mut matchers = (*self.0).clone();
        matchers.push(matcher);
        Self(Arc::new(matchers))
    }

    fn is_ignored(&self, path: &Path, kind: FileKind) -> bool {
        let is_dir = kind == FileKind::Directory;
        for matcher in self.0.iter().rev() {
            if !path.starts_with(matcher.path()) {
                continue;
            }
            match matcher.matched(path, is_dir) {
                Match::Ignore(_) => return true,
                Match::Whitelist(_) => return false,
                Match::None => {}
            }
        }
        false
    }
}

fn find_worktree_root(start: &std::path::Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// Build one gitignore matcher from `file`, rooted at the directory whose
/// patterns it contains. Invalid patterns are skipped like Git's own parser.
async fn load_gitignore(root: &Path, file: &Path) -> Option<Gitignore> {
    // Git's ignore files are byte-oriented. Decode lossily so one invalid
    // line cannot discard every rule in the file.
    let bytes = tokio::fs::read(file).await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut builder = GitignoreBuilder::new(root);
    for (index, line) in text.lines().enumerate() {
        let line = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        let _ = builder.add_line(Some(file.to_path_buf()), line);
    }
    builder.build().ok().filter(|matcher| !matcher.is_empty())
}

/// The `info/exclude` file of the repository at `root`, including a linked
/// worktree or submodule whose `.git` is a file. The file lives in the common
/// git directory when `commondir` names one.
async fn git_exclude_file(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let metadata = tokio::fs::metadata(&dot_git).await.ok()?;
    let git_dir = if metadata.is_dir() {
        dot_git
    } else {
        let text = tokio::fs::read_to_string(&dot_git).await.ok()?;
        let path = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        let path = Path::new(path);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        }
    };
    let common = match tokio::fs::read_to_string(git_dir.join("commondir")).await {
        Ok(text) => {
            let path = Path::new(text.trim());
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                git_dir.join(path)
            }
        }
        Err(_) => git_dir,
    };
    Some(common.join("info").join("exclude"))
}

/// A dot file, and on Windows a file with the hidden attribute (`ignore`'s
/// `WalkBuilder::hidden(false)` semantics, which the option documents).
fn is_hidden_entry(name: &str, metadata: &std::fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    let _ = metadata;
    false
}

async fn initial_ignore_chain(root: &Path, listed: &Path) -> IgnoreChain {
    let mut chain = IgnoreChain::default();
    // Git precedence: global excludes, then `$GIT_DIR/info/exclude`, then the
    // root `.gitignore`, then each deeper `.gitignore` as it is entered.
    if let Some(global) = ignore::gitignore::gitconfig_excludes_path() {
        // A relative `core.excludesFile` resolves against the listed directory,
        // as Git is run there (upstream `WalkBuilder::current_dir(root_path)`).
        let global = if global.is_relative() {
            listed.join(global)
        } else {
            global
        };
        if let Some(matcher) = load_gitignore(root, &global).await {
            chain = chain.push(matcher);
        }
    }
    if let Some(exclude) = git_exclude_file(root).await
        && let Some(matcher) = load_gitignore(root, &exclude).await
    {
        chain = chain.push(matcher);
    }
    if let Some(matcher) = load_gitignore(root, &root.join(".gitignore")).await {
        chain = chain.push(matcher);
    }
    let relative = listed
        .strip_prefix(root)
        .unwrap_or(std::path::Path::new(""));
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if let Some(matcher) = load_gitignore(&current, &current.join(".gitignore")).await {
            chain = chain.push(matcher);
        }
    }
    chain
}

#[derive(Clone)]
struct Pending {
    path: PathBuf,
    relative: String,
    kind: FileKind,
    matchers: IgnoreChain,
}

struct ListScan<'a> {
    git: bool,
    show_hidden: bool,
    exclude: &'a [String],
    started: Instant,
    timeout: Duration,
    context: &'a Context,
}

struct Children {
    items: Vec<Pending>,
    truncated: bool,
    timed_out: bool,
}

fn scan_expired(scan: &ListScan<'_>) -> bool {
    scan.started.elapsed() > scan.timeout
}

fn scan_aborted(scan: &ListScan<'_>) -> Result<(), FileError> {
    if scan
        .context
        .abort_signal()
        .is_some_and(|signal| signal.is_cancelled())
    {
        return Err(FileError::new(
            crate::errors::FileErrorCode::Aborted,
            "File listing was aborted",
        ));
    }
    Ok(())
}

async fn read_children(
    scan: &ListScan<'_>,
    parent: &Pending,
    limit: usize,
) -> Result<Children, FileError> {
    let mut reader = match tokio::fs::read_dir(&parent.path).await {
        Ok(reader) => reader,
        Err(_) => {
            return Ok(Children {
                items: Vec::new(),
                truncated: false,
                timed_out: false,
            });
        }
    };
    let mut candidates: BTreeMap<String, Pending> = BTreeMap::new();
    let mut truncated = false;
    let mut timed_out = false;
    loop {
        if scan_expired(scan) {
            timed_out = true;
            break;
        }
        scan_aborted(scan)?;
        let entry = match reader.next_entry().await {
            Ok(Some(entry)) => entry,
            Ok(None) => break,
            Err(_) => break,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || scan.exclude.iter().any(|excluded| excluded == &name) {
            continue;
        }
        let path = entry.path();
        let relative = if parent.relative.is_empty() {
            name.clone()
        } else {
            format!("{}/{name}", parent.relative)
        };
        if candidates.len() >= limit
            && candidates
                .last_key_value()
                .is_some_and(|(last, _)| name.as_str() >= last.as_str())
        {
            continue;
        }
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !scan.show_hidden && is_hidden_entry(&name, &metadata) {
            continue;
        }
        let kind = if metadata.file_type().is_symlink() {
            FileKind::Symlink
        } else if metadata.is_dir() {
            FileKind::Directory
        } else if metadata.is_file() {
            FileKind::File
        } else {
            continue;
        };
        if scan.git && parent.matchers.is_ignored(&path, kind) {
            continue;
        }
        candidates.insert(
            name,
            Pending {
                path,
                relative,
                kind,
                matchers: parent.matchers.clone(),
            },
        );
        if candidates.len() > limit {
            candidates.pop_last();
            truncated = true;
        }
    }
    Ok(Children {
        items: candidates.into_values().collect(),
        truncated,
        timed_out,
    })
}

async fn list_files_in(
    root: &std::path::Path,
    options: ListFilesOptions,
    context: &Context,
) -> Result<FileListing, FileError> {
    let max_entries = options.max_entries.unwrap_or(DEFAULT_LIST_MAX_ENTRIES);
    let max_bytes = options
        .max_bytes
        .unwrap_or(DEFAULT_LIST_MAX_BYTES)
        .min(MAX_LIST_MAX_BYTES);
    let timeout =
        std::time::Duration::from_millis(options.timeout_ms.unwrap_or(DEFAULT_LIST_TIMEOUT_MS));
    let started = std::time::Instant::now();
    let show_hidden = options.hidden.unwrap_or(true);
    let use_gitignore = options.gitignore.unwrap_or(true);
    let worktree = if use_gitignore {
        find_worktree_root(root)
    } else {
        None
    };
    let matchers = match &worktree {
        Some(worktree) => initial_ignore_chain(worktree, root).await,
        None => IgnoreChain::default(),
    };
    let scan = ListScan {
        git: worktree.is_some(),
        show_hidden,
        exclude: &options.exclude,
        started,
        timeout,
        context,
    };
    let parent = Pending {
        path: root.to_path_buf(),
        relative: String::new(),
        kind: FileKind::Directory,
        matchers,
    };
    let children = read_children(&scan, &parent, max_entries.saturating_add(1)).await?;
    let mut pending: Vec<Pending> = children.items.into_iter().rev().collect();
    let mut entries: Vec<FileListEntry> = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = children.truncated || children.timed_out;
    if children.timed_out {
        return Ok(FileListing { entries, truncated });
    }
    while let Some(node) = pending.pop() {
        if scan_expired(&scan) {
            truncated = true;
            break;
        }
        scan_aborted(&scan)?;
        if entries.len() >= max_entries || bytes + node.relative.len() + 2 > max_bytes {
            truncated = true;
            break;
        }
        bytes += node.relative.len() + 2;
        entries.push(FileListEntry {
            path: node.relative.clone(),
            kind: node.kind,
        });
        if node.kind != FileKind::Directory {
            continue;
        }
        let mut parent = node;
        if scan.git
            && let Some(matcher) =
                load_gitignore(&parent.path, &parent.path.join(".gitignore")).await
        {
            parent.matchers = parent.matchers.push(matcher);
        }
        let remaining = max_entries.saturating_sub(entries.len());
        let children = read_children(&scan, &parent, remaining.saturating_add(1)).await?;
        pending.extend(children.items.into_iter().rev());
        let capacity = remaining.saturating_add(1);
        if pending.len() > capacity {
            let excess = pending.len() - capacity;
            pending.drain(..excess);
            truncated = true;
        }
        truncated |= children.truncated;
        if children.timed_out {
            truncated = true;
            break;
        }
    }
    Ok(FileListing { entries, truncated })
}

/// The armed `list_dir` race hook: the entry path and its one-shot callback.
type ListDirRace = (String, Option<Box<dyn FnOnce() + Send>>);

/// One-shot `list_dir` race hook (see [`NodeExecutionEnv::arm_list_dir_race`]).
static LIST_DIR_RACE: Mutex<Option<ListDirRace>> = Mutex::new(None);

fn run_list_dir_race_hook(path: &str) {
    let mut hook = match LIST_DIR_RACE.lock() {
        Ok(hook) => hook,
        Err(_) => return,
    };
    if hook.as_ref().is_some_and(|(armed, _)| armed == path)
        && let Some((_, Some(before_lstat))) = hook.take()
    {
        before_lstat();
    }
}

#[cfg(test)]
mod text_line_reader_tests {
    use super::*;
    use crate::chord::context::BACKGROUND_CONTEXT;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rpi-durable-line-reader-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Upstream #12451 (closes #12224, `NodeTextLineReader`): a line longer
    /// than one read is searched only in the text each read adds, so the
    /// bytes examined stay within twice the file instead of the pending line
    /// times the reads.
    #[tokio::test]
    async fn a_long_line_is_searched_once_per_read() {
        let dir = unique_dir();
        let payload = "x".repeat(1024 * 1024 + 7);
        let text = format!("short\n{payload}\nlast");
        std::fs::write(dir.join("lines.txt"), &text).expect("write");
        let env = NodeExecutionEnv::new(NodeExecutionEnvOptions {
            cwd: Some(dir.to_string_lossy().into_owned()),
            ..NodeExecutionEnvOptions::default()
        });
        let _ = take_line_search_bytes();
        let lines = env
            .read_text_lines("lines.txt", None, &BACKGROUND_CONTEXT)
            .await
            .expect("read lines");
        assert_eq!(lines, vec!["short".to_owned(), payload, "last".to_owned()]);
        let searched = take_line_search_bytes();
        std::fs::remove_dir_all(&dir).ok();
        assert!(
            searched <= 2 * text.len() as u64,
            "searched {searched} bytes for a {}-byte file",
            text.len()
        );
    }

    /// The reader stays usable across calls and reports the unterminated last
    /// line (`terminated: false`) before `None`.
    #[tokio::test]
    async fn reads_lines_across_calls_and_flags_the_last_one() {
        let dir = unique_dir();
        std::fs::write(dir.join("lines.txt"), "a\nbb\nccc").expect("write");
        let env = NodeExecutionEnv::new(NodeExecutionEnvOptions {
            cwd: Some(dir.to_string_lossy().into_owned()),
            ..NodeExecutionEnvOptions::default()
        });
        let reader = env
            .open_text_line_reader("lines.txt", &BACKGROUND_CONTEXT)
            .await
            .expect("open");
        let first = reader
            .read_line(&BACKGROUND_CONTEXT)
            .await
            .expect("first")
            .expect("first line");
        assert_eq!((first.text.as_str(), first.terminated), ("a", true));
        let second = reader
            .read_line(&BACKGROUND_CONTEXT)
            .await
            .expect("second")
            .expect("second line");
        assert_eq!((second.text.as_str(), second.terminated), ("bb", true));
        let third = reader
            .read_line(&BACKGROUND_CONTEXT)
            .await
            .expect("third")
            .expect("third line");
        assert_eq!((third.text.as_str(), third.terminated), ("ccc", false));
        assert!(
            reader
                .read_line(&BACKGROUND_CONTEXT)
                .await
                .expect("end")
                .is_none()
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod legacy_wsl_tests {
    use super::git_bash_from_git_shell_path;

    /// #12408 (`findGitBashOfGitOnPath`, node.ts:205-213 @ fb0fe823): Git's
    /// report maps to the `<root>\bin\bash.exe` launcher; anything else is
    /// not a Git for Windows shell.
    #[test]
    fn git_bash_from_git_shell_path_maps_to_the_launcher() {
        assert_eq!(
            git_bash_from_git_shell_path("D:\\Tools\\Git\\usr\\bin\\sh.exe\n").as_deref(),
            Some("D:\\Tools\\Git\\bin\\bash.exe")
        );
        assert_eq!(
            git_bash_from_git_shell_path("C:/Git/usr/bin/sh.exe").as_deref(),
            Some("C:\\Git\\bin\\bash.exe")
        );
        assert_eq!(git_bash_from_git_shell_path("/usr/bin/bash.exe"), None);
    }
    use super::is_legacy_wsl_bash_path_with_root;

    #[test]
    fn system_root_recognizes_system32_and_sysnative() {
        assert!(is_legacy_wsl_bash_path_with_root(
            "D:\\Windows\\System32\\bash.exe",
            Some("D:\\Windows")
        ));
        assert!(is_legacy_wsl_bash_path_with_root(
            "d:/windows/Sysnative/bash.exe",
            Some("D:\\Windows\\")
        ));
    }

    #[test]
    fn system_root_rejects_another_root_and_requires_bash() {
        assert!(!is_legacy_wsl_bash_path_with_root(
            "C:\\Windows\\System32\\bash.exe",
            Some("D:\\Windows")
        ));
        assert!(!is_legacy_wsl_bash_path_with_root(
            "D:\\Windows\\System32\\wsl.exe",
            Some("D:\\Windows")
        ));
    }

    #[test]
    fn legacy_launcher_uses_stdin_with_dash_s() {
        let config =
            super::shell_config_with_root("C:\\Windows\\System32\\bash.exe", Some("C:\\Windows"));
        assert_eq!(config.args, vec!["-s".to_string()]);
        assert!(matches!(
            config.command_transport,
            super::CommandTransport::Stdin
        ));
        let config = super::shell_config_with_root("C:\\Program Files\\Git\\bin\\bash.exe", None);
        assert_eq!(config.args, vec!["-c".to_string()]);
        assert!(matches!(
            config.command_transport,
            super::CommandTransport::Argv
        ));
    }

    #[test]
    fn a_relative_system_root_is_ignored() {
        assert!(!super::is_legacy_wsl_bash_path_with_root(
            "C:\\Windows\\System32\\bash.exe",
            Some("Windows")
        ));
    }

    #[test]
    fn unset_system_root_falls_back_to_the_conventional_directory() {
        assert!(is_legacy_wsl_bash_path_with_root(
            "C:\\WINDOWS\\system32\\BASH.EXE",
            None
        ));
        assert!(!is_legacy_wsl_bash_path_with_root(
            "C:\\Windows\\System32\\extra\\bash.exe",
            None
        ));
        assert!(!is_legacy_wsl_bash_path_with_root(
            "\\server\\share\\windows\\system32\\bash.exe",
            None
        ));
    }
}

#[cfg(test)]
mod v111_06_shell_tests {
    use super::*;
    use crate::chord::context::BACKGROUND_CONTEXT;

    #[test]
    fn is_windows_bash_path_matches_git_bash_msys_and_cygwin_but_not_wsl_aliases() {
        assert!(is_windows_bash_path(r"C:\Program Files\Git\bin\bash.exe"));
        assert!(is_windows_bash_path("C:/Program Files/Git/usr/bin/bash"));
        assert!(is_windows_bash_path(r"C:\msys64\usr\bin\bash.exe"));
        assert!(!is_windows_bash_path(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe"
        ));
        assert!(!is_windows_bash_path(r"C:\Program Files\Git\bin\sh.exe"));
        assert!(!is_windows_bash_path(
            r"C:\Program Files\Git\bin\bash.exe.bak"
        ));
    }

    #[test]
    fn windows_git_bash_selects_the_env_transport_and_keeps_other_transports() {
        let git_bash =
            shell_config_with_root_platform(r"C:\Program Files\Git\bin\bash.exe", None, true);
        assert_eq!(git_bash.command_transport, CommandTransport::Env);
        assert_eq!(git_bash.args.len(), 2);
        assert_eq!(git_bash.args[0], "-c");
        assert_eq!(git_bash.args[1], WINDOWS_ENV_COMMAND_RUNNER);
        assert_eq!(SHELL_COMMAND_ENV_VAR, "RPI_BASH_COMMAND");
        assert_eq!(
            WINDOWS_ENV_COMMAND_RUNNER,
            ": \"${RPI_BASH_COMMAND?rpi: the command was not passed in RPI_BASH_COMMAND}\"; eval -- \"unset RPI_BASH_COMMAND; $RPI_BASH_COMMAND\""
        );

        let unix_style =
            shell_config_with_root_platform(r"C:\Program Files\Git\bin\bash.exe", None, false);
        assert_eq!(unix_style.command_transport, CommandTransport::Argv);

        let legacy = shell_config_with_root_platform(
            r"C:\Windows\System32\bash.exe",
            Some(r"C:\Windows"),
            true,
        );
        assert_eq!(legacy.command_transport, CommandTransport::Stdin);
        assert_eq!(legacy.args, vec!["-s".to_string()]);

        let windows_apps = shell_config_with_root_platform(
            r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
            None,
            true,
        );
        assert_eq!(windows_apps.command_transport, CommandTransport::Argv);
        assert_eq!(windows_apps.args, vec!["-c".to_string()]);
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

    #[cfg(unix)]
    #[test]
    fn env_runner_preserves_commands_and_isolates_the_variable() {
        let output = run_env_runner(Some("printf 'a\\nb\\n'"));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "a\nb\n");

        let payload = "x".repeat(12_000);
        let output = run_env_runner(Some(&format!("printf '%s' '{payload}'")));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).len(), 12_000);

        let output = run_env_runner(None);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("RPI_BASH_COMMAND"), "{stderr}");

        let output = run_env_runner(Some("-e"));
        assert!(!output.status.success(), "eval -- protects leading -");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("-e"), "{stderr}");

        let output = run_env_runner(Some("echo $LINENO\necho $LINENO"));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "1\n2\n");

        let output = run_env_runner(Some(
            "sh -c 'if [ \"${RPI_BASH_COMMAND+x}\" = x ]; then echo inherited; else echo isolated; fi'",
        ));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "isolated\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_execution_env_uses_the_env_transport_for_windows_bash() {
        let mut env = NodeExecutionEnv::new(NodeExecutionEnvOptions {
            cwd: Some("/tmp".to_string()),
            shell_path: Some("/bin/bash".to_string()),
            ..Default::default()
        });
        env.windows_shell = true;
        let captured = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&captured);
        let on_output: crate::env::types::ShellOutputCallback<'_> =
            Arc::new(move |text, _context, _info| {
                if let Ok(mut output) = sink.lock() {
                    output.push_str(text);
                }
            });
        let result = env
            .exec(
                ShellCommand::Shell("printf 'ok\\n'; echo $LINENO".to_string()),
                Some(ShellExecOptions {
                    on_output: Some(on_output),
                    ..Default::default()
                }),
                &BACKGROUND_CONTEXT,
            )
            .await
            .expect("exec through env transport");
        assert_eq!(result.exit_code, 0);
        assert_eq!(
            captured.lock().expect("output").as_str(),
            "ok\n1\n",
            "the env runner preserves the command and its $LINENO"
        );
        // The runner receives the command through RPI_BASH_COMMAND; the
        // command itself cannot see the variable and `$LINENO` matches bash -c.
        let output = run_env_runner(Some("printf 'ok\\n'; echo $LINENO"));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n1\n");

        let missing = run_env_runner(None);
        assert!(!missing.status.success());
        assert!(String::from_utf8_lossy(&missing.stderr).contains("RPI_BASH_COMMAND"));

        let dash = run_env_runner(Some("-e"));
        assert!(!dash.status.success());
        assert!(String::from_utf8_lossy(&dash.stderr).contains("-e"));

        let isolated = run_env_runner(Some(
            "sh -c 'if [ \"${RPI_BASH_COMMAND+x}\" = x ]; then echo inherited; else echo isolated; fi'",
        ));
        assert_eq!(String::from_utf8_lossy(&isolated.stdout), "isolated\n");
    }
}
