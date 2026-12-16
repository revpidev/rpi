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

// ---- V111-04 R2-B13: project autoload:false deltas are skipped ----

#[test]
fn test_update_and_check_skip_project_autoload_false_delta() {
    let dirs = TestDirs::new();
    write_installed_npm(&dirs, "foo", "1.0.0");
    let runner = FakeRunner::new(|request| {
        if request.args.first().map(String::as_str) == Some("view") {
            return Ok(r#""1.1.0""#.to_string());
        }
        Ok(String::new())
    });
    let mut manager = manager(&dirs, runner.clone());
    manager
        .settings_manager
        .set_packages(vec![PackageSource::Source("npm:foo".to_string())]);
    manager
        .settings_manager
        .set_project_packages(vec![PackageSource::Filtered(PackageSourceFilter {
            source: "npm:foo".to_string(),
            autoload: Some(false),
            ..Default::default()
        })])
        .expect("project packages");

    let sources = manager.collect_update_sources(None).expect("sources");
    assert_eq!(sources.len(), 1, "only the user entry updates: {sources:?}");
    assert_eq!(sources[0].scope, SourceScope::User);
    assert_eq!(sources[0].source, "npm:foo");

    // Explicitly naming the package still matches (the project delta is
    // recognized, not "no matching package").
    let matched = manager
        .collect_update_sources(Some("npm:foo"))
        .expect("matched");
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].scope, SourceScope::User);

    // checkForAvailableUpdates checks the user install once, not the delta.
    let updates = manager.check_for_available_updates().expect("updates");
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].source, "npm:foo");
    assert_eq!(updates[0].scope, SourceScope::User);
}
