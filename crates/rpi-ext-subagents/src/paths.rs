//! Path resolution for the subagents extension (single module, coding-standards §10.1).
//!
//! Port of the path helpers this plugin needs from pi-subagents
//! `src/shared/utils.ts` + `src/shared/types.ts` @ v0.48.0 (56f97234), with the
//! ADR-0001 mapping applied: `~/.pi` → `~/.rpi`, `.pi` → `.rpi`,
//! `PI_*` → `RPI_*`. The plugin never reads `~/.pi` / `.pi`.
//!
//! Intentional differences: rpi's `RPI_CODING_AGENT_DIR` env replaces upstream
//! `PI_CODING_AGENT_DIR`; the project config dir name is the fixed `.rpi`
//! (upstream allows the host `piConfig.configDir` to override it — rpi has no
//! such override).

use std::path::{Path, PathBuf};

pub const ENV_AGENT_DIR: &str = "RPI_CODING_AGENT_DIR";
pub const ENV_SESSION_DIR: &str = "RPI_CODING_AGENT_SESSION_DIR";
pub const CONFIG_DIR_NAME: &str = ".rpi";
pub const PROJECT_SUBAGENTS_RELATIVE_DIR: &str = ".rpi/subagents";

/// Create `path` (and parents) with 0700 on unix — run/session/slot
/// directories hold task text, model output, and steer messages that other
/// local users have no business reading (upstream `mkdtempSync` semantics).
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Reject model-controlled strings before they are joined into filesystem
/// paths (upstream `sanitizeName`, agent-management.ts:96, strips hostile
/// characters at agent creation; rpi applies the guard at every join site —
/// agent names, run ids, reply ids, template names). A path component must
/// be non-empty, not `.`/`..`, and contain no separators or NUL.
pub fn ensure_safe_component(value: &str, what: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{what} cannot be empty."));
    }
    if value == "." || value == ".." {
        return Err(format!("{what} must be a plain name, not '{value}'."));
    }
    if value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err(format!(
            "{what} must not contain path separators: '{value}'."
        ));
    }
    Ok(())
}

/// `getAgentDir` equivalent (utils.ts:97-102, `PI_CODING_AGENT_DIR ?? ~/.pi/agent`
/// → `RPI_CODING_AGENT_DIR ?? ~/.rpi/agent`).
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

/// `getProjectConfigDir` (utils.ts:120-124): `<root>/.pi` → `<root>/.rpi`.
pub fn get_project_config_dir(project_root: &Path) -> PathBuf {
    project_root.join(CONFIG_DIR_NAME)
}

/// Home directory using the host's platform convention: `HOME` on Unix,
/// `USERPROFILE` on Windows (`rpi/src/config.rs::home_dir`). The plugin reads
/// the same settings file as the host; checking `HOME` first on Windows
/// diverged from the host/installer path (e.g. MSYS/Git Bash `HOME`).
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

