//! Lock B: the `<target>.write-lock` directory lease (`owner.json` plus an
//! OS-locked `lease.lock`, dead-owner takeover, bounded wait).
//!
//! Port of upstream `src/shared/file-lease.ts` +
//! `src/shared/settings-file-lease.ts` (TE48 W3/W4; upstream #2627 atomic
//! replacement and #2680 cross-session serialization). Two sessions that
//! edit `settings.json` at the same time could each read the same snapshot
//! and the later save drop the earlier change; the lease serializes the
//! whole read-modify-write between the new-protocol writers, with lock A of
//! the module notes in front of it for the old host writers.
//!
//! The lease is a directory beside the physical settings file (symlinks
//! resolved, so aliases share it) containing `owner.json`
//! (`{token,pid,hostname,processStart}`) and `lease.lock`, an exclusive OS
//! file lock held for the whole lease: the OS releases it when the process
//! dies, so a dead owner can be reclaimed on every platform even when
//! `owner.json` is missing or truncated. A live or unknown owner is never
//! evicted merely because the lock looks old; a dead owner's lock is renamed
//! to a `.retired-<token>` fence before the new owner claims it, so a
//! delayed reclaimer cannot rename a replacement over the destination.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs2::FileExt;

use crate::owner::{hostname, pid_alive, process_start};
use crate::{LEASE_LOCK_FILE, LEASE_RETRY, LockError, is_lock_contended};

/// One lease owner, serialized as `owner.json` (upstream `Owner`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct LeaseOwner {
    token: String,
    pid: u64,
    hostname: String,
    #[serde(rename = "processStart", skip_serializing_if = "Option::is_none")]
    process_start: Option<u64>,
}

/// An owned lease; releasing is best effort and token-checked (upstream
/// `release`: only the recorded owner removes the lock).
#[derive(Debug)]
pub struct LeaseGuard {
    lock_path: PathBuf,
    token: String,
    /// Authoritative liveness proof: an OS file lock held for the whole
    /// lease. The OS releases it when the process dies, so a dead owner can
    /// always be reclaimed on every supported platform (including Windows),
    /// even when `owner.json` is missing or truncated.
    lock_file: Option<std::fs::File>,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if !read_owner(&self.lock_path).is_some_and(|owner| owner.token == self.token) {
            return;
        }
        // Move the owned directory aside, then release the OS lock and
        // remove the released directory. A concurrent reclaimer never
        // observes a half-removed live lease. The platform rules are those
        // of `retire_lease`: Unix renames while the lease.lock handle is
        // still held; Windows closes the handle first and re-checks the
        // token before the rename.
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
        }
        // When both rename attempts fail the directory stays where it is.
        // It is not removed by path: between reading our token and the
        // removal a peer could have retired it and placed its own lease
        // there (rc.5 review P2-2), and a directory whose `lease.lock` is
        // free is reclaimed by the next writer as a dead lease anyway.
    }
}

/// `readOwner` (file-lease.ts:13-21): a malformed owner reads as unknown —
/// never a reason to evict a live lease.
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
/// Applies to legacy leases without `lease.lock`; the OS lock is the proof
/// for every newer one. A lease that names another host is unknown (network
/// shares have client-local locks), an empty hostname on either side is
/// unknown, and an unknown liveness is never a licence to evict.
fn owner_is_dead(owner: &LeaseOwner) -> bool {
    let local = hostname();
    if local.is_empty() || owner.hostname.is_empty() || !owner.hostname.eq_ignore_ascii_case(&local)
    {
        return false;
    }
    if !pid_alive(owner.pid) {
        return true;
    }
    // A live PID whose recorded start time differs is a reused PID: the
    // original owner is dead. Without a readable start on both sides the
    // owner stays unknown.
    match (owner.process_start, process_start(owner.pid)) {
        (Some(recorded), Some(current)) => recorded != current,
        _ => false,
    }
}

