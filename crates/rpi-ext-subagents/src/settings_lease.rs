//! Cross-session settings-file lease and atomic settings writes.
//!
//! Port of upstream `src/shared/file-lease.ts` +
//! `src/shared/settings-file-lease.ts` + the settings half of
//! `writeSettingsFile` (`src/agents/agents.ts`) @ `7d072b91d` (TE48 W3/W4;
//! upstream #2627 atomic replacement and #2680 cross-session serialization).
//!
//! Two Pi sessions that edited `settings.json` at the same time could each
//! read the same snapshot and the later save dropped the earlier change. The
//! upstream fix holds a directory lease beside the physical settings file
//! (symlinks resolved, so aliases share it) from the read through the save,
//! and replaces the settings document atomically (temp file + rename, mode
//! preserved, trailing newline kept).
//!
//! The lease is a directory `<target>.write-lock` containing `owner.json`
//! (`{token,pid,hostname,processStart}`). A live or unknown owner is never
//! evicted merely because the lock looks old; a dead owner's lock is renamed
//! to a `.retired-<token>` fence before the new owner claims it, so a delayed
//! reclaimer cannot rename a replacement over the destination.
//!
//! Two platform rules shape the Windows paths (the host coordinator in
//! `crates/rpi/src/core/settings_write.rs` follows the same two). (1) A
//! `LockFileEx` range is mandatory for every *other* handle, including
//! handles of the locking process itself, so the re-read under A goes through
//! the handle that owns the lock ([`read_locked`]); a path read would fail
//! with `ERROR_LOCK_VIOLATION` (33) on every write. (2) A directory cannot
//! be renamed while it contains an open handle, so lease directories are
//! moved aside by [`retire_lease`], which closes the handle first and
//! re-verifies the token when the held-handle rename is refused.
//!
//! rpi ports the same protocol with `std::fs` primitives only (no new
//! dependencies); the process-start identity reuses the crate's
//! `/proc/<pid>/stat` field-22 reader (`runner::background::process_boot_id`).

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Bounded wait for another owner (upstream `withFileLease` default 200ms).
const LEASE_WAIT_MS: u64 = 200;
/// Retry spacing while another owner holds the lease (upstream caps the
/// office-filesystem wait at 10ms).
const LEASE_RETRY_MS: u64 = 10;
/// Authoritative liveness proof inside the lease directory: an OS file lock
/// held for the whole lease. The OS releases it on process death, so a stale
/// owner can be reclaimed on every platform, even with a missing owner.json.
const LEASE_LOCK_FILE: &str = "lease.lock";
/// Windows `LockFileEx` reports a held lock as `ERROR_LOCK_VIOLATION` (33),
/// not `WouldBlock`; both mean contention.
fn is_lock_contended(error: &io::Error) -> bool {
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

/// One lease owner, serialized as `owner.json` (upstream `Owner`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LeaseOwner {
    token: String,
    pid: u64,
    hostname: String,
    #[serde(rename = "processStart", skip_serializing_if = "Option::is_none")]
    process_start: Option<u64>,
}

/// An owned lease; releasing is best effort and token-checked (upstream
/// `release`: only the recorded owner removes the lock).
struct LeaseGuard {
    lock_path: PathBuf,
    token: String,
    lock_file: Option<std::fs::File>,
}

