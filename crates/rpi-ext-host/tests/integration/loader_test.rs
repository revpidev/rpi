//! Tests for `ExtensionLoader` — discovery, load order, dedupe, error
//! isolation, and the cwd+generation factory cache, anchored to
//! `external/pi/packages/coding-agent/src/core/extensions/loader.ts` and
//! `resource-loader.ts` @ 2efa728.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rpi_ext_host::api::ExtensionRuntime;
use rpi_ext_host::loader::{
    ExtensionFactory, ExtensionLoader, FactoryCache, InlineExtension, discover_extensions_in_dir,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique temp directory; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rpi-ext-host-loader-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(&path, content).expect("write fixture file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ok_factory() -> ExtensionFactory {
    Arc::new(|_api| Box::pin(async { Ok(()) }))
}

// ---------------------------------------------------------------------------
// Discovery (loader.ts:581-668 adapted to wasm entries)
// ---------------------------------------------------------------------------

#[test]
fn loader_discovers_one_level_wasm_files_and_dir_entries() {
    let temp = TempDir::new("discover");
    // 1. direct .wasm file (loader.ts:649-653).
    let direct = temp.write("direct.wasm", "wasm");
    // non-wasm files are ignored.
    temp.write("notes.txt", "no");
    // 2. subdirectory with index.wasm (loader.ts:613-621).
    let indexed = temp.write("indexed/index.wasm", "wasm");
    // 3. subdirectory with rpi-extension.json manifest naming its wasm.
    let manifested = temp.write("packed/dist/main.wasm", "wasm");
    temp.write(
        "packed/rpi-extension.json",
        r#"{"name": "packed", "wasm": "dist/main.wasm", "rpiAbi": 1}"#,
    );
    // manifest naming a missing wasm falls through to index.wasm (none) →
    // no entries.
    temp.write("broken/rpi-extension.json", r#"{"wasm": "missing.wasm"}"#);
    // no recursion beyond one level (loader.ts:634).
    temp.write("nested/inner/deep.wasm", "wasm");
    // empty subdirectory → no entries.
    std::fs::create_dir_all(temp.path().join("empty")).expect("mkdir empty");

    let mut discovered: Vec<PathBuf> = discover_extensions_in_dir(temp.path())
        .into_iter()
        .map(|p| std::fs::canonicalize(p).expect("canonicalize"))
        .collect();
    discovered.sort();

    let mut expected = vec![direct, indexed, manifested]
        .into_iter()
        .map(|p| std::fs::canonicalize(p).expect("canonicalize"))
        .collect::<Vec<_>>();
    expected.sort();

    assert_eq!(discovered, expected);
}

#[test]
fn loader_discovery_missing_dir_yields_nothing() {
    // loader.ts:637-639.
    let missing = Path::new("/definitely/not/a/real/dir");
    assert!(discover_extensions_in_dir(missing).is_empty());
}

// ADR-0050 generational containers (V19-09 FR-W5): flat, generational and
// mixed containers all resolve; installer state and retired containers do
// not load.
#[test]
fn loader_discovery_resolves_flat_generational_and_mixed_containers() {
    let temp = TempDir::new("generations");
    // Flat (legacy): manifest at the container root.
    let _flat = temp.write("flat/libflat.so", "lib");
    temp.write(
        "flat/rpi-extension.json",
        r#"{"name": "flat", "native": "libflat.so", "rpiAbi": 1}"#,
    );
    // Generational: the pointer names the live generation; the older
    // generation stays on disk for running instances.
    let _generational = temp.write("gen/0.2.0/libgen.so", "lib");
    temp.write(
        "gen/0.2.0/rpi-extension.json",
        r#"{"name": "gen", "native": "libgen.so", "rpiAbi": 1}"#,
    );
    temp.write("gen/0.1.0/libgen.so", "old");
    temp.write(
        "gen/0.1.0/rpi-extension.json",
        r#"{"name": "gen", "native": "libgen.so", "rpiAbi": 1}"#,
    );
    temp.write(
        "gen/current.json",
        r#"{"schemaVersion":1,"version":"0.2.0","path":"0.2.0","previous":"0.1.0"}"#,
    );
    // Mixed: legacy flat files plus a migrated generation — the pointer wins.
    let _mixed = temp.write("mixed/0.3.0/index.wasm", "wasm");
    temp.write(
        "mixed/0.3.0/rpi-extension.json",
        r#"{"name": "mixed", "wasm": "index.wasm", "rpiAbi": 1}"#,
    );
    temp.write("mixed/libmixed.so", "stale flat file");
    temp.write(
        "mixed/rpi-extension.json",
        r#"{"name": "mixed", "native": "libmixed.so", "rpiAbi": 1}"#,
    );
    temp.write(
        "mixed/current.json",
        r#"{"schemaVersion":1,"version":"0.3.0","path":"0.3.0"}"#,
    );
    // Installer state under the root is not an extension.
    temp.write(".staging/rpi-todo-0.2.0-1234/rpi-extension.json", "{}");
    temp.write(".pins/1234.json", "{}");
    // A retired container (`rpi remove`) must not fall back to its files.
    let _retired = temp.write("retired/libretired.so", "lib");
    temp.write(
        "retired/rpi-extension.json",
        r#"{"name": "retired", "native": "libretired.so", "rpiAbi": 1}"#,
    );
    temp.write("retired/.retired", "");

    let mut discovered: Vec<PathBuf> = discover_extensions_in_dir(temp.path())
        .into_iter()
        .map(|p| {
            p.strip_prefix(temp.path())
                .expect("under root")
                .to_path_buf()
        })
        .collect();
    discovered.sort();
    let mut expected = vec![
        PathBuf::from("flat/libflat.so"),
        PathBuf::from("gen/0.2.0/libgen.so"),
        PathBuf::from("mixed/0.3.0/index.wasm"),
    ];
    expected.sort();
    assert_eq!(discovered, expected);
}

// ADR-0050 process-fixed generation (V19-09 FR-W5): once this
// process resolved a container, a pointer flip by another process does not
// change what `/reload` discovers.
#[test]
fn loader_discovery_keeps_the_generation_fixed_for_the_process() {
    let temp = TempDir::new("fixed-generation");
    let container = temp.path().join("rpi-todo");
    let write_generation = |version: &str| {
        let dir = container.join(version);
        std::fs::create_dir_all(dir.join("lib")).expect("mkdir generation");
        std::fs::write(dir.join("lib/libtodo.so"), version).expect("write lib");
        std::fs::write(
            dir.join("rpi-extension.json"),
            format!(
                r#"{{"name": "rpi-todo", "version": "{version}", "native": "lib/libtodo.so", "rpiAbi": 1}}"#
            ),
        )
        .expect("write manifest");
        dir.join("lib/libtodo.so")
    };
    let first = write_generation("0.2.0");
    std::fs::write(
        container.join("current.json"),
        r#"{"schemaVersion":1,"version":"0.2.0","path":"0.2.0"}"#,
    )
    .expect("write pointer");
    let first_discovery = discover_extensions_in_dir(temp.path());
    assert_eq!(first_discovery, vec![first.clone()]);

    // `rpi update --extensions` in another process places 0.3.0 and flips
    // the pointer while this instance keeps running.
    let second = write_generation("0.3.0");
    std::fs::write(
        container.join("current.json"),
        r#"{"schemaVersion":1,"version":"0.3.0","path":"0.3.0","previous":"0.2.0"}"#,
    )
    .expect("flip pointer");
    assert_eq!(
        discover_extensions_in_dir(temp.path()),
        vec![first.clone()],
        "a running instance (and /reload) keeps the generation it started with"
    );
    // A fresh process (uncached resolution) sees the new generation.
    assert_eq!(
        rpi_ext_host::install_layout::resolve_install_dir_uncached(&container),
        Some(
            second
                .parent()
                .and_then(Path::parent)
                .expect("generation dir")
                .to_path_buf(),
        )
    );
}

// ---------------------------------------------------------------------------
// Inline factories: naming, hidden, error isolation
// (resource-loader.ts:892-913, loader.ts:454-480, 485-498)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loader_inline_factories_get_numbered_and_named_paths() {
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let inline = vec![
        InlineExtension::Anonymous(ok_factory()),
        InlineExtension::Named {
            name: "gate".to_owned(),
            factory: ok_factory(),
            hidden: true,
            replaceable: false,
            builtin: false,
        },
        InlineExtension::Anonymous(ok_factory()),
    ];

    let result = loader.load_inline(&inline, Path::new("/cwd")).await;
    assert!(result.errors.is_empty());
    let summary: Vec<(String, bool)> = result
        .extensions
        .iter()
        .map(|ext| (ext.path.clone(), ext.hidden()))
        .collect();
    // Anonymous factories are 1-based numbered; `hidden` only applies to
    // named ones (resource-loader.ts:902-906).
    assert_eq!(
        summary,
        [
            ("<inline:1>".to_owned(), false),
            ("<inline:gate>".to_owned(), true),
            ("<inline:3>".to_owned(), false),
        ]
    );
    // Synthetic source info for `<...>` paths (loader.ts:434-441).
    assert_eq!(result.extensions[0].source_info.source, "inline");
    assert_eq!(result.extensions[0].source_info.base_dir, None);
}

#[tokio::test]
async fn loader_isolates_factory_errors_and_continues() {
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let failing: ExtensionFactory =
        Arc::new(|_api| Box::pin(async { Err("factory exploded".to_owned()) }));
    let inline = vec![
        InlineExtension::Anonymous(ok_factory()),
        InlineExtension::Anonymous(failing),
        InlineExtension::Anonymous(ok_factory()),
    ];

    let result = loader.load_inline(&inline, Path::new("/cwd")).await;
    assert_eq!(result.extensions.len(), 2);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(result.errors[0].path, "<inline:2>");
    assert_eq!(result.errors[0].error, "factory exploded");
}

// ---------------------------------------------------------------------------
// Path loading: W6 placeholder flows through error isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loader_path_entries_fail_with_isolated_read_errors() {
    // W6: path entries load for real; a missing file is an isolated load
    // error (loader.ts:454-480), never a panic and never blocks siblings.
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let paths = vec![PathBuf::from("/x/a.wasm"), PathBuf::from("/x/b.wasm")];

    let result = loader.load_paths(&paths, Path::new("/x")).await;
    assert!(result.extensions.is_empty());
    assert_eq!(result.errors.len(), 2);
    assert!(result.errors[0].error.contains("Failed to load extension"));
}

