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
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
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
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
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
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
    assert!(installed.get("statusLine").is_none());

    // The fixed manifest introduces statusLine's migration version. Only
    // that declared key is seeded; unrelated defaults stay install-only.
    let fixed = format!("{defaults}{migration}");
    let archive = build_rpix_with_manifest(name, "0.3.0", true, &[], &fixed);
    serve_registry_archive(&transport, name, "0.3.0", archive, true);
    manager.update(None).unwrap();
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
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
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
    assert!(installed.get("statusLine").is_none());

    // A newly versioned key migrates independently without re-enabling
    // statusLine.
    let later = r#","defaultSettings":{"statusLine":{"type":"items"},"laterDefault":{"enabled":true}},"defaultSettingsMigration":{"statusLine":1,"laterDefault":1}"#;
    let archive = build_rpix_with_manifest(name, "0.5.0", true, &[], later);
    serve_registry_archive(&transport, name, "0.5.0", archive, true);
    manager.update(None).unwrap();
    let installed: Value = serde_json::from_str(&settings_packages(&dirs)).expect("settings json");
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
    let global = std::fs::read_to_string(dirs.agent_dir.join("settings.json")).unwrap_or_default();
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
    let mut manager = registry_manager(&dirs, transport, Some(Box::new(|_| true)), false, false);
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
            .as_deref(),
        Some("0.1.0")
    );
    assert_eq!(
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-b"))
            .as_deref(),
        Some("0.1.0")
    );

    // Both extensions publish 0.2.0: `update --extensions` (source =
    // None) must move BOTH installs forward.
    serve_registry_extension(&transport, "ext-a", "0.2.0", true);
    serve_registry_extension(&transport, "ext-b", "0.2.0", false);
    manager.update(None).unwrap();
    assert_eq!(
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
            .as_deref(),
        Some("0.2.0"),
        "ext-a must be updated too"
    );
    assert_eq!(
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-b"))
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
        let download =
            extension_registry::github_download_url("acme", name, &format!("v{version}"), &file);
        transport.insert(&download, archive);
    }

    let mut manager = manager_ok(&dirs, transport.clone());
    manager.install_and_persist(name, false).unwrap();
    let installed = || {
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-rc"))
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
        let url =
            extension_registry::github_download_url("acme", name, &format!("v{version}"), &file);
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

/// `rpi update --extensions --version <ver>` (the batch pin behind the
/// lockstep set after `rpi update --version <ver>`): every registry row of
/// the batch resolves to that exact version — a downgrade included — while
/// an npm row is skipped with its own pinning syntax instead of moving to
/// `@latest` or refusing the batch.
#[test]
fn test_plan_updates_exact_version_pins_the_batch_and_skips_other_kinds() {
    let dirs = TestDirs::new();
    let transport = MapTransport::new();
    let target = config::build_target().unwrap();
    let name = "ext-batch";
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
        let url =
            extension_registry::github_download_url("acme", name, &format!("v{version}"), &file);
        transport.insert(&url, archive);
    }

    let mut manager = manager_ok(&dirs, transport.clone());
    manager.install_and_persist(name, false).unwrap();
    let npm_source = "npm:foo".to_string();
    manager.settings_manager.set_packages(vec![
        crate::core::settings_manager::PackageSource::Source(name.to_string()),
        crate::core::settings_manager::PackageSource::Source(npm_source.clone()),
    ]);
    let installed = || {
        extension_registry::installed_extension_version(
            &dirs.agent_dir.join(format!("extensions/{name}")),
        )
    };
    assert_eq!(installed().as_deref(), Some(stable));

    // Stable channel, but the pin moves the registry row to the RC.
    let plan = manager
        .plan_updates(None, UpdateChannel::Stable, Some(rc))
        .unwrap();
    assert_eq!(row_in(&plan, name).action, UpdatePlanAction::Update);
    assert!(row_in(&plan, name).pinned);
    assert_eq!(row_in(&plan, name).current.as_deref(), Some(stable));
    assert_eq!(row_in(&plan, name).target.as_deref(), Some(rc));
    assert!(
        row_in(&plan, name)
            .plan_line()
            .contains("(registry, pinned)")
    );
    assert_eq!(row_in(&plan, &npm_source).action, UpdatePlanAction::Skipped);
    let note = row_in(&plan, &npm_source).note.as_deref().unwrap();
    assert!(note.starts_with("skipped by --version: "), "{note}");
    assert!(note.contains("rpi update npm:foo@<version>"), "{note}");
    assert_eq!(plan.counts(), (1, 0, 1));

    let (summary, error) = manager.apply_update_plan(&plan);
    assert_eq!(error, None);
    assert_eq!(summary.updated, 1);
    assert_eq!(summary.skipped, 1);
    assert_eq!(installed().as_deref(), Some(rc));

    // And the batch pin downgrades the same way.
    let plan = manager
        .plan_updates(None, UpdateChannel::Stable, Some(stable))
        .unwrap();
    assert_eq!(row_in(&plan, name).action, UpdatePlanAction::Update);
    let (summary, _) = manager.apply_update_plan(&plan);
    assert_eq!(summary.updated, 1);
    assert_eq!(installed().as_deref(), Some(stable));
}

fn row_in<'a>(plan: &'a UpdatePlan, source: &str) -> &'a UpdatePlanEntry {
    plan.entries
        .iter()
        .find(|entry| entry.source == source)
        .unwrap_or_else(|| panic!("no plan row for {source}"))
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
    let output = crate::cli::package_command::update_plan_output(&plan, UpdateChannel::PreRelease);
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
        let download =
            extension_registry::github_download_url("acme", name, &format!("v{version}"), &file);
        transport.insert(&download, archive);
    }

    let mut manager = manager_ok(&dirs, transport.clone());
    // 安装恒 stable 通道 → 装 0.1.4。
    manager.install_and_persist(name, false).unwrap();
    let installed = || {
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-grad"))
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
        let download =
            extension_registry::github_download_url("acme", name, &format!("v{rc_version}"), &file);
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
            .as_deref(),
        Some("0.2.0")
    );
    assert_eq!(
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-b"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-b"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/ext-a"))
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
        extension_registry::installed_extension_version(&dirs.agent_dir.join("extensions/tools"))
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
