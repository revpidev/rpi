//! Cross-writer settings-file coordination (ADR-0040 / V18-02 R3.1.3–R3.1.4):
//! the one implementation of the A+B lock protocol, the lease and the
//! atomic replace that the host coordinator (`crates/rpi/src/core/
//! settings_write.rs`), the subagents settings lease (`rpi-ext-subagents/
//! src/settings_lease.rs`) and the statusline editor (`rpi-ext-statusline/
//! src/settings_write.rs`) share.
//!
//! Until rc.5 the protocol existed as three copies. KI-24 showed what that
//! costs twice: the extension copies missed the host's retired-handle fix,
//! then carried a Windows identity check that contradicted the host's; and
//! the statusline copy resolved the lease owner's hostname from
//! `/etc/hostname` only, so it disagreed with the other two wherever the
//! kernel hostname differs (KI-27). A protocol between separately
//! distributed writers needs one implementation; the three entry points
//! keep only their orchestration and error surfaces.
//!
//! Every first-party settings writer takes the same two locks in a fixed
//! order before reading and writing:
//!
//! 1. **A — legacy host `fs2` file lock** on the physical settings file. Old
//!    host paths still only take this lock, so new writers must hold it for
//!    compatibility.
//! 2. **B — `<target>.write-lock` sidecar lease** (the subagents/TE48
//!    protocol: a directory with `owner.json`, dead-owner takeover, bounded
//!    wait). This is the authoritative lock between new writers.
//!
//! A → B is never reversed. Inside the locks the file is re-read, the
//! caller mutates only its own subtree, and the replacement is written to a
//! same-directory temp file, flushed, given the original Unix mode, and
//! renamed ([`atomic_replace`]). The original trailing-newline state is
//! preserved ([`preserve_trailing_newline`]). On Windows the legacy file
//! handle is closed before the replacement (the design's "close all
//! handles"); B stays held.
//!
//! Two platform rules shape the Windows paths. (1) A `LockFileEx` range is
//! mandatory for every *other* handle, including handles of the locking
//! process itself ("If the locking process opens the file a second time, it
//! cannot access the specified region through this second handle"), so the
//! re-read under A goes through the handle that owns the lock
//! ([`read_locked`]); a path read would fail with `ERROR_LOCK_VIOLATION`
//! (33) on every write. (2) A directory cannot be renamed while it contains
//! an open handle, so a dead lease is retired by closing the dead owner's
//! `lease.lock` handle first and re-verifying the token before the rename
//! (`lease::retire_lease`).
//!
//! A lock on the physical file guards the file its handle names, and the
//! replace renames a new file over the path: a handle opened before another
//! writer's replace must not be used after that replace (KI-24). Every new
//! writer therefore checks, once A is granted, that its handle still names
//! the path and reopens otherwise (`handle_names_path`); the one window that
//! remains is an old (A-only) writer that opened the file before a new
//! writer's replace — its lock then names the retired file and does not
//! serialize it against the next new writer (ADR-0040 decision 7, documented
//! limit).

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fs2::FileExt;

mod lease;
mod owner;

pub use lease::LeaseGuard;
#[cfg(not(windows))]
use lease::acquire_lease;
#[cfg(windows)]
use lease::try_acquire_lease_by;
pub use owner::hostname;

/// Attempts and spacing of lock A (`fs2` reports a held lock as `WouldBlock`
/// on Unix and as `ERROR_LOCK_VIOLATION` on Windows; both are retried).
pub const LOCK_MAX_ATTEMPTS: u32 = 10;
pub const LOCK_RETRY_DELAY: Duration = Duration::from_millis(20);
/// Bounded wait for lock B and the retry spacing while another owner holds
/// it (upstream `withFileLease` default 200 ms / 10 ms).
pub const LEASE_WAIT: Duration = Duration::from_millis(200);
pub const LEASE_RETRY: Duration = Duration::from_millis(10);
/// The OS-locked file inside the lease directory.
pub const LEASE_LOCK_FILE: &str = "lease.lock";

