//! Port of `packages/coding-agent/src/core/package-manager.ts` @ pi 0.84.1+
//! (4181f66) — package sources (npm/git/local), install/remove, settings
//! persistence, identity dedupe, `package.json#rpi` manifests (via
//! `pi-manifest.ts`), resource
//! filters, and the package slice of `resolve()`.
//!
//! Boundary with T09: top-level settings entries and auto-discovery of
//! `resolve()` (package-manager.ts:919-953, :2303-2467) live in
//! `resource_loader.rs` / `skills.rs`; this module resolves **package**
//! resources only (origin `"package"`, precedence rank 4) and feeds the
//! `PackageResourcePaths` input port of the resource loader. Session-startup
//! wiring of [`DefaultPackageManager::resolve`] is a later T14 wave.
//!
//! Update orchestration (`update`, `checkForAvailableUpdates`,
//! `updateConfiguredSources`, concurrency-4 scheduling) lands in W3; the
//! per-package update machinery (`update_git` / `ensure_git_ref` reconcile,
//! `get_latest_npm_version` with
//! maxSatisfying) is implemented here already.
//!
//! Intentional differences:
//! - `.pi` → `.rpi`, `PI_` → `RPI_` (ADR-0001).
//! - Command execution goes through the injectable [`PackageCommandRunner`]
//!   trait (tests use a fake runner; no network in tests). The default
//!   [`SystemPackageCommandRunner`] is synchronous `std::process`; upstream
//!   async/sync spawn pairs collapse into `run` / `run_capture`.
//! - `getEnv()` (package-manager.ts:6-23) is a Bun runtime workaround;
//!   `std::process::Command` inherits the parent environment by default.
//! - npm semver uses the `semver` crate with an npm-syntax translation
//!   layer (`||` unions, `x` wildcards, partial versions, hyphen ranges).
//!   Exotic range forms that do not translate are treated as "no valid
//!   range" (deviation D-04x).
//! - The legacy global npm root lookup (`npm root -g` / pnpm) is not
//!   cached; upstream's `globalNpmRoot` memo is a pure performance
//!   optimization.
//! - `markPathIgnoredByCloudSync` (paths.ts:103-118) runs best-effort
//!   directly (not through the runner) and ignores all errors, like
//!   upstream's fire-and-forget `spawnProcessSync` calls.
//! - Directory walks reuse the `ignore`-crate walker configuration of
//!   `resource_loader.rs`/`skills.rs` and yield sorted (deterministic)
//!   order; upstream emits raw `readdir` order (filesystem-dependent).
//! - Manifest glob entries (`collectFilesFromManifestEntries`,
//!   package-manager.ts:2263-2278) use the built-in glob matcher of
//!   `skills.rs` instead of the `glob` package's `globSync`.
//! - The managed npm root sentinel `package.json` keeps the upstream
//!   literal name `rpi-extensions` (invisible implementation detail; upstream
//! - Rpi-specific addition (extension-distribution design §7, documented
//!   in [`crate::core::extension_registry`]): two new package sources —
//!   bare `<name>[@<range>]` (revpi.dev registry) and
//!   `github:<owner>/<repo>[@<tag>]` (release artifact) — install into the
//!   extension discovery roots with sha256 verification and an L0
//!   confirmation gate. They never auto-install from `resolve()` and never
//!   touch the network in offline mode.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ignore::WalkBuilder;
use serde_json::Value;
use sha2::Digest;

use crate::config;
use crate::core::deprecated_extensions;
use crate::core::download::{DownloadEvent, DownloadObserver, NoopDownloadObserver};
use crate::core::extension_registry::{
    self, ExtensionInstallInfo, ExtensionKind, GithubReleaseSource, IntegrityLevel, RegistryIndex,
    RegistrySource, RegistryTransport,
};
use crate::core::git_url::{GitSource, parse_git_url};
use crate::core::self_update::parse_sha256_sidecar;
#[cfg(test)]
use crate::core::self_update::sha256_hex;
use crate::core::settings_manager::{
    PackageSource, PackageSourceFilter, Settings, SettingsManager,
};
use crate::core::skills::{
    self, SkillDiscoveryMode, SourceOrigin, SourceScope, apply_patterns, collect_skill_entries,
    glob_match, is_enabled_by_overrides, lexical_relative, match_candidates,
    matches_any_exact_pattern, matches_any_pattern, split_patterns,
};
use crate::core::version_check::{UpdateChannel, channel_of_version, is_newer_package_version};
use crate::core::windows_update;
use crate::tools::path_utils::resolve_path;

/// `NETWORK_TIMEOUT_MS` (package-manager.ts:38).
pub const NETWORK_TIMEOUT: Duration = Duration::from_millis(10_000);
/// `UPDATE_CHECK_CONCURRENCY` (package-manager.ts:39) — consumed by W3.
pub const UPDATE_CHECK_CONCURRENCY: usize = 4;

/// A fully resolved registry/`github:` install (design §7.2 steps 1–4 for
/// the registry channel, release enumeration for `github:`), ready for the
/// download → verify → materialize steps.
#[derive(Debug, Clone)]
struct ResolvedArtifactInstall {
    info: ExtensionInstallInfo,
    /// Download URLs in fallback order (GitHub direct, then site mirror).
    download_urls: Vec<String>,
    /// `<file>.sha256` sidecar URLs, same order (github: channel only).
    sidecar_urls: Vec<String>,
    /// Registry channel: the index-pinned sha256 of the artifact.
    index_sha256: Option<String>,
}

/// `isOfflineModeEnabled` (package-manager.ts:42-46).
///
/// Divergence: upstream reads `Boolean(getEnv().PI_OFFLINE)` (any non-empty
/// value is offline), but `main.ts:476` gates the same flag through
/// `isTruthyEnvFlag` — upstream is internally inconsistent. We follow the
/// `main.ts` semantics (`1`/`true`/`yes`, case-insensitive) via the shared
/// [`environment::is_truthy_env_flag`] helper. (D-040 addendum)
pub fn is_offline_mode_enabled() -> bool {
    crate::core::environment::is_truthy_env_flag(std::env::var(config::ENV_OFFLINE).ok().as_deref())
}

// ---------------------------------------------------------------------------
// npm semver helpers (semver package: valid / validRange / satisfies /
// maxSatisfying / rcompare)
// ---------------------------------------------------------------------------

/// `semver.valid` (strict): trims whitespace, allows one leading `v`.
fn parse_npm_version(version: &str) -> Option<semver::Version> {
    let trimmed = version.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    semver::Version::parse(stripped).ok()
}

/// `isExactNpmVersion` (package-manager.ts:48-50).
fn is_exact_npm_version(version: Option<&str>) -> bool {
    parse_npm_version(version.unwrap_or("")).is_some()
}

/// Translate one npm range comparator token to Rust `semver` syntax.
/// Returns `None` for forms that do not translate (treated as "no valid
/// range", matching upstream's `validRange(...) ?? undefined` fallback).
fn translate_range_token(token: &str) -> Option<String> {
    if token.is_empty() || token == "*" || token == "x" || token == "X" {
        return Some(String::new());
    }
    let index = token.find(|c: char| c.is_ascii_digit())?;
    let (op, rest) = (&token[..index], &token[index..]);
    if !matches!(op, "" | "=" | "v" | "^" | "~" | ">" | ">=" | "<" | "<=") {
        return None;
    }
    let segments: Vec<&str> = rest.split('.').collect();
    if segments.len() > 3 || segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    let is_wildcard = |s: &str| s == "x" || s == "X" || s == "*";
    let wildcard_at = segments.iter().position(|s| is_wildcard(s));
    let numeric_ok = segments
        .iter()
        .all(|s| is_wildcard(s) || s.chars().all(|c| c.is_ascii_digit()));
    if !numeric_ok {
        // Prerelease/build forms pass through only for exact operators.
        if matches!(op, "" | "=" | "v") && parse_npm_version(rest).is_some() {
            return Some(format!("={}", rest.trim_start_matches('v')));
        }
        return None;
    }
    if let Some(wild) = wildcard_at {
        // `1.x` / `1.2.*` style. npm semantics: `^1.x` = `^1`, `~1.x` =
        // `~1`, `>=1.x` = `>=1.0.0`, bare `1.x` = `1.*`.
        let kept: Vec<&str> = segments[..wild].to_vec();
        match op {
            "" => {
                if kept.is_empty() {
                    Some(String::new())
                } else {
                    Some(format!("{}.*", kept.join(".")))
                }
            }
            "^" | "~" => Some(format!("{op}{}", kept.join("."))),
            ">=" | ">" | "<=" | "<" | "=" | "v" => {
                let mut padded: Vec<String> = kept.iter().map(|s| s.to_string()).collect();
                while padded.len() < 3 {
                    padded.push("0".to_string());
                }
                let op = if op == "v" { "=" } else { op };
                Some(format!("{}{}", op, padded.join(".")))
            }
            _ => None,
        }
    } else {
        match (op, segments.len()) {
            // Bare partials: npm `1.2` = `>=1.2.0 <1.3.0`, `1` = `>=1.0.0 <2.0.0`.
            ("", 1) | ("v", 1) => Some(format!(
                ">={}.0.0, <{}.0.0",
                segments[0],
                segments[0].parse::<u64>().ok()? + 1
            )),
            ("", 2) | ("v", 2) => Some(format!(
                ">={}.{}.0, <{}.{}.0",
                segments[0],
                segments[1],
                segments[0],
                segments[1].parse::<u64>().ok()? + 1
            )),
            ("", 3) | ("v", 3) => Some(format!("={}", segments.join("."))),
            _ => Some(format!("{op}{rest}")),
        }
    }
}

/// `validRange` (npm syntax) → Rust `semver::VersionReq` alternatives
/// (`||`-separated). `None` when the range does not translate.
fn npm_range_reqs(range: &str) -> Option<Vec<semver::VersionReq>> {
    let mut reqs = Vec::new();
    for alternative in range.split("||") {
        let tokens: Vec<&str> = alternative.split_whitespace().collect();
        let mut comparators: Vec<String> = Vec::new();
        let mut index = 0;
        while index < tokens.len() {
            if tokens[index] == "-" {
                return None;
            }
            // Hyphen range: `1.2.3 - 2.0.0` (full versions only).
            if index + 2 < tokens.len() && tokens[index + 1] == "-" {
                let from = parse_npm_version(tokens[index])?;
                let to = parse_npm_version(tokens[index + 2])?;
                comparators.push(format!(">={from}"));
                comparators.push(format!("<={to}"));
                index += 3;
                continue;
            }
            let comparator = translate_range_token(tokens[index])?;
            if !comparator.is_empty() {
                comparators.push(comparator);
            }
            index += 1;
        }
        let joined = if comparators.is_empty() {
            "*".to_string()
        } else {
            comparators.join(", ")
        };
        reqs.push(semver::VersionReq::parse(&joined).ok()?);
    }
    Some(reqs)
}

/// `getNpmVersionRange` (package-manager.ts:52-54): the raw range string
/// when it is a valid npm range.
fn get_npm_version_range(version: Option<&str>) -> Option<String> {
    let version = version?;
    if npm_range_reqs(version).is_some() {
        Some(version.to_string())
    } else {
        None
    }
}

/// `semver.satisfies(version, range)`.
fn npm_satisfies(version: &str, range: &str) -> bool {
    let Some(version) = parse_npm_version(version) else {
        return false;
    };
    match npm_range_reqs(range) {
        Some(reqs) => reqs.iter().any(|req| req.matches(&version)),
        None => false,
    }
}

/// `semver.maxSatisfying(versions, range)`; `None` range = highest version
/// (`[...versions].sort(rcompare)[0]`). Returns the original input string.
fn npm_max_satisfying(versions: &[String], range: Option<&str>) -> Option<String> {
    match range {
        Some(range) => {
            let reqs = npm_range_reqs(range)?;
            versions
                .iter()
                .filter_map(|v| parse_npm_version(v).map(|parsed| (v, parsed)))
                .filter(|(_, parsed)| reqs.iter().any(|req| req.matches(parsed)))
                .max_by(|(_, a), (_, b)| a.cmp(b))
                .map(|(original, _)| original.clone())
        }
        None => versions
            .iter()
            .filter_map(|v| parse_npm_version(v).map(|parsed| (v, parsed)))
            .max_by(|(_, a), (_, b)| a.cmp(b))
            .map(|(original, _)| original.clone()),
    }
}

// ---------------------------------------------------------------------------
// Command runner (runCommand / runCommandCapture / runCommandSync,
// package-manager.ts:2555-2649)
// ---------------------------------------------------------------------------

/// One command invocation (upstream `{cwd, timeoutMs, env}` options).
#[derive(Debug, Clone)]
pub struct CommandRequest {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub timeout: Option<Duration>,
    /// Extra environment entries merged over the inherited environment
    /// (e.g. `GIT_TERMINAL_PROMPT=0`).
    pub extra_env: Vec<(String, String)>,
}

impl CommandRequest {
    pub fn new(command: &str, args: &[&str]) -> Self {
        CommandRequest {
            command: command.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            timeout: None,
            extra_env: Vec::new(),
        }
    }

    pub fn with_cwd(mut self, cwd: &Path) -> Self {
        self.cwd = Some(cwd.to_path_buf());
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.extra_env.push((key.to_string(), value.to_string()));
        self
    }

    /// `${command} ${args.join(" ")}` (upstream error prefix shape).
    ///
    /// URL userinfo (`scheme://user:token@host`) is redacted before display:
    /// upstream echoes the raw argv, but rpi's red line forbids credentials
    /// in error messages (this string surfaces in CLI errors and could be
    /// persisted into logs). Execution still uses the unredacted args.
    pub fn display(&self) -> String {
        let args = self
            .args
            .iter()
            .map(|arg| redact_url_userinfo(arg))
            .collect::<Vec<_>>();
        format!("{} {}", self.command, args.join(" "))
    }
}

/// Replace `scheme://userinfo@` with `scheme://***@` in a single argument.
/// Only rewrites when the userinfo part actually contains a `:` (a password/
/// token is present); bare `user@host` logins are left untouched.
fn redact_url_userinfo(arg: &str) -> String {
    let Some(scheme_end) = arg.find("://") else {
        return arg.to_string();
    };
    let rest = &arg[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return arg.to_string();
    };
    if !authority[..at].contains(':') {
        return arg.to_string();
    }
    let host_start = scheme_end + 3 + at + 1;
    format!("{}://***@{}", &arg[..scheme_end], &arg[host_start..])
}

/// Injectable command execution (upstream `spawnProcess` call sites). The
/// CLI uses [`SystemPackageCommandRunner`]; tests inject a fake.
pub trait PackageCommandRunner: Send + Sync {
    /// `runCommand`: stdio inherited; `Ok` on exit code 0.
    fn run(&self, request: &CommandRequest) -> Result<(), String>;
    /// `runCommandCapture` / `runCommandSync`: captured, trimmed stdout on
    /// exit code 0.
    fn run_capture(&self, request: &CommandRequest) -> Result<String, String>;
}

/// Default runner: real processes via `std::process`.
pub struct SystemPackageCommandRunner;

impl PackageCommandRunner for SystemPackageCommandRunner {
    fn run(&self, request: &CommandRequest) -> Result<(), String> {
        let mut command = std::process::Command::new(&request.command);
        command.args(&request.args);
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &request.extra_env {
            command.env(key, value);
        }
        // stdio inherited, like upstream's headless `"inherit"` branch.
        let status = command.spawn().map_err(|e| e.to_string())?;
        match status.wait_with_output() {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(format!(
                "{} failed with code {}",
                request.display(),
                output
                    .status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".to_string())
            )),
            Err(e) => Err(e.to_string()),
        }
    }

    fn run_capture(&self, request: &CommandRequest) -> Result<String, String> {
        use std::io::Read;
        let mut command = std::process::Command::new(&request.command);
        command
            .args(&request.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &request.extra_env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        // Drain both pipes on threads so a full pipe buffer cannot block
        // the child while we poll for the timeout.
        let stdout_reader = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                buffer
            })
        });
        let stderr_reader = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buffer = Vec::new();
                let _ = pipe.read_to_end(&mut buffer);
                buffer
            })
        });
        let deadline = request.timeout.map(|t| std::time::Instant::now() + t);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "{} timed out after {}ms",
                            request.display(),
                            request.timeout.map(|t| t.as_millis()).unwrap_or(0)
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        let stdout = stdout_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr = stderr_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stdout = String::from_utf8_lossy(&stdout).into_owned();
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        if status.success() {
            return Ok(stdout.trim().to_string());
        }
        let exit_status = match status.code() {
            Some(code) => format!("code {code}"),
            None => "signal unknown".to_string(),
        };
        let detail = if stderr.is_empty() { stdout } else { stderr };
        Err(format!(
            "{} failed with {}: {}",
            request.display(),
            exit_status,
            detail
        ))
    }
}

// ---------------------------------------------------------------------------
// Progress events (package-manager.ts:78-85)
// ---------------------------------------------------------------------------

/// `ProgressEvent["type"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    Start,
    Progress,
    Complete,
    Error,
    /// A changed package outcome, outside the start/complete pairing.
    Result,
}

/// `ProgressEvent["action"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressAction {
    Install,
    Remove,
    Update,
    Clone,
    Pull,
}

/// `ProgressEvent` (package-manager.ts:78-83).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    pub kind: ProgressKind,
    pub action: ProgressAction,
    pub source: String,
    pub message: Option<String>,
}

type ProgressCallback = Box<dyn Fn(&ProgressEvent) + Send + Sync>;

// ---------------------------------------------------------------------------
// Two-phase update plan (V18-12 FR-D, rpi-own)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePlanAction {
    Update,
    UpToDate,
    /// Local source: present but not managed by `update`.
    Local,
    /// Discovered install without a settings entry.
    Untracked,
    /// Deliberately skipped (pinned npm, deprecated extension, ...).
    Skipped,
    /// Resolution failed; the run continues with the other sources.
    Error,
}

/// One resolved update-plan row. `resolved` caches the registry/`github:`
/// artifact lookup so [`DefaultPackageManager::apply_update_plan`] does not
/// repeat the index/release request.
#[derive(Debug, Clone)]
pub struct UpdatePlanEntry {
    pub source: String,
    pub current: Option<String>,
    pub target: Option<String>,
    pub kind: &'static str,
    pub action: UpdatePlanAction,
    pub note: Option<String>,
    /// An exact `--version` pin (downgrade/reinstall allowed).
    pub pinned: bool,
    scope: SourceScope,
    npm: Option<NpmUpdateTarget>,
    git: Option<GitUpdateEntry>,
    resolved: Option<ResolvedArtifactInstall>,
}

impl UpdatePlanEntry {
    /// One plan-table line (R3.10.9). Pure so the CLI and tests share the
    /// exact wording.
    pub fn plan_line(&self) -> String {
        let pinned = if self.pinned { ", pinned" } else { "" };
        match self.action {
            UpdatePlanAction::Update => {
                let current = self.current.as_deref().unwrap_or("not installed");
                let target = self.target.as_deref().unwrap_or("latest");
                format!(
                    "  {} {current} → {target}  ({}{pinned})",
                    self.source, self.kind
                )
            }
            UpdatePlanAction::UpToDate => match &self.note {
                Some(note) => format!("  {} - up to date ({}): {note}", self.source, self.kind),
                None => format!("  {} - up to date ({})", self.source, self.kind),
            },
            UpdatePlanAction::Local => format!(
                "  {} - {}",
                self.source,
                self.note.as_deref().unwrap_or("local (not managed)")
            ),
            UpdatePlanAction::Untracked => format!(
                "  {} - {}",
                self.source,
                self.note.as_deref().unwrap_or("untracked")
            ),
            UpdatePlanAction::Skipped => format!(
                "  {} - {}",
                self.source,
                self.note.as_deref().unwrap_or("skipped")
            ),
            UpdatePlanAction::Error => format!(
                "  {} - resolution failed: {}",
                self.source,
                self.note.as_deref().unwrap_or("unknown error")
            ),
        }
    }

    pub fn update_result_message(&self, previous: Option<&str>, next: Option<&str>) -> String {
        let format = |value: Option<&str>| match value {
            Some(value) if self.kind == "git" => value.chars().take(7).collect::<String>(),
            Some(value) => value.to_owned(),
            None => "(none)".to_owned(),
        };
        let scope = if self.scope == SourceScope::Project {
            " (project)"
        } else {
            ""
        };
        format!(
            "{}{} {} -> {}",
            self.source,
            scope,
            format(previous),
            format(next)
        )
    }

    /// Downgrade warning text, if this row moves backwards (an exact pin).
    pub fn downgrade_warning(&self) -> Option<String> {
        if self.action != UpdatePlanAction::Update {
            return None;
        }
        let (Some(current), Some(target)) = (&self.current, &self.target) else {
            return None;
        };
        if is_newer_package_version(current, target) {
            Some(format!(
                "Warning: {} will be downgraded from {current} to {target}{}.",
                self.source,
                if self.pinned { " (pinned)" } else { "" }
            ))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct UpdatePlan {
    pub entries: Vec<UpdatePlanEntry>,
}

impl UpdatePlan {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let mut updates = 0;
        let mut up_to_date = 0;
        let mut skipped = 0;
        for entry in &self.entries {
            match entry.action {
                UpdatePlanAction::Update => updates += 1,
                UpdatePlanAction::UpToDate => up_to_date += 1,
                UpdatePlanAction::Local
                | UpdatePlanAction::Untracked
                | UpdatePlanAction::Skipped => skipped += 1,
                UpdatePlanAction::Error => {}
            }
        }
        (updates, up_to_date, skipped)
    }
}

/// Result counts for the post-update summary (R3.10.9).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateApplySummary {
    pub updated: usize,
    pub up_to_date: usize,
    pub skipped: usize,
    pub failed: usize,
}

// ---------------------------------------------------------------------------
// Package sources (package-manager.ts:127-141, parseSource :1435-1460)
// ---------------------------------------------------------------------------

/// `NpmSource` (package-manager.ts:127-134).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmSource {
    pub spec: String,
    pub name: String,
    pub version: Option<String>,
    pub range: Option<String>,
    pub pinned: bool,
}

/// `ParsedSource` (package-manager.ts:141). `Registry` / `GithubRelease`
/// are rpi-specific additions (extension-distribution design §7.1): bare
/// `<name>[@<range>]` resolves against the revpi.dev registry index, and
/// `github:<owner>/<repo>[@<tag>]` installs a GitHub Release artifact
/// directly (distinct from the `git:` clone channel).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSource {
    Npm(NpmSource),
    Git(GitSource),
    Local(String),
    Registry(RegistrySource),
    GithubRelease(GithubReleaseSource),
}

/// `isLocalPath` (utils/paths.ts:41-56). `builtin:<name>` names no file
/// (paths.ts:50-65, V16-13 FR-B).
fn is_local_path(value: &str) -> bool {
    let trimmed = value.trim();
    !(trimmed.starts_with("npm:")
        || trimmed.starts_with("git:")
        || trimmed.starts_with("github:")
        || trimmed.starts_with("http:")
        || trimmed.starts_with("https:")
        || trimmed.starts_with("ssh:")
        || trimmed.starts_with("builtin:"))
}

/// `parseNpmSpec` (package-manager.ts:1720-1728):
/// `/^(@?[^@]+(?:\/[^@]+)?)(?:@(.+))?$/`.
fn parse_npm_spec(spec: &str) -> (String, Option<String>) {
    let separator = spec
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '@')
        .map(|(i, _)| i);
    match separator {
        Some(index) if index + 1 < spec.len() => (
            spec[..index].to_string(),
            Some(spec[index + 1..].to_string()),
        ),
        // No match (or empty version): upstream falls back to the raw spec.
        _ => (spec.to_string(), None),
    }
}

/// `parseSource` (package-manager.ts:1435-1460): `npm:` prefix → local
/// path check → git URL → local fallback. Bare names are local paths.
///
/// Rpi-specific extension (extension-distribution design §7.1), checked
/// before the local-path branch:
/// - `github:<owner>/<repo>[@<tag>]` → [`ParsedSource::GithubRelease`]
///   (release-artifact install, not a `git:` clone);
/// - bare `<name>[@<range>]` matching the registry grammar →
///   [`ParsedSource::Registry`] — unless the string is an existing path,
///   which keeps its upstream local-source meaning (the check is against
///   the process cwd, like every other relative-path consumer of the
///   parsed result).
pub fn parse_source(source: &str) -> ParsedSource {
    if let Some(spec) = source.strip_prefix("npm:") {
        let spec = spec.trim();
        let (name, version) = parse_npm_spec(spec);
        return ParsedSource::Npm(NpmSource {
            spec: spec.to_string(),
            name,
            pinned: is_exact_npm_version(version.as_deref()),
            range: get_npm_version_range(version.as_deref()),
            version,
        });
    }

    if let Some(github) = extension_registry::parse_github_release_source(source) {
        return ParsedSource::GithubRelease(github);
    }

    if let Some(registry) = extension_registry::parse_registry_source(source)
        && !Path::new(source).exists()
    {
        return ParsedSource::Registry(registry);
    }

    if is_local_path(source) {
        return ParsedSource::Local(source.to_string());
    }

    if let Some(git) = parse_git_url(source) {
        return ParsedSource::Git(git);
    }

    ParsedSource::Local(source.to_string())
}

// ---------------------------------------------------------------------------
// Public result types
// ---------------------------------------------------------------------------

/// `MissingSourceAction` (package-manager.ts:76).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingSourceAction {
    Install,
    Skip,
    Error,
}

/// `ConfiguredPackage` (package-manager.ts:94-99), plus the rpi-specific
/// `untracked` flag: installed extensions discovered in the install roots
/// without a settings entry are listed so users can see why `rpi remove`
/// does not manage them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredPackage {
    pub source: String,
    pub scope: SourceScope,
    pub filtered: bool,
    pub untracked: bool,
    pub installed_path: Option<PathBuf>,
}

/// `PackageUpdate` (package-manager.ts:87-92) — produced by the W3 update
/// check; defined here so the per-package check functions have their type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageUpdate {
    pub source: String,
    pub display_name: String,
    pub kind: PackageUpdateKind,
    pub scope: SourceScope,
}

/// `PackageUpdate["type"]`, plus the rpi-specific artifact channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageUpdateKind {
    Npm,
    Git,
    Registry,
    GithubRelease,
}

/// `ConfiguredUpdateSource` (package-manager.ts, `update` locals), plus
/// the rpi-specific `tracked` flag: `false` for extensions discovered in
/// the install roots without a settings `packages` entry (they update
/// best-effort; see [`DefaultPackageManager::update`]).
#[derive(Debug, Clone)]
struct ConfiguredUpdateSource {
    source: String,
    scope: SourceScope,
    tracked: bool,
}

/// `NpmUpdateTarget` (package-manager.ts, `updateConfiguredSources` locals).
#[derive(Debug, Clone)]
struct NpmUpdateTarget {
    scope: SourceScope,
    parsed: NpmSource,
}

/// `GitUpdateTarget` entry shape (package-manager.ts,
/// `updateConfiguredSources` locals).
#[derive(Debug, Clone)]
struct GitUpdateEntry {
    scope: SourceScope,
    parsed: GitSource,
}

/// `runWithConcurrency` (package-manager.ts:1646-1668): a worker pool over
/// scoped threads (the manager methods are synchronous, unlike upstream's
/// promises). Results keep task order; the first error in task order
/// aborts (upstream rejects with the temporally first one).
fn run_with_concurrency<T, F>(tasks: Vec<F>, limit: usize) -> Result<Vec<T>, String>
where
    T: Send,
    F: FnOnce() -> Result<T, String> + Send,
{
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let worker_count = limit.max(1).min(tasks.len());
    let tasks: Vec<Mutex<Option<F>>> = tasks
        .into_iter()
        .map(|task| Mutex::new(Some(task)))
        .collect();
    let results: Vec<Mutex<Option<Result<T, String>>>> =
        (0..tasks.len()).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= tasks.len() {
                        return;
                    }
                    let task = tasks[index]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    let Some(task) = task else {
                        continue;
                    };
                    let result = task();
                    *results[index].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                }
            });
        }
    });
    let mut out = Vec::with_capacity(results.len());
    for slot in results {
        match slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(Ok(value)) => out.push(value),
            Some(Err(error)) => return Err(error),
            None => return Err("update worker panicked".to_string()),
        }
    }
    Ok(out)
}

/// Package-scoped `ResolvedResource` (package-manager.ts:63-67): `origin`
/// is always `"package"`; `source` is the configured package source
/// string (upstream `PathMetadata.source`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPackageResource {
    pub path: PathBuf,
    pub enabled: bool,
    pub source: String,
    pub scope: SourceScope,
    pub base_dir: Option<PathBuf>,
    /// Resolved package changelog path (`PathMetadata.changelogPath`).
    pub changelog_path: Option<PathBuf>,
}

/// The package slice of `ResolvedPaths` (package-manager.ts:69-74).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPackagePaths {
    pub extensions: Vec<ResolvedPackageResource>,
    pub skills: Vec<ResolvedPackageResource>,
    pub prompts: Vec<ResolvedPackageResource>,
    pub themes: Vec<ResolvedPackageResource>,
}

impl ResolvedPackagePaths {
    /// Convert into the resource loader's T14 input port
    /// (`resource_loader::PackageResourcePaths`).
    pub fn to_package_resource_paths(&self) -> crate::core::resource_loader::PackageResourcePaths {
        fn convert(
            entries: &[ResolvedPackageResource],
        ) -> Vec<crate::core::resource_loader::PackageResource> {
            entries
                .iter()
                .map(|entry| crate::core::resource_loader::PackageResource {
                    path: entry.path.clone(),
                    enabled: entry.enabled,
                    scope: entry.scope,
                    base_dir: entry.base_dir.clone(),
                    changelog_path: entry.changelog_path.clone(),
                })
                .collect()
        }
        crate::core::resource_loader::PackageResourcePaths {
            extension_paths: convert(&self.extensions),
            skill_paths: convert(&self.skills),
            prompt_paths: convert(&self.prompts),
            theme_paths: convert(&self.themes),
        }
    }
}

/// `onMissing` callback (package-manager.ts:102).
pub type OnMissing<'a> = Option<&'a mut dyn FnMut(&str) -> MissingSourceAction>;

/// `RpiManifest` (package-manager.ts:158-163).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RpiManifest {
    extensions: Option<Vec<String>>,
    skills: Option<Vec<String>>,
    prompts: Option<Vec<String>>,
    themes: Option<Vec<String>>,
}

/// `ResourceType` (package-manager.ts:198-200).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceType {
    Extensions,
    Skills,
    Prompts,
    Themes,
}

const RESOURCE_TYPES: [ResourceType; 4] = [
    ResourceType::Extensions,
    ResourceType::Skills,
    ResourceType::Prompts,
    ResourceType::Themes,
];

impl ResourceType {
    /// Convention directory name (`join(packageRoot, resourceType)`).
    fn dir_name(self) -> &'static str {
        match self {
            ResourceType::Extensions => "extensions",
            ResourceType::Skills => "skills",
            ResourceType::Prompts => "prompts",
            ResourceType::Themes => "themes",
        }
    }

    fn manifest_entries(self, manifest: &RpiManifest) -> Option<&Vec<String>> {
        match self {
            ResourceType::Extensions => manifest.extensions.as_ref(),
            ResourceType::Skills => manifest.skills.as_ref(),
            ResourceType::Prompts => manifest.prompts.as_ref(),
            ResourceType::Themes => manifest.themes.as_ref(),
        }
    }

    fn filter_patterns(self, filter: &PackageSourceFilter) -> Option<&Vec<String>> {
        match self {
            ResourceType::Extensions => filter.extensions.as_ref(),
            ResourceType::Skills => filter.skills.as_ref(),
            ResourceType::Prompts => filter.prompts.as_ref(),
            ResourceType::Themes => filter.themes.as_ref(),
        }
    }
}

/// Insertion-ordered, first-write-wins accumulator (`addResource`,
/// package-manager.ts:2506-2516).
#[derive(Default)]
struct ResourceAccumulator {
    extensions: Vec<ResolvedPackageResource>,
    skills: Vec<ResolvedPackageResource>,
    prompts: Vec<ResolvedPackageResource>,
    themes: Vec<ResolvedPackageResource>,
    seen: HashSet<PathBuf>,
}

impl ResourceAccumulator {
    fn target_mut(&mut self, resource_type: ResourceType) -> &mut Vec<ResolvedPackageResource> {
        match resource_type {
            ResourceType::Extensions => &mut self.extensions,
            ResourceType::Skills => &mut self.skills,
            ResourceType::Prompts => &mut self.prompts,
            ResourceType::Themes => &mut self.themes,
        }
    }

    /// `addResource` (package-manager.ts:2506-2516).
    fn add(&mut self, resource_type: ResourceType, resource: ResolvedPackageResource) {
        if resource.path.as_os_str().is_empty() {
            return;
        }
        if self.seen.insert(resource.path.clone()) {
            self.target_mut(resource_type).push(resource);
        }
    }

    /// `toResolvedPaths` (package-manager.ts:2527-2553), package slice: all
    /// entries are rank 4 (origin `"package"`), so the stable rank sort is
    /// identity here; only the canonical-path dedupe remains. The dedupe set
    /// is per resource type, like upstream's per-type `mapToResolved`.
    fn into_resolved(self) -> ResolvedPackagePaths {
        fn dedupe(entries: Vec<ResolvedPackageResource>) -> Vec<ResolvedPackageResource> {
            let mut seen_canonical = HashSet::new();
            entries
                .into_iter()
                .filter(|entry| seen_canonical.insert(skills::canonicalize_path(&entry.path)))
                .collect::<Vec<_>>()
        }
        ResolvedPackagePaths {
            extensions: dedupe(self.extensions),
            skills: dedupe(self.skills),
            prompts: dedupe(self.prompts),
            themes: dedupe(self.themes),
        }
    }
}

/// `PathMetadata` (package-manager.ts:56-61) — the full-resolve metadata
/// covering package and top-level origins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePathMetadata {
    pub source: String,
    pub scope: SourceScope,
    pub origin: SourceOrigin,
    pub base_dir: Option<PathBuf>,
    pub changelog_path: Option<PathBuf>,
}

/// `ResolvedResource` (package-manager.ts:63-67).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedResource {
    pub path: PathBuf,
    pub enabled: bool,
    pub metadata: ResourcePathMetadata,
}

/// `ResolvedPaths` (package-manager.ts:69-74) — the full `resolve()`
/// output (package + top-level + auto-discovered), backing `rpi config`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedPaths {
    pub extensions: Vec<ResolvedResource>,
    pub skills: Vec<ResolvedResource>,
    pub prompts: Vec<ResolvedResource>,
    pub themes: Vec<ResolvedResource>,
}

/// `resourcePrecedenceRank` (package-manager.ts:184-188): lower rank wins
/// name collisions.
fn resource_precedence_rank(metadata: &ResourcePathMetadata) -> u8 {
    if metadata.origin == SourceOrigin::Package {
        return 4;
    }
    let scope_base = if metadata.scope == SourceScope::Project {
        0
    } else {
        2
    };
    scope_base + u8::from(metadata.source != "local")
}

/// The upstream `Map`-based `ResourceAccumulator` (package-manager.ts:
/// 165-170): insertion-ordered, first-write-wins on the raw path
/// (`addResource`, package-manager.ts:2506-2516).
#[derive(Default)]
struct FullResourceAccumulator {
    extensions: Vec<ResolvedResource>,
    skills: Vec<ResolvedResource>,
    prompts: Vec<ResolvedResource>,
    themes: Vec<ResolvedResource>,
    seen: HashSet<PathBuf>,
}

impl FullResourceAccumulator {
    fn target_mut(&mut self, resource_type: ResourceType) -> &mut Vec<ResolvedResource> {
        match resource_type {
            ResourceType::Extensions => &mut self.extensions,
            ResourceType::Skills => &mut self.skills,
            ResourceType::Prompts => &mut self.prompts,
            ResourceType::Themes => &mut self.themes,
        }
    }

    /// `addResource` (package-manager.ts:2506-2516).
    fn add(
        &mut self,
        resource_type: ResourceType,
        path: PathBuf,
        metadata: ResourcePathMetadata,
        enabled: bool,
    ) {
        if path.as_os_str().is_empty() {
            return;
        }
        if self.seen.insert(path.clone()) {
            self.target_mut(resource_type).push(ResolvedResource {
                path,
                enabled,
                metadata,
            });
        }
    }

    /// Drain the package-slice accumulator (already first-write-wins in
    /// upstream's add order) into this one with `origin: "package"`.
    fn add_package_slice(&mut self, packages: ResourceAccumulator) {
        for (resource_type, entries) in [
            (ResourceType::Extensions, packages.extensions),
            (ResourceType::Skills, packages.skills),
            (ResourceType::Prompts, packages.prompts),
            (ResourceType::Themes, packages.themes),
        ] {
            for entry in entries {
                self.add(
                    resource_type,
                    entry.path,
                    ResourcePathMetadata {
                        source: entry.source,
                        scope: entry.scope,
                        origin: SourceOrigin::Package,
                        base_dir: entry.base_dir,
                        changelog_path: entry.changelog_path,
                    },
                    entry.enabled,
                );
            }
        }
    }

    /// `toResolvedPaths` (package-manager.ts:2527-2553): stable rank sort,
    /// then per-type canonical-path dedupe.
    fn into_resolved_paths(self) -> ResolvedPaths {
        fn map_to_resolved(mut entries: Vec<ResolvedResource>) -> Vec<ResolvedResource> {
            entries.sort_by_key(|entry| resource_precedence_rank(&entry.metadata));
            let mut seen = HashSet::new();
            entries
                .into_iter()
                .filter(|entry| seen.insert(skills::canonicalize_path(&entry.path)))
                .collect()
        }
        ResolvedPaths {
            extensions: map_to_resolved(self.extensions),
            skills: map_to_resolved(self.skills),
            prompts: map_to_resolved(self.prompts),
            themes: map_to_resolved(self.themes),
        }
    }
}

/// `(settings[key] ?? []) as string[]` — the settings schema constrains
/// these arrays to strings; non-string entries are dropped.
fn settings_string_array(settings: &Settings, key: &str) -> Vec<String> {
    settings
        .as_map()
        .get(key)
        .and_then(Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `collectAutoPromptEntries` / `collectAutoThemeEntries`
/// (package-manager.ts:462-525): direct children of `dir` with the given
/// extension; dotfiles and `node_modules` are skipped and the directory's
/// own ignore files are honored (the `configure_walk` walker config).
fn collect_auto_file_entries(dir: &Path, extension: &str) -> Vec<PathBuf> {
    walk_entries(dir, Some(1))
        .into_iter()
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .map(|name| name.to_string_lossy().ends_with(extension))
                    .unwrap_or(false)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// DefaultPackageManager
// ---------------------------------------------------------------------------

/// `PackageManagerOptions` (package-manager.ts:119-123) plus runner /
/// offline injection seams.
pub struct PackageManagerOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub settings_manager: SettingsManager,
    /// Defaults to [`SystemPackageCommandRunner`].
    pub runner: Option<Arc<dyn PackageCommandRunner>>,
    /// Defaults to [`is_offline_mode_enabled`] (env `RPI_OFFLINE`).
    pub offline: Option<bool>,
    /// Rpi-specific (extension-distribution design §7): registry channel
    /// override for mirrors/tests. `None` resolves the base URL from
    /// `RPI_REGISTRY_URL` (default `https://revpi.dev`) and uses the
    /// reqwest transport.
    pub registry: Option<RegistryChannel>,
    /// Names of built-in extensions resolved as `builtin:<name>` extension
    /// resources (`PackageManagerOptions.builtinExtensions`,
    /// package-manager.ts:134-137; V16-13 FR-A). Empty for package-only
    /// callers.
    pub builtin_extensions: Vec<String>,
}

/// Rpi-specific: registry channel wiring (base URL + transport seam).
pub struct RegistryChannel {
    /// `None` resolves env/default ([`extension_registry::default_registry_base_url`]).
    pub base_url: Option<String>,
    pub transport: Arc<dyn RegistryTransport>,
}

/// Rpi-specific (extension-distribution design §7.2 step 5): confirmation
/// gate for native (L0) extension installs. The callback receives the
/// shown install-info table content; `None` (non-interactive) refuses
/// native installs. Only consulted for `kind: native` — sandboxed wasm
/// extensions install without prompting.
pub type InstallConfirmCallback = Box<dyn Fn(&ExtensionInstallInfo) -> bool + Send + Sync>;

/// `DefaultPackageManager` (package-manager.ts:795).
pub struct DefaultPackageManager {
    cwd: PathBuf,
    agent_dir: PathBuf,
    settings_manager: SettingsManager,
    runner: Arc<dyn PackageCommandRunner>,
    offline: bool,
    progress: Option<ProgressCallback>,
    /// Resolved registry base URL; `None` disables the registry channel
    /// (`RPI_REGISTRY_URL=off`).
    registry_base_url: Option<String>,
    registry_transport: Arc<dyn RegistryTransport>,
    install_confirm: Option<InstallConfirmCallback>,
    /// V18-12 FR-B: progress/retry observer shared with the download engine.
    download_observer: Option<Arc<dyn DownloadObserver>>,
    /// Built-in extension names (`builtin:<name>` resources,
    /// package-manager.ts:825).
    builtin_extensions: Vec<String>,
    /// V19-09 (ADR-0050): where an extension this process just extracted
    /// goes — the in-place swap on Unix, a generation directory on
    /// Windows, or the staging area of an `--all` self-update batch.
    extension_activation: windows_update::generations::ExtensionActivation,
    /// V19-09: the load preflight a staged extension must pass before it is
    /// placed (`None`: the platform default — a child process on Windows,
    /// nothing to prove on Unix, where nothing is loaded ahead).
    extension_preflight: Option<windows_update::preflight::Preflight>,
    /// V19-09: extensions extracted for the self-update batch (activation
    /// `Stage`), handed to the staging step by
    /// [`Self::take_staged_extensions`]. Interior-mutable: the install
    /// paths run behind `&self`.
    staged_extensions: std::sync::Mutex<Vec<windows_update::records::StagedExtension>>,
}

/// `getExtensionTempFolder` (package-manager.ts:221-226): create
/// `<agentDir>/tmp/extensions` with mode 0700.
pub fn get_extension_temp_folder(agent_dir: &Path) -> Result<PathBuf, String> {
    let temp_folder = agent_dir.join("tmp").join("extensions");
    std::fs::create_dir_all(&temp_folder).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp_folder, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    Ok(temp_folder)
}

impl DefaultPackageManager {
    /// Real-runner constructor (CLI path).
    pub fn new(cwd: PathBuf, agent_dir: PathBuf, settings_manager: SettingsManager) -> Self {
        Self::with_options(PackageManagerOptions {
            cwd,
            agent_dir,
            settings_manager,
            runner: None,
            offline: None,
            registry: None,
            builtin_extensions: Vec::new(),
        })
    }

    pub fn with_options(options: PackageManagerOptions) -> Self {
        let process_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let (registry_base_url, registry_transport) = match options.registry {
            Some(channel) => (
                channel
                    .base_url
                    .or_else(extension_registry::default_registry_base_url),
                channel.transport,
            ),
            None => (
                extension_registry::default_registry_base_url(),
                Arc::new(extension_registry::ReqwestRegistryTransport)
                    as Arc<dyn RegistryTransport>,
            ),
        };
        DefaultPackageManager {
            cwd: resolve_path(&options.cwd.to_string_lossy(), &process_cwd),
            agent_dir: resolve_path(&options.agent_dir.to_string_lossy(), &process_cwd),
            settings_manager: options.settings_manager,
            runner: options
                .runner
                .unwrap_or_else(|| Arc::new(SystemPackageCommandRunner)),
            offline: options.offline.unwrap_or_else(is_offline_mode_enabled),
            progress: None,
            registry_base_url,
            registry_transport,
            install_confirm: None,
            download_observer: None,
            builtin_extensions: options.builtin_extensions,
            extension_activation:
                windows_update::generations::ExtensionActivation::platform_default(),
            extension_preflight: None,
            staged_extensions: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// V19-09: choose where the next extension installs go.
    pub fn set_extension_activation(
        &mut self,
        activation: windows_update::generations::ExtensionActivation,
    ) {
        self.extension_activation = activation;
    }

    /// V19-09: inject the load preflight (tests and the platform default).
    pub fn set_extension_preflight(&mut self, preflight: windows_update::preflight::Preflight) {
        self.extension_preflight = Some(preflight);
    }

    /// V19-09: the extensions the `Stage` activation recorded, in plan
    /// order; the self-update batch stages them with the executable.
    pub fn take_staged_extensions(&mut self) -> Vec<windows_update::records::StagedExtension> {
        std::mem::take(
            &mut self
                .staged_extensions
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    /// The activation in effect for the next install.
    pub fn extension_activation(&self) -> windows_update::generations::ExtensionActivation {
        self.extension_activation
    }

    /// The preflight to run: the injected one, else a child process on
    /// Windows and an always-accepting one elsewhere (the Unix in-place
    /// activation loads nothing in this process).
    fn preflight(&self) -> windows_update::preflight::Preflight {
        if let Some(preflight) = &self.extension_preflight {
            return Arc::clone(preflight);
        }
        #[cfg(windows)]
        {
            windows_update::preflight::child_process_preflight()
        }
        #[cfg(not(windows))]
        {
            windows_update::preflight::accept_all()
        }
    }

    /// The pins of live rpi processes (the generational placement keeps
    /// every directory a pin names).
    fn live_extension_pins(&self) -> Vec<windows_update::records::PinRecord> {
        let fs = windows_update::fs::RealFs;
        let pins = self
            .agent_dir
            .join("extensions")
            .join(windows_update::layout::EXTENSION_PINS_DIR);
        let probe = windows_update::boot::SystemProcessProbe::new();
        windows_update::pins::live_pins(&fs, &pins, &probe)
    }

    /// Land a verified extraction by the activation in effect
    /// (V19-09, design §11.4 step 6 / §11.8).
    fn land_extracted(
        &self,
        extracted: extension_registry::ExtractedRpix,
        root: &Path,
        name: &str,
        marker_source: Option<&str>,
    ) -> Result<(), String> {
        use windows_update::generations::ExtensionActivation;
        use windows_update::preflight::PreflightOutcome;
        let version = extracted.manifest.version.clone();
        if self.extension_activation == ExtensionActivation::InPlace {
            extension_registry::activate_rpix(extracted, root, name, marker_source)?;
            println!("Installed {name} {version}");
            return Ok(());
        }
        let outcome = (self.preflight())(&extracted.temp_dir);
        if outcome != PreflightOutcome::Loaded {
            extracted.cleanup();
            return Err(format!(
                "{name} {version} was not installed: {}",
                match &outcome {
                    PreflightOutcome::Rejected(reason) =>
                        format!("the load preflight failed ({reason})"),
                    PreflightOutcome::TimedOut => format!(
                        "the load preflight did not finish within {} seconds",
                        windows_update::VERIFY_EXTENSION_TIMEOUT.as_secs()
                    ),
                    PreflightOutcome::NotStarted(reason) =>
                        format!("the load preflight could not be started ({reason})"),
                    PreflightOutcome::Loaded => String::new(),
                }
            ));
        }
        let fs = windows_update::fs::RealFs;
        let container = root.join(name);
        if let Some(source) = marker_source {
            // The `github:` marker stays at the container level (design §11.8).
            std::fs::create_dir_all(&container).map_err(|error| error.to_string())?;
            std::fs::write(
                container.join(extension_registry::GITHUB_INSTALL_MARKER_FILE),
                format!("{source}\n"),
            )
            .map_err(|error| error.to_string())?;
        }
        match self.extension_activation {
            ExtensionActivation::Generational => {
                let pins = self.live_extension_pins();
                windows_update::generations::place_generation(
                    &fs,
                    root,
                    name,
                    &version,
                    &extracted.temp_dir,
                    &pins,
                )?;
                println!("Installed {name} {version}");
            }
            ExtensionActivation::Stage => {
                let staged = windows_update::staging::describe_staged_extension(
                    &fs,
                    root,
                    name,
                    &version,
                    &extracted.temp_dir,
                )
                .map_err(|error| format!("could not record the staged {name}: {error}"))?;
                println!("Staged {name} {version} for the next start");
                self.staged_extensions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(staged);
            }
            ExtensionActivation::InPlace => {}
        }
        Ok(())
    }

    /// `setProgressCallback` (package-manager.ts:809-811).
    pub fn set_progress_callback(&mut self, callback: Option<ProgressCallback>) {
        self.progress = callback;
    }

    /// V18-12 FR-B: attach the CLI progress renderer to artifact
    /// downloads. `None` keeps the no-op observer.
    pub fn set_download_observer(&mut self, observer: Option<Arc<dyn DownloadObserver>>) {
        self.download_observer = observer;
    }

    fn download_observer(&self) -> &dyn DownloadObserver {
        self.download_observer
            .as_deref()
            .unwrap_or(&NoopDownloadObserver)
    }

    /// True resume hint only when a `.part` actually survived (an
    /// integrity failure deletes it; a fresh 404 leaves nothing).
    fn partial_resume_hint(&self, file_name: &str) -> &'static str {
        if self
            .download_staging_dir()
            .join(format!("{file_name}.part"))
            .exists()
        {
            " Partial downloads are kept; re-run to resume."
        } else {
            ""
        }
    }

    /// Download staging root (resumable `.part` files live here, separate
    /// from installed extension directories).
    fn download_staging_dir(&self) -> PathBuf {
        self.agent_dir.join("tmp").join("downloads")
    }

    /// Read a verified download into memory and remove the staging file.
    fn take_downloaded(
        &self,
        outcome: crate::core::download::DownloadOutcome,
    ) -> Result<Vec<u8>, String> {
        let bytes = std::fs::read(&outcome.path).map_err(|error| {
            format!(
                "Could not read the downloaded artifact {}: {error}",
                outcome.path.display()
            )
        })?;
        let _ = std::fs::remove_file(&outcome.path);
        Ok(bytes)
    }

    /// Rpi-specific (extension-distribution design §7.2 step 5): the
    /// native-extension install confirmation gate. `None` (the default)
    /// refuses native installs — non-interactive semantics.
    pub fn set_install_confirm_callback(&mut self, callback: Option<InstallConfirmCallback>) {
        self.install_confirm = callback;
    }

    fn emit_progress(&self, event: &ProgressEvent) {
        if let Some(callback) = &self.progress {
            callback(event);
        }
    }

    /// `withProgress` (package-manager.ts:884-899).
    fn with_progress(
        &self,
        action: ProgressAction,
        source: &str,
        message: &str,
        operation: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.emit_progress(&ProgressEvent {
            kind: ProgressKind::Start,
            action,
            source: source.to_string(),
            message: Some(message.to_string()),
        });
        match operation() {
            Ok(()) => {
                self.emit_progress(&ProgressEvent {
                    kind: ProgressKind::Complete,
                    action,
                    source: source.to_string(),
                    message: None,
                });
                Ok(())
            }
            Err(error) => {
                self.emit_progress(&ProgressEvent {
                    kind: ProgressKind::Error,
                    action,
                    source: source.to_string(),
                    message: Some(error.clone()),
                });
                Err(error)
            }
        }
    }

    // -------------------------------------------------------------------
    // Settings read/write (addSourceToSettings / removeSourceFromSettings,
    // package-manager.ts:813-860)
    // -------------------------------------------------------------------

    /// `[...(settings.packages ?? [])]` on a per-scope settings object.
    fn packages_of(settings: &Settings) -> Vec<PackageSource> {
        settings
            .as_map()
            .get("packages")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn settings_for_scope(&self, scope: SourceScope) -> Settings {
        if scope == SourceScope::Project {
            self.settings_manager.get_project_settings()
        } else {
            self.settings_manager.get_global_settings()
        }
    }

    fn write_packages(
        &mut self,
        scope: SourceScope,
        packages: Vec<PackageSource>,
    ) -> Result<(), String> {
        if scope == SourceScope::Project {
            self.settings_manager
                .set_project_packages(packages)
                .map_err(|e| e.to_string())
        } else {
            self.settings_manager.set_packages(packages);
            Ok(())
        }
    }

    fn package_source_string(pkg: &PackageSource) -> &str {
        match pkg {
            PackageSource::Source(source) => source,
            PackageSource::Filtered(filter) => &filter.source,
        }
    }

    /// `addSourceToSettings` (package-manager.ts:813-842).
    pub fn add_source_to_settings(&mut self, source: &str, local: bool) -> Result<bool, String> {
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        let current = DefaultPackageManager::packages_of(&self.settings_for_scope(scope));
        let normalized = self.normalize_package_source_for_settings(source, scope);
        let match_index = current
            .iter()
            .position(|existing| self.package_sources_match(existing, source, scope));
        if let Some(index) = match_index {
            let existing = &current[index];
            if Self::package_source_string(existing) == normalized {
                return Ok(false);
            }
            let mut next = current.clone();
            next[index] = match existing {
                PackageSource::Source(_) => PackageSource::Source(normalized),
                PackageSource::Filtered(filter) => {
                    let mut filter = filter.clone();
                    filter.source = normalized;
                    PackageSource::Filtered(filter)
                }
            };
            self.write_packages(scope, next)?;
            return Ok(true);
        }
        let mut next = current;
        next.push(PackageSource::Source(normalized));
        self.write_packages(scope, next)?;
        Ok(true)
    }

    /// `removeSourceFromSettings` (package-manager.ts:844-860).
    pub fn remove_source_from_settings(
        &mut self,
        source: &str,
        local: bool,
    ) -> Result<bool, String> {
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        let current = DefaultPackageManager::packages_of(&self.settings_for_scope(scope));
        let next: Vec<PackageSource> = current
            .iter()
            .filter(|existing| !self.package_sources_match(existing, source, scope))
            .cloned()
            .collect();
        if next.len() == current.len() {
            return Ok(false);
        }
        self.write_packages(scope, next)?;
        Ok(true)
    }

    // -------------------------------------------------------------------
    // Identity / matching / dedupe (package-manager.ts:1358-1433,
    // 1676-1718)
    // -------------------------------------------------------------------

    /// `getPackageIdentity` (package-manager.ts:1676-1690): npm by name,
    /// git by `host/path`, local by absolute path (scope-relative when a
    /// scope is given). Registry sources identify by name, `github:`
    /// sources by `owner/repo` (the tag never takes part in identity,
    /// mirroring the git ref).
    pub fn get_package_identity(&self, source: &str, scope: Option<SourceScope>) -> String {
        match parse_source(source) {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Registry(registry) => format!("registry:{}", registry.name),
            ParsedSource::GithubRelease(github) => {
                format!(
                    "github:{}/{}",
                    github.owner.to_lowercase(),
                    github.repo.to_lowercase()
                )
            }
            ParsedSource::Local(path) => match scope {
                Some(scope) => {
                    let base_dir = self.get_base_dir_for_scope(scope);
                    format!(
                        "local:{}",
                        self.resolve_path_from_base(&path, &base_dir).display()
                    )
                }
                None => format!("local:{}", self.resolve_path(&path).display()),
            },
        }
    }

    /// `getSourceMatchKeyForInput` (package-manager.ts:1362-1371).
    fn source_match_key_for_input(&self, source: &str) -> String {
        match parse_source(source) {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Registry(registry) => format!("registry:{}", registry.name),
            ParsedSource::GithubRelease(github) => {
                format!(
                    "github:{}/{}",
                    github.owner.to_lowercase(),
                    github.repo.to_lowercase()
                )
            }
            ParsedSource::Local(path) => format!("local:{}", self.resolve_path(&path).display()),
        }
    }

    /// `getSourceMatchKeyForSettings` (package-manager.ts:1373-1383).
    fn source_match_key_for_settings(&self, source: &str, scope: SourceScope) -> String {
        match parse_source(source) {
            ParsedSource::Npm(npm) => format!("npm:{}", npm.name),
            ParsedSource::Git(git) => format!("git:{}/{}", git.host, git.path),
            ParsedSource::Registry(registry) => format!("registry:{}", registry.name),
            ParsedSource::GithubRelease(github) => {
                format!(
                    "github:{}/{}",
                    github.owner.to_lowercase(),
                    github.repo.to_lowercase()
                )
            }
            ParsedSource::Local(path) => {
                let base_dir = self.get_base_dir_for_scope(scope);
                format!(
                    "local:{}",
                    self.resolve_path_from_base(&path, &base_dir).display()
                )
            }
        }
    }

    /// `packageSourcesMatch` (package-manager.ts:1418-1422).
    fn package_sources_match(
        &self,
        existing: &PackageSource,
        input_source: &str,
        scope: SourceScope,
    ) -> bool {
        let left = self.source_match_key_for_settings(Self::package_source_string(existing), scope);
        let right = self.source_match_key_for_input(input_source);
        left == right
    }

    /// `normalizePackageSourceForSettings` (package-manager.ts:1424-1433):
    /// local sources are stored relative to the scope's settings base dir.
    fn normalize_package_source_for_settings(&self, source: &str, scope: SourceScope) -> String {
        if !matches!(parse_source(source), ParsedSource::Local(_)) {
            return source.to_string();
        }
        let ParsedSource::Local(path) = parse_source(source) else {
            return source.to_string();
        };
        let base_dir = self.get_base_dir_for_scope(scope);
        let resolved = self.resolve_path(&path);
        let relative = lexical_relative(&base_dir, &resolved);
        let relative = relative.to_string_lossy();
        if relative.is_empty() {
            ".".to_string()
        } else {
            relative.into_owned()
        }
    }

    /// `dedupePackages` (package-manager.ts:1697-1718): project scope wins
    /// over user for the same identity; a project entry with
    /// `autoload: false` is a delta over the user entry, so both are kept.
    fn dedupe_packages(
        &self,
        packages: Vec<(PackageSource, SourceScope)>,
    ) -> Vec<(PackageSource, SourceScope)> {
        let mut result: Vec<(PackageSource, SourceScope)> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for entry in packages {
            let identity =
                self.get_package_identity(Self::package_source_string(&entry.0), Some(entry.1));
            match seen.get(&identity) {
                None => {
                    seen.insert(identity, result.len());
                    result.push(entry);
                }
                Some(&index) => {
                    let existing = &result[index];
                    if existing.1 == SourceScope::Project && entry.1 == SourceScope::User {
                        if matches!(
                            &existing.0,
                            PackageSource::Filtered(filter) if filter.autoload == Some(false)
                        ) {
                            result.push(entry);
                        }
                    } else if entry.1 == SourceScope::Project {
                        result[index] = entry;
                    }
                }
            }
        }
        result
    }

    // -------------------------------------------------------------------
    // Paths
    // -------------------------------------------------------------------

    /// `assertProjectTrustedForScope` (package-manager.ts:1730-1734).
    fn assert_project_trusted_for_scope(&self, scope: SourceScope) -> Result<(), String> {
        if scope == SourceScope::Project && !self.settings_manager.is_project_trusted() {
            return Err(
                "Project is not trusted; refusing to access project package storage".to_string(),
            );
        }
        Ok(())
    }

    /// `getBaseDirForScope` (package-manager.ts:2065-2074). The project
    /// trust gate surfaces as an empty-cwd fallback never taken: callers
    /// gate first. Kept total by returning cwd for temporary scope.
    fn get_base_dir_for_scope(&self, scope: SourceScope) -> PathBuf {
        match scope {
            SourceScope::Project => config::get_project_config_dir(&self.cwd),
            SourceScope::User => self.agent_dir.clone(),
            SourceScope::Temporary => self.cwd.clone(),
        }
    }

    /// `resolvePath` (package-manager.ts:2076-2078): trim, expand `~`,
    /// resolve against cwd, lexical cleanup.
    fn resolve_path(&self, input: &str) -> PathBuf {
        resolve_path(input.trim(), &self.cwd)
    }

    /// `resolvePathFromBase` (package-manager.ts:2080-2082).
    fn resolve_path_from_base(&self, input: &str, base_dir: &Path) -> PathBuf {
        resolve_path(input.trim(), base_dir)
    }

    /// `resolveManagedPath` (package-manager.ts:2056-2063): segments are
    /// resolved Node-style and must stay under `root`.
    fn resolve_managed_path(&self, root: &Path, parts: &[&str]) -> Result<PathBuf, String> {
        let resolved_root = resolve_path(&root.to_string_lossy(), &self.cwd);
        let mut resolved = resolved_root.clone();
        for part in parts {
            resolved = resolve_path(part, &resolved);
        }
        // Both inputs are lexically cleaned absolutes, so component-wise
        // `starts_with` matches upstream's `resolvedRoot + sep` check.
        if resolved != resolved_root && !resolved.starts_with(&resolved_root) {
            return Err(format!(
                "Refusing to use path outside package install root: {}",
                resolved.display()
            ));
        }
        Ok(resolved)
    }

    /// `getTemporaryDir` (package-manager.ts:2177-2184 @ f444ea5ea): sha256
    /// of `{prefix}-{suffix}@{ref}`, first 8 hex chars. Pinned temporary git
    /// sources include the ref, so each ref gets its own checkout instead of
    /// reusing the first downloaded commit (#9982).
    fn get_temporary_dir(
        &self,
        prefix: &str,
        suffix: Option<&str>,
        ref_: Option<&str>,
    ) -> Result<PathBuf, String> {
        let root =
            self.resolve_managed_path(&get_extension_temp_folder(&self.agent_dir)?, &[prefix])?;
        let ref_suffix = match ref_ {
            Some(ref_) => format!("@{ref_}"),
            None => String::new(),
        };
        let hash = sha2::Sha256::digest(
            format!("{prefix}-{}{ref_suffix}", suffix.unwrap_or("")).as_bytes(),
        );
        let hash = hash[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        match suffix {
            Some(suffix) if !suffix.is_empty() => {
                self.resolve_managed_path(&root, &[&hash, suffix])
            }
            _ => self.resolve_managed_path(&root, &[&hash]),
        }
    }

    /// `getNpmInstallRoot` (package-manager.ts:1956-1965).
    fn get_npm_install_root(&self, scope: SourceScope, temporary: bool) -> Result<PathBuf, String> {
        if temporary {
            return self.get_temporary_dir("npm", None, None);
        }
        match scope {
            SourceScope::Project => {
                self.assert_project_trusted_for_scope(scope)?;
                Ok(config::get_project_config_dir(&self.cwd).join("npm"))
            }
            _ => Ok(self.agent_dir.join("npm")),
        }
    }

    /// `getManagedNpmInstallPath` (package-manager.ts:1997-2006).
    fn get_managed_npm_install_path(
        &self,
        source: &NpmSource,
        scope: SourceScope,
    ) -> Result<PathBuf, String> {
        match scope {
            SourceScope::Temporary => Ok(self
                .get_temporary_dir("npm", None, None)?
                .join("node_modules")
                .join(&source.name)),
            SourceScope::Project => {
                self.assert_project_trusted_for_scope(scope)?;
                Ok(config::get_project_config_dir(&self.cwd)
                    .join("npm")
                    .join("node_modules")
                    .join(&source.name))
            }
            SourceScope::User => Ok(self
                .agent_dir
                .join("npm")
                .join("node_modules")
                .join(&source.name)),
        }
    }

    /// `getNpmInstallPath` (package-manager.ts:2016-2023): managed path,
    /// falling back to a legacy global install for user scope.
    ///
    /// Divergence: the "Project is not trusted" error from
    /// `get_managed_npm_install_path` is swallowed here (`unwrap_or_default`)
    /// instead of propagating (upstream throws). Practically unreachable —
    /// the CLI never resolves project-scope npm paths for untrusted projects
    /// because SettingsManager yields empty settings there — so the function
    /// keeps its infallible `PathBuf` return shape. (D-040 addendum)
    fn get_npm_install_path(&self, source: &NpmSource, scope: SourceScope) -> PathBuf {
        let managed = self
            .get_managed_npm_install_path(source, scope)
            .unwrap_or_default();
        if scope != SourceScope::User || managed.exists() {
            return managed;
        }
        match self.get_legacy_global_npm_install_path(source) {
            Some(legacy) if legacy.exists() => legacy,
            _ => managed,
        }
    }

    /// `getGitInstallRoot` (package-manager.ts:2036-2045).
    fn get_git_install_root(&self, scope: SourceScope) -> Result<Option<PathBuf>, String> {
        match scope {
            SourceScope::Temporary => Ok(None),
            SourceScope::Project => {
                self.assert_project_trusted_for_scope(scope)?;
                Ok(Some(config::get_project_config_dir(&self.cwd).join("git")))
            }
            SourceScope::User => Ok(Some(self.agent_dir.join("git"))),
        }
    }

    /// `getGitInstallPath` (package-manager.ts:2025-2034).
    fn get_git_install_path(
        &self,
        source: &GitSource,
        scope: SourceScope,
    ) -> Result<PathBuf, String> {
        if scope == SourceScope::Temporary {
            // Include the ref in the cache folder so each pinned ref gets
            // its own checkout (#9982, package-manager.ts:2157).
            return self.get_temporary_dir(
                &format!("git-{}", source.host),
                Some(&source.path),
                source.ref_.as_deref(),
            );
        }
        let install_root = self
            .get_git_install_root(scope)?
            .ok_or_else(|| "Missing git install root".to_string())?;
        self.resolve_managed_path(&install_root, &[&source.host, &source.path])
    }

    // -------------------------------------------------------------------
    // npm command wrapper (package-manager.ts:1736-1795)
    // -------------------------------------------------------------------

    /// `getNpmCommand` (package-manager.ts:1736-1746): the configured
    /// `npmCommand` argv wrapper, defaulting to plain `npm`.
    fn get_npm_command(&self) -> Result<(String, Vec<String>), String> {
        let configured = self.settings_manager.get_npm_command();
        match configured {
            None => Ok(("npm".to_string(), Vec::new())),
            Some(command) if command.is_empty() => Ok(("npm".to_string(), Vec::new())),
            Some(command) => {
                let first = command.first().map(String::as_str).unwrap_or("");
                if first.is_empty() {
                    return Err(
                        "Invalid npmCommand: first array entry must be a non-empty command"
                            .to_string(),
                    );
                }
                Ok((first.to_string(), command[1..].to_vec()))
            }
        }
    }

    /// `getPackageManagerName` (package-manager.ts:1762-1785 @ 8d897edaa):
    /// the package manager after the last `--` separator, else the command
    /// name itself when it is one of npm/pnpm/bun; commands wrapped without
    /// a separator (e.g. `corepack pnpm`) are detected from the leading
    /// args. `.cmd`/`.exe` suffixes are stripped.
    fn get_package_manager_name(&self) -> Result<String, String> {
        let normalize = |command: &str| {
            let base = Path::new(command)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let lower = base.to_lowercase();
            for suffix in [".cmd", ".exe"] {
                if lower.ends_with(suffix) {
                    return base[..base.len() - suffix.len()].to_string();
                }
            }
            base
        };
        const SUPPORTED: [&str; 3] = ["npm", "pnpm", "bun"];
        let (command, args) = self.get_npm_command()?;
        let direct_command = normalize(&command);
        if let Some(index) = args.iter().rposition(|part| part == "--") {
            return Ok(match args.get(index + 1) {
                Some(wrapped) => normalize(wrapped),
                None => direct_command,
            });
        }
        if SUPPORTED.contains(&direct_command.as_str()) {
            return Ok(direct_command);
        }
        let mut wrapped: Vec<String> = Vec::new();
        for arg in &args {
            let name = normalize(arg);
            if SUPPORTED.contains(&name.as_str()) && !wrapped.contains(&name) {
                wrapped.push(name);
            }
        }
        if wrapped.len() > 1 {
            return Err(format!(
                "Ambiguous npmCommand package managers: {}",
                wrapped.join(", ")
            ));
        }
        Ok(wrapped.into_iter().next().unwrap_or(direct_command))
    }

    /// `runNpmCommand` (package-manager.ts:1756-1759).
    fn run_npm_command(&self, args: &[String], cwd: Option<&Path>) -> Result<(), String> {
        let (command, prefix_args) = self.get_npm_command()?;
        let mut request = CommandRequest {
            command,
            args: prefix_args,
            cwd: cwd.map(Path::to_path_buf),
            timeout: None,
            extra_env: Vec::new(),
        };
        request.args.extend(args.iter().cloned());
        self.runner.run(&request)
    }

    /// `getGitDependencyInstallArgs` (package-manager.ts:1798-1813 @
    /// 8d897edaa): managed git packages never auto-install peer
    /// dependencies — the per-manager flags disable peer resolution
    /// (`--omit=peer` on bun, `auto-install-peers=false` on pnpm,
    /// `--legacy-peer-deps` on npm); unknown package managers degrade to a
    /// bare `install`.
    fn get_git_dependency_install_args(&self) -> Result<Vec<String>, String> {
        Ok(match self.get_package_manager_name()?.as_str() {
            "bun" => vec![
                "install".to_string(),
                "--omit=dev".to_string(),
                "--omit=peer".to_string(),
            ],
            "pnpm" => vec![
                "install".to_string(),
                "--prod".to_string(),
                "--config.auto-install-peers=false".to_string(),
                "--config.strict-peer-dependencies=false".to_string(),
                "--config.strict-dep-builds=false".to_string(),
            ],
            "npm" => vec![
                "install".to_string(),
                "--omit=dev".to_string(),
                "--legacy-peer-deps".to_string(),
            ],
            _ => vec!["install".to_string()],
        })
    }

    /// npm writes broken nested package-lock.json paths when `--prefix`
    /// goes through a symlink (upstream #11358); pass the real path when the
    /// root already exists.
    fn real_npm_install_root(root: &Path) -> PathBuf {
        if root.exists() {
            std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
        } else {
            root.to_path_buf()
        }
    }

    /// `getNpmInstallArgs` (package-manager.ts:1774-1795): peer dependency
    /// resolution is disabled for managed installs (`--legacy-peer-deps`
    /// and the bun/pnpm equivalents).
    fn get_npm_install_args(
        &self,
        specs: &[String],
        install_root: &Path,
    ) -> Result<Vec<String>, String> {
        let package_manager_name = self.get_package_manager_name()?;
        let install_root = Self::real_npm_install_root(install_root)
            .to_string_lossy()
            .into_owned();
        let mut args: Vec<String> = vec!["install".to_string()];
        args.extend(specs.iter().cloned());
        match package_manager_name.as_str() {
            "bun" => {
                args.push("--cwd".to_string());
                args.push(install_root);
                args.push("--omit=peer".to_string());
            }
            "pnpm" => {
                args.push("--prefix".to_string());
                args.push(install_root);
                args.push("--config.auto-install-peers=false".to_string());
                args.push("--config.strict-peer-dependencies=false".to_string());
                args.push("--config.strict-dep-builds=false".to_string());
            }
            _ => {
                args.push("--prefix".to_string());
                args.push(install_root);
                args.push("--legacy-peer-deps".to_string());
                // Audit fix would run without --legacy-peer-deps and install
                // host peers, so skip audit advice (package-manager.ts:2025).
                args.push("--no-audit".to_string());
                args.push("--no-fund".to_string());
            }
        }
        Ok(args)
    }

    // -------------------------------------------------------------------
    // Legacy global npm lookups (package-manager.ts:1967-2014)
    // -------------------------------------------------------------------

    fn run_npm_capture(&self, args: &[&str]) -> Result<String, String> {
        let (command, prefix_args) = self.get_npm_command()?;
        let mut request = CommandRequest::new(&command, &[]);
        request.args = prefix_args;
        request.args.extend(args.iter().map(|s| s.to_string()));
        self.runner.run_capture(&request)
    }

    /// `getGlobalNpmRoot` (package-manager.ts:1967-1981), without the
    /// upstream memo cache (pure performance optimization).
    fn get_global_npm_root(&self) -> Result<PathBuf, String> {
        if self.get_package_manager_name()? == "bun" {
            let bin_dir = self.run_npm_capture(&["pm", "bin", "-g"])?;
            return Ok(Path::new(bin_dir.trim())
                .parent()
                .unwrap_or_else(|| Path::new("/"))
                .join("install")
                .join("global")
                .join("node_modules"));
        }
        Ok(PathBuf::from(self.run_npm_capture(&["root", "-g"])?.trim()))
    }

    /// `getPnpmGlobalPackagePath` (package-manager.ts:1983-1995).
    fn get_pnpm_global_package_path(&self, package_name: &str) -> Option<PathBuf> {
        if self.get_package_manager_name().ok()? != "pnpm" {
            return None;
        }
        let output = self
            .run_npm_capture(&["list", "-g", "--depth", "0", "--json"])
            .ok()?;
        let parsed: Value = serde_json::from_str(&output).ok()?;
        parsed.as_array()?.iter().find_map(|entry| {
            entry
                .get("dependencies")?
                .get(package_name)?
                .get("path")?
                .as_str()
                .map(PathBuf::from)
        })
    }

    /// `getLegacyGlobalNpmInstallPath` (package-manager.ts:2008-2014).
    fn get_legacy_global_npm_install_path(&self, source: &NpmSource) -> Option<PathBuf> {
        if let Some(path) = self.get_pnpm_global_package_path(&source.name) {
            return Some(path);
        }
        let root = self.get_global_npm_root().ok()?;
        Some(root.join(&source.name))
    }

    // -------------------------------------------------------------------
    // Install / remove (package-manager.ts:994-1046, 1797-1954)
    // -------------------------------------------------------------------

    /// `ensureNpmProject` (package-manager.ts:1933-1944).
    fn ensure_npm_project(&self, install_root: &Path) -> Result<(), String> {
        if !install_root.exists() {
            std::fs::create_dir_all(install_root).map_err(|e| e.to_string())?;
        }
        mark_path_ignored_by_cloud_sync(install_root);
        self.ensure_git_ignore(install_root)?;
        let package_json_path = install_root.join("package.json");
        if !package_json_path.exists() {
            let package_json = serde_json::json!({ "name": "rpi-extensions", "private": true });
            let content = serde_json::to_string_pretty(&package_json).map_err(|e| e.to_string())?;
            std::fs::write(&package_json_path, content).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// `ensureGitIgnore` (package-manager.ts:1946-1954).
    fn ensure_git_ignore(&self, dir: &Path) -> Result<(), String> {
        if !dir.exists() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let ignore_path = dir.join(".gitignore");
        if !ignore_path.exists() {
            std::fs::write(&ignore_path, "*\n!.gitignore\n").map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// `installNpm` (package-manager.ts:1797-1801).
    fn install_npm(
        &self,
        source: &NpmSource,
        scope: SourceScope,
        temporary: bool,
    ) -> Result<(), String> {
        let install_root = self.get_npm_install_root(scope, temporary)?;
        self.ensure_npm_project(&install_root)?;
        let args = self.get_npm_install_args(std::slice::from_ref(&source.spec), &install_root)?;
        self.run_npm_command(&args, None)
    }

    /// `uninstallNpm` (package-manager.ts:1803-1818).
    fn uninstall_npm(&self, source: &NpmSource, scope: SourceScope) -> Result<(), String> {
        let install_root = self.get_npm_install_root(scope, false)?;
        if !install_root.exists() {
            return Ok(());
        }
        let install_root = Self::real_npm_install_root(&install_root);
        let package_manager_name = self.get_package_manager_name()?;
        if package_manager_name == "bun" {
            return self.run_npm_command(
                &[
                    "uninstall".to_string(),
                    source.name.clone(),
                    "--cwd".to_string(),
                    install_root.to_string_lossy().into_owned(),
                ],
                None,
            );
        }
        let mut args = vec![
            "uninstall".to_string(),
            source.name.clone(),
            "--prefix".to_string(),
            install_root.to_string_lossy().into_owned(),
        ];
        if package_manager_name != "pnpm" {
            args.push("--legacy-peer-deps".to_string());
            args.push("--no-audit".to_string());
            args.push("--no-fund".to_string());
        }
        self.run_npm_command(&args, None)
    }

    /// `installGit` (package-manager.ts:1820-1845, commits 0563a7c01 +
    /// b06dc76fd): clone, checkout ref, install deps. Failure at any step
    /// removes the residual target dir + empty git parents and rethrows.
    /// A stale `.rpi-update-incomplete` marker is removed on entry.
    fn install_git(&self, source: &GitSource, scope: SourceScope) -> Result<(), String> {
        let target_dir = self.get_git_install_path(source, scope)?;
        if target_dir.exists() {
            if let Some(ref_) = &source.ref_ {
                return self.ensure_git_ref(&target_dir, &["fetch", "origin", ref_], "FETCH_HEAD");
            }
            let target = self.get_local_git_update_target(&target_dir)?;
            return self.ensure_git_ref(&target_dir, &target.fetch_args_str(), &target.ref_);
        }
        let git_root = self.get_git_install_root(scope)?;
        if let Some(ref root) = git_root {
            self.ensure_git_ignore(root)?;
        }

        // Remove stale marker before a fresh clone (b06dc76fd).
        let marker = self.get_git_update_marker_path(&target_dir);
        let _ = std::fs::remove_file(&marker);

        if let Some(parent) = target_dir.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }

        // Clone → checkout → npm install, wrapped in try/catch: failure
        // cleans up the partial clone and rethrows (0563a7c01).
        let result = (|| -> Result<(), String> {
            self.runner.run(&CommandRequest::new(
                "git",
                &["clone", &source.repo, &target_dir.to_string_lossy()],
            ))?;
            if let Some(ref_) = &source.ref_ {
                self.runner
                    .run(&CommandRequest::new("git", &["checkout", ref_]).with_cwd(&target_dir))?;
            }
            if target_dir.join("package.json").exists() {
                self.run_npm_command(&self.get_git_dependency_install_args()?, Some(&target_dir))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = std::fs::remove_dir_all(&target_dir);
            if let Some(ref root) = git_root {
                self.prune_empty_git_parents(&target_dir, Some(root.clone()));
            }
            return Err(error);
        }
        Ok(())
    }

    /// `updateGit` (package-manager.ts:1847-1861): pinned refs do not move,
    /// but an existing clone is reconciled to the configured ref
    /// (reset + clean + dependency install) — W3 calls this from the
    /// update orchestration.
    pub fn update_git(&self, source: &GitSource, scope: SourceScope) -> Result<(), String> {
        let target_dir = self.get_git_install_path(source, scope)?;
        if !target_dir.exists() {
            return self.install_git(source, scope);
        }
        if let Some(ref_) = &source.ref_ {
            return self.ensure_git_ref(&target_dir, &["fetch", "origin", ref_], "FETCH_HEAD");
        }
        let target = self.get_local_git_update_target(&target_dir)?;
        self.ensure_git_ref(&target_dir, &target.fetch_args_str(), &target.ref_)
    }

    /// `hasMissingGitDependencies` (package-manager.ts, b06dc76fd): check
    /// whether `node_modules/<dep>` is missing for any declared
    /// `package.json#dependencies` entry. Path-traversal guard: skip deps
    /// whose resolved path escapes `node_modules`.
    fn has_missing_git_dependencies(&self, target_dir: &Path) -> bool {
        let package_json_path = target_dir.join("package.json");
        if !package_json_path.exists() {
            return false;
        }
        let Ok(content) = std::fs::read_to_string(&package_json_path) else {
            return false;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&content) else {
            return false;
        };
        let Some(deps) = parsed.get("dependencies") else {
            return false;
        };
        if !deps.is_object() {
            return false;
        }
        let Some(dep_map) = deps.as_object() else {
            return false;
        };
        let node_modules = target_dir.join("node_modules");
        for name in dep_map.keys() {
            let dep_path = node_modules.join(name);
            // Path-traversal guard (upstream: startsWith check).
            if !dep_path.starts_with(&node_modules) {
                continue;
            }
            if !dep_path.exists() {
                return true;
            }
        }
        false
    }

    /// `repairMissingGitDependencies` (package-manager.ts, b06dc76fd): if
    /// any dependency is missing, re-run npm install.
    fn repair_missing_git_dependencies(&self, target_dir: &Path) -> Result<(), String> {
        if !self.has_missing_git_dependencies(target_dir) {
            return Ok(());
        }
        self.run_npm_command(&self.get_git_dependency_install_args()?, Some(target_dir))
    }

    /// `getGitUpdateMarkerPath` (package-manager.ts, b06dc76fd):
    /// `.<basename>.rpi-update-incomplete` in the parent directory. Upstream
    /// uses `.pi-update-incomplete`; renamed per ADR-0001 (APP_NAME derived).
    fn get_git_update_marker_path(&self, target_dir: &Path) -> PathBuf {
        let basename = target_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let marker_name = format!(".{basename}.rpi-update-incomplete");
        target_dir
            .parent()
            .map(|p| p.join(&marker_name))
            .unwrap_or_else(|| PathBuf::from(marker_name))
    }

    /// `cleanAndInstallGitDependencies` (package-manager.ts:2153-2178):
    /// a locked file can make clean fail on Windows. Continue installing the
    /// new commit's dependencies, report a warning, and retain the marker so
    /// the next update retries the clean.
    fn clean_and_install_git_dependencies(
        &self,
        target_dir: &Path,
        marker_path: &Path,
    ) -> Result<(), String> {
        let mut cleaned = true;
        if let Err(error) = self
            .runner
            .run(&CommandRequest::new("git", &["clean", "-fdx"]).with_cwd(target_dir))
        {
            cleaned = false;
            self.emit_progress(&ProgressEvent {
                kind: ProgressKind::Progress,
                action: ProgressAction::Update,
                source: target_dir.to_string_lossy().into_owned(),
                message: Some(format!(
                    "Could not remove all untracked files in {} ({error}). Files may be in use by another rpi session; close it and run the update again.",
                    target_dir.display()
                )),
            });
        }
        if target_dir.join("package.json").exists() {
            self.run_npm_command(&self.get_git_dependency_install_args()?, Some(target_dir))?;
        }
        if cleaned {
            let _ = std::fs::remove_file(marker_path);
        }
        Ok(())
    }

    /// `ensureGitRef` (package-manager.ts:1863-1889, commit b06dc76fd): fetch
    /// only the target ref, then hard-reset + clean and reinstall dependencies
    /// when HEAD moves. Marker-based resume: a `.rpi-update-incomplete`
    /// marker signals a previously interrupted update — if HEAD hasn't moved
    /// but the marker exists, the clean+install is retried (resume). If HEAD
    /// hasn't moved and no marker exists, a defensive dependency repair is
    /// run (handles broken state from a previously failed clean).
    fn ensure_git_ref(
        &self,
        target_dir: &Path,
        fetch_args: &[&str],
        ref_: &str,
    ) -> Result<(), String> {
        self.runner
            .run(&CommandRequest::new("git", fetch_args).with_cwd(target_dir))?;

        let local_head = self.runner.run_capture(
            &CommandRequest::new("git", &["rev-parse", "HEAD"])
                .with_cwd(target_dir)
                .with_timeout(NETWORK_TIMEOUT),
        )?;
        let commit_ref = format!("{ref_}^{{commit}}");
        let target_head = self.runner.run_capture(
            &CommandRequest::new("git", &["rev-parse", &commit_ref])
                .with_cwd(target_dir)
                .with_timeout(NETWORK_TIMEOUT),
        )?;
        let marker_path = self.get_git_update_marker_path(target_dir);

        if local_head.trim() == target_head.trim() {
            // HEAD unchanged — check for an interrupted update marker.
            if marker_path.exists() {
                // Resume the interrupted clean+install.
                self.clean_and_install_git_dependencies(target_dir, &marker_path)?;
            } else {
                // Defensive: repair missing deps without a full clean.
                self.repair_missing_git_dependencies(target_dir)?;
            }
            return Ok(());
        }

        // Write the marker before resetting; cleaned up on successful
        // clean+install (b06dc76fd).
        std::fs::write(&marker_path, "").map_err(|error| {
            format!(
                "Could not write Git update recovery marker {}: {error}",
                marker_path.display()
            )
        })?;

        self.runner.run(
            &CommandRequest::new("git", &["reset", "--hard", &commit_ref]).with_cwd(target_dir),
        )?;
        self.clean_and_install_git_dependencies(target_dir, &marker_path)?;
        Ok(())
    }

    /// `removeGit` (package-manager.ts:1904-1909, commit b06dc76fd): remove
    /// unconditionally (`rmSync --force` semantics), and clean up the marker.
    fn remove_git(&self, source: &GitSource, scope: SourceScope) -> Result<(), String> {
        let target_dir = self.get_git_install_path(source, scope)?;
        let marker = self.get_git_update_marker_path(&target_dir);
        // Upstream removed the `existsSync` guard (b06dc76fd): delete
        // unconditionally, ignoring NotFound.
        let _ = std::fs::remove_dir_all(&target_dir);
        let _ = std::fs::remove_file(&marker);
        self.prune_empty_git_parents(&target_dir, self.get_git_install_root(scope)?);
        Ok(())
    }

    /// `pruneEmptyGitParents` (package-manager.ts:1911-1931).
    fn prune_empty_git_parents(&self, target_dir: &Path, install_root: Option<PathBuf>) {
        let Some(install_root) = install_root else {
            return;
        };
        let resolved_root = resolve_path(&install_root.to_string_lossy(), &self.cwd);
        let mut current = target_dir.parent().map(Path::to_path_buf);
        while let Some(dir) = current {
            if !dir.starts_with(&resolved_root) || dir == resolved_root {
                break;
            }
            if dir.exists() {
                let is_empty = std::fs::read_dir(&dir)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
                if !is_empty {
                    break;
                }
                if std::fs::remove_dir_all(&dir).is_err() {
                    break;
                }
            }
            current = dir.parent().map(Path::to_path_buf);
        }
    }

    // -------------------------------------------------------------------
    // Registry / GitHub-release channel (rpi-specific, extension-
    // distribution design §7; no upstream counterpart)
    // -------------------------------------------------------------------

    /// The extension discovery root for a scope (design §3.3): global
    /// `<agent_dir>/extensions`, project `<cwd>/.rpi/extensions`
    /// (trust-gated like every project package storage access).
    fn get_registry_install_root(&self, scope: SourceScope) -> Result<PathBuf, String> {
        match scope {
            SourceScope::Project => {
                self.assert_project_trusted_for_scope(scope)?;
                Ok(config::get_project_config_dir(&self.cwd).join("extensions"))
            }
            _ => Ok(self.agent_dir.join("extensions")),
        }
    }

    /// The resolved registry base URL, or an error naming the disablement
    /// (`RPI_REGISTRY_URL=off`).
    fn registry_base(&self) -> Result<&str, String> {
        self.registry_base_url
            .as_deref()
            .ok_or_else(|| "The extension registry is disabled (RPI_REGISTRY_URL=off)".to_string())
    }

    /// Everything needed for install steps 6–7, resolved upfront.
    /// Registry channel: index fetch → version selection → compatibility
    /// precheck → artifact selection (design §7.2 steps 1–4).
    /// V14-19 更新通道（rpi 自有）：
    /// `rpi install <name> --rc` 与 `rpi update --extensions [--rc]` 走
    /// [`UpdateChannel::PreRelease`]（R6.3.1/R6.3.2 + R6.7 增补——安装
    /// 通道选择器随 2026-09-12 用户拍板引入，解锁 rc 窗口安装尚无
    /// stable 版本的第一方插件）；默认安装与更新仍为 Stable。
    fn resolve_registry_install_with_channel(
        &self,
        source: &RegistrySource,
        channel: UpdateChannel,
    ) -> Result<ResolvedArtifactInstall, String> {
        let base = self.registry_base()?;
        let index_url = extension_registry::registry_index_url(base, &source.name);
        let body = self
            .registry_transport
            .get(&index_url, extension_registry::REGISTRY_REQUEST_TIMEOUT)
            .map_err(|error| {
                if error.contains("HTTP 404") {
                    format!(
                        "No extension named \"{}\" in the registry ({index_url})",
                        source.name
                    )
                } else {
                    format!(
                        "Could not resolve \"{}\" from the registry: {error}. If the registry \
                         is unreachable you can install a GitHub release directly with \
                         github:<owner>/<repo>[@<tag>]",
                        source.name
                    )
                }
            })?;
        let index: RegistryIndex = serde_json::from_slice(&body)
            .map_err(|error| format!("Invalid registry index for \"{}\": {error}", source.name))?;
        if index.name != source.name {
            return Err(format!(
                "Invalid registry index: expected \"{}\", got \"{}\"",
                source.name, index.name
            ));
        }
        let kind = ExtensionKind::parse(&index.kind)
            .ok_or_else(|| format!("Invalid registry index: unknown kind \"{}\"", index.kind))?;
        let entry =
            extension_registry::select_registry_version(&index, source.range.as_deref(), channel)?;
        extension_registry::precheck_version_compatibility(
            entry,
            rpi_ext_host::wasm::RPI_ABI_VERSION,
            config::VERSION,
        )?;
        if entry.unavailable {
            return Err(format!(
                "Version {} of \"{}\" is marked unavailable (the release may have been pulled \
                 by its author)",
                entry.version, source.name
            ));
        }
        let artifact = extension_registry::select_artifact(entry, kind, config::build_target())?;
        let (owner, repo) = index.repository.split_once('/').ok_or_else(|| {
            format!(
                "Invalid registry index: repository \"{}\" is not <owner>/<repo>",
                index.repository
            )
        })?;
        Ok(ResolvedArtifactInstall {
            info: ExtensionInstallInfo {
                name: source.name.clone(),
                version: entry.version.clone(),
                author: index.author.clone(),
                homepage: index.homepage.clone(),
                capabilities: entry.capabilities.clone(),
                kind,
                integrity: IntegrityLevel::RegistryIndex,
            },
            download_urls: vec![
                extension_registry::github_download_url(
                    owner,
                    repo,
                    &artifact.release,
                    &artifact.file,
                ),
                extension_registry::mirror_download_url(
                    base,
                    owner,
                    repo,
                    &artifact.release,
                    &artifact.file,
                ),
            ],
            sidecar_urls: Vec::new(),
            index_sha256: Some(artifact.sha256.clone()),
        })
    }

    /// `github:` channel: release enumeration via the GitHub Releases API
    /// (the tag, or the latest release), then artifact selection by
    /// platform (design §3.2 naming).
    fn resolve_github_install(
        &self,
        source: &GithubReleaseSource,
    ) -> Result<(ResolvedArtifactInstall, String), String> {
        let api_url = extension_registry::github_release_api_url(
            &source.owner,
            &source.repo,
            source.tag.as_deref(),
        );
        let body = self
            .registry_transport
            .get(&api_url, extension_registry::REGISTRY_REQUEST_TIMEOUT)
            .map_err(|error| {
                format!(
                    "Could not resolve github:{}/{}: {error}",
                    source.owner, source.repo
                )
            })?;
        let release = extension_registry::parse_github_release_json(&body)?;
        let selection =
            extension_registry::select_github_asset(&release.assets, config::build_target())?;
        let mut download_urls = vec![extension_registry::github_download_url(
            &source.owner,
            &source.repo,
            &release.tag,
            &selection.file,
        )];
        // The mirror leg needs the registry base; a disabled registry
        // (`RPI_REGISTRY_URL=off`) still allows GitHub-direct installs.
        if let Some(base) = &self.registry_base_url {
            download_urls.push(extension_registry::mirror_download_url(
                base,
                &source.owner,
                &source.repo,
                &release.tag,
                &selection.file,
            ));
        }
        let sidecar_urls = download_urls
            .iter()
            .map(|url| format!("{url}.sha256"))
            .collect();
        Ok((
            ResolvedArtifactInstall {
                info: ExtensionInstallInfo {
                    name: selection.name.clone(),
                    version: selection.version.clone(),
                    // The manifest (read after download) refines these.
                    author: None,
                    homepage: Some(format!(
                        "https://github.com/{}/{}",
                        source.owner, source.repo
                    )),
                    capabilities: Vec::new(),
                    kind: selection.kind,
                    integrity: IntegrityLevel::ReleaseSidecar,
                },
                download_urls,
                sidecar_urls,
                index_sha256: None,
            },
            release.tag,
        ))
    }

    /// V18-12 FR-H: resolve an exact `github:` version as a tag, trying
    /// the release convention `v<ver>` first and the bare `<ver>` second.
    /// Any 404/ABI/minHost/yanked error from the winning tag is returned
    /// unchanged (no fallback to another version).
    fn resolve_github_exact(
        &self,
        source: &GithubReleaseSource,
        exact: &str,
    ) -> Result<(ResolvedArtifactInstall, String), String> {
        let mut last_error: Option<String> = None;
        for tag in [format!("v{exact}"), exact.to_string()] {
            let mut candidate = source.clone();
            candidate.tag = Some(tag);
            match self.resolve_github_install(&candidate) {
                Ok(resolved) => return Ok(resolved),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            format!(
                "Could not resolve github:{}/{} at version {exact}",
                source.owner, source.repo
            )
        }))
    }

    /// Compact install metadata (design §7.2 step 5), followed by the L0
    /// trust warning when native code is involved.
    fn print_install_info(info: &ExtensionInstallInfo) {
        let source = match info.integrity {
            IntegrityLevel::RegistryIndex => "registry",
            IntegrityLevel::ReleaseSidecar => "github",
        };
        if let Some(author) = &info.author {
            println!("  Source: {source} · Author: {author}");
        } else {
            println!("  Source: {source}");
        }
        if let Some(homepage) = &info.homepage {
            println!("  Homepage: {homepage}");
        }
        let kind = match info.kind {
            ExtensionKind::Native => "native (L0)",
            ExtensionKind::Wasm => "wasm (L1, sandboxed)",
        };
        let capabilities = if info.capabilities.is_empty() {
            "(none)".to_string()
        } else {
            info.capabilities.join(", ")
        };
        println!("  Kind: {kind} · Capabilities: {capabilities}");
        match info.integrity {
            IntegrityLevel::RegistryIndex => {
                println!("  Integrity: SHA-256 pinned by the registry");
            }
            IntegrityLevel::ReleaseSidecar => {
                println!(
                    "  Integrity: SHA-256 from the release's own .sha256 sidecar (NOT pinned by \
                     the registry — lower assurance)"
                );
            }
        }
        if info.kind == ExtensionKind::Native {
            eprintln!(
                "WARNING: Native (L0) extensions run without a sandbox and have full OS permissions."
            );
            eprintln!(
                "Install only if you trust {}.",
                info.author.as_deref().unwrap_or("the extension author")
            );
        }
    }

    /// The L0 confirmation gate (design §7.2 step 5): sandboxed wasm
    /// extensions pass through; native ones need the callback's consent
    /// (`--yes` or an interactive prompt), and are refused when no
    /// callback is installed (non-interactive).
    fn confirm_native_install(&self, info: &ExtensionInstallInfo) -> Result<(), String> {
        if info.kind != ExtensionKind::Native {
            return Ok(());
        }
        match &self.install_confirm {
            Some(confirm) => {
                if confirm(info) {
                    Ok(())
                } else {
                    Err("Installation aborted.".to_string())
                }
            }
            None => Err(format!(
                "\"{}\" is a native (L0) extension and needs explicit confirmation. Re-run \
                 with --yes (for example: {APP_NAME} update {} --yes, or {APP_NAME} install {} --yes) \
                 or from an interactive terminal",
                info.name,
                info.name,
                info.name,
                APP_NAME = config::APP_NAME,
            )),
        }
    }

    /// Registry channel install, steps 5–7 (design §7.2): confirm →
    /// download (GitHub → mirror) → index-anchored sha256 check →
    /// materialize. A checksum mismatch aborts immediately and never
    /// switches source (design §6, ADR-0011 boundary).
    fn run_registry_install(
        &self,
        resolved: &ResolvedArtifactInstall,
        scope: SourceScope,
    ) -> Result<(), String> {
        Self::print_install_info(&resolved.info);
        self.confirm_native_install(&resolved.info)?;
        let expected = resolved
            .index_sha256
            .as_deref()
            .ok_or_else(|| "registry install without an index sha256".to_string())?;
        let file_name = format!("{}-{}.rpix", resolved.info.name, resolved.info.version);
        let (_url, outcome) = extension_registry::download_with_fallback_observed(
            self.registry_transport.as_ref(),
            &resolved.download_urls,
            &self.download_staging_dir(),
            &file_name,
            &resolved.info.version,
            Some(expected),
            self.download_observer(),
        )
        .map_err(|error| {
            format!(
                "Could not download {} {}: {}. The release artifact may have been pulled \
                 by its author.{}",
                resolved.info.name,
                resolved.info.version,
                error.message,
                self.partial_resume_hint(&file_name),
            )
        })?;
        let bytes = self.take_downloaded(outcome)?;
        let root = self.get_registry_install_root(scope)?;
        self.download_observer()
            .on_download_event(&DownloadEvent::Installing {
                target: root.join(&resolved.info.name),
            });
        let extracted = self.extract_for_activation(
            &bytes,
            &root,
            &resolved.info.name,
            &resolved.info.version,
        )?;
        self.land_extracted(extracted, &root, &resolved.info.name, None)
    }

    /// Extract and verify a `.rpix` into the directory the activation in
    /// effect uses (V19-09: `.staging/<name>-<version>-<pid>` on Windows).
    fn extract_for_activation<'a>(
        &'a self,
        bytes: &'a [u8],
        root: &Path,
        name: &str,
        version: &str,
    ) -> Result<extension_registry::ExtractedRpix, String> {
        let temp_dir = windows_update::generations::extraction_dir(
            root,
            name,
            version,
            self.extension_activation,
        );
        extension_registry::extract_and_verify_rpix_in(bytes, temp_dir, name, version)
    }

    /// `github:` channel install (design §7.1): download → sidecar sha256
    /// check → extract/verify → confirm against the *manifest* (the only
    /// source of author/capabilities for this channel) → activate with the
    /// source marker.
    fn run_github_install(
        &self,
        resolved: &ResolvedArtifactInstall,
        scope: SourceScope,
        source_string: &str,
    ) -> Result<(), String> {
        let staging = self.download_staging_dir();
        let artifact_name = format!("{}-{}.rpix", resolved.info.name, resolved.info.version);
        let (_url, outcome) = extension_registry::download_with_fallback_observed(
            self.registry_transport.as_ref(),
            &resolved.download_urls,
            &staging,
            &artifact_name,
            &resolved.info.version,
            None,
            self.download_observer(),
        )
        .map_err(|error| {
            format!(
                "Could not download {} {}: {}{}",
                resolved.info.name,
                resolved.info.version,
                error.message,
                self.partial_resume_hint(&artifact_name),
            )
        })?;
        let actual = outcome.sha256.clone();
        let bytes = self.take_downloaded(outcome)?;
        let sidecar_name = format!("{artifact_name}.sha256");
        let (_url, sidecar_outcome) = extension_registry::download_with_fallback_observed(
            self.registry_transport.as_ref(),
            &resolved.sidecar_urls,
            &staging,
            &sidecar_name,
            &resolved.info.version,
            None,
            self.download_observer(),
        )
        .map_err(|error| {
            format!(
                "Could not fetch the sha256 sidecar for {}: {}. Without it the download \
                 cannot be verified; aborting.{}",
                resolved.download_urls[0],
                error.message,
                self.partial_resume_hint(&sidecar_name)
            )
        })?;
        let sidecar = self.take_downloaded(sidecar_outcome)?;
        let expected =
            parse_sha256_sidecar(&String::from_utf8_lossy(&sidecar)).ok_or_else(|| {
                format!(
                    "The sha256 sidecar for {} is malformed; aborting the install",
                    resolved.info.name
                )
            })?;
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(format!(
                "Integrity check failed for {} {}: expected sha256 {expected}, got {actual}. \
                 The download was discarded.",
                resolved.info.name, resolved.info.version
            ));
        }
        let root = self.get_registry_install_root(scope)?;
        let extracted = self.extract_for_activation(
            &bytes,
            &root,
            &resolved.info.name,
            &resolved.info.version,
        )?;
        // The manifest is the only metadata source for this channel:
        // refine the confirmation table with what will actually run.
        let manifest = &extracted.manifest.raw;
        let string_field = |key: &str| {
            manifest
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let capabilities = manifest
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|array| {
                array
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let kind = if string_field("native").is_some() {
            ExtensionKind::Native
        } else {
            ExtensionKind::Wasm
        };
        let info = ExtensionInstallInfo {
            author: string_field("author").or(resolved.info.author.clone()),
            homepage: string_field("homepage").or(resolved.info.homepage.clone()),
            capabilities,
            kind,
            ..resolved.info.clone()
        };
        Self::print_install_info(&info);
        if let Err(error) = self.confirm_native_install(&info) {
            extracted.cleanup();
            return Err(error);
        }
        self.download_observer()
            .on_download_event(&DownloadEvent::Installing {
                target: root.join(&resolved.info.name),
            });
        self.land_extracted(extracted, &root, &resolved.info.name, Some(source_string))
    }

    fn install_registry_source(
        &self,
        source: &RegistrySource,
        scope: SourceScope,
        channel: UpdateChannel,
    ) -> Result<(), String> {
        if self.offline {
            return Err(format!(
                "Cannot install \"{}\" in offline mode (registry access is disabled)",
                source.name
            ));
        }
        let resolved = self.resolve_registry_install_with_channel(source, channel)?;
        println!(
            "Extension: {} {}",
            resolved.info.name, resolved.info.version
        );
        self.run_registry_install(&resolved, scope)
    }

    fn install_github_source(
        &self,
        source: &GithubReleaseSource,
        scope: SourceScope,
        source_string: &str,
    ) -> Result<(), String> {
        if self.offline {
            return Err(format!(
                "Cannot install \"github:{}/{}\" in offline mode",
                source.owner, source.repo
            ));
        }
        let (resolved, _tag) = self.resolve_github_install(source)?;
        println!(
            "Extension: {} {}",
            resolved.info.name, resolved.info.version
        );
        self.run_github_install(&resolved, scope, source_string)
    }

    /// Find the install directory of a `github:` source via the
    /// `.rpi-install-source` markers (offline-safe; the extension name is
    /// only known from the artifact itself).
    fn find_github_install_dir(
        &self,
        source: &GithubReleaseSource,
        scope: SourceScope,
    ) -> Option<PathBuf> {
        let root = self.get_registry_install_root(scope).ok()?;
        let entries = std::fs::read_dir(root).ok()?;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() || rpi_ext_host::install_layout::is_retired(&dir) {
                continue;
            }
            let Ok(marker) =
                std::fs::read_to_string(dir.join(extension_registry::GITHUB_INSTALL_MARKER_FILE))
            else {
                continue;
            };
            if let ParsedSource::GithubRelease(other) = parse_source(marker.trim())
                && other.owner.eq_ignore_ascii_case(&source.owner)
                && other.repo.eq_ignore_ascii_case(&source.repo)
            {
                return Some(dir);
            }
        }
        None
    }

    fn remove_registry_install(&self, name: &str, scope: SourceScope) -> Result<(), String> {
        let root = self.get_registry_install_root(scope)?;
        let dir = root.join(name);
        self.remove_install_container(&dir)
    }

    fn remove_github_install(
        &self,
        source: &GithubReleaseSource,
        scope: SourceScope,
    ) -> Result<(), String> {
        if let Some(dir) = self.find_github_install_dir(source, scope) {
            return self.remove_install_container(&dir);
        }
        Ok(())
    }

    /// Remove an extension install container. Under the generational
    /// layout (V19-09, R7.4.8 — every Windows install) the container is
    /// *retired*: pointer dropped, `.retired` written, so running instances
    /// keep their generation and every reader sees "not installed"; the
    /// startup cleanup scan removes the files once nobody uses them. The
    /// in-place layout (Unix) keeps the direct removal.
    fn remove_install_container(&self, dir: &Path) -> Result<(), String> {
        use crate::core::windows_update::generations::ExtensionActivation;
        if self.extension_activation != ExtensionActivation::InPlace {
            return crate::core::windows_update::generations::retire_container(
                &crate::core::windows_update::fs::RealFs,
                dir,
            )
            .map_err(|error| error.to_string());
        }
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Whether a registry resolution error means "the registry has no
    /// such extension" (HTTP 404), as opposed to transport/artifact
    /// failures. Binds to the message [`Self::resolve_registry_install_with_channel`]
    /// builds; `test_is_registry_not_found_binds_to_resolve_error`
    /// guards the coupling.
    fn is_registry_not_found(error: &str) -> bool {
        error.starts_with("No extension named")
    }

    /// P2-7: the channel-filtered resolution found no candidate (rc channel
    /// on a stable-only index, or an empty index). Binds ONLY to the
    /// "No installable version" shape — the "No version ... matches" shape
    /// is an explicit-range mismatch, which must stay a hard error on both
    /// channels (rc.12 review: previously both were degraded, silently
    /// masking range failures as "already up to date" on `--rc`).
    fn is_registry_no_installable_version(error: &str) -> bool {
        error.starts_with("No installable version of")
    }

    /// `installParsedSource` (package-manager.ts:1347-1356).
    ///
    /// Registry / `github:` sources are never auto-installed from
    /// `resolve()`: they materialize into the extension discovery roots at
    /// explicit `rpi install` time (a native build needs the confirmation
    /// gate), and the ext-host loader picks them up via its own one-level
    /// directory discovery (extension-distribution design §3.3).
    fn install_parsed_source(
        &self,
        parsed: &ParsedSource,
        scope: SourceScope,
    ) -> Result<(), String> {
        match parsed {
            ParsedSource::Npm(npm) => self.install_npm(npm, scope, scope == SourceScope::Temporary),
            ParsedSource::Git(git) => self.install_git(git, scope),
            ParsedSource::Local(_) => Ok(()),
            ParsedSource::Registry(_) | ParsedSource::GithubRelease(_) => Ok(()),
        }
    }

    /// `install` (package-manager.ts:994-1016).
    pub fn install(&self, source: &str, local: bool) -> Result<(), String> {
        self.install_with_channel(source, local, UpdateChannel::Stable)
    }

    /// [`Self::install`] 带 V14-19 更新通道（rpi 自有增补）：`rpi install
    /// <name> --rc` 按 [`UpdateChannel::PreRelease`] 解析 registry 源
    /// （rc 窗口安装尚无 stable 版本的第一方插件，如
    /// rpi-ask-user-question）；其余源不受通道影响。
    pub fn install_with_channel(
        &self,
        source: &str,
        local: bool,
        channel: UpdateChannel,
    ) -> Result<(), String> {
        let parsed = parse_source(source);
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        self.assert_project_trusted_for_scope(scope)?;
        self.with_progress(
            ProgressAction::Install,
            source,
            &format!("Installing {source}..."),
            || match &parsed {
                ParsedSource::Npm(npm) => self.install_npm(npm, scope, false),
                ParsedSource::Git(git) => self.install_git(git, scope),
                ParsedSource::Local(path) => {
                    let resolved = self.resolve_path(path);
                    if !resolved.exists() {
                        return Err(format!("Path does not exist: {}", resolved.display()));
                    }
                    Ok(())
                }
                ParsedSource::Registry(registry) => {
                    self.install_registry_source(registry, scope, channel)
                }
                ParsedSource::GithubRelease(github) => {
                    self.install_github_source(github, scope, source)
                }
            },
        )
    }

    /// `installAndPersist` (package-manager.ts:1018-1021).
    pub fn install_and_persist(&mut self, source: &str, local: bool) -> Result<(), String> {
        self.install_and_persist_with_channel(source, local, UpdateChannel::Stable)
    }

    /// [`Self::install_and_persist`] 带更新通道（`rpi install --rc`）。
    pub fn install_and_persist_with_channel(
        &mut self,
        source: &str,
        local: bool,
        channel: UpdateChannel,
    ) -> Result<(), String> {
        self.install_with_channel(source, local, channel)?;
        self.add_source_to_settings(source, local)?;
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        self.apply_installed_default_settings(source, scope)?;
        Ok(())
    }

    /// Apply a freshly installed extension's manifest `defaultSettings`
    /// (extension-distribution §4) to the global settings. Only absent
    /// top-level keys are written; user/project-scoped values win and a
    /// project-local install never touches global config.
    fn apply_installed_default_settings(
        &mut self,
        source: &str,
        scope: SourceScope,
    ) -> Result<(), String> {
        if scope != SourceScope::User {
            return Ok(());
        }
        let Some(dir) = self.get_installed_path(source, scope) else {
            return Ok(());
        };
        let Some(defaults) = extension_registry::installed_extension_default_settings(&dir) else {
            return Ok(());
        };
        self.settings_manager
            .apply_global_defaults(&defaults)
            .map_err(|error| {
                format!("Installed {source}, but could not apply its default settings: {error}")
            })?;
        Ok(())
    }

    /// Apply only defaults whose per-key migration version increased from the
    /// manifest installed before this update. Legacy manifests have version
    /// zero, including rc installs that carried defaults before update
    /// migrations existed. Unversioned defaults remain install-only.
    fn apply_updated_default_settings(
        &mut self,
        source: &str,
        scope: SourceScope,
        previous_migration: serde_json::Map<String, Value>,
    ) -> Result<(), String> {
        if scope != SourceScope::User {
            return Ok(());
        }
        let Some(dir) = self.get_installed_path(source, scope) else {
            return Ok(());
        };
        let Some(defaults) = extension_registry::installed_extension_default_settings(&dir) else {
            return Ok(());
        };
        let migration = extension_registry::installed_extension_default_settings_migration(&dir)
            .unwrap_or_default();
        let defaults: serde_json::Map<String, Value> = defaults
            .into_iter()
            .filter(|(key, _)| {
                let next = migration.get(key).and_then(Value::as_u64);
                let previous = previous_migration
                    .get(key)
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                next.is_some_and(|version| version > previous)
            })
            .collect();
        self.settings_manager
            .apply_global_defaults(&defaults)
            .map_err(|error| {
                format!("Updated {source}, but could not apply its default settings: {error}")
            })?;
        Ok(())
    }

    /// `remove` (package-manager.ts:1023-1041).
    pub fn remove(&self, source: &str, local: bool) -> Result<(), String> {
        let parsed = parse_source(source);
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        self.assert_project_trusted_for_scope(scope)?;
        self.with_progress(
            ProgressAction::Remove,
            source,
            &format!("Removing {source}..."),
            || match &parsed {
                ParsedSource::Npm(npm) => self.uninstall_npm(npm, scope),
                ParsedSource::Git(git) => self.remove_git(git, scope),
                ParsedSource::Local(_) => Ok(()),
                ParsedSource::Registry(registry) => {
                    self.remove_registry_install(&registry.name, scope)
                }
                ParsedSource::GithubRelease(github) => self.remove_github_install(github, scope),
            },
        )
    }

    /// `removeAndPersist` (package-manager.ts:1043-1046), extended to report
    /// success for discovered artifact installs that have no settings entry.
    pub fn remove_and_persist(&mut self, source: &str, local: bool) -> Result<bool, String> {
        let scope = if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        let installed = matches!(
            parse_source(source),
            ParsedSource::Registry(_) | ParsedSource::GithubRelease(_)
        ) && self.get_installed_path(source, scope).is_some();
        self.remove(source, local)?;
        let settings_removed = self.remove_source_from_settings(source, local)?;
        Ok(settings_removed || installed)
    }

    /// `getInstalledPath` (package-manager.ts:862-878).
    pub fn get_installed_path(&self, source: &str, scope: SourceScope) -> Option<PathBuf> {
        match parse_source(source) {
            ParsedSource::Npm(npm) => {
                let path = self.get_npm_install_path(&npm, scope);
                path.exists().then_some(path)
            }
            ParsedSource::Git(git) => {
                let path = self.get_git_install_path(&git, scope).ok()?;
                path.exists().then_some(path)
            }
            ParsedSource::Local(local) => {
                let base_dir = self.get_base_dir_for_scope(scope);
                let path = self.resolve_path_from_base(&local, &base_dir);
                path.exists().then_some(path)
            }
            ParsedSource::Registry(registry) => {
                let root = self.get_registry_install_root(scope).ok()?;
                // ADR-0050 (V19-09): the container resolves to its live
                // generation (or the legacy flat directory); a container
                // retired by `rpi remove` is not installed.
                let path =
                    rpi_ext_host::install_layout::resolve_install_dir(&root.join(&registry.name))?;
                path.exists().then_some(path)
            }
            ParsedSource::GithubRelease(github) => self.find_github_install_dir(&github, scope),
        }
    }

    /// `listConfiguredPackages` (package-manager.ts:966-992).
    pub fn list_configured_packages(&self) -> Vec<ConfiguredPackage> {
        let mut configured = Vec::new();
        for pkg in DefaultPackageManager::packages_of(&self.settings_manager.get_global_settings())
        {
            let source = Self::package_source_string(&pkg).to_string();
            configured.push(ConfiguredPackage {
                filtered: matches!(pkg, PackageSource::Filtered(_)),
                untracked: false,
                installed_path: self.get_installed_path(&source, SourceScope::User),
                source,
                scope: SourceScope::User,
            });
        }
        for pkg in DefaultPackageManager::packages_of(&self.settings_manager.get_project_settings())
        {
            let source = Self::package_source_string(&pkg).to_string();
            configured.push(ConfiguredPackage {
                filtered: matches!(pkg, PackageSource::Filtered(_)),
                untracked: false,
                installed_path: self.get_installed_path(&source, SourceScope::Project),
                source,
                scope: SourceScope::Project,
            });
        }
        // Rpi-specific (loader parity, design §3.3): installed extensions
        // without a settings entry still load at runtime — list them with
        // an `untracked` marker instead of hiding them.
        for discovered in self.discover_installed_extension_sources() {
            let identity = self.get_package_identity(&discovered.source, Some(discovered.scope));
            if configured.iter().any(|entry| {
                self.get_package_identity(&entry.source, Some(entry.scope)) == identity
            }) {
                continue;
            }
            let (source, scope) = (discovered.source, discovered.scope);
            configured.push(ConfiguredPackage {
                source: source.clone(),
                scope,
                filtered: false,
                untracked: true,
                installed_path: self.get_installed_path(&source, scope),
            });
        }
        configured
    }

    // -------------------------------------------------------------------
    // Update orchestration (package-manager.ts:1048-1238, 1385-1416)
    // -------------------------------------------------------------------

    /// V18-12 FR-H: npm/git/local sources keep their native `@version`/
    /// `@ref` grammar; `--version` is only meaningful for registry and
    /// `github:` sources whose target is resolved by the host.
    pub fn exact_version_source_error(source: &str) -> Option<String> {
        match parse_source(source) {
            ParsedSource::Registry(_) | ParsedSource::GithubRelease(_) => None,
            ParsedSource::Npm(_) => {
                let source_without_version = source
                    .rsplit_once('@')
                    .filter(|(prefix, suffix)| {
                        !prefix.ends_with(':')
                            && (parse_npm_version(suffix).is_some()
                                || get_npm_version_range(Some(suffix)).is_some())
                    })
                    .map(|(prefix, _)| prefix.to_string())
                    .unwrap_or_else(|| source.to_string());
                Some(format!(
                    "The npm source \"{source}\" already pins versions with @<version>; use \
                     \"rpi update {source_without_version}@<version>\" instead of --version"
                ))
            }
            ParsedSource::Git(_) => Some(format!(
                "The git source \"{source}\" already pins refs with @<ref>; use \
                 \"rpi update {source}@<ref>\" instead of --version"
            )),
            ParsedSource::Local(_) => Some(format!(
                "Local sources have no versions; \"{source}\" cannot be pinned with --version"
            )),
        }
    }

    /// `update` (package-manager.ts:1048-1078): update every configured
    /// package, or only the one whose identity matches `source`.
    ///
    /// Rpi-specific (extension-distribution design §3.3, loader parity):
    /// the extension loader discovers *every* manifest-carrying directory
    /// under the registry install roots, regardless of settings. A full
    /// update (`rpi update --extensions`) therefore also re-resolves
    /// installed-but-untracked extensions (older installs, hand-copied
    /// dev builds, orphaned `github:` directories); a single-source
    /// update matches them by identity too.
    pub fn update(&mut self, source: Option<&str>) -> Result<(), String> {
        self.update_with_channel(source, UpdateChannel::Stable)
    }

    /// [`Self::update`] 带 V14-19 更新通道（rpi 自有，无上游对照）：
    /// [`UpdateChannel::PreRelease`]（`rpi update --extensions --rc`）让
    /// 预发布版本参与 registry 最高版本竞选；缺省 [`UpdateChannel::Stable`]
    /// 与旧行为一致（预发布被 [`extension_registry::select_registry_version`]
    /// 过滤）。`github:`/npm/git 源不感知通道（R6.3.4）。
    pub fn update_with_channel(
        &mut self,
        source: Option<&str>,
        channel: UpdateChannel,
    ) -> Result<(), String> {
        self.update_with_channel_exact(source, channel, None)
    }

    /// V18-12 FR-H: update with an optional exact version pin (single
    /// source only; the CLI enforces the arity/conflict rules). The
    /// shipped path is the two-phase plan/apply pair so the legacy and
    /// planned paths can never diverge.
    pub fn update_with_channel_exact(
        &mut self,
        source: Option<&str>,
        channel: UpdateChannel,
        exact_version: Option<&str>,
    ) -> Result<(), String> {
        if let Some(exact) = exact_version {
            if let Some(source) = source
                && let Some(error) = Self::exact_version_source_error(source)
            {
                return Err(error);
            }
            let _ = exact;
        }
        let plan = self.plan_updates(source, channel, exact_version)?;
        let (_, error) = self.apply_update_plan(&plan);
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Shared source collection for `update` and the V18-12 two-phase
    /// plan: configured packages (global first), matching the requested
    /// identity, plus untracked registry/`github:` installs.
    fn collect_update_sources(
        &self,
        source: Option<&str>,
    ) -> Result<Vec<ConfiguredUpdateSource>, String> {
        let global_settings = self.settings_manager.get_global_settings();
        let project_settings = self.settings_manager.get_project_settings();
        let identity = source.map(|source| self.get_package_identity(source, None));
        let mut matched = false;
        let mut update_sources: Vec<ConfiguredUpdateSource> = Vec::new();

        for (settings, scope) in [
            (&global_settings, SourceScope::User),
            (&project_settings, SourceScope::Project),
        ] {
            for pkg in Self::packages_of(settings) {
                let source_str = Self::package_source_string(&pkg);
                if let Some(identity) = &identity
                    && &self.get_package_identity(source_str, Some(scope)) != identity
                {
                    continue;
                }
                matched = true;
                update_sources.push(ConfiguredUpdateSource {
                    source: source_str.to_string(),
                    scope,
                    tracked: true,
                });
            }
        }

        // Untracked installs join the batch (deduped by identity against
        // the settings-derived entries so a package is updated once).
        for discovered in self.discover_installed_extension_sources() {
            let discovered_identity =
                self.get_package_identity(&discovered.source, Some(discovered.scope));
            if update_sources.iter().any(|entry| {
                self.get_package_identity(&entry.source, Some(entry.scope)) == discovered_identity
            }) {
                continue;
            }
            if let Some(identity) = &identity
                && &discovered_identity != identity
            {
                continue;
            }
            matched = true;
            update_sources.push(discovered);
        }

        if let Some(source) = source
            && !matched
        {
            let mut configured = Self::packages_of(&global_settings);
            configured.extend(Self::packages_of(&project_settings));
            return Err(self.build_no_matching_package_message(source, &configured));
        }
        Ok(update_sources)
    }

    /// V18-12 FR-D: resolve every source into a plan row before any
    /// download or confirmation. Per-source resolution failures become
    /// `Error` rows so the remaining sources still run.
    pub fn plan_updates(
        &self,
        source: Option<&str>,
        channel: UpdateChannel,
        exact_version: Option<&str>,
    ) -> Result<UpdatePlan, String> {
        let update_sources = self.collect_update_sources(source)?;
        let mut plan = UpdatePlan::default();
        if self.offline || update_sources.is_empty() {
            return Ok(plan);
        }
        for entry in update_sources {
            if let Some((extension, removal_source)) = self.deprecated_update_source(&entry) {
                plan.entries.push(UpdatePlanEntry {
                    source: entry.source.clone(),
                    current: None,
                    target: None,
                    kind: "deprecated",
                    action: UpdatePlanAction::Skipped,
                    note: Some(deprecated_extensions::update_skip_message(
                        extension,
                        &entry.source,
                        &removal_source,
                        entry.scope == SourceScope::Project,
                    )),
                    pinned: false,
                    scope: entry.scope,
                    npm: None,
                    git: None,
                    resolved: None,
                });
                continue;
            }
            let mut row = UpdatePlanEntry {
                source: entry.source.clone(),
                current: None,
                target: None,
                kind: "unknown",
                action: UpdatePlanAction::Skipped,
                note: None,
                pinned: exact_version.is_some(),
                scope: entry.scope,
                npm: None,
                git: None,
                resolved: None,
            };
            match parse_source(&entry.source) {
                ParsedSource::Npm(parsed) if parsed.pinned => {
                    row.kind = "npm";
                    row.action = UpdatePlanAction::Skipped;
                    row.current = self
                        .get_managed_npm_install_path(&parsed, entry.scope)
                        .ok()
                        .and_then(|path| self.get_installed_npm_version(&path));
                    row.note = Some(format!(
                        "pinned npm version ({}) is not changed by update",
                        parsed.version.as_deref().unwrap_or(&parsed.spec)
                    ));
                }
                ParsedSource::Npm(parsed) => {
                    row.kind = "npm";
                    let path = self.get_managed_npm_install_path(&parsed, entry.scope).ok();
                    row.current = path
                        .as_deref()
                        .and_then(|path| self.get_installed_npm_version(path));
                    match self.get_latest_npm_version(&parsed.name, parsed.range.as_deref()) {
                        Ok(target) => {
                            row.target = Some(target.clone());
                            row.action = if row.current.as_deref() == Some(target.as_str()) {
                                UpdatePlanAction::UpToDate
                            } else {
                                UpdatePlanAction::Update
                            };
                        }
                        Err(error) => {
                            // Legacy parity: a version lookup failure must
                            // still attempt `npm install` (the install
                            // itself reports the real failure), not turn
                            // the source into a plan error.
                            row.action = UpdatePlanAction::Update;
                            row.note = Some(format!(
                                "version lookup failed ({error}); attempting npm install"
                            ));
                        }
                    }
                    row.npm = Some(NpmUpdateTarget {
                        scope: entry.scope,
                        parsed,
                    });
                }
                ParsedSource::Git(parsed) => {
                    row.kind = "git";
                    row.current = self
                        .get_git_install_path(&parsed, entry.scope)
                        .ok()
                        .and_then(|path| extension_registry::installed_extension_version(&path));
                    row.target = parsed.ref_.clone().or_else(|| Some("latest".to_string()));
                    row.action = UpdatePlanAction::Update;
                    row.git = Some(GitUpdateEntry {
                        scope: entry.scope,
                        parsed,
                    });
                }
                ParsedSource::Registry(registry) => {
                    row.kind = "registry";
                    let exact_registry = exact_version.map(|exact| RegistrySource {
                        name: registry.name.clone(),
                        range: Some(exact.to_string()),
                    });
                    match self.resolve_registry_install_with_channel(
                        exact_registry.as_ref().unwrap_or(&registry),
                        channel,
                    ) {
                        Ok(resolved) => {
                            row.current = self
                                .get_registry_install_root(entry.scope)
                                .ok()
                                .map(|root| root.join(&resolved.info.name))
                                .and_then(|dir| {
                                    extension_registry::installed_extension_version(&dir)
                                });
                            row.target = Some(resolved.info.version.clone());
                            row.action = if exact_version.is_some()
                                || row.current.as_deref().is_none_or(|current| {
                                    is_newer_package_version(&resolved.info.version, current)
                                }) {
                                UpdatePlanAction::Update
                            } else {
                                UpdatePlanAction::UpToDate
                            };
                            row.resolved = Some(resolved);
                        }
                        Err(error) if !entry.tracked && Self::is_registry_not_found(&error) => {
                            row.action = UpdatePlanAction::Untracked;
                            row.note = Some(format!(
                                "not in the registry (untracked install; use \"{APP_NAME} install {}\" \
                                 or remove the directory to manage it)",
                                entry.source,
                                APP_NAME = config::APP_NAME,
                            ));
                        }
                        // P2-7 parity: an RC channel over a stable-only
                        // index is "already up to date", not a failure.
                        Err(error)
                            if channel == UpdateChannel::PreRelease
                                && Self::is_registry_no_installable_version(&error) =>
                        {
                            row.action = UpdatePlanAction::UpToDate;
                            row.note = Some(
                                "already up to date (no pre-release versions published)"
                                    .to_string(),
                            );
                        }
                        Err(error) => {
                            row.action = UpdatePlanAction::Error;
                            row.note = Some(error);
                        }
                    }
                }
                ParsedSource::GithubRelease(github) => {
                    row.kind = "github";
                    let resolved = match exact_version {
                        Some(exact) => self.resolve_github_exact(&github, exact),
                        None => self.resolve_github_install(&github),
                    };
                    match resolved {
                        Ok((resolved, _tag)) => {
                            row.current =
                                self.find_github_install_dir(&github, entry.scope).and_then(
                                    |dir| extension_registry::installed_extension_version(&dir),
                                );
                            row.target = Some(resolved.info.version.clone());
                            row.action = if exact_version.is_some()
                                || row.current.as_deref().is_none_or(|current| {
                                    is_newer_package_version(&resolved.info.version, current)
                                }) {
                                UpdatePlanAction::Update
                            } else {
                                UpdatePlanAction::UpToDate
                            };
                            row.resolved = Some(resolved);
                        }
                        Err(error) => {
                            row.action = UpdatePlanAction::Error;
                            row.note = Some(error);
                        }
                    }
                }
                ParsedSource::Local(_) => {
                    row.kind = "local";
                    row.action = UpdatePlanAction::Local;
                    row.note = Some("local (not managed by update)".to_string());
                }
            }
            plan.entries.push(row);
        }
        Ok(plan)
    }

    fn git_head(&self, target_dir: &Path) -> Option<String> {
        if !target_dir.exists() {
            return None;
        }
        self.runner
            .run_capture(
                &CommandRequest::new("git", &["rev-parse", "HEAD"])
                    .with_cwd(target_dir)
                    .with_timeout(NETWORK_TIMEOUT),
            )
            .ok()
            .map(|head| head.trim().to_owned())
            .filter(|head| !head.is_empty())
    }

    fn installed_update_version(&self, entry: &UpdatePlanEntry) -> Option<String> {
        if let Some(git) = &entry.git {
            return self
                .get_git_install_path(&git.parsed, git.scope)
                .ok()
                .and_then(|path| self.git_head(&path));
        }
        if let Some(npm) = &entry.npm {
            return self
                .get_managed_npm_install_path(&npm.parsed, npm.scope)
                .ok()
                .and_then(|path| self.get_installed_npm_version(&path));
        }
        self.get_installed_path(&entry.source, entry.scope)
            .and_then(|path| extension_registry::installed_extension_version(&path))
    }

    /// V18-12 FR-D: execute a plan produced by [`Self::plan_updates`].
    /// Registry/`github:` rows reuse the cached resolution; npm/git rows
    /// still go through the command runner. One failing source does not
    /// stop the rest; the first error is returned after the loop.
    pub fn apply_update_plan(&mut self, plan: &UpdatePlan) -> (UpdateApplySummary, Option<String>) {
        let mut summary = UpdateApplySummary::default();
        let mut first_error: Option<String> = None;
        for entry in &plan.entries {
            match entry.action {
                UpdatePlanAction::UpToDate => {
                    summary.up_to_date += 1;
                    if entry
                        .note
                        .as_deref()
                        .is_some_and(|note| note.contains("no pre-release versions published"))
                    {
                        self.emit_progress(&ProgressEvent {
                            kind: ProgressKind::Start,
                            action: ProgressAction::Update,
                            source: entry.source.clone(),
                            message: Some(format!(
                                "{} is already up to date (no pre-release versions published)",
                                entry.source
                            )),
                        });
                    }
                }
                UpdatePlanAction::Local
                | UpdatePlanAction::Untracked
                | UpdatePlanAction::Skipped => {
                    summary.skipped += 1;
                }
                UpdatePlanAction::Error => {
                    summary.failed += 1;
                    if first_error.is_none() {
                        first_error = entry
                            .note
                            .clone()
                            .or_else(|| Some(format!("Could not update {}", entry.source)));
                    }
                }
                UpdatePlanAction::Update => {
                    let previous_migration = if entry.scope == SourceScope::User {
                        self.get_installed_path(&entry.source, entry.scope)
                            .and_then(|dir| {
                                extension_registry::installed_extension_default_settings_migration(
                                    &dir,
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        serde_json::Map::new()
                    };
                    let previous_git_head = entry.git.as_ref().and_then(|git| {
                        self.get_git_install_path(&git.parsed, git.scope)
                            .ok()
                            .and_then(|path| self.git_head(&path))
                    });
                    let result = if let Some(npm) = &entry.npm {
                        let spec = match &npm.parsed.version {
                            Some(_) => npm.parsed.spec.clone(),
                            None => format!("{}@latest", npm.parsed.name),
                        };
                        self.with_progress(
                            ProgressAction::Update,
                            &entry.source,
                            &format!("Updating {}...", entry.source),
                            || self.install_npm_batch(&[spec], npm.scope),
                        )
                    } else if let Some(git) = &entry.git {
                        self.with_progress(
                            ProgressAction::Update,
                            &entry.source,
                            &format!("Updating {}...", entry.source),
                            || self.update_git(&git.parsed, git.scope),
                        )
                    } else if let Some(resolved) = &entry.resolved {
                        match parse_source(&entry.source) {
                            ParsedSource::GithubRelease(_) => self.with_progress(
                                ProgressAction::Update,
                                &entry.source,
                                &format!(
                                    "Updating {} to {}...",
                                    entry.source, resolved.info.version
                                ),
                                || self.run_github_install(resolved, entry.scope, &entry.source),
                            ),
                            _ => self.with_progress(
                                ProgressAction::Update,
                                &entry.source,
                                &format!(
                                    "Updating {} to {}...",
                                    entry.source, resolved.info.version
                                ),
                                || self.run_registry_install(resolved, entry.scope),
                            ),
                        }
                    } else {
                        Err(format!(
                            "No resolved artifact for update plan row {}",
                            entry.source
                        ))
                    };
                    let result = match result {
                        Ok(()) => self.apply_updated_default_settings(
                            &entry.source,
                            entry.scope,
                            previous_migration,
                        ),
                        Err(error) => Err(error),
                    };
                    match result {
                        Ok(()) => {
                            summary.updated += 1;
                            let previous = if entry.git.is_some() {
                                previous_git_head
                            } else {
                                entry.current.clone()
                            };
                            let next = self.installed_update_version(entry);
                            if self.extension_activation
                                == windows_update::generations::ExtensionActivation::Stage
                            {
                                // V19-09 `--all` on Windows: the extension
                                // is staged with the executable.
                                self.emit_progress(&ProgressEvent {
                                    kind: ProgressKind::Result,
                                    action: ProgressAction::Update,
                                    source: entry.source.clone(),
                                    message: Some(format!(
                                        "{} staged {} -> {} (takes effect the next time rpi starts)",
                                        entry.source,
                                        previous.as_deref().unwrap_or("(none)"),
                                        entry.target.as_deref().unwrap_or("(none)")
                                    )),
                                });
                            } else if previous != next {
                                self.emit_progress(&ProgressEvent {
                                    kind: ProgressKind::Result,
                                    action: ProgressAction::Update,
                                    source: entry.source.clone(),
                                    message: Some(entry.update_result_message(
                                        previous.as_deref(),
                                        next.as_deref(),
                                    )),
                                });
                            } else if entry.npm.is_some()
                                && previous.is_some()
                                && next.is_some()
                                && entry.target != next
                                && let Some(target) = entry.target.as_deref()
                            {
                                self.emit_progress(&ProgressEvent {
                                    kind: ProgressKind::Progress,
                                    action: ProgressAction::Update,
                                    source: entry.source.clone(),
                                    message: Some(format!(
                                        "{} is still {} (registry reports {target}); npm registry metadata may be stale, try again in a few minutes",
                                        entry.source,
                                        next.as_deref().unwrap_or_default()
                                    )),
                                });
                            }
                        }
                        Err(error) => {
                            summary.failed += 1;
                            self.emit_progress(&ProgressEvent {
                                kind: ProgressKind::Error,
                                action: ProgressAction::Update,
                                source: entry.source.clone(),
                                message: Some(error.clone()),
                            });
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                }
            }
        }
        (summary, first_error)
    }

    /// Installed-but-untracked extension sources (rpi-specific; design
    /// §3.3 loader parity): one entry per manifest-carrying `<name>/`
    /// directory under the registry install roots that no settings
    /// `packages` entry covers. `.tmp-<pid>` / `.old-<pid>` staging
    /// directories are skipped; the source is the
    /// [`extension_registry::GITHUB_INSTALL_MARKER_FILE`] content when
    /// present, else the manifest (fallback: directory) name as a bare
    /// registry source. Only registry / `github:` identities are
    /// returned — they are the only kinds update can re-resolve (design
    /// §7.2). The project root is scanned only for a trusted project.
    fn discover_installed_extension_sources(&self) -> Vec<ConfiguredUpdateSource> {
        let mut discovered = Vec::new();
        for scope in [SourceScope::User, SourceScope::Project] {
            if scope == SourceScope::Project && !self.settings_manager.is_project_trusted() {
                continue;
            }
            let Ok(root) = self.get_registry_install_root(scope) else {
                continue;
            };
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let Some(dir_name) = dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if dir_name.contains(".tmp-")
                    || dir_name.contains(".old-")
                    || rpi_ext_host::install_layout::is_reserved_container_entry(dir_name)
                {
                    continue;
                }
                // ADR-0050 (V19-09): the manifest lives in the generation the
                // container's pointer names (flat: the container itself); a
                // retired container is no install.
                let Some(install) = rpi_ext_host::install_layout::resolve_install_dir(&dir) else {
                    continue;
                };
                if !install.join("rpi-extension.json").is_file() {
                    continue;
                }
                let source = match std::fs::read_to_string(
                    dir.join(extension_registry::GITHUB_INSTALL_MARKER_FILE),
                ) {
                    Ok(marker) if !marker.trim().is_empty() => marker.trim().to_string(),
                    _ => extension_registry::installed_extension_name(&dir)
                        .unwrap_or_else(|| dir_name.to_string()),
                };
                if !matches!(
                    parse_source(&source),
                    ParsedSource::Registry(_) | ParsedSource::GithubRelease(_)
                ) {
                    continue;
                }
                discovered.push(ConfiguredUpdateSource {
                    source,
                    scope,
                    tracked: false,
                });
            }
        }
        discovered
    }

    /// Rpi-specific (v0.1.6 built-in MCP): deprecated extensions are never
    /// updated again. A source counts as deprecated when its registry name,
    /// or the manifest name of its installed directory, matches
    /// [`deprecated_extensions::DEPRECATED_EXTENSIONS`]. Returns the table
    /// record plus the `rpi remove` argument for the guidance note
    /// (the `.rpi-install-source` marker names `github:` installs).
    fn deprecated_update_source(
        &self,
        entry: &ConfiguredUpdateSource,
    ) -> Option<(&'static deprecated_extensions::DeprecatedExtension, String)> {
        match parse_source(&entry.source) {
            // The registry name is authoritative and needs no filesystem
            // probe; a present install directory only refines the removal
            // source (registry installs never carry the github marker).
            ParsedSource::Registry(registry) => {
                let extension = deprecated_extensions::deprecated_extension(&registry.name)?;
                let removal_source = self
                    .get_registry_install_root(entry.scope)
                    .ok()
                    .map(|root| root.join(&registry.name))
                    .filter(|dir| dir.is_dir())
                    .map(|dir| deprecated_extensions::removal_source_for_dir(&dir, &registry.name))
                    .unwrap_or_else(|| registry.name.clone());
                Some((extension, removal_source))
            }
            // Other channels identify through the installed manifest.
            _ => {
                let installed = self.deprecation_installed_dir(&entry.source, entry.scope)?;
                let name = deprecated_extensions::installed_extension_dir_name(&installed)?;
                let extension = deprecated_extensions::deprecated_extension(&name)?;
                Some((
                    extension,
                    deprecated_extensions::removal_source_for_dir(&installed, &name),
                ))
            }
        }
    }

    /// Installed directory for the deprecation probe, without the npm
    /// legacy-global fallback of [`Self::get_installed_path`]: that fallback
    /// shells out to `npm root -g` and would break the "pinned npm sources
    /// run no command" invariant (`test_update_pinned_npm_is_skipped`).
    fn deprecation_installed_dir(&self, source: &str, scope: SourceScope) -> Option<PathBuf> {
        let path = match parse_source(source) {
            ParsedSource::GithubRelease(github) => self.find_github_install_dir(&github, scope)?,
            ParsedSource::Npm(npm) => self.get_managed_npm_install_path(&npm, scope).ok()?,
            ParsedSource::Git(git) => self.get_git_install_path(&git, scope).ok()?,
            ParsedSource::Registry(_) | ParsedSource::Local(_) => return None,
        };
        path.exists().then_some(path)
    }

    /// `installNpmBatch` (package-manager.ts:1169-1173).
    fn install_npm_batch(&self, specs: &[String], scope: SourceScope) -> Result<(), String> {
        let install_root = self.get_npm_install_root(scope, false)?;
        self.ensure_npm_project(&install_root)?;
        let args = self.get_npm_install_args(specs, &install_root)?;
        self.run_npm_command(&args, None)
    }

    /// `checkForAvailableUpdates` (package-manager.ts:1175-1238): local and
    /// pinned sources never report updates; the per-package checks run with
    /// concurrency 4. Offline returns an empty list. The running host version
    /// selects the stable or pre-release registry channel.
    pub fn check_for_available_updates(&self) -> Result<Vec<PackageUpdate>, String> {
        self.check_for_available_updates_with_channel(channel_of_version(config::VERSION))
    }

    /// Update probe with an explicit registry channel. Discovered installs
    /// participate too, matching the extensions that the loader and `update`
    /// can see even when an installer left them without a settings entry.
    pub fn check_for_available_updates_with_channel(
        &self,
        channel: UpdateChannel,
    ) -> Result<Vec<PackageUpdate>, String> {
        if self.offline {
            return Ok(Vec::new());
        }

        let mut all_packages: Vec<(PackageSource, SourceScope)> = Vec::new();
        for pkg in Self::packages_of(&self.settings_manager.get_project_settings()) {
            all_packages.push((pkg, SourceScope::Project));
        }
        for pkg in Self::packages_of(&self.settings_manager.get_global_settings()) {
            all_packages.push((pkg, SourceScope::User));
        }
        let package_sources = self.dedupe_packages(all_packages);

        // Settings only carry user/project entries; the temporary-scope
        // filter is upstream parity (package-manager.ts:1191-1195).
        let mut checks: Vec<(String, SourceScope)> = package_sources
            .iter()
            .filter(|(_, scope)| *scope != SourceScope::Temporary)
            .map(|(pkg, scope)| (Self::package_source_string(pkg).to_string(), *scope))
            .collect();
        for discovered in self.discover_installed_extension_sources() {
            let identity = self.get_package_identity(&discovered.source, Some(discovered.scope));
            if package_sources.iter().any(|(pkg, scope)| {
                self.get_package_identity(Self::package_source_string(pkg), Some(*scope))
                    == identity
            }) {
                continue;
            }
            checks.push((discovered.source, discovered.scope));
        }
        let results = run_with_concurrency(
            checks
                .iter()
                .map(|(source, scope)| {
                    let manager = &*self;
                    move || manager.check_one_for_available_update(source, *scope, channel)
                })
                .collect(),
            UPDATE_CHECK_CONCURRENCY,
        )?;
        Ok(results.into_iter().flatten().collect())
    }

    /// One `checkForAvailableUpdates` probe (package-manager.ts:1196-1234).
    /// Registry resolution failures are non-updates, matching the existing
    /// best-effort npm/git startup probes.
    fn check_one_for_available_update(
        &self,
        source: &str,
        scope: SourceScope,
        channel: UpdateChannel,
    ) -> Result<Option<PackageUpdate>, String> {
        match parse_source(source) {
            ParsedSource::Local(_) => Ok(None),
            ParsedSource::Npm(parsed) => {
                if parsed.pinned {
                    return Ok(None);
                }
                let installed_path = self.get_npm_install_path(&parsed, scope);
                if !installed_path.exists() {
                    return Ok(None);
                }
                if !self.npm_has_available_update(&parsed, &installed_path) {
                    return Ok(None);
                }
                Ok(Some(PackageUpdate {
                    source: source.to_string(),
                    display_name: parsed.name,
                    kind: PackageUpdateKind::Npm,
                    scope,
                }))
            }
            ParsedSource::Git(parsed) => {
                if parsed.pinned {
                    return Ok(None);
                }
                let installed_path = self.get_git_install_path(&parsed, scope)?;
                if !installed_path.exists() {
                    return Ok(None);
                }
                if !self.git_has_available_update(&installed_path) {
                    return Ok(None);
                }
                Ok(Some(PackageUpdate {
                    source: source.to_string(),
                    display_name: format!("{}/{}", parsed.host, parsed.path),
                    kind: PackageUpdateKind::Git,
                    scope,
                }))
            }
            ParsedSource::Registry(parsed) => {
                let Some(installed_path) = self.get_installed_path(source, scope) else {
                    return Ok(None);
                };
                let Some(current) =
                    extension_registry::installed_extension_version(&installed_path)
                else {
                    return Ok(None);
                };
                let Ok(resolved) = self.resolve_registry_install_with_channel(&parsed, channel)
                else {
                    return Ok(None);
                };
                if !is_newer_package_version(&resolved.info.version, &current) {
                    return Ok(None);
                }
                Ok(Some(PackageUpdate {
                    source: source.to_string(),
                    display_name: parsed.name,
                    kind: PackageUpdateKind::Registry,
                    scope,
                }))
            }
            ParsedSource::GithubRelease(parsed) => {
                let Some(installed_path) = self.find_github_install_dir(&parsed, scope) else {
                    return Ok(None);
                };
                let Some(current) =
                    extension_registry::installed_extension_version(&installed_path)
                else {
                    return Ok(None);
                };
                let Ok((resolved, _tag)) = self.resolve_github_install(&parsed) else {
                    return Ok(None);
                };
                if !is_newer_package_version(&resolved.info.version, &current) {
                    return Ok(None);
                }
                Ok(Some(PackageUpdate {
                    source: source.to_string(),
                    display_name: format!("{}/{}", parsed.owner, parsed.repo),
                    kind: PackageUpdateKind::GithubRelease,
                    scope,
                }))
            }
        }
    }

    /// `buildNoMatchingPackageMessage` (package-manager.ts:1385-1391).
    pub fn build_no_matching_package_message(
        &self,
        source: &str,
        configured_packages: &[PackageSource],
    ) -> String {
        match self.find_suggested_configured_source(source, configured_packages) {
            None => format!("No matching package found for {source}"),
            Some(suggestion) => {
                format!("No matching package found for {source}. Did you mean {suggestion}?")
            }
        }
    }

    /// `findSuggestedConfiguredSource` (package-manager.ts:1393-1416): an
    /// npm name/spec or git `host/path[@ref]` shorthand suggests the
    /// configured source string.
    fn find_suggested_configured_source(
        &self,
        source: &str,
        configured_packages: &[PackageSource],
    ) -> Option<String> {
        let trimmed = source.trim();
        for pkg in configured_packages {
            let source_str = Self::package_source_string(pkg);
            match parse_source(source_str) {
                ParsedSource::Npm(npm) => {
                    if trimmed == npm.name || trimmed == npm.spec {
                        return Some(source_str.to_string());
                    }
                }
                ParsedSource::Git(git) => {
                    let shorthand = format!("{}/{}", git.host, git.path);
                    let matches_shorthand = trimmed == shorthand
                        || git
                            .ref_
                            .as_ref()
                            .is_some_and(|ref_| trimmed == format!("{shorthand}@{ref_}"));
                    if matches_shorthand {
                        return Some(source_str.to_string());
                    }
                }
                ParsedSource::Local(_) => {}
                ParsedSource::Registry(registry) => {
                    if trimmed == registry.name {
                        return Some(source_str.to_string());
                    }
                }
                ParsedSource::GithubRelease(github) => {
                    if trimmed == format!("{}/{}", github.owner, github.repo) {
                        return Some(source_str.to_string());
                    }
                }
            }
        }
        None
    }

    // -------------------------------------------------------------------
    // npm version queries (package-manager.ts:1462-1519)
    // -------------------------------------------------------------------

    /// `getInstalledNpmVersion` (package-manager.ts:1488-1498).
    fn get_installed_npm_version(&self, installed_path: &Path) -> Option<String> {
        let package_json_path = installed_path.join("package.json");
        if !package_json_path.exists() {
            return None;
        }
        let content = std::fs::read_to_string(package_json_path).ok()?;
        let parsed: Value = serde_json::from_str(&content).ok()?;
        parsed.get("version")?.as_str().map(str::to_string)
    }

    /// `getLatestNpmVersion` (package-manager.ts:1500-1519):
    /// `npm view <spec> version --json` with the 10s network timeout;
    /// range specs resolve through maxSatisfying.
    pub fn get_latest_npm_version(
        &self,
        package_spec: &str,
        range: Option<&str>,
    ) -> Result<String, String> {
        let (command, prefix_args) = self.get_npm_command()?;
        let mut request =
            CommandRequest::new(&command, &["view", package_spec, "version", "--json"])
                .with_cwd(&self.cwd)
                .with_timeout(NETWORK_TIMEOUT);
        let mut args = prefix_args;
        args.append(&mut request.args);
        request.args = args;
        let stdout = self.runner.run_capture(&request)?;
        let raw = stdout.trim();
        if raw.is_empty() {
            return Err("Empty response from npm view".to_string());
        }
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|_| "Unexpected response from npm view".to_string())?;
        if let Some(version) = parsed.as_str() {
            return Ok(version.to_string());
        }
        if let Some(versions) = parsed.as_array() {
            let versions: Vec<String> = versions
                .iter()
                .filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                .collect();
            if let Some(latest) = npm_max_satisfying(&versions, range) {
                return Ok(latest);
            }
        }
        Err("Unexpected response from npm view".to_string())
    }

    /// `installedNpmMatchesConfiguredVersion`
    /// (package-manager.ts:1462-1468).
    fn installed_npm_matches_configured_version(
        &self,
        source: &NpmSource,
        installed_path: &Path,
    ) -> bool {
        let Some(installed_version) = self.get_installed_npm_version(installed_path) else {
            return false;
        };
        match &source.range {
            Some(range) => npm_satisfies(&installed_version, range),
            None => true,
        }
    }

    /// `npmHasAvailableUpdate` (package-manager.ts:1470-1486) — W3 update
    /// check entry point.
    pub fn npm_has_available_update(&self, source: &NpmSource, installed_path: &Path) -> bool {
        if self.offline {
            return false;
        }
        let Some(installed_version) = self.get_installed_npm_version(installed_path) else {
            return false;
        };
        let spec = match &source.version {
            Some(_) => source.spec.clone(),
            None => source.name.clone(),
        };
        match self.get_latest_npm_version(&spec, source.range.as_deref()) {
            Ok(target_version) => target_version != installed_version,
            Err(_) => false,
        }
    }

    // -------------------------------------------------------------------
    // git update queries (package-manager.ts:1521-1644)
    // -------------------------------------------------------------------

    /// `runGitRemoteCommand` (package-manager.ts:1636-1644):
    /// `GIT_TERMINAL_PROMPT=0` so credential prompts never block.
    fn run_git_remote_command(
        &self,
        installed_path: &Path,
        args: &[&str],
    ) -> Result<String, String> {
        self.runner.run_capture(
            &CommandRequest::new("git", args)
                .with_cwd(installed_path)
                .with_timeout(NETWORK_TIMEOUT)
                .with_env("GIT_TERMINAL_PROMPT", "0"),
        )
    }

    /// `getGitUpstreamRef` (package-manager.ts:1619-1634).
    fn get_git_upstream_ref(&self, installed_path: &Path) -> Option<String> {
        let upstream = self
            .runner
            .run_capture(
                &CommandRequest::new("git", &["rev-parse", "--abbrev-ref", "@{upstream}"])
                    .with_cwd(installed_path)
                    .with_timeout(NETWORK_TIMEOUT),
            )
            .ok()?;
        let trimmed = upstream.trim();
        let branch = trimmed.strip_prefix("origin/")?;
        if branch.is_empty() {
            None
        } else {
            Some(format!("refs/heads/{branch}"))
        }
    }

    /// `getRemoteGitHead` (package-manager.ts:1538-1554).
    fn get_remote_git_head(&self, installed_path: &Path) -> Result<String, String> {
        if let Some(upstream_ref) = self.get_git_upstream_ref(installed_path) {
            let remote_head = self
                .run_git_remote_command(installed_path, &["ls-remote", "origin", &upstream_ref])?;
            if let Some(head) = extract_ls_remote_head(&remote_head, None) {
                return Ok(head);
            }
        }
        let remote_head =
            self.run_git_remote_command(installed_path, &["ls-remote", "origin", "HEAD"])?;
        extract_ls_remote_head(&remote_head, Some("HEAD"))
            .ok_or_else(|| "Failed to determine remote HEAD".to_string())
    }

    /// `gitHasAvailableUpdate` (package-manager.ts:1521-1536) — W3 update
    /// check entry point.
    pub fn git_has_available_update(&self, installed_path: &Path) -> bool {
        if self.offline {
            return false;
        }
        let local_head = self.runner.run_capture(
            &CommandRequest::new("git", &["rev-parse", "HEAD"])
                .with_cwd(installed_path)
                .with_timeout(NETWORK_TIMEOUT),
        );
        let remote_head = self.get_remote_git_head(installed_path);
        match (local_head, remote_head) {
            (Ok(local), Ok(remote)) => local.trim() != remote.trim(),
            _ => false,
        }
    }

    /// `getLocalGitUpdateTarget` (package-manager.ts:1556-1617).
    fn get_local_git_update_target(
        &self,
        installed_path: &Path,
    ) -> Result<GitUpdateTarget, String> {
        let upstream = self.runner.run_capture(
            &CommandRequest::new("git", &["rev-parse", "--abbrev-ref", "@{upstream}"])
                .with_cwd(installed_path)
                .with_timeout(NETWORK_TIMEOUT),
        );
        if let Ok(upstream) = upstream {
            let trimmed = upstream.trim();
            let Some(branch) = trimmed.strip_prefix("origin/") else {
                return Err(format!("Unsupported upstream remote: {trimmed}"));
            };
            if branch.is_empty() {
                return Err("Missing upstream branch name".to_string());
            }
            let head = self.runner.run_capture(
                &CommandRequest::new("git", &["rev-parse", "@{upstream}"])
                    .with_cwd(installed_path)
                    .with_timeout(NETWORK_TIMEOUT),
            )?;
            return Ok(GitUpdateTarget {
                ref_: "@{upstream}".to_string(),
                head,
                fetch_args: vec![
                    "fetch".to_string(),
                    "--prune".to_string(),
                    "--no-tags".to_string(),
                    "origin".to_string(),
                    format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
                ],
            });
        }

        // No upstream configured: fall back to origin/HEAD.
        let _ = self.runner.run(
            &CommandRequest::new("git", &["remote", "set-head", "origin", "-a"])
                .with_cwd(installed_path),
        );
        let head = self.runner.run_capture(
            &CommandRequest::new("git", &["rev-parse", "origin/HEAD"])
                .with_cwd(installed_path)
                .with_timeout(NETWORK_TIMEOUT),
        )?;
        let origin_head_ref = self
            .runner
            .run_capture(
                &CommandRequest::new("git", &["symbolic-ref", "refs/remotes/origin/HEAD"])
                    .with_cwd(installed_path)
                    .with_timeout(NETWORK_TIMEOUT),
            )
            .unwrap_or_default();
        let branch = origin_head_ref
            .trim()
            .strip_prefix("refs/remotes/origin/")
            .unwrap_or("")
            .to_string();
        if !branch.is_empty() {
            return Ok(GitUpdateTarget {
                ref_: "origin/HEAD".to_string(),
                head,
                fetch_args: vec![
                    "fetch".to_string(),
                    "--prune".to_string(),
                    "--no-tags".to_string(),
                    "origin".to_string(),
                    format!("+refs/heads/{branch}:refs/remotes/origin/{branch}"),
                ],
            });
        }
        Ok(GitUpdateTarget {
            ref_: "origin/HEAD".to_string(),
            head,
            fetch_args: vec![
                "fetch".to_string(),
                "--prune".to_string(),
                "--no-tags".to_string(),
                "origin".to_string(),
                "+HEAD:refs/remotes/origin/HEAD".to_string(),
            ],
        })
    }

    /// `refreshTemporaryGitSource` (package-manager.ts:1891-1902): keep the
    /// cached temporary checkout when the refresh fails.
    fn refresh_temporary_git_source(
        &self,
        source: &GitSource,
        source_str: &str,
        installed_path: &Path,
    ) {
        if self.offline {
            return;
        }
        if let Some(reference) = source.ref_.as_deref()
            && (7..=64).contains(&reference.len())
            && reference
                .chars()
                .all(|character| character.is_ascii_hexdigit())
            && let Ok(head) = self.runner.run_capture(
                &CommandRequest::new("git", &["rev-parse", "HEAD"])
                    .with_cwd(installed_path)
                    .with_timeout(NETWORK_TIMEOUT),
            )
            && head
                .trim()
                .to_lowercase()
                .starts_with(&reference.to_lowercase())
        {
            return;
        }
        let _ = self.with_progress(
            ProgressAction::Pull,
            source_str,
            &format!("Refreshing {source_str}..."),
            || self.update_git(source, SourceScope::Temporary),
        );
    }

    // -------------------------------------------------------------------
    // resolve (package slice): package-manager.ts:901-953, 1240-1345
    // -------------------------------------------------------------------

    /// `resolve` (package-manager.ts:901-953), package slice only: dedupe
    /// configured packages (project wins) and resolve their resources.
    /// Missing npm/git sources are installed unless offline; `on_missing`
    /// intercepts the decision (install/skip/error).
    pub fn resolve(&self, on_missing: OnMissing<'_>) -> Result<ResolvedPackagePaths, String> {
        let mut accumulator = ResourceAccumulator::default();
        let global_settings = self.settings_manager.get_global_settings();
        let project_settings = self.settings_manager.get_project_settings();

        // Project first so cwd resources win collisions.
        let mut all_packages: Vec<(PackageSource, SourceScope)> = Vec::new();
        for pkg in DefaultPackageManager::packages_of(&project_settings) {
            all_packages.push((pkg, SourceScope::Project));
        }
        for pkg in DefaultPackageManager::packages_of(&global_settings) {
            all_packages.push((pkg, SourceScope::User));
        }

        let package_sources = self.dedupe_packages(all_packages);
        self.resolve_package_sources(&package_sources, &mut accumulator, on_missing)?;
        // Built-in extensions are appended after the package resources
        // (package-manager.ts:970-988): the resource loader loads them in the
        // final pass only (V16-13 FR-A).
        for (path, enabled, scope) in self.builtin_extension_states(
            &global_settings,
            &project_settings,
            &self.agent_dir.clone(),
            &config::get_project_config_dir(&self.cwd),
        ) {
            accumulator.add(
                ResourceType::Extensions,
                ResolvedPackageResource {
                    path,
                    enabled,
                    source: "builtin".to_string(),
                    scope,
                    base_dir: None,
                    changelog_path: None,
                },
            );
        }
        Ok(accumulator.into_resolved())
    }

    /// `resolveExtensionSources` (package-manager.ts:955-964) — backs the
    /// `-e` temporary scope (`~/.rpi/agent/tmp/extensions`).
    pub fn resolve_extension_sources(
        &self,
        sources: &[String],
        local: bool,
        temporary: bool,
    ) -> Result<ResolvedPackagePaths, String> {
        let mut accumulator = ResourceAccumulator::default();
        let scope = if temporary {
            SourceScope::Temporary
        } else if local {
            SourceScope::Project
        } else {
            SourceScope::User
        };
        let package_sources: Vec<(PackageSource, SourceScope)> = sources
            .iter()
            .map(|source| (PackageSource::Source(source.clone()), scope))
            .collect();
        self.resolve_package_sources(&package_sources, &mut accumulator, None)?;
        Ok(accumulator.into_resolved())
    }

    /// `resolve` (package-manager.ts:901-953) in full: package resources,
    /// then top-level settings entries, then auto-discovered resources.
    /// [`DefaultPackageManager::resolve`] is the package slice feeding the
    /// resource loader; this full form backs `rpi config`.
    pub fn resolve_all(&self, on_missing: OnMissing<'_>) -> Result<ResolvedPaths, String> {
        let mut accumulator = FullResourceAccumulator::default();
        let global_settings = self.settings_manager.get_global_settings();
        let project_settings = self.settings_manager.get_project_settings();

        // Project first so cwd resources win collisions.
        let mut all_packages: Vec<(PackageSource, SourceScope)> = Vec::new();
        for pkg in DefaultPackageManager::packages_of(&project_settings) {
            all_packages.push((pkg, SourceScope::Project));
        }
        for pkg in DefaultPackageManager::packages_of(&global_settings) {
            all_packages.push((pkg, SourceScope::User));
        }
        let package_sources = self.dedupe_packages(all_packages);
        let mut package_accumulator = ResourceAccumulator::default();
        self.resolve_package_sources(&package_sources, &mut package_accumulator, on_missing)?;
        accumulator.add_package_slice(package_accumulator);

        let global_base_dir = self.agent_dir.clone();
        let project_base_dir = config::get_project_config_dir(&self.cwd);

        for resource_type in RESOURCE_TYPES {
            let key = resource_type.dir_name();
            self.resolve_local_entries(
                &settings_string_array(&project_settings, key),
                resource_type,
                &mut accumulator,
                &ResourcePathMetadata {
                    source: "local".to_string(),
                    scope: SourceScope::Project,
                    origin: SourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
                &project_base_dir,
            );
            self.resolve_local_entries(
                &settings_string_array(&global_settings, key),
                resource_type,
                &mut accumulator,
                &ResourcePathMetadata {
                    source: "local".to_string(),
                    scope: SourceScope::User,
                    origin: SourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
                &global_base_dir,
            );
        }

        self.add_auto_discovered_resources(
            &mut accumulator,
            &global_settings,
            &project_settings,
            &global_base_dir,
            &project_base_dir,
        );

        // Built-in extensions are enabled unless the user `extensions`
        // setting excludes them (for example with `-builtin:mcp`). A
        // matching `+`, `-`, or `!` entry in the project setting overrides
        // that (package-manager.ts:970-988).
        for (path, enabled, scope) in self.builtin_extension_states(
            &global_settings,
            &project_settings,
            &global_base_dir,
            &project_base_dir,
        ) {
            accumulator.add(
                ResourceType::Extensions,
                path,
                ResourcePathMetadata {
                    source: "builtin".to_string(),
                    scope,
                    origin: SourceOrigin::TopLevel,
                    base_dir: None,
                    changelog_path: None,
                },
                enabled,
            );
        }

        Ok(accumulator.into_resolved_paths())
    }

    /// Enabled state + scope of every `builtin:<name>` extension resource
    /// (package-manager.ts:970-988). Project override patterns win; without
    /// a project match the global `extensions` setting decides (default
    /// enabled). The returned scope is `project` only when a project pattern
    /// matched, so `rpi config` renders `Built-in` vs
    /// `Built-in (project override)` (`config-selector.ts:87-89`).
    fn builtin_extension_states(
        &self,
        global_settings: &Settings,
        project_settings: &Settings,
        global_base_dir: &Path,
        project_base_dir: &Path,
    ) -> Vec<(PathBuf, bool, SourceScope)> {
        let project_patterns: Vec<String> = settings_string_array(project_settings, "extensions")
            .into_iter()
            .filter(|pattern| is_override_pattern(pattern))
            .collect();
        let global_patterns = settings_string_array(global_settings, "extensions");
        self.builtin_extensions
            .iter()
            .map(|name| {
                let path = PathBuf::from(format!("builtin:{name}"));
                let project_enabled = apply_autoload_disabled_patterns(
                    std::slice::from_ref(&path),
                    &project_patterns,
                    project_base_dir,
                )
                .into_iter()
                .find(|(candidate, _)| candidate == &path)
                .map(|(_, enabled)| enabled);
                let enabled = project_enabled.unwrap_or_else(|| {
                    is_enabled_by_overrides(&path, &global_patterns, global_base_dir)
                });
                let scope = if project_enabled.is_some() {
                    SourceScope::Project
                } else {
                    SourceScope::User
                };
                (path, enabled, scope)
            })
            .collect()
    }

    /// `resolveLocalEntries` (package-manager.ts:2280-2301).
    fn resolve_local_entries(
        &self,
        entries: &[String],
        resource_type: ResourceType,
        accumulator: &mut FullResourceAccumulator,
        metadata: &ResourcePathMetadata,
        base_dir: &Path,
    ) {
        if entries.is_empty() {
            return;
        }
        let (plain, patterns) = split_patterns(entries);
        let resolved_plain: Vec<PathBuf> = plain
            .iter()
            .map(|p| self.resolve_path_from_base(p, base_dir))
            .collect();
        let all_files = self.collect_files_from_paths(&resolved_plain, resource_type);
        let enabled_paths = apply_patterns(&all_files, &patterns, base_dir);
        for file in all_files {
            let enabled = enabled_paths.contains(&file);
            accumulator.add(resource_type, file, metadata.clone(), enabled);
        }
    }

    /// `addAutoDiscoveredResources` (package-manager.ts:2303-2467).
    fn add_auto_discovered_resources(
        &self,
        accumulator: &mut FullResourceAccumulator,
        global_settings: &Settings,
        project_settings: &Settings,
        global_base_dir: &Path,
        project_base_dir: &Path,
    ) {
        let user_metadata = ResourcePathMetadata {
            source: "auto".to_string(),
            scope: SourceScope::User,
            origin: SourceOrigin::TopLevel,
            base_dir: Some(global_base_dir.to_path_buf()),
            changelog_path: None,
        };
        let project_metadata = ResourcePathMetadata {
            source: "auto".to_string(),
            scope: SourceScope::Project,
            origin: SourceOrigin::TopLevel,
            base_dir: Some(project_base_dir.to_path_buf()),
            changelog_path: None,
        };
        let overrides = |settings: &Settings, resource_type: ResourceType| {
            settings_string_array(settings, resource_type.dir_name())
        };

        let user_agents_skills_dir = config::get_global_agents_skills_dir();
        let project_trusted = self.settings_manager.is_project_trusted();
        let project_agents_skill_dirs = if project_trusted {
            skills::collect_ancestor_agents_skill_dirs(&self.cwd)
                .into_iter()
                .filter(|dir| user_agents_skills_dir.as_ref() != Some(dir))
                .collect()
        } else {
            Vec::new()
        };

        if project_trusted {
            // Project extensions / skills from `.rpi/`.
            self.add_auto_resources(
                ResourceType::Extensions,
                collect_auto_extension_entries(&project_base_dir.join("extensions")),
                &project_metadata,
                &overrides(project_settings, ResourceType::Extensions),
                project_base_dir,
                accumulator,
            );
            self.add_auto_resources(
                ResourceType::Skills,
                collect_skill_entries(&project_base_dir.join("skills"), SkillDiscoveryMode::Rpi),
                &project_metadata,
                &overrides(project_settings, ResourceType::Skills),
                project_base_dir,
                accumulator,
            );
        }

        // Project skills from ancestor `.agents/` (each with its own baseDir).
        for agents_skills_dir in project_agents_skill_dirs {
            let agents_base_dir = agents_skills_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| agents_skills_dir.clone());
            let agents_metadata = ResourcePathMetadata {
                base_dir: Some(agents_base_dir.clone()),
                ..project_metadata.clone()
            };
            self.add_auto_resources(
                ResourceType::Skills,
                collect_skill_entries(&agents_skills_dir, SkillDiscoveryMode::Agents),
                &agents_metadata,
                &overrides(project_settings, ResourceType::Skills),
                &agents_base_dir,
                accumulator,
            );
        }

        if project_trusted {
            self.add_auto_resources(
                ResourceType::Prompts,
                collect_auto_file_entries(&project_base_dir.join("prompts"), ".md"),
                &project_metadata,
                &overrides(project_settings, ResourceType::Prompts),
                project_base_dir,
                accumulator,
            );
            self.add_auto_resources(
                ResourceType::Themes,
                collect_auto_file_entries(&project_base_dir.join("themes"), ".json"),
                &project_metadata,
                &overrides(project_settings, ResourceType::Themes),
                project_base_dir,
                accumulator,
            );
        }

        // User extensions / skills from the agent dir.
        self.add_auto_resources(
            ResourceType::Extensions,
            collect_auto_extension_entries(&global_base_dir.join("extensions")),
            &user_metadata,
            &overrides(global_settings, ResourceType::Extensions),
            global_base_dir,
            accumulator,
        );
        self.add_auto_resources(
            ResourceType::Skills,
            collect_skill_entries(&global_base_dir.join("skills"), SkillDiscoveryMode::Rpi),
            &user_metadata,
            &overrides(global_settings, ResourceType::Skills),
            global_base_dir,
            accumulator,
        );

        // User skills from `~/.agents/` (with its own baseDir).
        if let Some(user_agents_skills_dir) = &user_agents_skills_dir {
            let user_agents_base_dir = user_agents_skills_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| user_agents_skills_dir.clone());
            let user_agents_metadata = ResourcePathMetadata {
                base_dir: Some(user_agents_base_dir.clone()),
                ..user_metadata.clone()
            };
            self.add_auto_resources(
                ResourceType::Skills,
                collect_skill_entries(user_agents_skills_dir, SkillDiscoveryMode::Agents),
                &user_agents_metadata,
                &overrides(global_settings, ResourceType::Skills),
                &user_agents_base_dir,
                accumulator,
            );
        }

        self.add_auto_resources(
            ResourceType::Prompts,
            collect_auto_file_entries(&global_base_dir.join("prompts"), ".md"),
            &user_metadata,
            &overrides(global_settings, ResourceType::Prompts),
            global_base_dir,
            accumulator,
        );
        self.add_auto_resources(
            ResourceType::Themes,
            collect_auto_file_entries(&global_base_dir.join("themes"), ".json"),
            &user_metadata,
            &overrides(global_settings, ResourceType::Themes),
            global_base_dir,
            accumulator,
        );
    }

    /// The `addResources` closure of `addAutoDiscoveredResources`
    /// (package-manager.ts:2354-2366).
    fn add_auto_resources(
        &self,
        resource_type: ResourceType,
        paths: Vec<PathBuf>,
        metadata: &ResourcePathMetadata,
        overrides: &[String],
        base_dir: &Path,
        accumulator: &mut FullResourceAccumulator,
    ) {
        for path in paths {
            let enabled = is_enabled_by_overrides(&path, overrides, base_dir);
            accumulator.add(resource_type, path, metadata.clone(), enabled);
        }
    }

    /// `resolvePackageSources` (package-manager.ts:1240-1299).
    fn resolve_package_sources(
        &self,
        sources: &[(PackageSource, SourceScope)],
        accumulator: &mut ResourceAccumulator,
        mut on_missing: OnMissing<'_>,
    ) -> Result<(), String> {
        for (pkg, scope) in sources {
            let source_str = Self::package_source_string(pkg).to_string();
            let filter = match pkg {
                PackageSource::Filtered(filter) => Some(filter.clone()),
                PackageSource::Source(_) => None,
            };
            let delta_base = self.find_autoload_delta_base(pkg, *scope, sources);
            let (resolved_source, resolved_scope) = delta_base
                .as_ref()
                .map(|(source, scope)| (source.clone(), *scope))
                .unwrap_or_else(|| (source_str.clone(), *scope));
            let parsed = parse_source(&resolved_source);
            let mut metadata = PackageMetadata {
                source: source_str.clone(),
                scope: *scope,
                base_dir: None,
                changelog_path: None,
            };

            if let ParsedSource::Local(local) = &parsed {
                let base_dir = self.get_base_dir_for_scope(resolved_scope);
                self.resolve_local_extension_source(
                    local,
                    accumulator,
                    filter.as_ref(),
                    metadata,
                    &base_dir,
                );
                continue;
            }

            let install_missing = |on_missing: &mut OnMissing<'_>| -> Result<bool, String> {
                if self.offline {
                    return Ok(false);
                }
                match on_missing {
                    None => {
                        self.install_parsed_source(&parsed, resolved_scope)?;
                        Ok(true)
                    }
                    Some(callback) => match callback(&resolved_source) {
                        MissingSourceAction::Skip => Ok(false),
                        MissingSourceAction::Error => {
                            Err(format!("Missing source: {resolved_source}"))
                        }
                        MissingSourceAction::Install => {
                            self.install_parsed_source(&parsed, resolved_scope)?;
                            Ok(true)
                        }
                    },
                }
            };

            match &parsed {
                ParsedSource::Npm(npm) => {
                    let mut installed_path = self.get_npm_install_path(npm, resolved_scope);
                    let needs_install = !installed_path.exists()
                        || !self.installed_npm_matches_configured_version(npm, &installed_path);
                    if needs_install {
                        if !install_missing(&mut on_missing)? {
                            continue;
                        }
                        installed_path = self.get_npm_install_path(npm, resolved_scope);
                    }
                    metadata.base_dir = Some(installed_path.clone());
                    self.collect_package_resources(
                        &installed_path,
                        accumulator,
                        filter.as_ref(),
                        metadata,
                    );
                }
                ParsedSource::Git(git) => {
                    let installed_path = self.get_git_install_path(git, resolved_scope)?;
                    if !installed_path.exists() {
                        if !install_missing(&mut on_missing)? {
                            continue;
                        }
                    } else if resolved_scope == SourceScope::Temporary && !self.offline {
                        self.refresh_temporary_git_source(git, &resolved_source, &installed_path);
                    }
                    metadata.base_dir = Some(installed_path.clone());
                    self.collect_package_resources(
                        &installed_path,
                        accumulator,
                        filter.as_ref(),
                        metadata,
                    );
                }
                ParsedSource::Local(_) => {
                    // Invariant: local sources are handled (and continued)
                    // before the install-missing branch above.
                }
                ParsedSource::Registry(_) | ParsedSource::GithubRelease(_) => {
                    // Rpi-specific (extension-distribution §3.3): these
                    // sources materialize into the extension discovery
                    // roots, which the ext-host loader scans directly —
                    // no package-origin resolution and, deliberately, no
                    // auto-install at session startup (a native build needs
                    // the `rpi install` confirmation gate).
                }
            }
        }
        Ok(())
    }

    /// `findAutoloadDeltaBase` (package-manager.ts:1301-1314): a project
    /// entry with `autoload: false` resolves against the user-scope copy of
    /// the same package.
    fn find_autoload_delta_base(
        &self,
        pkg: &PackageSource,
        scope: SourceScope,
        sources: &[(PackageSource, SourceScope)],
    ) -> Option<(String, SourceScope)> {
        if scope != SourceScope::Project {
            return None;
        }
        let PackageSource::Filtered(filter) = pkg else {
            return None;
        };
        if filter.autoload != Some(false) {
            return None;
        }
        let identity = self.get_package_identity(&filter.source, Some(scope));
        sources.iter().find_map(|(entry, entry_scope)| {
            if *entry_scope != SourceScope::User {
                return None;
            }
            let entry_source = Self::package_source_string(entry);
            if self.get_package_identity(entry_source, Some(SourceScope::User)) == identity {
                Some((entry_source.to_string(), SourceScope::User))
            } else {
                None
            }
        })
    }

    /// `resolveLocalExtensionSource` (package-manager.ts:1316-1345).
    fn resolve_local_extension_source(
        &self,
        path: &str,
        accumulator: &mut ResourceAccumulator,
        filter: Option<&PackageSourceFilter>,
        mut metadata: PackageMetadata,
        base_dir: &Path,
    ) {
        let resolved = self.resolve_path_from_base(path, base_dir);
        if !resolved.exists() {
            return;
        }
        if resolved.is_file() {
            metadata.base_dir = resolved.parent().map(Path::to_path_buf);
            accumulator.add(
                ResourceType::Extensions,
                metadata.into_resource(resolved, true),
            );
            return;
        }
        if resolved.is_dir() {
            metadata.base_dir = Some(resolved.clone());
            let found =
                self.collect_package_resources(&resolved, accumulator, filter, metadata.clone());
            if !found {
                accumulator.add(
                    ResourceType::Extensions,
                    metadata.into_resource(resolved, true),
                );
            }
        }
    }

    // -------------------------------------------------------------------
    // Package resource collection (package-manager.ts:2084-2278)
    // -------------------------------------------------------------------

    /// `collectPackageResources` (package-manager.ts:2084-2133). Returns
    /// whether any resource was found/handled.
    fn collect_package_resources(
        &self,
        package_root: &Path,
        accumulator: &mut ResourceAccumulator,
        filter: Option<&PackageSourceFilter>,
        metadata: PackageMetadata,
    ) -> bool {
        // Record the resolved changelog source with the package metadata
        // (package-manager.ts:2418-2426).
        let metadata = PackageMetadata {
            changelog_path: crate::core::changelog::extension_package_metadata(package_root)
                .map(|package| package.changelog_path),
            ..metadata
        };
        if let Some(filter) = filter {
            for resource_type in RESOURCE_TYPES {
                let patterns = resource_type.filter_patterns(filter);
                if filter.autoload == Some(false) {
                    let patterns = patterns.cloned().unwrap_or_default();
                    self.apply_package_delta_filter(
                        package_root,
                        &patterns,
                        resource_type,
                        accumulator,
                        &metadata,
                    );
                } else if let Some(patterns) = patterns {
                    self.apply_package_filter(
                        package_root,
                        patterns,
                        resource_type,
                        accumulator,
                        &metadata,
                    );
                } else {
                    self.collect_default_resources(
                        package_root,
                        resource_type,
                        accumulator,
                        &metadata,
                    );
                }
            }
            return true;
        }

        if let Some(manifest) = read_rpi_manifest(package_root) {
            for resource_type in RESOURCE_TYPES {
                self.add_manifest_entries(
                    resource_type.manifest_entries(&manifest),
                    package_root,
                    resource_type,
                    accumulator,
                    &metadata,
                );
            }
            return true;
        }

        let mut has_any_dir = false;
        for resource_type in RESOURCE_TYPES {
            let dir = package_root.join(resource_type.dir_name());
            if dir.exists() {
                for file in collect_resource_files(&dir, resource_type) {
                    accumulator.add(resource_type, metadata.clone().into_resource(file, true));
                }
                has_any_dir = true;
            }
        }
        has_any_dir
    }

    /// `collectDefaultResources` (package-manager.ts:2135-2155).
    fn collect_default_resources(
        &self,
        package_root: &Path,
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PackageMetadata,
    ) {
        let manifest = read_rpi_manifest(package_root);
        let entries = manifest
            .as_ref()
            .and_then(|m| resource_type.manifest_entries(m));
        if let Some(entries) = entries {
            self.add_manifest_entries(
                Some(entries),
                package_root,
                resource_type,
                accumulator,
                metadata,
            );
            return;
        }
        let dir = package_root.join(resource_type.dir_name());
        if dir.exists() {
            for file in collect_resource_files(&dir, resource_type) {
                accumulator.add(resource_type, metadata.clone().into_resource(file, true));
            }
        }
    }

    /// `applyPackageFilter` (package-manager.ts:2157-2181): an empty
    /// pattern array explicitly disables all resources of the type.
    fn apply_package_filter(
        &self,
        package_root: &Path,
        user_patterns: &[String],
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PackageMetadata,
    ) {
        let all_files = self.collect_manifest_files(package_root, resource_type);
        if user_patterns.is_empty() {
            for file in all_files {
                accumulator.add(resource_type, metadata.clone().into_resource(file, false));
            }
            return;
        }
        let enabled_by_user = apply_patterns(&all_files, user_patterns, package_root);
        for file in all_files {
            let enabled = enabled_by_user.contains(&file);
            accumulator.add(resource_type, metadata.clone().into_resource(file, enabled));
        }
    }

    /// `applyPackageDeltaFilter` (package-manager.ts:2183-2199): with
    /// `autoload: false`, only the explicitly matched entries are written
    /// (overriding the user-scope base copy's enablement).
    fn apply_package_delta_filter(
        &self,
        package_root: &Path,
        user_patterns: &[String],
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PackageMetadata,
    ) {
        if user_patterns.is_empty() {
            return;
        }
        let all_files = self.collect_manifest_files(package_root, resource_type);
        let enabled_by_user =
            apply_autoload_disabled_patterns(&all_files, user_patterns, package_root);
        for (file, enabled) in enabled_by_user {
            accumulator.add(resource_type, metadata.clone().into_resource(file, enabled));
        }
    }

    /// `collectManifestFiles` (package-manager.ts:2206-2226): all files of
    /// a resource type that pass the manifest's own patterns.
    fn collect_manifest_files(
        &self,
        package_root: &Path,
        resource_type: ResourceType,
    ) -> Vec<PathBuf> {
        let manifest = read_rpi_manifest(package_root);
        let entries = manifest
            .as_ref()
            .and_then(|m| resource_type.manifest_entries(m));
        if let Some(entries) = entries
            && !entries.is_empty()
        {
            let all_files =
                self.collect_files_from_manifest_entries(entries, package_root, resource_type);
            let manifest_patterns: Vec<String> = entries
                .iter()
                .filter(|entry| is_override_pattern(entry))
                .cloned()
                .collect();
            if manifest_patterns.is_empty() {
                return all_files;
            }
            let enabled = apply_patterns(&all_files, &manifest_patterns, package_root);
            // Keep the walk order (upstream Set preserves insertion
            // order; our matcher returns a set, so re-filter).
            return all_files
                .into_iter()
                .filter(|file| enabled.contains(file))
                .collect();
        }

        let convention_dir = package_root.join(resource_type.dir_name());
        if !convention_dir.exists() {
            return Vec::new();
        }
        collect_resource_files(&convention_dir, resource_type)
    }

    // upstream `readPiManifest` (package-manager.ts:2228-2241) is the free
    // `read_rpi_manifest`.

    /// `addManifestEntries` (package-manager.ts:2243-2261).
    fn add_manifest_entries(
        &self,
        entries: Option<&Vec<String>>,
        root: &Path,
        resource_type: ResourceType,
        accumulator: &mut ResourceAccumulator,
        metadata: &PackageMetadata,
    ) {
        let Some(entries) = entries else {
            return;
        };
        let all_files = self.collect_files_from_manifest_entries(entries, root, resource_type);
        let patterns: Vec<String> = entries
            .iter()
            .filter(|entry| is_override_pattern(entry))
            .cloned()
            .collect();
        let enabled = apply_patterns(&all_files, &patterns, root);
        for file in all_files {
            if enabled.contains(&file) {
                accumulator.add(resource_type, metadata.clone().into_resource(file, true));
            }
        }
    }

    /// `collectFilesFromManifestEntries` (package-manager.ts:2263-2278):
    /// plain entries resolve package-relative; glob entries expand against
    /// the package root (no dot entries, files and directories).
    fn collect_files_from_manifest_entries(
        &self,
        entries: &[String],
        root: &Path,
        resource_type: ResourceType,
    ) -> Vec<PathBuf> {
        let mut resolved = Vec::new();
        for entry in entries.iter().filter(|entry| !is_override_pattern(entry)) {
            if !has_glob_pattern(entry) {
                resolved.push(self.resolve_path_from_base(entry, root));
                continue;
            }
            resolved.extend(glob_expand(root, entry));
        }
        self.collect_files_from_paths(&resolved, resource_type)
    }

    /// `collectFilesFromPaths` (package-manager.ts:2469-2486).
    fn collect_files_from_paths(
        &self,
        paths: &[PathBuf],
        resource_type: ResourceType,
    ) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for path in paths {
            if !path.exists() {
                continue;
            }
            if path.is_file() {
                files.push(path.clone());
            } else if path.is_dir() {
                files.extend(collect_resource_files(path, resource_type));
            }
        }
        files
    }
}

/// `getLocalGitUpdateTarget` result (package-manager.ts:1556-1558).
struct GitUpdateTarget {
    ref_: String,
    #[allow(dead_code)] // Returned for parity; `ensureGitRef` recomputes HEAD.
    head: String,
    fetch_args: Vec<String>,
}

impl GitUpdateTarget {
    fn fetch_args_str(&self) -> Vec<&str> {
        self.fetch_args.iter().map(String::as_str).collect()
    }
}

/// Package-resource metadata (`PathMetadata` with `origin: "package"`).
#[derive(Debug, Clone)]
struct PackageMetadata {
    source: String,
    scope: SourceScope,
    base_dir: Option<PathBuf>,
    changelog_path: Option<PathBuf>,
}

impl PackageMetadata {
    fn into_resource(self, path: PathBuf, enabled: bool) -> ResolvedPackageResource {
        ResolvedPackageResource {
            path,
            enabled,
            source: self.source,
            scope: self.scope,
            base_dir: self.base_dir,
            changelog_path: self.changelog_path,
        }
    }
}

/// `/^([0-9a-f]{40})\s+/m` on `git ls-remote` output; with `suffix` the
/// line must end with ` {suffix}` (`/^([0-9a-f]{40})\s+HEAD$/m`).
fn extract_ls_remote_head(output: &str, suffix: Option<&str>) -> Option<String> {
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(head) = parts.next() else {
            continue;
        };
        if head.len() != 40
            || !head
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            continue;
        }
        match suffix {
            Some(suffix) => {
                if parts.next() == Some(suffix) && parts.next().is_none() {
                    return Some(head.to_string());
                }
            }
            None => return Some(head.to_string()),
        }
    }
    None
}

/// `markPathIgnoredByCloudSync` (utils/paths.ts:103-118): best-effort
/// xattr marker; all errors ignored, exactly like upstream.
fn mark_path_ignored_by_cloud_sync(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        for attr in ["com.dropbox.ignored", "com.apple.fileprovider.ignore#P"] {
            let _ = std::process::Command::new("xattr")
                .args(["-w", attr, "1", &path.to_string_lossy()])
                .output();
        }
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("setfattr")
            .args([
                "-n",
                "user.com.dropbox.ignored",
                "-v",
                "1",
                &path.to_string_lossy(),
            ])
            .output();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = path;
}

/// `isOverridePattern` (package-manager.ts:275-277).
fn is_override_pattern(s: &str) -> bool {
    s.starts_with('!') || s.starts_with('+') || s.starts_with('-')
}

/// `hasGlobPattern` (package-manager.ts:279-281).
fn has_glob_pattern(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

/// upstream `readPiManifest` / `readPiManifestFile` (pi-manifest.ts,
/// package-manager.ts:536-544 / 2228-2241 @ pi 0.84.1+): `package.json#rpi`
/// (legacy `package.json#pi` still accepted; `"rpi"` wins on conflict);
/// malformed JSON, a missing `rpi` (and legacy `pi`), or a non-object value
/// yields `None`.
/// Individual resource fields are only collected when the value is a
/// `string[]`; a non-array or non-string-element field is left `None`
/// (upstream: field omitted from the manifest object).
///
/// Ported from the independent `src/core/pi-manifest.ts` (commit: new file
/// at 4181f66). rpi keeps the function in this module rather than creating
/// a separate file — the Rust workspace has no per-file export constraint.
fn read_rpi_manifest(package_root: &Path) -> Option<RpiManifest> {
    let package_json_path = package_root.join("package.json");
    if !package_json_path.exists() {
        return None;
    }
    let content = std::fs::read_to_string(package_json_path).ok()?;
    let parsed: Value = serde_json::from_str(&content).ok()?;
    // isObject(pkg): must be a JSON object (not array / primitive / null).
    if !parsed.is_object() {
        return None;
    }
    // Resource manifest key: `"rpi"` (ADR-0001 brand rename); the
    // upstream `"pi"` key is still accepted so upstream-style packages
    // keep working. `"rpi"` wins when both are present.
    let manifest_value = parsed.get("rpi").or_else(|| parsed.get("pi"))?;
    // isObject(pkg.pi): must be a JSON object (not array / primitive / null).
    if !manifest_value.is_object() {
        return None;
    }
    let string_array = |key: &str| -> Option<Vec<String>> {
        let entries = manifest_value.get(key)?;
        if !entries.is_array() {
            return None;
        }
        let array = entries.as_array()?;
        // Only collect when every element is a string; otherwise the field
        // is omitted (upstream `Array.isArray && every typeof === "string"`).
        if !array.iter().all(|v| v.is_string()) {
            return None;
        }
        Some(
            array
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        )
    };
    Some(RpiManifest {
        extensions: string_array("extensions"),
        skills: string_array("skills"),
        prompts: string_array("prompts"),
        themes: string_array("themes"),
    })
}

/// `resolveExtensionEntries` (package-manager.ts:546-574): explicit
/// `pi.extensions` manifest entries, else `index.ts` / `index.js`. T15 W7:
/// wasm extension packages — `rpi-extension.json` with a `wasm` field, or
/// `index.wasm` (mirrors the ext-host loader's directory rules).
fn resolve_extension_entries(dir: &Path) -> Option<Vec<PathBuf>> {
    // ADR-0050 (V19-09): an extension install container resolves to its live
    // generation (flat: itself; retired: no extension).
    let dir = &rpi_ext_host::install_layout::resolve_install_dir(dir)?;
    let package_json_path = dir.join("package.json");
    if package_json_path.exists()
        && let Some(manifest) = read_rpi_manifest(dir)
        && let Some(entries) = &manifest.extensions
        && !entries.is_empty()
    {
        let resolved: Vec<PathBuf> = entries
            .iter()
            .map(|entry| resolve_path(entry, dir))
            .filter(|path| path.exists())
            .collect();
        if !resolved.is_empty() {
            return Some(resolved);
        }
    }
    let wasm_manifest_path = dir.join("rpi-extension.json");
    if wasm_manifest_path.exists()
        && let Ok(content) = std::fs::read_to_string(&wasm_manifest_path)
        && let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&content)
        && let Some(wasm) = manifest.get("wasm").and_then(|w| w.as_str())
    {
        let resolved = dir.join(wasm);
        if resolved.is_file() {
            return Some(vec![resolved]);
        }
    }
    let index_wasm = dir.join("index.wasm");
    if index_wasm.exists() {
        return Some(vec![index_wasm]);
    }
    let index_ts = dir.join("index.ts");
    if index_ts.exists() {
        return Some(vec![index_ts]);
    }
    let index_js = dir.join("index.js");
    if index_js.exists() {
        return Some(vec![index_js]);
    }
    None
}

/// `collectAutoExtensionEntries` (package-manager.ts:576-628): smart
/// discovery — the directory itself, its direct `.ts`/`.js` files, and one
/// level of subdirectory entry points.
fn collect_auto_extension_entries(dir: &Path) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    if let Some(root_entries) = resolve_extension_entries(dir) {
        return root_entries;
    }
    let mut entries = Vec::new();
    for path in walk_entries(dir, Some(1)) {
        if path.is_file() {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.ends_with(".ts") || name.ends_with(".js") || name.ends_with(".wasm") {
                entries.push(path);
            }
        } else if path.is_dir()
            && let Some(resolved) = resolve_extension_entries(&path)
        {
            entries.extend(resolved);
        }
    }
    entries
}

/// `collectResourceFiles` (package-manager.ts:634-642).
fn collect_resource_files(dir: &Path, resource_type: ResourceType) -> Vec<PathBuf> {
    match resource_type {
        ResourceType::Skills => collect_skill_entries(dir, SkillDiscoveryMode::Rpi),
        ResourceType::Extensions => collect_auto_extension_entries(dir),
        ResourceType::Prompts => walk_files(dir, ".md"),
        ResourceType::Themes => walk_files(dir, ".json"),
    }
}

/// Shared walker configuration (see `resource_loader::file_walk`):
/// hidden entries skipped, `.gitignore`/`.ignore`/`.fdignore` honored,
/// `node_modules` pruned, symlinks followed, deterministic sorted output.
fn configure_walk(dir: &Path, max_depth: Option<usize>) -> WalkBuilder {
    let mut builder = WalkBuilder::new(dir);
    builder
        .hidden(true)
        .ignore(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .require_git(false)
        .follow_links(true)
        .add_custom_ignore_filename(".fdignore")
        .filter_entry(|entry| entry.file_name() != "node_modules");
    if let Some(depth) = max_depth {
        builder.max_depth(Some(depth));
    }
    builder
}

/// All direct/recursive entries (files and directories) under `dir`.
fn walk_entries(dir: &Path, max_depth: Option<usize>) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.is_dir() {
        return entries;
    }
    for result in configure_walk(dir, max_depth).build() {
        let Ok(entry) = result else {
            continue;
        };
        if entry.path() == dir {
            continue;
        }
        entries.push(entry.path().to_path_buf());
    }
    entries.sort();
    entries
}

/// `collectFiles` (package-manager.ts:296-345): recursive scan collecting
/// files with the given extension.
fn walk_files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    walk_entries(dir, None)
        .into_iter()
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .map(|name| name.to_string_lossy().ends_with(extension))
                    .unwrap_or(false)
        })
        .collect()
}

/// `globSync(entry, {cwd: root, absolute: true, dot: false, nodir: false})`
/// (package-manager.ts:2270-2275): walk the package root (no ignore files,
/// hidden entries skipped, symlinks not followed) and match the
/// root-relative posix path with the built-in glob matcher.
fn glob_expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut matches = Vec::new();
    if !root.is_dir() {
        return matches;
    }
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .ignore(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .require_git(false)
        .follow_links(false);
    for result in builder.build() {
        let Ok(entry) = result else {
            continue;
        };
        let path = entry.path();
        if path == root {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let relative_posix = relative
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if glob_match(pattern, &relative_posix) {
            matches.push(path.to_path_buf());
        }
    }
    matches.sort();
    matches
}

/// `applyAutoloadDisabledPatterns` (package-manager.ts:776-793).
fn apply_autoload_disabled_patterns(
    all_paths: &[PathBuf],
    patterns: &[String],
    base_dir: &Path,
) -> Vec<(PathBuf, bool)> {
    let mut result: Vec<(PathBuf, bool)> = Vec::new();
    for pattern in patterns {
        let exact = pattern.starts_with('+') || pattern.starts_with('-');
        let target = if exact || pattern.starts_with('!') {
            &pattern[1..]
        } else {
            pattern.as_str()
        };
        let enabled = !pattern.starts_with('-') && !pattern.starts_with('!');
        for file_path in all_paths {
            let candidates = match_candidates(file_path, base_dir);
            let matched = if exact {
                matches_any_exact_pattern(&candidates, &[target.to_string()])
            } else {
                matches_any_pattern(&candidates, &[target.to_string()])
            };
            if matched {
                // Later patterns overwrite earlier ones (Map.set semantics).
                if let Some(entry) = result.iter_mut().find(|(path, _)| path == file_path) {
                    entry.1 = enabled;
                } else {
                    result.push((file_path.clone(), enabled));
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    //! Port of the W2-relevant intent of
    //! `packages/coding-agent/test/package-manager.test.ts`,
    //! `package-manager-ssh.test.ts` and `package-command-paths.test.ts`:
    //! source parsing, install paths, settings normalization, npmCommand
    //! argv wrapping, git clone/reconcile, offline behavior, package
    //! filters/manifests/dedupe and `listConfiguredPackages`.

    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// V14-13 FR-D（`f8f03460a` 核对补缺）：glob 展开输出按**可见路径字典
    /// 序**确定（非文件系统返回顺序）——上游 node-glob 同款。
    #[test]
    fn glob_expand_multi_hit_output_is_lexicographically_sorted() {
        let dirs = TestDirs::new();
        let root = dirs.root.join("pkg");
        // Create files in non-lexicographic creation order.
        write_file(&root.join("extensions/zeta.ts"), "");
        write_file(&root.join("extensions/alpha.ts"), "");
        write_file(&root.join("extensions/mid.ts"), "");
        write_file(&root.join("prompts/beta.md"), "");

        let matches = glob_expand(&root, "extensions/*.ts");
        let ids: Vec<String> = matches
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .expect("absolute under root")
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            })
            .collect();
        assert_eq!(
            ids,
            vec![
                "extensions/alpha.ts",
                "extensions/mid.ts",
                "extensions/zeta.ts"
            ],
            "glob expansion sorts by visible path, not walk order"
        );
    }

    #[test]
    fn command_request_display_redacts_url_userinfo() {
        let request = CommandRequest::new(
            "git",
            &[
                "clone",
                "https://user:secret-token@example.com/org/repo.git",
                "target",
            ],
        );
        let shown = request.display();
        assert_eq!(
            shown,
            "git clone https://***@example.com/org/repo.git target"
        );
        assert!(!shown.contains("secret-token"));

        // No userinfo → unchanged (upstream error prefix shape).
        let plain = CommandRequest::new("git", &["fetch", "origin", "v1.0"]);
        assert_eq!(plain.display(), "git fetch origin v1.0");

        // Bare `user@host` (no password) is left untouched.
        let user_only = CommandRequest::new("git", &["clone", "https://user@example.com/r.git"]);
        assert_eq!(
            user_only.display(),
            "git clone https://user@example.com/r.git"
        );
    }

    struct TestDirs {
        root: PathBuf,
        cwd: PathBuf,
        agent_dir: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let unique = format!(
                "rpi-pm-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let root = std::env::temp_dir().join(unique);
            let cwd = root.join("cwd");
            let agent_dir = root.join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            TestDirs {
                root,
                cwd,
                agent_dir,
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedCall {
        command: String,
        args: Vec<String>,
        cwd: Option<PathBuf>,
    }

    /// Fake command runner: records every invocation and delegates the
    /// capture result to a scripted handler. No process ever spawns.
    type CaptureHandler = Box<dyn Fn(&CommandRequest) -> Result<String, String> + Send + Sync>;

    struct FakeRunner {
        calls: Mutex<Vec<RecordedCall>>,
        handler: CaptureHandler,
    }

    impl FakeRunner {
        fn new(
            handler: impl Fn(&CommandRequest) -> Result<String, String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(FakeRunner {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            })
        }

        fn ok() -> Arc<Self> {
            Self::new(|_| Ok(String::new()))
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }

        fn find_calls(&self, command: &str, first_arg: &str) -> Vec<RecordedCall> {
            self.calls()
                .into_iter()
                .filter(|call| {
                    call.command == command
                        && call.args.first().map(String::as_str) == Some(first_arg)
                })
                .collect()
        }
    }

    impl PackageCommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> Result<(), String> {
            self.calls.lock().unwrap().push(RecordedCall {
                command: request.command.clone(),
                args: request.args.clone(),
                cwd: request.cwd.clone(),
            });
            (self.handler)(request).map(|_| ())
        }

        fn run_capture(&self, request: &CommandRequest) -> Result<String, String> {
            self.calls.lock().unwrap().push(RecordedCall {
                command: request.command.clone(),
                args: request.args.clone(),
                cwd: request.cwd.clone(),
            });
            (self.handler)(request)
        }
    }

    fn test_manager_with(
        dirs: &TestDirs,
        runner: Arc<dyn PackageCommandRunner>,
        offline: bool,
        project_trusted: bool,
    ) -> DefaultPackageManager {
        let settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            crate::core::settings_manager::SettingsManagerCreateOptions { project_trusted },
        );
        DefaultPackageManager::with_options(PackageManagerOptions {
            cwd: dirs.cwd.clone(),
            agent_dir: dirs.agent_dir.clone(),
            settings_manager,
            runner: Some(runner),
            offline: Some(offline),
            registry: None,
            builtin_extensions: Vec::new(),
        })
    }

    fn test_manager(
        dirs: &TestDirs,
        runner: Arc<dyn PackageCommandRunner>,
    ) -> DefaultPackageManager {
        test_manager_with(dirs, runner, false, true)
    }

    fn write_file(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// Build a local package directory with convention-layout resources.
    fn make_local_package(dir: &Path) {
        write_file(
            &dir.join("extensions/index.ts"),
            "export default function() {}",
        );
        write_file(&dir.join("skills/foo/SKILL.md"), "# Foo\n");
        write_file(&dir.join("prompts/review.md"), "# Review\n");
        write_file(&dir.join("themes/dark.json"), "{}");
    }

    fn git_source(repo: &str, host: &str, path: &str, ref_: Option<&str>) -> GitSource {
        GitSource {
            repo: repo.to_string(),
            host: host.to_string(),
            path: path.to_string(),
            ref_: ref_.map(str::to_string),
            pinned: ref_.is_some(),
        }
    }

    // -----------------------------------------------------------------
    // Source parsing (package-manager-ssh.test.ts, "source parsing")
    // -----------------------------------------------------------------

    #[test]
    fn test_parse_source_npm_pinned_and_range() {
        let ParsedSource::Npm(npm) = parse_source("npm:@scope/pkg@1.2.3") else {
            panic!("expected npm source");
        };
        assert!(npm.pinned);
        assert_eq!(npm.name, "@scope/pkg");
        assert_eq!(npm.version.as_deref(), Some("1.2.3"));

        let ParsedSource::Npm(npm) = parse_source("npm:@scope/pkg@^1.2.3") else {
            panic!("expected npm source");
        };
        assert!(!npm.pinned);
        assert_eq!(npm.range.as_deref(), Some("^1.2.3"));

        let ParsedSource::Npm(npm) = parse_source("npm:pkg") else {
            panic!("expected npm source");
        };
        assert!(!npm.pinned);
        assert_eq!(npm.range, None);
    }

    #[test]
    fn test_parse_source_git_forms_from_docs_examples() {
        for source in [
            "git:github.com/user/repo@v1",
            "https://github.com/user/repo@v1",
            "git:git@github.com:user/repo@v1",
            "ssh://git@github.com/user/repo@v1",
        ] {
            let ParsedSource::Git(git) = parse_source(source) else {
                panic!("expected git source: {source}");
            };
            assert_eq!(git.host, "github.com", "{source}");
            assert_eq!(git.path, "user/repo", "{source}");
            assert_eq!(git.ref_.as_deref(), Some("v1"), "{source}");
            assert!(git.pinned, "{source}");
        }
    }

    #[test]
    fn test_parse_source_local_paths_and_bare_names() {
        for source in [
            "/absolute/path/to/package",
            "./relative/path/to/package",
            "../relative/path/to/package",
            // Not the registry grammar (`_`), so still a local path. A
            // grammar-valid bare name that is not an existing path now
            // parses as a registry source (extension-distribution design
            // §7.1; see registry_tests::test_parse_source_registry_and_github_forms).
            "bare_name",
        ] {
            assert!(
                matches!(parse_source(source), ParsedSource::Local(_)),
                "{source} should be local"
            );
        }
        // `github.com/user/repo` shorthand is local without the git: prefix.
        assert!(matches!(
            parse_source("github.com/user/repo"),
            ParsedSource::Local(_)
        ));
        assert!(matches!(
            parse_source("git@github.com:user/repo"),
            ParsedSource::Local(_)
        ));
    }

    #[test]
    fn test_parse_source_https_hosts() {
        for (url, host) in [
            ("https://github.com/user/repo", "github.com"),
            ("https://github.com/user/repo.git", "github.com"),
            ("git:https://github.com/user/repo", "github.com"),
            ("https://gitlab.com/user/repo", "gitlab.com"),
            ("https://bitbucket.org/user/repo", "bitbucket.org"),
            ("https://codeberg.org/user/repo", "codeberg.org"),
        ] {
            let ParsedSource::Git(git) = parse_source(url) else {
                panic!("expected git source: {url}");
            };
            assert_eq!(git.host, host, "{url}");
            assert_eq!(git.path, "user/repo", "{url}");
            assert!(!git.pinned, "{url}");
        }
    }

    #[test]
    fn test_parse_source_https_refs() {
        let ParsedSource::Git(git) = parse_source("https://github.com/user/repo@v1.2.3") else {
            panic!("expected git source");
        };
        assert_eq!(git.ref_.as_deref(), Some("v1.2.3"));
        assert!(git.pinned);

        let ParsedSource::Git(git) = parse_source("https://github.com/user/repo@feature/branch")
        else {
            panic!("expected git source");
        };
        assert_eq!(git.ref_.as_deref(), Some("feature/branch"));
    }

    #[test]
    fn test_parse_source_never_parses_dot_relative_as_git() {
        assert_eq!(
            parse_source("./packages/agent-timers"),
            ParsedSource::Local("./packages/agent-timers".to_string())
        );
        assert_eq!(
            parse_source("../packages/agent-timers"),
            ParsedSource::Local("../packages/agent-timers".to_string())
        );
    }

    #[test]
    fn test_git_identity_normalizes_url_formats() {
        let dirs = TestDirs::new();
        let manager = test_manager(&dirs, FakeRunner::ok());
        for source in [
            "https://github.com/user/repo",
            "https://github.com/user/repo@v1.0.0",
            "git:github.com/user/repo",
            "https://github.com/user/repo.git",
            "git:git@github.com:user/repo",
            "ssh://git@github.com/user/repo",
        ] {
            assert_eq!(
                manager.get_package_identity(source, None),
                "git:github.com/user/repo",
                "{source}"
            );
        }
        // Different repos stay separate (SSH vs HTTPS).
        assert_ne!(
            manager.get_package_identity("git:git@github.com:user/repo-a", None),
            manager.get_package_identity("git:git@github.com:user/repo-b", None),
        );
    }

    // -----------------------------------------------------------------
    // Install paths
    // -----------------------------------------------------------------

    #[test]
    fn test_git_install_path_rejects_traversal() {
        let dirs = TestDirs::new();
        let manager = test_manager(&dirs, FakeRunner::ok());
        let traversal = git_source(
            "git@evil.example:../../victim/repo",
            "evil.example",
            "../../victim/repo",
            None,
        );
        for scope in [
            SourceScope::User,
            SourceScope::Project,
            SourceScope::Temporary,
        ] {
            let error = manager
                .get_git_install_path(&traversal, scope)
                .expect_err("traversal must be rejected");
            assert!(
                error.contains("outside package install root"),
                "unexpected error: {error}"
            );
        }
    }

    /// #9982 (`f444ea5ea`): pinned temporary git sources key the temp
    /// folder by ref, so a changed ref loads a new checkout instead of
    /// reusing the first download; unpinned sources keep the ref-less
    /// folder.
    #[test]
    fn test_temporary_git_install_path_includes_the_pinned_ref() {
        let dirs = TestDirs::new();
        let manager = test_manager(&dirs, FakeRunner::ok());
        let old = git_source(
            "https://github.com/user/repo",
            "github.com",
            "user/repo",
            Some("aaaaaaa"),
        );
        let new = git_source(
            "https://github.com/user/repo",
            "github.com",
            "user/repo",
            Some("bbbbbbb"),
        );
        let unpinned = git_source(
            "https://github.com/user/repo",
            "github.com",
            "user/repo",
            None,
        );
        let old_path = manager
            .get_git_install_path(&old, SourceScope::Temporary)
            .unwrap();
        let new_path = manager
            .get_git_install_path(&new, SourceScope::Temporary)
            .unwrap();
        let unpinned_path = manager
            .get_git_install_path(&unpinned, SourceScope::Temporary)
            .unwrap();
        assert_ne!(old_path, new_path, "each pinned ref gets its own checkout");
        assert_ne!(old_path, unpinned_path);
        assert!(old_path.ends_with("user/repo"));
    }

    #[test]
    fn test_temporary_npm_install_path_under_agent_temp_folder() {
        let dirs = TestDirs::new();
        let manager = test_manager(&dirs, FakeRunner::ok());
        let ParsedSource::Npm(npm) = parse_source("npm:left-pad") else {
            panic!("expected npm source");
        };
        let install_path = manager
            .get_managed_npm_install_path(&npm, SourceScope::Temporary)
            .unwrap();
        let temp_root = dirs.agent_dir.join("tmp").join("extensions");
        assert!(install_path.starts_with(&temp_root));
        assert!(install_path.ends_with("node_modules/left-pad"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&temp_root).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    // -----------------------------------------------------------------
    // Settings source normalization
    // -----------------------------------------------------------------

    #[test]
    fn test_add_source_stores_global_local_relative_to_agent_dir() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("packages/local-global-pkg");
        make_local_package(&package_dir);
        let mut manager = test_manager(&dirs, FakeRunner::ok());

        // Source is resolved against cwd; stored relative to agentDir.
        let source = format!(
            "./{}",
            lexical_relative(&dirs.cwd, &package_dir).to_string_lossy()
        );
        assert!(manager.add_source_to_settings(&source, false).unwrap());
        let settings = manager.settings_manager.get_global_settings();
        let packages = settings
            .as_map()
            .get("packages")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            packages[0].as_str().unwrap(),
            lexical_relative(&dirs.agent_dir, &package_dir)
                .to_string_lossy()
                .as_ref()
        );
    }

    #[test]
    fn test_add_source_stores_project_local_relative_to_rpi_dir() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("project-local-pkg");
        make_local_package(&package_dir);
        let mut manager = test_manager(&dirs, FakeRunner::ok());

        assert!(
            manager
                .add_source_to_settings("./project-local-pkg", true)
                .unwrap()
        );
        let settings = manager.settings_manager.get_project_settings();
        let packages = settings
            .as_map()
            .get("packages")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(packages[0].as_str().unwrap(), "../project-local-pkg");
    }

    #[test]
    fn test_remove_local_package_with_equivalent_path_form() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("remove-local-pkg");
        make_local_package(&package_dir);
        let mut manager = test_manager(&dirs, FakeRunner::ok());

        manager
            .add_source_to_settings("./remove-local-pkg", false)
            .unwrap();
        let with_trailing_slash = format!("{}/", package_dir.display());
        assert!(
            manager
                .remove_source_from_settings(&with_trailing_slash, false)
                .unwrap()
        );
        assert!(
            DefaultPackageManager::packages_of(&manager.settings_manager.get_global_settings())
                .is_empty()
        );
    }

    #[test]
    fn test_add_same_git_source_twice_returns_false() {
        let dirs = TestDirs::new();
        let mut manager = test_manager(&dirs, FakeRunner::ok());
        assert!(
            manager
                .add_source_to_settings("git:github.com/user/repo@v1", false)
                .unwrap()
        );
        assert!(
            !manager
                .add_source_to_settings("git:github.com/user/repo@v1", false)
                .unwrap()
        );
    }

    #[test]
    fn test_add_same_git_source_with_new_ref_updates_entry() {
        let dirs = TestDirs::new();
        let mut manager = test_manager(&dirs, FakeRunner::ok());
        manager
            .add_source_to_settings("git:github.com/user/repo@v1", false)
            .unwrap();
        assert!(
            manager
                .add_source_to_settings("git:github.com/user/repo@v2", false)
                .unwrap()
        );
        let packages =
            DefaultPackageManager::packages_of(&manager.settings_manager.get_global_settings());
        assert_eq!(
            packages,
            vec![PackageSource::Source(
                "git:github.com/user/repo@v2".to_string()
            )]
        );
    }

    #[test]
    fn test_add_source_preserves_filters_when_replacing_ref() {
        let dirs = TestDirs::new();
        let mut manager = test_manager(&dirs, FakeRunner::ok());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Filtered(PackageSourceFilter {
                source: "git:github.com/user/repo@v1".to_string(),
                autoload: None,
                extensions: Some(vec!["extensions/main.ts".to_string()]),
                skills: Some(Vec::new()),
                prompts: Some(vec!["prompts/review.md".to_string()]),
                themes: None,
            })]);

        assert!(
            manager
                .add_source_to_settings("git:github.com/user/repo@v2", false)
                .unwrap()
        );
        let packages =
            DefaultPackageManager::packages_of(&manager.settings_manager.get_global_settings());
        assert_eq!(
            packages,
            vec![PackageSource::Filtered(PackageSourceFilter {
                source: "git:github.com/user/repo@v2".to_string(),
                autoload: None,
                extensions: Some(vec!["extensions/main.ts".to_string()]),
                skills: Some(Vec::new()),
                prompts: Some(vec!["prompts/review.md".to_string()]),
                themes: None,
            })]
        );
    }

    // -----------------------------------------------------------------
    // npm install / uninstall command lines
    // -----------------------------------------------------------------

    #[test]
    fn test_install_npm_uses_default_install_args() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner.clone());
        manager.install("npm:left-pad", false).unwrap();

        let calls = runner.find_calls("npm", "install");
        assert_eq!(calls.len(), 1, "calls: {:?}", runner.calls());
        assert_eq!(
            calls[0].args,
            vec![
                "install",
                "left-pad",
                "--prefix",
                dirs.agent_dir.join("npm").to_string_lossy().as_ref(),
                "--legacy-peer-deps",
                "--no-audit",
                "--no-fund",
            ]
        );
        // `ensureNpmProject` side effects.
        let package_json: Value = serde_json::from_str(
            &std::fs::read_to_string(dirs.agent_dir.join("npm/package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            package_json,
            serde_json::json!({"name": "rpi-extensions", "private": true})
        );
        assert_eq!(
            std::fs::read_to_string(dirs.agent_dir.join("npm/.gitignore")).unwrap(),
            "*\n!.gitignore\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_npm_install_args_resolve_a_symlinked_install_root() {
        let dirs = TestDirs::new();
        let linked = dirs.root.join("linked-agent");
        std::os::unix::fs::symlink(&dirs.agent_dir, &linked).unwrap();
        std::fs::create_dir_all(linked.join("npm")).unwrap();
        let settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&linked),
            crate::core::settings_manager::SettingsManagerCreateOptions {
                project_trusted: true,
            },
        );
        let manager = DefaultPackageManager::with_options(PackageManagerOptions {
            cwd: dirs.cwd.clone(),
            agent_dir: linked.clone(),
            settings_manager,
            runner: Some(FakeRunner::ok()),
            offline: Some(false),
            registry: None,
            builtin_extensions: Vec::new(),
        });
        let args = manager
            .get_npm_install_args(&["left-pad".to_owned()], &linked.join("npm"))
            .unwrap();
        let expected = std::fs::canonicalize(dirs.agent_dir.join("npm")).unwrap();
        let prefix = args
            .windows(2)
            .find(|pair| pair[0] == "--prefix")
            .map(|pair| pair[1].as_str())
            .expect("--prefix");
        assert_eq!(Path::new(prefix), expected);
    }

    #[test]
    fn test_install_npm_with_npm_command_argv_wrapper() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner.clone());
        // Wrapper argv including an entry with spaces and a `--` separator;
        // the package manager name resolves to `pnpm`.
        manager.settings_manager.set_npm_command(Some(vec![
            "my wrapper".to_string(),
            "--with flag".to_string(),
            "--".to_string(),
            "pnpm".to_string(),
        ]));
        manager.install("npm:left-pad", false).unwrap();

        let matching: Vec<_> = runner
            .calls()
            .into_iter()
            .filter(|call| call.command == "my wrapper")
            .collect();
        assert_eq!(matching.len(), 1, "calls: {:?}", runner.calls());
        let call = &matching[0];
        assert_eq!(
            call.args,
            vec![
                "--with flag",
                "--",
                "pnpm",
                "install",
                "left-pad",
                "--prefix",
                dirs.agent_dir.join("npm").to_string_lossy().as_ref(),
                "--config.auto-install-peers=false",
                "--config.strict-peer-dependencies=false",
                "--config.strict-dep-builds=false",
            ]
        );
    }

    #[test]
    fn test_install_npm_bun_uses_cwd_flag() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_npm_command(Some(vec!["bun".to_string()]));
        manager.install("npm:left-pad", false).unwrap();

        let call = runner
            .calls()
            .into_iter()
            .find(|c| c.command == "bun")
            .unwrap();
        assert_eq!(
            call.args,
            vec![
                "install",
                "left-pad",
                "--cwd",
                dirs.agent_dir.join("npm").to_string_lossy().as_ref(),
                "--omit=peer",
            ]
        );
    }

    #[test]
    fn test_uninstall_npm_passes_legacy_peer_deps() {
        let dirs = TestDirs::new();
        // The managed npm root must exist for uninstall to run.
        std::fs::create_dir_all(dirs.agent_dir.join("npm")).unwrap();
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner.clone());
        manager.remove("npm:left-pad", false).unwrap();

        let call = runner
            .calls()
            .into_iter()
            .find(|c| c.command == "npm" && c.args.first().map(String::as_str) == Some("uninstall"))
            .unwrap();
        assert_eq!(
            call.args,
            vec![
                "uninstall",
                "left-pad",
                "--prefix",
                dirs.agent_dir.join("npm").to_string_lossy().as_ref(),
                "--legacy-peer-deps",
                "--no-audit",
                "--no-fund",
            ]
        );
    }

    #[test]
    fn test_uninstall_npm_skips_missing_install_root() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner.clone());
        manager.remove("npm:left-pad", false).unwrap();
        assert!(runner.calls().is_empty());
    }

    // -----------------------------------------------------------------
    // git install / reconcile / remove
    // -----------------------------------------------------------------

    #[test]
    fn test_install_git_clones_checks_out_ref_and_installs_deps() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        let runner = FakeRunner::new(move |request| {
            if request.command == "git" && request.args.first().map(String::as_str) == Some("clone")
            {
                let target = PathBuf::from(request.args[2].clone());
                write_file(&target.join("package.json"), "{}");
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();

        let calls = runner.calls();
        assert_eq!(
            calls[0].args,
            vec![
                "clone",
                "https://github.com/user/repo",
                target.to_string_lossy().as_ref()
            ]
        );
        assert_eq!(calls[0].command, "git");
        assert_eq!(calls[1].command, "git");
        assert_eq!(calls[1].args, vec!["checkout", "v1"]);
        assert_eq!(calls[1].cwd, Some(target.clone()));
        // Dependencies install with `--omit=dev --legacy-peer-deps` when
        // no npmCommand wrapper is configured (peer auto-install disabled,
        // package-manager.ts @ 8d897edaa).
        let npm_call = calls.iter().find(|c| c.command == "npm").unwrap();
        assert_eq!(
            npm_call.args,
            vec!["install", "--omit=dev", "--legacy-peer-deps"]
        );
        assert_eq!(npm_call.cwd, Some(target));
    }

    #[test]
    fn test_install_git_deps_disable_peers_through_pnpm_wrapper() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            if request.command == "git" && request.args.first().map(String::as_str) == Some("clone")
            {
                let target = PathBuf::from(request.args[2].clone());
                write_file(&target.join("package.json"), "{}");
            }
            Ok(String::new())
        });
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_npm_command(Some(vec!["pnpm".to_string()]));
        manager.install("git:github.com/user/repo", false).unwrap();

        let npm_call = runner
            .calls()
            .into_iter()
            .find(|c| c.command == "pnpm")
            .unwrap();
        assert_eq!(
            npm_call.args,
            vec![
                "install",
                "--prod",
                "--config.auto-install-peers=false",
                "--config.strict-peer-dependencies=false",
                "--config.strict-dep-builds=false"
            ]
        );
    }

    /// #9863 (`8d897edaa`): the package manager after the `--` separator
    /// wins over the outer executable (`npm exec -- pnpm`).
    #[test]
    fn test_package_manager_name_prefers_the_segment_after_the_separator() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_request| Ok(String::new()));
        let mut manager = test_manager(&dirs, runner);
        manager.settings_manager.set_npm_command(Some(vec![
            "npm".to_string(),
            "exec".to_string(),
            "--".to_string(),
            "pnpm".to_string(),
        ]));
        assert_eq!(manager.get_package_manager_name().unwrap(), "pnpm");
        assert_eq!(
            manager.get_git_dependency_install_args().unwrap(),
            vec![
                "install",
                "--prod",
                "--config.auto-install-peers=false",
                "--config.strict-peer-dependencies=false",
                "--config.strict-dep-builds=false"
            ]
        );
    }

    /// #9863 (`8d897edaa`): corepack-style wrappers without a separator are
    /// detected from the leading args, and the install runs through the
    /// wrapper with the manager's peer-disabling flags.
    #[test]
    fn test_detects_pnpm_through_corepack_and_installs_with_its_flags() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            if request.command == "git" && request.args.first().map(String::as_str) == Some("clone")
            {
                let target = PathBuf::from(request.args[2].clone());
                write_file(&target.join("package.json"), "{}");
            }
            Ok(String::new())
        });
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_npm_command(Some(vec!["corepack".to_string(), "pnpm".to_string()]));
        assert_eq!(manager.get_package_manager_name().unwrap(), "pnpm");
        manager.install("git:github.com/user/repo", false).unwrap();

        let npm_call = runner
            .calls()
            .into_iter()
            .find(|c| c.command == "corepack")
            .expect("install runs through the wrapper");
        assert_eq!(
            &npm_call.args[..2],
            &["pnpm".to_string(), "install".to_string()]
        );
        assert!(npm_call.args.contains(&"--prod".to_string()));
    }

    /// `getGitDependencyInstallArgs` disables peer installation on bun
    /// (package-manager.ts @ 8d897edaa).
    #[test]
    fn test_git_dependency_install_args_on_bun() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_request| Ok(String::new()));
        let mut manager = test_manager(&dirs, runner);
        manager
            .settings_manager
            .set_npm_command(Some(vec!["bun".to_string()]));
        assert_eq!(
            manager.get_git_dependency_install_args().unwrap(),
            vec!["install", "--omit=dev", "--omit=peer"]
        );
    }

    /// Ambiguous wrappers naming two supported managers are rejected
    /// (package-manager.ts @ 8d897edaa).
    #[test]
    fn test_ambiguous_package_manager_wrapper_is_error() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_request| Ok(String::new()));
        let mut manager = test_manager(&dirs, runner);
        manager.settings_manager.set_npm_command(Some(vec![
            "mise".to_string(),
            "npm".to_string(),
            "pnpm".to_string(),
        ]));
        let error = manager.get_package_manager_name().unwrap_err();
        assert!(
            error.contains("Ambiguous npmCommand package managers: npm, pnpm"),
            "got: {error}"
        );
    }

    #[test]
    fn test_temporary_git_skips_checked_out_commit_but_refreshes_branch() {
        let dirs = TestDirs::new();
        let head = "a".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                Ok(head.clone())
            } else {
                Ok(String::new())
            }
        });
        let manager = test_manager(&dirs, runner.clone());
        let mut source = git_source(
            "https://github.com/user/repo",
            "github.com",
            "user/repo",
            Some("aaaaaaaa"),
        );
        let target = manager
            .get_git_install_path(&source, SourceScope::Temporary)
            .expect("temporary install path");
        std::fs::create_dir_all(&target).expect("checkout");
        manager.refresh_temporary_git_source(&source, "git:github.com/user/repo@aaaaaaaa", &target);
        assert!(runner.find_calls("git", "fetch").is_empty());

        source.ref_ = Some("feature/branch".to_owned());
        let branch_target = manager
            .get_git_install_path(&source, SourceScope::Temporary)
            .expect("branch install path");
        std::fs::create_dir_all(&branch_target).expect("branch checkout");
        manager.refresh_temporary_git_source(
            &source,
            "git:github.com/user/repo@feature/branch",
            &branch_target,
        );
        assert_eq!(runner.find_calls("git", "fetch").len(), 1);
    }

    #[test]
    fn test_install_git_existing_pinned_checkout_reconciles() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let head = "a".repeat(40);
        let fetched = "b".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                if request.args.iter().any(|a| a == "HEAD") {
                    return Ok(head.clone());
                }
                return Ok(fetched.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();

        let git_args: Vec<Vec<String>> = runner
            .calls()
            .into_iter()
            .filter(|c| c.command == "git")
            .map(|c| c.args)
            .collect();
        assert_eq!(git_args[0], vec!["fetch", "origin", "v1"]);
        assert!(git_args.contains(&vec![
            "reset".to_string(),
            "--hard".to_string(),
            "FETCH_HEAD^{commit}".to_string()
        ]));
        assert!(git_args.contains(&vec!["clean".to_string(), "-fdx".to_string()]));
        // Dependencies reinstall after the reset.
        let npm_call = runner
            .calls()
            .into_iter()
            .find(|c| c.command == "npm")
            .unwrap();
        assert_eq!(
            npm_call.args,
            vec!["install", "--omit=dev", "--legacy-peer-deps"]
        );
    }

    #[test]
    fn test_install_git_existing_checkout_at_target_head_skips_reset() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let head = "a".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                return Ok(head.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();

        let git_args: Vec<Vec<String>> = runner
            .calls()
            .into_iter()
            .filter(|c| c.command == "git")
            .map(|c| c.args)
            .collect();
        assert_eq!(git_args[0], vec!["fetch", "origin", "v1"]);
        assert!(
            !git_args
                .iter()
                .any(|args| args.first().map(String::as_str) == Some("reset"))
        );
        // No dependency reinstall when HEAD did not move.
        assert!(runner.calls().iter().all(|c| c.command != "npm"));
    }

    #[test]
    fn test_remove_git_prunes_empty_parent_dirs() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner);

        manager.remove("git:github.com/user/repo", false).unwrap();
        assert!(!target.exists());
        assert!(!dirs.agent_dir.join("git/github.com/user").exists());
        assert!(!dirs.agent_dir.join("git/github.com").exists());
        assert!(dirs.agent_dir.join("git").exists());
    }

    // --- git install tolerance (b06dc76fd + 0563a7c01) -----------------------

    #[test]
    fn test_install_git_clone_failure_cleans_residual_dir() {
        // clone fails → target dir should be cleaned up (0563a7c01).
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        let runner = FakeRunner::new(|request| {
            if request.command == "git" && request.args.first().map(String::as_str) == Some("clone")
            {
                // Simulate clone partially populating the target then failing.
                let target = PathBuf::from(request.args[2].clone());
                std::fs::create_dir_all(&target).expect("create partial clone");
                return Err("clone failed".to_string());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner);
        let result = manager.install("git:github.com/user/repo", false);
        assert!(result.is_err(), "install should fail");
        // Residual target dir must be cleaned up.
        assert!(!target.exists(), "target dir should be cleaned on failure");
    }

    #[test]
    fn test_install_git_marker_resume_on_unchanged_head() {
        // HEAD unchanged but marker exists → clean+install runs (b06dc76fd).
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let marker = dirs
            .agent_dir
            .join("git/github.com/user/.repo.rpi-update-incomplete");
        write_file(&marker, "");
        let head = "a".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                return Ok(head.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();

        // With marker present and HEAD unchanged, clean+install should run.
        let calls = runner.calls();
        assert!(
            calls.iter().any(|c| {
                c.command == "git" && c.args.first().map(String::as_str) == Some("clean")
            }),
            "git clean should run on marker resume"
        );
        assert!(
            calls.iter().any(|c| c.command == "npm"),
            "npm install should run on marker resume"
        );
        // Marker should be removed after successful clean+install.
        assert!(!marker.exists(), "marker should be cleaned after resume");
    }

    #[test]
    fn test_install_git_marker_written_before_reset() {
        // HEAD moves → marker is written before reset, removed after success.
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let marker = dirs
            .agent_dir
            .join("git/github.com/user/.repo.rpi-update-incomplete");
        let head = "a".repeat(40);
        let fetched = "b".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                if request.args.iter().any(|a| a == "HEAD") {
                    return Ok(head.clone());
                }
                return Ok(fetched.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner);
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();
        // After successful update, marker should not exist.
        assert!(!marker.exists(), "marker should be cleaned after update");
    }

    #[test]
    fn test_install_git_does_not_reset_when_recovery_marker_cannot_be_written() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let marker = target.parent().unwrap().join(".repo.rpi-update-incomplete");
        std::fs::create_dir(&marker).unwrap();

        let runner = FakeRunner::new(|request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                let commit = if request.args.iter().any(|arg| arg == "HEAD") {
                    "a"
                } else {
                    "b"
                };
                return Ok(commit.repeat(40));
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        let error = manager
            .install("git:github.com/user/repo@v1", false)
            .expect_err("update must stop when writing the recovery marker fails");

        assert!(error.contains(&marker.display().to_string()), "{error}");
        assert!(runner.find_calls("git", "reset").is_empty());
        assert!(runner.find_calls("git", "clean").is_empty());
        assert!(runner.find_calls("npm", "install").is_empty());
    }

    #[test]
    fn test_remove_git_cleans_marker() {
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(&target.join("package.json"), "{}");
        let marker = dirs
            .agent_dir
            .join("git/github.com/user/.repo.rpi-update-incomplete");
        write_file(&marker, "");
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner);

        manager.remove("git:github.com/user/repo", false).unwrap();
        assert!(!target.exists());
        assert!(!marker.exists(), "marker should be cleaned on remove");
    }

    #[test]
    fn test_remove_git_unconditional_no_error_on_missing() {
        // remove_git no longer guards on existsSync (b06dc76fd) — should not
        // error even if the target dir is already gone.
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner);
        // Target dir doesn't exist at all.
        manager.remove("git:github.com/user/repo", false).unwrap();
    }

    #[test]
    fn test_install_git_clean_failure_warns_installs_and_keeps_retry_marker() {
        // A failed clean must not prevent the new commit's dependencies from
        // being installed (e3da248ea / #11648).
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        // package.json declares a dependency so has_missing_git_dependencies
        // returns true (no node_modules/some-dep on disk).
        write_file(
            &target.join("package.json"),
            r#"{"dependencies": {"some-dep": "^1.0.0"}}"#,
        );
        let marker = dirs
            .agent_dir
            .join("git/github.com/user/.repo.rpi-update-incomplete");
        write_file(&marker, "");
        let head = "a".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git" && request.args.first().map(String::as_str) == Some("clean")
            {
                return Err("git clean failed".to_string());
            }
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                return Ok(head.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        let result = manager.install("git:github.com/user/repo@v1", false);
        result.expect("clean failure must not fail dependency installation");
        assert!(marker.exists(), "failed clean retains the retry marker");
        let npm_calls = runner.find_calls("npm", "install");
        assert!(
            !npm_calls.is_empty(),
            "repair npm install should run after clean failure, got calls: {:?}",
            runner.calls()
        );
    }

    #[test]
    fn test_install_git_unchanged_head_no_marker_triggers_defensive_repair() {
        // HEAD unchanged, no marker → defensive repair_missing_git_dependencies
        // runs npm install if deps are missing (b06dc76fd).
        let dirs = TestDirs::new();
        let target = dirs.agent_dir.join("git/github.com/user/repo");
        write_file(
            &target.join("package.json"),
            r#"{"dependencies": {"some-dep": "^1.0.0"}}"#,
        );
        // No marker present.
        let head = "a".repeat(40);
        let runner = FakeRunner::new(move |request| {
            if request.command == "git"
                && request.args.first().map(String::as_str) == Some("rev-parse")
            {
                return Ok(head.clone());
            }
            Ok(String::new())
        });
        let manager = test_manager(&dirs, runner.clone());
        manager
            .install("git:github.com/user/repo@v1", false)
            .unwrap();
        // Defensive repair should have run npm install.
        let npm_calls = runner.find_calls("npm", "install");
        assert!(
            !npm_calls.is_empty(),
            "defensive repair npm install should run on unchanged head without marker, got calls: {:?}",
            runner.calls()
        );
        // git clean should NOT have run (no marker → no clean+install).
        let clean_calls = runner.find_calls("git", "clean");
        assert!(
            clean_calls.is_empty(),
            "git clean should not run without marker"
        );
    }

    // --- read_rpi_manifest type strictness (pi-manifest.ts) -------------------

    #[test]
    fn test_read_rpi_manifest_non_object_pi_treated_as_null() {
        // Port of pi-manifest.ts isObject check: a non-object `pi` field
        // must yield None (same as missing/null pi).
        let dirs = TestDirs::new();
        let pkg_dir = dirs.cwd.join("pkg");
        write_file(
            &pkg_dir.join("package.json"),
            r#"{"name": "pkg", "pi": "not-an-object"}"#,
        );
        // read_rpi_manifest is private; observable effect: same as missing pi.
        // With no manifest and no convention dirs/files, collect_package_resources
        // returns false and the dir itself is added as a raw extension entry.
        let manager = test_manager(&dirs, FakeRunner::ok());
        let resolved = manager
            .resolve_extension_sources(&[pkg_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        // The raw directory is added as a fallback extension entry.
        assert_eq!(resolved.extensions.len(), 1);
        assert_eq!(resolved.extensions[0].path, pkg_dir);
    }

    #[test]
    fn test_read_rpi_manifest_rpi_key_wins_over_legacy_pi_key() {
        // ADR-0001 brand rename: the resource manifest key is `"rpi"`; the
        // upstream `"pi"` key is still accepted, and `"rpi"` wins when a
        // package carries both.
        let dirs = TestDirs::new();
        let pkg_dir = dirs.cwd.join("pkg");
        write_file(
            &pkg_dir.join("package.json"),
            r#"{"name": "pkg", "pi": {"extensions": ["src/legacy.ts"]}, "rpi": {"extensions": ["src/main.rs"]}}"#,
        );
        write_file(&pkg_dir.join("src/main.rs"), "fn main() {}");
        let manager = test_manager(&dirs, FakeRunner::ok());
        let resolved = manager
            .resolve_extension_sources(&[pkg_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        assert_eq!(resolved.extensions.len(), 1);
        assert_eq!(resolved.extensions[0].path, pkg_dir.join("src/main.rs"));
    }

    #[test]
    fn test_read_rpi_manifest_array_field_with_non_strings_omitted() {
        // When a resource field has non-string elements, it is omitted from
        // the manifest (treated as if the field were absent). The manifest is
        // still a valid object, so collect_package_resources processes it —
        // the invalid extensions field yields no extension entries, and the
        // valid skills field is still picked up.
        let dirs = TestDirs::new();
        let pkg_dir = dirs.cwd.join("pkg");
        write_file(
            &pkg_dir.join("package.json"),
            r#"{"name": "pkg", "pi": {"extensions": [123, "valid"], "skills": ["skills/useful.md"]}}"#,
        );
        write_file(
            &pkg_dir.join("skills").join("useful.md"),
            "---\nname: useful\ndescription: test\n---\nbody",
        );
        let manager = test_manager(&dirs, FakeRunner::ok());
        let resolved = manager
            .resolve_extension_sources(&[pkg_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        // extensions field is invalid (non-string element) → None → no
        // extension entries collected.
        assert!(
            resolved.extensions.is_empty(),
            "invalid extensions field should yield no entries, got: {:?}",
            resolved.extensions
        );
        // skills field is valid → skill entry collected.
        assert!(
            resolved
                .skills
                .iter()
                .any(|r| r.path.ends_with("useful.md")),
            "valid skills field should still be picked up"
        );
    }

    #[test]
    fn test_remove_local_source_only_touches_settings() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("local-pkg");
        make_local_package(&package_dir);
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .add_source_to_settings("./local-pkg", false)
            .unwrap();

        assert!(manager.remove_and_persist("./local-pkg", false).unwrap());
        assert!(package_dir.exists());
        assert!(runner.calls().is_empty());
        // Removing again finds no matching settings entry.
        assert!(!manager.remove_and_persist("./local-pkg", false).unwrap());
    }

    // -----------------------------------------------------------------
    // Progress events / local existence / offline
    // -----------------------------------------------------------------

    #[test]
    fn test_progress_events_on_install_attempt() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_| Err("simulated npm install failure".to_string()));
        let mut manager = test_manager(&dirs, runner);
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_clone = events.clone();
        manager.set_progress_callback(Some(Box::new(move |event| {
            events_clone.lock().unwrap().push(event.clone());
        })));

        let error = manager
            .install("npm:nonexistent-package@1.0.0", false)
            .expect_err("install must fail");
        assert!(error.contains("simulated npm install failure"));
        let events = events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == ProgressKind::Start && e.action == ProgressAction::Install)
        );
        assert!(events.iter().any(|e| e.kind == ProgressKind::Error));
    }

    #[test]
    fn test_install_local_missing_path_errors() {
        let dirs = TestDirs::new();
        let manager = test_manager(&dirs, FakeRunner::ok());
        let error = manager.install("./missing", false).expect_err("must fail");
        assert!(error.starts_with("Path does not exist: "), "{error}");
    }

    #[test]
    fn test_resolve_offline_skips_missing_sources() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_| Err("unexpected install".to_string()));
        let mut manager = test_manager_with(&dirs, runner.clone(), true, true);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);

        let resolved = manager.resolve(None).unwrap();
        assert!(resolved.extensions.is_empty());
        // The legacy global npm root lookup still runs (upstream
        // `getNpmInstallPath` fallback); only installs must be skipped.
        assert!(runner.find_calls("npm", "install").is_empty());
    }

    #[test]
    fn test_resolve_on_missing_skip_and_error() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_| Err("unexpected install".to_string()));
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);

        let mut skip = |_: &str| MissingSourceAction::Skip;
        let resolved = manager.resolve(Some(&mut skip)).unwrap();
        assert!(resolved.extensions.is_empty());
        assert!(runner.find_calls("npm", "install").is_empty());

        let mut error = |_: &str| MissingSourceAction::Error;
        let err = manager
            .resolve(Some(&mut error))
            .expect_err("missing source must error");
        assert_eq!(err, "Missing source: npm:foo");
    }

    // -----------------------------------------------------------------
    // resolve: local packages, manifest, filters, dedupe
    // -----------------------------------------------------------------

    #[test]
    fn test_resolve_local_package_convention_dirs() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("pkg");
        make_local_package(&package_dir);
        write_file(
            &package_dir.join("package.json"),
            r#"{"name":"pkg","version":"1.2.3"}"#,
        );
        write_file(
            &package_dir.join("CHANGELOG.md"),
            "## [1.2.3]\n\n- Release\n",
        );
        let runner = FakeRunner::ok();
        let manager = test_manager(&dirs, runner);

        let resolved = manager
            .resolve_extension_sources(&[package_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        assert_eq!(
            resolved
                .extensions
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>(),
            vec![&package_dir.join("extensions/index.ts")]
        );
        assert_eq!(
            resolved.skills.iter().map(|r| &r.path).collect::<Vec<_>>(),
            vec![&package_dir.join("skills/foo/SKILL.md")]
        );
        assert_eq!(
            resolved.prompts.iter().map(|r| &r.path).collect::<Vec<_>>(),
            vec![&package_dir.join("prompts/review.md")]
        );
        assert_eq!(
            resolved.themes.iter().map(|r| &r.path).collect::<Vec<_>>(),
            vec![&package_dir.join("themes/dark.json")]
        );
        assert!(resolved.extensions[0].enabled);
        assert_eq!(resolved.extensions[0].base_dir, Some(package_dir.clone()));
        let changelog = package_dir.join("CHANGELOG.md");
        for resource in resolved
            .extensions
            .iter()
            .chain(&resolved.skills)
            .chain(&resolved.prompts)
            .chain(&resolved.themes)
        {
            assert_eq!(
                resource.changelog_path.as_deref(),
                Some(changelog.as_path())
            );
        }
        let loader_paths = resolved.to_package_resource_paths();
        assert_eq!(
            loader_paths.extension_paths[0].changelog_path.as_deref(),
            Some(changelog.as_path())
        );
    }

    #[test]
    fn test_resolve_local_file_source_loads_single_extension() {
        let dirs = TestDirs::new();
        let extension = dirs.cwd.join("single.ts");
        write_file(&extension, "export default function() {}");
        let manager = test_manager(&dirs, FakeRunner::ok());

        let resolved = manager
            .resolve_extension_sources(&[extension.to_string_lossy().into_owned()], false, false)
            .unwrap();
        assert_eq!(resolved.extensions.len(), 1);
        assert_eq!(resolved.extensions[0].path, extension);
        assert_eq!(resolved.extensions[0].base_dir, Some(dirs.cwd.clone()));
    }

    #[test]
    fn test_resolve_package_json_legacy_pi_manifest_entries() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("pkg");
        write_file(
            &package_dir.join("package.json"),
            r#"{"name": "pkg", "pi": {"extensions": ["src/main.ts"], "skills": ["skills/*"]}}"#,
        );
        write_file(
            &package_dir.join("src/main.ts"),
            "export default function() {}",
        );
        write_file(&package_dir.join("skills/alpha/SKILL.md"), "# Alpha\n");
        write_file(&package_dir.join("skills/beta/SKILL.md"), "# Beta\n");
        // Convention dirs are ignored when a manifest is present.
        write_file(&package_dir.join("themes/ignored.json"), "{}");
        let manager = test_manager(&dirs, FakeRunner::ok());

        let resolved = manager
            .resolve_extension_sources(&[package_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        assert_eq!(
            resolved
                .extensions
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>(),
            vec![&package_dir.join("src/main.ts")]
        );
        assert_eq!(
            resolved.skills.iter().map(|r| &r.path).collect::<Vec<_>>(),
            vec![
                &package_dir.join("skills/alpha/SKILL.md"),
                &package_dir.join("skills/beta/SKILL.md"),
            ]
        );
        assert!(resolved.themes.is_empty());
    }

    #[test]
    fn test_resolve_manifest_override_patterns() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("pkg");
        write_file(
            &package_dir.join("package.json"),
            r#"{"name": "pkg", "pi": {"extensions": ["extensions", "!extensions/draft.ts"]}}"#,
        );
        write_file(&package_dir.join("extensions/main.ts"), "");
        write_file(&package_dir.join("extensions/draft.ts"), "");
        let manager = test_manager(&dirs, FakeRunner::ok());

        let resolved = manager
            .resolve_extension_sources(&[package_dir.to_string_lossy().into_owned()], false, false)
            .unwrap();
        assert_eq!(
            resolved
                .extensions
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>(),
            vec![&package_dir.join("extensions/main.ts")]
        );
    }

    /// Configure a filtered user-scope local package (source relative to
    /// the agent dir) and resolve it.
    fn resolve_filtered_user_package(
        dirs: &TestDirs,
        filter: PackageSourceFilter,
    ) -> ResolvedPackagePaths {
        let runner = FakeRunner::new(|_| Err("unexpected install".to_string()));
        let mut manager = test_manager(dirs, runner);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Filtered(filter)]);
        manager.resolve(None).unwrap()
    }

    #[test]
    fn test_package_filter_exclude_pattern() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("pkg");
        write_file(&package_dir.join("extensions/a.ts"), "");
        write_file(&package_dir.join("extensions/a.test.ts"), "");
        let source = lexical_relative(&dirs.agent_dir, &package_dir)
            .to_string_lossy()
            .into_owned();

        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source,
                extensions: Some(vec!["!**/*.test.ts".to_string()]),
                ..PackageSourceFilter::default()
            },
        );
        let enabled = |name: &str| {
            resolved
                .extensions
                .iter()
                .find(|r| r.path.ends_with(name))
                .map(|r| r.enabled)
        };
        assert_eq!(enabled("extensions/a.ts"), Some(true));
        assert_eq!(enabled("extensions/a.test.ts"), Some(false));
    }

    #[test]
    fn test_package_filter_empty_array_disables_type() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("pkg");
        write_file(&package_dir.join("extensions/a.ts"), "");
        write_file(&package_dir.join("themes/dark.json"), "{}");
        let source = lexical_relative(&dirs.agent_dir, &package_dir)
            .to_string_lossy()
            .into_owned();

        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source,
                extensions: Some(Vec::new()),
                ..PackageSourceFilter::default()
            },
        );
        assert_eq!(resolved.extensions.len(), 1);
        assert!(!resolved.extensions[0].enabled);
        // Unmentioned types collect their defaults (all enabled).
        assert_eq!(resolved.themes.len(), 1);
        assert!(resolved.themes[0].enabled);
    }

    #[test]
    fn test_package_filter_include_glob() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("pkg");
        write_file(&package_dir.join("extensions/a.ts"), "");
        write_file(&package_dir.join("extensions/b.ts"), "");
        let source = lexical_relative(&dirs.agent_dir, &package_dir)
            .to_string_lossy()
            .into_owned();

        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source,
                extensions: Some(vec!["extensions/a.ts".to_string()]),
                ..PackageSourceFilter::default()
            },
        );
        let enabled = |name: &str| {
            resolved
                .extensions
                .iter()
                .find(|r| r.path.ends_with(name))
                .map(|r| r.enabled)
        };
        assert_eq!(enabled("extensions/a.ts"), Some(true));
        assert_eq!(enabled("extensions/b.ts"), Some(false));
    }

    #[test]
    fn test_package_filter_force_include_and_force_exclude() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("pkg");
        write_file(&package_dir.join("extensions/keep.ts"), "");
        write_file(&package_dir.join("extensions/drop.ts"), "");
        let source = lexical_relative(&dirs.agent_dir, &package_dir)
            .to_string_lossy()
            .into_owned();

        // `!` excludes everything, `+` force-includes one file back.
        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source: source.clone(),
                extensions: Some(vec![
                    "!extensions/*".to_string(),
                    "+extensions/keep.ts".to_string(),
                ]),
                ..PackageSourceFilter::default()
            },
        );
        let enabled = |resolved: &ResolvedPackagePaths, name: &str| {
            resolved
                .extensions
                .iter()
                .find(|r| r.path.ends_with(name))
                .map(|r| r.enabled)
        };
        assert_eq!(enabled(&resolved, "extensions/keep.ts"), Some(true));
        assert_eq!(enabled(&resolved, "extensions/drop.ts"), Some(false));

        // `-` force-excludes even from a default-enabled set.
        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source,
                extensions: Some(vec!["-extensions/drop.ts".to_string()]),
                ..PackageSourceFilter::default()
            },
        );
        assert_eq!(enabled(&resolved, "extensions/keep.ts"), Some(true));
        assert_eq!(enabled(&resolved, "extensions/drop.ts"), Some(false));
    }

    #[test]
    fn test_package_filter_skill_parent_dir_pattern() {
        let dirs = TestDirs::new();
        let package_dir = dirs.root.join("pkg");
        write_file(&package_dir.join("skills/foo/SKILL.md"), "# Foo\n");
        write_file(&package_dir.join("skills/bar/SKILL.md"), "# Bar\n");
        let source = lexical_relative(&dirs.agent_dir, &package_dir)
            .to_string_lossy()
            .into_owned();

        let resolved = resolve_filtered_user_package(
            &dirs,
            PackageSourceFilter {
                source,
                skills: Some(vec!["!foo".to_string()]),
                ..PackageSourceFilter::default()
            },
        );
        let enabled = |name: &str| {
            resolved
                .skills
                .iter()
                .find(|r| r.path.ends_with(name))
                .map(|r| r.enabled)
        };
        assert_eq!(enabled("skills/foo/SKILL.md"), Some(false));
        assert_eq!(enabled("skills/bar/SKILL.md"), Some(true));
    }

    #[test]
    fn test_resolve_autoload_disabled_project_delta_over_user_package() {
        let dirs = TestDirs::new();
        let package_dir = dirs.agent_dir.join("npm/node_modules/pi-tools");
        write_file(
            &package_dir.join("package.json"),
            r#"{"name": "pi-tools", "version": "1.0.0"}"#,
        );
        write_file(&package_dir.join("extensions/foo.ts"), "");
        write_file(&package_dir.join("extensions/bar.ts"), "");
        let runner = FakeRunner::new(|_| Err("unexpected install".to_string()));
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:pi-tools".to_string())]);
        manager
            .settings_manager
            .set_project_packages(vec![PackageSource::Filtered(PackageSourceFilter {
                source: "npm:pi-tools".to_string(),
                autoload: Some(false),
                extensions: Some(vec!["-extensions/foo.ts".to_string()]),
                ..PackageSourceFilter::default()
            })])
            .unwrap();

        let resolved = manager.resolve(None).unwrap();
        assert!(runner.calls().is_empty(), "no install expected");
        let state = |name: &str| {
            resolved
                .extensions
                .iter()
                .find(|r| r.path.ends_with(name))
                .map(|r| (r.enabled, r.scope))
        };
        assert_eq!(
            state("extensions/foo.ts"),
            Some((false, SourceScope::Project))
        );
        assert_eq!(state("extensions/bar.ts"), Some((true, SourceScope::User)));
    }

    #[test]
    fn test_resolve_autoload_disabled_positive_only_without_user_package() {
        let dirs = TestDirs::new();
        let package_dir = dirs.cwd.join("positive-only-pkg");
        write_file(&package_dir.join("extensions/foo.ts"), "");
        write_file(&package_dir.join("extensions/bar.ts"), "");
        write_file(&package_dir.join("skills/foo/SKILL.md"), "# Foo\n");
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner);
        manager
            .settings_manager
            .set_project_packages(vec![PackageSource::Filtered(PackageSourceFilter {
                source: "../positive-only-pkg".to_string(),
                autoload: Some(false),
                extensions: Some(vec!["+extensions/foo.ts".to_string()]),
                ..PackageSourceFilter::default()
            })])
            .unwrap();

        let resolved = manager.resolve(None).unwrap();
        assert_eq!(
            resolved
                .extensions
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>(),
            vec![&package_dir.join("extensions/foo.ts")]
        );
        assert!(resolved.skills.is_empty());
    }

    #[test]
    fn test_dedupe_project_wins_over_user_for_same_identity() {
        let dirs = TestDirs::new();
        let user_pkg = dirs.root.join("same-pkg");
        make_local_package(&user_pkg);
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                lexical_relative(&dirs.agent_dir, &user_pkg)
                    .to_string_lossy()
                    .into_owned(),
            )]);
        manager
            .settings_manager
            .set_project_packages(vec![PackageSource::Source(
                lexical_relative(&crate::config::get_project_config_dir(&dirs.cwd), &user_pkg)
                    .to_string_lossy()
                    .into_owned(),
            )])
            .unwrap();

        let resolved = manager.resolve(None).unwrap();
        // One entry per resource, owned by the project scope.
        assert_eq!(resolved.extensions.len(), 1);
        assert_eq!(resolved.extensions[0].scope, SourceScope::Project);
    }

    #[test]
    fn test_installed_npm_package_resolves_without_install() {
        let dirs = TestDirs::new();
        let package_dir = dirs.agent_dir.join("npm/node_modules/left-pad");
        write_file(
            &package_dir.join("package.json"),
            r#"{"name": "left-pad", "version": "1.0.0"}"#,
        );
        write_file(&package_dir.join("extensions/index.ts"), "");
        let runner = FakeRunner::new(|_| Err("unexpected install".to_string()));
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                "npm:left-pad@^1.0.0".to_string(),
            )]);

        let resolved = manager.resolve(None).unwrap();
        assert_eq!(
            resolved
                .extensions
                .iter()
                .map(|r| &r.path)
                .collect::<Vec<_>>(),
            vec![&package_dir.join("extensions/index.ts")]
        );
        assert!(runner.calls().is_empty(), "range satisfied by 1.0.0");
    }

    #[test]
    fn test_installed_npm_package_outside_range_reinstalls() {
        let dirs = TestDirs::new();
        let package_dir = dirs.agent_dir.join("npm/node_modules/left-pad");
        write_file(
            &package_dir.join("package.json"),
            r#"{"name": "left-pad", "version": "0.9.0"}"#,
        );
        write_file(&package_dir.join("extensions/index.ts"), "");
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                "npm:left-pad@^1.0.0".to_string(),
            )]);

        manager.resolve(None).unwrap();
        let install_calls = runner.find_calls("npm", "install");
        assert_eq!(install_calls.len(), 1, "0.9.0 does not satisfy ^1.0.0");
    }

    // -----------------------------------------------------------------
    // npm version queries (maxSatisfying / update checks)
    // -----------------------------------------------------------------

    #[test]
    fn test_get_latest_npm_version_max_satisfying() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            assert_eq!(request.command, "npm");
            assert_eq!(
                request.args,
                vec!["view", "left-pad@^1.0.0", "version", "--json"]
            );
            assert_eq!(request.timeout, Some(NETWORK_TIMEOUT));
            Ok(r#"["0.9.0", "1.2.0", "1.9.1", "2.0.0"]"#.to_string())
        });
        let manager = test_manager(&dirs, runner);
        let ParsedSource::Npm(npm) = parse_source("npm:left-pad@^1.0.0") else {
            panic!("expected npm source");
        };
        let version = manager
            .get_latest_npm_version(&npm.spec, npm.range.as_deref())
            .unwrap();
        assert_eq!(version, "1.9.1");
    }

    #[test]
    fn test_get_latest_npm_version_without_range_takes_highest() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|_| Ok(r#"["0.9.0", "1.2.0", "2.0.0"]"#.to_string()));
        let manager = test_manager(&dirs, runner);
        let version = manager.get_latest_npm_version("left-pad", None).unwrap();
        assert_eq!(version, "2.0.0");
    }

    #[test]
    fn test_semver_range_translation() {
        assert!(npm_satisfies("1.2.3", "^1.0.0"));
        assert!(!npm_satisfies("2.0.0", "^1.0.0"));
        assert!(npm_satisfies("1.2.3", "~1.2.0"));
        assert!(!npm_satisfies("1.3.0", "~1.2.0"));
        assert!(npm_satisfies("1.2.3", "1.2.3"));
        assert!(npm_satisfies("1.2.3", "1.x"));
        assert!(npm_satisfies("1.2.3", ">=1.0.0 <2.0.0"));
        assert!(npm_satisfies("2.0.0", "^1.0.0 || ^2.0.0"));
        assert!(npm_satisfies("1.5.0", "1.2.3 - 2.0.0"));
        assert!(npm_satisfies("1.2.0", "1.2"));
        assert!(npm_satisfies("1.2.3", "*"));
        assert!(is_exact_npm_version(Some("v1.2.3")));
        assert!(!is_exact_npm_version(Some("^1.2.3")));
        assert!(!is_exact_npm_version(None));
    }

    // -----------------------------------------------------------------
    // listConfiguredPackages
    // -----------------------------------------------------------------

    #[test]
    fn test_list_configured_packages_groups_and_flags() {
        let dirs = TestDirs::new();
        let local_pkg = dirs.cwd.join("local-pkg");
        make_local_package(&local_pkg);
        let runner = FakeRunner::ok();
        let mut manager = test_manager(&dirs, runner);
        manager.settings_manager.set_packages(vec![
            PackageSource::Source("npm:left-pad".to_string()),
            PackageSource::Filtered(PackageSourceFilter {
                source: lexical_relative(&dirs.agent_dir, &local_pkg)
                    .to_string_lossy()
                    .into_owned(),
                ..PackageSourceFilter::default()
            }),
        ]);
        manager
            .settings_manager
            .set_project_packages(vec![PackageSource::Source(
                "git:github.com/user/repo".to_string(),
            )])
            .unwrap();

        let packages = manager.list_configured_packages();
        assert_eq!(packages.len(), 3);
        assert_eq!(packages[0].source, "npm:left-pad");
        assert_eq!(packages[0].scope, SourceScope::User);
        assert!(!packages[0].filtered);
        // Not installed and no legacy global install: no path.
        assert_eq!(packages[0].installed_path, None);
        assert!(packages[1].filtered);
        assert_eq!(packages[1].installed_path, Some(local_pkg));
        assert_eq!(packages[2].scope, SourceScope::Project);
        assert_eq!(packages[2].source, "git:github.com/user/repo");
        assert_eq!(packages[2].installed_path, None);
    }

    #[test]
    fn test_list_configured_packages_skips_untrusted_project() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = test_manager_with(&dirs, runner, false, false);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:left-pad".to_string())]);

        let packages = manager.list_configured_packages();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].scope, SourceScope::User);
    }
}

#[cfg(test)]
mod update_tests {
    //! Port of the update-orchestration intent of
    //! `packages/coding-agent/test/package-manager.test.ts` (T14-W3):
    //! `update` / `updateConfiguredSources` / `checkForAvailableUpdates` /
    //! `buildNoMatchingPackageMessage` and the full `resolve()` (package +
    //! top-level + auto-discovered) backing `rpi config`.

    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirs {
        root: PathBuf,
        cwd: PathBuf,
        agent_dir: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let unique = format!(
                "rpi-pm-update-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let root = std::env::temp_dir().join(unique);
            let cwd = root.join("cwd");
            let agent_dir = root.join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            TestDirs {
                root,
                cwd,
                agent_dir,
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[derive(Debug, Clone)]
    struct RecordedCall {
        command: String,
        args: Vec<String>,
    }

    type CaptureHandler = Box<dyn Fn(&CommandRequest) -> Result<String, String> + Send + Sync>;

    struct FakeRunner {
        calls: Mutex<Vec<RecordedCall>>,
        handler: CaptureHandler,
    }

    impl FakeRunner {
        fn new(
            handler: impl Fn(&CommandRequest) -> Result<String, String> + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(FakeRunner {
                calls: Mutex::new(Vec::new()),
                handler: Box::new(handler),
            })
        }

        fn ok() -> Arc<Self> {
            Self::new(|_| Ok(String::new()))
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl PackageCommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> Result<(), String> {
            self.calls.lock().unwrap().push(RecordedCall {
                command: request.command.clone(),
                args: request.args.clone(),
            });
            (self.handler)(request).map(|_| ())
        }

        fn run_capture(&self, request: &CommandRequest) -> Result<String, String> {
            self.calls.lock().unwrap().push(RecordedCall {
                command: request.command.clone(),
                args: request.args.clone(),
            });
            (self.handler)(request)
        }
    }

    fn manager_with(
        dirs: &TestDirs,
        runner: Arc<dyn PackageCommandRunner>,
        offline: bool,
        project_trusted: bool,
    ) -> DefaultPackageManager {
        let settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            crate::core::settings_manager::SettingsManagerCreateOptions { project_trusted },
        );
        DefaultPackageManager::with_options(PackageManagerOptions {
            cwd: dirs.cwd.clone(),
            agent_dir: dirs.agent_dir.clone(),
            settings_manager,
            runner: Some(runner),
            offline: Some(offline),
            registry: None,
            builtin_extensions: Vec::new(),
        })
    }

    fn manager(dirs: &TestDirs, runner: Arc<dyn PackageCommandRunner>) -> DefaultPackageManager {
        manager_with(dirs, runner, false, true)
    }

    fn write_installed_npm(dirs: &TestDirs, name: &str, version: &str) {
        let dir = dirs.agent_dir.join("npm/node_modules").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            format!(r#"{{"name": "{name}", "version": "{version}"}}"#),
        )
        .unwrap();
    }

    fn install_calls(runner: &FakeRunner) -> Vec<RecordedCall> {
        runner
            .calls()
            .into_iter()
            .filter(|call| call.args.first().map(String::as_str) == Some("install"))
            .collect()
    }

    // ---- update() (package-manager.ts:1048-1137) ----

    #[test]
    fn test_update_without_packages_is_noop() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = manager(&dirs, runner.clone());
        manager.update(None).unwrap();
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn test_update_offline_skips_everything() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = manager_with(&dirs, runner.clone(), true, true);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        manager.update(None).unwrap();
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn test_update_unversioned_npm_installs_latest() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                return Ok(r#""1.2.3""#.to_string());
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        manager.update(None).unwrap();

        let installs = install_calls(&runner);
        assert_eq!(installs.len(), 1);
        assert!(installs[0].args.contains(&"foo@latest".to_string()));
        // Unversioned sources skip the version check (not installed →
        // shouldUpdate) but still consult npm view... no: not installed
        // short-circuits to true, so no `view` call is required. The
        // install must carry `--legacy-peer-deps` and the managed prefix.
        assert!(installs[0].args.contains(&"--legacy-peer-deps".to_string()));
        assert!(
            installs[0]
                .args
                .contains(&dirs.agent_dir.join("npm").to_string_lossy().into_owned())
        );
    }

    #[test]
    fn test_update_pinned_npm_is_skipped() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo@1.2.3".to_string())]);
        manager.update(None).unwrap();
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn test_update_up_to_date_npm_is_skipped() {
        let dirs = TestDirs::new();
        write_installed_npm(&dirs, "foo", "1.2.3");
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                return Ok(r#""1.2.3""#.to_string());
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        manager.update(None).unwrap();
        assert!(install_calls(&runner).is_empty());
    }

    #[test]
    fn test_update_outdated_ranged_npm_reinstalls_the_spec() {
        let dirs = TestDirs::new();
        write_installed_npm(&dirs, "foo", "1.0.0");
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                // Range resolution goes through maxSatisfying.
                return Ok(r#"["1.0.0", "1.2.0"]"#.to_string());
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo@^1.0.0".to_string())]);
        manager.update(None).unwrap();

        let installs = install_calls(&runner);
        assert_eq!(installs.len(), 1);
        // Versioned (range) sources reinstall the configured spec, not
        // `name@latest` (package-manager.ts:1162).
        assert!(installs[0].args.contains(&"foo@^1.0.0".to_string()));
    }

    #[test]
    fn test_update_npm_reports_actual_version_change_and_stale_metadata() {
        let changed_dirs = TestDirs::new();
        write_installed_npm(&changed_dirs, "foo", "1.0.0");
        let changed_root = changed_dirs.agent_dir.clone();
        let changed_runner =
            FakeRunner::new(
                move |request| match request.args.first().map(String::as_str) {
                    Some("view") => Ok(r#""1.2.0""#.to_string()),
                    Some("install") => {
                        let dir = changed_root.join("npm/node_modules/foo");
                        std::fs::create_dir_all(&dir).unwrap();
                        std::fs::write(
                            dir.join("package.json"),
                            r#"{"name":"foo","version":"1.2.0"}"#,
                        )
                        .unwrap();
                        Ok(String::new())
                    }
                    _ => Ok(String::new()),
                },
            );
        let mut changed = manager(&changed_dirs, changed_runner);
        changed
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        changed.set_progress_callback(Some(Box::new(move |event| {
            sink.lock().unwrap().push(event.clone());
        })));
        changed.update(None).unwrap();
        let events = events.lock().unwrap();
        assert!(events.iter().any(|event| {
            event.kind == ProgressKind::Result
                && event.message.as_deref() == Some("npm:foo 1.0.0 -> 1.2.0")
        }));
        drop(events);

        let stale_dirs = TestDirs::new();
        write_installed_npm(&stale_dirs, "foo", "1.0.0");
        let stale_runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                return Ok(r#""1.2.0""#.to_string());
            }
            Ok(String::new())
        });
        let mut stale = manager(&stale_dirs, stale_runner);
        stale
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        stale.set_progress_callback(Some(Box::new(move |event| {
            sink.lock().unwrap().push(event.clone());
        })));
        stale.update(None).unwrap();
        let events = events.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|event| event.kind == ProgressKind::Result)
        );
        assert!(events.iter().any(|event| {
            event.kind == ProgressKind::Progress
                && event
                    .message
                    .as_deref()
                    .is_some_and(|message| message.contains("registry metadata may be stale"))
        }));
    }

    #[test]
    fn test_update_npm_version_lookup_failure_still_installs() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                return Err("registry unavailable".to_string());
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo@^1.0".to_string())]);
        manager.update(None).unwrap();
        let installs = install_calls(&runner);
        assert_eq!(
            installs.len(),
            1,
            "lookup failure must still attempt install"
        );
        assert!(installs[0].args.contains(&"foo@^1.0".to_string()));
    }

    #[test]
    fn test_update_git_reconciles_existing_clone() {
        let dirs = TestDirs::new();
        let clone_dir = dirs.agent_dir.join("git/github.com/user/repo");
        std::fs::create_dir_all(&clone_dir).unwrap();
        let runner = FakeRunner::new(|request| {
            let args: Vec<&str> = request.args.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["rev-parse", "--abbrev-ref", "@{upstream}"] => Ok("origin/main".to_string()),
                ["rev-parse", "@{upstream}"] => Ok("newhead".to_string()),
                ["rev-parse", "HEAD"] => Ok("oldhead".to_string()),
                _ => Ok(String::new()),
            }
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                "git:github.com/user/repo".to_string(),
            )]);
        manager.update(None).unwrap();

        let calls = runner.calls();
        let fetch = calls
            .iter()
            .find(|call| {
                call.command == "git" && call.args.first().map(String::as_str) == Some("fetch")
            })
            .expect("git fetch");
        assert!(
            fetch
                .args
                .contains(&"+refs/heads/main:refs/remotes/origin/main".to_string())
        );
        // HEAD moved → hard reset + clean + dependency install
        // (ensure_git_ref, package-manager.ts:1863-1889).
        assert!(
            calls
                .iter()
                .any(|call| call.args.first().map(String::as_str) == Some("reset"))
        );
        assert!(
            calls
                .iter()
                .any(|call| call.args.first().map(String::as_str) == Some("clean"))
        );
    }

    #[test]
    fn test_update_pinned_git_ref_still_reconciles() {
        // Pinned git refs are configured checkout targets: update
        // reconciles the clone (`fetch origin <ref>` + reset to
        // FETCH_HEAD) instead of skipping (package-manager.ts:1096-1098).
        let dirs = TestDirs::new();
        let clone_dir = dirs.agent_dir.join("git/github.com/user/repo");
        std::fs::create_dir_all(&clone_dir).unwrap();
        let runner = FakeRunner::new(|request| {
            let args: Vec<&str> = request.args.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["rev-parse", "FETCH_HEAD"] => Ok("b".repeat(40)),
                ["rev-parse", "HEAD"] => Ok("a".repeat(40)),
                _ => Ok(String::new()),
            }
        });
        let mut manager = manager(&dirs, runner.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                "git:github.com/user/repo#v1.0".to_string(),
            )]);
        manager.update(None).unwrap();

        let calls = runner.calls();
        let fetch = calls
            .iter()
            .find(|call| {
                call.command == "git" && call.args.first().map(String::as_str) == Some("fetch")
            })
            .expect("git fetch");
        assert_eq!(
            fetch.args,
            vec![
                "fetch".to_string(),
                "origin".to_string(),
                "v1.0".to_string()
            ]
        );
        assert!(
            calls
                .iter()
                .any(|call| call.args.first().map(String::as_str) == Some("reset"))
        );
    }

    #[test]
    fn test_update_with_source_matches_by_identity() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                return Ok(r#""1.2.3""#.to_string());
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner.clone());
        manager.settings_manager.set_packages(vec![
            PackageSource::Source("npm:foo".to_string()),
            PackageSource::Source("npm:bar".to_string()),
        ]);
        manager.update(Some("npm:foo")).unwrap();

        let installs = install_calls(&runner);
        assert_eq!(installs.len(), 1);
        assert!(installs[0].args.contains(&"foo@latest".to_string()));
        assert!(!installs[0].args.iter().any(|arg| arg.contains("bar")));
    }

    #[test]
    fn test_update_no_matching_package_message_and_suggestions() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = manager(&dirs, runner);
        manager.settings_manager.set_packages(vec![
            PackageSource::Source("npm:foo".to_string()),
            PackageSource::Source("git:github.com/user/repo#v1".to_string()),
        ]);

        let error = manager.update(Some("nope")).unwrap_err();
        assert_eq!(error, "No matching package found for nope");

        // npm name / spec shorthand suggests the configured source
        // (findSuggestedConfiguredSource, package-manager.ts:1393-1416).
        let error = manager.update(Some("foo")).unwrap_err();
        assert_eq!(
            error,
            "No matching package found for foo. Did you mean npm:foo?"
        );
        // git host/path[@ref] shorthand.
        let error = manager.update(Some("github.com/user/repo")).unwrap_err();
        assert_eq!(
            error,
            "No matching package found for github.com/user/repo. Did you mean git:github.com/user/repo#v1?"
        );
        let error = manager.update(Some("github.com/user/repo@v1")).unwrap_err();
        assert!(error.contains("Did you mean git:github.com/user/repo#v1?"));
    }

    // ---- checkForAvailableUpdates (package-manager.ts:1175-1238) ----

    #[test]
    fn test_check_for_available_updates_npm() {
        let dirs = TestDirs::new();
        write_installed_npm(&dirs, "foo", "1.0.0");
        write_installed_npm(&dirs, "bar", "2.0.0");
        let runner = FakeRunner::new(|request| {
            if request.args.first().map(String::as_str) == Some("view") {
                let spec = request.args[1].as_str();
                return match spec {
                    "foo" => Ok(r#""1.1.0""#.to_string()),
                    _ => Ok(r#""2.0.0""#.to_string()),
                };
            }
            Ok(String::new())
        });
        let mut manager = manager(&dirs, runner);
        manager.settings_manager.set_packages(vec![
            PackageSource::Source("npm:foo".to_string()),
            PackageSource::Source("npm:bar".to_string()),
            PackageSource::Source("npm:pinned@1.0.0".to_string()),
            PackageSource::Source("npm:not-installed".to_string()),
        ]);

        let updates = manager.check_for_available_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source, "npm:foo");
        assert_eq!(updates[0].display_name, "foo");
        assert_eq!(updates[0].kind, PackageUpdateKind::Npm);
        assert_eq!(updates[0].scope, SourceScope::User);
    }

    #[test]
    fn test_check_for_available_updates_git() {
        let dirs = TestDirs::new();
        let clone_dir = dirs.agent_dir.join("git/github.com/user/repo");
        std::fs::create_dir_all(&clone_dir).unwrap();
        let runner = FakeRunner::new(|request| {
            let args: Vec<&str> = request.args.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["rev-parse", "HEAD"] => Ok("a".repeat(40)),
                ["rev-parse", "--abbrev-ref", "@{upstream}"] => Ok("origin/main".to_string()),
                ["ls-remote", "origin", "refs/heads/main"] => {
                    Ok(format!("{}\trefs/heads/main", "b".repeat(40)))
                }
                _ => Ok(String::new()),
            }
        });
        let mut manager = manager(&dirs, runner);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(
                "git:github.com/user/repo".to_string(),
            )]);

        let updates = manager.check_for_available_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].display_name, "github.com/user/repo");
        assert_eq!(updates[0].kind, PackageUpdateKind::Git);
    }

    #[test]
    fn test_check_for_available_updates_offline_is_empty() {
        let dirs = TestDirs::new();
        let runner = FakeRunner::ok();
        let mut manager = manager_with(&dirs, runner.clone(), true, true);
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
        assert_eq!(manager.check_for_available_updates().unwrap(), vec![]);
        assert!(runner.calls().is_empty());
    }

    // ---- run_with_concurrency (package-manager.ts:1646-1668) ----

    #[test]
    fn test_run_with_concurrency_preserves_order_and_limits() {
        use std::sync::atomic::AtomicUsize;
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let tasks: Vec<_> = (0..16)
            .map(|index| {
                let in_flight = Arc::clone(&in_flight);
                let max_seen = Arc::clone(&max_seen);
                move || {
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(current, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    Ok(index * 2)
                }
            })
            .collect();
        let results = run_with_concurrency(tasks, 4).unwrap();
        assert_eq!(results, (0..16).map(|i| i * 2).collect::<Vec<_>>());
        assert!(max_seen.load(Ordering::SeqCst) <= 4);
    }

    #[test]
    fn test_run_with_concurrency_returns_first_error() {
        let tasks: Vec<Box<dyn FnOnce() -> Result<i32, String> + Send>> = vec![
            Box::new(|| Ok(1)),
            Box::new(|| Err("boom".to_string())),
            Box::new(|| Ok(3)),
        ];
        let error = run_with_concurrency(tasks, 2).unwrap_err();
        assert_eq!(error, "boom");
    }

    // ---- resolve_all (package-manager.ts:901-953 full form) ----

    fn write_skill(dir: &Path, name: &str) -> PathBuf {
        let skill = dir.join(name);
        std::fs::create_dir_all(&skill).unwrap();
        let file = skill.join("SKILL.md");
        std::fs::write(&file, "---\nname: x\n---\n").unwrap();
        file
    }

    #[test]
    fn test_resolve_all_includes_auto_discovered_with_enabled_flags() {
        let dirs = TestDirs::new();
        let user_skill = write_skill(&dirs.agent_dir.join("skills"), "foo");
        write_skill(&dirs.cwd.join(".rpi/skills"), "bar");

        // Untrusted: project auto-discovery is skipped.
        let runner = FakeRunner::ok();
        let manager = manager_with(&dirs, runner.clone(), false, false);
        let resolved = manager.resolve_all(None).unwrap();
        assert_eq!(resolved.skills.len(), 1);
        assert_eq!(resolved.skills[0].path, user_skill);
        assert_eq!(resolved.skills[0].metadata.source, "auto");
        assert_eq!(resolved.skills[0].metadata.origin, SourceOrigin::TopLevel);
        assert_eq!(resolved.skills[0].metadata.scope, SourceScope::User);
        assert_eq!(
            resolved.skills[0].metadata.base_dir.as_deref(),
            Some(dirs.agent_dir.as_path())
        );
        assert!(resolved.skills[0].enabled);

        // Trusted: the project skill joins (project scope).
        let manager = manager_with(&dirs, runner, false, true);
        let resolved = manager.resolve_all(None).unwrap();
        assert_eq!(resolved.skills.len(), 2);
        let project = resolved
            .skills
            .iter()
            .find(|entry| entry.metadata.scope == SourceScope::Project)
            .expect("project skill");
        assert!(project.path.ends_with("bar/SKILL.md"));
    }

    #[test]
    fn test_resolve_all_settings_entries_outrank_auto_and_carry_patterns() {
        let dirs = TestDirs::new();
        let user_skill = write_skill(&dirs.agent_dir.join("skills"), "foo");
        let runner = FakeRunner::ok();
        let mut manager = manager_with(&dirs, runner, false, false);
        // A plain settings entry plus a disable pattern for the same file:
        // the settings ("local") entry outranks the auto-discovered copy.
        manager
            .settings_manager
            .set_skill_paths(vec!["skills".to_string(), "-skills/foo".to_string()]);

        let resolved = manager.resolve_all(None).unwrap();
        let entries: Vec<&ResolvedResource> = resolved
            .skills
            .iter()
            .filter(|entry| entry.path == user_skill)
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].metadata.source, "local");
        assert!(!entries[0].enabled);
    }

    #[test]
    fn test_resolve_all_includes_package_slice_with_metadata() {
        let dirs = TestDirs::new();
        let package_root = dirs.cwd.join("pkg");
        std::fs::create_dir_all(package_root.join("themes")).unwrap();
        std::fs::write(package_root.join("themes/nord.json"), "{}").unwrap();
        let runner = FakeRunner::ok();
        let mut manager = manager(&dirs, runner);
        // Absolute local source (a relative one resolves against the user
        // scope base dir, not the cwd).
        let source = package_root.to_string_lossy().into_owned();
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(source.clone())]);

        let resolved = manager.resolve_all(None).unwrap();
        assert_eq!(resolved.themes.len(), 1);
        let theme = &resolved.themes[0];
        assert_eq!(theme.metadata.origin, SourceOrigin::Package);
        assert_eq!(theme.metadata.source, source);
        assert_eq!(theme.metadata.scope, SourceScope::User);
        assert_eq!(
            theme.metadata.base_dir.as_deref(),
            Some(package_root.as_path())
        );
        assert!(theme.enabled);
    }

    // V16-13 FR-A/B (package-manager.ts:970-988 @ 4259686d9): builtins are
    // appended after every other resource; project `+/-/!` overrides win
    // over the global `extensions` setting.
    fn builtin_manager(
        dirs: &TestDirs,
        runner: Arc<dyn PackageCommandRunner>,
        project_trusted: bool,
    ) -> DefaultPackageManager {
        let mut manager = manager_with(dirs, runner, false, project_trusted);
        manager.builtin_extensions = vec![
            "llama.cpp".to_string(),
            "codemode".to_string(),
            "tool-search".to_string(),
            "mcp".to_string(),
        ];
        manager
    }

    fn builtin_states(manager: &DefaultPackageManager) -> Vec<(String, bool, SourceScope)> {
        manager
            .resolve_all(None)
            .unwrap()
            .extensions
            .into_iter()
            .filter(|entry| entry.path.to_string_lossy().starts_with("builtin:"))
            .map(|entry| {
                (
                    entry.path.to_string_lossy().into_owned(),
                    entry.enabled,
                    entry.metadata.scope,
                )
            })
            .collect()
    }

    #[test]
    fn test_builtin_extensions_default_enabled_and_appended_last() {
        let dirs = TestDirs::new();
        let manager = builtin_manager(&dirs, FakeRunner::ok(), true);
        let resolved = manager.resolve_all(None).unwrap();
        assert_eq!(
            resolved.extensions.last().unwrap().path,
            PathBuf::from("builtin:mcp")
        );
        assert_eq!(
            builtin_states(&manager),
            [
                ("builtin:llama.cpp".to_string(), true, SourceScope::User),
                ("builtin:codemode".to_string(), true, SourceScope::User),
                ("builtin:tool-search".to_string(), true, SourceScope::User),
                ("builtin:mcp".to_string(), true, SourceScope::User),
            ]
        );
    }

    #[test]
    fn test_builtin_global_minus_disables_user_scope() {
        let dirs = TestDirs::new();
        let mut manager = builtin_manager(&dirs, FakeRunner::ok(), true);
        manager
            .settings_manager
            .set_extension_paths(vec!["-builtin:mcp".to_string()]);
        let states = builtin_states(&manager);
        assert_eq!(
            states
                .iter()
                .find(|state| state.0 == "builtin:mcp")
                .cloned(),
            Some(("builtin:mcp".to_string(), false, SourceScope::User))
        );
    }

    #[test]
    fn test_builtin_project_plus_overrides_global_minus() {
        let dirs = TestDirs::new();
        let mut manager = builtin_manager(&dirs, FakeRunner::ok(), true);
        manager
            .settings_manager
            .set_extension_paths(vec!["-builtin:mcp".to_string()]);
        manager
            .settings_manager
            .set_project_extension_paths(vec!["+builtin:mcp".to_string()])
            .unwrap();
        let states = builtin_states(&manager);
        assert_eq!(
            states
                .iter()
                .find(|state| state.0 == "builtin:mcp")
                .cloned(),
            Some(("builtin:mcp".to_string(), true, SourceScope::Project))
        );
    }

    #[test]
    fn test_builtin_project_minus_wins_over_global_default() {
        let dirs = TestDirs::new();
        let mut manager = builtin_manager(&dirs, FakeRunner::ok(), true);
        manager
            .settings_manager
            .set_project_extension_paths(vec!["-builtin:mcp".to_string()])
            .unwrap();
        let states = builtin_states(&manager);
        assert_eq!(
            states
                .iter()
                .find(|state| state.0 == "builtin:mcp")
                .cloned(),
            Some(("builtin:mcp".to_string(), false, SourceScope::Project))
        );
    }

    #[test]
    fn test_builtin_package_slice_resolve_includes_builtins() {
        let dirs = TestDirs::new();
        let manager = builtin_manager(&dirs, FakeRunner::ok(), true);
        let resolved = manager.resolve(None).unwrap();
        let paths: Vec<String> = resolved
            .extensions
            .iter()
            .filter(|entry| entry.path.to_string_lossy().starts_with("builtin:"))
            .map(|entry| entry.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            paths,
            [
                "builtin:llama.cpp",
                "builtin:codemode",
                "builtin:tool-search",
                "builtin:mcp"
            ]
        );
    }
}

#[cfg(test)]
mod registry_tests {
    //! Rpi-specific (extension-distribution design §7, no upstream
    //! counterpart): registry/`github:` source parsing, install with the
    //! L0 confirmation gate, index- vs sidecar-anchored integrity, mirror
    //! fallback, remove/update/list wiring and offline behavior. The HTTP
    //! layer is a scripted [`RegistryTransport`] fake — no network.

    use super::*;
    use crate::core::extension_registry::GITHUB_INSTALL_MARKER_FILE;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDirs {
        root: PathBuf,
        cwd: PathBuf,
        agent_dir: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let unique = format!(
                "rpi-pm-registry-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            );
            let root = std::env::temp_dir().join(unique);
            let cwd = root.join("cwd");
            let agent_dir = root.join("agent");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&agent_dir).unwrap();
            TestDirs {
                root,
                cwd,
                agent_dir,
            }
        }
    }

    impl Drop for TestDirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Any spawned process is a bug in these tests.
    struct NoSpawnRunner;

    impl PackageCommandRunner for NoSpawnRunner {
        fn run(&self, _request: &CommandRequest) -> Result<(), String> {
            Err("unexpected command".to_string())
        }
        fn run_capture(&self, _request: &CommandRequest) -> Result<String, String> {
            Err("unexpected command".to_string())
        }
    }

    /// Scripted transport: exact-URL map, `HTTP 404` for anything else.
    struct MapTransport {
        responses: Mutex<HashMap<String, Vec<u8>>>,
        calls: Mutex<Vec<String>>,
    }

    impl MapTransport {
        fn new() -> Arc<Self> {
            Arc::new(MapTransport {
                responses: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn insert(&self, url: &str, body: Vec<u8>) {
            self.responses.lock().unwrap().insert(url.to_string(), body);
        }

        fn remove(&self, url: &str) {
            self.responses.lock().unwrap().remove(url);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl RegistryTransport for MapTransport {
        fn get(&self, url: &str, _timeout: Duration) -> Result<Vec<u8>, String> {
            self.calls.lock().unwrap().push(url.to_string());
            match self.responses.lock().unwrap().get(url) {
                Some(body) => Ok(body.clone()),
                None => Err("request failed: HTTP 404".to_string()),
            }
        }
    }

    const REGISTRY_BASE: &str = "https://registry.test";

    fn registry_manager(
        dirs: &TestDirs,
        transport: Arc<MapTransport>,
        confirm: Option<InstallConfirmCallback>,
        offline: bool,
        project_trusted: bool,
    ) -> DefaultPackageManager {
        let settings_manager = SettingsManager::create(
            &dirs.cwd,
            Some(&dirs.agent_dir),
            crate::core::settings_manager::SettingsManagerCreateOptions { project_trusted },
        );
        let mut manager = DefaultPackageManager::with_options(PackageManagerOptions {
            cwd: dirs.cwd.clone(),
            agent_dir: dirs.agent_dir.clone(),
            settings_manager,
            runner: Some(Arc::new(NoSpawnRunner)),
            offline: Some(offline),
            registry: Some(RegistryChannel {
                base_url: Some(REGISTRY_BASE.to_string()),
                transport,
            }),
            builtin_extensions: Vec::new(),
        });
        // These tests pin the Unix landing explicitly (KI-22): in-place
        // activation behind no load preflight. On Windows the platform
        // default is generational activation behind a child-process
        // preflight that needs the real `rpi` executable — inside a lib test
        // `current_exe()` is the test harness, and this module forbids
        // spawned processes anyway. The generational tests below opt in.
        manager.set_extension_activation(
            crate::core::windows_update::generations::ExtensionActivation::InPlace,
        );
        manager.set_extension_preflight(crate::core::windows_update::preflight::accept_all());
        manager.set_install_confirm_callback(confirm);
        manager
    }

    fn manager_ok(dirs: &TestDirs, transport: Arc<MapTransport>) -> DefaultPackageManager {
        registry_manager(dirs, transport, Some(Box::new(|_| true)), false, true)
    }

    /// Build a `.rpix` (gzipped tar, flat root, coreutils SHA256SUMS).
    fn build_rpix(name: &str, version: &str, native: bool, files: &[(&str, &[u8])]) -> Vec<u8> {
        build_rpix_with_manifest(name, version, native, files, "")
    }

    /// [`build_rpix`] with extra manifest members (e.g. `defaultSettings`).
    /// `manifest_extra` must start with a comma when non-empty.
    fn build_rpix_with_manifest(
        name: &str,
        version: &str,
        native: bool,
        files: &[(&str, &[u8])],
        manifest_extra: &str,
    ) -> Vec<u8> {
        let carrier = if native {
            format!(r#","native":"lib{name}.so""#)
        } else {
            format!(r#","wasm":"dist/{name}.wasm""#)
        };
        let manifest = format!(
            r#"{{"name":"{name}","version":"{version}"{carrier},"capabilities":["tools"],"rpiAbi":1{manifest_extra}}}"#
        );
        let mut all: Vec<(String, Vec<u8>)> =
            vec![("rpi-extension.json".to_string(), manifest.into_bytes())];
        for (path, content) in files {
            all.push((path.to_string(), content.to_vec()));
        }
        let sums = all
            .iter()
            .map(|(path, content)| format!("{}  {path}\n", sha256_hex(content)))
            .collect::<String>();
        all.push(("SHA256SUMS".to_string(), sums.into_bytes()));
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for (path, content) in &all {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, path, &content[..])
                .unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// A §5.2 index document with a single native version whose artifact
    /// targets this build's target triple.
    fn native_index_json(name: &str, repo: &str, version: &str, sha256: &str) -> String {
        let target = config::build_target().expect("cargo build injects the target");
        serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": repo,
            "author": "acme",
            "kind": "native",
            "versions": [{
                "version": version,
                "rpiAbi": 1,
                "capabilities": ["tools"],
                "artifacts": [{
                    "target": target,
                    "file": format!("{name}-{version}-{target}.rpix"),
                    "sha256": sha256,
                    "release": format!("v{version}"),
                }]
            }]
        })
        .to_string()
    }

    fn wasm_index_json(name: &str, repo: &str, version: &str, sha256: &str) -> String {
        serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": repo,
            "kind": "wasm",
            "versions": [{
                "version": version,
                "rpiAbi": 1,
                "capabilities": [],
                "artifacts": [{
                    "target": null,
                    "file": format!("{name}-{version}.rpix"),
                    "sha256": sha256,
                    "release": format!("v{version}"),
                }]
            }]
        })
        .to_string()
    }

    /// Serve an index + its artifact over the fake transport; returns the
    /// artifact bytes and the GitHub-direct download URL.
    fn serve_registry_extension(
        transport: &MapTransport,
        name: &str,
        version: &str,
        native: bool,
    ) -> (Vec<u8>, String) {
        let archive = build_rpix(name, version, native, &[]);
        serve_registry_archive(transport, name, version, archive, native)
    }

    fn serve_registry_archive(
        transport: &MapTransport,
        name: &str,
        version: &str,
        archive: Vec<u8>,
        native: bool,
    ) -> (Vec<u8>, String) {
        let repo = format!("acme/{name}");
        let target = config::build_target().unwrap();
        let file = if native {
            format!("{name}-{version}-{target}.rpix")
        } else {
            format!("{name}-{version}.rpix")
        };
        let index = if native {
            native_index_json(name, &repo, version, &sha256_hex(&archive))
        } else {
            wasm_index_json(name, &repo, version, &sha256_hex(&archive))
        };
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            index.into_bytes(),
        );
        let download =
            extension_registry::github_download_url("acme", name, &format!("v{version}"), &file);
        transport.insert(&download, archive.clone());
        (archive, download)
    }

    fn settings_packages(dirs: &TestDirs) -> String {
        std::fs::read_to_string(dirs.agent_dir.join("settings.json")).unwrap_or_default()
    }

    // ---- parse_source forms (design §7.1) ----

    #[test]
    fn test_parse_source_registry_and_github_forms() {
        // Bare name and name@range → Registry.
        let ParsedSource::Registry(registry) = parse_source("subagents") else {
            panic!("expected registry source");
        };
        assert_eq!(registry.name, "subagents");
        assert_eq!(registry.range, None);
        let ParsedSource::Registry(registry) = parse_source("subagents@^0.2") else {
            panic!("expected registry source");
        };
        assert_eq!(registry.range.as_deref(), Some("^0.2"));

        // Local paths keep their meaning: `.`/`/` shapes, and an existing
        // bare directory (`src` exists in the crate root, the cargo test
        // cwd).
        assert!(matches!(
            parse_source("./subagents"),
            ParsedSource::Local(_)
        ));
        assert!(matches!(parse_source("foo/bar"), ParsedSource::Local(_)));
        assert!(matches!(parse_source("src"), ParsedSource::Local(_)));
        // A bare name with an invalid range tail stays local.
        assert!(matches!(
            parse_source("subagents@bogus"),
            ParsedSource::Local(_)
        ));

        // github: release-artifact sources.
        let ParsedSource::GithubRelease(github) = parse_source("github:acme/tools") else {
            panic!("expected github release source");
        };
        assert_eq!(github.owner, "acme");
        assert_eq!(github.repo, "tools");
        assert_eq!(github.tag, None);
        let ParsedSource::GithubRelease(github) = parse_source("github:acme/tools@v1.2.3") else {
            panic!("expected github release source");
        };
        assert_eq!(github.tag.as_deref(), Some("v1.2.3"));
        // Malformed github: falls back to local (install errors naturally).
        assert!(matches!(
            parse_source("github:acme"),
            ParsedSource::Local(_)
        ));

        // Existing channels are untouched.
        assert!(matches!(parse_source("npm:foo"), ParsedSource::Npm(_)));
        assert!(matches!(
            parse_source("git:github.com/user/repo"),
            ParsedSource::Git(_)
        ));
        assert!(matches!(
            parse_source("https://github.com/user/repo"),
            ParsedSource::Git(_)
        ));
    }

    #[test]
    fn test_registry_identity_and_match_keys() {
        let dirs = TestDirs::new();
        let manager = manager_ok(&dirs, MapTransport::new());
        assert_eq!(
            manager.get_package_identity("subagents@^0.2", None),
            "registry:subagents"
        );
        assert_eq!(
            manager.get_package_identity("github:Acme/Tools@v1.0.0", None),
            "github:acme/tools"
        );
        // The range never takes part in matching (npm semantics alike).
        assert!(manager.package_sources_match(
            &PackageSource::Source("subagents".to_string()),
            "subagents@~0.2",
            SourceScope::User,
        ));
        assert!(manager.package_sources_match(
            &PackageSource::Source("github:acme/tools".to_string()),
            "github:acme/tools@v1.0.0",
            SourceScope::User,
        ));
    }

    // ---- registry install (design §7.2) ----

    #[test]
    fn test_install_registry_native_with_confirmation() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let (_archive, _url) = serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let confirmed = Arc::new(Mutex::new(Vec::new()));
        let seen = confirmed.clone();
        let mut manager = registry_manager(
            &dirs,
            transport,
            Some(Box::new(move |info: &ExtensionInstallInfo| {
                seen.lock().unwrap().push((
                    info.name.clone(),
                    info.version.clone(),
                    info.kind,
                    info.capabilities.clone(),
                ));
                true
            })),
            false,
            true,
        );
        manager
            .install_and_persist("subagents@^0.2", false)
            .unwrap();

        // Materialized into the global discovery root (design §3.3).
        let dir = dirs.agent_dir.join("extensions/subagents");
        assert!(dir.join("rpi-extension.json").is_file());
        assert!(dir.join("SHA256SUMS").is_file());
        // The source string persists verbatim.
        assert!(settings_packages(&dirs).contains("subagents@^0.2"));
        // The confirmation gate saw the native kind + capabilities table.
        let seen = confirmed.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "subagents");
        assert_eq!(seen[0].1, "0.2.0");
        assert_eq!(seen[0].2, ExtensionKind::Native);
        assert_eq!(seen[0].3, vec!["tools".to_string()]);
        // `list` resolves the installed path.
        assert_eq!(
            manager.get_installed_path("subagents", SourceScope::User),
            Some(dir)
        );
    }

    /// Extension-distribution §4 `defaultSettings`: a fresh install seeds
    /// absent top-level settings keys (issue #2) while preserving unrelated
    /// and user-provided values.
    #[test]
    fn test_install_applies_manifest_default_settings() {
        let defaults = r#","defaultSettings":{"statusLine":{"type":"items","items":["live-output-tokens"]},"extensionOwned":{"enabled":true}}"#;
        let archive = build_rpix_with_manifest("ext-defaults", "0.1.0", true, &[], defaults);

        // Fresh environment: both keys are inserted.
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_archive(&transport, "ext-defaults", "0.1.0", archive.clone(), true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-defaults", false).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert_eq!(installed["statusLine"]["type"], "items");
        assert_eq!(
            installed["statusLine"]["items"],
            serde_json::json!(["live-output-tokens"])
        );
        assert_eq!(installed["extensionOwned"]["enabled"], true);
        assert!(
            installed["packages"]
                .as_array()
                .is_some_and(|packages| packages.iter().any(|pkg| pkg == "ext-defaults")),
            "package source still persisted"
        );

        // Existing user values win untouched.
        let dirs = TestDirs::new();
        std::fs::write(
            dirs.agent_dir.join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"echo hi"},"extensionOwned":{"enabled":false},"keep":1}"#,
        )
        .unwrap();
        let transport = MapTransport::new();
        serve_registry_archive(&transport, "ext-defaults", "0.1.0", archive, true);
        let mut manager = manager_ok(&dirs, transport);
        manager.install_and_persist("ext-defaults", false).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert_eq!(installed["statusLine"]["type"], "command");
        assert_eq!(installed["statusLine"]["command"], "echo hi");
        assert_eq!(installed["extensionOwned"]["enabled"], false);
        assert_eq!(installed["keep"], 1);
    }

    /// Extension-distribution §4: an update migrates only the defaults whose
    /// per-key migration version increases. Legacy rc installs have no
    /// migration marker even when they already carry `defaultSettings`; once
    /// migrated, deleting a key remains a durable opt-out on later updates.
    #[test]
    fn test_update_migrates_manifest_default_settings_only_once() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let mut manager = manager_ok(&dirs, transport.clone());
        let name = "ext-defaults";
        let defaults = r#","defaultSettings":{"statusLine":{"type":"items","items":["live-total-tokens","live-output-rate"]},"extensionOwned":{"enabled":true}}"#;
        let migration = r#","defaultSettingsMigration":{"statusLine":1}"#;

        let archive = build_rpix(name, "0.1.0", true, &[]);
        serve_registry_archive(&transport, name, "0.1.0", archive, true);
        manager.install_and_persist(name, false).unwrap();

        // An affected rc.4 installation already has defaults but no migration
        // marker, and its update path never wrote statusLine.
        let archive = build_rpix_with_manifest(name, "0.2.0", true, &[], defaults);
        serve_registry_archive(&transport, name, "0.2.0", archive, true);
        manager.update(None).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert!(installed.get("statusLine").is_none());

        // The fixed manifest introduces statusLine's migration version. Only
        // that declared key is seeded; unrelated defaults stay install-only.
        let fixed = format!("{defaults}{migration}");
        let archive = build_rpix_with_manifest(name, "0.3.0", true, &[], &fixed);
        serve_registry_archive(&transport, name, "0.3.0", archive, true);
        manager.update(None).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert_eq!(installed["statusLine"]["type"], "items");
        assert_eq!(
            installed["statusLine"]["items"],
            serde_json::json!(["live-total-tokens", "live-output-rate"])
        );
        assert!(installed.get("extensionOwned").is_none());

        // The next update has the same migration version. Deleting statusLine
        // is an explicit opt-out and must not be undone.
        let path = dirs.agent_dir.join("settings.json");
        let mut installed: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("settings")).expect("json");
        installed.as_object_mut().unwrap().remove("statusLine");
        std::fs::write(&path, serde_json::to_string_pretty(&installed).unwrap()).unwrap();
        let archive = build_rpix_with_manifest(name, "0.4.0", true, &[], &fixed);
        serve_registry_archive(&transport, name, "0.4.0", archive, true);
        manager.update(None).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert!(installed.get("statusLine").is_none());

        // A newly versioned key migrates independently without re-enabling
        // statusLine.
        let later = r#","defaultSettings":{"statusLine":{"type":"items"},"laterDefault":{"enabled":true}},"defaultSettingsMigration":{"statusLine":1,"laterDefault":1}"#;
        let archive = build_rpix_with_manifest(name, "0.5.0", true, &[], later);
        serve_registry_archive(&transport, name, "0.5.0", archive, true);
        manager.update(None).unwrap();
        let installed: Value =
            serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
        assert!(installed.get("statusLine").is_none());
        assert_eq!(installed["laterDefault"]["enabled"], true);
    }

    #[test]
    fn test_update_migration_preserves_existing_values_and_project_scope() {
        let defaults = r#","defaultSettings":{"statusLine":{"type":"items"}}"#;
        let fixed = r#","defaultSettings":{"statusLine":{"type":"items"}},"defaultSettingsMigration":{"statusLine":1}"#;
        for initial in [
            serde_json::json!({"type": "command", "command": "echo hi"}),
            Value::Null,
        ] {
            let dirs = TestDirs::new();
            let initial_document = if initial.is_null() {
                serde_json::json!({})
            } else {
                serde_json::json!({"statusLine": initial.clone()})
            };
            std::fs::write(
                dirs.agent_dir.join("settings.json"),
                serde_json::to_string(&initial_document).unwrap(),
            )
            .unwrap();
            let transport = MapTransport::new();
            let archive = build_rpix_with_manifest("ext-defaults", "0.2.0", true, &[], defaults);
            serve_registry_archive(&transport, "ext-defaults", "0.2.0", archive, true);
            let mut manager = manager_ok(&dirs, transport.clone());
            manager.install_and_persist("ext-defaults", false).unwrap();
            if initial.is_null() {
                // Runtime validation rejects null at load, but the defaults
                // writer must preserve an existing on-disk null without
                // replacing it or rewriting unrelated settings.
                let path = dirs.agent_dir.join("settings.json");
                let mut on_disk: Value = serde_json::from_str(
                    &std::fs::read_to_string(&path).expect("settings before null injection"),
                )
                .expect("settings json");
                on_disk["statusLine"] = Value::Null;
                std::fs::write(&path, serde_json::to_string(&on_disk).unwrap()).unwrap();
            }
            let archive = build_rpix_with_manifest("ext-defaults", "0.3.0", true, &[], fixed);
            serve_registry_archive(&transport, "ext-defaults", "0.3.0", archive, true);
            manager.update(None).unwrap();
            let installed: Value =
                serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
            assert_eq!(installed["statusLine"], initial);
        }

        // Project-local updates never write the global defaults, even when a
        // migration version increases.
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let archive = build_rpix_with_manifest("ext-defaults", "0.2.0", true, &[], defaults);
        serve_registry_archive(&transport, "ext-defaults", "0.2.0", archive, true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-defaults", true).unwrap();
        let archive = build_rpix_with_manifest("ext-defaults", "0.3.0", true, &[], fixed);
        serve_registry_archive(&transport, "ext-defaults", "0.3.0", archive, true);
        manager.update(None).unwrap();
        let global =
            std::fs::read_to_string(dirs.agent_dir.join("settings.json")).unwrap_or_default();
        assert!(!global.contains("statusLine"), "{global}");
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.cwd.join(".rpi/extensions/ext-defaults")
            )
            .as_deref(),
            Some("0.3.0")
        );
    }

    #[test]
    fn test_install_registry_native_refused_without_confirmation() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        // No confirm callback = non-interactive without --yes.
        let mut manager = registry_manager(&dirs, transport, None, false, true);
        let error = manager.install_and_persist("subagents", false).unwrap_err();
        assert!(error.contains("--yes"), "{error}");
        assert!(!dirs.agent_dir.join("extensions/subagents").exists());
        assert!(!settings_packages(&dirs).contains("subagents"));
    }

    #[test]
    fn test_install_registry_wasm_needs_no_confirmation() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "smartfetch", "1.0.0", false);
        let mut manager = registry_manager(&dirs, transport, None, false, true);
        manager.install_and_persist("smartfetch", false).unwrap();
        assert!(
            dirs.agent_dir
                .join("extensions/smartfetch/rpi-extension.json")
                .is_file()
        );
    }

    #[test]
    fn test_install_registry_checksum_mismatch_aborts_without_mirror() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let (archive, download) = serve_registry_extension(&transport, "subagents", "0.2.0", true);
        // Corrupt the index-pinned sha256.
        let index = native_index_json("subagents", "acme/subagents", "0.2.0", &"0".repeat(64));
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, "subagents"),
            index.into_bytes(),
        );
        // The mirror would serve the good bytes — it must not be tried.
        let mirror = extension_registry::mirror_download_url(
            REGISTRY_BASE,
            "acme",
            "subagents",
            "v0.2.0",
            download.rsplit('/').next().unwrap(),
        );
        transport.insert(&mirror, archive);
        let mut manager = registry_manager(
            &dirs,
            transport.clone(),
            Some(Box::new(|_| true)),
            false,
            true,
        );
        let error = manager.install_and_persist("subagents", false).unwrap_err();
        assert!(error.contains("Integrity check failed"), "{error}");
        let calls = transport.calls();
        assert!(calls.contains(&download), "calls: {calls:?}");
        assert!(!calls.contains(&mirror), "calls: {calls:?}");
        assert!(!dirs.agent_dir.join("extensions/subagents").exists());
    }

    #[test]
    fn test_install_registry_falls_back_to_mirror() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let (archive, download) = serve_registry_extension(&transport, "subagents", "0.2.0", true);
        // GitHub-direct 404s; the mirror serves the artifact.
        transport.remove(&download);
        let mirror = extension_registry::mirror_download_url(
            REGISTRY_BASE,
            "acme",
            "subagents",
            "v0.2.0",
            download.rsplit('/').next().unwrap(),
        );
        transport.insert(&mirror, archive);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("subagents", false).unwrap();
        assert!(
            dirs.agent_dir
                .join("extensions/subagents/rpi-extension.json")
                .is_file()
        );
        let calls = transport.calls();
        let github_pos = calls.iter().position(|url| url == &download).unwrap();
        let mirror_pos = calls.iter().position(|url| url == &mirror).unwrap();
        assert!(github_pos < mirror_pos, "calls: {calls:?}");
    }

    #[test]
    fn test_install_registry_offline_and_unknown_name() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let mut manager = registry_manager(
            &dirs,
            transport.clone(),
            Some(Box::new(|_| true)),
            true,
            true,
        );
        let error = manager.install_and_persist("subagents", false).unwrap_err();
        assert!(error.contains("offline mode"), "{error}");
        let manager = manager_ok(&dirs, transport);
        let error = manager.install("nosuch", false).unwrap_err();
        assert!(error.contains("No extension named \"nosuch\""), "{error}");
    }

    #[test]
    fn test_install_registry_project_scope_trust_gate() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let mut manager =
            registry_manager(&dirs, transport, Some(Box::new(|_| true)), false, false);
        let error = manager.install_and_persist("subagents", true).unwrap_err();
        assert!(error.contains("not trusted"), "{error}");

        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let mut manager = registry_manager(&dirs, transport, Some(Box::new(|_| true)), false, true);
        manager.install_and_persist("subagents", true).unwrap();
        assert!(
            dirs.cwd
                .join(".rpi/extensions/subagents/rpi-extension.json")
                .is_file()
        );
    }

    // ---- remove / update / list ----

    #[test]
    fn test_remove_registry_install() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let mut manager = manager_ok(&dirs, transport);
        manager
            .install_and_persist("subagents@^0.2", false)
            .unwrap();
        let removed = manager.remove_and_persist("subagents", false).unwrap();
        assert!(removed);
        assert!(!dirs.agent_dir.join("extensions/subagents").exists());
        assert!(!settings_packages(&dirs).contains("subagents"));
    }

    #[test]
    fn test_remove_untracked_registry_install_succeeds() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        place_untracked_extension(&dirs, "rpi-todo", "0.1.0");
        let mut manager = manager_ok(&dirs, transport);
        let settings_before = settings_packages(&dirs);

        assert!(manager.remove_and_persist("rpi-todo", false).unwrap());
        assert!(!dirs.agent_dir.join("extensions/rpi-todo").exists());
        assert_eq!(settings_packages(&dirs), settings_before);
        assert!(!manager.remove_and_persist("rpi-todo", false).unwrap());
    }

    #[test]
    fn test_update_registry_re_resolves_by_range() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("subagents", false).unwrap();

        // The registry publishes 0.2.0 (matching the default `*` range):
        // update installs it.
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        manager.update(Some("subagents")).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/subagents")
            )
            .as_deref(),
            Some("0.2.0")
        );

        // Up to date: the second update does not download again.
        let calls_before = transport.calls().len();
        manager.update(Some("subagents")).unwrap();
        assert_eq!(
            transport.calls().len(),
            calls_before + 1,
            "index re-fetch only"
        );
    }

    #[test]
    fn test_update_all_registry_extensions_each_updated() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        serve_registry_extension(&transport, "ext-b", "0.1.0", false);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        manager.install_and_persist("ext-b", false).unwrap();
        let packages = settings_packages(&dirs);
        assert!(
            packages.contains("\"ext-a\""),
            "ext-a persisted: {packages}"
        );
        assert!(
            packages.contains("\"ext-b\""),
            "ext-b persisted: {packages}"
        );
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.1.0")
        );
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-b")
            )
            .as_deref(),
            Some("0.1.0")
        );

        // Both extensions publish 0.2.0: `update --extensions` (source =
        // None) must move BOTH installs forward.
        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        serve_registry_extension(&transport, "ext-b", "0.2.0", false);
        manager.update(None).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.2.0"),
            "ext-a must be updated too"
        );
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-b")
            )
            .as_deref(),
            Some("0.2.0"),
            "ext-b must be updated too"
        );
    }

    /// V14-19（rpi 自有，R6.3.1/R6.3.2）：`update --extensions --rc` 经
    /// manager 全链路解析 RC——同一索引上 stable 通道跳过 rc（缺口修正
    /// 钉死）、RC 通道拉到最新 rc。
    #[test]
    fn test_update_extensions_channel_resolves_rc_only_with_rc_flag() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let target = config::build_target().unwrap();
        let name = "ext-rc";
        let stable_version = "0.1.4";
        let rc_version = "0.1.5-rc.1";
        let stable_archive = build_rpix(name, stable_version, true, &[]);
        let rc_archive = build_rpix(name, rc_version, true, &[]);
        // 双版本索引：stable 0.1.4 + rc 0.1.5-rc.1（不设 minHostVersion，
        // 避开宿主版本耦合；lockstep 预检语义已由
        // extension_registry::tests::test_precheck_min_host_version_prerelease_aware 钉死）。
        let index = serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": format!("acme/{name}"),
            "author": "acme",
            "kind": "native",
            "versions": [
                {"version": stable_version, "rpiAbi": 1, "capabilities": ["tools"],
                 "artifacts": [{
                     "target": target,
                     "file": format!("{name}-{stable_version}-{target}.rpix"),
                     "sha256": sha256_hex(&stable_archive),
                     "release": format!("v{stable_version}")}]},
                {"version": rc_version, "rpiAbi": 1, "capabilities": ["tools"],
                 "artifacts": [{
                     "target": target,
                     "file": format!("{name}-{rc_version}-{target}.rpix"),
                     "sha256": sha256_hex(&rc_archive),
                     "release": format!("v{rc_version}")}]}
            ]
        })
        .to_string();
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            index.into_bytes(),
        );
        for (version, archive) in [(stable_version, stable_archive), (rc_version, rc_archive)] {
            let file = format!("{name}-{version}-{target}.rpix");
            let download = extension_registry::github_download_url(
                "acme",
                name,
                &format!("v{version}"),
                &file,
            );
            transport.insert(&download, archive);
        }

        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist(name, false).unwrap();
        let installed = || {
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-rc"),
            )
        };
        assert_eq!(installed().as_deref(), Some(stable_version));

        // stable 通道（现状）：索引里的 rc 不被拉到——已最新，no-op。
        manager.update(None).unwrap();
        assert_eq!(
            installed().as_deref(),
            Some(stable_version),
            "stable channel must not silently pick up an indexed rc"
        );

        // RC 通道（`--rc`）：拉到 0.1.5-rc.1。
        manager
            .update_with_channel(None, UpdateChannel::PreRelease)
            .unwrap();
        assert_eq!(
            installed().as_deref(),
            Some(rc_version),
            "--rc must resolve the indexed rc version"
        );
    }

    /// V18-12 FR-H: an exact `--version` overrides the source range and
    /// the up-only rule, allowing an RC install and a downgrade while
    /// still running the ABI/minHost precheck and leaving settings alone.
    #[test]
    fn test_update_exact_version_overrides_range_and_allows_downgrade() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let target = config::build_target().unwrap();
        let name = "ext-exact";
        let stable = "0.1.9";
        let rc = "0.2.0-rc.1";
        let stable_archive = build_rpix(name, stable, true, &[]);
        let rc_archive = build_rpix(name, rc, true, &[]);
        let artifact = |version: &str, archive: &[u8]| {
            serde_json::json!({
                "version": version,
                "rpiAbi": 1,
                "capabilities": ["tools"],
                "artifacts": [{
                    "target": target,
                    "file": format!("{name}-{version}-{target}.rpix"),
                    "sha256": sha256_hex(archive),
                    "release": format!("v{version}"),
                }]
            })
        };
        let index = serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": format!("acme/{name}"),
            "author": "acme",
            "kind": "native",
            "versions": [artifact(stable, &stable_archive), artifact(rc, &rc_archive)]
        })
        .to_string();
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            index.into_bytes(),
        );
        for (version, archive) in [(stable, stable_archive), (rc, rc_archive)] {
            let file = format!("{name}-{version}-{target}.rpix");
            let url = extension_registry::github_download_url(
                "acme",
                name,
                &format!("v{version}"),
                &file,
            );
            transport.insert(&url, archive);
        }

        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist(name, false).unwrap();
        let installed = || {
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join(format!("extensions/{name}")),
            )
        };
        assert_eq!(installed().as_deref(), Some(stable));
        let before_settings = settings_packages(&dirs);

        // Stable source range `*`, but the exact pin installs the RC.
        manager
            .update_with_channel_exact(Some(name), UpdateChannel::Stable, Some(rc))
            .unwrap();
        assert_eq!(installed().as_deref(), Some(rc));
        // Settings ranges are never rewritten by a one-shot pin.
        assert_eq!(settings_packages(&dirs), before_settings);

        // And the exact pin may downgrade back to stable.
        manager
            .update_with_channel_exact(Some(name), UpdateChannel::Stable, Some(stable))
            .unwrap();
        assert_eq!(installed().as_deref(), Some(stable));
    }

    #[test]
    fn test_plan_line_covers_every_action_variant() {
        let entry = |action, note: Option<&str>| UpdatePlanEntry {
            source: "ext".to_string(),
            current: Some("0.1.0".to_string()),
            target: Some("0.2.0".to_string()),
            kind: "registry",
            action,
            note: note.map(str::to_string),
            pinned: false,
            scope: SourceScope::User,
            npm: None,
            git: None,
            resolved: None,
        };
        assert!(
            entry(UpdatePlanAction::Local, Some("local (not managed)"))
                .plan_line()
                .contains("local (not managed)")
        );
        assert!(
            entry(UpdatePlanAction::Untracked, Some("not in the registry"))
                .plan_line()
                .contains("not in the registry")
        );
        let skipped = entry(UpdatePlanAction::Skipped, Some("pinned npm version"));
        assert!(
            !skipped.plan_line().contains("skipped: Skipping"),
            "{}",
            skipped.plan_line()
        );
        assert!(skipped.plan_line().contains("pinned npm version"));
        assert!(
            entry(UpdatePlanAction::Error, Some("boom"))
                .plan_line()
                .contains("resolution failed: boom")
        );
    }

    #[test]
    fn test_compact_update_output_groups_up_to_date_extensions() {
        let entry = |source: &str, action| UpdatePlanEntry {
            source: source.to_string(),
            current: Some("0.1.8-rc.4".to_string()),
            target: Some("0.1.8-rc.5".to_string()),
            kind: "registry",
            action,
            note: None,
            pinned: false,
            scope: SourceScope::User,
            npm: None,
            git: None,
            resolved: None,
        };
        let plan = UpdatePlan {
            entries: vec![
                entry("rpi-usage", UpdatePlanAction::Update),
                entry("rpi-ask-user-question", UpdatePlanAction::UpToDate),
                entry("rpi-smart-fetch", UpdatePlanAction::UpToDate),
                entry("rpi-statusline", UpdatePlanAction::UpToDate),
                entry("rpi-subagents", UpdatePlanAction::UpToDate),
                entry("rpi-todo", UpdatePlanAction::UpToDate),
                entry("rpi-plan-mode", UpdatePlanAction::UpToDate),
            ],
        };
        let output =
            crate::cli::package_command::update_plan_output(&plan, UpdateChannel::PreRelease);
        assert!(output.starts_with("Extension updates (RC):\n"), "{output}");
        assert!(
            output.contains("rpi-usage 0.1.8-rc.4 → 0.1.8-rc.5"),
            "{output}"
        );
        assert!(
            output.contains("  Up to date: rpi-ask-user-question"),
            "{output}"
        );
        assert!(output.contains("\n              rpi-"), "{output}");
        assert!(
            !output.contains("rpi-usage is already up to date"),
            "{output}"
        );
        assert_eq!(
            output.matches("rpi-ask-user-question").count(),
            1,
            "{output}"
        );

        let summary = crate::cli::package_command::update_summary_output(
            &UpdateApplySummary {
                updated: 1,
                up_to_date: 6,
                skipped: 0,
                failed: 0,
            },
            false,
        );
        assert_eq!(
            summary,
            "Updated 1 extension · 6 already up to date\nRestart rpi to load the update.\n"
        );
    }

    #[test]
    fn test_partial_resume_hint_requires_a_retained_partial() {
        let dirs = TestDirs::new();
        let manager = manager_ok(&dirs, MapTransport::new());
        assert_eq!(manager.partial_resume_hint("x.rpix"), "");
        let staging = manager.download_staging_dir();
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("x.rpix.part"), b"partial").unwrap();
        assert!(manager.partial_resume_hint("x.rpix").contains("resume"));
    }

    #[test]
    fn test_exact_version_rejects_npm_git_and_local_sources() {
        for source in ["npm:foo", "git:https://example.test/x.git", "./local-ext"] {
            let error = DefaultPackageManager::exact_version_source_error(source)
                .unwrap_or_else(|| panic!("{source} must reject --version"));
            assert!(error.contains("--version"), "{source}: {error}");
        }
        let scoped = DefaultPackageManager::exact_version_source_error("npm:@scope/pkg@1.0.0")
            .expect("scoped npm source rejects --version");
        assert!(scoped.contains("npm:@scope/pkg@<version>"), "{scoped}");
        assert!(!scoped.contains("npm:@<version>"), "{scoped}");
        assert!(DefaultPackageManager::exact_version_source_error("subagents").is_none());
        assert!(DefaultPackageManager::exact_version_source_error("github:acme/tools").is_none());
    }

    /// V14-19 增补（R6.7，`rpi install <name> --rc`，2026-09-12 用户拍板）：
    /// 安装通道选择器——rc 窗口安装尚无 stable 版本的第一方插件
    /// （rpi-ask-user-question 的 registry 索引在 0.1.4 stable 前只有
    /// 预发布条目）。同一双版本索引上：stable 安装仍取 stable（零回归），
    /// `--rc` 安装取最新预发布；预检（rpiAbi/minHostVersion）全 semver
    /// 感知，rc 宿主可装对应 rc 插件。
    #[test]
    fn test_install_rc_channel_picks_prerelease() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let target = config::build_target().unwrap();
        let name = "ext-install-rc";
        let rc_version = "0.1.4-rc.6";
        let rc_archive = build_rpix(name, rc_version, true, &[]);
        let index = serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": format!("acme/{name}"),
            "author": "acme",
            "kind": "native",
            "versions": [
                {"version": rc_version, "rpiAbi": 1, "capabilities": ["tools"],
                 "artifacts": [{
                     "target": target,
                     "file": format!("{name}-{rc_version}-{target}.rpix"),
                     "sha256": sha256_hex(&rc_archive),
                     "release": format!("v{rc_version}")}]}
            ]
        })
        .to_string();
        // rc 窗口形态：索引只有预发布条目（无 stable）。
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            index.into_bytes(),
        );
        let file = format!("{name}-{rc_version}-{target}.rpix");
        let download =
            extension_registry::github_download_url("acme", name, &format!("v{rc_version}"), &file);
        transport.insert(&download, rc_archive);

        let mut manager = manager_ok(&dirs, transport.clone());
        // 默认（stable 通道）：无可装版本——与线上 rc.6 实测报错同形。
        let error = manager
            .install_and_persist(name, false)
            .expect_err("stable install must not see the prerelease-only index");
        assert!(
            error.contains("No installable version") && error.contains(rc_version),
            "stable-channel error mentions the available prerelease: {error}"
        );

        // `--rc`：解析预发布条目并落盘安装。
        manager
            .install_and_persist_with_channel(name, false, UpdateChannel::PreRelease)
            .unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join(format!("extensions/{name}"))
            )
            .as_deref(),
            Some(rc_version),
            "--rc install must resolve and install the prerelease entry"
        );
        assert!(
            settings_packages(&dirs).contains(format!("\"{name}\"").as_str()),
            "source persisted to settings: {}",
            settings_packages(&dirs)
        );
    }

    /// rpi#34（R6.1.3 任何通道不降级）：stable 毕业后索引同时含
    /// `0.1.4`（stable）与 `0.1.4-rc.4`，已装 stable 的用户跑
    /// `update --extensions --rc` 解析到 `0.1.4-rc.4` —— semver 全序下
    /// **旧于**已装，必须 no-op（不得用 rc 覆盖 stable）。
    #[test]
    fn test_update_rc_channel_does_not_downgrade_graduated_stable() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let target = config::build_target().unwrap();
        let name = "ext-grad";
        let stable_version = "0.1.4";
        let rc_version = "0.1.4-rc.4";
        let stable_archive = build_rpix(name, stable_version, true, &[]);
        let rc_archive = build_rpix(name, rc_version, true, &[]);
        // 毕业后的索引形态：同基线 stable + rc 并存。
        let index = serde_json::json!({
            "schemaVersion": 1,
            "name": name,
            "repository": format!("acme/{name}"),
            "author": "acme",
            "kind": "native",
            "versions": [
                {"version": stable_version, "rpiAbi": 1, "capabilities": ["tools"],
                 "artifacts": [{
                     "target": target,
                     "file": format!("{name}-{stable_version}-{target}.rpix"),
                     "sha256": sha256_hex(&stable_archive),
                     "release": format!("v{stable_version}")}]},
                {"version": rc_version, "rpiAbi": 1, "capabilities": ["tools"],
                 "artifacts": [{
                     "target": target,
                     "file": format!("{name}-{rc_version}-{target}.rpix"),
                     "sha256": sha256_hex(&rc_archive),
                     "release": format!("v{rc_version}")} ]}
            ]
        })
        .to_string();
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            index.into_bytes(),
        );
        for (version, archive) in [(stable_version, stable_archive), (rc_version, rc_archive)] {
            let file = format!("{name}-{version}-{target}.rpix");
            let download = extension_registry::github_download_url(
                "acme",
                name,
                &format!("v{version}"),
                &file,
            );
            transport.insert(&download, archive);
        }

        let mut manager = manager_ok(&dirs, transport.clone());
        // 安装恒 stable 通道 → 装 0.1.4。
        manager.install_and_persist(name, false).unwrap();
        let installed = || {
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-grad"),
            )
        };
        assert_eq!(installed().as_deref(), Some(stable_version));

        // `--rc` 解析 0.1.4-rc.4 —— 不新于已装 0.1.4，必须 no-op（仅索引
        // 重取，无下载）。修复前：等值跳过不命中 → 用 rc 覆盖 stable。
        let calls_before = transport.calls().len();
        manager
            .update_with_channel(None, UpdateChannel::PreRelease)
            .unwrap();
        assert_eq!(
            installed().as_deref(),
            Some(stable_version),
            "--rc must not downgrade an installed stable to an older indexed rc"
        );
        assert_eq!(
            transport.calls().len(),
            calls_before + 1,
            "no-op: index re-fetch only, no artifact download"
        );
    }

    /// rpi#34 反向：已装 rc（0.1.4-rc.4）+ 索引仅含更旧 stable（0.1.3）
    /// 时，stable 通道不得把 rc 降级到旧 stable。
    #[test]
    fn test_update_stable_channel_does_not_downgrade_installed_rc() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let name = "ext-rcpinned";
        // 阶段 1：索引含 stable 0.1.3 + rc 0.1.4-rc.4。
        serve_registry_extension(&transport, name, "0.1.3", true);
        let rc_version = "0.1.4-rc.4";
        let target = config::build_target().unwrap();
        let rc_archive = build_rpix(name, rc_version, true, &[]);
        let dual_index = {
            let (stable_archive, _) = serve_registry_extension(&transport, name, "0.1.3", true);
            let file = format!("{name}-{rc_version}-{target}.rpix");
            let download = extension_registry::github_download_url(
                "acme",
                name,
                &format!("v{rc_version}"),
                &file,
            );
            transport.insert(&download, rc_archive.clone());
            let stable_file = format!("{name}-0.1.3-{target}.rpix");
            let stable_download =
                extension_registry::github_download_url("acme", name, "v0.1.3", &stable_file);
            transport.insert(&stable_download, stable_archive.clone());
            serde_json::json!({
                "schemaVersion": 1,
                "name": name,
                "repository": format!("acme/{name}"),
                "author": "acme",
                "kind": "native",
                "versions": [
                    {"version": "0.1.3", "rpiAbi": 1, "capabilities": ["tools"],
                     "artifacts": [{
                         "target": target,
                         "file": stable_file,
                         "sha256": sha256_hex(&stable_archive),
                         "release": "v0.1.3"}]},
                    {"version": rc_version, "rpiAbi": 1, "capabilities": ["tools"],
                     "artifacts": [{
                         "target": target,
                         "file": file,
                         "sha256": sha256_hex(&rc_archive),
                         "release": format!("v{rc_version}")} ]}
                ]
            })
            .to_string()
        };
        transport.insert(
            &extension_registry::registry_index_url(REGISTRY_BASE, name),
            dual_index.into_bytes(),
        );

        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist(name, false).unwrap();
        manager
            .update_with_channel(None, UpdateChannel::PreRelease)
            .unwrap();
        let installed = || {
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-rcpinned"),
            )
        };
        assert_eq!(installed().as_deref(), Some(rc_version));

        // 阶段 2：索引回退到仅含旧 stable 0.1.3（如 rc 撤库/离线窗口）。
        serve_registry_extension(&transport, name, "0.1.3", true);
        manager.update(None).unwrap();
        assert_eq!(
            installed().as_deref(),
            Some(rc_version),
            "stable channel must not downgrade an installed rc to an older stable"
        );
    }

    /// Hand-materialize an installed extension directory without going
    /// through `rpi install` (the hand-copied / legacy install shape:
    /// manifest present, no settings entry).
    fn place_untracked_extension(dirs: &TestDirs, name: &str, version: &str) {
        let dir = dirs.agent_dir.join("extensions").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("rpi-extension.json"),
            format!(
                "{{\"name\":\"{name}\",\"version\":\"{version}\",\"wasm\":\"dist/{name}.wasm\",\"capabilities\":[],\"rpiAbi\":1}}"
            ),
        )
        .unwrap();
    }

    #[test]
    fn test_check_for_available_updates_registry_uses_running_channel() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let name = "ext-startup";
        let current = "0.1.0";
        let next_stable = "0.2.0";
        let next_rc = "0.3.0-rc.1";
        place_untracked_extension(&dirs, name, current);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager
            .settings_manager
            .set_packages(vec![PackageSource::Source(name.to_string())]);

        let target = config::build_target().unwrap();
        let artifact = |version: &str| {
            let archive = build_rpix(name, version, true, &[]);
            serde_json::json!({
                "version": version,
                "rpiAbi": 1,
                "capabilities": ["tools"],
                "artifacts": [{
                    "target": target,
                    "file": format!("{name}-{version}-{target}.rpix"),
                    "sha256": sha256_hex(&archive),
                    "release": format!("v{version}"),
                }]
            })
        };
        let serve = |versions: Vec<serde_json::Value>| {
            let index = serde_json::json!({
                "schemaVersion": 1,
                "name": name,
                "repository": format!("acme/{name}"),
                "kind": "native",
                "versions": versions,
            })
            .to_string();
            transport.insert(
                &extension_registry::registry_index_url(REGISTRY_BASE, name),
                index.into_bytes(),
            );
        };

        serve(vec![artifact(current), artifact(next_rc)]);
        let updates = manager.check_for_available_updates().unwrap();
        match crate::core::version_check::channel_of_version(config::VERSION) {
            UpdateChannel::Stable => assert!(updates.is_empty()),
            UpdateChannel::PreRelease => {
                assert_eq!(updates.len(), 1);
                assert_eq!(updates[0].source, name);
                assert_eq!(updates[0].display_name, name);
            }
        }

        serve(vec![
            artifact(current),
            artifact(next_stable),
            artifact(next_rc),
        ]);
        let updates = manager.check_for_available_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source, name);
        assert_eq!(updates[0].display_name, name);
        assert_eq!(updates[0].kind, PackageUpdateKind::Registry);

        for (installed, stable_count, rc_count) in
            [(current, 1, 1), (next_stable, 0, 1), (next_rc, 0, 0)]
        {
            place_untracked_extension(&dirs, name, installed);
            let stable = manager
                .check_for_available_updates_with_channel(UpdateChannel::Stable)
                .unwrap();
            assert_eq!(stable.len(), stable_count, "stable from {installed}");
            let rc = manager
                .check_for_available_updates_with_channel(UpdateChannel::PreRelease)
                .unwrap();
            assert_eq!(rc.len(), rc_count, "pre-release from {installed}");
        }
    }

    #[test]
    fn test_update_discovers_untracked_installed_extensions() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        serve_registry_extension(&transport, "ext-b", "0.2.0", false);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        // ext-b sits in the discovery root (0.1.0) but has no settings
        // entry — the loader would still load it.
        place_untracked_extension(&dirs, "ext-b", "0.1.0");
        assert!(!settings_packages(&dirs).contains("ext-b"));

        // `update --extensions` must move BOTH the tracked ext-a and the
        // untracked ext-b forward.
        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        manager.update(None).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-b")
            )
            .as_deref(),
            Some("0.2.0"),
            "untracked ext-b must be discovered and updated"
        );
        // Discovery never writes settings.
        assert!(!settings_packages(&dirs).contains("ext-b"));
    }

    /// ADR-0038: the retired `rpi-mcp-adapter` is no longer in the
    /// deprecated table, so update treats it like any other source: no skip
    /// note, no removal guidance, and no automatic deletion of user files.
    #[test]
    fn test_update_retired_mcp_adapter_is_not_deprecated() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "rpi-mcp-adapter", "0.1.0", true);
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager
            .install_and_persist("rpi-mcp-adapter", false)
            .unwrap();
        manager.install_and_persist("ext-a", false).unwrap();

        let notes = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = notes.clone();
        manager.set_progress_callback(Some(Box::new(move |event| {
            if event.kind == ProgressKind::Start
                && let Some(message) = &event.message
            {
                sink.lock().unwrap().push(message.clone());
            }
        })));

        serve_registry_extension(&transport, "rpi-mcp-adapter", "0.2.0", true);
        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        manager.update(None).unwrap();

        // No deprecated skip: the source updates like any other extension.
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/rpi-mcp-adapter")
            )
            .as_deref(),
            Some("0.2.0")
        );
        let notes = notes.lock().unwrap();
        assert!(
            !notes
                .iter()
                .any(|message| message.contains("deprecated") || message.contains("rpi remove")),
            "no deprecation guidance: {notes:?}"
        );
    }

    #[test]
    fn test_update_source_matches_untracked_install() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-b", "0.2.0", false);
        let mut manager = manager_ok(&dirs, transport.clone());
        place_untracked_extension(&dirs, "ext-b", "0.1.0");

        manager.update(Some("ext-b")).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-b")
            )
            .as_deref(),
            Some("0.2.0")
        );
    }

    #[test]
    fn test_update_untracked_not_in_registry_is_skipped() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        // A local-only extension the registry never listed.
        place_untracked_extension(&dirs, "local-only", "0.1.0");

        let notes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = notes.clone();
        manager.set_progress_callback(Some(Box::new(move |event| {
            if event.kind == ProgressKind::Start
                && let Some(message) = &event.message
            {
                sink.lock().unwrap().push(message.clone());
            }
        })));

        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        let plan = manager
            .plan_updates(None, UpdateChannel::Stable, None)
            .unwrap();
        let skipped = plan
            .entries
            .iter()
            .find(|entry| entry.source == "local-only")
            .unwrap();
        assert_eq!(skipped.action, UpdatePlanAction::Untracked);
        assert!(
            skipped
                .note
                .as_deref()
                .unwrap()
                .contains("not in the registry")
        );
        let (summary, error) = manager.apply_update_plan(&plan);
        assert_eq!(error, None);
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.skipped, 1);
        // ext-a moved forward; local-only stays untouched. The plan already
        // carries the skip reason, so apply does not print it a second time.
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/local-only")
            )
            .as_deref(),
            Some("0.1.0")
        );
        assert!(
            !notes
                .lock()
                .unwrap()
                .iter()
                .any(|message| message.starts_with("Skipping local-only:")),
            "skip note must not be duplicated: {:?}",
            notes.lock().unwrap()
        );
    }

    #[test]
    fn test_update_tracked_404_errors_but_updates_the_rest() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        serve_registry_extension(&transport, "ext-b", "0.1.0", false);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        manager.install_and_persist("ext-b", false).unwrap();

        // ext-a publishes 0.2.0; ext-b's index disappears entirely.
        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        transport.remove(&extension_registry::registry_index_url(
            REGISTRY_BASE,
            "ext-b",
        ));

        // The tracked ext-b failure fails the run (exit-code parity), but
        // ext-a still updates instead of being blocked by ext-b.
        let error = manager.update(None).unwrap_err();
        assert!(error.contains("No extension named \"ext-b\""), "{error}");
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.2.0"),
            "a failing tracked extension must not block the others"
        );
    }

    /// V18-12 FR-D: plan rows are resolved before any download; apply
    /// reuses the cached resolution and summarizes counts. A failing
    /// source becomes an Error row and the rest still updates.
    #[test]
    fn test_plan_updates_reports_actions_and_apply_summary() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        serve_registry_extension(&transport, "ext-b", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        manager.install_and_persist("ext-b", false).unwrap();

        // ext-a moves to 0.2.0, ext-b stays current.
        serve_registry_extension(&transport, "ext-a", "0.2.0", true);
        let plan = manager
            .plan_updates(None, UpdateChannel::Stable, None)
            .unwrap();
        let row = |source: &str| {
            plan.entries
                .iter()
                .find(|entry| entry.source == source)
                .unwrap()
        };
        assert_eq!(row("ext-a").action, UpdatePlanAction::Update);
        assert_eq!(row("ext-a").current.as_deref(), Some("0.1.0"));
        assert_eq!(row("ext-a").target.as_deref(), Some("0.2.0"));
        assert_eq!(row("ext-b").action, UpdatePlanAction::UpToDate);
        assert_eq!(plan.counts(), (1, 1, 0));
        let line = row("ext-a").plan_line();
        assert!(line.starts_with("  ext-a 0.1.0 → 0.2.0"), "{line}");
        assert!(line.contains("(registry)"), "{line}");
        assert!(row("ext-b").plan_line().contains("up to date"));

        let (summary, error) = manager.apply_update_plan(&plan);
        assert_eq!(error, None);
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.up_to_date, 1);
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.2.0")
        );

        // ext-b disappears from the registry: the plan records the error
        // and apply still moves ext-a forward (publish 0.3.0).
        transport.remove(&extension_registry::registry_index_url(
            REGISTRY_BASE,
            "ext-b",
        ));
        serve_registry_extension(&transport, "ext-a", "0.3.0", true);
        let plan = manager
            .plan_updates(None, UpdateChannel::Stable, None)
            .unwrap();
        assert_eq!(
            plan.entries
                .iter()
                .find(|entry| entry.source == "ext-b")
                .map(|entry| entry.action),
            Some(UpdatePlanAction::Error)
        );
        let (summary, error) = manager.apply_update_plan(&plan);
        assert!(error.unwrap().contains("ext-b"));
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-a")
            )
            .as_deref(),
            Some("0.3.0")
        );
    }

    /// V18-12 FR-H: `github:` exact versions are resolved as tags,
    /// preferring the release convention `v<ver>`.
    #[test]
    fn test_plan_and_apply_github_exact_tag() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let name = "gh-exact";
        let version = "0.2.0-rc.1";
        let archive = build_rpix(name, version, true, &[]);
        let target = config::build_target().unwrap();
        let file = format!("{name}-{version}-{target}.rpix");
        let tag = format!("v{version}");
        let download = extension_registry::github_download_url("acme", name, &tag, &file);
        let release = serde_json::json!({
            "tag_name": tag,
            "assets": [{"name": file}],
        })
        .to_string();
        transport.insert(
            &extension_registry::github_release_api_url("acme", name, Some(&tag)),
            release.into_bytes(),
        );
        transport.insert(&download, archive.clone());
        transport.insert(
            &format!("{download}.sha256"),
            format!("{}  {file}\n", sha256_hex(&archive)).into_bytes(),
        );

        let source = format!("github:acme/{name}");
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.settings_manager.set_packages(vec![
            crate::core::settings_manager::PackageSource::Source(source.clone()),
        ]);
        let plan = manager
            .plan_updates(Some(&source), UpdateChannel::Stable, Some(version))
            .unwrap();
        let row = &plan.entries[0];
        assert_eq!(row.action, UpdatePlanAction::Update);
        assert!(row.pinned);
        assert_eq!(row.target.as_deref(), Some(version));
        let (summary, error) = manager.apply_update_plan(&plan);
        assert_eq!(error, None);
        assert_eq!(summary.updated, 1);
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join(format!("extensions/{name}"))
            )
            .as_deref(),
            Some(version)
        );
    }

    /// P1 parity: the plan path keeps the legacy RC degradation — a
    /// stable-only index is "up to date" on the pre-release channel, not a
    /// hard error.
    #[test]
    fn test_plan_updates_rc_channel_stable_only_is_up_to_date() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-stable", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-stable", false).unwrap();
        let plan = manager
            .plan_updates(None, UpdateChannel::PreRelease, None)
            .unwrap();
        assert_eq!(plan.entries.len(), 1);
        assert_eq!(plan.entries[0].action, UpdatePlanAction::UpToDate);
        assert!(
            plan.entries[0]
                .note
                .as_deref()
                .is_some_and(|note| note.contains("no pre-release"))
        );
        assert!(
            plan.entries[0]
                .plan_line()
                .contains("no pre-release versions published"),
            "{}",
            plan.entries[0].plan_line()
        );
        let (summary, error) = manager.apply_update_plan(&plan);
        assert_eq!(error, None);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.up_to_date, 1);
    }

    #[test]
    fn test_plan_updates_is_empty_when_offline() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        let manager = registry_manager(&dirs, transport, Some(Box::new(|_| true)), true, true);
        let plan = manager
            .plan_updates(None, UpdateChannel::Stable, None)
            .unwrap();
        assert!(plan.is_empty());
    }

    #[test]
    fn test_update_skips_staging_and_backup_dirs() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-a", false).unwrap();
        // Activation leftovers must not be picked up as installs.
        place_untracked_extension(&dirs, "ext-a.tmp-1234", "0.1.0");
        place_untracked_extension(&dirs, "ext-a.old-1234", "0.1.0");
        let discovered = manager.discover_installed_extension_sources();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source, "ext-a");
    }

    /// ADR-0050 (V19-09 FR-W5): a generational container reads through the
    /// same resolver on every path — tracked resolution, untracked discovery
    /// and loader auto-discovery all see the generation the pointer names,
    /// never the legacy flat files left in the container root.
    #[test]
    fn test_generational_container_resolves_through_every_read_path() {
        let dirs = TestDirs::new();
        place_untracked_extension(&dirs, "ext-gen", "0.1.0");
        let root = dirs.agent_dir.join("extensions");
        let container = root.join("ext-gen");
        let generation = container.join("0.2.0");
        std::fs::create_dir_all(generation.join("dist")).unwrap();
        std::fs::write(
            generation.join("rpi-extension.json"),
            r#"{"name":"ext-gen","version":"0.2.0","wasm":"dist/ext-gen.wasm","capabilities":[],"rpiAbi":1}"#,
        )
        .unwrap();
        let entry = generation.join("dist/ext-gen.wasm");
        std::fs::write(&entry, b"wasm").unwrap();
        // The `.rpi-install-source` marker stays at the container level.
        std::fs::write(
            container.join(GITHUB_INSTALL_MARKER_FILE),
            "github:acme/gen\n",
        )
        .unwrap();
        std::fs::write(
            container.join("current.json"),
            r#"{"schemaVersion":1,"version":"0.2.0","path":"0.2.0"}"#,
        )
        .unwrap();
        let transport = MapTransport::new();
        let manager = manager_ok(&dirs, transport);

        // Tracked registry resolution and the manifest readers.
        assert_eq!(
            manager.get_installed_path("ext-gen", SourceScope::User),
            Some(generation.clone())
        );
        assert_eq!(
            extension_registry::installed_extension_version(&container).as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            extension_registry::installed_extension_name(&container).as_deref(),
            Some("ext-gen")
        );
        // Untracked discovery (`rpi list`, `update --extensions`) keeps the
        // github marker as the source.
        let discovered = manager.discover_installed_extension_sources();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source, "github:acme/gen");
        // `github:` marker scan (`remove`, update targeting).
        assert_eq!(
            manager.get_installed_path("github:acme/gen", SourceScope::User),
            Some(container.clone())
        );
        // Loader auto-discovery (`add_auto_resources`) loads the generation's
        // entry, not the stale flat manifest.
        assert_eq!(collect_auto_extension_entries(&root), vec![entry.clone()]);
        // The host loader agrees.
        assert_eq!(
            rpi_ext_host::loader::discover_extensions_in_dir(&root),
            vec![entry.clone()]
        );
    }

    /// ADR-0050 (V19-09 FR-W5): the generational activation — what every
    /// `rpi install` / `rpi update --extensions` does on Windows.
    #[test]
    fn test_generational_activation_places_generations_and_flips_the_pointer() {
        use crate::core::windows_update::generations::ExtensionActivation;
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-gen", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.set_extension_activation(ExtensionActivation::Generational);
        manager.install_and_persist("ext-gen", false).unwrap();
        let container = dirs.agent_dir.join("extensions/ext-gen");
        assert!(
            container.join("0.1.0/rpi-extension.json").is_file(),
            "a generation, not a flat install"
        );
        assert!(!container.join("rpi-extension.json").exists());
        let pointer = rpi_ext_host::install_layout::read_generation_pointer(&container).unwrap();
        assert_eq!(pointer.version, "0.1.0");
        assert!(pointer.previous.is_none());
        assert_eq!(
            manager.get_installed_path("ext-gen", SourceScope::User),
            Some(container.join("0.1.0"))
        );
        assert!(
            !container
                .join(format!("ext-gen.tmp-{}", std::process::id()))
                .exists(),
            "no legacy temp dir"
        );
        assert!(
            !dirs
                .agent_dir
                .join("extensions/.staging")
                .join(format!("ext-gen-0.1.0-{}", std::process::id()))
                .exists(),
            "the staging directory moved"
        );

        // An update places the next generation and records the previous one.
        serve_registry_extension(&transport, "ext-gen", "0.2.0", true);
        manager.update(Some("ext-gen")).unwrap();
        let pointer = rpi_ext_host::install_layout::read_generation_pointer(&container).unwrap();
        assert_eq!(pointer.version, "0.2.0");
        assert_eq!(pointer.previous.as_deref(), Some("0.1.0"));
        assert!(
            container.join("0.1.0").is_dir(),
            "the previous generation stays for running instances"
        );
        assert_eq!(
            extension_registry::installed_extension_version(&container).as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            manager.get_installed_path("ext-gen", SourceScope::User),
            Some(container.join("0.2.0")),
            "the planner's cached resolution was refreshed after the flip"
        );
        assert_eq!(manager.discover_installed_extension_sources().len(), 1);
    }

    /// ADR-0050 (V19-09 FR-W5): the `Stage` activation of `--all` — the
    /// extension waits for the startup transaction together with the
    /// executable, and nothing in place changes.
    #[test]
    fn test_staged_activation_records_the_extension_for_the_self_update() {
        use crate::core::windows_update::generations::ExtensionActivation;
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-stage", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("ext-stage", false).unwrap();
        serve_registry_extension(&transport, "ext-stage", "0.2.0", true);
        manager.set_extension_activation(ExtensionActivation::Stage);
        let plan = manager
            .plan_updates(Some("ext-stage"), UpdateChannel::Stable, None)
            .unwrap();
        let (summary, error) = manager.apply_update_plan(&plan);
        assert_eq!(error, None);
        assert_eq!(summary.updated, 1);
        let staged = manager.take_staged_extensions();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].name, "ext-stage");
        assert_eq!(staged[0].version, "0.2.0");
        assert_eq!(staged[0].install_root, dirs.agent_dir.join("extensions"));
        assert!(staged[0].staged_path.is_dir(), "extracted under .staging");
        assert_eq!(staged[0].files.len(), 2, "manifest, SHA256SUMS");
        assert_eq!(
            staged[0].generation_path(),
            dirs.agent_dir.join("extensions/ext-stage/0.2.0")
        );
        assert!(
            manager.take_staged_extensions().is_empty(),
            "handed over once"
        );
        // Nothing in place changed: the flat 0.1.0 install still resolves.
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-stage")
            )
            .as_deref(),
            Some("0.1.0")
        );
        assert!(
            !dirs
                .agent_dir
                .join("extensions/ext-stage/current.json")
                .exists()
        );
    }

    /// ADR-0050 (V19-09 FR-W1/W5): a package whose preflight fails is
    /// rejected alone — nothing is placed, the staging directory goes.
    #[test]
    fn test_a_failed_preflight_rejects_only_that_extension() {
        use crate::core::windows_update::generations::ExtensionActivation;
        use crate::core::windows_update::preflight::PreflightOutcome;
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-pf", "0.1.0", true);
        serve_registry_extension(&transport, "ext-ok", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.set_extension_activation(ExtensionActivation::Generational);
        manager.set_extension_preflight(Arc::new(|path: &Path| {
            if path.to_string_lossy().contains("ext-pf") {
                PreflightOutcome::Rejected("simulated load failure".to_owned())
            } else {
                PreflightOutcome::Loaded
            }
        }));
        let error = manager.install_and_persist("ext-pf", false).unwrap_err();
        assert!(
            error.contains("load preflight failed (simulated load failure)"),
            "{error}"
        );
        assert!(
            !dirs
                .agent_dir
                .join("extensions/ext-pf/current.json")
                .exists()
        );
        assert!(!dirs.agent_dir.join("extensions/ext-pf").exists());
        assert!(
            !dirs
                .agent_dir
                .join("extensions/.staging")
                .join(format!("ext-pf-0.1.0-{}", std::process::id()))
                .exists(),
            "the rejected staging directory is removed"
        );
        // The other package is unaffected.
        manager.install_and_persist("ext-ok", false).unwrap();
        assert!(
            dirs.agent_dir
                .join("extensions/ext-ok/current.json")
                .exists()
        );
    }

    /// ADR-0050 (V19-09, R7.4.8): `rpi remove` retires the whole container;
    /// a later `rpi install` clears the retirement.
    #[test]
    fn test_remove_retires_a_generational_container_and_reinstall_clears_it() {
        use crate::core::windows_update::generations::ExtensionActivation;
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-ret", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.set_extension_activation(ExtensionActivation::Generational);
        manager.install_and_persist("ext-ret", false).unwrap();
        let container = dirs.agent_dir.join("extensions/ext-ret");
        let removed = manager.remove_and_persist("ext-ret", false).unwrap();
        assert!(removed);
        assert!(
            rpi_ext_host::install_layout::is_retired(&container),
            "retired, not deleted"
        );
        assert!(
            container.join("0.1.0").is_dir(),
            "the files wait for the cleanup scan"
        );
        assert!(
            manager
                .get_installed_path("ext-ret", SourceScope::User)
                .is_none()
        );
        assert!(manager.discover_installed_extension_sources().is_empty());
        // Reinstall clears the marker.
        manager.install_and_persist("ext-ret", false).unwrap();
        assert!(!rpi_ext_host::install_layout::is_retired(&container));
        assert_eq!(
            manager.get_installed_path("ext-ret", SourceScope::User),
            Some(container.join("0.1.0"))
        );
        // The in-place layout (Unix default) still removes directly.
        let mut inplace = manager_ok(&dirs, transport.clone());
        serve_registry_extension(&transport, "ext-plain", "0.1.0", true);
        inplace.install_and_persist("ext-plain", false).unwrap();
        inplace.remove_and_persist("ext-plain", false).unwrap();
        assert!(!dirs.agent_dir.join("extensions/ext-plain").exists());
    }

    /// The retirement itself (the Windows removal path) is platform
    /// independent and exercised directly on every platform.
    #[test]
    fn test_retire_container_drops_the_pointer_and_marks_the_container() {
        use crate::core::windows_update::fs::RealFs;
        let dirs = TestDirs::new();
        let container = dirs.agent_dir.join("extensions/ext-r");
        std::fs::create_dir_all(container.join("0.2.0")).unwrap();
        std::fs::write(container.join("0.2.0/rpi-extension.json"), "{}").unwrap();
        std::fs::write(
            container.join("current.json"),
            r#"{"schemaVersion":1,"version":"0.2.0","path":"0.2.0"}"#,
        )
        .unwrap();
        crate::core::windows_update::generations::retire_container(&RealFs, &container).unwrap();
        assert!(!container.join("current.json").exists());
        assert!(rpi_ext_host::install_layout::is_retired(&container));
        // Retiring a missing container is not an error.
        crate::core::windows_update::generations::retire_container(
            &RealFs,
            &dirs.agent_dir.join("extensions/missing"),
        )
        .unwrap();
    }

    /// ADR-0050 (V19-09 FR-W5): `rpi remove` retires the whole container.
    /// Every read path then reports "not installed" and never falls back to
    /// the flat files still queued for delayed removal.
    #[test]
    fn test_retired_container_is_not_installed_on_any_read_path() {
        let dirs = TestDirs::new();
        place_untracked_extension(&dirs, "ext-retired", "0.1.0");
        let root = dirs.agent_dir.join("extensions");
        let container = root.join("ext-retired");
        std::fs::write(
            container.join(GITHUB_INSTALL_MARKER_FILE),
            "github:acme/retired\n",
        )
        .unwrap();
        std::fs::write(container.join(".retired"), b"").unwrap();
        let transport = MapTransport::new();
        let manager = manager_ok(&dirs, transport);

        assert_eq!(
            manager.get_installed_path("ext-retired", SourceScope::User),
            None
        );
        assert_eq!(
            manager.get_installed_path("github:acme/retired", SourceScope::User),
            None
        );
        assert_eq!(
            extension_registry::installed_extension_name(&container),
            None
        );
        assert!(manager.discover_installed_extension_sources().is_empty());
        assert!(collect_auto_extension_entries(&root).is_empty());
        assert!(rpi_ext_host::loader::discover_extensions_in_dir(&root).is_empty());
    }

    #[test]
    fn test_list_configured_packages_marks_untracked() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "ext-a", "0.1.0", true);
        let mut manager = manager_ok(&dirs, transport);
        manager.install_and_persist("ext-a", false).unwrap();
        place_untracked_extension(&dirs, "ext-b", "0.1.0");

        let listed = manager.list_configured_packages();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].source, "ext-a");
        assert!(!listed[0].untracked);
        assert_eq!(listed[1].source, "ext-b");
        assert!(listed[1].untracked);
        assert_eq!(
            listed[1].installed_path,
            Some(dirs.agent_dir.join("extensions/ext-b"))
        );
    }

    /// The untracked-install skip in [`DefaultPackageManager::update_registry_entry`]
    /// matches errors by message; bind the prefix to what
    /// `resolve_registry_install_with_channel` actually builds so drift fails here.
    #[test]
    fn test_is_registry_not_found_binds_to_resolve_error() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let manager = manager_ok(&dirs, transport);
        let ParsedSource::Registry(registry) = parse_source("never-published") else {
            panic!("bare name must parse as a registry source");
        };
        let error = manager
            .resolve_registry_install_with_channel(&registry, UpdateChannel::Stable)
            .unwrap_err();
        assert!(
            DefaultPackageManager::is_registry_not_found(&error),
            "resolve error must be classified not-found: {error}"
        );
        assert!(!DefaultPackageManager::is_registry_not_found(
            "request failed: HTTP 500"
        ));
    }

    // ---- github: channel (design §7.1) ----

    /// Serve a `github:` release: API response + artifact + sidecar.
    fn serve_github_release(
        transport: &MapTransport,
        owner: &str,
        repo: &str,
        tag: &str,
        name: &str,
        version: &str,
        native: bool,
    ) -> (String, String) {
        let target = config::build_target().unwrap();
        let file = if native {
            format!("{name}-{version}-{target}.rpix")
        } else {
            format!("{name}-{version}.rpix")
        };
        let archive = build_rpix(name, version, native, &[]);
        let release = serde_json::json!({
            "tag_name": tag,
            "assets": [
                {"name": file},
                {"name": format!("{file}.sha256")},
            ]
        });
        transport.insert(
            &extension_registry::github_release_api_url(owner, repo, Some(tag)),
            release.to_string().into_bytes(),
        );
        let download = extension_registry::github_download_url(owner, repo, tag, &file);
        transport.insert(&download, archive.clone());
        let sidecar = format!("{}.sha256", download);
        transport.insert(
            &sidecar,
            format!("{}  {file}\n", sha256_hex(&archive)).into_bytes(),
        );
        (download, sidecar)
    }

    #[test]
    fn test_install_github_release_and_remove_by_marker() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_github_release(
            &transport, "acme", "tools", "v1.0.0", "tools", "1.0.0", false,
        );
        let mut manager = manager_ok(&dirs, transport);
        manager
            .install_and_persist("github:acme/tools@v1.0.0", false)
            .unwrap();
        let dir = dirs.agent_dir.join("extensions/tools");
        assert!(dir.join("rpi-extension.json").is_file());
        // The marker records the source string for offline remove/list.
        let marker = std::fs::read_to_string(dir.join(GITHUB_INSTALL_MARKER_FILE)).unwrap();
        assert_eq!(marker.trim(), "github:acme/tools@v1.0.0");
        // `list` finds the directory through the marker, tag or not.
        assert_eq!(
            manager.get_installed_path("github:acme/tools", SourceScope::User),
            Some(dir.clone())
        );
        // remove works without any network (the marker identifies the dir).
        let removed = manager
            .remove_and_persist("github:acme/tools", false)
            .unwrap();
        assert!(removed);
        assert!(!dir.exists());
        assert!(!settings_packages(&dirs).contains("github:acme"));
    }

    #[test]
    fn test_install_github_release_missing_sidecar_aborts() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let (_download, sidecar) = serve_github_release(
            &transport, "acme", "tools", "v1.0.0", "tools", "1.0.0", false,
        );
        transport.remove(&sidecar);
        let mut manager = manager_ok(&dirs, transport);
        let error = manager
            .install_and_persist("github:acme/tools@v1.0.0", false)
            .unwrap_err();
        assert!(error.contains("sidecar"), "{error}");
        assert!(!dirs.agent_dir.join("extensions/tools").exists());
    }

    #[test]
    fn test_check_for_available_updates_github_release() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let serve_latest = |version: &str| {
            serve_github_release(
                &transport,
                "acme",
                "tools",
                &format!("v{version}"),
                "tools",
                version,
                false,
            );
            let release = serde_json::json!({
                "tag_name": format!("v{version}"),
                "assets": [
                    {"name": format!("tools-{version}.rpix")},
                    {"name": format!("tools-{version}.rpix.sha256")},
                ]
            });
            transport.insert(
                &extension_registry::github_release_api_url("acme", "tools", None),
                release.to_string().into_bytes(),
            );
        };
        serve_latest("1.0.0");
        let mut manager = manager_ok(&dirs, transport.clone());
        manager
            .install_and_persist("github:acme/tools", false)
            .unwrap();

        let calls_before = transport.calls().len();
        assert!(manager.check_for_available_updates().unwrap().is_empty());
        assert_eq!(transport.calls().len(), calls_before + 1);

        serve_latest("1.1.0");
        let calls_before = transport.calls().len();
        let updates = manager.check_for_available_updates().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source, "github:acme/tools");
        assert_eq!(updates[0].display_name, "acme/tools");
        assert_eq!(updates[0].kind, PackageUpdateKind::GithubRelease);
        assert_eq!(
            transport.calls().len(),
            calls_before + 1,
            "the probe fetches release metadata, not the artifact"
        );
    }

    #[test]
    fn test_update_github_release_to_latest() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_github_release(
            &transport, "acme", "tools", "v1.0.0", "tools", "1.0.0", false,
        );
        // The source has no tag: resolution goes through releases/latest.
        let release = serde_json::json!({
            "tag_name": "v1.0.0",
            "assets": [{"name": "tools-1.0.0.rpix"}, {"name": "tools-1.0.0.rpix.sha256"}]
        });
        transport.insert(
            &extension_registry::github_release_api_url("acme", "tools", None),
            release.to_string().into_bytes(),
        );
        let mut manager = manager_ok(&dirs, transport.clone());
        manager
            .install_and_persist("github:acme/tools", false)
            .unwrap();

        // A new latest release (1.1.0) is picked up by update.
        serve_github_release(
            &transport, "acme", "tools", "v1.1.0", "tools", "1.1.0", false,
        );
        let release = serde_json::json!({
            "tag_name": "v1.1.0",
            "assets": [{"name": "tools-1.1.0.rpix"}, {"name": "tools-1.1.0.rpix.sha256"}]
        });
        transport.insert(
            &extension_registry::github_release_api_url("acme", "tools", None),
            release.to_string().into_bytes(),
        );
        manager.update(Some("github:acme/tools")).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/tools")
            )
            .as_deref(),
            Some("1.1.0")
        );
        // The marker survives the atomic replacement.
        assert!(
            dirs.agent_dir
                .join("extensions/tools")
                .join(GITHUB_INSTALL_MARKER_FILE)
                .is_file()
        );
    }

    #[test]
    fn test_offline_update_skips_registry_sources() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        serve_registry_extension(&transport, "subagents", "0.2.0", true);
        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist("subagents", false).unwrap();
        // Offline update: no registry access at all (early return).
        let mut manager = registry_manager(
            &dirs,
            transport.clone(),
            Some(Box::new(|_| true)),
            true,
            true,
        );
        manager.update(None).unwrap();
        assert!(transport.calls().len() < 4, "no new fetches");
    }

    /// rc.12 review（P2-7 降级分支）：rc 毕业窗口——索引仅含 stable 条目，
    /// `update --extensions --rc` 应降级为「已是最新（无预发布）」进度提示
    /// 而非硬报错（此前该分支零测试）。
    #[test]
    fn test_update_rc_channel_degrades_stable_only_index_to_already_up_to_date() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let name = "ext-degrade";
        serve_registry_extension(&transport, name, "0.2.0", true);

        let mut manager = manager_ok(&dirs, transport.clone());
        manager.install_and_persist(name, false).unwrap();
        assert_eq!(
            extension_registry::installed_extension_version(
                &dirs.agent_dir.join("extensions/ext-degrade")
            )
            .as_deref(),
            Some("0.2.0")
        );

        let messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        manager.set_progress_callback(Some({
            let messages = messages.clone();
            Box::new(move |event: &ProgressEvent| {
                if let Some(message) = &event.message {
                    messages.lock().unwrap().push(message.clone());
                }
            })
        }));
        manager
            .update_with_channel(None, UpdateChannel::PreRelease)
            .expect("stable-only index degrades to a no-op note on the rc channel");
        assert!(
            messages
                .lock()
                .unwrap()
                .iter()
                .any(|message| message.contains("no pre-release versions published")),
            "degradation emits the already-up-to-date note: {:?}",
            messages.lock().unwrap()
        );
    }

    /// rc.12 review（P2-7 收紧）：显式 range 失配（"No version … matches"）
    /// 在 `--rc` 下必须保持硬错误——修复前谓词同时匹配两种错误形态，把
    /// range 失配静默降级成「已是最新」的误导性 no-op。
    #[test]
    fn test_update_rc_channel_range_mismatch_stays_an_error() {
        let dirs = TestDirs::new();
        let transport = MapTransport::new();
        let name = "ext-range";
        serve_registry_extension(&transport, name, "0.1.0", true);

        let mut manager = manager_ok(&dirs, transport.clone());
        manager
            .install_and_persist(&format!("{name}@^0.1.0"), false)
            .unwrap();

        // 索引前进到 0.2.0：`^0.1.0` 不再命中任何条目。
        serve_registry_extension(&transport, name, "0.2.0", true);
        let error = manager
            .update_with_channel(None, UpdateChannel::PreRelease)
            .expect_err("explicit-range mismatch must stay a hard error on --rc");
        assert!(
            error.contains("No version of") && error.contains("^0.1.0"),
            "range mismatch surfaces verbatim: {error}"
        );
    }
}