enum LeaseLockState {
    /// We acquired the previous owner's lock: the owner is dead.
    Dead(std::fs::File),
    /// The lock file exists and is held by a live owner.
    Alive,
    /// A legacy lease without `lease.lock`; use owner liveness.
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
    match file.try_lock_exclusive() {
        Ok(()) => Ok(LeaseLockState::Dead(file)),
        Err(error) if is_lock_contended(&error) => Ok(LeaseLockState::Alive),
        Err(error) => Err(error),
    }
}

/// `lease.lock` itself: `create_new` (0o600 on unix), not yet locked.
fn create_lease_lock_file(lock_path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(lock_path.join(LEASE_LOCK_FILE))
}

/// Take the exclusive lock on `file`, retrying while contended until
/// `deadline`; `Ok(false)` when the deadline passed first.
fn lock_exclusive_by(file: &std::fs::File, deadline: Instant) -> io::Result<bool> {
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(true),
            Err(error) if is_lock_contended(&error) => {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::sleep(LEASE_RETRY);
            }
            Err(error) => return Err(error),
        }
    }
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

fn retired_lease_path(lock_path: &Path, token: &str) -> PathBuf {
    PathBuf::from(format!("{}.retired-{}", lock_path.display(), token))
}

/// Move a dead lease directory aside to `retired` and report whether it
/// moved. On Unix the rename happens while `dead_lock` (the claimed
/// `lease.lock` handle, `None` for a legacy lease without one) is still
/// held, so no second reclaimer can race the take-over. Windows cannot
/// rename a directory that contains an open handle (`ERROR_ACCESS_DENIED`):
/// the first attempt failing costs nothing, and the retry runs after the
/// handle is closed, only while the directory still carries the dead
/// owner's token (`dead_token`, `None` for an ownerless directory). A peer
/// that claimed and replaced the lease in between writes a fresh token, and
/// a replacement lease is never renamed aside by a late reclaimer.
fn retire_lease(
    lock_path: &Path,
    retired: &Path,
    dead_lock: Option<std::fs::File>,
    dead_token: Option<&str>,
) -> bool {
    let lease_still_dead =
        || read_owner(lock_path).map(|owner| owner.token) == dead_token.map(str::to_owned);
    // The token gate runs before the first attempt too, so the helper never
    // moves a replacement lease on any platform.
    if !lease_still_dead() {
        return false;
    }
    let Some(dead_lock) = dead_lock else {
        return std::fs::rename(lock_path, retired).is_ok();
    };
    if std::fs::rename(lock_path, retired).is_ok() {
        return true;
    }
    drop(dead_lock);
    lease_still_dead() && std::fs::rename(lock_path, retired).is_ok()
}