/// Failure classes of the protocol; every writer maps them onto its own
/// error type. The `Display` texts are the ones the host coordinator has
/// reported since V18-02 (the subagents and statusline writers reword two
/// of them for their own surfaces).
#[derive(Debug)]
pub enum LockError {
    /// Filesystem failure.
    Io(io::Error),
    /// Lock A was held by another process through all attempts.
    HostLockTimeout { path: PathBuf, detail: io::Error },
    /// Lock B was held by another owner until the deadline.
    LeaseTimeout { target: PathBuf },
    /// Lock A for a file this writer was about to create: the file appeared
    /// between the open and the lock (another writer created it). The
    /// caller reloads through the existing-file path instead of writing
    /// through a handle that may name a retired file.
    Appeared(PathBuf),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Io(error) => write!(f, "{error}"),
            LockError::HostLockTimeout { path, detail } => write!(
                f,
                "Failed to acquire settings lock for {}: {detail}",
                path.display()
            ),
            LockError::LeaseTimeout { target } => write!(
                f,
                "Timed out waiting for another process to finish updating {}. If no other rpi process is running, delete {}.write-lock.",
                target.display(),
                target.display()
            ),
            LockError::Appeared(path) => write!(
                f,
                "Settings file {} appeared while preparing the write; reload and retry.",
                path.display()
            ),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LockError::Io(error) | LockError::HostLockTimeout { detail: error, .. } => Some(error),
            LockError::LeaseTimeout { .. } | LockError::Appeared(_) => None,
        }
    }
}

impl From<io::Error> for LockError {
    fn from(error: io::Error) -> Self {
        LockError::Io(error)
    }
}

/// Whether a failed lock attempt means "another process holds the lock":
/// `WouldBlock` on Unix, `ERROR_LOCK_VIOLATION` (33) from `LockFileEx` on
/// Windows.
pub fn is_lock_contended(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(33)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Physical settings path (following file and directory symlinks, including
/// a dangling file link). Missing targets are allowed when the physical
/// parent exists or is missing (a missing parent is created later, on the
/// write path).
pub fn resolve_write_target(file_path: &Path) -> io::Result<PathBuf> {
    let mut target = file_path.to_path_buf();
    loop {
        match std::fs::canonicalize(&target) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let text = target.to_string_lossy();
        if text.ends_with('/') || text.ends_with(std::path::MAIN_SEPARATOR) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} names a directory, not a settings file",
                    target.display()
                ),
            ));
        }
        let Some(file_name) = target.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} has no file name", target.display()),
            ));
        };
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty());
        let physical_parent = match parent {
            Some(parent) => match std::fs::canonicalize(parent) {
                Ok(parent) => parent,
                // A missing parent is created later, on the write path.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(target);
                }
                Err(error) => return Err(error),
            },
            None => std::env::current_dir()?,
        };
        let unresolved = physical_parent.join(file_name);
        match std::fs::read_link(&unresolved) {
            Ok(link) => {
                target = if link.is_absolute() {
                    link
                } else {
                    physical_parent.join(link)
                };
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(unresolved);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Bytes of a file held under lock A, read through the handle that owns the
/// lock (the only handle Windows lets read a locked range; see the module
/// notes). The content is returned as written; a BOM is the caller's
/// concern (the host coordinator strips it, the subagents writer parses
/// around it).
pub fn read_locked(file: &std::fs::File) -> io::Result<String> {
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    reader.read_to_string(&mut text)?;
    Ok(text)
}

/// Whether the open handle `file` still names the file at `path`. The
/// atomic replace renames a new file over the path (a new inode on Unix), so
/// a lock taken on a handle opened before that rename guards the retired
/// file: a read through it would see the old content and the write that
/// follows would drop the other writer's keys (KI-24 — measured as a 0.5%
/// lost-update rate of three concurrent writers). Unix compares the device
/// and inode of the handle and of the path; Windows compares the volume
/// serial and file index (std handles are opened share-all there, so a
/// replace can move a new file under an open handle too).
pub fn handle_names_path(file: &std::fs::File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::symlink_metadata(path)) {
            (Ok(handle), Ok(current)) => {
                handle.dev() == current.dev() && handle.ino() == current.ino()
            }
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        file_identity(file)
            .zip(file_identity_path(path))
            .is_some_and(|(handle, current)| {
                handle.volume == current.volume && handle.index == current.index
            })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, path);
        true
    }
}

