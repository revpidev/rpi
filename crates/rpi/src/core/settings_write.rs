//! Cross-writer settings coordination (ADR-0040 / V18-02 R3.1.3–R3.1.4):
//! the host coordinator. The A+B lock protocol, the lease and the atomic
//! replace live in `rpi-settings-lock` — one implementation for the host,
//! the subagents settings lease and the statusline editor since rc.5
//! (KI-24 and KI-27 showed what three copies cost) — so this module is the
//! host's orchestration only:
//!
//! - a read-only pass on a missing file must not create its directory: the
//!   file is created only for an actual write, which then takes A → B;
//! - a first write creates the file with `create_new`, so a file another
//!   writer created first is the "appeared while preparing" conflict and
//!   the caller reloads through the existing-file path instead of writing
//!   through a handle that may name a retired file (KI-24);
//! - the document is re-read through the lock-A handle (Windows denies a
//!   second handle the locked range) with the BOM stripped like every
//!   settings read;
//! - a pure load takes the legacy A lock only: writes replace the file with
//!   a same-directory rename, so a reader always sees a complete old or new
//!   document, and skipping B keeps a stale or crashed writer's lease from
//!   making settings unreadable (the 200 ms B wait used to turn a wedged
//!   lease into an empty in-memory settings load).
//!
//! Lock-ordering, platform and retired-handle rules: `rpi-settings-lock`.

use std::io;
use std::path::Path;

use rpi_settings_lock as lock;

use crate::error::RpiError;

pub(crate) use rpi_settings_lock::is_lock_contended;

/// Shared lease/mode failure channel.
type WriteResult<T> = Result<T, RpiError>;

/// The marker of the "another writer created the file first" conflict; the
/// retry in [`with_settings_write_lock`] keys on it.
const SETTINGS_FILE_APPEARED: &str = "appeared while preparing the write";

/// The protocol's failure classes on the host's error type: a filesystem
/// failure is `Io`; a lock held past the bounded wait and the appeared
/// conflict are `Settings`, as every coordinator failure was since V18-02.
fn map_error(error: lock::LockError) -> RpiError {
    match error {
        lock::LockError::Io(error) => RpiError::Io(error),
        other => RpiError::Settings(other.to_string()),
    }
}

/// Run one coordinated read-modify-write of a settings file.
///
/// `f` receives the current bytes (BOM stripped, trailing-newline state
/// preserved for the write) and returns the next JSON text, or `None` for a
/// read-only operation. Holding both locks across `f` is the point: the
/// caller can re-read and mutate only its own subtree without losing another
/// writer's top-level keys.
///
/// `f` may be called twice when another process creates a missing settings
/// file between the pre-lock decision and the `create_new` A acquisition; the
/// retry then runs against the existing file with both locks held.
pub(crate) fn with_settings_write_lock<T>(
    file_path: &Path,
    mut f: impl FnMut(Option<&str>) -> WriteResult<(Option<String>, T)>,
) -> WriteResult<T> {
    let mut retried = false;
    loop {
        match with_settings_write_lock_once(file_path, &mut f) {
            Err(RpiError::Settings(message))
                if !retried && message.contains(SETTINGS_FILE_APPEARED) =>
            {
                retried = true;
                continue;
            }
            other => return other,
        }
    }
}

fn with_settings_write_lock_once<T>(
    file_path: &Path,
    f: &mut impl FnMut(Option<&str>) -> WriteResult<(Option<String>, T)>,
) -> WriteResult<T> {
    let target = lock::resolve_write_target(file_path).map_err(RpiError::Io)?;
    let file_existed = target.exists();
    if !file_existed {
        // A missing settings file must not create its directory on a read-only
        // load. Decide first; only an actual write creates the parent and
        // takes A → B.
        let (next, value) = f(None)?;
        let Some(next) = next else {
            return Ok(value);
        };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(RpiError::Io)?;
        }
        let (host_lock, lease) =
            lock::lock_new_a_then_b_with(&target, &|| {}).map_err(map_error)?;
        let body = lock::preserve_trailing_newline(None, &next);
        replace_under_locks(&target, &body, None, host_lock)?;
        drop(lease);
        return Ok(value);
    }

    // A → B through the shared orchestration (on Windows without holding A
    // while waiting for B, and with the handle re-checked once both are
    // held), so the read below sees the file this write will replace.
    let (host_lock, lease) = lock::lock_a_then_b(&target).map_err(map_error)?;
    // Re-read through the A handle: Windows denies a second handle the
    // locked range (module notes of `rpi-settings-lock`, rule 1).
    let raw = match lock::read_locked(&host_lock) {
        Ok(raw) => Some(strip_bom(&raw)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(RpiError::Io(error)),
    };
    let mode = lock::file_mode(&target);
    let (next, value) = f(raw.as_deref())?;
    if let Some(next) = next {
        let body = lock::preserve_trailing_newline(raw.as_deref(), &next);
        replace_under_locks(&target, &body, mode, host_lock)?;
    }
    drop(lease);
    Ok(value)
}