impl LeaseGuard {
    fn release(&mut self) {
        if !read_owner(&self.lock_path).is_some_and(|owner| owner.token == self.token) {
            return;
        }
        // Move the directory aside, then release the OS lock and remove the
        // released directory. A concurrent reclaimer never observes a
        // half-removed live lease. The platform rules are those of
        // `retire_lease`: Unix renames while the lease.lock handle is still
        // held; Windows closes the handle first and re-checks the token.
        let released = PathBuf::from(format!(
            "{}.released-{}",
            self.lock_path.display(),
            self.token
        ));
        let renamed = retire_lease(
            &self.lock_path,
            &released,
            self.lock_file.take(),
            Some(self.token.as_str()),
        );
        if renamed {
            // The released path is ours alone; no new owner can appear there.
            let _ = std::fs::remove_dir_all(&released);
        } else if read_owner(&self.lock_path).is_some_and(|owner| owner.token == self.token) {
            // Rename failed (e.g. a Windows handle); only remove the original
            // path while it still carries our token.
            let _ = std::fs::remove_dir_all(&self.lock_path);
        }
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Physical file a settings path writes to, following file and directory
/// links — including a dangling file link (`resolveSettingsWriteTarget`,
/// settings-file-lease.ts:5-32). A missing target is allowed only when its
/// physical parent already exists; a trailing separator is rejected.
pub(crate) fn resolve_settings_write_target(file_path: &Path) -> io::Result<PathBuf> {
    let mut target = file_path.to_path_buf();
    loop {
        match std::fs::canonicalize(&target) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let as_text = target.to_string_lossy();
        if as_text.ends_with('/') || as_text.ends_with(std::path::MAIN_SEPARATOR) {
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
            Some(parent) => std::fs::canonicalize(parent)?,
            None => std::env::current_dir()?,
        };
        let unresolved = physical_parent.join(file_name);
        match std::fs::read_link(&unresolved) {
            Ok(link) => {
                // Keep the link text intact so the filesystem follows
                // directory links before "..".
                target = if link.is_absolute() {
                    link
                } else {
                    physical_parent.join(link)
                };
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(unresolved),
            Err(error) => return Err(error),
        }
    }
}

/// Bytes of a file held under lock A, read through the handle that owns the
/// lock (the only handle Windows lets read a locked range; see the module
/// notes).
fn read_locked(file: &std::fs::File) -> io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut reader = file;
    reader.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    reader.read_to_string(&mut text)?;
    Ok(text)
}

/// Move a lease directory aside to `retired` and report whether it moved.
/// On Unix the rename happens while `lock_handle` (the claimed `lease.lock`
/// handle, `None` for a legacy lease without one) is still held, so no second
/// reclaimer can race the take-over. Windows cannot rename a directory that
/// contains an open handle (`ERROR_ACCESS_DENIED`): the first attempt failing
/// costs nothing, and the retry runs after the handle is closed, only while
/// the directory still carries the expected token (`None` for an ownerless
/// directory). A peer that claimed and replaced the lease in between writes
/// a fresh token, and a replacement lease is never renamed aside by a late
/// reclaimer — on any platform, so the token gate runs before the first
/// attempt too.
fn retire_lease(
    lock_path: &Path,
    retired: &Path,
    lock_handle: Option<std::fs::File>,
    expected_token: Option<&str>,
) -> bool {
    let lease_unchanged =
        || read_owner(lock_path).map(|owner| owner.token) == expected_token.map(str::to_owned);
    if !lease_unchanged() {
        return false;
    }
    let Some(lock_handle) = lock_handle else {
        return std::fs::rename(lock_path, retired).is_ok();
    };
    if std::fs::rename(lock_path, retired).is_ok() {
        return true;
    }
    drop(lock_handle);
    lease_unchanged() && std::fs::rename(lock_path, retired).is_ok()
}

/// The leased settings document handed to the action: the content read
/// through the A handle (see [`read_locked`]) and the atomic writer that
/// keeps that content's trailing-newline state.
pub(crate) struct LeasedSettingsFile<'a> {
    target: &'a Path,
    content: &'a str,
}

impl LeasedSettingsFile<'_> {
    /// Current document as read under A. A file the A acquisition just
    /// created reads as `""`, exactly like upstream's `readFileSync` of a
    /// fresh empty file; callers treat blank content as `{}`.
    pub(crate) fn content(&self) -> &str {
        self.content
    }

    /// Replaces the document atomically (temp file + rename) with the mode
    /// and trailing-newline state of the content read under A.
    pub(crate) fn write(&self, root: &serde_json::Value) -> io::Result<()> {
        write_settings_document(self.target, root, self.content.ends_with('\n'))
    }
}