/// `normalizePath` (utils/paths.ts): `~/…` expansion plus lexical cleanup.
/// The upstream implementation expands `~`, collapses `.`/`..` and duplicate
/// separators without touching symlinks; `PathBuf` components give the same
/// lexical result for the inputs this plugin produces.
pub fn normalize_path(input: &str) -> PathBuf {
    let expanded = if let Some(rest) = input.strip_prefix("~/") {
        match home_dir() {
            Some(home) => home.join(rest),
            None => PathBuf::from(rest),
        }
    } else if input == "~" {
        home_dir().unwrap_or_else(|| PathBuf::from("~"))
    } else {
        PathBuf::from(input)
    };
    let mut out = PathBuf::new();
    for component in expanded.components() {
        use std::path::Component;
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `expandTilde` equivalent used for `sessionDir` / `defaultSessionDir`
/// (executor 5930-5936): resolve `~` then make absolute against the process cwd.
pub fn expand_tilde_and_resolve(input: &str) -> PathBuf {
    let normalized = normalize_path(input);
    if normalized.is_absolute() {
        normalized
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(normalized)
    }
}

/// Temp scope id (`resolveTempScopeId`, types.ts:1977-2020). `uid-<uid>` on
/// unix (process.getuid is always available there), then USERNAME/USER/LOGNAME,
/// then HOME/USERPROFILE, then `shared`.
pub fn resolve_temp_scope_id() -> String {
    #[cfg(unix)]
    {
        // Safety: getuid never fails.
        let uid = unsafe { libc::getuid() };
        format!("uid-{uid}")
    }
    #[cfg(not(unix))]
    {
        for key in ["USERNAME", "USER", "LOGNAME"] {
            if let Some(value) = std::env::var(key).ok().filter(|v| !v.is_empty()) {
                return format!("user-{}", sanitize_temp_scope_segment(&value));
            }
        }
        if let Some(home) = home_dir() {
            return format!(
                "home-{}",
                sanitize_temp_scope_segment(&home.to_string_lossy())
            );
        }
        "shared".to_string()
    }
}

#[cfg_attr(unix, allow(dead_code))]
fn sanitize_temp_scope_segment(value: &str) -> String {
    // types.ts:1969-1975: collapse non [A-Za-z0-9._-] runs to `-`, trim edge
    // dashes, fall back to `unknown`.
    let mut out = String::new();
    let mut in_run = false;
    for c in value.trim().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn temp_dir() -> PathBuf {
    std::env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("TEMP").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// `TEMP_ROOT_DIR` (types.ts:2024): `<tmp>/pi-subagents-<scope>` →
/// `<tmp>/rpi-subagents-<scope>`.
pub fn temp_root_dir() -> PathBuf {
    temp_dir().join(format!("rpi-subagents-{}", resolve_temp_scope_id()))
}

/// `TEMP_ARTIFACTS_DIR` (types.ts:2028).
pub fn temp_artifacts_dir() -> PathBuf {
    temp_root_dir().join("artifacts")
}

/// `getProjectSubagentsDir` (artifacts.ts:133-135) with the ADR-0001 root swap.
pub fn get_project_subagents_dir(cwd: &Path) -> PathBuf {
    cwd.join(PROJECT_SUBAGENTS_RELATIVE_DIR)
}

/// `getProjectArtifactsDir` (artifacts.ts:137-139).
pub fn get_project_artifacts_dir(cwd: &Path) -> PathBuf {
    get_project_subagents_dir(cwd).join("artifacts")
}

/// Encode a resolved cwd into the session subdirectory name, mirroring the
/// host rule (rpi `config.rs:150-162`, session-manager.ts:476-481): strip one
/// leading `/`, replace `/`, `\`, `:` with `-`, wrap in `--…--`.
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

/// Resolve the parent session storage directory the host would use for `cwd`:
/// `RPI_CODING_AGENT_SESSION_DIR` env > `settings.sessionDir` (plugin reads the
/// same two settings files, project wins) > `<agentDir>/sessions/--<cwd>--`.
///
/// The plugin cannot ask the host for its session file (no ABI method; TE04
/// must not change rpi-ext-host), so fresh/fork session roots and the parent
/// session lookup are derived from this deterministic layout instead of
/// `ctx.sessionManager` upstream uses. See TE04 deviation TE-D16.
pub fn resolve_parent_session_dir(cwd: &Path, settings_session_dir: Option<&str>) -> PathBuf {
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

/// `findLatestSessionFile` (utils.ts:268-282) + TE-D16 hardening (V13-02):
/// newest shape-valid `*.jsonl` in `dir` by mtime, floored at `since`
/// (files older than the floor never compete); `None` when the directory
/// has none.
///
/// This is now the **fallback** path only — `parent_session` (lib.rs)
/// prefers the authoritative `ctx.sessionFile` (ADR-0022) and reaches here
/// when the host call is unavailable. The `since` mtime floor closes the
/// new-session race (the current session's file may not exist on disk yet;
/// without the floor the mtime-newest file is the PREVIOUS session's) and
/// `is_session_file_stem` prevents subagents' own fresh `fork*` artifacts
/// from winning the "newest" race — the same hardening statusline applied
/// (rpi-ext-statusline `paths.rs find_latest_session_file`); the two crates
/// mirror the host layout independently, no shared code.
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
        let Ok(meta) = entry.metadata() else {
            continue;
        };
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

/// Whether a file stem matches the session-file shape `<ISO ts>_<uuidv7>`
/// (host `session_manager.rs:1045-1067`), filtering out subagents' own
/// fork artifacts (`fork.jsonl`, `fork-N.jsonl`) and stray files — the
/// TE-D16 stem filter (V13-02 FR-B R2). Same predicate as
/// rpi-ext-statusline `paths.rs is_session_file_stem` (mirrored layout,
/// no shared code).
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

/// Session id = the uuidv7 tail of the session-file stem (host
/// `session_manager.rs:314` `create_session_id = uuidv7_now()`); used by the
/// fallback path when the authoritative `ctx.sessionFile` is unavailable.
pub fn session_id_from_path(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let (_, tail) = stem.rsplit_once('_')?;
    is_session_file_stem(stem).then(|| tail.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_scope_segment_sanitizes_like_upstream() {
        assert_eq!(sanitize_temp_scope_segment("leven"), "leven");
        assert_eq!(sanitize_temp_scope_segment("a b!!c"), "a-b-c");
        assert_eq!(sanitize_temp_scope_segment("---"), "unknown");
        assert_eq!(sanitize_temp_scope_segment(""), "unknown");
    }

    #[test]
    fn encode_cwd_dir_name_matches_host_rule() {
        assert_eq!(encode_cwd_dir_name("/home/x/repo"), "--home-x-repo--");
        assert_eq!(encode_cwd_dir_name("C:\\dev\\repo"), "--C--dev-repo--");
    }

    #[test]
    fn safe_component_rejects_traversal_shapes() {
        assert!(ensure_safe_component("worker", "Agent name").is_ok());
        assert!(ensure_safe_component("a-b_2.x", "Agent name").is_ok());
        for hostile in ["", ".", "..", "../evil", "a/b", "a\\b", "..\\evil"] {
            assert!(
                ensure_safe_component(hostile, "Agent name").is_err(),
                "{hostile:?} should be rejected"
            );
        }
    }

    #[test]
    fn normalize_path_expands_tilde_and_dots() {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        let p = normalize_path("~/a/./b/../c");
        assert_eq!(p, home.join("a/c"));
    }

    // ---- V13-02: stem shape + mtime floor (fallback hardening) ---------

    #[test]
    fn session_file_stem_shape_matrix() {
        let good = "2026-08-19T10-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        assert!(is_session_file_stem(good));
        // Fork artifacts (subagents' own) and stray names are rejected — the
        // audit surface 2 (a fresh fork file must not win the newest race).
        assert!(!is_session_file_stem("fork"));
        assert!(!is_session_file_stem("fork-2"));
        assert!(!is_session_file_stem("notes"));
        assert!(!is_session_file_stem("2026-08-19_not-a-uuid"));
        // Wrong uuid group lengths / no separator.
        assert!(!is_session_file_stem(
            "2026-08-19_018f6a1e4c3b7abc8d2e9f0a1b2c3d4effff"
        ));
        assert!(!is_session_file_stem(
            "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e"
        ));
    }

    #[test]
    fn session_id_extraction_from_path() {
        let path = Path::new(
            "/tmp/sessions/--x--/2026-08-19T10-00-00-000_018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e.jsonl",
        );
        assert_eq!(
            session_id_from_path(path).as_deref(),
            Some("018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e")
        );
        assert_eq!(session_id_from_path(Path::new("/tmp/fork.jsonl")), None);
    }

    /// Writes a session file with a backdated mtime (same trick statusline
    /// paths.rs tests use) and returns its path.
    fn write_session_file(dir: &Path, stem: &str, mtime_age_secs: u64) -> PathBuf {
        let path = dir.join(format!("{stem}.jsonl"));
        std::fs::write(&path, "{\"type\":\"session\"}\n").unwrap();
        let age = std::time::SystemTime::now() - std::time::Duration::from_secs(mtime_age_secs);
        let file = std::fs::File::open(&path).unwrap();
        file.set_modified(age).unwrap();
        path
    }

    #[test]
    fn find_latest_session_file_applies_mtime_floor() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Floor = 1h ago: the 2h-old previous-session file is below it, the
        // 1s-old fresh file is above it.
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);

        let uuid = "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        let old = write_session_file(&dir, &format!("2026-08-19T00-00-00-000_{uuid}"), 7200);
        // The previous session's file (older than the floor) never wins.
        assert_eq!(find_latest_session_file(&dir, since), None);
        // A file inside the grace window is accepted.
        let fresh = write_session_file(&dir, &format!("2026-08-19T01-00-00-000_{uuid}"), 1);
        assert_eq!(
            find_latest_session_file(&dir, since).as_deref(),
            Some(fresh.as_path())
        );
        // The older file is unreachable while the fresh one exists.
        assert_eq!(
            find_latest_session_file(&dir, since).as_deref(),
            Some(fresh.as_path())
        );
        assert_ne!(old, fresh);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_latest_session_file_excludes_fork_and_stray_stems() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-paths2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let since = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let uuid = "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        let session = write_session_file(&dir, &format!("2026-08-19T01-00-00-000_{uuid}"), 1);
        // Fresh fork artifacts / stray names must never win (audit #2 surface).
        let fork = write_session_file(&dir, "fork-2", 0);
        let stray = write_session_file(&dir, "notes", 0);
        assert_eq!(
            find_latest_session_file(&dir, since).as_deref(),
            Some(session.as_path())
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_ne!(fork, stray);
    }
}