/// Windows cannot replace an open file with the legacy handle held; close A
/// first and keep the authoritative B lease (held by the caller across this
/// call). Every other platform keeps A over the replace.
fn replace_under_locks(
    target: &Path,
    body: &str,
    mode: Option<u32>,
    host_lock: std::fs::File,
) -> WriteResult<()> {
    #[cfg(windows)]
    {
        use fs2::FileExt;
        let _ = FileExt::unlock(&host_lock);
        drop(host_lock);
        lock::atomic_replace(target, body, mode).map_err(RpiError::Io)
    }
    #[cfg(not(windows))]
    {
        use fs2::FileExt;
        let result = lock::atomic_replace(target, body, mode);
        let _ = FileExt::unlock(&host_lock);
        result.map_err(RpiError::Io)
    }
}

/// Read a settings file under the legacy A lock only (module notes: a pure
/// read does not need B).
pub(crate) fn with_settings_read_lock<T>(
    file_path: &Path,
    f: impl FnOnce(Option<&str>) -> WriteResult<T>,
) -> WriteResult<T> {
    let target = lock::resolve_write_target(file_path).map_err(RpiError::Io)?;
    let file = match std::fs::OpenOptions::new().read(true).open(&target) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return f(None),
        Err(error) => return Err(RpiError::Io(error)),
    };
    for attempt in 1..=lock::LOCK_MAX_ATTEMPTS {
        match fs2::FileExt::try_lock_shared(&file) {
            Ok(()) => break,
            Err(error) if is_lock_contended(&error) => {
                if attempt == lock::LOCK_MAX_ATTEMPTS {
                    return Err(RpiError::Settings(format!(
                        "Failed to acquire settings lock for {}: {error}",
                        target.display()
                    )));
                }
                std::thread::sleep(lock::LOCK_RETRY_DELAY);
            }
            Err(error) => return Err(RpiError::Io(error)),
        }
    }
    let raw = match lock::read_locked(&file) {
        Ok(raw) => Some(strip_bom(&raw)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(RpiError::Io(error)),
    };
    let value = f(raw.as_deref())?;
    let _ = fs2::FileExt::unlock(&file);
    Ok(value)
}

