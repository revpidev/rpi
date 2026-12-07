//! A+B coordinated settings writes for the `/statusline` editor (TE52 /
//! ADR-0040 R3.1.3–R3.1.4 / 04 §6).
//!
//! The protocol — lock A (the legacy host `fs2` lock), lock B (the
//! `<target>.write-lock` directory lease), the dead-owner takeover, the
//! Windows handle rules and the atomic replace — is the shared
//! `rpi-settings-lock` crate, one implementation for the host coordinator
//! and the two first-party settings writers since rc.5 (KI-24 and KI-27
//! showed what three copies cost: a fix that missed the extension copies,
//! then a Windows identity check that contradicted the host's, then a
//! hostname resolver that disagreed with the other two). This module is the
//! statusline participant's own part: the `statusLine` fingerprint conflict
//! check, the editor's error classes, and the rule that a failed first write
//! leaves no empty file behind.
//!
//! Inside the locks the file is re-read, the `statusLine` fingerprint is
//! compared against the value recorded when the editor opened, only that
//! subtree is replaced, and the document is written to a same-directory temp
//! file, flushed, given the original Unix mode, and renamed with its
//! trailing-newline state preserved. A conflict, lock timeout, parse failure
//! or IO failure leaves the old bytes and the old running config untouched.

use std::io;
use std::path::Path;

use fs2::FileExt;
use rpi_settings_lock as lock;
use serde_json::{Map, Value};

/// Failure classes the editor maps to its state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteErrorKind {
    /// `statusLine` changed between open and save.
    Conflict,
    /// Another writer held A/B past the bounded wait.
    LockTimeout,
    /// The settings file is not a JSON object.
    Parse,
    /// Filesystem/IO failure.
    Io,
}

/// Structured failure; the message is safe to show in the editor footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteError {
    pub kind: WriteErrorKind,
    pub message: String,
}

impl WriteError {
    fn new(kind: WriteErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn io(context: &str, error: io::Error) -> Self {
        Self::new(WriteErrorKind::Io, format!("{context}: {error}"))
    }

    fn lock_error(error: lock::LockError) -> Self {
        match error {
            lock::LockError::Io(error) => Self::io("acquiring the settings lock", error),
            lock::LockError::HostLockTimeout { detail, .. } => Self::new(
                WriteErrorKind::LockTimeout,
                format!("timed out waiting for the settings file lock: {detail}"),
            ),
            lock::LockError::LeaseTimeout { target } => Self::new(
                WriteErrorKind::LockTimeout,
                format!(
                    "timed out waiting for another process to update {}",
                    target.display()
                ),
            ),
            other => Self::new(WriteErrorKind::Io, other.to_string()),
        }
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Canonical fingerprint of the `statusLine` subtree: the compact JSON of the
/// current value (`null` when absent). Key order follows the file's
/// preserved order, so whitespace-only edits do not conflict.
pub fn fingerprint(status_line: Option<&Value>) -> String {
    serde_json::to_string(&status_line.cloned().unwrap_or(Value::Null))
        .unwrap_or_else(|_| "null".to_owned())
}

/// Read the settings document and the current `statusLine` fingerprint
/// without taking a lock (the editor records this at open; writes replace the
/// file atomically so a reader sees a complete document).
pub fn read_status_line(path: &Path) -> Result<(Map<String, Value>, String), WriteError> {
    let root = read_root(path)?;
    let current = fingerprint(root.get("statusLine"));
    Ok((root, current))
}

/// Replace the `statusLine` subtree if the fingerprint still matches.
pub fn save_status_line(
    path: &Path,
    expected_fingerprint: &str,
    status_line: &Value,
) -> Result<(), WriteError> {
    let target = lock::resolve_write_target(path).map_err(|error| {
        WriteError::io(
            &format!("resolving settings path {}", path.display()),
            error,
        )
    })?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| WriteError::io("creating the settings directory", error))?;
    }
    let existed = target.exists();
    // A → B through the shared orchestration (see `rpi_settings_lock::
    // lock_a_then_b`): the read below sees the file this save replaces.
    let (host_lock, lease) = lock::lock_a_then_b(&target).map_err(WriteError::lock_error)?;
    let result = (|| {
        // Read through the A handle: Windows denies a second handle the
        // locked range (`ERROR_LOCK_VIOLATION`).
        let raw = match lock::read_locked(&host_lock) {
            Ok(raw) => Some(strip_bom(&raw).to_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(WriteError::io("reading settings", error)),
        };
        let mut root = parse_object(raw.as_deref())?;
        let current = root.get("statusLine");
        if fingerprint(current) != expected_fingerprint {
            return Err(WriteError::new(
                WriteErrorKind::Conflict,
                "statusLine changed on disk; re-open the editor",
            ));
        }
        root.insert("statusLine".into(), status_line.clone());
        let body = lock::preserve_trailing_newline(raw.as_deref(), &to_json(&root));
        let mode = lock::file_mode(&target);
        #[cfg(windows)]
        {
            // Windows cannot replace an open file with the legacy handle
            // held; B remains authoritative.
            let _ = FileExt::unlock(&host_lock);
            drop(host_lock);
            lock::atomic_replace(&target, &body, mode)
                .map_err(|error| WriteError::io("replacing settings", error))
        }
        #[cfg(not(windows))]
        {
            let result = lock::atomic_replace(&target, &body, mode)
                .map_err(|error| WriteError::io("replacing settings", error));
            let _ = FileExt::unlock(&host_lock);
            result
        }
    })();
    drop(lease);
    // A failed first write must not leave the empty file `create(true)` made.
    if result.is_err()
        && !existed
        && std::fs::metadata(&target).is_ok_and(|metadata| metadata.len() == 0)
    {
        let _ = std::fs::remove_file(&target);
    }
    result
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

fn read_root(path: &Path) -> Result<Map<String, Value>, WriteError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(WriteError::io("reading settings", error)),
    };
    parse_object(Some(strip_bom(&raw)))
}

fn parse_object(raw: Option<&str>) -> Result<Map<String, Value>, WriteError> {
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    if raw.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(WriteError::new(
            WriteErrorKind::Parse,
            "settings.json is not a JSON object",
        )),
        Err(error) => Err(WriteError::new(
            WriteErrorKind::Parse,
            format!("settings.json is not valid JSON: {error}"),
        )),
    }
}

