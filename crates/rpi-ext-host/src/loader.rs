//! Extension loader — factories, discovery, load order, cache @ pi 0.82.1
//! (2efa728).
//!
//! Port of `packages/coding-agent/src/core/extensions/loader.ts`:
//! - `ExtensionFactory` / `InlineExtension` (types.ts:1488-1499)
//! - module cache keyed by cwd + generation (loader.ts:142-164, 395-428)
//! - `loadExtension` error isolation (loader.ts:454-480)
//! - `loadExtensionFromFactory` (loader.ts:485-498) + inline naming /
//!   `hidden` (resource-loader.ts:892-913)
//! - one-level discovery (loader.ts:581-668)
//! - `discoverAndLoadExtensions` path assembly with canonical dedupe
//!   (loader.ts:673-721), reordered to the resource-loader load order
//!   (`loadCurrentExtensionSet`, resource-loader.ts:494-514): CLI `-e`
//!   first, then discovered + package/settings paths, inline factories last
//!
//! Intentional differences:
//! - Native (L0) extensions are registered as boxed Rust factories, not
//!   loaded from files. Path-based discovery recognizes `.wasm` files and
//!   `rpi-extension.json` manifests (design §13 open item 2) instead of
//!   `*.ts` / `*.js` / `package.json` (loader.ts:581-583, 594-624); loading
//!   them fails with a W6 placeholder error that still flows through the
//!   same error-isolation path.
//! - The upstream cache is module-global (loader.ts:142-144); here it is
//!   owned by the loader so concurrent agents do not share factories. The
//!   cwd + generation invalidation semantics are unchanged.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::api::{BoxFuture, ExtensionApi, ExtensionRuntime, LoadedExtension};
use crate::types::ExtensionLoadError;

/// `ExtensionFactory` (types.ts:1489): receives the `pi` object, performs
/// registration, may be async. `Err(message)` mirrors a throw during
/// factory execution.
pub type ExtensionFactory =
    Arc<dyn Fn(ExtensionApi) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// `InlineExtension` (types.ts:1491-1499): anonymous factory, or named with
/// optional `hidden` / `replaceable` / `builtin` flags (named only —
/// resource-loader.ts:900-906). `Clone` (the factory is an `Arc`) so the
/// host can replay the set on `/reload` (T15 W5).
///
/// A `builtin: true` entry does NOT load as an inline extension; it supplies
/// the code of the `builtin:<name>` resource path (types.ts:2215,
/// resource-loader.ts:109-113 `BuiltinExtension`, V16-13 FR-A).
#[derive(Clone)]
pub enum InlineExtension {
    /// Bare factory; gets path `<inline:N>` (1-based load index).
    Anonymous(ExtensionFactory),
    /// `{ name, factory, hidden?, replaceable?, builtin? }`; non-builtin
    /// entries get path `<inline:name>`, builtin entries load as
    /// `builtin:name` by the final pass.
    Named {
        name: String,
        factory: ExtensionFactory,
        hidden: bool,
        /// `replaceable` (types.ts:2010): leave this extension out when a
        /// non-replaceable extension registers one of its tool, command, or
        /// flag names (V16-13 FR-F R4 diagnostic face).
        replaceable: bool,
        /// `builtin` (types.ts:2215): supply `builtin:<name>` instead of
        /// loading inline.
        builtin: bool,
    },
}

impl InlineExtension {
    /// Path assigned at load time (resource-loader.ts:902).
    fn extension_path(&self, index: usize) -> String {
        match self {
            InlineExtension::Anonymous(_) => format!("<inline:{}>", index + 1),
            InlineExtension::Named { name, .. } => format!("<inline:{name}>"),
        }
    }

    /// Built-in name (`builtin:<name>` maps to it), if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            InlineExtension::Anonymous(_) => None,
            InlineExtension::Named { name, .. } => Some(name),
        }
    }

    /// `builtin: true` (types.ts:2215): loads as `builtin:<name>`, name
    /// required, never as an inline factory.
    pub fn builtin(&self) -> bool {
        match self {
            InlineExtension::Anonymous(_) => false,
            InlineExtension::Named { builtin, .. } => *builtin,
        }
    }

    /// `replaceable` (types.ts:2010).
    pub fn replaceable(&self) -> bool {
        match self {
            InlineExtension::Anonymous(_) => false,
            InlineExtension::Named { replaceable, .. } => *replaceable,
        }
    }

    fn factory(&self) -> &ExtensionFactory {
        match self {
            InlineExtension::Anonymous(factory) => factory,
            InlineExtension::Named { factory, .. } => factory,
        }
    }

    fn hidden(&self) -> bool {
        match self {
            InlineExtension::Anonymous(_) => false,
            InlineExtension::Named { hidden, .. } => *hidden,
        }
    }
}