/// The BOM is stripped like every settings read (`edit_diff::strip_bom`
/// returns the text without it).
fn strip_bom(text: &str) -> String {
    crate::tools::edit_diff::strip_bom(text).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use fs2::FileExt;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "rpi-settings-write-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn write_preserves_other_keys_newline_and_unix_mode() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"a\": 1,\n  \"other\": {\"keep\": true}\n}\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let value = with_settings_write_lock(&path, |current| {
            let mut root: serde_json::Value =
                serde_json::from_str(current.expect("current")).unwrap();
            root["statusLine"] = serde_json::json!({"type": "command"});
            Ok((Some(serde_json::to_string_pretty(&root).unwrap()), 7))
        })
        .unwrap();
        assert_eq!(value, 7);
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'), "{raw:?}");
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["other"]["keep"], true);
        assert_eq!(parsed["statusLine"]["type"], "command");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_call_does_not_create_a_missing_file() {
        let dir = temp_dir();
        let path = dir.join("missing.json");
        with_settings_write_lock(&path, |current| {
            assert!(current.is_none());
            Ok((None, ()))
        })
        .unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn trailing_newline_absence_is_preserved() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"a\":1}").unwrap();
        with_settings_write_lock(&path, |_current| {
            Ok((Some("{\n  \"b\": 2\n}".to_owned()), ()))
        })
        .unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.ends_with('\n'), "{raw:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The re-read under A goes through the handle that owns the lock. The
    /// pre-fix path read (`read_to_string(path)`) is a second handle, which
    /// Windows denies with `ERROR_LOCK_VIOLATION` (33) while the first one
    /// holds the exclusive `LockFileEx` range — the "settings file is
    /// locked" failure of every write on Windows.
    #[test]
    fn read_locked_reads_through_the_handle_that_owns_lock_a() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "\u{feff}{\n  \"a\": 1\n}\n").unwrap();
        let host_lock = lock::acquire_host_lock(&path).expect("A");
        #[cfg(windows)]
        {
            let error = std::fs::read_to_string(&path)
                .expect_err("a second handle cannot read the locked range");
            assert_eq!(error.raw_os_error(), Some(33), "{error}");
        }
        let raw = lock::read_locked(&host_lock).expect("read through the lock handle");
        assert_eq!(strip_bom(&raw), "{\n  \"a\": 1\n}\n", "BOM stripped");
        let _ = fs2::FileExt::unlock(&host_lock);
        drop(host_lock);
        let mut written = None;
        with_settings_write_lock(&path, |current| {
            written = current.map(str::to_owned);
            Ok((None, ()))
        })
        .expect("a read-only pass under A and B");
        assert_eq!(
            written.as_deref(),
            Some("{\n  \"a\": 1\n}\n"),
            "the coordinated read sees the content read through A"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_path_ignores_a_held_write_lease() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"a\": 1\n}\n").unwrap();
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(lock.join(lock::LEASE_LOCK_FILE))
            .unwrap();
        held.lock_exclusive().unwrap();

        let mut seen = None;
        with_settings_read_lock(&path, |current| {
            seen = current.map(str::to_owned);
            Ok(())
        })
        .expect("read does not wait on B");
        assert!(seen.unwrap().contains("\"a\""));

        held.unlock().unwrap();
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Three writer generations touch one file and every top-level key
    /// survives: two new writers (A+B) at once, then an old-protocol writer
    /// that only holds A (it reads by path under its lock and replaces the
    /// file — a second handle cannot read the locked range on Windows, so
    /// the legacy step is Unix only), then a third new writer that re-reads
    /// the legacy writer's result through its own handle. The order is fixed (KI-24): a legacy
    /// writer that *opens* the file while a new writer holds the lock ends
    /// up with a lock on the retired file after that writer's replace, and
    /// is then not serialized against the next new writer — a window of the
    /// compatibility lock (ADR-0040 decision 7) the new-writer side cannot
    /// see; the concurrent form of this test measured it at about 0.3% under
    /// load (one of the two racing writes lost). What the protocol
    /// guarantees is asserted here in a deterministic order; a new writer
    /// never reads through a handle that no longer names the file
    /// (`a_lock_on_a_retired_file_is_dropped_and_the_path_reopened` in
    /// `rpi-settings-lock`).
    #[cfg(unix)]
    #[test]
    fn three_writer_generations_preserve_each_others_keys() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();

        // 1. Two new writers at once: A then B serializes them.
        let path_a = path.clone();
        let path_b = path.clone();
        let a = std::thread::spawn(move || {
            with_settings_write_lock(&path_a, |current| {
                let mut root: serde_json::Value =
                    serde_json::from_str(current.expect("current")).unwrap();
                root["defaultModel"] = serde_json::json!("model-a");
                Ok((Some(serde_json::to_string_pretty(&root).unwrap()), ()))
            })
            .unwrap();
        });
        let b = std::thread::spawn(move || {
            with_settings_write_lock(&path_b, |current| {
                let mut root: serde_json::Value =
                    serde_json::from_str(current.expect("current")).unwrap();
                root["statusLine"] = serde_json::json!({"type": "command"});
                Ok((Some(serde_json::to_string_pretty(&root).unwrap()), ()))
            })
            .unwrap();
        });
        a.join().unwrap();
        b.join().unwrap();
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["defaultModel"], "model-a");
        assert_eq!(root["statusLine"]["type"], "command");

        // 2. The old protocol writer: A on the current file, read by path,
        //    replace, release.
        {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            file.lock_exclusive().unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            let mut root: serde_json::Value = serde_json::from_str(&raw).unwrap();
            root["subagents"] = serde_json::json!({"agentOverrides": {}});
            lock::atomic_replace(
                &path,
                &format!("{}\n", serde_json::to_string_pretty(&root).unwrap()),
                None,
            )
            .unwrap();
            file.unlock().unwrap();
        }

        // 3. A new writer after it: its handle names the legacy writer's
        //    file, so its re-read sees the legacy key and keeps it.
        with_settings_write_lock(&path, |current| {
            let mut root: serde_json::Value =
                serde_json::from_str(current.expect("current")).unwrap();
            root["theme"] = serde_json::json!("dark");
            Ok((Some(serde_json::to_string_pretty(&root).unwrap()), ()))
        })
        .unwrap();

        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["defaultModel"], "model-a");
        assert_eq!(root["statusLine"]["type"], "command");
        assert_eq!(root["subagents"]["agentOverrides"], serde_json::json!({}));
        assert_eq!(root["theme"], "dark");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_host_lock_blocks_the_coordinator() {
        use fs2::FileExt;

        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();

        let legacy = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        legacy.lock_exclusive().unwrap();
        let error = with_settings_write_lock(&path, |current| Ok((current.map(str::to_owned), ())))
            .expect_err("legacy A lock blocks the new writer");
        assert!(
            error
                .to_string()
                .contains("Failed to acquire settings lock"),
            "{error}"
        );
        legacy.unlock().unwrap();
        with_settings_write_lock(&path, |current| Ok((current.map(str::to_owned), ())))
            .expect("lock released");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// KI-24: a file created for a first write that another writer replaced
    /// before the lock is the "appeared while preparing" conflict — the
    /// coordinator reports it as a `Settings` failure carrying the marker
    /// the retry keys on, so the caller reloads through the existing-file
    /// path instead of writing through a handle that names the retired file.
    #[cfg(unix)]
    #[test]
    fn a_new_file_replaced_before_its_lock_is_the_appeared_conflict() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        let before_lock = || {
            lock::atomic_replace(&path, "{\"other\": 1}\n", None).unwrap();
        };
        let error = lock::acquire_host_lock_new_with(&path, &before_lock).unwrap_err();
        assert!(matches!(error, lock::LockError::Appeared(_)), "{error}");
        let mapped = map_error(error);
        let RpiError::Settings(message) = &mapped else {
            panic!("expected a Settings failure, got {mapped:?}");
        };
        assert!(message.contains(SETTINGS_FILE_APPEARED), "{message}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"other\": 1}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The lock classes on the host's error type: a filesystem failure stays
    /// `Io`, everything the protocol reports about another writer is
    /// `Settings` with the text the coordinator has always produced.
    #[test]
    fn lock_failures_map_to_settings_and_io_failures_to_io() {
        let io_error = lock::LockError::Io(std::io::Error::other("disk"));
        assert!(matches!(map_error(io_error), RpiError::Io(_)));
        let target = PathBuf::from("/x/settings.json");
        let timeout = lock::LockError::LeaseTimeout {
            target: target.clone(),
        };
        let RpiError::Settings(message) = map_error(timeout) else {
            panic!("lease timeout is a Settings failure");
        };
        assert!(
            message.starts_with("Timed out waiting for another process"),
            "{message}"
        );
        let RpiError::Settings(message) = map_error(lock::LockError::Appeared(target)) else {
            panic!("the appeared conflict is a Settings failure");
        };
        assert!(message.contains(SETTINGS_FILE_APPEARED), "{message}");
    }

    /// KI-27: a dead lease another first-party writer (the statusline
    /// editor, the subagents lease) leaves behind names the kernel hostname
    /// — the identity this coordinator records too — so it is same-host
    /// here and the coordinated write reclaims it instead of timing out.
    #[test]
    fn a_dead_lease_of_another_first_party_writer_is_reclaimed_by_the_coordinator() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock).unwrap();
        let owner = serde_json::json!({
            "token": "crashed-editor",
            "pid": std::process::id(),
            "hostname": lock::hostname(),
        });
        std::fs::write(lock.join("owner.json"), owner.to_string()).unwrap();
        std::fs::write(lock.join(lock::LEASE_LOCK_FILE), b"").unwrap();
        with_settings_write_lock(&path, |_current| {
            Ok((Some("{\n  \"defaultModel\": \"m\"\n}".to_owned()), ()))
        })
        .expect("a dead same-host lease is reclaimed");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["defaultModel"], "m");
        assert!(!lock.exists(), "released");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Releasing a live lease renames the directory aside on every platform
    /// (Windows: after closing `lease.lock`), so a peer never observes a
    /// half-removed lease and no `settings.json.write-lock` is left behind.
    #[test]
    fn live_lease_release_leaves_no_lock_directory() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        with_settings_write_lock(&path, |_current| {
            Ok((Some("{\n  \"released\": true\n}".to_owned()), ()))
        })
        .expect("write");
        let lock = PathBuf::from(format!("{}.write-lock", path.display()));
        assert!(!lock.exists(), "lease released");
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "settings.json")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A first write of a missing file creates it with no trailing newline
    /// (the host serializer's shape) and releases the lease.
    #[test]
    fn a_first_write_creates_the_file() {
        let dir = temp_dir();
        let path = dir.join("sub").join("settings.json");
        with_settings_write_lock(&path, |current| {
            assert!(current.is_none());
            Ok((Some("{\n  \"a\": 1\n}".to_owned()), ()))
        })
        .expect("first write");
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            raw, "{\n  \"a\": 1\n}",
            "no trailing newline for a new file"
        );
        assert!(!PathBuf::from(format!("{}.write-lock", path.display())).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