/// The Windows identity of an open handle: volume serial and file index.
#[cfg(windows)]
fn file_identity(file: &std::fs::File) -> Option<WindowsFileIdentity> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let handle = std::os::windows::io::AsRawHandle::as_raw_handle(file);
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: `handle` is a live file handle owned by `file`; the output
    // struct is passed by pointer and fully written on success.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return None;
    }
    Some(WindowsFileIdentity {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

#[cfg(windows)]
struct WindowsFileIdentity {
    volume: u32,
    index: u64,
}

/// [`file_identity`] of the file currently at `path` (opened read-only,
/// share-all like every std handle).
#[cfg(windows)]
fn file_identity_path(path: &Path) -> Option<WindowsFileIdentity> {
    file_identity(&std::fs::File::open(path).ok()?)
}

/// Take lock A on an existing (or to be created) settings file: open with
/// `create(true)`, retry the exclusive lock while contended, and reopen at
/// once when the granted lock names a retired file (KI-24).
pub fn acquire_host_lock(path: &Path) -> Result<std::fs::File, LockError> {
    acquire_host_lock_with(path, &|| {})
}

/// [`acquire_host_lock`] with a hook between the open and the lock attempt
/// (tests inject another writer's replace there, KI-24).
pub fn acquire_host_lock_with(
    path: &Path,
    before_lock: &dyn Fn(),
) -> Result<std::fs::File, LockError> {
    for attempt in 1..=LOCK_MAX_ATTEMPTS {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        before_lock();
        match file.try_lock_exclusive() {
            // A lock on a handle that no longer names the path guards a
            // retired file: drop it and reopen (KI-24).
            Ok(()) if !handle_names_path(&file, path) => {}
            Ok(()) => return Ok(file),
            Err(error) if is_lock_contended(&error) => {
                if attempt == LOCK_MAX_ATTEMPTS {
                    return Err(LockError::HostLockTimeout {
                        path: path.to_path_buf(),
                        detail: error,
                    });
                }
                std::thread::sleep(LOCK_RETRY_DELAY);
            }
            Err(error) => return Err(LockError::Io(error)),
        }
    }
    Err(LockError::HostLockTimeout {
        path: path.to_path_buf(),
        detail: io::Error::new(io::ErrorKind::WouldBlock, "lock held"),
    })
}

/// Take lock A on a file we are about to create. `create_new` distinguishes
/// "we created it" from "another writer won the race"; the latter is
/// [`LockError::Appeared`] rather than an overwrite of unseen content.
/// `before_lock` runs between the open and the lock attempt (tests inject
/// the other writer's full cycle there).
pub fn acquire_host_lock_new_with(
    path: &Path,
    before_lock: &dyn Fn(),
) -> Result<std::fs::File, LockError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                LockError::Appeared(path.to_path_buf())
            } else {
                LockError::Io(error)
            }
        })?;
    before_lock();
    for attempt in 1..=LOCK_MAX_ATTEMPTS {
        match file.try_lock_exclusive() {
            // Another writer replaced the file we created between the open
            // and the lock: our handle names a retired file. Report the
            // conflict so the caller reloads through the existing-file path.
            Ok(()) if !handle_names_path(&file, path) => {
                return Err(LockError::Appeared(path.to_path_buf()));
            }
            Ok(()) => return Ok(file),
            Err(error) if is_lock_contended(&error) => {
                if attempt == LOCK_MAX_ATTEMPTS {
                    return Err(LockError::HostLockTimeout {
                        path: path.to_path_buf(),
                        detail: error,
                    });
                }
                std::thread::sleep(LOCK_RETRY_DELAY);
            }
            Err(error) => return Err(LockError::Io(error)),
        }
    }
    Err(LockError::HostLockTimeout {
        path: path.to_path_buf(),
        detail: io::Error::new(io::ErrorKind::WouldBlock, "lock held"),
    })
}