/// One named built-in extension supplying the code of `builtin:<name>`
/// (resource-loader.ts:109-113 `BuiltinExtension`).
#[derive(Clone)]
pub struct BuiltinExtension {
    pub name: String,
    pub factory: ExtensionFactory,
    pub replaceable: bool,
}

/// `builtin:<name>` code registry, keyed by name (resource-loader.ts:320,
/// :375). Built from the `builtin: true` [`InlineExtension`] entries of a
/// discovery pass.
pub type BuiltinRegistry = HashMap<String, BuiltinExtension>;

/// Build the builtin registry from a mixed factory list
/// (resource-loader.ts:375 `factories.filter(isBuiltinExtension)`).
pub fn builtin_registry(inline: &[InlineExtension]) -> BuiltinRegistry {
    inline
        .iter()
        .filter(|input| input.builtin())
        .filter_map(|input| {
            let name = input.name()?;
            Some((
                name.to_owned(),
                BuiltinExtension {
                    name: name.to_owned(),
                    factory: input.factory().clone(),
                    replaceable: input.replaceable(),
                },
            ))
        })
        .collect()
}

/// `BUILTIN_PATH_PREFIX` (source-info.ts:14).
const BUILTIN_PATH_PREFIX: &str = "builtin:";

/// Name part of a `builtin:<name>` path, or `None` for file paths.
fn builtin_path_name(path: &str) -> Option<&str> {
    path.strip_prefix(BUILTIN_PATH_PREFIX)
}

/// `LoadExtensionsResult` minus the runtime (the caller owns it)
/// (types.ts:1677-1683).
#[derive(Default)]
pub struct LoadExtensionsResult {
    pub extensions: Vec<Arc<LoadedExtension>>,
    pub errors: Vec<ExtensionLoadError>,
}

// ============================================================================
// Factory cache (loader.ts:142-164, 395-428)
// ============================================================================

/// Cache token: the (cwd, generation) pair a load was started with
/// (`ExtensionCacheToken`, loader.ts:146-149).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheToken {
    pub cwd: String,
    pub generation: u64,
}

/// Module cache keyed by canonical path, scoped to (cwd, generation)
/// (loader.ts:142-164). A cwd switch or an explicit [`FactoryCache::clear`]
/// (reload) invalidates every entry. Interior-mutable + `Clone` (shared
/// inner) so the owning host can hold it behind a lock (T15 W5 reload).
#[derive(Clone, Default)]
pub struct FactoryCache {
    inner: Arc<FactoryCacheInner>,
}

#[derive(Default)]
struct FactoryCacheInner {
    cwd: std::sync::RwLock<Option<String>>,
    generation: std::sync::atomic::AtomicU64,
    factories: std::sync::RwLock<HashMap<PathBuf, ExtensionFactory>>,
}

