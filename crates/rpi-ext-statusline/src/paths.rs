//! Path derivation: agent dir, session-dir layout, newest session file.
//!
//! FALLBACK ONLY since `ctx.sessionFile` (ADR-0022 / FR-I,
//! 03-realtime-token-count §1.3 HR-E): the authoritative accessor in
//! `refresh.rs::fetch_ctx` wins, and this directory heuristic runs solely
//! when that host call fails. The sticky latch plus the mtime floor in
//! `state.rs` demote with it (TE-D34 §1 closed for the dual-instance
//! same-cwd case: an mtime-newer sibling file can no longer win).
//!
//! Derivation mirrors the host's deterministic layout
//! (`rpi/src/core/session_manager.rs:1045-1073`):
//! `<agentDir>/sessions/--<encoded cwd>--/<ISO ts>_<uuidv7>.jsonl`.
//! Known precision limit (TE-D34): a fresh subagents child writing into
//! the same cwd directory can win the mtime race; mitigated by the sticky
//! latch in `state.rs` plus the stem-shape filter below.

use std::path::{Component, Path, PathBuf};

/// `RPI_CODING_AGENT_DIR` (ADR-0001 `PI_*` → `RPI_*` rename).
pub const ENV_AGENT_DIR: &str = "RPI_CODING_AGENT_DIR";
const ENV_SESSION_DIR: &str = "RPI_CODING_AGENT_SESSION_DIR";
const CONFIG_DIR_NAME: &str = ".rpi";

/// Home directory using the host's platform convention: `HOME` on Unix,
/// `USERPROFILE` on Windows (`rpi/src/config.rs::home_dir`). The statusline
/// must resolve the same settings file as the host and the installer; reading
/// `HOME` first on Windows (e.g. an MSYS/Git Bash path) made a fresh install
/// look unconfigured until the editor saved the file under that other path.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

fn home_dir_from(
    home: Option<std::ffi::OsString>,
    userprofile: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let _ = home;
        userprofile
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        let _ = userprofile;
        home.filter(|value| !value.is_empty()).map(PathBuf::from)
    }
}

/// Lexically absolutize: expand a leading `~`, then collapse `.`/`..`
/// segments without touching symlinks (subagents paths.rs `normalizePath`).
fn normalize_path(input: &str) -> PathBuf {
    let expanded: PathBuf = if let Some(rest) = input.strip_prefix("~/") {
        match home_dir() {
            Some(home) => home.join(rest),
            None => PathBuf::from(rest),
        }
    } else {
        PathBuf::from(input)
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `getAgentDir` equivalent (rpi config.rs:111-121): `RPI_CODING_AGENT_DIR`
/// env override, else `~/.rpi/agent`.
pub fn get_agent_dir() -> PathBuf {
    if let Some(env_dir) = std::env::var_os(ENV_AGENT_DIR)
        && !env_dir.is_empty()
    {
        return normalize_path(&env_dir.to_string_lossy());
    }
    match home_dir() {
        Some(home) => home.join(CONFIG_DIR_NAME).join("agent"),
        None => PathBuf::from(CONFIG_DIR_NAME).join("agent"),
    }
}

/// Encode a resolved cwd into the session subdirectory name
/// (`--<cwd>--` rule, rpi config.rs:150-162 `encode_cwd_dir_name`): strip
/// one leading `/` or `\`, then replace every `/`, `\`, `:` with `-`.
pub fn encode_cwd_dir_name(resolved_cwd: &str) -> String {
    let stripped = resolved_cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(resolved_cwd);
    let safe: String = stripped
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            _ => c,
        })
        .collect();
    format!("--{safe}--")
}

/// Expand a configured `settings.sessionDir` value (subagents
/// `expand_tilde_and_resolve`): `~` expansion, relative paths resolve
/// against the process cwd.
fn expand_tilde_and_resolve(configured: &str) -> PathBuf {
    normalize_path(configured)
}

/// Resolve the session storage directory the host would use for `cwd`
/// (subagents paths.rs:234-246 `resolve_parent_session_dir`):
/// `RPI_CODING_AGENT_SESSION_DIR` env > `settings.sessionDir` >
/// `<agentDir>/sessions/--<encoded cwd>--`.
pub fn resolve_session_dir(cwd: &Path, settings_session_dir: Option<&str>) -> PathBuf {
    if let Some(env_dir) = std::env::var_os(ENV_SESSION_DIR)
        && !env_dir.is_empty()
    {
        return normalize_path(&env_dir.to_string_lossy());
    }
    if let Some(configured) = settings_session_dir.filter(|s| !s.is_empty()) {
        return expand_tilde_and_resolve(configured);
    }
    get_agent_dir()
        .join("sessions")
        .join(encode_cwd_dir_name(&cwd.to_string_lossy()))
}

/// Whether a file stem matches the session-file shape
/// `<ISO ts>_<uuidv7>` (session_manager.rs:1045-1067). Filters out
/// subagents fork artifacts (`fork.jsonl`, `fork-N.jsonl`) and stray files
/// (TE-D34 mitigation).
fn is_session_file_stem(stem: &str) -> bool {
    if stem.starts_with("fork") {
        return false;
    }
    let Some((_, tail)) = stem.rsplit_once('_') else {
        return false;
    };
    // uuidv7: 36 chars, 8-4-4-4-12 hex groups.
    tail.len() == 36 && tail.matches('-').count() == 4 && {
        let groups: Vec<&str> = tail.split('-').collect();
        groups.len() == 5
            && [8usize, 4, 4, 4, 12]
                .iter()
                .zip(&groups)
                .all(|(want, group)| {
                    group.len() == *want && group.chars().all(|c| c.is_ascii_hexdigit())
                })
    }
}