/// Take lock A and lock B in the protocol order on an existing settings
/// file and hand both to the caller (A first: drop order matters on Windows,
/// see below). The caller reads through the A handle, writes, then drops B.
///
/// On unix A is held while B is waited for: A covers the atomic replace
/// (rename with the lock held), so a writer that holds A always reads the
/// file it will replace. On Windows the replace needs A closed first, so A
/// does not cover another writer's replace: a writer that held A while
/// waiting for B could be granted B after that replace and read the
/// retired file through its stale handle — the lost update of KI-24's
/// shape, found by the Windows test run of rc.5 (47745165824). The Windows
/// form therefore never holds A while waiting: each attempt takes A, tries
/// B without waiting and releases A before sleeping; and a writer that
/// gets both re-checks that its A handle still names the path (the replace
/// of the previous B holder can land inside the attempt), retrying the
/// whole take-over otherwise. Once both are held with a current handle no
/// new writer can replace the file (it needs B) and no legacy writer can
/// (it needs A). The bounded wait covers the whole take-over on Windows: a
/// lease that is reclaimed right at the deadline is reported as
/// [`LockError::LeaseTimeout`] rather than granted, and the caller retries.
pub fn lock_a_then_b(target: &Path) -> Result<(std::fs::File, LeaseGuard), LockError> {
    lock_both(target, &|| acquire_host_lock(target))
}

/// [`lock_a_then_b`] for a first write: lock A is taken with `create_new`
/// ([`acquire_host_lock_new_with`]), so a file another writer created first
/// is [`LockError::Appeared`] and the caller reloads through the
/// existing-file path. After the first round the file this call created
/// exists, so the later rounds of the Windows wait lock it like any
/// existing file instead of reporting their own file as "appeared".
pub fn lock_new_a_then_b_with(
    target: &Path,
    before_lock: &dyn Fn(),
) -> Result<(std::fs::File, LeaseGuard), LockError> {
    let first = std::cell::Cell::new(true);
    lock_both(target, &|| {
        if first.replace(false) {
            acquire_host_lock_new_with(target, before_lock)
        } else {
            acquire_host_lock_with(target, &|| {})
        }
    })
}

fn lock_both(
    target: &Path,
    acquire_a: &dyn Fn() -> Result<std::fs::File, LockError>,
) -> Result<(std::fs::File, LeaseGuard), LockError> {
    #[cfg(not(windows))]
    {
        let host_lock = acquire_a()?;
        let lease = acquire_lease(target)?;
        Ok((host_lock, lease))
    }
    #[cfg(windows)]
    {
        let deadline = std::time::Instant::now() + LEASE_WAIT;
        loop {
            let host_lock = acquire_a()?;
            if let Some(lease) = try_acquire_lease_by(target, deadline)? {
                if handle_names_path(&host_lock, target) {
                    return Ok((host_lock, lease));
                }
                // The previous holder's replace landed inside this attempt:
                // start over with a handle that names the current file.
                drop(lease);
            }
            drop(host_lock);
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(LockError::LeaseTimeout {
                    target: target.to_path_buf(),
                });
            }
            std::thread::sleep(remaining.min(LEASE_RETRY));
        }
    }
}