impl FactoryCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn read<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
        m.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write<T>(m: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
        m.write().unwrap_or_else(|e| e.into_inner())
    }

    /// `clearExtensionCache` (loader.ts:151-155).
    pub fn clear(&self) {
        Self::write(&self.inner.factories).clear();
        *Self::write(&self.inner.cwd) = None;
        self.inner
            .generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// `useExtensionCacheCwd` (loader.ts:157-164): a cwd change clears the
    /// cache; returns the token for this load pass.
    pub fn use_cwd(&self, cwd: &str) -> CacheToken {
        if Self::read(&self.inner.cwd)
            .as_deref()
            .is_some_and(|cached| cached != cwd)
        {
            self.clear();
        }
        *Self::write(&self.inner.cwd) = Some(cwd.to_owned());
        CacheToken {
            cwd: cwd.to_owned(),
            generation: self
                .inner
                .generation
                .load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    /// `isCurrentCacheToken` (loader.ts:395-401).
    pub fn is_current(&self, token: &CacheToken) -> bool {
        Self::read(&self.inner.cwd).as_deref() == Some(token.cwd.as_str())
            && self
                .inner
                .generation
                .load(std::sync::atomic::Ordering::SeqCst)
                == token.generation
    }

    /// Cached factory lookup, valid only under a current token
    /// (loader.ts:404-409).
    pub fn get(&self, path: &Path, token: &CacheToken) -> Option<ExtensionFactory> {
        if self.is_current(token) {
            Self::read(&self.inner.factories).get(path).cloned()
        } else {
            None
        }
    }

    /// Cache insert, valid only under a current token (loader.ts:424-426).
    pub fn insert(&self, path: PathBuf, factory: ExtensionFactory, token: &CacheToken) {
        if self.is_current(token) {
            Self::write(&self.inner.factories).insert(path, factory);
        }
    }
}

// ============================================================================
// Discovery (loader.ts:581-668, adapted to wasm entries)
// ============================================================================

/// `isExtensionFile` (loader.ts:581-583) adapted: bare `.wasm` files load
/// with `capabilities = []` (design §13 open item 2).
fn is_extension_file(name: &str) -> bool {
    name.ends_with(".wasm")
}

/// `resolveExtensionEntries` (loader.ts:594-624) adapted: a subdirectory is
/// an extension when it has a `rpi-extension.json` manifest naming a `wasm`
/// file that exists, or an `index.wasm`.
///
/// Generational installs (ADR-0050, [`crate::install_layout`]): the manifest
/// and entry points are looked up in the directory the container resolves
/// to — the generation its `current.json` names, else the directory itself.
/// A retired container (or an aside directory on its way out) resolves to nothing.
fn resolve_extension_entries(dir: &Path) -> Option<Vec<PathBuf>> {
    let dir = crate::install_layout::resolve_install_dir(dir)?;
    let manifest_path = dir.join("rpi-extension.json");
    if manifest_path.is_file()
        && let Ok(content) = std::fs::read_to_string(&manifest_path)
    {
        // #8337: BOM stripped before parse (pi-manifest.ts:19).
        let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
        if let Ok(manifest) = serde_json::from_str::<serde_json::Value>(content) {
            // `wasm` wins over `native` when both are present
            // (docs/extension-abi.md §5).
            for field in ["wasm", "native"] {
                if let Some(entry) = manifest.get(field).and_then(|w| w.as_str()) {
                    let resolved = dir.join(entry);
                    if resolved.is_file() {
                        return Some(vec![resolved]);
                    }
                }
            }
        }
    }

    let index_wasm = dir.join("index.wasm");
    if index_wasm.is_file() {
        return Some(vec![index_wasm]);
    }

    None
}

/// `discoverExtensionsInDir` (loader.ts:636-668): one level only — direct
/// `*.wasm` files, and subdirectories resolved via
/// [`resolve_extension_entries`]. Unreadable directories yield no entries
/// (loader.ts:662-665).
pub fn discover_extensions_in_dir(dir: &Path) -> Vec<PathBuf> {
    let mut discovered = Vec::new();

    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return discovered,
    };

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // `isFile() || isSymbolicLink()` (loader.ts:650).
        let is_file_like = file_type.is_file() || file_type.is_symlink();
        let is_dir_like = file_type.is_dir() || file_type.is_symlink();

        let name = entry.file_name();
        let name = name.to_string_lossy();

        if is_file_like && is_extension_file(&name) {
            discovered.push(entry_path);
            continue;
        }

        if is_dir_like
            && entry_path.is_dir()
            && let Some(entries) = resolve_extension_entries(&entry_path)
        {
            discovered.extend(entries);
        }
    }

    discovered
}

/// `getResourcePathKey` (source-info.ts:46-48 @ 23b38e60): canonical path
/// key for dedupe and the module cache — canonicalize when possible, fall
/// back to the lexically resolved absolute path for missing paths, and
/// case-fold on Windows (`getPathComparisonKey`). Synthetic paths stay as-is.
pub(crate) fn canonical_key(path: &Path) -> PathBuf {
    canonical_key_for(path, cfg!(windows))
}

/// [`canonical_key`] with an explicit Windows case-folding flag (test seam).
pub(crate) fn canonical_key_for(path: &Path, windows_case_insensitive: bool) -> PathBuf {
    if is_synthetic_path(&path.to_string_lossy()) {
        return path.to_path_buf();
    }
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        // Lexical `.`/`..` cleanup without touching the filesystem.
        let mut cleaned = PathBuf::new();
        for component in absolute.components() {
            use std::path::Component;
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if matches!(cleaned.components().next_back(), Some(Component::Normal(_))) {
                        cleaned.pop();
                    } else if !matches!(
                        cleaned.components().next_back(),
                        Some(Component::RootDir | Component::Prefix(_))
                    ) {
                        cleaned.push("..");
                    }
                }
                other => cleaned.push(other.as_os_str()),
            }
        }
        cleaned
    });
    if windows_case_insensitive {
        PathBuf::from(key.to_string_lossy().to_lowercase())
    } else {
        key
    }
}

// ============================================================================
// Loader
// ============================================================================