// ---------------------------------------------------------------------------
// Load order + canonical dedupe (resource-loader.ts:494-514,
// loader.ts:673-721)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loader_load_order_cli_then_local_then_global_then_packages_then_inline() {
    let temp = TempDir::new("order");
    let cwd = temp.path().join("project");
    let agent_dir = temp.path().join("agent");
    std::fs::create_dir_all(&cwd).expect("mkdir cwd");
    std::fs::create_dir_all(&agent_dir).expect("mkdir agent");

    let cli = temp.write("cli/flag.wasm", "wasm");
    let local = temp.write("project/.rpi/extensions/local.wasm", "wasm");
    let global = temp.write("agent/extensions/global.wasm", "wasm");
    let package = temp.write("pkg/pkg.wasm", "wasm");

    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let config = rpi_ext_host::loader::DiscoverConfig {
        cwd: cwd.clone(),
        agent_dir,
        // CLI paths resolve relative to cwd (loader.ts:704).
        cli_paths: vec![cli.to_string_lossy().into_owned()],
        // Duplicate of the discovered local file via a different spelling —
        // canonical dedupe keeps the first occurrence (loader.ts:684-692).
        package_paths: vec![
            package.to_string_lossy().into_owned(),
            local.to_string_lossy().into_owned(),
        ],
        inline: vec![InlineExtension::Anonymous(ok_factory())],
        include_project_local: true,
        no_extensions: false,
        include_builtins: true,
    };

    let result = loader.discover_and_load(&config).await;

    // Path loads fail in W1 (wasm lands in W6) but the error list preserves
    // the load order; the inline extension loads last and succeeds.
    //
    // Compare by canonical key (KI-21): the loader reports each path in the
    // spelling it received — CLI and package strings as given, discovered
    // entries as `read_dir` yields them — and the spellings differ in
    // separators on Windows (and in 8.3 names or verbatim prefixes
    // elsewhere); the order is what the test pins, not the spelling.
    let key = |p: &Path| {
        std::fs::canonicalize(p)
            .expect("canonicalize")
            .to_string_lossy()
            .into_owned()
    };
    let order: Vec<String> = result
        .errors
        .iter()
        .map(|e| key(Path::new(&e.path)))
        .collect();
    let expected: Vec<String> = [&cli, &local, &global, &package]
        .into_iter()
        .map(|p| key(p))
        .collect();
    assert_eq!(
        order, expected,
        "expected CLI → local → global → package order (canonical keys)"
    );
    // The duplicated local path appears exactly once, and the inline
    // extension trails.
    assert_eq!(result.extensions.len(), 1);
    assert_eq!(result.extensions[0].path, "<inline:1>");
}