/// Newest shape-valid `*.jsonl` in `dir` by mtime (subagents
/// `findLatestSessionFile` paths.rs:250-273 plus the TE-D34 stem filter);
/// `None` when the directory has none.
///
/// `since` is an mtime floor: files last modified before it are ignored.
/// This closes the new-session latch race (TE12 follow-up): the first
/// refresh tick can fire after `session_start` but before the new session
/// file exists on disk, and without the floor the mtime-newest file is the
/// PREVIOUS session's — which the sticky latch would then keep for the
/// whole session, showing the old session's totals. With the floor the
/// latch stays `None` until this session's file appears (retried on every
/// tick while `None`).
pub fn find_latest_session_file(dir: &Path, since: std::time::SystemTime) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if !path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(is_session_file_stem)
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified < since {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(best_time, _)| modified > *best_time)
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Session id = the uuidv7 tail of the session-file stem
/// (`session_manager.rs:314` `create_session_id = uuidv7_now()`).
pub fn session_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let (_, tail) = stem.rsplit_once('_')?;
    is_session_file_stem(stem).then(|| tail.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_dir_uses_the_host_platform_variable() {
        use std::ffi::OsString;
        let home = Some(OsString::from("/home/user"));
        let profile = Some(OsString::from("C:\\Users\\user"));
        #[cfg(windows)]
        assert_eq!(
            home_dir_from(home, profile),
            Some(PathBuf::from("C:\\Users\\user"))
        );
        #[cfg(not(windows))]
        assert_eq!(
            home_dir_from(home, profile),
            Some(PathBuf::from("/home/user"))
        );
        // An empty value falls through to None on each platform.
        assert_eq!(
            home_dir_from(Some(OsString::new()), Some(OsString::new())),
            None
        );
    }

    #[test]
    fn encode_cwd_dir_name_strips_leading_separator() {
        assert_eq!(encode_cwd_dir_name("/home/leven/dev"), "--home-leven-dev--");
        // `:` and `\` each map to `-` (per-character, host config.rs:150-162).
        assert_eq!(encode_cwd_dir_name("C:\\work"), "--C--work--");
        assert_eq!(encode_cwd_dir_name("/"), "----");
    }

    #[test]
    fn session_file_stem_shape() {
        let good = "2026-08-19T10-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        assert!(is_session_file_stem(good));
        // Fork artifacts (subagents) and stray names are rejected.
        assert!(!is_session_file_stem("fork"));
        assert!(!is_session_file_stem("fork-2"));
        assert!(!is_session_file_stem("notes"));
        assert!(!is_session_file_stem("2026-08-19_not-a-uuid"));
        // Wrong uuid group lengths.
        assert!(!is_session_file_stem(
            "2026-08-19_018f6a1e4c3b7abc8d2e9f0a1b2c3d4effff"
        ));
    }

    #[test]
    fn session_id_extraction() {
        let path = Path::new(
            "/tmp/sessions/--x--/2026-08-19T10-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e.jsonl",
        );
        assert_eq!(
            session_id_from_path(path).as_deref(),
            Some("018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e")
        );
        assert_eq!(session_id_from_path(Path::new("/tmp/fork.jsonl")), None);
    }

    #[test]
    fn find_latest_session_file_filters_by_shape_and_mtime() {
        let dir = std::env::temp_dir().join(format!("rpi-statusline-paths-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let newest = dir.join("2026-08-19T11-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e.jsonl");
        let older = dir.join("2026-08-19T10-00-00-000_11111111-2222-3333-4444-555555555555.jsonl");
        let fork = dir.join("fork-3.jsonl");
        std::fs::write(&older, b"{}").expect("write");
        std::fs::write(&fork, b"{}").expect("write");
        // Ensure mtime(newest) > mtime(older): write newest last after a
        // small delay (same-timestamp filesystems would tie).
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&newest, b"{}").expect("write");
        assert_eq!(
            find_latest_session_file(&dir, std::time::SystemTime::UNIX_EPOCH),
            Some(newest.clone()),
            "newest shape-valid file wins; fork artifacts skipped"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn find_latest_session_file_mtime_floor_excludes_previous_session() {
        // The new-session latch race (TE12 follow-up): at the first refresh
        // tick only the PREVIOUS session's file exists; the mtime floor
        // must keep it out, leaving the latch empty until this session's
        // file appears.
        let dir =
            std::env::temp_dir().join(format!("rpi-statusline-paths-floor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let previous =
            dir.join("2026-08-19T10-00-00-000_11111111-2222-3333-4444-555555555555.jsonl");
        let current =
            dir.join("2026-08-19T11-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e.jsonl");
        std::fs::write(&previous, b"{}").expect("write");
        // Backdate the previous session file by an hour.
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .append(true)
            .open(&previous)
            .expect("open")
            .set_modified(old_time)
            .expect("backdate mtime");
        let session_start = std::time::SystemTime::now();
        // Only the stale file exists → the floor excludes it.
        assert_eq!(
            find_latest_session_file(&dir, session_start),
            None,
            "previous-session file must be excluded by the mtime floor"
        );
        // This session's file appears → latched. The caller passes the
        // grace-adjusted floor (state.rs LATCH_MTIME_GRACE): file mtime
        // precision can trail `now()` by microseconds, and the host
        // creates the file slightly BEFORE emitting session_start.
        let floored = session_start - std::time::Duration::from_secs(2);
        std::fs::write(&current, b"{}").expect("write");
        assert_eq!(find_latest_session_file(&dir, floored), Some(current));
        std::fs::remove_dir_all(&dir).ok();
    }
}