/// Inputs for a full discovery + load pass
/// (`discoverAndLoadExtensions` + `loadCurrentExtensionSet` merge,
/// loader.ts:673-721, resource-loader.ts:494-514).
pub struct DiscoverConfig {
    /// Working directory (`.rpi/extensions` discovery root).
    pub cwd: PathBuf,
    /// Agent dir (`~/.rpi/agent`; its `extensions/` subdirectory is
    /// discovered).
    pub agent_dir: PathBuf,
    /// CLI `-e` paths (temporary scope) — loaded first, even with
    /// `no_extensions` (resource-loader.ts:500-504).
    pub cli_paths: Vec<String>,
    /// Package/settings-resolved extension paths — after discovery.
    pub package_paths: Vec<String>,
    /// Inline factories — loaded last (resource-loader.ts:509-512).
    pub inline: Vec<InlineExtension>,
    /// Include project-local `.rpi/extensions` discovery. `false` under an
    /// untrusted project (resource-loader.ts:327-335 forces untrusted
    /// settings for the bootstrap pass, which excludes project-local
    /// extensions/packages).
    pub include_project_local: bool,
    /// `--no-extensions`: only CLI `-e` paths load
    /// (resource-loader.ts:500-504).
    pub no_extensions: bool,
    /// Include `builtin:<name>` paths. `false` for the pre-trust bootstrap
    /// pass: built-in extensions wait for the final pass
    /// (resource-loader.ts:668-671).
    pub include_builtins: bool,
}

/// State carried from the pre-trust bootstrap load into the final pass
/// (resource-loader.ts:520-571 `loadFinalExtensionSet`): already-loaded
/// extensions are reused, already-attempted paths are skipped, and inline
/// extensions trail in their original order.
pub struct PreTrustRecord {
    /// Extensions loaded pre-trust (inline factories, until path loading
    /// lands in W6).
    pub extensions: Vec<Arc<LoadedExtension>>,
    /// Load errors from the pre-trust pass (carried into the final result,
    /// resource-loader.ts:564-568).
    pub errors: Vec<ExtensionLoadError>,
}

/// Loads native extension factories and (W6) wasm modules into
/// [`LoadedExtension`]s sharing one [`ExtensionRuntime`]. `Clone` (both
/// fields are shared handles).
#[derive(Clone)]
pub struct ExtensionLoader {
    runtime: ExtensionRuntime,
    cache: FactoryCache,
}

impl ExtensionLoader {
    pub fn new(runtime: ExtensionRuntime) -> Self {
        ExtensionLoader {
            runtime,
            cache: FactoryCache::new(),
        }
    }

    pub fn runtime(&self) -> ExtensionRuntime {
        self.runtime.clone()
    }

    pub fn cache(&self) -> &FactoryCache {
        &self.cache
    }

    /// Replace the runtime handle (T15 W5 reload: factories re-run against
    /// the fresh runtime).
    pub fn set_runtime(&mut self, runtime: ExtensionRuntime) {
        self.runtime = runtime;
    }

    /// `loadExtensionFromFactory` (loader.ts:485-498) + inline naming /
    /// hidden (resource-loader.ts:900-910). Factory errors are isolated:
    /// the extension is dropped and the error recorded (loader.ts:476-479).
    pub async fn load_inline(
        &self,
        inline: &[InlineExtension],
        cwd: &Path,
    ) -> LoadExtensionsResult {
        let mut result = LoadExtensionsResult::default();

        // `builtin: true` entries supply `builtin:<name>` instead of
        // loading inline (types.ts:2215); they are filtered out before
        // naming, so anonymous numbering only counts inline factories
        // (resource-loader.ts:375 `extensionFactories`).
        let inline_factories: Vec<&InlineExtension> =
            inline.iter().filter(|input| !input.builtin()).collect();
        for (index, input) in inline_factories.iter().enumerate() {
            let extension_path = input.extension_path(index);
            let extension = Arc::new(LoadedExtension::new(&extension_path, &extension_path));
            let api = ExtensionApi::new(
                extension.clone(),
                self.runtime.clone(),
                cwd.to_string_lossy().into_owned(),
            );
            // `initializeExtension` (loader.ts:541-560 @ a69bef789): commit
            // on success, discard (rollback) on failure.
            let outcome = async {
                (input.factory())(api.clone()).await?;
                api.commit_load().await.map_err(|e| e.to_string())?;
                Ok::<(), String>(())
            }
            .await;
            match outcome {
                Ok(()) => {
                    // `extension.hidden` post-load (resource-loader.ts:905).
                    extension.set_hidden(input.hidden());
                    result.extensions.push(extension);
                }
                Err(error) => {
                    api.discard_load();
                    result.errors.push(ExtensionLoadError {
                        path: extension_path,
                        error,
                    });
                }
            }
        }

        result
    }