// ---------------------------------------------------------------------------
// Factory cache (loader.ts:142-164, 395-428)
// ---------------------------------------------------------------------------

#[test]
fn loader_cache_invalidates_on_clear_and_cwd_change() {
    let cache = FactoryCache::new();

    let token_a = cache.use_cwd("/a");
    cache.insert(PathBuf::from("/x/e.wasm"), ok_factory(), &token_a);
    assert!(cache.get(Path::new("/x/e.wasm"), &token_a).is_some());

    // clear() bumps the generation: the old token no longer validates
    // (loader.ts:151-155, 395-401).
    cache.clear();
    assert!(cache.get(Path::new("/x/e.wasm"), &token_a).is_none());
    // A stale token cannot insert either (loader.ts:424-426).
    cache.insert(PathBuf::from("/x/f.wasm"), ok_factory(), &token_a);
    assert!(cache.get(Path::new("/x/f.wasm"), &token_a).is_none());

    // New token under the same cwd works again.
    let token_a2 = cache.use_cwd("/a");
    assert_ne!(token_a.generation, token_a2.generation);
    cache.insert(PathBuf::from("/x/e.wasm"), ok_factory(), &token_a2);
    assert!(cache.get(Path::new("/x/e.wasm"), &token_a2).is_some());

    // A cwd switch clears the cache (loader.ts:157-164).
    let token_b = cache.use_cwd("/b");
    assert!(cache.get(Path::new("/x/e.wasm"), &token_b).is_none());
    // ... and the previous cwd's token is stale.
    assert!(cache.get(Path::new("/x/e.wasm"), &token_a2).is_none());
}