fn to_json(root: &Map<String, Value>) -> String {
    serde_json::to_string_pretty(root).unwrap_or_else(|_| "{}".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-statusline-write-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn saves_only_the_statusline_subtree_and_keeps_top_level_keys() {
        let dir = temp_dir("merge");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            "{\n  \"defaultModel\": \"glm-5.1\",\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"echo hi\",\n    \"unknownKey\": 7\n  },\n  \"subagents\": {\n    \"maxDepth\": 3\n  }\n}\n",
        )
        .expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        let new =
            json!({"type": "items", "items": ["model"], "command": "echo hi", "unknownKey": 7});
        save_status_line(&path, &fingerprint, &new).expect("save");
        let raw = std::fs::read_to_string(&path).expect("read back");
        assert!(raw.ends_with('\n'), "trailing newline preserved: {raw:?}");
        let parsed: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(parsed["defaultModel"], "glm-5.1");
        assert_eq!(parsed["subagents"]["maxDepth"], 3);
        assert_eq!(parsed["statusLine"], new);
        // No temp files/leases left behind.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp") || name.contains("write-lock"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_statusline_is_a_conflict_and_keeps_the_file() {
        let dir = temp_dir("conflict");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"statusLine\":{\"type\":\"items\",\"items\":[]}}").expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        // Another writer replaces the subtree after the editor opened.
        std::fs::write(
            &path,
            "{\"statusLine\":{\"type\":\"items\",\"items\":[\"model\"]}}",
        )
        .expect("rewrite");
        let before = std::fs::read(&path).expect("bytes");
        let error =
            save_status_line(&path, &fingerprint, &json!({"type": "items"})).expect_err("conflict");
        assert_eq!(error.kind, WriteErrorKind::Conflict);
        assert_eq!(std::fs::read(&path).expect("bytes"), before, "old bytes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_top_level_keys_written_after_open_survive_the_save() {
        let dir = temp_dir("three-way");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            "{\"defaultModel\":\"old\",\"statusLine\":{\"type\":\"items\",\"items\":[]},\"subagents\":{\"maxDepth\":1}}",
        )
        .expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        // Host writer updates defaultModel while the editor is open.
        let mut root: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        root["defaultModel"] = json!("new");
        std::fs::write(&path, serde_json::to_string(&root).expect("json")).expect("rewrite");
        // Old-protocol subagents writer adds its own subtree.
        let mut root: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        root["subagents"]["enabled"] = json!(true);
        std::fs::write(&path, serde_json::to_string(&root).expect("json")).expect("rewrite");
        // Statusline saves only its subtree.
        save_status_line(
            &path,
            &fingerprint,
            &json!({"type": "items", "items": ["model"], "placement": "widget"}),
        )
        .expect("save");
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(parsed["defaultModel"], "new");
        assert_eq!(parsed["subagents"]["maxDepth"], 1);
        assert_eq!(parsed["subagents"]["enabled"], true);
        assert_eq!(parsed["statusLine"]["items"], json!(["model"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_lease_times_out_without_touching_the_file() {
        let dir = temp_dir("timeout");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"statusLine\":{\"type\":\"items\"}}").expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        let before = std::fs::read(&path).expect("bytes");
        // Hold B from another thread (a different "process" for our purposes:
        // the lock directory + locked lease.lock).
        let lock_path = PathBuf::from(format!("{}.write-lock", path.display()));
        let holder = std::thread::spawn(move || {
            std::fs::create_dir_all(&lock_path).expect("mkdir");
            std::fs::write(
                lock_path.join("owner.json"),
                serde_json::to_vec(&json!({
                    "token": "held",
                    "pid": std::process::id(),
                    "hostname": lock::hostname(),
                }))
                .expect("owner"),
            )
            .expect("write owner");
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(lock_path.join(lock::LEASE_LOCK_FILE))
                .expect("lease lock");
            file.lock_exclusive().expect("lock");
            std::thread::sleep(std::time::Duration::from_millis(500));
            let _ = FileExt::unlock(&file);
            let _ = std::fs::remove_dir_all(&lock_path);
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        let error =
            save_status_line(&path, &fingerprint, &json!({"type": "items"})).expect_err("timeout");
        assert_eq!(error.kind, WriteErrorKind::LockTimeout);
        assert_eq!(std::fs::read(&path).expect("bytes"), before, "old bytes");
        holder.join().expect("holder");
        // After release the save succeeds.
        save_status_line(&path, &fingerprint, &json!({"type": "items"}))
            .expect("save after release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_json_is_a_parse_error_and_is_not_overwritten() {
        let dir = temp_dir("parse");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{ not json").expect("write");
        let error = read_status_line(&path).expect_err("parse");
        assert_eq!(error.kind, WriteErrorKind::Parse);
        let error = save_status_line(&path, "null", &json!({"type": "items"})).expect_err("parse");
        assert_eq!(error.kind, WriteErrorKind::Parse);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bom_is_stripped_and_a_new_file_has_no_trailing_newline() {
        let dir = temp_dir("bom-new");
        let path = dir.join("settings.json");
        std::fs::write(&path, "\u{feff}{\"a\":1}").expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        save_status_line(&path, &fingerprint, &json!({"type": "items"})).expect("save");
        let raw = std::fs::read_to_string(&path).expect("read");
        assert!(!raw.starts_with('\u{feff}'));
        assert!(!raw.ends_with('\n'));
        // Missing file: a fresh document is created and valid.
        let fresh = dir.join("fresh.json");
        let (_, fingerprint) = read_status_line(&fresh).expect("read missing");
        assert_eq!(fingerprint, "null");
        save_status_line(&fresh, "null", &json!({"type": "items"})).expect("save fresh");
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&fresh).expect("read")).expect("json");
        assert_eq!(parsed["statusLine"]["type"], "items");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_existing_unix_mode_is_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"statusLine\":{\"type\":\"items\"}}").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        save_status_line(&path, &fingerprint, &json!({"type": "items"})).expect("save");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprints_ignore_key_order_only_when_the_value_is_identical() {
        let first: Value = serde_json::from_str(r#"{"a":1,"b":2}"#).expect("json");
        let second: Value = serde_json::from_str(r#"{"b":2,"a":1}"#).expect("json");
        // preserve_order keeps the file order: a reordered object is a
        // different fingerprint, which is a conservative conflict.
        assert_ne!(fingerprint(Some(&first)), fingerprint(Some(&second)));
        assert_eq!(fingerprint(None), "null");
    }

    /// The lease the editor records names the kernel hostname — the identity
    /// the host and subagents writers record too (KI-27) — so a lease the
    /// editor leaves behind after a crash is same-host for them.
    #[test]
    fn the_editors_lease_is_reclaimed_by_the_next_editor_save() {
        let dir = temp_dir("reclaim");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{\"statusLine\":{\"type\":\"items\"}}").expect("write");
        let (_, fingerprint) = read_status_line(&path).expect("read");
        // A dead lease as this editor (or any first-party writer) leaves it:
        // owner.json with the kernel hostname and a free lease.lock.
        let lock_path = PathBuf::from(format!("{}.write-lock", path.display()));
        std::fs::create_dir_all(&lock_path).expect("mkdir");
        let owner = serde_json::to_vec(&json!({
            "token": "crashed",
            "pid": std::process::id(),
            "hostname": lock::hostname(),
        }))
        .expect("owner");
        std::fs::write(lock_path.join("owner.json"), owner).expect("owner.json");
        std::fs::write(lock_path.join(lock::LEASE_LOCK_FILE), b"").expect("lease.lock");
        save_status_line(
            &path,
            &fingerprint,
            &json!({"type": "items", "items": ["m"]}),
        )
        .expect("a dead same-host lease is reclaimed");
        assert!(!lock_path.exists(), "released");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