    /// `loadExtension` for filesystem paths (loader.ts:454-480): `.wasm`
    /// guest modules. Errors are isolated per path — one bad extension
    /// never blocks the rest. `builtin:` paths are unknown here (the
    /// discovery passes use [`Self::load_paths_with_builtins`]).
    pub async fn load_paths(&self, paths: &[PathBuf], cwd: &Path) -> LoadExtensionsResult {
        self.load_paths_with_builtins(paths, cwd, &BuiltinRegistry::new())
            .await
    }

    /// [`Self::load_paths`] plus the `builtin:<name>` code registry
    /// (resource-loader.ts:706-736 `loadExtensionPaths`). The expanded
    /// target order follows the input path order, so a `builtin:` path
    /// keeps its position in the final extension order.
    pub async fn load_paths_with_builtins(
        &self,
        paths: &[PathBuf],
        cwd: &Path,
        builtins: &BuiltinRegistry,
    ) -> LoadExtensionsResult {
        let mut result = LoadExtensionsResult::default();
        let token = self.cache.use_cwd(&cwd.to_string_lossy());
        // Directory entries resolve to their declared entry points first,
        // then one-level discovery (loader.ts:705-716).
        let mut expanded: Vec<LoadTarget> = Vec::new();
        for path in paths {
            let raw = path.to_string_lossy();
            if let Some(name) = builtin_path_name(&raw) {
                expanded.push(LoadTarget::Builtin(name.to_owned()));
            } else if path.is_dir() {
                if let Some(entries) = resolve_extension_entries(path) {
                    expanded.extend(entries.into_iter().map(LoadTarget::File));
                } else {
                    expanded.extend(
                        discover_extensions_in_dir(path)
                            .into_iter()
                            .map(LoadTarget::File),
                    );
                }
            } else {
                expanded.push(LoadTarget::File(path.clone()));
            }
        }
        for target in &expanded {
            let outcome = match target {
                LoadTarget::File(path) => self.load_one_path(path, cwd, &token).await,
                LoadTarget::Builtin(name) => self.load_builtin(name, builtins, cwd).await,
            };
            match outcome {
                Ok(extension) => result.extensions.push(extension),
                Err(error) => result.errors.push(ExtensionLoadError {
                    path: match target {
                        LoadTarget::File(path) => path.to_string_lossy().into_owned(),
                        LoadTarget::Builtin(name) => format!("{BUILTIN_PATH_PREFIX}{name}"),
                    },
                    error,
                }),
            }
        }
        result
    }

    /// Load one `builtin:<name>` extension (resource-loader.ts:714-733):
    /// unknown names report `Unknown built-in extension: <path>`; loaded
    /// builtins are hidden and carry the registry's `replaceable` flag.
    async fn load_builtin(
        &self,
        name: &str,
        builtins: &BuiltinRegistry,
        cwd: &Path,
    ) -> Result<Arc<LoadedExtension>, String> {
        let path = format!("{BUILTIN_PATH_PREFIX}{name}");
        let Some(builtin) = builtins.get(name) else {
            return Err(format!("Unknown built-in extension: {path}"));
        };
        let extension = Arc::new(LoadedExtension::new(&path, &path));
        let api = ExtensionApi::new(
            extension.clone(),
            self.runtime.clone(),
            cwd.to_string_lossy().into_owned(),
        );
        let outcome = async {
            (builtin.factory)(api.clone()).await?;
            api.commit_load().await.map_err(|e| e.to_string())?;
            Ok::<(), String>(())
        }
        .await;
        match outcome {
            Ok(()) => {
                // `extension.hidden = true` / `replaceable` post-load
                // (resource-loader.ts:730-731).
                extension.set_hidden(true);
                extension.set_builtin(true);
                extension.set_replaceable(builtin.replaceable);
                Ok(extension)
            }
            Err(error) => {
                api.discard_load();
                Err(error)
            }
        }
    }

    /// Load one `.wasm` entry (loader.ts:454-480 `loadExtension`): resolve
    /// capabilities (manifest vs bare), compile via the cwd+generation
    /// cache, run `rpi_extension_init`.
    async fn load_one_path(
        &self,
        path: &Path,
        cwd: &Path,
        token: &CacheToken,
    ) -> Result<Arc<LoadedExtension>, String> {
        let capabilities = wasm_capabilities_for(path)?;
        // Native (abi_stable) plugins dispatch by extension; no compile
        // cache (the OS caches the dylib).
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("so" | "dll" | "dylib")
        ) {
            return self.load_native_path(path, cwd, capabilities).await;
        }
        let path_str = path.to_string_lossy().into_owned();
        let extension = Arc::new(LoadedExtension::new(&path_str, &path_str));
        let api = ExtensionApi::new(
            extension.clone(),
            self.runtime.clone(),
            cwd.to_string_lossy().into_owned(),
        );