// ---------------------------------------------------------------------------
// `builtin:<name>` paths (resource-loader.ts:706-736, V16-13 FR-A)
// ---------------------------------------------------------------------------

fn builtin_ext(name: &str) -> InlineExtension {
    InlineExtension::Named {
        name: name.to_owned(),
        factory: ok_factory(),
        hidden: true,
        replaceable: true,
        builtin: true,
    }
}

fn discover_config(
    cwd: &Path,
    agent_dir: PathBuf,
    cli_paths: Vec<String>,
    package_paths: Vec<String>,
    inline: Vec<InlineExtension>,
    include_builtins: bool,
) -> rpi_ext_host::loader::DiscoverConfig {
    rpi_ext_host::loader::DiscoverConfig {
        cwd: cwd.to_path_buf(),
        agent_dir,
        cli_paths,
        package_paths,
        inline,
        include_project_local: false,
        no_extensions: false,
        include_builtins,
    }
}

/// A `builtin: true` factory loads from its `builtin:<name>` path in the
/// final pass — after file/package paths, before the inline tail — with
/// synthetic `builtin` source info and the registry's `replaceable` flag.
#[tokio::test]
async fn loader_loads_builtin_paths_in_final_pass() {
    let temp = TempDir::new("builtin-final");
    let cwd = temp.path().join("project");
    std::fs::create_dir_all(&cwd).expect("mkdir cwd");
    let file = temp.write("pkg/ext.wasm", "wasm");
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let config = discover_config(
        &cwd,
        temp.path().join("agent"),
        Vec::new(),
        vec![
            file.to_string_lossy().into_owned(),
            "builtin:codemode".to_owned(),
        ],
        vec![
            builtin_ext("codemode"),
            InlineExtension::Anonymous(ok_factory()),
        ],
        true,
    );

    let result = loader.discover_and_load(&config).await;
    // The invalid wasm file errors in isolation; the builtin still loads.
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    let paths: Vec<&str> = result
        .extensions
        .iter()
        .map(|ext| ext.path.as_str())
        .collect();
    assert_eq!(paths, ["builtin:codemode", "<inline:1>"]);
    let builtin = &result.extensions[0];
    assert!(builtin.hidden());
    assert!(builtin.builtin());
    assert!(builtin.replaceable());
    assert_eq!(builtin.source_info.source, "builtin");
    assert_eq!(builtin.source_info.path, "builtin:codemode");
    assert_eq!(builtin.source_info.base_dir, None);
    // The builtin factory is not re-run as an inline extension.
    assert!(!paths.contains(&"<inline:codemode>"));
}