/// Keep the document's trailing-newline state across a rewrite: a file that
/// ended with one still does, one that did not still does not.
pub fn preserve_trailing_newline(current: Option<&str>, next: &str) -> String {
    let had_newline = current.is_some_and(|text| text.ends_with('\n'));
    let mut body = next.to_owned();
    if had_newline {
        if !body.ends_with('\n') {
            body.push('\n');
        }
    } else {
        while body.ends_with('\n') {
            body.pop();
        }
    }
    body
}

/// The Unix permission bits (`mode & 0o7777`) of the file at `path`, `None`
/// elsewhere or when the file is missing.
pub fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Replace the document at `target` atomically: same-directory temp file,
/// flushed, the original Unix mode (or the process default for a new file),
/// renamed over the target. A failed attempt leaves no temp file behind.
pub fn atomic_replace(target: &Path, body: &str, mode: Option<u32>) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = mode;
    let temp = target.with_file_name(format!(
        ".{}.{}.{}.tmp",
        target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "settings.json".to_owned()),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| -> io::Result<()> {
        {
            use io::Write;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(mode.unwrap_or(0o666));
            }
            let mut file = options.open(&temp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(mode))?;
        }
        std::fs::rename(&temp, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-settings-lock-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn windows_lock_violation_counts_as_contention() {
        assert!(is_lock_contended(&io::Error::from(
            io::ErrorKind::WouldBlock
        )));
        #[cfg(windows)]
        assert!(is_lock_contended(&io::Error::from_raw_os_error(33)));
        #[cfg(not(windows))]
        assert!(!is_lock_contended(&io::Error::from_raw_os_error(33)));
        assert!(!is_lock_contended(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn error_texts_match_the_host_coordinator() {
        let path = PathBuf::from("/x/settings.json");
        let timeout = LockError::HostLockTimeout {
            path: path.clone(),
            detail: io::Error::new(io::ErrorKind::WouldBlock, "held"),
        };
        assert_eq!(
            timeout.to_string(),
            "Failed to acquire settings lock for /x/settings.json: held"
        );
        assert_eq!(
            LockError::LeaseTimeout {
                target: path.clone()
            }
            .to_string(),
            "Timed out waiting for another process to finish updating /x/settings.json. If no other rpi process is running, delete /x/settings.json.write-lock."
        );
        assert_eq!(
            LockError::Appeared(path).to_string(),
            "Settings file /x/settings.json appeared while preparing the write; reload and retry."
        );
    }

    #[cfg(unix)]
    #[test]
    fn trailing_newline_state_is_preserved_in_both_directions() {
        assert_eq!(preserve_trailing_newline(Some("{}\n"), "{}"), "{}\n");
        assert_eq!(preserve_trailing_newline(Some("{}"), "{}\n\n"), "{}");
        assert_eq!(preserve_trailing_newline(None, "{}\n"), "{}");
    }

    #[test]
    fn atomic_replace_leaves_no_temp_file_on_failure() {
        let dir = temp_dir("replace-failure");
        let target = dir.join("missing-parent").join("settings.json");
        // The parent does not exist, so creating the temp file fails.
        assert!(atomic_replace(&target, "{}", None).is_err());
        assert!(!target.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The re-read under A goes through the handle that owns the lock. The
    /// pre-fix path read (`read_to_string(path)`) is a second handle, which
    /// Windows denies with `ERROR_LOCK_VIOLATION` (33) while the first one
    /// holds the exclusive `LockFileEx` range — the "settings file is
    /// locked" failure of every write on Windows.
    #[test]
    fn read_locked_reads_through_the_handle_that_owns_lock_a() {
        let dir = temp_dir("read-locked");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"a\": 1\n}\n").expect("write");
        let host_lock = acquire_host_lock(&path).expect("A");
        #[cfg(windows)]
        {
            let error = std::fs::read_to_string(&path)
                .expect_err("a second handle cannot read the locked range");
            assert_eq!(error.raw_os_error(), Some(33), "{error}");
        }
        assert_eq!(
            read_locked(&host_lock).expect("read through the lock handle"),
            "{\n  \"a\": 1\n}\n"
        );
        let _ = FileExt::unlock(&host_lock);
        drop(host_lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-24: the atomic replace renames a new file over the path, so a
    /// lock taken on a handle opened before that rename guards the retired
    /// file. Such a lock is dropped and the path reopened: the read through
    /// the returned handle sees the other writer's content, not the old one.
    /// Unix only: whether Windows lets the hook's rename replace a file that
    /// this process holds open (std handles are opened share-all) is not
    /// established here; the retired-file window is closed on Windows by the
    /// same identity check either way.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_retired_file_is_dropped_and_the_path_reopened() {
        let dir = temp_dir("retired-file");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").expect("write");
        let replaced = std::cell::Cell::new(false);
        let before_lock = || {
            // Another writer completes a full cycle between our first open
            // and our lock attempt: its replace renames a new file over the
            // path. The reopened handle names that file, which then stays.
            if replaced.replace(true) {
                return;
            }
            atomic_replace(&path, "{\"other\": 1}\n", None).unwrap();
        };
        let file = acquire_host_lock_with(&path, &before_lock).expect("A");
        assert_eq!(read_locked(&file).unwrap(), "{\"other\": 1}\n");
        let _ = FileExt::unlock(&file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-24: a file created for a first write that another writer replaced
    /// before the lock is the "appeared while preparing" conflict — the
    /// caller reloads through the existing-file path instead of writing
    /// through a handle that names the retired file. Unix only, like the
    /// test above.
    #[cfg(unix)]
    #[test]
    fn a_new_file_replaced_before_its_lock_is_the_appeared_conflict() {
        let dir = temp_dir("appeared");
        let path = dir.join("settings.json");
        let before_lock = || {
            atomic_replace(&path, "{\"other\": 1}\n", None).unwrap();
        };
        let error = acquire_host_lock_new_with(&path, &before_lock).unwrap_err();
        assert!(matches!(error, LockError::Appeared(_)), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"other\": 1}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-24: a file another writer created first is the same conflict, by
    /// `create_new` itself.
    #[test]
    fn a_file_another_writer_created_first_is_the_appeared_conflict() {
        let dir = temp_dir("appeared-create");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"other\": 1}\n").unwrap();
        let error = acquire_host_lock_new_with(&path, &|| {}).unwrap_err();
        assert!(matches!(error, LockError::Appeared(_)), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"other\": 1}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replace_keeps_the_unix_mode_and_the_new_file_default() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        atomic_replace(&path, "{\"a\": 1}\n", file_mode(&path)).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let fresh = dir.join("fresh.json");
        atomic_replace(&fresh, "{}", None).unwrap();
        assert!(file_mode(&fresh).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The platform fact the Windows form of `lock_a_then_b` rests on: a
    /// same-directory rename replaces a file whose byte range another
    /// handle holds under `LockFileEx` (std opens with share-delete), so
    /// the B holder's replace is not refused by a waiter's transient lock
    /// A. If this ever fails, the Windows orchestration must revisit its
    /// wait (rc.5 review round 3, N-5).
    #[cfg(windows)]
    #[test]
    fn a_rename_replaces_a_file_another_handle_locks() {
        let dir = temp_dir("rename-over-lock");
        let target = dir.join("settings.json");
        std::fs::write(&target, "{}\n").unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        holder.lock_exclusive().unwrap();
        atomic_replace(&target, "{\"other\": 1}\n", None).expect("replace over a locked file");
        let _ = holder.unlock();
        drop(holder);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"other\": 1}\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_write_target_follows_a_symlink_and_accepts_a_missing_parent() {
        let dir = temp_dir("resolve");
        let real = dir.join("real.json");
        std::fs::write(&real, "{}\n").unwrap();
        #[cfg(unix)]
        {
            let link = dir.join("settings.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert_eq!(resolve_write_target(&link).unwrap(), real);
        }
        let missing = dir.join("missing").join("settings.json");
        assert_eq!(resolve_write_target(&missing).unwrap(), missing);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