        let factory = match self.cache.get(path, token) {
            Some(factory) => factory,
            None => {
                let bytes = std::fs::read(path).map_err(|e| {
                    format!("Failed to load extension: read {}: {e}", path.display())
                })?;
                let module = crate::wasm::compile_module(&bytes)
                    .map_err(|e| format!("Failed to load extension: compile: {e}"))?;
                let factory: ExtensionFactory = Arc::new(move |api| {
                    let module = module.clone();
                    let capabilities = capabilities.clone();
                    Box::pin(async move {
                        let guest =
                            crate::wasm::instantiate_and_init(&module, api.clone(), capabilities)
                                .await?;
                        // The guest thread lives on the extension object.
                        api.extension().set_wasm_guest(guest);
                        Ok(())
                    })
                });
                self.cache
                    .insert(path.to_path_buf(), factory.clone(), token);
                factory
            }
        };
        // `initializeExtension` (loader.ts:541-560): commit/discard.
        let outcome = async {
            factory(api.clone())
                .await
                .map_err(|e| format!("Failed to load extension: {e}"))?;
            api.commit_load()
                .await
                .map_err(|e| format!("Failed to load extension: {e}"))?;
            Ok::<(), String>(())
        }
        .await;
        match outcome {
            Ok(()) => Ok(extension),
            Err(error) => {
                api.discard_load();
                Err(error)
            }
        }
    }

    /// Load a native (abi_stable) plugin path (T15 W7).
    async fn load_native_path(
        &self,
        path: &Path,
        cwd: &Path,
        capabilities: std::collections::HashSet<crate::wasm::Capability>,
    ) -> Result<Arc<LoadedExtension>, String> {
        let path_str = path.to_string_lossy().into_owned();
        let extension = Arc::new(LoadedExtension::new(&path_str, &path_str));
        let api = ExtensionApi::new(
            extension.clone(),
            self.runtime.clone(),
            cwd.to_string_lossy().into_owned(),
        );
        // `initializeExtension` (loader.ts:541-560): commit/discard.
        let outcome = async {
            crate::native::load_native_plugin(path, api.clone(), capabilities)
                .await
                .map_err(|e| format!("Failed to load extension: {e}"))?;
            api.commit_load()
                .await
                .map_err(|e| format!("Failed to load extension: {e}"))?;
            Ok::<(), String>(())
        }
        .await;
        match outcome {
            Ok(()) => Ok(extension),
            Err(error) => {
                api.discard_load();
                Err(error)
            }
        }
    }

    /// Assemble the ordered, canonically deduped path list
    /// (loader.ts:673-721 reordered to the resource-loader load order,
    /// resource-loader.ts:494-514):
    ///
    /// 1. CLI `-e` paths (always, even with `no_extensions`)
    /// 2. project-local `.rpi/extensions/` (when included)
    /// 3. global `<agent_dir>/extensions/`
    /// 4. package/settings paths
    ///
    /// Sources 2-4 are skipped with `no_extensions`
    /// (resource-loader.ts:500-504). First occurrence wins on canonical
    /// dedupe (loader.ts:684-692).
    pub fn resolve_paths(config: &DiscoverConfig) -> Vec<PathBuf> {
        fn add_paths(paths: Vec<PathBuf>, all: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>) {
            for path in paths {
                let key = canonical_key(&path);
                if seen.insert(key) {
                    all.push(path);
                }
            }
        }

        let mut all_paths: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();

        // 1. CLI `-e` (resolved relative to cwd, loader.ts:703-718).
        let cli: Vec<PathBuf> = config
            .cli_paths
            .iter()
            .map(|p| expand_cli_path(p, &config.cwd))
            .collect();
        add_paths(cli, &mut all_paths, &mut seen);

        if !config.no_extensions {
            // 2. project-local (loader.ts:694-696).
            if config.include_project_local {
                let local_dir = config.cwd.join(".rpi").join("extensions");
                add_paths(
                    discover_extensions_in_dir(&local_dir),
                    &mut all_paths,
                    &mut seen,
                );
            }

            // 3. global (loader.ts:698-700).
            let global_dir = config.agent_dir.join("extensions");
            add_paths(
                discover_extensions_in_dir(&global_dir),
                &mut all_paths,
                &mut seen,
            );

            // 4. package/settings paths.
            let package: Vec<PathBuf> = config
                .package_paths
                .iter()
                .map(|p| expand_cli_path(p, &config.cwd))
                .collect();
            add_paths(package, &mut all_paths, &mut seen);
        }

        // `Built-in extensions wait for the final pass`
        // (resource-loader.ts:668-671): the bootstrap pass drops them even
        // when a CLI `-e builtin:<name>` named one.
        if !config.include_builtins {
            all_paths.retain(|path| builtin_path_name(&path.to_string_lossy()).is_none());
        }

        all_paths
    }

    /// Full discovery + load pass: paths in [`Self::resolve_paths`] order,
    /// then inline factories (resource-loader.ts:509-512).
    pub async fn discover_and_load(&self, config: &DiscoverConfig) -> LoadExtensionsResult {
        let builtins = builtin_registry(&config.inline);
        let all_paths = Self::resolve_paths(config);
        let mut result = self
            .load_paths_with_builtins(&all_paths, &config.cwd, &builtins)
            .await;

        // Inline factories tail (builtin entries are skipped).
        let mut inline_result = self.load_inline(&config.inline, &config.cwd).await;
        result.extensions.append(&mut inline_result.extensions);
        result.errors.append(&mut inline_result.errors);

        result
    }

    /// Final-pass load after a pre-trust bootstrap
    /// (`loadFinalExtensionSet`, resource-loader.ts:520-571): paths already
    /// loaded pre-trust are reused, pre-trust failures are not retried,
    /// pre-trust extensions are ordered by the FINAL path list (a pre-trust
    /// load outside the final path set — e.g. `--no-extensions` dropping
    /// global discovery — is discarded, :543-564), inline factories are NOT
    /// re-run and trail in their pre-trust order (:556-558), and pre-trust
    /// errors carry into the result (:564-568).
    pub async fn discover_and_load_reuse(
        &self,
        config: &DiscoverConfig,
        pre_trust: &PreTrustRecord,
    ) -> LoadExtensionsResult {
        let builtins = builtin_registry(&config.inline);
        let all_paths = Self::resolve_paths(config);

        // `preloadedByPath` (:543-548): pre-trust PATH extensions keyed by
        // canonical path; inline extensions are excluded (they trail the
        // final order, :556-558).
        let mut loaded: HashMap<PathBuf, Arc<LoadedExtension>> = pre_trust
            .extensions
            .iter()
            .filter(|ext| !ext.path.starts_with("<inline:"))
            .map(|ext| (canonical_key(Path::new(&ext.resolved_path)), ext.clone()))
            .collect();

        // `failedPreloadPaths` (:549-553): pre-trust attempts that errored
        // are not retried in the final pass.
        let failed: HashSet<PathBuf> = pre_trust
            .errors
            .iter()
            .map(|error| canonical_key(Path::new(&error.path)))
            .collect();

        let remaining: Vec<PathBuf> = all_paths
            .iter()
            .filter(|path| {
                let key = canonical_key(path);
                !loaded.contains_key(&key) && !failed.contains(&key)
            })
            .cloned()
            .collect();
        let result = self
            .load_paths_with_builtins(&remaining, &config.cwd, &builtins)
            .await;

        // `loadedByPath` (:554-555): pre-trust reuse + fresh loads.
        for ext in &result.extensions {
            loaded.insert(canonical_key(Path::new(&ext.resolved_path)), ext.clone());
        }

        // `orderedExtensions` (:560-564): the FINAL path order decides the
        // extension order (a pre-trust extension whose path is not in the
        // final set is dropped); pre-trust inline extensions trail.
        let mut extensions: Vec<Arc<LoadedExtension>> = all_paths
            .iter()
            .filter_map(|path| loaded.get(&canonical_key(path)).cloned())
            .collect();
        extensions.extend(
            pre_trust
                .extensions
                .iter()
                .filter(|ext| ext.path.starts_with("<inline:"))
                .cloned(),
        );

        // `errors: [...preTrustExtensions.errors, ...remainingExtensions.errors]`
        let mut errors = pre_trust.errors.clone();
        errors.extend(result.errors);
        LoadExtensionsResult { extensions, errors }
    }
}