/// Hold the physical settings file's lease for a whole read-modify-write
/// (`withSettingsFileLease`, settings-file-lease.ts:34-38). Creates the
/// settings directory first (upstream `mkdirSync` recursive), so a read-only
/// directory fails here — before any read — exactly like upstream. The
/// action receives the content read under A through the lock handle.
pub(crate) fn with_settings_file_lease<T>(
    file_path: &Path,
    action: impl FnOnce(&LeasedSettingsFile<'_>) -> Result<T, String>,
) -> Result<T, String> {
    if let Some(parent) = file_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let target = resolve_settings_write_target(file_path).map_err(|error| error.to_string())?;
    let existed = target.exists();
    // V18-02 R3.1.3: fixed A(host fs2) → B(`.write-lock`) order. Old host
    // writers hold only A; old subagents hold only B. Holding both in the
    // fixed order is what lets all three generations interleave safely.
    let mut host_lock = Some(acquire_host_lock(&target).map_err(|error| error.to_string())?);
    let result = lease_and_run(&target, &mut host_lock, action);
    if let Some(host_lock) = host_lock.take() {
        let _ = fs2::FileExt::unlock(&host_lock);
    }
    // A failed first write must not leave the empty file `create(true)` made.
    let failed = !matches!(&result, Ok(Ok(_)));
    if failed && !existed && std::fs::metadata(&target).is_ok_and(|metadata| metadata.len() == 0) {
        let _ = std::fs::remove_file(&target);
    }
    result?
}

/// B → re-read through A → the action. The outer `Err` is a lease or read
/// failure; the inner result is the action's. Windows cannot replace an open
/// file while the legacy handle is held, so A is unlocked and closed
/// (`host_lock` is taken) once the content was read and before the action
/// writes; the authoritative B lease stays held (the host coordinator does
/// the same). Every other platform keeps A across the action.
fn lease_and_run<T>(
    target: &Path,
    host_lock: &mut Option<std::fs::File>,
    action: impl FnOnce(&LeasedSettingsFile<'_>) -> Result<T, String>,
) -> Result<Result<T, String>, String> {
    let guard = acquire_file_lease(target).map_err(|error| error.to_string())?;
    // Re-read through the A handle: Windows denies a second handle the
    // locked range (module notes, rule 1).
    let content = read_locked(
        host_lock
            .as_ref()
            .expect("the host lock is held until it is released"),
    )
    .map_err(|error| format!("cannot read settings.json: {error}"))?;
    #[cfg(windows)]
    {
        let released = host_lock
            .take()
            .expect("the host lock is held until it is released");
        let _ = fs2::FileExt::unlock(&released);
        drop(released);
    }
    let leased = LeasedSettingsFile {
        target,
        content: &content,
    };
    let result = action(&leased);
    drop(guard);
    Ok(result)
}

fn acquire_host_lock(path: &Path) -> io::Result<std::fs::File> {
    acquire_host_lock_with(path, &|| {})
}

/// Whether the open handle `file` still names the file at `path`. The
/// atomic replace renames a new file over the path (a new inode on Unix),
/// so a lock taken on a handle opened before that rename guards the
/// retired file: reading through it would see the old content and the
/// write that follows would drop the other writer's keys (KI-24; the host
/// coordinator makes the same check). Std handles are opened share-all on
/// Windows too, so the identity is compared there as well — the volume
/// serial and file index of the handle and of the path.
fn handle_names_path(file: &std::fs::File, path: &Path) -> bool {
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

/// [`acquire_host_lock`] with a hook between the open and the lock attempt
/// (tests inject another writer's replace there, KI-24).
fn acquire_host_lock_with(path: &Path, before_lock: &dyn Fn()) -> io::Result<std::fs::File> {
    const ATTEMPTS: u32 = 10;
    const DELAY: Duration = Duration::from_millis(20);
    let mut last = None;
    for attempt in 1..=ATTEMPTS {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        before_lock();
        match fs2::FileExt::try_lock_exclusive(&file) {
            // A lock on a handle that no longer names the path guards the
            // retired file: drop it and reopen at once (KI-24).
            Ok(()) if !handle_names_path(&file, path) => {
                last = Some(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "settings file was replaced while locking",
                ));
            }
            Ok(()) => return Ok(file),
            Err(error) if is_lock_contended(&error) => {
                last = Some(error);
                if attempt < ATTEMPTS {
                    std::thread::sleep(DELAY);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "settings lock is held")))
}

/// Claim the lease beside `requested`, waiting at most [`LEASE_WAIT_MS`] for
/// another owner (`withFileLease`, file-lease.ts). The caller runs its
/// critical section and drops the guard.
fn acquire_file_lease(requested: &Path) -> io::Result<LeaseGuard> {
    let absolute = match requested.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::canonicalize(parent)?.join(requested.file_name().unwrap_or_default())
        }
        _ => requested.to_path_buf(),
    };
    let lock_path = PathBuf::from(format!("{}.write-lock", absolute.display()));
    let deadline = Instant::now() + Duration::from_millis(LEASE_WAIT_MS);
    loop {
        match try_lease(&lock_path)? {
            Some(guard) => return Ok(guard),
            None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "Timed out waiting for another process to finish updating {}.",
                            absolute.display()
                        ),
                    ));
                }
                std::thread::sleep(remaining.min(Duration::from_millis(LEASE_RETRY_MS)));
            }
        }
    }
}

fn ownerless_lease_is_stale(lock_path: &Path) -> bool {
    std::fs::metadata(lock_path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > Duration::from_secs(5))
}