fn ownerless_lease_is_stale(lock_path: &Path) -> bool {
    std::fs::metadata(lock_path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age > Duration::from_secs(5))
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

/// Claim the lease beside the resolved `target` (`settings.json`), waiting
/// at most [`LEASE_WAIT`] for another owner (`withFileLease`,
/// file-lease.ts), while the caller keeps lock A (unix only: there A
/// covers the replace, so holding it across the wait is right; Windows
/// waits through [`crate::lock_both`] without A). The caller runs its
/// critical section and drops the guard.
#[cfg(any(not(windows), test))]
pub(crate) fn acquire_lease(target: &Path) -> Result<LeaseGuard, LockError> {
    let deadline = Instant::now() + crate::LEASE_WAIT;
    loop {
        if let Some(guard) = try_acquire_lease_by(target, deadline)? {
            return Ok(guard);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(LockError::LeaseTimeout {
                target: target.to_path_buf(),
            });
        }
        std::thread::sleep(remaining.min(LEASE_RETRY));
    }
}

/// One lease attempt: create the lease, or reclaim a dead one and create
/// it (the reclaim paths retry within the attempt, bounded by `deadline`).
/// `Ok(None)` when a live owner holds the lease — the caller decides how to
/// wait (holding A on unix, without A on Windows).
pub(crate) fn try_acquire_lease_by(
    target: &Path,
    deadline: Instant,
) -> Result<Option<LeaseGuard>, LockError> {
    let lock_path = PathBuf::from(format!("{}.write-lock", target.display()));
    loop {
        if Instant::now() >= deadline {
            return Err(LockError::LeaseTimeout {
                target: target.to_path_buf(),
            });
        }
        let owner = LeaseOwner {
            token: new_token(),
            pid: std::process::id() as u64,
            hostname: hostname(),
            process_start: process_start(std::process::id() as u64),
        };
        match create_private_dir(&lock_path) {
            Ok(()) => {
                // Write owner.json before creating lease.lock: a peer that
                // sees a lease directory must never observe a lock file
                // without owner metadata (that window would look dead).
                let body = serde_json::to_vec(&owner).unwrap_or_default();
                if let Err(error) = write_owner_file(&lock_path.join("owner.json"), &body) {
                    // Remove the directory only while it is still the
                    // ownerless one we created: a peer can retire an
                    // ownerless directory that is older than 5 s and place
                    // its own lease at the path (rc.5 review round 2, N-A).
                    if read_owner(&lock_path).is_none() {
                        let _ = std::fs::remove_dir_all(&lock_path);
                    }
                    return Err(LockError::Io(error));
                }
                let lock_file = match create_lease_lock_file(&lock_path) {
                    Ok(file) => file,
                    Err(error) => {
                        // A plain I/O failure inside the directory we just
                        // created: no peer can have put a file there (a
                        // directory without `lease.lock` is a live legacy
                        // lease to every peer while this pid lives), so the
                        // directory is ours to remove before reporting.
                        let _ = std::fs::remove_dir_all(&lock_path);
                        return Err(LockError::Io(error));
                    }
                };
                // Lock it on the same handle. Between `create_new` and the
                // lock the file exists unlocked, so a peer can open it,
                // take the lock and legitimately classify this directory as
                // dead and retire it; the lock is therefore retried here
                // instead of touching the directory by path, and the
                // re-verification below decides whether this lease is still
                // ours (rc.5 review P2-2: a path-based cleanup could hit a
                // peer's replacement lease).
                let locked = match lock_exclusive_by(&lock_file, deadline) {
                    Ok(locked) => locked,
                    Err(error) => {
                        // Not contention: report. The directory is left in
                        // place; its `lease.lock` is unlocked, so the next
                        // writer (this one included) reclaims it as dead.
                        return Err(LockError::Io(error));
                    }
                };
                if !locked
                    || !read_owner(&lock_path).is_some_and(|current| current.token == owner.token)
                {
                    drop(lock_file);
                    std::thread::sleep(LEASE_RETRY);
                    continue;
                }
                return Ok(Some(LeaseGuard {
                    lock_path,
                    token: owner.token,
                    lock_file: Some(lock_file),
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Capture the owner before locking: a peer can retire and
                // recreate the directory between our open and lock.
                let expected_token = read_owner(&lock_path).map(|owner| owner.token);
                match try_claim_lease_lock(&lock_path)? {
                    LeaseLockState::Dead(dead_lock) => {
                        let previous = read_owner(&lock_path);
                        if previous.as_ref().map(|owner| owner.token.clone()) != expected_token {
                            drop(dead_lock);
                            std::thread::sleep(LEASE_RETRY);
                            continue;
                        }
                        // The OS lock only proves local death. A lease that
                        // names another host is not ours to evict (network
                        // shares have client-local locks).
                        let local = hostname();
                        let same_host = previous.as_ref().is_none_or(|owner| {
                            !local.is_empty()
                                && !owner.hostname.is_empty()
                                && owner.hostname.eq_ignore_ascii_case(&local)
                        });
                        if same_host {
                            let token = previous.as_ref().map_or_else(
                                || format!("ownerless-{}", new_token()),
                                |owner| owner.token.clone(),
                            );
                            let retired = retired_lease_path(&lock_path, &token);
                            // Keep the retired directory as the protocol
                            // fence; a delayed reclaimer must not rename over
                            // a replacement lease.
                            if retire_lease(
                                &lock_path,
                                &retired,
                                Some(dead_lock),
                                previous.as_ref().map(|owner| owner.token.as_str()),
                            ) {
                                continue;
                            }
                        } else {
                            drop(dead_lock);
                        }
                    }
                    LeaseLockState::Alive => {}
                    LeaseLockState::Missing => {
                        match read_owner(&lock_path) {
                            // Legacy writer: owner liveness is the only signal.
                            Some(previous) if owner_is_dead(&previous) => {
                                let retired = retired_lease_path(&lock_path, &previous.token);
                                // Retain the nonempty old directory as a fence: a
                                // delayed reclaimer of this token cannot rename a
                                // replacement lease over that destination.
                                if retire_lease(
                                    &lock_path,
                                    &retired,
                                    None,
                                    Some(previous.token.as_str()),
                                ) {
                                    // No handle is open inside a legacy lease
                                    // directory, so the plain rename holds on
                                    // every platform; the fence must carry the
                                    // dead owner's token.
                                    if !read_owner(&retired)
                                        .is_some_and(|owner| owner.token == previous.token)
                                    {
                                        return Err(LockError::Io(io::Error::other(format!(
                                            "Retired lock owner changed during recovery: {}",
                                            lock_path.display()
                                        ))));
                                    }
                                    continue;
                                }
                            }
                            Some(_) => {}
                            // Crash between mkdir and owner.json: the tiny
                            // window is not safe to evict immediately, but an
                            // old ownerless directory is.
                            None if ownerless_lease_is_stale(&lock_path) => {
                                let retired = PathBuf::from(format!(
                                    "{}.retired-ownerless-{}",
                                    lock_path.display(),
                                    new_token()
                                ));
                                if retire_lease(&lock_path, &retired, None, None) {
                                    continue;
                                }
                            }
                            None => {}
                        }
                    }
                }
            }
            Err(error) => return Err(LockError::Io(error)),
        }
        // A live (or unknown) owner holds the lease.
        return Ok(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-settings-lease-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn lock_path_of(path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.write-lock", path.display()))
    }

    /// A lease directory as a same-host writer leaves it: `owner.json` with
    /// this host's hostname and the pid the test names, plus `lease.lock`.
    fn lease_dir(lock: &Path, token: &str, hostname_value: &str, pid: u64) {
        std::fs::create_dir_all(lock).expect("mkdir");
        let owner = LeaseOwner {
            token: token.to_owned(),
            pid,
            hostname: hostname_value.to_owned(),
            process_start: None,
        };
        std::fs::write(lock.join("owner.json"), serde_json::to_vec(&owner).unwrap())
            .expect("owner");
        std::fs::write(lock.join(LEASE_LOCK_FILE), b"").expect("lease.lock");
    }

    /// A stale lease directory with its `lease.lock` already claimed (the
    /// `LeaseLockState::Dead` handle) and the owner metadata the test names.
    fn dead_lease_dir(lock: &Path, token: &str) -> std::fs::File {
        lease_dir(lock, token, &hostname(), std::process::id() as u64);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock.join(LEASE_LOCK_FILE))
            .expect("open");
        file.try_lock_exclusive().expect("claim");
        file
    }

    /// KI-27: every writer records the kernel hostname, so a dead lease left
    /// by any of them is same-host for the others and is reclaimed.
    #[test]
    fn a_dead_lease_of_a_same_host_writer_is_reclaimed() {
        let dir = temp_dir("same-host");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        // The recorded pid is deliberately alive (ours): the free
        // lease.lock is the authoritative proof that the owner is gone.
        lease_dir(&lock, "stale", &hostname(), std::process::id() as u64);
        let guard = acquire_lease(&path).expect("free lease.lock is reclaimed");
        assert!(lock.join("owner.json").is_file(), "our lease is in place");
        let recorded = read_owner(&lock).expect("our owner.json");
        assert_eq!(
            recorded.hostname,
            hostname(),
            "the lease records the kernel hostname"
        );
        drop(guard);
        assert!(!lock.exists(), "released lease removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_write_lock_blocks_until_the_deadline() {
        let dir = temp_dir("held");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        lease_dir(&lock, "held", &hostname(), std::process::id() as u64);
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock.join(LEASE_LOCK_FILE))
            .unwrap();
        held.lock_exclusive().unwrap();
        let error = acquire_lease(&path).expect_err("live lease blocks");
        assert!(matches!(error, LockError::LeaseTimeout { .. }), "{error}");
        assert!(error.to_string().contains("Timed out"), "{error}");
        let _ = FileExt::unlock(&held);
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_host_free_lease_lock_is_not_evicted() {
        let dir = temp_dir("foreign-host");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        // A client-local lock can be acquired on a network share even while
        // the owning host is alive; the foreign hostname must still win.
        lease_dir(
            &lock,
            "foreign",
            "definitely-another-host",
            std::process::id() as u64,
        );
        let error = acquire_lease(&path).expect_err("foreign lease is not evicted");
        assert!(matches!(error, LockError::LeaseTimeout { .. }), "{error}");
        assert!(lock.exists(), "foreign lease retained");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-27: an empty hostname on either side is "unknown", never a licence
    /// to evict a lease whose owner may still be alive elsewhere.
    #[test]
    fn an_owner_without_a_hostname_is_not_evicted_on_a_named_host() {
        if hostname().is_empty() {
            return;
        }
        let dir = temp_dir("unnamed-owner");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        lease_dir(
            &lock_path_of(&path),
            "unnamed",
            "",
            std::process::id() as u64,
        );
        let error = acquire_lease(&path).expect_err("unnamed owner is not evicted");
        assert!(matches!(error, LockError::LeaseTimeout { .. }), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn held_lease_lock_blocks_even_when_the_owner_json_is_unknown() {
        let dir = temp_dir("held-unknown-owner");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        std::fs::create_dir_all(&lock).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock.join(LEASE_LOCK_FILE))
            .unwrap();
        held.lock_exclusive().unwrap();
        let error = acquire_lease(&path).expect_err("held lease.lock blocks");
        assert!(matches!(error, LockError::LeaseTimeout { .. }), "{error}");
        let _ = FileExt::unlock(&held);
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_owner_with_a_free_lease_lock_is_reclaimed() {
        let dir = temp_dir("ownerless-free");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        std::fs::create_dir_all(&lock).unwrap();
        std::fs::write(lock.join(LEASE_LOCK_FILE), b"").unwrap();
        acquire_lease(&path).expect("ownerless lease with a free lock is reclaimed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownerless_free_lock_reclaims_use_a_unique_fence() {
        let dir = temp_dir("ownerless-fence");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        for attempt in 0..2 {
            std::fs::create_dir_all(&lock).unwrap();
            std::fs::write(lock.join(LEASE_LOCK_FILE), b"").unwrap();
            acquire_lease(&path).unwrap_or_else(|error| panic!("attempt {attempt}: {error}"));
            assert!(!lock.exists(), "released after attempt {attempt}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn old_ownerless_lease_without_lock_file_is_reclaimed() {
        let dir = temp_dir("ownerless-legacy");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        // Simulate a crash between mkdir and owner.json: no lock file, no
        // owner, but an old directory.
        std::fs::create_dir_all(&lock).unwrap();
        let file = std::fs::File::open(&lock).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(10);
        file.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        drop(file);
        acquire_lease(&path).expect("stale ownerless lease reclaimed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A legacy lease without `lease.lock` whose owner is this live process
    /// is kept; one whose owner is a dead pid is retired under its token.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_legacy_lease_follows_owner_liveness() {
        let dir = temp_dir("legacy-liveness");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        lease_dir(&lock, "legacy", &hostname(), std::process::id() as u64);
        std::fs::remove_file(lock.join(LEASE_LOCK_FILE)).unwrap();
        let error = acquire_lease(&path).expect_err("a live legacy owner is kept");
        assert!(matches!(error, LockError::LeaseTimeout { .. }), "{error}");

        // A child that has exited: a pid that is provably dead.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn");
        child.wait().expect("wait");
        let dead_pid = child.id() as u64;
        std::fs::remove_dir_all(&lock).unwrap();
        lease_dir(&lock, "legacy-dead", &hostname(), dead_pid);
        acquire_lease(&path).expect("a dead legacy owner is retired");
        assert!(
            PathBuf::from(format!("{}.retired-legacy-dead", lock.display())).is_dir(),
            "the fence carries the dead owner's token"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dead lease is retired with its claimed handle open: Unix renames
    /// around the open handle, Windows retries after closing it. Either way
    /// the stale directory leaves `settings.json.write-lock`, which used to
    /// be impossible on Windows (rename refused, 200 ms wait, lock timeout on
    /// every later save).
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

    /// The private directory and owner file modes of upstream (`0o700` /
    /// `wx`, `0o600`) on unix.
    #[cfg(unix)]
    #[test]
    fn the_lease_directory_and_owner_file_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("modes");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        let guard = acquire_lease(&path).expect("lease");
        assert_eq!(
            std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(lock.join("owner.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock retry on the fresh `lease.lock` handle (rc.5 review P2-2):
    /// a handle another process holds makes the retry give up at the
    /// deadline; a free one is locked.
    #[test]
    fn lock_exclusive_by_gives_up_at_the_deadline_and_locks_a_free_handle() {
        let dir = temp_dir("lock-by");
        let path = dir.join("lease.lock");
        let ours = create_lease_lock_file(&dir).expect("create");
        let theirs = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        theirs.lock_exclusive().unwrap();
        let started = Instant::now();
        let locked = lock_exclusive_by(&ours, Instant::now() + Duration::from_millis(60))
            .expect("no I/O error");
        assert!(!locked, "a held lock is not taken");
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "it waited for the deadline"
        );
        let _ = FileExt::unlock(&theirs);
        drop(theirs);
        assert!(
            lock_exclusive_by(&ours, Instant::now() + Duration::from_secs(1))
                .expect("no I/O error"),
            "a free handle is locked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A release whose two renames both fail leaves the directory in place
    /// instead of removing it by path (rc.5 review P2-2), and the next
    /// writer reclaims it as a dead lease: the `lease.lock` handle is gone,
    /// so the OS lock is free. Deterministic on unix by making the parent
    /// directory read-only for the release.
    #[cfg(unix)]
    #[test]
    fn a_release_that_cannot_rename_leaves_a_reclaimable_lease() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("release-refused");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = lock_path_of(&path);
        let guard = acquire_lease(&path).expect("lease");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        drop(guard);
        assert!(lock.is_dir(), "the lease directory was not removed by path");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // The next writer reclaims it: the lock is free, the owner is this
        // live process (same host), so the directory is retired as dead.
        let again = acquire_lease(&path).expect("the leftover lease is reclaimed");
        drop(again);
        assert!(!lock.exists(), "released normally afterwards");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_are_ascii_safe_and_unique() {
        let a = new_token();
        let b = new_token();
        assert_ne!(a, b);
        for token in [a, b] {
            assert!(!token.is_empty() && token.len() <= 64, "{token}");
            assert!(
                token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{token}"
            );
        }
    }
}