/// Resolve a CLI/configured path against cwd (`resolvePath(p, cwd)`,
/// loader.ts:704). `~` expansion lands with the config module integration
/// (W7); relative paths resolve against `cwd`.
fn expand_cli_path(path: &str, cwd: &Path) -> PathBuf {
    // `resolveExtensionLoadPath` (resource-loader.ts:703): synthetic paths
    // (`builtin:<name>` and `<...>`) are not filesystem paths.
    if is_synthetic_path(path) {
        return PathBuf::from(path);
    }
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { cwd.join(p) }
}

/// `isSyntheticPath` (source-info.ts:26): `builtin:<name>` or an
/// angle-bracket path such as `<inline:name>` names no file.
pub fn is_synthetic_path(path: &str) -> bool {
    path.starts_with(BUILTIN_PATH_PREFIX) || path.starts_with('<')
}

/// Expanded load target: a filesystem entry or a `builtin:<name>` code
/// path.
enum LoadTarget {
    File(PathBuf),
    Builtin(String),
}

// ============================================================================
// Wasm manifest + capabilities (design §13 open item 2)
// ============================================================================

/// `rpi-extension.json` (directory-level manifest).
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct WasmManifest {
    // name/version/wasm/description are discovery/display metadata; the W6
    // loader only enforces `rpiAbi` + `capabilities` (display lands with
    // the W7 install management).
    #[allow(dead_code)]
    name: Option<String>,
    #[allow(dead_code)]
    version: Option<String>,
    #[allow(dead_code)]
    description: Option<String>,
    #[allow(dead_code)]
    wasm: Option<String>,
    capabilities: Option<Vec<String>>,
    rpi_abi: Option<u32>,
    /// Native (abi_stable) plugin library path — package-relative
    /// (docs/extension-abi.md §5; mutually exclusive with `wasm`, which
    /// wins when both are present). Discovery reads it off the raw
    /// manifest Value (`resolve_extension_entries`); this typed mirror
    /// only documents the schema.
    #[allow(dead_code)]
    native: Option<String>,
}