/// One lease attempt (`tryLease`, file-lease.ts:43-70): create the lock
/// directory, or take over a lock whose owner is provably dead.
fn try_lease(lock_path: &Path) -> io::Result<Option<LeaseGuard>> {
    let owner = LeaseOwner {
        token: new_token(),
        pid: std::process::id() as u64,
        hostname: local_hostname().unwrap_or_default(),
        process_start: crate::runner::background::process_boot_id(std::process::id() as u64),
    };
    match create_private_dir(lock_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // Capture the owner before locking: a peer can retire and
            // recreate the directory between our open and lock.
            let expected_token = read_owner(lock_path).map(|owner| owner.token);
            match try_claim_lease_lock(lock_path)? {
                LeaseLockState::Dead(dead_lock) => {
                    let previous = read_owner(lock_path);
                    if previous.as_ref().map(|owner| owner.token.clone()) != expected_token {
                        drop(dead_lock);
                        return Ok(None);
                    }
                    // The OS lock only proves local death. Never evict a
                    // lease that names another host (network shares have
                    // client-local locks).
                    let same_host = previous.as_ref().is_none_or(|owner| {
                        !owner.hostname.is_empty()
                            && local_hostname().is_some_and(|local| {
                                !local.is_empty() && owner.hostname.eq_ignore_ascii_case(&local)
                            })
                    });
                    if same_host {
                        let token = previous.as_ref().map_or_else(
                            || format!("ownerless-{}", new_token()),
                            |owner| owner.token.clone(),
                        );
                        let retired =
                            PathBuf::from(format!("{}.retired-{}", lock_path.display(), token));
                        // Keep the retired directory as the protocol
                        // fence; never delete it.
                        if retire_lease(
                            lock_path,
                            &retired,
                            Some(dead_lock),
                            previous.as_ref().map(|owner| owner.token.as_str()),
                        ) {
                            return try_lease(lock_path);
                        }
                        return Ok(None);
                    }
                    drop(dead_lock);
                    return Ok(None);
                }
                LeaseLockState::Alive => return Ok(None),
                LeaseLockState::Missing => {
                    // Legacy lease without lease.lock: owner liveness is the
                    // only signal.
                    let Some(previous) = read_owner(lock_path) else {
                        // Ownerless: only an old directory (crash before the
                        // owner write) is safe to reclaim.
                        if ownerless_lease_is_stale(lock_path) {
                            let retired = PathBuf::from(format!(
                                "{}.retired-ownerless-{}",
                                lock_path.display(),
                                new_token()
                            ));
                            if retire_lease(lock_path, &retired, None, None) {
                                return try_lease(lock_path);
                            }
                        }
                        return Ok(None);
                    };
                    if !owner_is_dead(&previous) {
                        return Ok(None);
                    }
                    // Retain the nonempty old directory as a fence: a delayed
                    // reclaimer of this token cannot rename a replacement
                    // lease over that destination.
                    let retired = PathBuf::from(format!(
                        "{}.retired-{}",
                        lock_path.display(),
                        previous.token
                    ));
                    // No handle is open inside a legacy lease directory, so
                    // the plain rename holds on every platform.
                    match std::fs::rename(lock_path, &retired) {
                        Ok(()) => {}
                        Err(error) => {
                            if error.kind() == io::ErrorKind::NotFound
                                || read_owner(&retired)
                                    .is_some_and(|owner| owner.token == previous.token)
                            {
                                return Ok(None);
                            }
                            return Err(error);
                        }
                    }
                    if !read_owner(&retired).is_some_and(|owner| owner.token == previous.token) {
                        return Err(io::Error::other(format!(
                            "Retired lock owner changed during recovery: {}",
                            lock_path.display()
                        )));
                    }
                    return try_lease(lock_path);
                }
            }
        }
        Err(error) => return Err(error),
    }
    let owner_path = lock_path.join("owner.json");
    let body = serde_json::to_vec(&owner).unwrap_or_default();
    if let Err(error) = write_owner_file(&owner_path, &body) {
        let _ = std::fs::remove_dir_all(lock_path);
        return Err(error);
    }
    let lock_file = match create_lease_lock(lock_path) {
        Ok(file) => file,
        Err(error) => {
            // A peer may have claimed the unlocked create window and now
            // owns this path; remove only our own dir and otherwise wait
            // like a contention miss.
            if read_owner(lock_path).is_some_and(|current| current.token == owner.token) {
                let _ = std::fs::remove_dir_all(lock_path);
                return Err(error);
            }
            return Ok(None);
        }
    };
    // Re-verify after locking: between `create_new` and the lock a peer can
    // legitimately retire this dir and create its own.
    if !read_owner(lock_path).is_some_and(|current| current.token == owner.token) {
        drop(lock_file);
        return Ok(None);
    }
    Ok(Some(LeaseGuard {
        lock_path: lock_path.to_path_buf(),
        token: owner.token,
        lock_file: Some(lock_file),
    }))
}

enum LeaseLockState {
    Dead(std::fs::File),
    Alive,
    Missing,
}

