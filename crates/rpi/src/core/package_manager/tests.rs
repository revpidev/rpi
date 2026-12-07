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
                call.command == command && call.args.first().map(String::as_str) == Some(first_arg)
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

fn test_manager(dirs: &TestDirs, runner: Arc<dyn PackageCommandRunner>) -> DefaultPackageManager {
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

    let ParsedSource::Git(git) = parse_source("https://github.com/user/repo@feature/branch") else {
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("clone") {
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("clone") {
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("clone") {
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("clone") {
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        calls
            .iter()
            .any(|c| { c.command == "git" && c.args.first().map(String::as_str) == Some("clean") }),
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("clean") {
            return Err("git clean failed".to_string());
        }
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
        if request.command == "git" && request.args.first().map(String::as_str) == Some("rev-parse")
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