/// Locate the manifest governing a `.wasm` entry: the package directory
/// containing `rpi-extension.json` within two levels above the file (the
/// manifest's `wasm` field is package-relative, e.g. `dist/x.wasm`).
fn find_manifest(wasm_path: &Path) -> Option<PathBuf> {
    let mut dir = wasm_path.parent();
    for _ in 0..2 {
        let current = dir?;
        let candidate = current.join("rpi-extension.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = current.parent();
    }
    None
}

/// The resolved plugin kind for a discovered entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    Wasm,
    Native,
}

/// Resolve the capability set for a plugin entry: bare files (no manifest)
/// get `[]` (event subscription only, per the W6 spec); manifests validate
/// `rpiAbi` and map capability strings.
fn wasm_capabilities_for(
    wasm_path: &Path,
) -> Result<std::collections::HashSet<crate::wasm::Capability>, String> {
    let Some(manifest_path) = find_manifest(wasm_path) else {
        return Ok(std::collections::HashSet::new());
    };
    let content = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to load extension: read manifest: {e}"))?;
    // #8337: BOM stripped before parse (pi-manifest.ts:19).
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(&content);
    let manifest: WasmManifest = serde_json::from_str(content).map_err(|e| {
        format!(
            "Failed to load extension: parse {}: {e}",
            manifest_path.display()
        )
    })?;
    match manifest.rpi_abi {
        Some(crate::wasm::RPI_ABI_VERSION) => {}
        other => {
            return Err(format!(
                "Failed to load extension: unsupported rpiAbi {other:?} (host implements {})",
                crate::wasm::RPI_ABI_VERSION
            ));
        }
    }
    let mut capabilities = std::collections::HashSet::new();
    for name in manifest.capabilities.unwrap_or_default() {
        match crate::wasm::Capability::parse(&name) {
            Some(capability) => {
                capabilities.insert(capability);
            }
            None => {
                return Err(format!(
                    "Failed to load extension: unknown capability \"{name}\" in {}",
                    manifest_path.display()
                ));
            }
        }
    }
    Ok(capabilities)
}

#[cfg(test)]
mod canonical_key_tests {
    use super::*;

    /// V111-04 R2-B11: synthetic paths stay verbatim, existing paths follow
    /// symlinks, missing paths use the lexical absolute key, and Windows
    /// case-folds the comparison key.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("rpi-loader-{tag}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&root).expect("dir");
            TempDir(root)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canonical_key_dedupes_symlinks_and_folds_windows_case() {
        assert_eq!(
            canonical_key_for(Path::new("builtin:mcp"), false),
            PathBuf::from("builtin:mcp")
        );
        let tmp = TempDir::new("canonical-key");
        let root = tmp.0.clone();
        let target = root.join("target.json");
        std::fs::write(&target, "{}").expect("write");
        let alias = root.join("alias.json");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &alias).expect("symlink");
        #[cfg(not(unix))]
        std::fs::write(&alias, "{}").expect("copy");
        assert_eq!(
            canonical_key_for(&target, false),
            canonical_key_for(&alias, false)
        );
        assert_eq!(
            canonical_key_for(&root.join("sub/../missing"), false),
            canonical_key_for(&root.join("missing"), false)
        );
        assert_eq!(
            canonical_key_for(&root.join("Case.TXT"), true),
            canonical_key_for(&root.join("case.txt"), true)
        );
    }
}