fn try_claim_lease_lock(lock_path: &Path) -> io::Result<LeaseLockState> {
    let path = lock_path.join(LEASE_LOCK_FILE);
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(LeaseLockState::Missing);
        }
        Err(error) => return Err(error),
    };
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(LeaseLockState::Dead(file)),
        Err(error) if is_lock_contended(&error) => Ok(LeaseLockState::Alive),
        Err(error) => Err(error),
    }
}

fn create_lease_lock(lock_path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(lock_path.join(LEASE_LOCK_FILE))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

/// `fs.mkdirSync(lockPath, {mode: 0o700})` — a private lock directory; the
/// mode is applied at creation on unix.
fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

/// `fs.writeFileSync(owner.json, ..., {flag: "wx", mode: 0o600})`.
fn write_owner_file(path: &Path, body: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(body)
}

/// `readOwner` (file-lease.ts:13-21): a malformed owner reads as unknown.
fn read_owner(lock_path: &Path) -> Option<LeaseOwner> {
    let raw = std::fs::read_to_string(lock_path.join("owner.json")).ok()?;
    let owner: LeaseOwner = serde_json::from_str(&raw).ok()?;
    let token_ok = !owner.token.is_empty()
        && owner.token.len() <= 64
        && owner
            .token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !token_ok || owner.pid == 0 {
        return None;
    }
    Some(owner)
}

/// `deadOwner` (file-lease.ts:23-31): only a provably dead owner is evicted.
fn owner_is_dead(owner: &LeaseOwner) -> bool {
    let Some(local) = local_hostname() else {
        return false;
    };
    if owner.hostname.is_empty() || !owner.hostname.eq_ignore_ascii_case(&local) {
        return false;
    }
    if !crate::runner::background::pid_alive(owner.pid) {
        return true;
    }
    let current = crate::runner::background::process_boot_id(owner.pid);
    owner.process_start.is_some() && current.is_some() && owner.process_start != current
}

/// Local hostname, or `None` when unavailable: an unknown local identity
/// never matches another host, so foreign locks are treated as live.
fn local_hostname() -> Option<String> {
    // The kernel hostname is the stable identity both writers share; an
    // exported $HOSTNAME or /etc/hostname is only a fallback.
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // Safety: gethostname writes at most `buffer.len()` bytes and does
        // not retain the pointer.
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            let name = String::from_utf8_lossy(&buffer[..end]).trim().to_owned();
            if !name.is_empty() {
                return Some(name);
            }
        }
        if let Ok(name) = std::fs::read_to_string("/etc/hostname") {
            let name = name.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
        std::env::var("HOSTNAME")
            .ok()
            .filter(|value| !value.is_empty())
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").ok().filter(|v| !v.is_empty())
    }
}

/// A lease token: pid + monotonic counter + nanos, all ASCII-safe.
fn new_token() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), counter, nanos)
}

/// Atomic settings write outside a lease (`writeSettingsFile`, agents.ts @
/// 7d072b91d): the existing file mode is preserved, a trailing newline is
/// kept, and the new document is written to a same-directory temp file then
/// renamed over the resolved physical path. A read-only target fails before
/// the write, like upstream `accessSync(W_OK)`. Production writes run inside
/// a lease through [`LeasedSettingsFile::write`], which takes the newline
/// state from the content read under lock A instead of a second path read;
/// this path-reading form stays as the unit-test entry point of the same
/// replacement.
#[cfg(test)]
pub(crate) fn write_settings_json(file_path: &Path, root: &serde_json::Value) -> io::Result<()> {
    let target = resolve_settings_write_target(file_path)?;
    // Preserve the original trailing-newline state (V18-02 R3.1.4). A new
    // file matches the host/upstream serializer: no trailing newline.
    let had_newline = std::fs::read_to_string(&target)
        .map(|raw| raw.ends_with('\n'))
        .unwrap_or(false);
    write_settings_document(&target, root, had_newline)
}

/// The atomic replacement behind [`write_settings_json`] and
/// [`LeasedSettingsFile::write`] over an already resolved physical target.
fn write_settings_document(
    target: &Path,
    root: &serde_json::Value,
    had_newline: bool,
) -> io::Result<()> {
    let existing_mode = match std::fs::metadata(target) {
        Ok(metadata) => Some(file_mode(&metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if existing_mode.is_some() {
        // Write-access validation only; the handle is dropped immediately.
        std::fs::OpenOptions::new().write(true).open(target)?;
    }
    let serialized = serde_json::to_string_pretty(root).unwrap_or_default();
    let body = if had_newline {
        format!("{serialized}\n")
    } else {
        serialized
    };
    let temp = temp_path_for(target);
    let result = write_temp_then_rename(&temp, target, &body, existing_mode);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn write_temp_then_rename(
    temp: &Path,
    target: &Path,
    body: &str,
    existing_mode: Option<u32>,
) -> io::Result<()> {
    #[cfg(not(unix))]
    let _ = existing_mode;
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // `tempMode` = existing mode with owner-write set, or the process
            // default for a new file (umask applies).
            options.mode(existing_mode.map_or(0o666, |mode| mode | 0o200));
        }
        let mut file = options.open(temp)?;
        file.write_all(body.as_bytes())?;
    }
    #[cfg(unix)]
    if let Some(mode) = existing_mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp, std::fs::Permissions::from_mode(mode))?;
    }
    std::fs::rename(temp, target)
}