/// Unknown `builtin:<name>` paths report the upstream error text
/// (resource-loader.ts:718-720).
#[tokio::test]
async fn loader_reports_unknown_builtin_paths() {
    let cwd = PathBuf::from("/cwd");
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let config = discover_config(
        &cwd,
        PathBuf::from("/agent"),
        Vec::new(),
        vec!["builtin:nope".to_owned()],
        vec![builtin_ext("codemode")],
        true,
    );
    let result = loader.discover_and_load(&config).await;
    assert!(result.extensions.is_empty());
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert_eq!(result.errors[0].path, "builtin:nope");
    assert_eq!(
        result.errors[0].error,
        "Unknown built-in extension: builtin:nope"
    );
}

/// The pre-trust bootstrap pass excludes builtins even when a CLI
/// `-e builtin:<name>` named one (resource-loader.ts:668-671).
#[tokio::test]
async fn loader_pre_trust_pass_excludes_builtins() {
    let cwd = PathBuf::from("/cwd");
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let config = discover_config(
        &cwd,
        PathBuf::from("/agent"),
        vec!["builtin:codemode".to_owned()],
        vec!["builtin:mcp".to_owned()],
        vec![builtin_ext("codemode"), builtin_ext("mcp")],
        false,
    );
    let result = loader.discover_and_load(&config).await;
    assert!(result.extensions.is_empty());
    assert!(result.errors.is_empty(), "{:?}", result.errors);
}

/// `--no-extensions` keeps only CLI `-e` paths — including an explicit
/// `-e builtin:<name>` (resource-loader.ts:500-504, docs/cli.md:196-197).
#[tokio::test]
async fn loader_no_extensions_keeps_cli_builtin_paths() {
    let temp = TempDir::new("builtin-noext");
    let cwd = temp.path().join("project");
    std::fs::create_dir_all(&cwd).expect("mkdir cwd");
    let runtime = ExtensionRuntime::new();
    let loader = ExtensionLoader::new(runtime);
    let mut config = discover_config(
        &cwd,
        temp.path().join("agent"),
        vec!["builtin:codemode".to_owned()],
        vec!["builtin:mcp".to_owned()],
        vec![builtin_ext("codemode"), builtin_ext("mcp")],
        true,
    );
    config.no_extensions = true;
    let result = loader.discover_and_load(&config).await;
    let paths: Vec<&str> = result
        .extensions
        .iter()
        .map(|ext| ext.path.as_str())
        .collect();
    assert_eq!(paths, ["builtin:codemode"]);
}
