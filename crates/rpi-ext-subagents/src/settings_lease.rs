//! Cross-session settings-file lease and atomic settings writes for the
//! subagents settings actions (`settings.agentOverrides` and the agent
//! list): `with_settings_file_lease`.
//!
//! The protocol — lock A (the legacy host `fs2` lock), lock B (the
//! `<target>.write-lock` directory lease of upstream
//! `src/shared/file-lease.ts` + `src/shared/settings-file-lease.ts`, TE48
//! W3/W4, upstream #2627/#2680), the dead-owner takeover, the Windows handle
//! rules and the atomic replace — is the shared `rpi-settings-lock` crate,
//! one implementation for the host coordinator and the two first-party
//! settings writers since rc.5 (KI-24 and KI-27 showed what three copies
//! cost). This module is the subagents entry point: the `LeasedSettingsFile`
//! the actions write through, the write-access validation of upstream's
//! `accessSync(W_OK)`, and the rule that a failed first write leaves no
//! empty file behind.
//!
//! Two sessions that edited `settings.json` at the same time could each read
//! the same snapshot and the later save drop the earlier change; holding A
//! → B from the read through the save, and replacing the document atomically
//! (temp file + rename, mode preserved, trailing newline kept), closes that.

use std::io;
use std::path::Path;

use fs2::FileExt;
use rpi_settings_lock as lock;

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
    let target = lock::resolve_write_target(file_path).map_err(|error| error.to_string())?;
    let existed = target.exists();
    // V18-02 R3.1.3: fixed A(host fs2) → B(`.write-lock`) order. Old host
    // writers hold only A; old subagents hold only B. Holding both in the
    // fixed order is what lets all three generations interleave safely.
    let mut host_lock = Some(lock::acquire_host_lock(&target).map_err(|error| error.to_string())?);
    let result = lease_and_run(&target, &mut host_lock, action);
    if let Some(host_lock) = host_lock.take() {
        let _ = FileExt::unlock(&host_lock);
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
    let guard = lock::acquire_lease(target).map_err(|error| error.to_string())?;
    // Re-read through the A handle: Windows denies a second handle the
    // locked range (module notes, rule 1).
    let content = lock::read_locked(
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
        let _ = FileExt::unlock(&released);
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

/// The leased settings document handed to the action: the content read
/// through the A handle (see `read_locked` in `rpi-settings-lock`) and the
/// atomic writer that keeps that content's trailing-newline state.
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
    let target = lock::resolve_write_target(file_path)?;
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
        Ok(_) => {
            // Write-access validation only; the handle is dropped immediately.
            std::fs::OpenOptions::new().write(true).open(target)?;
            Some(lock::file_mode(target).unwrap_or(0))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let serialized = serde_json::to_string_pretty(root).unwrap_or_default();
    let body = if had_newline {
        format!("{serialized}\n")
    } else {
        serialized
    };
    lock::atomic_replace(target, &body, existing_mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rpi-sub-lease-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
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

    /// The content handed to the action is read through the A handle. The
    /// pre-fix action re-read the path (`read_to_string(path)`) through a
    /// second handle, which Windows denies with `ERROR_LOCK_VIOLATION` (33)
    /// while A holds the exclusive `LockFileEx` range — "cannot read
    /// settings.json" on every subagents settings write on Windows.
    #[test]
    fn leased_content_is_read_through_the_host_lock_handle() {
        let dir = temp_dir("leased-content");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\n  \"old\": true\n}\n").unwrap();
        // Under A only the lock handle itself reads the range (Windows rule
        // 1 of the module notes); the pre-fix action's path read is denied.
        let host_lock = lock::acquire_host_lock(&path).unwrap();
        #[cfg(windows)]
        {
            let error = std::fs::read_to_string(&path)
                .expect_err("a second handle cannot read the locked range");
            assert_eq!(error.raw_os_error(), Some(33), "{error}");
        }
        assert_eq!(
            lock::read_locked(&host_lock).unwrap(),
            "{\n  \"old\": true\n}\n"
        );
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

    /// V18-02 FR-A R4/R6 + TE51 FR-F R2: three new-protocol writers on one
    /// file. Every writer re-reads under the lock, so no top-level key is
    /// lost.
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
        let dead = serde_json::json!({
            "token": "dead-token",
            "pid": 4_000_000_000_u64,
            "hostname": lock::hostname(),
            "processStart": 1,
        });
        std::fs::write(lock.join("owner.json"), dead.to_string()).unwrap();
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

    /// KI-27: a lease the statusline editor or the host leaves behind after
    /// a crash names the kernel hostname — the identity this writer records
    /// too — so it is same-host here and is reclaimed instead of blocking
    /// every subagents settings write until it is deleted by hand.
    #[test]
    fn a_dead_lease_of_the_other_first_party_writers_is_reclaimed() {
        let dir = temp_dir("other-writers");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        let lock = dir.join("settings.json.write-lock");
        std::fs::create_dir_all(&lock).unwrap();
        let owner = serde_json::json!({
            "token": "crashed-editor",
            "pid": std::process::id(),
            "hostname": lock::hostname(),
        });
        std::fs::write(lock.join("owner.json"), owner.to_string()).unwrap();
        std::fs::write(lock.join(lock::LEASE_LOCK_FILE), b"").unwrap();
        with_settings_file_lease(&path, |file| {
            file.write(&serde_json::json!({"subagents": {"enabled": true}}))
                .map_err(|error| error.to_string())
        })
        .expect("a dead same-host lease is reclaimed");
        let root: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["subagents"]["enabled"], true);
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

    /// A read-only target fails before anything is written (upstream
    /// `accessSync(W_OK)`), leaving the file and its mode as they were.
    #[cfg(unix)]
    #[test]
    fn a_read_only_target_is_refused_before_the_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("read-only");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let error = write_settings_json(&path, &serde_json::json!({"a": 1}))
            .expect_err("a read-only file is refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