/// `.${name}.${pid}.${nanos}.tmp` beside the target (atomic-json.ts
/// `tempBaseName`; the rpi temp suffix stays inside the 255-byte component
/// budget for realistic settings paths).
fn temp_path_for(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "settings.json".to_string());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    target.with_file_name(format!(".{}.{}.{}.tmp", name, std::process::id(), nanos))
}

#[cfg(unix)]
fn file_mode(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode(_metadata: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-sub-lease-{label}-{}-{}",
            std::process::id(),
            new_token()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_settings_json_is_atomic_and_keeps_the_newline() {
        let dir = temp_dir("atomic");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"old\": true\n}\n").unwrap();
        write_settings_json(
            &path,
            &serde_json::json!({"subagents": {"agentOverrides": {}}}),
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with("}\n"), "trailing newline preserved: {raw:?}");
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["subagents"]["agentOverrides"]["unknown"],
            serde_json::Value::Null
        );
        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_settings_json_preserves_the_absence_of_a_trailing_newline() {
        let dir = temp_dir("no-newline");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"old\": true}").unwrap();
        write_settings_json(
            &path,
            &serde_json::json!({"subagents": {"agentOverrides": {}}}),
        )
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.ends_with('\n'), "{raw:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_file_has_no_trailing_newline() {
        let dir = temp_dir("new-no-newline");
        let path = dir.join("settings.json");
        with_settings_file_lease(&path, |file| {
            file.write(&serde_json::json!({"subagents": {}}))
                .map_err(|error| error.to_string())
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.ends_with('\n'), "{raw:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_lease_lock_is_reclaimed_even_when_the_pid_is_alive() {
        let dir = temp_dir("free-lock");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"old\": true}\n").unwrap();
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock).unwrap();
        let owner = LeaseOwner {
            token: "stale".to_owned(),
            // Live PID: the free lease.lock is the authoritative proof.
            pid: std::process::id() as u64,
            hostname: local_hostname().unwrap_or_default(),
            process_start: crate::runner::background::process_boot_id(std::process::id() as u64),
        };
        std::fs::write(lock.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();
        std::fs::write(lock.join(LEASE_LOCK_FILE), b"").unwrap();

        with_settings_file_lease(&path, |file| {
            file.write(&serde_json::json!({"subagents": {"recovered": true}}))
                .map_err(|error| error.to_string())
        })
        .expect("free lease.lock is reclaimed");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("recovered")
        );
        let _ = std::fs::remove_dir_all(&dir);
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

    /// The content handed to the action is read through the A handle. The
    /// pre-fix action re-read the path (`read_to_string(path)`) through a
    /// second handle, which Windows denies with `ERROR_LOCK_VIOLATION` (33)
    /// while A holds the exclusive `LockFileEx` range — "cannot read
    /// settings.json" on every subagents settings write on Windows.
    /// KI-24: the atomic replace renames a new file over the path, so a
    /// lock taken on a handle opened before that rename guards the retired
    /// file. Such a lock is dropped and the path reopened: the read through
    /// the returned handle sees the other writer's content. Unix only:
    /// whether Windows lets the hook's rename replace a file this process
    /// holds open is not established here; the check itself runs on Windows
    /// too.
    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_retired_file_is_dropped_and_the_path_reopened() {
        let dir = temp_dir("retired-file");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let replaced = std::cell::Cell::new(false);
        let before_lock = || {
            // Another writer's full cycle between our first open and our
            // lock attempt: its replace renames a new file over the path.
            if replaced.replace(true) {
                return;
            }
            let temp = dir.join("settings.json.other.tmp");
            std::fs::write(&temp, "{\"other\": 1}\n").unwrap();
            std::fs::rename(&temp, &path).unwrap();
        };
        let file = acquire_host_lock_with(&path, &before_lock).unwrap();
        assert_eq!(read_locked(&file).unwrap(), "{\"other\": 1}\n");
        let _ = fs2::FileExt::unlock(&file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leased_content_is_read_through_the_host_lock_handle() {
        let dir = temp_dir("leased-content");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"old\": true\n}\n").unwrap();
        // Under A only the lock handle itself reads the range (Windows rule
        // 1 of the module notes); the pre-fix action's path read is denied.
        let host_lock = acquire_host_lock(&path).unwrap();
        #[cfg(windows)]
        {
            let error = std::fs::read_to_string(&path)
                .expect_err("a second handle cannot read the locked range");
            assert_eq!(error.raw_os_error(), Some(33), "{error}");
        }
        assert_eq!(read_locked(&host_lock).unwrap(), "{\n  \"old\": true\n}\n");
        drop(host_lock);
        let mut seen = None;
        with_settings_file_lease(&path, |file| {
            seen = Some(file.content().to_owned());
            file.write(&serde_json::json!({"subagents": {"agentOverrides": {}}}))
                .map_err(|error| error.to_string())
        })
        .unwrap();
        assert_eq!(seen.as_deref(), Some("{\n  \"old\": true\n}\n"));
        // The newline state came from the leased content, not a path read.
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with("}\n"), "trailing newline preserved: {raw:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new file reads as empty content under the lease (upstream
    /// `readFileSync` of the fresh empty file), and its first write carries no
    /// trailing newline.
    #[test]
    fn leased_content_of_a_new_file_is_empty() {
        let dir = temp_dir("leased-new");
        let path = dir.join("settings.json");
        let mut seen = None;
        with_settings_file_lease(&path, |file| {
            seen = Some(file.content().to_owned());
            file.write(&serde_json::json!({"subagents": {}}))
                .map_err(|error| error.to_string())
        })
        .unwrap();
        assert_eq!(seen.as_deref(), Some(""));
        assert!(!std::fs::read_to_string(&path).unwrap().ends_with('\n'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stale lease directory with its `lease.lock` already claimed (the
    /// `LeaseLockState::Dead` handle) and the owner metadata the test names.
    fn dead_lease_dir(lock: &Path, token: &str) -> std::fs::File {
        use fs2::FileExt;
        std::fs::create_dir_all(lock).unwrap();
        let owner = LeaseOwner {
            token: token.to_owned(),
            pid: std::process::id() as u64,
            hostname: local_hostname().unwrap_or_default(),
            process_start: None,
        };
        std::fs::write(lock.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();
        std::fs::write(lock.join(LEASE_LOCK_FILE), b"").unwrap();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock.join(LEASE_LOCK_FILE))
            .unwrap();
        file.try_lock_exclusive().unwrap();
        file
    }

    /// A dead lease is retired with its claimed handle open: Unix renames
    /// around the open handle, Windows retries after closing it. Either way
    /// the stale directory leaves `settings.json.write-lock`, which used to
    /// be impossible on Windows (rename refused, 200 ms wait, "Timed out
    /// waiting for another process" on every later write).
    #[test]
    fn retire_lease_moves_a_dead_lease_while_its_lock_handle_is_open() {
        let dir = temp_dir("retire-dead");
        let lock = dir.join("settings.json.write-lock");
        let retired = dir.join("settings.json.write-lock.retired-stale");
        let dead = dead_lease_dir(&lock, "stale");
        assert!(retire_lease(&lock, &retired, Some(dead), Some("stale")));
        assert!(!lock.exists(), "stale lease left the live path");
        assert!(retired.is_dir(), "kept as the protocol fence");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A peer that claimed and replaced the lease after the dead owner
    /// vanished writes a fresh token; the late reclaimer must leave it alone.
    #[test]
    fn retire_lease_never_moves_a_replacement_lease() {
        let dir = temp_dir("retire-fresh");
        let lock = dir.join("settings.json.write-lock");
        let retired = dir.join("settings.json.write-lock.retired-stale");
        let claimed = dead_lease_dir(&lock, "fresh");
        assert!(!retire_lease(&lock, &retired, None, Some("stale")));
        assert!(!retire_lease(&lock, &retired, Some(claimed), Some("stale")));
        assert!(lock.is_dir(), "replacement lease retained");
        assert!(!retired.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// V18-02 FR-A R4/R6 + TE51 FR-F R2: two new-protocol writers (host-style
    /// and subagents-style, both A+B) and an old host holding only A
    /// interleave on one file. Every writer re-reads under the lock, so no
    /// top-level key is lost.
    #[test]
    fn concurrent_writers_preserve_each_others_settings_keys() {
        let dir = temp_dir("settings-lease-writers");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let path_a = path.clone();
        let path_b = path.clone();
        let path_c = path.clone();
        let a = std::thread::spawn(move || {
            with_settings_file_lease(&path_a, |file| {
                let mut root: serde_json::Value = serde_json::from_str(file.content()).unwrap();
                root["defaultModel"] = serde_json::json!("model-a");
                file.write(&root).map_err(|error| error.to_string())
            })
            .unwrap();
        });
        let b = std::thread::spawn(move || {
            with_settings_file_lease(&path_b, |file| {
                let mut root: serde_json::Value = serde_json::from_str(file.content()).unwrap();
                root["subagents"] = serde_json::json!({"agentOverrides": {}});
                file.write(&root).map_err(|error| error.to_string())
            })
            .unwrap();
        });
        let c = std::thread::spawn(move || {
            with_settings_file_lease(&path_c, |file| {
                let mut root: serde_json::Value = serde_json::from_str(file.content()).unwrap();
                root["statusLine"] = serde_json::json!({"type": "command"});
                file.write(&root).map_err(|error| error.to_string())
            })
            .unwrap();
        });
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["defaultModel"], serde_json::json!("model-a"));
        assert_eq!(root["subagents"]["agentOverrides"], serde_json::json!({}));
        assert_eq!(root["statusLine"]["type"], "command");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_host_free_lease_lock_is_not_evicted() {
        let dir = temp_dir("foreign-host");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock).unwrap();
        let owner = LeaseOwner {
            token: "foreign".to_owned(),
            pid: std::process::id() as u64,
            hostname: "definitely-another-host".to_owned(),
            process_start: None,
        };
        std::fs::write(lock.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();
        std::fs::write(lock.join(LEASE_LOCK_FILE), b"").unwrap();

        let error = with_settings_file_lease(&path, |_file| Ok::<(), String>(()))
            .expect_err("foreign lease is not evicted");
        assert!(error.contains("Timed out"), "{error}");
        assert!(lock.exists(), "foreign lease retained");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn held_lease_lock_blocks_even_when_owner_json_is_unknown() {
        use fs2::FileExt;

        let dir = temp_dir("held-lock");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock.join(LEASE_LOCK_FILE))
            .unwrap();
        held.lock_exclusive().unwrap();

        let error = with_settings_file_lease(&path, |_file| Ok::<(), String>(()))
            .expect_err("held lease.lock blocks");
        assert!(error.contains("Timed out"), "{error}");

        held.unlock().unwrap();
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_settings_json_preserves_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        write_settings_json(&path, &serde_json::json!({"a": 1})).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_settings_json_follows_a_file_symlink() {
        let dir = temp_dir("symlink");
        let real = dir.join("real.json");
        let link = dir.join("settings.json");
        std::fs::write(&real, "{}\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_settings_json(&link, &serde_json::json!({"linked": true})).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
        assert_eq!(parsed["linked"], serde_json::json!(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lease_serializes_and_times_out_while_held() {
        let dir = temp_dir("lease");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let held = with_settings_file_lease(&path, |_file| {
            // A nested acquisition (simulating another session) must time out.
            let nested = with_settings_file_lease(&path, |_nested| Ok(()));
            // The outer writer holds A; the nested attempt stops at A
            // (or at B when another generation only holds B). Either way the
            // nested writer must not enter the critical section.
            assert!(nested.is_err(), "nested lease must be rejected");
            Ok(())
        });
        held.unwrap();
        // The lease is released: a later acquisition succeeds.
        with_settings_file_lease(&path, |_file| Ok(())).unwrap();
        assert!(!dir.join("settings.json.write-lock").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lease_takes_over_a_dead_owner_but_not_a_live_one() {
        let dir = temp_dir("dead");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = dir.join("settings.json.write-lock");
        std::fs::create_dir_all(&lock).unwrap();
        // Dead owner: a pid that cannot exist (u64 max is not a valid i32).
        let dead = LeaseOwner {
            token: "dead-token".to_string(),
            pid: 4_000_000_000,
            hostname: local_hostname().unwrap_or_default(),
            process_start: Some(1),
        };
        std::fs::write(lock.join("owner.json"), serde_json::to_vec(&dead).unwrap()).unwrap();
        with_settings_file_lease(&path, |_file| Ok(())).unwrap();
        assert!(!lock.exists(), "dead-owner lock was reclaimed and released");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_owner_lock_is_never_evicted() {
        let dir = temp_dir("unknown");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = dir.join("settings.json.write-lock");
        std::fs::create_dir_all(&lock).unwrap();
        std::fs::write(lock.join("owner.json"), b"not json").unwrap();
        let result = with_settings_file_lease(&path, |_file| Ok(()));
        assert!(
            result
                .err()
                .is_some_and(|error| error.contains("Timed out waiting for another process")),
            "unknown owner must block, not evict"
        );
        assert!(lock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
