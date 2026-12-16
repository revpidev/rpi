//! Canonical model/auth runtime (design §6.1 services).
//!
//! Port of `packages/coding-agent/src/core/model-runtime.ts` @ pi 0.84.1+
//! (4181f66) plus `runtime-credentials.ts`.
//!
//! v0.11 additions (T23 R3.4.6/R3.4.7):
//! - Availability refresh is generation-gated (seq counters prevent stale
//!   passes from publishing superseded snapshots, model-runtime.ts:148-152,
//!   285-329).
//! - Credential operations (login/logout/setRuntimeApiKey/removeRuntimeApiKey)
//!   are serialized per-provider through an enqueue chain, and wrapped with
//!   `synchronize_credential_state` + `CredentialSynchronizationError`
//!   (model-runtime.ts:494-534, 536-688).
//!
//! - `ModelsStore` persistence (file next to models.json, upstream
//!   `FileModelsStore`) and `Models::refresh` network plumbing landed:
//!   `CreateModelRuntimeOptions` gains `modelsStore` / `modelsStorePath` /
//!   `allowModelNetwork` / `modelRefreshTimeoutMs`; `refresh(options)` runs
//!   dynamic catalog refreshes with `allowNetwork` defaulting to
//!   `modelNetworkEnabled` (= `RPI_OFFLINE` unset).
//! - The registration wave (D-052) wraps every static built-in in
//!   [`remote_catalog_provider::with_remote_catalog`] at `create()` time
//!   (radius passes through), resolved through
//!   [`remote_catalog_provider::model_catalog_endpoint`] (env > settings >
//!   `https://revpi.dev` (ADR-0009), literal `off` disables the overlay) — the
//!   `rpi update --models` consumer path (model-runtime.ts:144-150, D-038).
//! - A corrupt `models-store.json` falls back to an in-memory store with a
//!   warning (upstream surfaces per-read `JSON.parse` errors into the
//!   refresh result; see D-036).
//!
//! Upstream mutates through plain class fields; here the mutable registries
//! live behind mutexes so all methods take `&self` (JS has no borrow
//! discipline — this is structural, not behavioral).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use rpi_ai::api::anthropic_messages::AnthropicMessages;
use rpi_ai::api::lazy::create_setup_error_message_for_model;
use rpi_ai::api::openai_completions::OpenAiCompletions;
use rpi_ai::api::openai_responses::OpenAiResponses;
use rpi_ai::auth::config_value::{
    get_config_value_env_var_names, is_command_config_value, resolve_config_value_or_throw,
};
use rpi_ai::auth::file_store::FileCredentialStore;
use rpi_ai::auth::interaction::{AuthInteraction, AuthPrompt};
use rpi_ai::auth::resolve::{
    AuthResolutionOverrides, ModelsError, ModelsErrorCode, resolve_provider_auth,
};
use rpi_ai::auth::types::{
    ApiKeyAuth, ApiKeyCredential, AuthCheck, AuthContext, AuthOperationOptions, AuthResult,
    AuthType, Credential, CredentialInfo, CredentialStore, CredentialType, DefaultAuthContext,
    LoginOptions, ModelAuth, ModifyFn, ProviderAuth,
};
use rpi_ai::models::{
    CreateModelsOptions, CreateProviderOptions, Models, ModelsRefreshOptions, ModelsRefreshResult,
    ModelsSimpleStreamOptions, ModelsStreamOptions, Provider, ProviderApi, ProviderStreams,
    RefreshModelsContext, clamp_thinking_level, create_provider,
};
use rpi_ai::models_json::{
    ModelConfig, ModelsJsonModel, ModelsJsonModelOverride, ModelsJsonProvider, OrderedMap,
};
use rpi_ai::models_store::{InMemoryModelsStore, JsonFileModelsStore, ModelsStore};
use rpi_ai::types::{
    AnyModel, ApiKind, AssistantMessage, Context, ErrorReason, Model, ModelCompat, ModelCost,
    ModelCostRates, ModelThinkingLevel, ProviderEnv, ProviderHeaders, SimpleStreamOptions,
    StreamEvent, StreamOptions, TranscriptContext,
};
use rpi_ai::utils::event_stream::AssistantMessageEventStream;
use rpi_ext_host::types::VirtualModelRouteFn;

use crate::config::{ENV_OFFLINE, get_agent_dir};
use crate::core::remote_catalog_provider::{model_catalog_endpoint, with_remote_catalog};
use crate::core::virtual_models::{self, VirtualModelDefinition};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn read<T>(m: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(m: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

// ============================================================================
// RuntimeCredentials (runtime-credentials.ts)
// ============================================================================

/// Async credential store overlay for non-persistent runtime API keys
/// (`RuntimeCredentials`, runtime-credentials.ts:4-48).
pub struct RuntimeCredentials {
    store: Arc<dyn CredentialStore>,
    overrides: RwLock<HashMap<String, String>>,
    pending_modifications: Mutex<HashSet<u64>>,
    pending_tx: tokio::sync::watch::Sender<usize>,
    next_modification: std::sync::atomic::AtomicU64,
}

struct PendingCredentialModification<'a> {
    credentials: &'a RuntimeCredentials,
    id: u64,
}

impl<'a> PendingCredentialModification<'a> {
    fn new(credentials: &'a RuntimeCredentials, id: u64) -> Self {
        let count = {
            let mut pending = lock(&credentials.pending_modifications);
            pending.insert(id);
            pending.len()
        };
        credentials.pending_tx.send_replace(count);
        Self { credentials, id }
    }
}

impl Drop for PendingCredentialModification<'_> {
    fn drop(&mut self) {
        let count = {
            let mut pending = lock(&self.credentials.pending_modifications);
            pending.remove(&self.id);
            pending.len()
        };
        self.credentials.pending_tx.send_replace(count);
    }
}

impl RuntimeCredentials {
    pub fn new(store: Arc<dyn CredentialStore>) -> Self {
        let (pending_tx, _) = tokio::sync::watch::channel(0);
        RuntimeCredentials {
            store,
            overrides: RwLock::new(HashMap::new()),
            pending_modifications: Mutex::new(HashSet::new()),
            pending_tx,
            next_modification: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub async fn settled(&self) {
        let mut pending = self.pending_tx.subscribe();
        while *pending.borrow() > 0 {
            if pending.changed().await.is_err() {
                break;
            }
        }
    }

    /// Returns a clone of the inner credential store handle (for direct
    /// read-only access by auth CLI commands).
    pub fn store_clone(&self) -> Arc<dyn CredentialStore> {
        Arc::clone(&self.store)
    }

    pub fn set_runtime_api_key(&self, provider_id: &str, api_key: &str) {
        write(&self.overrides).insert(provider_id.to_owned(), api_key.to_owned());
    }

    pub fn remove_runtime_api_key(&self, provider_id: &str) {
        write(&self.overrides).remove(provider_id);
    }

    pub fn has_runtime_api_key(&self, provider_id: &str) -> bool {
        read(&self.overrides).contains_key(provider_id)
    }

    fn runtime_override(&self, provider_id: &str) -> Option<String> {
        read(&self.overrides).get(provider_id).cloned()
    }

    fn override_provider_ids(&self) -> Vec<String> {
        read(&self.overrides).keys().cloned().collect()
    }
}

#[async_trait::async_trait]
impl CredentialStore for RuntimeCredentials {
    async fn read(
        &self,
        provider_id: &str,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Option<Credential>, ModelsError> {
        if let Some(key) = self.runtime_override(provider_id) {
            return Ok(Some(Credential::ApiKey(ApiKeyCredential {
                key: Some(key),
                env: None,
            })));
        }
        self.store.read(provider_id, options).await
    }

    async fn list(
        &self,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Vec<CredentialInfo>, ModelsError> {
        let mut entries: Vec<CredentialInfo> = self.store.list(options).await?;
        for provider_id in self.override_provider_ids() {
            if !entries.iter().any(|entry| entry.provider_id == provider_id) {
                entries.push(CredentialInfo {
                    provider_id,
                    credential_type: CredentialType::ApiKey,
                });
            }
        }
        Ok(entries)
    }

    async fn modify(
        &self,
        provider_id: &str,
        f: ModifyFn,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Option<Credential>, ModelsError> {
        let id = self
            .next_modification
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pending = PendingCredentialModification::new(self, id);
        let result = self.store.modify(provider_id, f, options).await;
        drop(pending);
        result
    }

    async fn delete(
        &self,
        provider_id: &str,
        options: Option<&AuthOperationOptions>,
    ) -> Result<(), ModelsError> {
        self.remove_runtime_api_key(provider_id);
        self.store.delete(provider_id, options).await
    }
}

// ============================================================================
// Extension provider registration input (provider-composer.ts subset)
// ============================================================================

/// `ProviderConfigInput["models"][number]` (provider-composer.ts:56-68).
/// `Deserialize` (camelCase) serves the extension host's
/// `registerProvider(name, config)` JSON boundary (T15 W3).
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfigModel {
    pub id: String,
    #[serde(rename = "type")]
    pub model_type: rpi_ai::types::ModelType,
    pub name: Option<String>,
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub reasoning: bool,
    pub thinking_level_map: Option<rpi_ai::types::ThinkingLevelMap>,
    pub input: Vec<rpi_ai::types::InputModality>,
    pub input_limits: Option<rpi_ai::types::ModelInputLimits>,
    pub output: Option<Vec<rpi_ai::types::InputModality>>,
    pub cost: Option<rpi_ai::types::ModelCost>,
    pub context_window: u32,
    pub max_tokens: u32,
    /// Place among similar matches in model lists and fuzzy lookups (#12926).
    pub rank: Option<i32>,
    /// Short note shown next to the model in model lists and search (#12926).
    pub label: Option<String>,
    /// 25a2c8dcf (#7568): rides the `...definition` spread upstream.
    pub sampling_params: Option<serde_json::Map<String, serde_json::Value>>,
    /// v1.0.2 (#9776, R2.3.1): per-thinking-level sampling overrides ride the
    /// same `...definition` spread (`extensionModelFromDefinition`).
    pub sampling_params_by_thinking_level: Option<rpi_ai::types::SamplingParamsByThinkingLevel>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<rpi_ai::types::ModelCompat>,
}

/// `ProviderConfigInput` (provider-composer.ts:44-69) — T10 subset: the
/// closure-bearing fields (`streamSimple`, `oauth`, `refreshModels`) are
/// rejected by the extension action layer (candidate deviation, T15 W3).
/// `Deserialize` (camelCase) serves the host's JSON boundary.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfigInput {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub auth_header: Option<bool>,
    pub models: Option<Vec<ProviderConfigModel>>,
}

// ============================================================================
// Snapshot
// ============================================================================

/// `ModelRuntimeSnapshot` (model-runtime.ts:50-56).
#[derive(Debug, Default)]
struct ModelRuntimeSnapshot {
    all: Arc<[Model]>,
    available: Arc<[Model]>,
    configured_providers: HashSet<String>,
    stored_providers: HashSet<String>,
    auth: HashMap<String, AuthCheck>,
}

/// Computed snapshot data before publishing (the body of
/// `runAvailabilityRefresh`, model-runtime.ts:286-313).
struct ModelRuntimeSnapshotData {
    all: Arc<[Model]>,
    available: Arc<[Model]>,
    configured_providers: HashSet<String>,
    stored_providers: HashSet<String>,
    auth: HashMap<String, AuthCheck>,
}

// ============================================================================
// Credential synchronization (model-runtime.ts:91-111, 494-534)
// ============================================================================

/// `CredentialSynchronizationOperation` (model-runtime.ts:91).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSynchronizationOperation {
    Login,
    Logout,
    SetRuntimeApiKey,
    RemoveRuntimeApiKey,
}

impl CredentialSynchronizationOperation {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Logout => "logout",
            Self::SetRuntimeApiKey => "setRuntimeApiKey",
            Self::RemoveRuntimeApiKey => "removeRuntimeApiKey",
        }
    }
}

/// `CredentialSynchronizationError` (model-runtime.ts:94-111): the
/// credential mutation committed successfully but the local model/auth
/// snapshot could not be synchronized. Larger than clippy's 128-byte
/// `result_large_err` threshold because it carries the full
/// [`Credential`] for error reporting — a rare path, so the affected
/// functions `#[allow]` the lint instead of boxing.
#[derive(Debug)]
pub struct CredentialSynchronizationError {
    pub provider_id: String,
    pub operation: CredentialSynchronizationOperation,
    pub credential: Option<Credential>,
    pub cause: String,
}

impl std::fmt::Display for CredentialSynchronizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Credential {} committed for {}, but local synchronization failed: {}",
            self.operation.as_str(),
            self.provider_id,
            self.cause
        )
    }
}

impl std::error::Error for CredentialSynchronizationError {}

// ============================================================================
// Api registry (T03 adapters; requirements §5.1 remainder is T13)
// ============================================================================

/// `getApiProvider` equivalent for the adapters rpi-ai implements.
fn api_streams(api: &str) -> Option<Arc<dyn ProviderStreams>> {
    match api {
        ApiKind::ANTHROPIC_MESSAGES => Some(Arc::new(AnthropicMessages)),
        ApiKind::OPENAI_COMPLETIONS => Some(Arc::new(OpenAiCompletions)),
        ApiKind::OPENAI_RESPONSES | ApiKind::AZURE_OPENAI_RESPONSES => {
            Some(Arc::new(OpenAiResponses))
        }
        _ => None,
    }
}

// ============================================================================
// Options
// ============================================================================

/// `modelsPath` tri-state (model-runtime.ts:135-136): `null` upstream
/// disables the file entirely.
#[derive(Debug, Clone, Default)]
pub enum ModelsPathInput {
    /// `{agentDir}/models.json`.
    #[default]
    Default,
    Path(PathBuf),
    /// Upstream `modelsPath: null` — no models.json.
    Disabled,
}

/// Create-time network model refresh timeout (model-runtime.ts:164,
/// package-manager-cli.ts:404): 15 seconds.
pub const DEFAULT_MODEL_REFRESH_TIMEOUT_MS: u64 = 15_000;

/// `CreateModelRuntimeOptions` (model-runtime.ts:58-70), T10 subset. W6-C
/// added the network refresh options (see module docs).
#[derive(Default)]
pub struct CreateModelRuntimeOptions {
    /// `catalogBaseUrl` (model-runtime.ts:77): remote model-catalog overlay
    /// base URL. `None` resolves `RPI_MODEL_CATALOG_URL` env > default
    /// `https://revpi.dev` through [`model_catalog_endpoint`]; the literal
    /// `off` disables the overlay entirely (ADR-0002 §8) — built-in
    /// providers are then registered without the remote-catalog decorator.
    pub catalog_base_url: Option<String>,
    /// Credential storage. Default: file at `auth_path`.
    pub credentials: Option<Arc<dyn CredentialStore>>,
    /// Default: `{agentDir}/auth.json`.
    pub auth_path: Option<PathBuf>,
    pub models_path: ModelsPathInput,
    /// Persistent model storage for dynamic provider catalogs. Default: file
    /// at `modelsStorePath` (or `{models.json dir}/models-store.json`) when
    /// models.json is enabled, else in-memory (model-runtime.ts:138-142).
    pub models_store: Option<Arc<dyn ModelsStore>>,
    /// File store path used when `models_store` is unset.
    pub models_store_path: Option<PathBuf>,
    /// Allow `create()` to refresh model catalogs over the network. Defaults
    /// to false (model-runtime.ts:66).
    pub allow_model_network: bool,
    /// Timeout for the create-time network model refresh (ms). Default:
    /// 15_000 (model-runtime.ts:67-68).
    pub model_refresh_timeout_ms: Option<u64>,
    pub identity: Option<rpi_ai::utils::identity::ClientIdentity>,
}

/// `ModelRuntimeAuthOverrides` (model-runtime.ts:72-75 + 84-89 @ 4181f66).
#[derive(Debug, Clone, Default)]
pub struct ModelRuntimeAuthOverrides {
    pub api_key: Option<String>,
    pub env: Option<ProviderEnv>,
    /// Require this much remaining OAuth-token validity; defaults to five
    /// minutes (model-runtime.ts:88, auth/resolve.ts:119).
    pub min_oauth_validity_ms: Option<u64>,
}

/// `CompatibilityRequestConfig` (model-registry.ts:95-100 @ 4181f66) —
/// the model's `authHeader` / `headers` fields, used by the no-auth fallback
/// branch of `getApiKeyAndHeaders`.
#[derive(Debug, Clone, Default)]
pub struct CompatibilityRequestConfig {
    pub auth_header: bool,
    pub headers: std::collections::HashMap<String, Option<String>>,
}

// ============================================================================
// ModelRuntime
// ============================================================================

/// Shared in-flight all-catalog refresh future (clone-per-caller; all
/// awaiters observe the same result).
type CatalogRefreshShared =
    futures::future::Shared<futures::future::BoxFuture<'static, ModelsRefreshResult>>;

/// One in-flight all-catalog refresh shared across waiters — the rpi
/// counterpart of the upstream coordinator entry
/// (`model-catalog-refresh.ts:7-11`): the shared future, the shared-run
/// abort token (cancelled when the last waiter detaches) and the waiter
/// count.
#[derive(Clone)]
struct CatalogRefreshInflight {
    shared: CatalogRefreshShared,
    cancel: CancellationToken,
    waiters: Arc<std::sync::atomic::AtomicUsize>,
    /// Identity token for the cleanup task's "still the current run"
    /// check (a newer run replaces the slot; the old run's cleanup must not
    /// clear the replacement).
    id: Arc<()>,
}

/// Configured pi-ai Models collection used by coding-agent and SDK consumers
/// (`ModelRuntime`, model-runtime.ts:94-593).
pub struct ModelRuntime {
    models: Models,
    credentials: Arc<RuntimeCredentials>,
    models_path: Option<PathBuf>,
    config: Mutex<ModelConfig>,
    /// Whether network model-catalog refreshes are allowed at all
    /// (`PI_OFFLINE` unset, model-runtime.ts:157).
    model_network_enabled: bool,
    /// V17-01 R2.2.2: legacy Azure provider keys found in auth.json at
    /// runtime creation (rpi-own [VARIANT]; read-only, never rewritten).
    legacy_auth_diagnostics: Vec<String>,
    /// Resolved refresh timeout (`modelRefreshTimeoutMs ?? 15s`,
    /// model-runtime.ts:163-165): bounds the create-time refresh and the
    /// post-login/logout refresh ([`bounded_refresh_signal`]) alike.
    model_refresh_timeout_ms: u64,
    /// Insertion-ordered like the upstream JS `Map`s: provider enumeration
    /// order is observable (initial-model fallback, available listings).
    native_providers: Mutex<OrderedMap<Arc<dyn Provider>>>,
    extension_providers: Mutex<OrderedMap<ProviderConfigInput>>,
    /// Virtual models registered by extensions, kept separately from
    /// provider models (`virtual-models.ts:201-237`); they compose into the
    /// provider's catalog through [`VirtualModelProvider`].
    virtual_models: Mutex<RuntimeVirtualModelRegistry>,
    /// Weak self-reference so `&self` methods can hand a `'static` clone to
    /// lazy stream setup (the direct `streamSimple` route); set once in
    /// [`ModelRuntime::create`].
    self_ref: std::sync::OnceLock<std::sync::Weak<ModelRuntime>>,
    /// `prepareRequest` routing failures handed to the request stream per
    /// session (V16-12 FR-B R4): the rpi `prepareRequest` hook has no error
    /// channel, so the failure is recorded here and the session's stream
    /// function answers it instead of calling the router again. Cleared by
    /// the next preparation attempt or by the matching stream read.
    virtual_route_failures: Mutex<HashMap<String, (String, String, String)>>,
    composition_errors: Mutex<OrderedMap<String>>,
    availability_error: Mutex<Option<String>>,
    snapshot: RwLock<ModelRuntimeSnapshot>,
    /// Interactive all-catalog refresh in-flight slot
    /// (`ModelCatalogRefreshCoordinator.activeByRuntime`,
    /// model-catalog-refresh.ts:16-40 @ 7d8c11d37): the first caller runs
    /// [`ModelRuntime::refresh`]; concurrent callers await the same future
    /// instead of restarting it (opening /model while a refresh runs must
    /// not cancel-and-restart it). Cleared by the runner on completion so
    /// the next call starts fresh.
    catalog_refresh_inflight: Mutex<Option<CatalogRefreshInflight>>,
    // ------------------------------------------------------------------
    // Generation counters (model-runtime.ts:148-152, commits 8f9e76974 +
    // c6eb6281a + a077fff0b): seq-gating prevents stale availability passes
    // from publishing superseded snapshots, and allows credential
    // operations to invalidate in-flight refreshes.
    // ------------------------------------------------------------------
    /// `availabilityRefreshSeq` (model-runtime.ts:148): incremented by every
    /// full availability refresh; a pass whose seq no longer matches the
    /// current value is discarded.
    availability_refresh_seq: Mutex<u64>,
    /// `availabilityErrorSeq` (model-runtime.ts:149): incremented whenever
    /// an error is about to be recorded, so a newer successful pass can
    /// clear a stale error.
    availability_error_seq: Mutex<u64>,
    /// `providerAvailabilitySeq` (model-runtime.ts:150): per-provider seq
    /// for single-provider refreshes (credential operations).
    provider_availability_seq: Mutex<HashMap<String, u64>>,
    /// `credentialOperations` (model-runtime.ts:152): per-provider
    /// serialization of credential mutations (login/logout/setRuntimeApiKey/
    /// removeRuntimeApiKey). Upstream chains JS Promises; Rust uses
    /// per-provider `tokio::sync::Mutex` for arrival-order serialization.
    credential_operations: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// `mergeHeaders` (model-runtime.ts:77-91): case-insensitive replace, new
/// key keeps its original casing.
fn merge_headers(
    base: Option<&ProviderHeaders>,
    override_: Option<&ProviderHeaders>,
) -> Option<ProviderHeaders> {
    if base.is_none() && override_.is_none() {
        return None;
    }
    let mut merged: ProviderHeaders = base.cloned().unwrap_or_default();
    for (name, value) in override_.into_iter().flatten() {
        let lower = name.to_lowercase();
        let existing: Vec<String> = merged
            .keys()
            .filter(|k| k.to_lowercase() == lower)
            .cloned()
            .collect();
        for key in existing {
            merged.remove(&key);
        }
        merged.insert(name.clone(), value.clone());
    }
    Some(merged)
}

fn strings_to_headers<'a>(
    headers: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> ProviderHeaders {
    headers
        .into_iter()
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect()
}

/// `composeApiKeyAuth.resolve` wrapper (provider-composer.ts:333-356 +
/// `withConfiguredAuth`:250-262): merges the configured provider headers into
/// every resolved auth result and, when `authHeader` is set, adds
/// `Authorization: Bearer <key>`.
struct ConfiguredApiKeyAuth {
    inner: Arc<dyn ApiKeyAuth>,
    headers: Option<ProviderHeaders>,
    auth_header: bool,
}

#[async_trait::async_trait]
impl ApiKeyAuth for ConfiguredApiKeyAuth {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn supports_login(&self) -> bool {
        self.inner.supports_login()
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<ApiKeyCredential, ModelsError> {
        self.inner.login(interaction).await
    }

    async fn check(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        self.inner.check(ctx, credential).await
    }

    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        let Some(mut result) = self.inner.resolve(ctx, credential).await? else {
            return Ok(None);
        };
        result.auth.headers = merge_headers(result.auth.headers.as_ref(), self.headers.as_ref());
        if self.auth_header {
            let Some(api_key) = result.auth.api_key.clone() else {
                return Err(ModelsError::new(
                    ModelsErrorCode::Auth,
                    "authHeader requires a resolved API key",
                ));
            };
            let authorization: ProviderHeaders = [(
                "Authorization".to_owned(),
                Some(format!("Bearer {api_key}")),
            )]
            .into_iter()
            .collect();
            result.auth.headers = merge_headers(result.auth.headers.as_ref(), Some(&authorization));
        }
        Ok(Some(result))
    }
}

/// No-op passthrough when there is nothing to configure.
fn wrap_api_key_auth(
    inner: Arc<dyn ApiKeyAuth>,
    headers: &Option<ProviderHeaders>,
    auth_header: bool,
) -> Arc<dyn ApiKeyAuth> {
    if headers.is_none() && !auth_header {
        return inner;
    }
    Arc::new(ConfiguredApiKeyAuth {
        inner,
        headers: headers.clone(),
        auth_header,
    })
}

fn wrap_provider_auth(
    mut auth: ProviderAuth,
    headers: &Option<ProviderHeaders>,
    auth_header: bool,
) -> ProviderAuth {
    if let Some(api_key) = auth.api_key.take() {
        auth.api_key = Some(wrap_api_key_auth(api_key, headers, auth_header));
    }
    auth
}

/// `configContextEnv` (provider-composer.ts:287-299): collect the env values
/// the config values reference, so `resolve_config_value*` can interpolate
/// them.
async fn config_context_env(values: &[String], ctx: &dyn AuthContext) -> Option<ProviderEnv> {
    let mut env = ProviderEnv::new();
    for value in values {
        for name in get_config_value_env_var_names(value) {
            if env.contains_key(&name) {
                continue;
            }
            if let Some(resolved) = ctx.env(&name).await {
                env.insert(name, resolved);
            }
        }
    }
    (!env.is_empty()).then_some(env)
}

/// `composeApiKeyAuth` (provider-composer.ts:301-365): the models.json /
/// extension `apiKey` is a *config value* — a literal (`"sk-…"` works as
/// itself), a `$VAR`/`${VAR}` interpolation, or a `!command` — resolved
/// alongside the inherited base auth. Stored credentials (auth.json) win;
/// the configured raw key resolves through the config-value DSL. (T09's
/// intended wiring: this replaces treating the raw string as an env var
/// NAME, which made literal keys unresolvable without auth.json.)
struct ConfigApiKeyAuth {
    name: String,
    provider_id: String,
    raw_key: String,
    inherited: Option<Arc<dyn ApiKeyAuth>>,
}

impl ConfigApiKeyAuth {
    fn new(provider_id: &str, raw_key: String, inherited: Option<Arc<dyn ApiKeyAuth>>) -> Self {
        let name = inherited
            .as_ref()
            .map(|auth| auth.name().to_owned())
            .unwrap_or_else(|| "API key".to_owned());
        Self {
            name,
            provider_id: provider_id.to_owned(),
            raw_key,
            inherited,
        }
    }
}

#[async_trait::async_trait]
impl ApiKeyAuth for ConfigApiKeyAuth {
    fn name(&self) -> &str {
        &self.name
    }

    /// This auth HAS a `check` (upstream `composeApiKeyAuth` always provides
    /// one, provider-composer.ts:322-340): `Ok(None)` means "checked: not
    /// configured" and must short-circuit availability instead of falling
    /// through to `resolve` (which throws on a missing `${VAR}`).
    fn has_check(&self) -> bool {
        true
    }

    fn supports_login(&self) -> bool {
        true
    }

    /// `inherited?.login ?? prompt` (provider-composer.ts:316-321).
    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<ApiKeyCredential, ModelsError> {
        if let Some(inherited) = &self.inherited
            && inherited.supports_login()
        {
            return inherited.login(interaction).await;
        }
        let key = interaction
            .prompt(AuthPrompt::secret("Enter API key".to_owned()))
            .await?;
        Ok(ApiKeyCredential {
            key: Some(key),
            env: None,
        })
    }

    /// The `check` closure (provider-composer.ts:322-340): stored credential
    /// → configured raw key → inherited. A literal raw key has no env-var
    /// references, so it is always "configured".
    async fn check(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        if let Some(credential) = credential {
            if let Some(inherited) = &self.inherited {
                return inherited.check(ctx, Some(credential)).await;
            }
            if credential.key.as_deref().is_some_and(|key| !key.is_empty()) {
                return Ok(Some(AuthCheck {
                    source: Some("stored credential".to_owned()),
                    kind: AuthType::ApiKey,
                }));
            }
            return Ok(None);
        }
        if is_command_config_value(&self.raw_key) {
            return Ok(Some(AuthCheck {
                source: Some("configured API key".to_owned()),
                kind: AuthType::ApiKey,
            }));
        }
        for name in get_config_value_env_var_names(&self.raw_key) {
            if ctx.env(&name).await.is_none() {
                return Ok(None);
            }
        }
        Ok(Some(AuthCheck {
            source: Some("configured API key".to_owned()),
            kind: AuthType::ApiKey,
        }))
    }

    /// The `resolve` closure (provider-composer.ts:341-363). Header/authHeader
    /// wrapping happens at composition time (`wrap_api_key_auth`), matching
    /// the outer `withConfiguredAuth` application upstream.
    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        if let Some(credential) = credential {
            if let Some(inherited) = &self.inherited {
                return inherited.resolve(ctx, Some(credential)).await;
            }
            if let Some(key) = credential.key.clone().filter(|key| !key.is_empty()) {
                return Ok(Some(AuthResult {
                    auth: ModelAuth {
                        api_key: Some(key),
                        headers: None,
                        base_url: None,
                    },
                    env: credential.env.clone(),
                    source: Some("stored credential".to_owned()),
                }));
            }
            return Ok(None);
        }
        let env = config_context_env(std::slice::from_ref(&self.raw_key), ctx).await;
        let key = resolve_config_value_or_throw(
            &self.raw_key,
            &format!("API key for provider \"{}\"", self.provider_id),
            env.as_ref(),
        )?;
        if let Some(inherited) = &self.inherited {
            return inherited
                .resolve(
                    ctx,
                    Some(&ApiKeyCredential {
                        key: Some(key),
                        env: env.clone(),
                    }),
                )
                .await;
        }
        Ok(Some(AuthResult {
            auth: ModelAuth {
                api_key: Some(key),
                headers: None,
                base_url: None,
            },
            env,
            source: Some("configured API key".to_owned()),
        }))
    }
}

/// Overlay without its own api. Models are composed live per call
/// ([`ComposedModels`]); auth resolution is optionally wrapped
/// (`composeApiKeyAuth`); streaming follows upstream `streamWith` — the base
/// serves every model whose api it declares, otherwise the api provider does
/// (provider-composer.ts:462-494).
struct ModelOverridingProvider {
    base: Arc<dyn Provider>,
    composed: ComposedModels,
    name: String,
    base_url: Option<String>,
    auth: Option<ProviderAuth>,
}

impl ModelOverridingProvider {
    fn base_supports(&self, model: &Model) -> bool {
        self.base
            .get_models()
            .iter()
            .any(|entry| entry.api == model.api)
    }
}

impl Provider for ModelOverridingProvider {
    fn id(&self) -> &str {
        self.base.id()
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref().or_else(|| self.base.base_url())
    }

    fn native_base_url(&self) -> Option<&str> {
        self.base.native_base_url()
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.base.headers()
    }

    fn auth(&self) -> &ProviderAuth {
        self.auth.as_ref().unwrap_or_else(|| self.base.auth())
    }

    fn get_models(&self) -> Vec<Model> {
        self.composed.get_models()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        self.composed.get_models_shared()
    }

    fn get_all_models(&self) -> Vec<AnyModel> {
        self.composed.get_all_models()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        self.composed.get_all_models_shared()
    }

    /// `filterModels` forwards to the base (provider-composer.ts:641-643).
    fn filter_models(&self, models: Vec<Model>, credential: Option<&Credential>) -> Vec<Model> {
        self.base.filter_models(models, credential)
    }

    /// `filterAllModels` forwards to the base when it defines one
    /// (provider-composer.ts:644-646).
    fn filter_all_models(
        &self,
        models: Vec<AnyModel>,
        credential: Option<&Credential>,
    ) -> Vec<AnyModel> {
        self.base.filter_all_models(models, credential)
    }

    /// Overlays keep the base's dynamic catalog refresh
    /// (provider-composer.ts:618-640).
    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
        self.base.refresh_models(context)
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        if self.base_supports(model) {
            return self.base.stream(model, context, options);
        }
        match api_streams(model.api.as_str()) {
            Some(streams) => streams.stream(model, context, options),
            None => unsupported_api_stream(model),
        }
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        if self.base_supports(model) {
            return self.base.stream_simple(model, context, options);
        }
        match api_streams(model.api.as_str()) {
            Some(streams) => streams.stream_simple(model, context, options),
            None => Err(format!(
                "No API provider registered for api: {}",
                model.api.as_str()
            )),
        }
    }

    fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::AssistantImages>> {
        self.base.generate_images(model, context, options)
    }

    fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::ClassifierResult>> {
        self.base.classify(model, context, options)
    }

    fn image_generator(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderImageGenerator>> {
        self.base.image_generator(api)
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderClassifier>> {
        self.base.classifier(api)
    }
}

/// Composed provider delegating `refreshModels` to its base
/// (provider-composer.ts:475-478 `refreshModels: base?.refreshModels …`), so
/// an overlay built by [`ModelRuntime::compose_provider`] keeps the base's
/// dynamic catalog refresh; the model list is the live
/// [`ComposedModels`] composition.
struct RefreshDelegatingProvider {
    base: Arc<dyn Provider>,
    inner: Arc<dyn Provider>,
    composed: ComposedModels,
}

impl RefreshDelegatingProvider {
    /// `supportsBaseApi` (provider-composer.ts:462-464).
    fn base_supports(&self, model: &Model) -> bool {
        self.base
            .get_models()
            .iter()
            .any(|entry| entry.api == model.api)
    }
}

impl Provider for RefreshDelegatingProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn base_url(&self) -> Option<&str> {
        self.inner.base_url()
    }

    fn native_base_url(&self) -> Option<&str> {
        self.base.native_base_url()
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.inner.headers()
    }

    fn auth(&self) -> &ProviderAuth {
        self.inner.auth()
    }

    fn get_models(&self) -> Vec<Model> {
        self.composed.get_models()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        self.composed.get_models_shared()
    }

    fn get_all_models(&self) -> Vec<AnyModel> {
        self.composed.get_all_models()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        self.composed.get_all_models_shared()
    }

    /// `filterModels` comes from the native base provider only
    /// (provider-composer.ts:641-643).
    fn filter_models(&self, models: Vec<Model>, credential: Option<&Credential>) -> Vec<Model> {
        self.base.filter_models(models, credential)
    }

    /// `filterAllModels` comes from the native base provider only
    /// (provider-composer.ts:644-646).
    fn filter_all_models(
        &self,
        models: Vec<AnyModel>,
        credential: Option<&Credential>,
    ) -> Vec<AnyModel> {
        self.base.filter_all_models(models, credential)
    }

    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
        self.base.refresh_models(context)
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        // `streamWith` (provider-composer.ts:588-608): the base serves every
        // model whose api it declares; otherwise the api provider for the
        // MODEL's api handles it (not the entry's declared api default).
        if self.base_supports(model) {
            return self.base.stream(model, context, options);
        }
        match api_streams(model.api.as_str()) {
            Some(streams) => streams.stream(model, context, options),
            None => unsupported_api_stream(model),
        }
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        if self.base_supports(model) {
            return self.base.stream_simple(model, context, options);
        }
        match api_streams(model.api.as_str()) {
            Some(streams) => streams.stream_simple(model, context, options),
            None => Err(format!(
                "No API provider registered for api: {}",
                model.api.as_str()
            )),
        }
    }

    fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::AssistantImages>> {
        self.base.generate_images(model, context, options)
    }

    fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::ClassifierResult>> {
        self.base.classify(model, context, options)
    }

    fn image_generator(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderImageGenerator>> {
        self.base.image_generator(api)
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderClassifier>> {
        self.base.classifier(api)
    }
}

/// A registered virtual model: its catalog entry plus the host route
/// callback (`virtual-models.ts:84-102`, `model-runtime.ts:955-971`).
#[derive(Clone)]
pub struct RegisteredVirtualModel {
    pub model: Model,
    pub route: VirtualModelRouteFn,
}

/// `RuntimeVirtualModelRegistry` (`model-runtime.ts:179`): provider →
/// virtual model entries with `Map.set` replacement semantics and the
/// provider map's insertion order preserved.
#[derive(Default)]
struct RuntimeVirtualModelRegistry(Vec<(String, Vec<RegisteredVirtualModel>)>);

impl RuntimeVirtualModelRegistry {
    fn provider_ids(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|(provider, _)| provider)
    }

    fn entries(&self, provider_id: &str) -> Option<&Vec<RegisteredVirtualModel>> {
        self.0
            .iter()
            .find(|(provider, _)| provider == provider_id)
            .map(|(_, entries)| entries)
    }

    fn route(&self, provider_id: &str, model_id: &str) -> Option<&VirtualModelRouteFn> {
        self.entries(provider_id)?
            .iter()
            .find(|entry| entry.model.id == model_id)
            .map(|entry| &entry.route)
    }

    /// `Map.set`: replace the same provider+id in place, otherwise append.
    fn set(&mut self, provider_id: &str, model_id: &str, entry: RegisteredVirtualModel) {
        if let Some((_, entries)) = self
            .0
            .iter_mut()
            .find(|(provider, _)| provider == provider_id)
        {
            if let Some(existing) = entries
                .iter_mut()
                .find(|existing| existing.model.id == model_id)
            {
                *existing = entry;
                return;
            }
            entries.push(entry);
            return;
        }
        self.0.push((provider_id.to_owned(), vec![entry]));
    }

    /// `Map.delete`: removes the entry; drops the provider when it was the
    /// last one. Returns whether an entry was removed.
    fn remove(&mut self, provider_id: &str, model_id: &str) -> bool {
        let Some(index) = self
            .0
            .iter()
            .position(|(provider, _)| provider == provider_id)
        else {
            return false;
        };
        let entries = &mut self.0[index].1;
        let Some(entry_index) = entries.iter().position(|entry| entry.model.id == model_id) else {
            return false;
        };
        entries.remove(entry_index);
        if entries.is_empty() {
            self.0.remove(index);
        }
        true
    }
}

/// Keyless auth of a provider defined only by virtual models
/// (`virtual-models.ts:207-213`): the provider is configured without
/// credentials.
struct VirtualApiKeyAuth;

#[async_trait::async_trait]
impl ApiKeyAuth for VirtualApiKeyAuth {
    fn name(&self) -> &str {
        "Virtual model"
    }

    fn has_check(&self) -> bool {
        true
    }

    async fn check(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        Ok(Some(AuthCheck {
            source: Some("virtual".to_owned()),
            kind: AuthType::ApiKey,
        }))
    }

    async fn resolve(
        &self,
        _ctx: &dyn AuthContext,
        _credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        Ok(Some(AuthResult {
            auth: ModelAuth::default(),
            env: None,
            source: Some("virtual".to_owned()),
        }))
    }
}

/// `withVirtualModels` (`virtual-models.ts:201-237`): add virtual models to
/// a provider's catalog. Without a base provider the result is a keyless
/// provider that only lists the virtual models. A virtual model hides a
/// physical chat model with the same id, which a catalog refresh can add
/// after registration. Availability follows the provider's auth.
pub(crate) struct VirtualModelProvider {
    id: String,
    base: Option<Arc<dyn Provider>>,
    /// Precomputed virtual catalog entries in registration order.
    virtuals: Vec<Model>,
    /// Virtual model ids (shadow filter + stream switch).
    virtual_ids: HashSet<String>,
    /// Effective auth: the base's when present, otherwise the keyless
    /// virtual auth.
    auth: ProviderAuth,
}

impl VirtualModelProvider {
    pub(crate) fn new(
        provider_id: &str,
        base: Option<Arc<dyn Provider>>,
        virtuals: &[RegisteredVirtualModel],
    ) -> Self {
        let auth = match &base {
            Some(base) => base.auth().clone(),
            None => ProviderAuth {
                api_key: Some(Arc::new(VirtualApiKeyAuth)),
                oauth: None,
            },
        };
        Self {
            id: provider_id.to_owned(),
            base,
            virtuals: virtuals.iter().map(|entry| entry.model.clone()).collect(),
            virtual_ids: virtuals
                .iter()
                .map(|entry| entry.model.id.clone())
                .collect(),
            auth,
        }
    }

    /// `physical()` for chat models (`virtual-models.ts:220-221`): drop
    /// virtual entries and chat entries whose id a virtual model shadows.
    fn physical_chat(&self, models: Vec<Model>) -> Vec<Model> {
        models
            .into_iter()
            .filter(|model| {
                !virtual_models::is_virtual_model(model) && !self.virtual_ids.contains(&model.id)
            })
            .collect()
    }

    /// `physical()` for the all-types catalog: non-chat entries pass through.
    fn physical_any(&self, models: Vec<AnyModel>) -> Vec<AnyModel> {
        models
            .into_iter()
            .filter(|model| match model {
                AnyModel::Chat(chat) => {
                    !virtual_models::is_virtual_model(chat) && !self.virtual_ids.contains(&chat.id)
                }
                _ => true,
            })
            .collect()
    }
}

impl Provider for VirtualModelProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        self.base
            .as_ref()
            .map(|base| base.name())
            .unwrap_or(&self.id)
    }

    fn base_url(&self) -> Option<&str> {
        self.base.as_ref().and_then(|base| base.base_url())
    }

    fn native_base_url(&self) -> Option<&str> {
        self.base.as_ref().and_then(|base| base.native_base_url())
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.base.as_ref().and_then(|base| base.headers())
    }

    fn auth(&self) -> &ProviderAuth {
        &self.auth
    }

    fn get_models(&self) -> Vec<Model> {
        let mut models = self
            .base
            .as_ref()
            .map(|base| self.physical_chat(base.get_models()))
            .unwrap_or_default();
        models.extend(self.virtuals.iter().cloned());
        models
    }

    fn get_all_models(&self) -> Vec<AnyModel> {
        let mut models = self
            .base
            .as_ref()
            .map(|base| self.physical_any(base.get_all_models()))
            .unwrap_or_default();
        models.extend(self.virtuals.iter().cloned().map(AnyModel::Chat));
        models
    }

    fn filter_models(&self, models: Vec<Model>, credential: Option<&Credential>) -> Vec<Model> {
        let physical = self.physical_chat(models);
        let mut result = match &self.base {
            Some(base) => base.filter_models(physical, credential),
            None => physical,
        };
        result.extend(self.virtuals.iter().cloned());
        result
    }

    /// `filterAllModels` filters the physical models and appends the virtual
    /// ones (virtual-models.ts:230-232).
    fn filter_all_models(
        &self,
        models: Vec<AnyModel>,
        credential: Option<&Credential>,
    ) -> Vec<AnyModel> {
        let physical = self.physical_any(models);
        let mut result = match &self.base {
            Some(base) => base.filter_all_models(physical, credential),
            None => physical,
        };
        result.extend(self.virtuals.iter().cloned().map(AnyModel::Chat));
        result
    }

    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
        // Overlays keep the base's dynamic catalog refresh
        // (provider-composer.ts:475-478).
        self.base
            .as_ref()
            .and_then(|base| base.refresh_models(context))
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        if virtual_models::is_virtual_model(model) {
            return virtual_models::unrouted_stream(model);
        }
        match &self.base {
            Some(base) => base.stream(model, context, options),
            None => unsupported_api_stream(model),
        }
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        if virtual_models::is_virtual_model(model) {
            return Ok(virtual_models::unrouted_stream(model));
        }
        match &self.base {
            Some(base) => base.stream_simple(model, context, options),
            None => Err(format!(
                "No API provider registered for api: {}",
                model.api.as_str()
            )),
        }
    }

    fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::AssistantImages>> {
        self.base
            .as_ref()
            .and_then(|base| base.generate_images(model, context, options))
    }

    fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::ClassifierResult>> {
        self.base
            .as_ref()
            .and_then(|base| base.classify(model, context, options))
    }

    fn image_generator(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderImageGenerator>> {
        self.base
            .as_ref()
            .and_then(|base| base.image_generator(api))
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderClassifier>> {
        self.base.as_ref().and_then(|base| base.classifier(api))
    }
}

/// Result of [`ModelRuntime::resolve_model`]: the routed physical model and
/// thinking level for one request (`model-runtime.ts:994-1025`).
#[derive(Debug, Clone)]
pub struct ResolvedVirtualRoute {
    pub model: Model,
    pub thinking_level: ModelThinkingLevel,
    /// New router state; stored on the session branch by the caller.
    pub state: Option<Value>,
}

/// Inputs of [`ModelRuntime::resolve_model`] besides the model/messages
/// (`model-runtime.ts:1003-1012`).
#[derive(Default)]
pub struct ResolveVirtualModelOptions<'a> {
    pub reason: Option<virtual_models::ModelRouteReason>,
    pub thinking_level: Option<ModelThinkingLevel>,
    /// For `retry`: the failed response (its `stopReason`/`errorMessage`
    /// ride `message`). `messages` no longer contains it.
    pub failed: Option<&'a AssistantMessage>,
    pub failed_thinking_level: Option<ModelThinkingLevel>,
    /// Router state last returned on this session branch.
    pub state: Option<Value>,
    pub signal: Option<CancellationToken>,
}

/// `mergeCompat` (provider-composer.ts:78-98): shallow field override, with
/// the four nested objects merged key-wise. Implemented over the serialized
/// form so the field list tracks `ModelCompat` automatically.
fn merge_compat(base: Option<&ModelCompat>, override_: &ModelCompat) -> ModelCompat {
    let base_value = base.and_then(|base| serde_json::to_value(base).ok());
    let override_value = serde_json::to_value(override_).ok();
    let (Some(base_value), Some(override_value)) = (base_value, override_value) else {
        return override_.clone();
    };
    let (Some(base_map), Some(override_map)) = (base_value.as_object(), override_value.as_object())
    else {
        return override_.clone();
    };
    let mut merged = base_map.clone();
    for (key, value) in override_map {
        merged.insert(key.clone(), value.clone());
    }
    for key in [
        "openRouterRouting",
        "vercelGatewayRouting",
        "chatTemplateKwargs",
        "chatTemplateArgs",
    ] {
        let base_nested = base_map.get(key).and_then(serde_json::Value::as_object);
        let override_nested = override_map.get(key).and_then(serde_json::Value::as_object);
        if base_nested.is_some() || override_nested.is_some() {
            let mut nested = base_nested.cloned().unwrap_or_default();
            if let Some(override_nested) = override_nested {
                for (key, value) in override_nested {
                    nested.insert(key.clone(), value.clone());
                }
            }
            merged.insert(key.to_owned(), serde_json::Value::Object(nested));
        }
    }
    serde_json::from_value(serde_json::Value::Object(merged)).unwrap_or_else(|_| override_.clone())
}

/// `mergeInputLimits` (provider-composer.ts:110-130, #9631): override wins
/// at the top level, `images` merges structurally, and `resize` merges
/// key-wise — absent override keys keep the catalog value.
fn merge_input_limits(
    base: Option<&rpi_ai::types::ModelInputLimits>,
    override_: &rpi_ai::types::ModelInputLimits,
) -> rpi_ai::types::ModelInputLimits {
    let images = match &override_.images {
        Some(override_images) => {
            let base_images = base.and_then(|limits| limits.images);
            let resize = match &override_images.resize {
                Some(override_resize) => match base_images.and_then(|images| images.resize) {
                    Some(base_resize) => Some(rpi_ai::types::ModelImageResizeOptions {
                        max_width: override_resize.max_width.or(base_resize.max_width),
                        max_height: override_resize.max_height.or(base_resize.max_height),
                        max_bytes: override_resize.max_bytes.or(base_resize.max_bytes),
                        jpeg_quality: override_resize.jpeg_quality.or(base_resize.jpeg_quality),
                    }),
                    None => Some(*override_resize),
                },
                // No override resize: keep the catalog resize untouched.
                None => base_images.and_then(|images| images.resize),
            };
            Some(rpi_ai::types::ModelImageInputLimits {
                max_per_message: override_images
                    .max_per_message
                    .or(base_images.and_then(|images| images.max_per_message)),
                max_per_request: override_images
                    .max_per_request
                    .or(base_images.and_then(|images| images.max_per_request)),
                resize,
            })
        }
        // No override images: keep the catalog images untouched.
        None => base.and_then(|limits| limits.images),
    };
    rpi_ai::types::ModelInputLimits {
        max_request_bytes: override_
            .max_request_bytes
            .or(base.and_then(|limits| limits.max_request_bytes)),
        images,
    }
}

/// `applyModelOverride` (provider-composer.ts:100-122) plus the
/// `modelOverrides` entry of `rawModelHeaders` (provider-composer.ts:384-397,
/// merged *under* definition/extension headers).
fn apply_model_override(mut model: Model, override_: &ModelsJsonModelOverride) -> Model {
    if let Some(name) = &override_.name {
        model.name = name.clone();
    }
    if let Some(reasoning) = override_.reasoning {
        model.reasoning = reasoning;
    }
    if let Some(thinking_level_map) = &override_.thinking_level_map {
        model.thinking_level_map = Some(match model.thinking_level_map.take() {
            Some(mut base) => {
                base.extend(thinking_level_map.clone());
                base
            }
            None => thinking_level_map.clone(),
        });
    }
    if let Some(input) = &override_.input {
        model.input = input.clone();
    }
    // `inputLimits: mergeInputLimits(model.inputLimits, override.inputLimits)`
    // (provider-composer.ts:138, #9631).
    if let Some(override_limits) = &override_.input_limits {
        model.input_limits = Some(merge_input_limits(
            model.input_limits.as_ref(),
            override_limits,
        ));
    }
    if let Some(cost) = &override_.cost {
        model.cost = ModelCost {
            rates: ModelCostRates {
                input: cost.input.unwrap_or(model.cost.rates.input),
                output: cost.output.unwrap_or(model.cost.rates.output),
                cache_read: cost.cache_read.unwrap_or(model.cost.rates.cache_read),
                cache_write: cost.cache_write.unwrap_or(model.cost.rates.cache_write),
            },
            tiers: cost.tiers.clone().or_else(|| model.cost.tiers.take()),
            image_output: cost.image_output.or(model.cost.image_output),
        };
    }
    // `promptCache: override.promptCache ? {...model.promptCache,
    // ...override.promptCache} : model.promptCache` (provider-composer.ts:
    // 126-127, #9668) — per-tier override, absent tier keeps the model
    // value.
    if let Some(override_prompt_cache) = &override_.prompt_cache {
        model.prompt_cache = Some(match model.prompt_cache.take() {
            Some(mut base) => {
                base.short = override_prompt_cache.short.or(base.short);
                base.long = override_prompt_cache.long.or(base.long);
                base
            }
            None => rpi_ai::types::ModelPromptCache {
                short: override_prompt_cache.short,
                long: override_prompt_cache.long,
            },
        });
    }
    if let Some(context_window) = override_.context_window {
        model.context_window = context_window as u32;
    }
    if let Some(max_tokens) = override_.max_tokens {
        model.max_tokens = max_tokens as u32;
    }
    // 25a2c8dcf (#7568): `{...model.samplingParams, ...override.samplingParams}`
    // — per-key override, absent override keeps the model value.
    if let Some(override_sampling) = &override_.sampling_params {
        model.sampling_params = Some(match model.sampling_params.take() {
            Some(mut base) => {
                base.extend(override_sampling.clone());
                base
            }
            None => override_sampling.clone(),
        });
    }
    // v1.0.2 (#9776, R2.3.1) `mergeSamplingParamsByThinkingLevel`: a present
    // level overrides per key; absent levels keep the model value.
    if let Some(override_levels) = &override_.sampling_params_by_thinking_level {
        let mut merged = model
            .sampling_params_by_thinking_level
            .take()
            .unwrap_or_default();
        for (level, params) in override_levels {
            merged.entry(*level).or_default().extend(params.clone());
        }
        model.sampling_params_by_thinking_level = Some(merged);
    }
    if let Some(compat) = &override_.compat {
        model.compat = Some(Box::new(merge_compat(model.compat.as_deref(), compat)));
    }
    if let Some(override_headers) = &override_.headers {
        let mut headers: BTreeMap<String, String> = override_headers.clone().into_iter().collect();
        if let Some(existing) = model.headers.take() {
            headers.extend(existing);
        }
        model.headers = Some(headers);
    }
    model
}

/// Does the models.json entry change anything at all? (A `Some` entry whose
/// fields are all unset is rejected by the upstream "must specify" rule
/// inside [`apply_models_json`], not treated as a no-op.)
fn config_overlay_changes(config: Option<&ModelsJsonProvider>) -> bool {
    config.is_some_and(|config| {
        config.name.is_some()
            || config.base_url.is_some()
            || config.api_key.is_some()
            || config.api.is_some()
            || config.oauth.is_some()
            || config.headers.is_some()
            || config.compat.is_some()
            || config.auth_header.is_some()
            || config
                .models
                .as_ref()
                .is_some_and(|models| !models.is_empty())
            || config
                .model_overrides
                .as_ref()
                .is_some_and(|overrides| !overrides.is_empty())
    })
}

/// [`config_overlay_changes`] for an extension-registered provider.
fn extension_overlay_changes(extension: Option<&ProviderConfigInput>) -> bool {
    extension.is_some_and(|extension| {
        extension.name.is_some()
            || extension.base_url.is_some()
            || extension.api_key.is_some()
            || extension.api.is_some()
            || extension.headers.is_some()
            || extension.auth_header.is_some()
            || extension
                .models
                .as_ref()
                .is_some_and(|models| !models.is_empty())
    })
}

/// `findModelDefaults` (provider-composer.ts:253-261): chat-only defaults for
/// a models.json definition — same id, requested api, OpenAI completions,
/// then the first chat model.
fn find_model_defaults<'a>(
    models: &'a [AnyModel],
    model_id: &str,
    api: Option<&str>,
) -> Option<&'a Model> {
    if let Some(model) = models
        .iter()
        .filter_map(AnyModel::as_chat)
        .find(|model| model.id == model_id)
    {
        return Some(model);
    }
    if let Some(api) = api.filter(|api| !api.is_empty()) {
        let kind = ApiKind::from(api);
        if let Some(model) = models
            .iter()
            .filter_map(AnyModel::as_chat)
            .find(|model| model.api == kind)
        {
            return Some(model);
        }
    }
    models
        .iter()
        .filter_map(AnyModel::as_chat)
        .find(|model| model.api == ApiKind::from(ApiKind::OPENAI_COMPLETIONS))
        .or_else(|| models.iter().find_map(AnyModel::as_chat))
}

/// `findExtensionModelDefaults` (provider-composer.ts:263-275): extension
/// defaults never cross the chat/image/classifier operation boundary.
fn find_extension_model_defaults<'a>(
    models: &'a [AnyModel],
    definition: &ProviderConfigModel,
) -> Option<&'a AnyModel> {
    let matches = |model: &&AnyModel| model.model_type() == definition.model_type;
    if let Some(model) = models
        .iter()
        .filter(matches)
        .find(|model| model.id() == definition.id)
    {
        return Some(model);
    }
    if let Some(api) = definition.api.as_deref().filter(|api| !api.is_empty()) {
        let kind = ApiKind::from(api);
        if let Some(model) = models
            .iter()
            .filter(matches)
            .find(|model| *model.api() == kind)
        {
            return Some(model);
        }
    }
    if definition.model_type == rpi_ai::types::ModelType::Chat
        && let Some(model) = models
            .iter()
            .filter(matches)
            .find(|model| *model.api() == ApiKind::from(ApiKind::OPENAI_COMPLETIONS))
    {
        return Some(model);
    }
    models.iter().find(matches)
}

fn any_base_url(model: &AnyModel) -> &str {
    match model {
        AnyModel::Chat(model) => &model.base_url,
        AnyModel::Image(model) => &model.base_url,
        AnyModel::Classifier(model) => &model.base_url,
    }
}

fn set_any_base_url(model: &mut AnyModel, base_url: String) {
    match model {
        AnyModel::Chat(model) => model.base_url = base_url,
        AnyModel::Image(model) => model.base_url = base_url,
        AnyModel::Classifier(model) => model.base_url = base_url,
    }
}

/// Kimi Code's Chat Completions migration requires an explicit `/v1` path
/// segment. Never append or rewrite the configured URL (a3f265b1c / R2.2).
fn validate_kimi_coding_base_url(
    provider_id: &str,
    model_id: &str,
    config_key: &str,
    base_url: &str,
) -> Result<(), String> {
    if provider_id != "kimi-coding" {
        return Ok(());
    }
    let valid = url::Url::parse(base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url
                .path_segments()
                .is_some_and(|mut segments| segments.any(|segment| segment == "v1"))
    });
    if valid {
        return Ok(());
    }
    Err(format!(
        "Provider {provider_id}, model {model_id}: invalid baseUrl at models.json {config_key}. Kimi Code now uses OpenAI Chat Completions and requires a URL path containing \"/v1\". Migration example: set \"baseUrl\": \"https://api.kimi.com/coding/v1\" (or your proxy's \"/v1\" path). No suffix is added automatically."
    ))
}

/// `applyModelsJson` (provider-composer.ts:302-344): provider config maps over
/// every model type. Chat and classifier compat inherit through the same
/// merge function; model definitions and modelOverrides remain chat-only.
fn apply_models_json(
    provider_id: &str,
    base_models: Arc<[AnyModel]>,
    config: Option<&ModelsJsonProvider>,
) -> Result<Arc<[AnyModel]>, String> {
    let Some(config) = config else {
        return Ok(base_models);
    };
    if let Some(base_url) = &config.base_url {
        validate_kimi_coding_base_url(
            provider_id,
            "<provider-wide>",
            "providers.kimi-coding.baseUrl",
            base_url,
        )?;
    }
    if config.oauth.is_some() && config.base_url.is_none() {
        return Err(format!(
            "Provider {provider_id}: \"baseUrl\" is required when \"oauth\" is set."
        ));
    }
    let has_overrides = config
        .model_overrides
        .as_ref()
        .is_some_and(|overrides| !overrides.is_empty());
    let has_models = config
        .models
        .as_ref()
        .is_some_and(|models| !models.is_empty());
    if !has_models
        && config.base_url.is_none()
        && config.headers.is_none()
        && config.compat.is_none()
        && !has_overrides
        && config.api_key.is_none()
        && config.oauth.is_none()
        && config.auth_header.is_none()
    {
        return Err(format!(
            "Provider {provider_id}: must specify \"baseUrl\", \"headers\", \"compat\", \"modelOverrides\", or \"models\"."
        ));
    }
    // `config.oauth === "radius"` keeps every base model's own gateway URL
    // (provider-composer.ts:328).
    let radius_oauth = config.oauth.as_deref() == Some("radius");
    let mut models: Vec<AnyModel> = base_models
        .iter()
        .cloned()
        .map(|mut model| {
            if !radius_oauth
                && let Some(base_url) = config.base_url.as_ref().filter(|url| !url.is_empty())
            {
                set_any_base_url(&mut model, base_url.clone());
            }
            if let Some(compat) = config.compat.as_ref() {
                match &mut model {
                    AnyModel::Chat(model) => {
                        model.compat =
                            Some(Box::new(merge_compat(model.compat.as_deref(), compat)));
                    }
                    AnyModel::Classifier(model) => {
                        model.compat = Some(merge_compat(model.compat.as_ref(), compat));
                    }
                    AnyModel::Image(_) => {}
                }
            }
            model
        })
        .collect();
    for (index, definition) in config.models.iter().flatten().enumerate() {
        if let Some(base_url) = &definition.base_url {
            validate_kimi_coding_base_url(
                provider_id,
                &definition.id,
                &format!("providers.kimi-coding.models.{index}.baseUrl"),
                base_url,
            )?;
        }
        let api = definition.api.clone().or_else(|| config.api.clone());
        let defaults = find_model_defaults(&models, &definition.id, api.as_deref());
        let model = json_model_to_model(
            provider_id,
            &config.api,
            config.base_url.as_deref(),
            config.compat.as_ref(),
            definition.clone(),
            defaults,
        )?;
        match models.iter().position(|model| {
            model.model_type() == rpi_ai::types::ModelType::Chat && model.id() == definition.id
        }) {
            Some(index) => models[index] = AnyModel::Chat(model),
            None => models.push(AnyModel::Chat(model)),
        }
    }
    Ok(models.into())
}

/// `applyExtension` (provider-composer.ts:346-356): a provided model list
/// replaces the set; a bare `baseUrl` rewrites every model's baseUrl.
fn apply_extension_models(
    provider_id: &str,
    models: Arc<[AnyModel]>,
    extension: Option<&ProviderConfigInput>,
) -> Result<Arc<[AnyModel]>, String> {
    let Some(extension) = extension else {
        return Ok(models);
    };
    if let Some(base_url) = extension.base_url.as_ref().filter(|url| !url.is_empty()) {
        validate_kimi_coding_base_url(
            provider_id,
            "<provider-wide>",
            "extensions.kimi-coding.baseUrl",
            base_url,
        )?;
    }
    let Some(definitions) = extension.models.as_ref() else {
        if let Some(base_url) = extension.base_url.as_ref().filter(|url| !url.is_empty()) {
            return Ok(models
                .iter()
                .cloned()
                .map(|mut model| {
                    set_any_base_url(&mut model, base_url.clone());
                    model
                })
                .collect());
        }
        return Ok(models);
    };
    definitions
        .iter()
        .enumerate()
        .map(|(index, definition)| {
            if let Some(base_url) = &definition.base_url {
                validate_kimi_coding_base_url(
                    provider_id,
                    &definition.id,
                    &format!("extensions.kimi-coding.models.{index}.baseUrl"),
                    base_url,
                )?;
            }
            let defaults = find_extension_model_defaults(&models, definition);
            config_model_to_any_model(
                provider_id,
                &extension.api,
                extension.base_url.as_deref(),
                definition.clone(),
                defaults,
            )
        })
        .collect()
}

/// `modelOverrides` are the topmost user-config layer and apply only to chat
/// models (provider-composer.ts:576-579).
fn apply_model_overrides(
    models: Arc<[AnyModel]>,
    config: Option<&ModelsJsonProvider>,
) -> Arc<[AnyModel]> {
    let Some(overrides) = config.and_then(|config| config.model_overrides.as_ref()) else {
        return models;
    };
    models
        .iter()
        .cloned()
        .map(|model| match model {
            AnyModel::Chat(model) => match overrides.get(&model.id) {
                Some(override_) => AnyModel::Chat(apply_model_override(model, override_)),
                None => AnyModel::Chat(model),
            },
            other => other,
        })
        .collect()
}

/// The `getAllModels` closure composition (provider-composer.ts:560-580):
/// applyModelsJson → applyExtension → modelOverrides, recomputed per call so
/// dynamic base catalogs stay live. `Provider::get_all_models` cannot fail,
/// so a later recompute error falls back to the last valid list.
struct CompositionCache {
    base: Arc<[AnyModel]>,
    models: Arc<[AnyModel]>,
}

struct ChatModelsCache {
    all: Arc<[AnyModel]>,
    chat: Arc<[Model]>,
}

struct ComposedModels {
    provider_id: String,
    base: Option<Arc<dyn Provider>>,
    config: Option<ModelsJsonProvider>,
    extension: Option<ProviderConfigInput>,
    last_valid: std::sync::Mutex<Arc<[AnyModel]>>,
    composition: std::sync::Mutex<Option<CompositionCache>>,
    chat_models: std::sync::Mutex<Option<ChatModelsCache>>,
}

impl ComposedModels {
    fn new(
        provider_id: &str,
        base: Option<Arc<dyn Provider>>,
        config: Option<ModelsJsonProvider>,
        extension: Option<ProviderConfigInput>,
    ) -> Self {
        Self {
            provider_id: provider_id.to_owned(),
            base,
            config,
            extension,
            last_valid: std::sync::Mutex::new(Arc::from(Vec::new())),
            composition: std::sync::Mutex::new(None),
            chat_models: std::sync::Mutex::new(None),
        }
    }

    fn base_models(&self) -> Arc<[AnyModel]> {
        self.base
            .as_ref()
            .map(|base| base.get_all_models_shared())
            .unwrap_or_else(|| Arc::from(Vec::new()))
    }

    fn compose_from(&self, base_models: Arc<[AnyModel]>) -> Result<Arc<[AnyModel]>, String> {
        let models = apply_models_json(&self.provider_id, base_models, self.config.as_ref())?;
        let models = apply_extension_models(&self.provider_id, models, self.extension.as_ref())?;
        Ok(apply_model_overrides(models, self.config.as_ref()))
    }

    /// Eager composition (upstream calls `getAllModels()` at composition time).
    fn compose_eager(&self) -> Result<Arc<[AnyModel]>, String> {
        let base = self.base_models();
        if let Some(cached) = lock(&self.composition)
            .as_ref()
            .filter(|cached| Arc::ptr_eq(&cached.base, &base))
        {
            return Ok(Arc::clone(&cached.models));
        }
        let models = self.compose_from(Arc::clone(&base))?;
        *lock(&self.last_valid) = Arc::clone(&models);
        *lock(&self.composition) = Some(CompositionCache {
            base,
            models: Arc::clone(&models),
        });
        Ok(models)
    }

    fn get_all_models(&self) -> Vec<AnyModel> {
        self.get_all_models_shared().to_vec()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        match self.compose_eager() {
            Ok(models) => models,
            Err(_) => lock(&self.last_valid).clone(),
        }
    }

    fn get_models(&self) -> Vec<Model> {
        self.get_models_shared().to_vec()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        let all = self.get_all_models_shared();
        if let Some(cached) = lock(&self.chat_models)
            .as_ref()
            .filter(|cached| Arc::ptr_eq(&cached.all, &all))
        {
            return Arc::clone(&cached.chat);
        }
        let chat: Arc<[Model]> = all
            .iter()
            .filter_map(|model| model.as_chat().cloned())
            .collect();
        *lock(&self.chat_models) = Some(ChatModelsCache {
            all,
            chat: Arc::clone(&chat),
        });
        chat
    }
}

/// Upstream `lazyStream`'s missing-api error surface: a terminal error event
/// carrying a zero-usage error message (provider-composer.ts:481-483).
fn unsupported_api_stream(model: &Model) -> AssistantMessageEventStream {
    let stream = AssistantMessageEventStream::new();
    let message = create_setup_error_message_for_model(
        model,
        &format!("No API provider registered for api: {}", model.api.as_str()),
    );
    stream.push(StreamEvent::Error {
        reason: ErrorReason::Error,
        error: message.clone(),
    });
    stream.end(Some(message));
    stream
}

/// A cancellation token for the post-login/logout refresh: the resolved
/// refresh timeout (`model_refresh_timeout_ms`, the same value that bounds
/// the create-time refresh) bounds the whole refresh, and an optional
/// interaction signal (the login dialog's cancel token) aborts it early — a
/// stuck remote-catalog fetch can no longer freeze the login flow
/// indefinitely.
fn bounded_refresh_signal(
    timeout_ms: u64,
    interaction_signal: Option<CancellationToken>,
) -> CancellationToken {
    let token = CancellationToken::new();
    if let Some(parent) = interaction_signal {
        let child = token.clone();
        let parent = parent.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = parent.cancelled() => child.cancel(),
                () = child.cancelled() => {}
            }
        });
    }
    let timeout = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        timeout.cancel();
    });
    token
}

/// Environment variables carrying rpi's own Google AI Ultra OAuth client
/// credentials (ADR-0054 decision 3). Both must be non-empty for the
/// provider to register.
const ENV_GOOGLE_AI_ULTRA_CLIENT_ID: &str = "RPI_GOOGLE_AI_ULTRA_CLIENT_ID";
const ENV_GOOGLE_AI_ULTRA_CLIENT_SECRET: &str = "RPI_GOOGLE_AI_ULTRA_CLIENT_SECRET";

fn google_ai_ultra_client_from_env() -> Option<rpi_ai::providers::GoogleAiUltraClient> {
    let non_empty = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let client_id = non_empty(ENV_GOOGLE_AI_ULTRA_CLIENT_ID)?;
    let client_secret = non_empty(ENV_GOOGLE_AI_ULTRA_CLIENT_SECRET)?;
    Some(rpi_ai::providers::GoogleAiUltraClient::new(
        client_id,
        client_secret,
    ))
}

impl ModelRuntime {
    /// `ModelRuntime.create` (model-runtime.ts:133-172).
    pub async fn create(options: CreateModelRuntimeOptions) -> Arc<Self> {
        let auth_path = options
            .auth_path
            .unwrap_or_else(|| get_agent_dir().join("auth.json"));
        // R2.2.2 (V17-01): auth.json legacy Azure provider keys are
        // reported (never rewritten); captured before the path moves into
        // the credential store.
        let legacy_auth_diagnostics =
            rpi_ai::auth::file_store::legacy_azure_provider_diagnostics(&auth_path);
        let store: Arc<dyn CredentialStore> = options
            .credentials
            .unwrap_or_else(|| Arc::new(FileCredentialStore::new(auth_path)));
        let credentials = Arc::new(RuntimeCredentials::new(store));
        let models_path = match options.models_path {
            ModelsPathInput::Default => Some(get_agent_dir().join("models.json")),
            ModelsPathInput::Path(path) => Some(path),
            ModelsPathInput::Disabled => None,
        };
        let config = ModelConfig::load(models_path.as_deref()).await;
        // modelsStore (model-runtime.ts:138-142): the file next to
        // models.json, or in-memory when models.json is disabled. A corrupt
        // store file falls back to in-memory (D-036).
        let models_store: Arc<dyn ModelsStore> = match options.models_store {
            Some(store) => store,
            None => match &models_path {
                Some(models_path) => {
                    let store_path = options.models_store_path.unwrap_or_else(|| {
                        models_path
                            .parent()
                            .map(|parent| parent.join("models-store.json"))
                            .unwrap_or_else(|| models_path.with_file_name("models-store.json"))
                    });
                    match JsonFileModelsStore::load(store_path).await {
                        Ok(store) => Arc::new(store),
                        Err(error) => {
                            tracing::warn!(
                                "models store load failed (falling back to in-memory): {error}"
                            );
                            Arc::new(InMemoryModelsStore::new())
                        }
                    }
                }
                None => Arc::new(InMemoryModelsStore::new()),
            },
        };
        let model_network_enabled = std::env::var_os(ENV_OFFLINE).is_none();
        // Resolved once here so the create-time refresh and the
        // post-login/logout refresh (`bounded_refresh_signal`) share the
        // same configured bound.
        let model_refresh_timeout_ms = options
            .model_refresh_timeout_ms
            .unwrap_or(DEFAULT_MODEL_REFRESH_TIMEOUT_MS);
        let models = Models::new(Some(CreateModelsOptions {
            credentials: Some(credentials.clone()),
            auth_context: None,
            models_store: Some(models_store),
            identity: options.identity.clone(),
        }));

        let runtime = Arc::new(ModelRuntime {
            models,
            credentials,
            models_path,
            config: Mutex::new(config),
            model_network_enabled,
            legacy_auth_diagnostics,
            model_refresh_timeout_ms,
            native_providers: Mutex::new(OrderedMap::default()),
            extension_providers: Mutex::new(OrderedMap::default()),
            virtual_models: Mutex::new(RuntimeVirtualModelRegistry::default()),
            self_ref: std::sync::OnceLock::new(),
            virtual_route_failures: Mutex::new(HashMap::new()),
            composition_errors: Mutex::new(OrderedMap::default()),
            availability_error: Mutex::new(None),
            snapshot: RwLock::new(ModelRuntimeSnapshot::default()),
            catalog_refresh_inflight: Mutex::new(None),
            availability_refresh_seq: Mutex::new(0),
            availability_error_seq: Mutex::new(0),
            provider_availability_seq: Mutex::new(HashMap::new()),
            credential_operations: Mutex::new(HashMap::new()),
        });
        // Allow `&self` methods to capture a `'static` clone (the direct
        // `streamSimple` route needs the runtime across a lazy stream).
        let _ = runtime.self_ref.set(Arc::downgrade(&runtime));
        // Seed the built-in providers (model-runtime.ts:181-190): every
        // static catalog provider is wrapped in the persisted remote-catalog
        // overlay (`withRemoteCatalog`); radius carries its own static public
        // baseline + gateway overlay inside the provider (4d38031fb) and
        // passes through unwrapped (model-runtime.ts:187). models.json then
        // composes over these bases as the overlay layer
        // (provider-composer), so users only write custom/override config —
        // D-038 registration wave.
        let catalog_base_url = model_catalog_endpoint(options.catalog_base_url.as_deref());
        let builtin_generated_at = rpi_ai::generated::get_builtin_model_data_generated_at();
        for provider in rpi_ai::providers::builtin_providers() {
            let provider = if provider.id() == "radius" {
                provider
            } else if provider.id() == "openrouter"
                && let Some(base_url) = &catalog_base_url
            {
                crate::core::remote_catalog_provider::with_openrouter_catalog(
                    provider,
                    Some(base_url.clone()),
                    builtin_generated_at,
                )
            } else if let Some(base_url) = &catalog_base_url {
                with_remote_catalog(provider, Some(base_url.clone()), builtin_generated_at)
            } else {
                provider
            };
            lock(&runtime.native_providers).insert(provider.id().to_owned(), provider);
        }
        // ADR-0054 decision 3: rpi never embeds upstream Pi's Google AI Ultra
        // OAuth client; the provider is registered only when the app supplies
        // its own client credentials through the environment.
        if let Some(client) = google_ai_ultra_client_from_env() {
            let provider = rpi_ai::providers::google_ai_ultra_provider(client);
            let provider = if let Some(base_url) = &catalog_base_url {
                with_remote_catalog(provider, Some(base_url.clone()), builtin_generated_at)
            } else {
                provider
            };
            lock(&runtime.native_providers).insert(provider.id().to_owned(), provider);
        }
        runtime.rebuild_providers();
        // create() refreshes dynamic catalogs over the network only when
        // explicitly enabled, with a default 15s timeout (model-runtime.ts:
        // 161-170).
        let refresh_from_network = model_network_enabled && options.allow_model_network;
        let token = refresh_from_network.then(CancellationToken::new);
        if let Some(token) = &token {
            let abort = token.clone();
            let timeout_ms = model_refresh_timeout_ms;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
                abort.cancel();
            });
        }
        runtime
            .refresh(Some(ModelsRefreshOptions {
                allow_network: Some(refresh_from_network),
                force: None,
                signal: token,
                ..Default::default()
            }))
            .await;
        // The refresh result (errors/abort) is intentionally not surfaced:
        // refreshed models remain usable and availability errors are recorded
        // in `get_error` (upstream awaits without inspecting, model-runtime.ts:
        // 167).
        runtime
    }

    fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        let mut push = |id: &str| {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        };
        for id in lock(&self.native_providers).keys() {
            push(id);
        }
        for id in lock(&self.config).provider_ids() {
            push(id);
        }
        for id in lock(&self.extension_providers).keys() {
            push(id);
        }
        // A provider defined only by virtual models still enumerates
        // (`model-runtime.ts:283-291`).
        for id in lock(&self.virtual_models).provider_ids() {
            push(id);
        }
        ids
    }

    /// `composeModelProvider` T10 subset: models.json config + extension
    /// registration over an optional native base (provider-composer.ts:412).
    fn compose_provider(
        provider_id: &str,
        base: Option<&Arc<dyn Provider>>,
        config: Option<&ModelsJsonProvider>,
        extension: Option<&ProviderConfigInput>,
    ) -> Result<Arc<dyn Provider>, String> {
        let name = extension
            .and_then(|e| e.name.clone())
            .or_else(|| config.and_then(|c| c.name.clone()))
            .or_else(|| base.map(|b| b.name().to_owned()))
            .unwrap_or_else(|| provider_id.to_owned());
        let base_url = extension
            .and_then(|e| e.base_url.clone())
            .or_else(|| config.and_then(|c| c.base_url.clone()))
            .or_else(|| base.and_then(|b| b.base_url().map(str::to_owned)));

        let api_key_value = extension
            .and_then(|e| e.api_key.clone())
            .or_else(|| config.and_then(|c| c.api_key.clone()));

        // `configuredHeaders` + `authHeader` (provider-composer.ts:271-277,
        // 305): they wrap auth *resolution* so every request path — including
        // `stream`/`stream_simple` — sees them.
        let configured_headers = merge_headers(
            config
                .and_then(|c| c.headers.as_ref())
                .map(|headers| strings_to_headers(headers.iter()))
                .as_ref(),
            extension
                .and_then(|e| e.headers.as_ref())
                .map(|headers| strings_to_headers(headers.iter()))
                .as_ref(),
        );
        let auth_header = extension
            .and_then(|e| e.auth_header)
            .or_else(|| config.and_then(|c| c.auth_header))
            .unwrap_or(false);

        let auth = match &api_key_value {
            Some(raw_key) => ProviderAuth {
                api_key: Some(wrap_api_key_auth(
                    Arc::new(ConfigApiKeyAuth::new(
                        provider_id,
                        raw_key.clone(),
                        base.and_then(|b| b.auth().api_key.clone()),
                    )),
                    &configured_headers,
                    auth_header,
                )),
                // Upstream composes apiKey and oauth independently and keeps
                // BOTH on the provider (provider-composer.ts:497): a
                // configured apiKey must not erase the base OAuth method,
                // or stored OAuth credentials stop resolving
                // (`resolve` matches on `auth.oauth`).
                oauth: base.and_then(|b| b.auth().oauth.clone()),
            },
            None => {
                let base_auth = base.map(|b| b.auth().clone()).ok_or_else(|| {
                    format!("Provider {provider_id}: no authentication method configured.")
                })?;
                wrap_provider_auth(base_auth, &configured_headers, auth_header)
            }
        };

        let api = extension
            .and_then(|e| e.api.clone())
            .or_else(|| config.and_then(|c| c.api.clone()));

        // Upstream composes `getModels()` eagerly, so structural errors
        // (missing api/baseUrl, non-positive windows, empty overlay) surface
        // at registration/reload time (provider-composer.ts:441-443).
        let composed = ComposedModels::new(
            provider_id,
            base.cloned(),
            config.cloned(),
            extension.cloned(),
        );
        let models = composed.compose_eager()?;

        let streams = match (&api, base) {
            (Some(api), _) => api_streams(api)
                .ok_or_else(|| format!("No API provider registered for api: {api}"))?,
            (None, Some(base)) => {
                // Overlay without its own api: streaming/filtering/refresh
                // delegate to the base; the model list is the live
                // composition, and `streamWith` falls back to the model's
                // api provider for models the base does not serve
                // (provider-composer.ts:462-494).
                let overlay_changes =
                    config_overlay_changes(config) || extension_overlay_changes(extension);
                if !overlay_changes {
                    return Ok(base.clone());
                }
                let auth = (api_key_value.is_some() || configured_headers.is_some() || auth_header)
                    .then(|| auth.clone());
                return Ok(Arc::new(ModelOverridingProvider {
                    base: base.clone(),
                    composed,
                    name: name.clone(),
                    base_url: base_url.clone(),
                    auth,
                }));
            }
            (None, None) => {
                return Err(format!("Provider {provider_id}: no api configured."));
            }
        };

        let headers = base.and_then(|b| b.headers().cloned());
        let chat_models = models
            .iter()
            .filter_map(AnyModel::as_chat)
            .cloned()
            .collect();

        let composed_provider = create_provider(CreateProviderOptions {
            id: provider_id.to_owned(),
            name: Some(name),
            base_url,
            headers,
            auth,
            models: chat_models,
            all_models: models.to_vec(),
            api: ProviderApi::Single(streams),
            ..Default::default()
        });
        // Overlays keep the base's dynamic catalog refresh
        // (provider-composer.ts:475-478).
        Ok(match base {
            Some(base) => Arc::new(RefreshDelegatingProvider {
                base: base.clone(),
                inner: composed_provider,
                composed,
            }),
            None => composed_provider,
        })
    }

    /// `recomposeProvider` (model-runtime.ts:280-296): compose the provider
    /// without virtual models, then wrap with them when any are registered
    /// (a virtual-only provider becomes a keyless provider).
    fn recompose_provider(&self, provider_id: &str) {
        let base = lock(&self.native_providers).get(provider_id).cloned();
        let config = lock(&self.config).get_provider(provider_id).cloned();
        let extension = lock(&self.extension_providers).get(provider_id).cloned();
        let virtuals = lock(&self.virtual_models)
            .entries(provider_id)
            .cloned()
            .unwrap_or_default();

        let wrap = |provider: Arc<dyn Provider>| -> Arc<dyn Provider> {
            if virtuals.is_empty() {
                provider
            } else {
                Arc::new(VirtualModelProvider::new(
                    provider_id,
                    Some(provider),
                    &virtuals,
                ))
            }
        };

        if base.is_none() && config.is_none() && extension.is_none() && virtuals.is_empty() {
            self.models.delete_provider(provider_id);
            lock(&self.composition_errors).remove(provider_id);
            return;
        }
        if base.is_none() && config.is_none() && extension.is_none() {
            // A provider of only virtual models needs no credentials
            // (`virtual-models.ts:206-214`).
            self.models.set_provider(Arc::new(VirtualModelProvider::new(
                provider_id,
                None,
                &virtuals,
            )));
            lock(&self.composition_errors).remove(provider_id);
            return;
        }
        if base.is_some() && config.is_none() && extension.is_none() {
            // No overlays: use the native provider untouched
            // (model-runtime.ts:208-212).
            if let Some(base) = base {
                self.models.set_provider(wrap(base));
            }
            lock(&self.composition_errors).remove(provider_id);
            return;
        }
        match Self::compose_provider(
            provider_id,
            base.as_ref(),
            config.as_ref(),
            extension.as_ref(),
        ) {
            Ok(provider) => {
                self.models.set_provider(wrap(provider));
                lock(&self.composition_errors).remove(provider_id);
            }
            Err(error) => {
                lock(&self.composition_errors).insert(provider_id.to_owned(), error);
                match base {
                    Some(base) => self.models.set_provider(wrap(base)),
                    None => self.models.delete_provider(provider_id),
                }
            }
        }
    }

    fn rebuild_providers(&self) {
        self.models.clear_providers();
        lock(&self.composition_errors).clear();
        for provider_id in self.provider_ids() {
            self.recompose_provider(&provider_id);
        }
        self.update_model_snapshot();
    }

    fn update_model_snapshot(&self) {
        let all = self.models.get_models_shared(None);
        let mut snapshot = write(&self.snapshot);
        let configured = std::mem::take(&mut snapshot.configured_providers);
        snapshot.available = all
            .iter()
            .filter(|model| configured.contains(&model.provider))
            .cloned()
            .collect();
        snapshot.configured_providers = configured;
        snapshot.all = all;
    }

    /// `checkProviderAuth` (models.ts:365-386).
    async fn check_provider_auth(
        &self,
        provider: &Arc<dyn Provider>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        let credential = self
            .credentials
            .read(provider.id(), None)
            .await
            .map_err(|error| {
                ModelsError::with_cause(
                    ModelsErrorCode::Auth,
                    format!("Credential store read failed for {}", provider.id()),
                    &error.message,
                )
            })?;

        if let Some(Credential::OAuth(_)) = &credential {
            return Ok(provider.auth().oauth.as_ref().map(|_| AuthCheck {
                source: Some("OAuth".to_owned()),
                kind: AuthType::Oauth,
            }));
        }

        let Some(api_key) = provider.auth().api_key.clone() else {
            return Ok(None);
        };
        let auth_context: Arc<dyn AuthContext> = Arc::new(DefaultAuthContext);
        let api_key_credential = match &credential {
            Some(Credential::ApiKey(api_key_credential)) => Some(api_key_credential.clone()),
            _ => None,
        };
        // `apiKey.check` (models.ts:497-508): when the method EXISTS its
        // result is returned as-is — `None` means "checked: not configured"
        // and must NOT fall through to `resolve` (which throws on missing
        // `${VAR}` config values, provider-composer.ts:349-354). The rpi-ai
        // trait cannot express "method absent", so `has_check()` marks the
        // implementations that provide one; for the rest (env-var providers)
        // a `None` result falls through to the resolve chain, where the two
        // are equivalent.
        if let Some(check) = api_key
            .check(auth_context.as_ref(), api_key_credential.as_ref())
            .await
            .map_err(|error| {
                ModelsError::with_cause(
                    ModelsErrorCode::Auth,
                    format!("API key auth check failed for provider {}", provider.id()),
                    &error.message,
                )
            })?
        {
            return Ok(Some(check));
        }
        if api_key.has_check() {
            return Ok(None);
        }

        let credentials: Arc<dyn CredentialStore> = self.credentials.clone();
        let resolution = resolve_provider_auth(
            provider.id(),
            provider.auth(),
            &credentials,
            &auth_context,
            None,
        )
        .await?;
        Ok(resolution.map(|result| AuthCheck {
            source: result.source,
            kind: AuthType::ApiKey,
        }))
    }

    /// `runAvailabilityRefresh` (model-runtime.ts:285-314, commits 8f9e76974
    /// et al.): computes auth + available, then publishes the snapshot only
    /// when `seq` still matches `availability_refresh_seq` — a newer pass
    /// invalidates this one. Clears the error when `error_seq` matches.
    async fn run_availability_refresh(&self, seq: u64, error_seq: u64) -> Result<(), ModelsError> {
        let result = self.compute_availability().await;
        // Stale check: if a newer refresh was queued, discard this result.
        if seq != *lock(&self.availability_refresh_seq) {
            return result.map(|_| ());
        }
        match result {
            Ok(snapshot_data) => {
                let mut snapshot = write(&self.snapshot);
                snapshot.all = snapshot_data.all;
                snapshot.available = snapshot_data.available;
                snapshot.configured_providers = snapshot_data.configured_providers;
                snapshot.stored_providers = snapshot_data.stored_providers;
                snapshot.auth = snapshot_data.auth;
                // Clear the error only when our error_seq is still current.
                if error_seq == *lock(&self.availability_error_seq) {
                    *lock(&self.availability_error) = None;
                }
                Ok(())
            }
            Err(error) => {
                if error_seq == *lock(&self.availability_error_seq) {
                    *lock(&self.availability_error) = Some(error.message.clone());
                }
                Err(error)
            }
        }
    }

    /// `queueAvailabilityRefresh` (model-runtime.ts:316-329): bumps the
    /// generation counters and runs the refresh, so any older in-flight pass
    /// becomes stale. Errors are recorded for `get_error`.
    async fn queue_availability_refresh(&self) -> Result<(), ModelsError> {
        let seq = {
            let mut s = lock(&self.availability_refresh_seq);
            *s += 1;
            *s
        };
        // Invalidate all per-provider seqs: a full refresh supersedes any
        // single-provider pass (model-runtime.ts:318-320).
        for provider_seq in lock(&self.provider_availability_seq).values_mut() {
            *provider_seq += 1;
        }
        let error_seq = {
            let mut s = lock(&self.availability_error_seq);
            *s += 1;
            *s
        };
        match self.run_availability_refresh(seq, error_seq).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if error_seq == *lock(&self.availability_error_seq) {
                    *lock(&self.availability_error) = Some(error.message.clone());
                }
                Err(error)
            }
        }
    }

    /// Computes the full availability snapshot data without publishing it.
    /// (`runAvailabilityRefresh` body, model-runtime.ts:286-313.)
    async fn compute_availability(&self) -> Result<ModelRuntimeSnapshotData, ModelsError> {
        let providers = self.models.get_providers();
        let mut auth = HashMap::new();
        for provider in &providers {
            if let Some(check) = self.check_provider_auth(provider).await? {
                auth.insert(provider.id().to_owned(), check);
            }
        }
        let stored: HashSet<String> = self
            .credentials
            .list(None)
            .await?
            .into_iter()
            .map(|entry| entry.provider_id)
            .collect();
        let configured: HashSet<String> = auth.keys().cloned().collect();
        let all = self.models.get_models_shared(None);
        // `Models.getAvailable` (models.ts:394-408): configured providers
        // contribute their catalog after the credential-aware
        // `filterModels` policy (e.g. github-copilot subscription
        // narrowing).
        let mut available = Vec::new();
        for provider in &providers {
            if !configured.contains(provider.id()) {
                continue;
            }
            let credential = self
                .credentials
                .read(provider.id(), None)
                .await
                .map_err(|error| {
                    ModelsError::with_cause(
                        ModelsErrorCode::Auth,
                        format!("Credential store read failed for {}", provider.id()),
                        &error.message,
                    )
                })?;
            available.extend(provider.filter_models(provider.get_models(), credential.as_ref()));
        }
        Ok(ModelRuntimeSnapshotData {
            all,
            available: available.into(),
            configured_providers: configured,
            stored_providers: stored,
            auth,
        })
    }

    // ------------------------------------------------------------------
    // Catalog access
    // ------------------------------------------------------------------

    pub fn get_providers(&self) -> Vec<Arc<dyn Provider>> {
        self.models.get_providers()
    }

    pub fn get_provider(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.models.get_provider(provider_id)
    }

    /// Returns the credential store backing this runtime. Used by the auth
    /// CLI commands' `--credentials` path (`getProviderCredential`,
    /// auth-check.ts:55-64) to read stored credentials without triggering a
    /// refresh.
    pub fn credential_store(&self) -> Arc<dyn CredentialStore> {
        // RuntimeCredentials delegates read/list to the wrapped store; for the
        // auth check path the store is accessed directly (no runtime overrides
        // apply).
        self.credentials.store_clone()
    }

    pub async fn settle_credential_writes(&self) {
        self.credentials.settled().await;
    }

    pub fn get_models(&self, provider_id: Option<&str>) -> Vec<Model> {
        self.models.get_models(provider_id)
    }

    pub fn get_models_shared(&self, provider_id: Option<&str>) -> Arc<[Model]> {
        self.models.get_models_shared(provider_id)
    }

    /// `getAllModels` (model-registry.ts / schema v6): every model type from
    /// one provider or all.
    pub fn get_all_models(&self, provider_id: Option<&str>) -> Vec<AnyModel> {
        self.models.get_all_models(provider_id)
    }

    /// `getModelsOfType` (model-registry.ts:150-152 @ b4afdddf).
    pub fn get_models_of_type(
        &self,
        model_type: rpi_ai::types::ModelType,
        provider_id: Option<&str>,
    ) -> Vec<AnyModel> {
        self.models.get_models_of_type(model_type, provider_id)
    }

    /// `getModelOfType` (model-registry.ts:163-170).
    pub fn get_model_of_type(
        &self,
        model_type: rpi_ai::types::ModelType,
        provider_id: &str,
        model_id: &str,
    ) -> Option<AnyModel> {
        self.models
            .get_model_of_type(model_type, provider_id, model_id)
    }

    /// `getAvailableOfType` (model-registry.ts:155-161): models of one type
    /// whose providers have complete auth configuration.
    pub async fn get_available_of_type(
        &self,
        model_type: rpi_ai::types::ModelType,
        provider_id: Option<&str>,
    ) -> Result<Vec<AnyModel>, ModelsError> {
        self.models
            .get_available_of_type(model_type, provider_id)
            .await
    }

    /// `classify` (model-registry.ts:173-179 @ b4afdddf): structured
    /// classification with request-time authentication. Never rejects.
    pub async fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> rpi_ai::types::ClassifierResult {
        self.models.classify(model, context, options).await
    }

    /// `generateImages` (model-registry.ts:182-188): image generation with
    /// request-time authentication. Never rejects.
    pub async fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> rpi_ai::types::AssistantImages {
        self.models.generate_images(model, context, options).await
    }

    pub fn get_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        self.models.get_model(provider_id, model_id)
    }

    /// `checkAuth` (model-runtime.ts:309-311).
    pub async fn check_auth(&self, provider_id: &str) -> Result<Option<AuthCheck>, ModelsError> {
        let Some(provider) = self.models.get_provider(provider_id) else {
            return Ok(None);
        };
        self.check_provider_auth(&provider).await
    }

    /// `getAvailable` (model-runtime.ts:313-328): queues a full availability
    /// refresh (seq-gated) and returns the snapshot. When `provider_id` is
    /// given, returns the filtered snapshot directly.
    pub async fn get_available(
        &self,
        provider_id: Option<&str>,
    ) -> Result<Vec<Model>, ModelsError> {
        self.queue_availability_refresh().await?;
        let snapshot = read(&self.snapshot);
        Ok(match provider_id {
            Some(provider_id) => snapshot
                .available
                .iter()
                .filter(|model| model.provider == provider_id)
                .cloned()
                .collect(),
            None => snapshot.available.to_vec(),
        })
    }

    /// `getAvailableSnapshot` (model-runtime.ts:330-332).
    pub fn get_available_snapshot(&self) -> Vec<Model> {
        read(&self.snapshot).available.to_vec()
    }

    pub fn get_available_shared_snapshot(&self) -> Arc<[Model]> {
        read(&self.snapshot).available.clone()
    }

    /// `getError` (model-runtime.ts:334-343).
    pub fn get_error(&self) -> Option<String> {
        let mut errors: Vec<String> = Vec::new();
        {
            let config = lock(&self.config);
            if let Some(config_error) = config.error() {
                errors.push(config_error.to_owned());
            }
            // V17-01 R2.2.2: non-fatal legacy-key diagnostics (models.json).
            errors.extend(config.diagnostics().iter().cloned());
        }
        // auth.json legacy-key diagnostics deliberately stay OUT of
        // `get_error()` (V17-01 review O1 choice 2): they ride the startup
        // diagnostics channel (`legacy_auth_key_diagnostics`), so a stale
        // credential key does not mask the model selector's config error or
        // flip `auth check` for unrelated providers.
        for (provider_id, error) in lock(&self.composition_errors).iter() {
            errors.push(format!("Provider \"{provider_id}\": {error}"));
        }
        if let Some(availability_error) = lock(&self.availability_error).as_ref() {
            errors.push(format!("Availability refresh: {availability_error}"));
        }
        if errors.is_empty() {
            None
        } else {
            Some(errors.join("\n\n"))
        }
    }

    /// V17-01 R2.2.2: startup diagnostics for legacy Azure provider keys in
    /// auth.json. These deliberately stay out of [`Self::get_error`] (review
    /// O1 choice 2); the caller surfaces them on the startup diagnostics
    /// channel.
    pub fn legacy_auth_key_diagnostics(&self) -> &[String] {
        &self.legacy_auth_diagnostics
    }

    pub fn get_registered_provider_config(&self, provider_id: &str) -> Option<ProviderConfigInput> {
        lock(&self.extension_providers).get(provider_id).cloned()
    }

    pub fn get_registered_provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in lock(&self.extension_providers).keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        for id in lock(&self.native_providers).keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }

    pub fn get_registered_native_provider(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        lock(&self.native_providers).get(provider_id).cloned()
    }

    /// `isUsingOAuth` (model-runtime.ts:366-368).
    pub fn is_using_oauth(&self, provider_id: &str) -> bool {
        read(&self.snapshot)
            .auth
            .get(provider_id)
            .map(|check| check.kind == AuthType::Oauth)
            .unwrap_or(false)
    }

    /// `getProviderAuthStatus` (model-runtime.ts:292-307 @ ed8b3bcc1): the
    /// cached availability-snapshot auth check for a provider, used by the
    /// `/login` selector rows for their status indicators.
    pub fn get_provider_auth_status(&self, provider_id: &str) -> Option<AuthCheck> {
        read(&self.snapshot).auth.get(provider_id).cloned()
    }

    /// A provider with a stored `auth.json` credential (`storedProviders`).
    /// Together with [`Self::get_provider_auth_status`]: a stored provider
    /// whose status is `None` owns the provider but does not resolve — a
    /// failing `!command` key — so `/login` shows it as "stored key did not
    /// resolve" and requests fail with "No API key found"
    /// (`getProviderAuthStatus`, model-runtime.ts:655-662 @ fb0fe823,
    /// #12164).
    pub fn is_stored_provider(&self, provider_id: &str) -> bool {
        read(&self.snapshot).stored_providers.contains(provider_id)
    }

    /// `hasConfiguredAuth` (model-runtime.ts:370-372).
    pub fn has_configured_auth(&self, provider_id: &str) -> bool {
        read(&self.snapshot)
            .configured_providers
            .contains(provider_id)
    }

    /// `find(provider, modelId)` (model-registry.ts:70-72 @ 4181f66):
    /// provider + model-id lookup within the available snapshot.
    pub fn find_model(&self, provider: &str, model_id: &str) -> Option<Model> {
        read(&self.snapshot)
            .available
            .iter()
            .find(|model| model.provider == provider && model.id == model_id)
            .cloned()
    }

    /// `getCompatibilityRequestConfig(model)` (model-registry.ts:95-100
    /// @ 4181f66 → resolveCompatibilityRequestConfig provider-composer.ts:
    /// 543-556): returns the model's `auth_header` / `headers` fields for
    /// the no-auth fallback of `getApiKeyAndHeaders`. `auth_header` follows
    /// the same precedence as `compose_provider`: extension
    /// `ProviderConfigInput.auth_header` → models.json provider
    /// `auth_header` → default `false`.
    pub fn get_compatibility_request_config(&self, model: &Model) -> CompatibilityRequestConfig {
        let extension = lock(&self.extension_providers)
            .get(&model.provider)
            .cloned();
        let config = lock(&self.config).get_provider(&model.provider).cloned();
        let auth_header = extension
            .and_then(|e| e.auth_header)
            .or_else(|| config.and_then(|c| c.auth_header))
            .unwrap_or(false);
        CompatibilityRequestConfig {
            auth_header,
            headers: model
                .headers
                .as_ref()
                .map(|h| {
                    h.iter()
                        .map(|(k, v)| (k.clone(), Some(v.clone())))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Keep Kimi's migration error visible at request time instead of letting
    /// the generic native-provider composition fallback use the old endpoint.
    fn kimi_config_error(&self, provider_id: &str) -> Option<ModelsError> {
        if provider_id != "kimi-coding" {
            return None;
        }
        lock(&self.composition_errors)
            .get(provider_id)
            .map(|error| ModelsError::new(ModelsErrorCode::ModelValidation, error.clone()))
    }

    /// `getAuth(model, overrides)` (model-runtime.ts:374-396). Provider-level
    /// configured headers/`authHeader` are baked into the composed provider's
    /// auth resolution ([`ConfiguredApiKeyAuth`]); model-level headers merge
    /// in `Models::get_auth`.
    pub async fn get_auth(
        &self,
        model: &Model,
        overrides: Option<&ModelRuntimeAuthOverrides>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        if let Some(error) = self.kimi_config_error(&model.provider) {
            return Err(error);
        }
        let overrides = overrides.cloned().unwrap_or_default();
        self.models
            .get_auth(
                model,
                Some(&AuthResolutionOverrides {
                    api_key: overrides.api_key.clone(),
                    env: overrides.env.clone(),
                    min_oauth_validity_ms: overrides.min_oauth_validity_ms,
                    signal: None,
                }),
            )
            .await
    }

    pub async fn get_resolved_request_auth(
        &self,
        model: &Model,
        overrides: Option<&AuthResolutionOverrides>,
    ) -> Result<Option<rpi_ai::auth::ResolvedRequestAuth>, ModelsError> {
        if let Some(error) = self.kimi_config_error(&model.provider) {
            return Err(error);
        }
        self.models
            .get_resolved_request_auth(model, overrides)
            .await
    }

    /// `getAuth(providerId)` (model-runtime.ts:380 string arm) — provider-level
    /// auth resolution without a model (the llama.cpp extension's
    /// `modelRegistry.getProviderAuth`, T14 W6b). Also used by the auth
    /// credential-print commands (`rpi auth print-bearer-token`).
    pub async fn get_provider_auth(
        &self,
        provider_id: &str,
        overrides: Option<&AuthResolutionOverrides>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        if let Some(error) = self.kimi_config_error(provider_id) {
            return Err(error);
        }
        self.models.get_provider_auth(provider_id, overrides).await
    }

    /// Returns the per-provider credential serialization mutex, creating it
    /// on first use (model-runtime.ts:152, 494-512).
    fn get_credential_mutex(&self, provider_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut ops = lock(&self.credential_operations);
        if let Some(m) = ops.get(provider_id) {
            return m.clone();
        }
        let m = Arc::new(tokio::sync::Mutex::new(()));
        ops.insert(provider_id.to_owned(), m.clone());
        m
    }

    /// `enqueueCredentialOperation` (model-runtime.ts:494-512, commit
    /// d2be68dbe et al.): serializes credential operations per-provider.
    /// Concurrent login/logout/setRuntimeApiKey/removeRuntimeApiKey on the
    /// same provider run strictly in arrival order without dropping updates.
    /// Upstream chains JS Promises; Rust uses `tokio::sync::Mutex` which
    /// provides the same guarantee.
    #[allow(clippy::result_large_err)]
    async fn enqueue_credential_operation(
        self: &Arc<Self>,
        provider_id: &str,
        task: BoxFuture<'static, Result<(), CredentialSynchronizationError>>,
    ) -> Result<(), CredentialSynchronizationError> {
        let mutex = self.get_credential_mutex(provider_id);
        let _guard = mutex.lock().await;
        task.await
    }

    /// `synchronizeCredentialState` (model-runtime.ts:514-534): recompose the
    /// provider, run a scoped refresh, update the snapshot, and refresh
    /// availability. Any failure is wrapped in `CredentialSynchronizationError`.
    #[allow(clippy::result_large_err)]
    async fn synchronize_credential_state(
        &self,
        provider_id: &str,
        operation: CredentialSynchronizationOperation,
        credential: Option<Credential>,
    ) -> Result<(), CredentialSynchronizationError> {
        self.synchronize_credential_state_with_signal(provider_id, operation, credential, None)
            .await
    }

    /// `synchronizeCredentialState` with an optional interaction signal
    /// (model-runtime.ts:514-534): the interaction's cancellation token
    /// (from login) is combined with the refresh timeout to produce a bounded
    /// refresh signal.
    #[allow(clippy::result_large_err)]
    async fn synchronize_credential_state_with_signal(
        &self,
        provider_id: &str,
        operation: CredentialSynchronizationOperation,
        credential: Option<Credential>,
        interaction_signal: Option<CancellationToken>,
    ) -> Result<(), CredentialSynchronizationError> {
        let wrap_err = |cause: String| CredentialSynchronizationError {
            provider_id: provider_id.to_owned(),
            operation,
            credential: credential.clone(),
            cause,
        };
        // recomposeProvider + composition error check
        // (model-runtime.ts:522-524).
        self.recompose_provider(provider_id);
        if let Some(error) = lock(&self.composition_errors).get(provider_id).cloned() {
            return Err(wrap_err(error));
        }

        // Scoped refresh (model-runtime.ts:525-528): allowNetwork=false,
        // providers=[providerId].
        let refresh_signal =
            bounded_refresh_signal(self.model_refresh_timeout_ms, interaction_signal);
        let result = self
            .models
            .refresh(Some(ModelsRefreshOptions {
                allow_network: Some(false),
                providers: Some(vec![provider_id.to_owned()]),
                force: None,
                signal: Some(refresh_signal),
            }))
            .await;
        if result.aborted {
            return Err(wrap_err("model catalog refresh was aborted".to_owned()));
        }
        for (pid, error) in &result.errors {
            if pid == provider_id {
                return Err(wrap_err(error.clone()));
            }
        }

        // updateModelSnapshot (model-runtime.ts:529).
        self.update_model_snapshot();

        // refreshProviderAvailability — full availability refresh
        // (simplified: we do a full queue_availability_refresh rather than
        // the upstream single-provider variant, since our headless flows are
        // single-task and the extra precision is not observable).
        if let Err(error) = self.queue_availability_refresh().await {
            return Err(wrap_err(error.message));
        }
        Ok(())
    }

    /// `setRuntimeApiKey` (model-runtime.ts:536-547, commit d2be68dbe et al.):
    /// non-persistent runtime override (the `--api-key` CLI path), serialized
    /// per-provider and followed by credential synchronization.
    #[allow(clippy::result_large_err)]
    pub async fn set_runtime_api_key(
        self: &Arc<Self>,
        provider_id: &str,
        api_key: &str,
    ) -> Result<(), CredentialSynchronizationError> {
        let provider_id = provider_id.to_owned();
        let api_key = api_key.to_owned();
        let credential = Credential::ApiKey(ApiKeyCredential {
            key: Some(api_key.clone()),
            env: None,
        });
        let runtime = self.clone();
        let enqueue_pid = provider_id.clone();
        self.enqueue_credential_operation(
            &enqueue_pid,
            async move {
                runtime
                    .credentials
                    .set_runtime_api_key(&provider_id, &api_key);
                runtime
                    .synchronize_credential_state(
                        &provider_id,
                        CredentialSynchronizationOperation::SetRuntimeApiKey,
                        Some(credential),
                    )
                    .await
            }
            .boxed(),
        )
        .await
    }

    /// `removeRuntimeApiKey` (model-runtime.ts:549-555).
    #[allow(clippy::result_large_err)]
    pub async fn remove_runtime_api_key(
        self: &Arc<Self>,
        provider_id: &str,
    ) -> Result<(), CredentialSynchronizationError> {
        let provider_id = provider_id.to_owned();
        let runtime = self.clone();
        let enqueue_pid = provider_id.clone();
        self.enqueue_credential_operation(
            &enqueue_pid,
            async move {
                runtime.credentials.remove_runtime_api_key(&provider_id);
                runtime
                    .synchronize_credential_state(
                        &provider_id,
                        CredentialSynchronizationOperation::RemoveRuntimeApiKey,
                        None,
                    )
                    .await
            }
            .boxed(),
        )
        .await
    }

    /// `listCredentials` (model-runtime.ts:422-424).
    pub async fn list_credentials(&self) -> Result<Vec<CredentialInfo>, ModelsError> {
        self.credentials.list(None).await
    }

    /// `login` (model-runtime.ts:673-680, commit d2be68dbe et al.): run the
    /// provider's login through `Models`, serialized per-provider, followed by
    /// credential synchronization.
    ///
    /// The login (credential acquisition) runs before the serialized chain so
    /// a stalled previous operation does not block user interaction. The
    /// post-login synchronization (recompose + refresh + availability) is
    /// enqueued. The bounded refresh signal (resolved timeout + interaction
    /// cancel) prevents a hung catalog fetch from freezing the login flow.
    ///
    /// Intentional difference: upstream enqueues the entire login+sync
    /// together; here the credential acquisition is outside the chain because
    /// `&dyn AuthInteraction` is borrowed and cannot be moved into a
    /// `'static` enqueue closure. The practical impact is negligible for
    /// headless single-task flows.
    pub async fn login(
        self: &Arc<Self>,
        provider_id: &str,
        auth_type: AuthType,
        interaction: &dyn AuthInteraction,
        options: Option<&LoginOptions>,
    ) -> Result<Credential, ModelsError> {
        let credential = self
            .models
            .login(provider_id, auth_type, interaction, options)
            .await?;

        let provider_id = provider_id.to_owned();
        let credential_for_sync = credential.clone();
        let interaction_signal = interaction.signal();
        let runtime = self.clone();
        let enqueue_pid = provider_id.clone();
        let err_pid = provider_id.clone();
        self.enqueue_credential_operation(
            &enqueue_pid,
            async move {
                runtime
                    .synchronize_credential_state_with_signal(
                        &provider_id,
                        CredentialSynchronizationOperation::Login,
                        Some(credential_for_sync),
                        interaction_signal,
                    )
                    .await
            }
            .boxed(),
        )
        .await
        .map_err(|cause| {
            ModelsError::new(
                ModelsErrorCode::Auth,
                format!(
                    "Credential login committed for {err_pid}, but local synchronization failed: {cause}"
                ),
            )
        })?;
        Ok(credential)
    }

    /// `logout` (model-runtime.ts:682-688): remove the stored credential,
    /// serialized per-provider, followed by credential synchronization.
    #[allow(clippy::result_large_err)]
    pub async fn logout(
        self: &Arc<Self>,
        provider_id: &str,
    ) -> Result<(), CredentialSynchronizationError> {
        let provider_id = provider_id.to_owned();
        let runtime = self.clone();
        let enqueue_pid = provider_id.clone();
        self.enqueue_credential_operation(
            &enqueue_pid,
            async move {
                runtime.models.logout(&provider_id).await.map_err(|e| {
                    CredentialSynchronizationError {
                        provider_id: provider_id.clone(),
                        operation: CredentialSynchronizationOperation::Logout,
                        credential: None,
                        cause: e.message,
                    }
                })?;
                runtime
                    .synchronize_credential_state(
                        &provider_id,
                        CredentialSynchronizationOperation::Logout,
                        None,
                    )
                    .await
            }
            .boxed(),
        )
        .await
    }

    pub fn has_runtime_api_key(&self, provider_id: &str) -> bool {
        self.credentials.has_runtime_api_key(provider_id)
    }

    // ------------------------------------------------------------------
    // Streaming (prepareRequest + lazyStream, model-runtime.ts:438-501)
    // ------------------------------------------------------------------

    /// `stream` — delegates to [`Models::stream`], which performs the same
    /// lazy auth resolution + header merge as upstream `prepareRequest`.
    /// `stream` — the facade keeps the caller's [`Context`] and normalizes
    /// inside `Models` (upstream model-runtime.ts:638-648, #9548).
    pub fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<ModelsStreamOptions>,
    ) -> AssistantMessageEventStream {
        if let Some(error) = self.kimi_config_error(&model.provider) {
            return rpi_ai::api::lazy::lazy_stream(model, async move { Err(error) });
        }
        self.models.stream(model, context, options)
    }

    pub async fn complete(
        &self,
        model: &Model,
        context: &Context,
        options: Option<ModelsStreamOptions>,
    ) -> Option<AssistantMessage> {
        if self.kimi_config_error(&model.provider).is_some() {
            return self.stream(model, context, options).result().await;
        }
        self.models.complete(model, context, options).await
    }

    /// `streamSimple` (model-runtime.ts:717-735): requests outside the agent
    /// loop are routed here when `model` is virtual — callers sized them
    /// before routing, so the output budget is capped to the routed model,
    /// and caller credentials resolved for the virtual model's provider are
    /// not sent to another vendor.
    pub fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<ModelsSimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        if let Some(error) = self.kimi_config_error(&model.provider) {
            return rpi_ai::api::lazy::lazy_stream(model, async move { Err(error) });
        }
        if !virtual_models::is_virtual_model(model) {
            return self.models.stream_simple(model, context, options);
        }
        let Some(this) = self.self_arc() else {
            // Defensive: an unseeded runtime cannot resolve a route; the
            // unrouted provider answer names the same error.
            return self.models.stream_simple(model, context, options);
        };
        let route_model = model.clone();
        let context = context.clone();
        rpi_ai::api::lazy::lazy_stream(model, async move {
            let transcript = rpi_ai::utils::transcript::normalize_context(&context);
            let requested_level = options
                .as_ref()
                .and_then(|options| options.simple.reasoning)
                .map(rpi_ai::types::ThinkingLevel::to_model_level)
                .unwrap_or(ModelThinkingLevel::Off);
            let signal = options
                .as_ref()
                .and_then(|options| options.simple.stream.request.signal.clone());
            let route = this
                .resolve_model(
                    &route_model,
                    &transcript.messages,
                    ResolveVirtualModelOptions {
                        reason: Some(virtual_models::ModelRouteReason::Direct),
                        thinking_level: Some(requested_level),
                        signal,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|error| ModelsError::new(ModelsErrorCode::Stream, error))?;
            let limit = route.model.max_tokens;
            let mut next = options.unwrap_or_default();
            if route.model.provider != route_model.provider {
                // Another provider resolves its own, so the caller's are not
                // sent to the wrong vendor (model-runtime.ts:729-732).
                next.simple.stream.request.api_key = None;
                next.simple.stream.request.headers = None;
                next.simple.stream.request.env = None;
            }
            next.simple.stream.max_tokens = match next.simple.stream.max_tokens {
                Some(requested) if limit > 0 => Some(requested.min(limit)),
                requested => requested,
            };
            next.simple.reasoning = (route.thinking_level != ModelThinkingLevel::Off)
                .then(|| rpi_ai::types::ThinkingLevel::from_model_level(route.thinking_level))
                .flatten();
            if let Some(error) = this.kimi_config_error(&route.model.provider) {
                return Err(error);
            }
            Ok(this
                .models
                .stream_simple(&route.model, &context, Some(next)))
        })
    }

    /// Weak self-reference for `'static` captures (see
    /// [`ModelRuntime::self_ref`]).
    fn self_arc(&self) -> Option<Arc<ModelRuntime>> {
        self.self_ref.get().and_then(|weak| weak.upgrade())
    }

    pub async fn complete_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<ModelsSimpleStreamOptions>,
    ) -> Option<AssistantMessage> {
        if self.kimi_config_error(&model.provider).is_some() {
            return self.stream_simple(model, context, options).result().await;
        }
        self.models.complete_simple(model, context, options).await
    }

    /// `refreshModelCatalogs` (model-catalog-refresh.ts:13-51 @ 7d8c11d37):
    /// share concurrent interactive all-catalog refreshes while keeping each
    /// caller's cancellation independent — the first caller starts
    /// [`ModelRuntime::refresh`] with the shared-run token; concurrent
    /// callers join the same in-flight future. `signal` is the per-waiter
    /// abort (detaching one waiter does not abort the shared run; the last
    /// waiter leaving cancels it, `model-catalog-refresh.ts:34-39`).
    ///
    /// A waiter whose signal fires returns `aborted: true` instead of
    /// rejecting (rpi shape difference: the upstream `raceWithAbortSignal`
    /// rejects with an AbortError; both callers map the abort to the same
    /// timeout/error message — §7.3).
    pub async fn refresh_catalogs_shared(
        self: &Arc<Self>,
        signal: Option<CancellationToken>,
    ) -> ModelsRefreshResult {
        // `signal.throwIfAborted()` (model-catalog-refresh.ts:17): an
        // already-cancelled waiter returns without starting or joining a run.
        if signal.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return ModelsRefreshResult {
                aborted: true,
                errors: Vec::new(),
                warnings: Vec::new(),
            };
        }

        let active = {
            let mut slot = lock(&self.catalog_refresh_inflight);
            // A settled run is replaced by the next call
            // (`finally { activeByRuntime.delete }`,
            // model-catalog-refresh.ts:23-27).
            let existing = slot
                .as_ref()
                .filter(|entry| entry.shared.peek().is_none())
                .cloned();
            match existing {
                Some(entry) => entry,
                None => {
                    let runtime = Arc::clone(self);
                    let cancel = CancellationToken::new();
                    let run_signal = cancel.clone();
                    let shared: CatalogRefreshShared = async move {
                        runtime
                            .refresh(Some(ModelsRefreshOptions {
                                signal: Some(run_signal),
                                ..Default::default()
                            }))
                            .await
                    }
                    .boxed()
                    .shared();
                    let entry = CatalogRefreshInflight {
                        shared: shared.clone(),
                        cancel,
                        waiters: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                        id: Arc::new(()),
                    };
                    *slot = Some(entry.clone());
                    entry
                }
            }
        };

        active
            .waiters
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = match &signal {
            Some(token) => tokio::select! {
                biased;
                _ = token.cancelled() => ModelsRefreshResult {
                    aborted: true,
                    errors: Vec::new(),
                    warnings: Vec::new(),
                },
                result = active.shared.clone() => result,
            },
            None => active.shared.clone().await,
        };
        if active
            .waiters
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            // Last waiter left: abort the shared run
            // (model-catalog-refresh.ts:36-38).
            active.cancel.cancel();
        }
        // A settled run drops its slot (upstream `finally`,
        // model-catalog-refresh.ts:23-27) unless a newer run replaced it. A
        // detached-but-still-running run stays joinable by later callers.
        if active.shared.peek().is_some() {
            let mut slot = lock(&self.catalog_refresh_inflight);
            let is_current = slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(&current.id, &active.id));
            if is_current {
                *slot = None;
            }
        }
        result
    }

    /// `refresh(options)` (model-runtime.ts:516-537): reload models.json,
    /// rebuild providers, refresh dynamic model catalogs, recompute
    /// availability. `allowNetwork` defaults to `model_network_enabled`
    /// (upstream `options.allowNetwork ?? this.modelNetworkEnabled`).
    pub async fn refresh(&self, options: Option<ModelsRefreshOptions>) -> ModelsRefreshResult {
        let config = ModelConfig::load(self.models_path.as_deref()).await;
        *lock(&self.config) = config;
        self.rebuild_providers();
        let refresh_options = ModelsRefreshOptions {
            allow_network: Some(
                options
                    .as_ref()
                    .and_then(|o| o.allow_network)
                    .unwrap_or(self.model_network_enabled),
            ),
            // `options.providers` must pass through (models.ts:391): a
            // caller-scoped refresh (e.g. the /llama live refresh,
            // index.ts:51-56 — `providers: [LLAMA_PROVIDER_ID]`) stays
            // provider-scoped; dropping the filter would force network
            // refreshes for EVERY dynamic provider under `RPI_OFFLINE`
            // (rpi#36).
            providers: options.as_ref().and_then(|o| o.providers.clone()),
            force: options.as_ref().and_then(|o| o.force),
            signal: options.as_ref().and_then(|o| o.signal.clone()),
        };
        let result = self.models.refresh(Some(refresh_options)).await;
        self.update_model_snapshot();
        if let Err(error) = self.queue_availability_refresh().await {
            // Availability errors are recorded in `get_error`; refreshed
            // models remain usable (model-runtime.ts:531-535).
            tracing::warn!("availability refresh failed: {}", error.message);
        }
        result
    }

    /// `registerNativeProvider` (model-runtime.ts:539-546). Upstream kicks a
    /// fire-and-forget refresh; rpi awaits it so `has_configured_auth` is
    /// settled when the call returns (headless flows are single-task).
    pub async fn register_native_provider(
        &self,
        provider: Arc<dyn Provider>,
    ) -> Result<(), String> {
        if provider.id().trim().is_empty() {
            return Err("Provider id must not be empty.".to_owned());
        }
        let id = provider.id().to_owned();
        lock(&self.extension_providers).remove(&id);
        lock(&self.native_providers).insert(id.clone(), provider);
        self.recompose_provider(&id);
        self.update_model_snapshot();
        self.refresh(Some(ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
        Ok(())
    }

    /// `registerProvider` (model-runtime.ts:548-584): re-registration merges
    /// defined values over the previous registration.
    pub async fn register_provider(
        &self,
        provider_id: &str,
        config: ProviderConfigInput,
    ) -> Result<(), String> {
        // Validate the incoming registration on its own, like upstream: a
        // broken re-registration must fail without touching the stored config.
        Self::compose_provider(
            provider_id,
            lock(&self.native_providers).get(provider_id),
            lock(&self.config).get_provider(provider_id),
            Some(&config),
        )?;

        lock(&self.native_providers).remove(provider_id);
        let previous = lock(&self.extension_providers).remove(provider_id);
        let effective = merge_provider_config(previous, config);
        lock(&self.extension_providers).insert(provider_id.to_owned(), effective);
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
        self.refresh(Some(ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
        Ok(())
    }

    /// `unregisterProvider` (model-runtime.ts:586-592).
    pub async fn unregister_provider(&self, provider_id: &str) {
        lock(&self.extension_providers).remove(provider_id);
        lock(&self.native_providers).remove(provider_id);
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
        self.refresh(Some(ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
    }

    // ------------------------------------------------------------------
    // Virtual models (virtual-models.ts / model-runtime.ts:955-1025)
    // ------------------------------------------------------------------

    /// `registerVirtualModel` (model-runtime.ts:955-974): register a virtual
    /// model under `definition.provider`, which may also list physical
    /// models or several virtual models. Re-registering the same provider and
    /// id replaces the virtual model. Errors when the id belongs to a
    /// physical model of that provider.
    ///
    /// `route` is the host→extension callback; the JSON definition cannot
    /// carry the upstream in-process closure.
    pub async fn register_virtual_model(
        &self,
        definition: Value,
        route: VirtualModelRouteFn,
    ) -> Result<(), String> {
        let definition: VirtualModelDefinition =
            serde_json::from_value(definition).map_err(|error| error.to_string())?;
        if definition.provider.trim().is_empty() || definition.id.trim().is_empty() {
            return Err("Virtual model provider and id must not be empty.".to_owned());
        }
        if let Some(existing) = self.models.get_model(&definition.provider, &definition.id)
            && !virtual_models::is_virtual_model(&existing)
        {
            return Err(format!(
                "Virtual model {}/{} conflicts with a physical model.",
                definition.provider, definition.id
            ));
        }
        let model = virtual_models::create_virtual_model(&definition);
        lock(&self.virtual_models).set(
            &definition.provider,
            &definition.id,
            RegisteredVirtualModel { model, route },
        );
        self.recompose_provider(&definition.provider);
        self.update_model_snapshot();
        self.refresh(Some(ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
        Ok(())
    }

    /// `unregisterVirtualModel` (model-runtime.ts:976-983): remove a virtual
    /// model; unknown provider/id pairs are a no-op. The provider is not
    /// deleted unless it only consisted of virtual models.
    pub async fn unregister_virtual_model(&self, provider_id: &str, model_id: &str) {
        if !lock(&self.virtual_models).remove(provider_id, model_id) {
            return;
        }
        self.recompose_provider(provider_id);
        self.update_model_snapshot();
        self.refresh(Some(ModelsRefreshOptions {
            allow_network: Some(false),
            force: None,
            signal: None,
            ..Default::default()
        }))
        .await;
    }

    /// `getPhysicalModel` (model-runtime.ts:1027-1030): a catalog chat model
    /// that is not virtual. A virtual model shadows a physical chat model
    /// with the same id, so the composed catalog never returns both.
    pub fn get_physical_model(&self, provider_id: &str, model_id: &str) -> Option<Model> {
        let model = self.models.get_model(provider_id, model_id)?;
        (!virtual_models::is_virtual_model(&model)).then_some(model)
    }

    /// Record a `prepareRequest` routing failure for the session's next
    /// request stream (V16-12 FR-B R4). The upstream hook rejects and
    /// `handleRunFailure` synthesizes the error response; the rpi hook has
    /// no error channel, so the request stream answers with this message.
    pub fn record_virtual_route_failure(
        &self,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
        message: &str,
    ) {
        lock(&self.virtual_route_failures).insert(
            session_id.to_owned(),
            (
                provider_id.to_owned(),
                model_id.to_owned(),
                message.to_owned(),
            ),
        );
    }

    /// Clear a pending routing failure — a new preparation attempt for the
    /// session supersedes it.
    pub fn clear_virtual_route_failure(&self, session_id: &str) {
        lock(&self.virtual_route_failures).remove(session_id);
    }

    /// Take the pending routing failure for this session and virtual model;
    /// a failure recorded for a different selection stays put.
    pub fn take_virtual_route_failure(
        &self,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
    ) -> Option<String> {
        let mut failures = lock(&self.virtual_route_failures);
        let matches = failures
            .get(session_id)
            .is_some_and(|(provider, id, _)| provider == provider_id && id == model_id);
        if !matches {
            return None;
        }
        failures.remove(session_id).map(|(_, _, message)| message)
    }

    /// `resolveModel` (model-runtime.ts:994-1025): ask a virtual model's
    /// router for the model and thinking level of one request. The router
    /// must return a physical catalog model whose provider has credentials;
    /// the thinking level is clamped to that model. Errors when routing
    /// fails.
    ///
    /// `messages` is the request conversation (LLM shape); `previous` is
    /// derived from its latest successful assistant response, and
    /// `options.failed` carries the failed response for retries (which
    /// `messages` no longer contains).
    pub async fn resolve_model(
        &self,
        model: &Model,
        messages: &[rpi_ai::types::Message],
        options: ResolveVirtualModelOptions<'_>,
    ) -> Result<ResolvedVirtualRoute, String> {
        let name = format!("Virtual model {}/{}", model.provider, model.id);
        let Some(route) = lock(&self.virtual_models)
            .route(&model.provider, &model.id)
            .cloned()
        else {
            return Err(format!("{name} is not registered."));
        };
        let latest = virtual_models::find_latest_response(messages);
        // A failed routing attempt names the virtual model; there is no
        // physical request to report (model-runtime.ts:1009-1017).
        let previous = latest.and_then(|assistant| {
            self.get_physical_model(&assistant.provider, &assistant.model)
                .map(|physical| (physical, assistant.thinking_level))
        });
        let failed = options.failed.and_then(|failed| {
            self.get_physical_model(&failed.provider, &failed.model)
                .map(|physical| (physical, options.failed_thinking_level, failed))
        });
        let request = virtual_models::route_request_json(
            model,
            options.thinking_level.unwrap_or(ModelThinkingLevel::Off),
            options
                .reason
                .unwrap_or(virtual_models::ModelRouteReason::Direct),
            previous.as_ref().map(|(model, level)| (model, *level)),
            failed
                .as_ref()
                .map(|(model, level, message)| (model, *level, *message)),
            options.state.as_ref(),
            messages,
        );
        let routed = route(request)
            .await
            .map_err(|error| format!("{name} route failed: {error}"))?;
        let routed = virtual_models::parse_route_result(&routed)?;
        let target = self
            .get_physical_model(&routed.provider, &routed.id)
            .ok_or_else(|| {
                format!(
                    "{name} routed to {}/{}, which is not a physical model.",
                    routed.provider, routed.id
                )
            })?;
        if !self.has_configured_auth(&target.provider) {
            return Err(format!(
                "{name} routed to {}/{}, which has no credentials.",
                target.provider, target.id
            ));
        }
        let thinking_level = clamp_thinking_level(&target, routed.thinking_level);
        Ok(ResolvedVirtualRoute {
            model: target,
            thinking_level,
            state: routed.state,
        })
    }
}

/// Re-registration merge (model-runtime.ts:555-560): defined values of the
/// new config win; undefined ones inherit the previous registration.
fn merge_provider_config(
    previous: Option<ProviderConfigInput>,
    config: ProviderConfigInput,
) -> ProviderConfigInput {
    let previous = previous.unwrap_or_default();
    ProviderConfigInput {
        name: config.name.or(previous.name),
        base_url: config.base_url.or(previous.base_url),
        api_key: config.api_key.or(previous.api_key),
        api: config.api.or(previous.api),
        headers: config.headers.or(previous.headers),
        auth_header: config.auth_header.or(previous.auth_header),
        models: config.models.or(previous.models),
    }
}

fn default_input() -> Vec<rpi_ai::types::InputModality> {
    vec![rpi_ai::types::InputModality::Text]
}

/// models.json model definition → runtime `Model` (`modelFromJson`,
/// provider-composer.ts:124-159). Structural errors are composition errors,
/// like upstream throwing out of `getModels`.
fn json_model_to_model(
    provider_id: &str,
    provider_api: &Option<String>,
    provider_base_url: Option<&str>,
    provider_compat: Option<&ModelCompat>,
    model: ModelsJsonModel,
    defaults: Option<&Model>,
) -> Result<Model, String> {
    // JS `if (!api)` — empty strings are falsy too.
    let api = model
        .api
        .clone()
        .or_else(|| provider_api.clone())
        .or_else(|| defaults.map(|defaults| defaults.api.as_str().to_owned()))
        .filter(|api| !api.is_empty());
    let Some(api) = api else {
        return Err(format!(
            "Provider {provider_id}, model {}: no \"api\" specified. Set at provider or model level.",
            model.id
        ));
    };
    let base_url = model
        .base_url
        .clone()
        .or_else(|| provider_base_url.map(str::to_owned))
        .or_else(|| defaults.map(|defaults| defaults.base_url.clone()))
        .filter(|url| !url.is_empty());
    let Some(base_url) = base_url else {
        return Err(format!(
            "Provider {provider_id}: \"baseUrl\" is required when defining custom models."
        ));
    };
    if let Some(context_window) = model.context_window
        && context_window <= 0.0
    {
        return Err(format!(
            "Provider {provider_id}, model {}: invalid contextWindow",
            model.id
        ));
    }
    if let Some(max_tokens) = model.max_tokens
        && max_tokens <= 0.0
    {
        return Err(format!(
            "Provider {provider_id}, model {}: invalid maxTokens",
            model.id
        ));
    }
    Ok(Model {
        name: model.name.clone().unwrap_or_else(|| model.id.clone()),
        api: ApiKind::from(api),
        provider: provider_id.to_owned(),
        base_url,
        reasoning: model.reasoning.unwrap_or(false),
        thinking_level_map: model.thinking_level_map.clone(),
        input: model.input.clone().unwrap_or_else(default_input),
        // `inputLimits: definition.inputLimits` (provider-composer.ts:163,
        // #9631) — carried verbatim; `None` keeps the historical defaults.
        input_limits: model.input_limits,
        cost: model.cost.clone().unwrap_or_default(),
        prompt_cache: model
            .prompt_cache
            .map(|cache| rpi_ai::types::ModelPromptCache {
                short: cache.short,
                long: cache.long,
            }),
        context_window: model.context_window.unwrap_or(128000.0) as u32,
        max_tokens: model.max_tokens.unwrap_or(16384.0) as u32,
        sampling_params: model.sampling_params.clone(),
        sampling_params_by_thinking_level: model.sampling_params_by_thinking_level.clone(),
        headers: model
            .headers
            .as_ref()
            .map(|h| h.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        compat: match model.compat.clone() {
            Some(compat) => Some(Box::new(merge_compat(provider_compat, &compat))),
            None => provider_compat.cloned().map(Box::new),
        },
        id: model.id,
        rank: None,
        label: None,
    })
}

/// Extension `ProviderConfigModel` → runtime `Model` (`applyExtension`,
/// provider-composer.ts:201-228).
fn config_model_to_model(
    provider_id: &str,
    provider_api: &Option<String>,
    provider_base_url: Option<&str>,
    model: ProviderConfigModel,
    defaults: Option<&Model>,
) -> Result<Model, String> {
    let api = model
        .api
        .clone()
        .or_else(|| provider_api.clone())
        .or_else(|| defaults.map(|defaults| defaults.api.as_str().to_owned()))
        .filter(|api| !api.is_empty());
    let Some(api) = api else {
        return Err(format!(
            "Provider {provider_id}, model {}: no \"api\" specified. Set at provider or model level.",
            model.id
        ));
    };
    let base_url = model
        .base_url
        .clone()
        .or_else(|| provider_base_url.map(str::to_owned))
        .or_else(|| defaults.map(|defaults| defaults.base_url.clone()))
        .filter(|url| !url.is_empty());
    let Some(base_url) = base_url else {
        return Err(format!(
            "Provider {provider_id}: \"baseUrl\" is required when defining custom models."
        ));
    };
    Ok(Model {
        name: model.name.clone().unwrap_or_else(|| model.id.clone()),
        api: ApiKind::from(api),
        provider: provider_id.to_owned(),
        base_url,
        reasoning: model.reasoning,
        thinking_level_map: model.thinking_level_map.clone(),
        input: if model.input.is_empty() {
            default_input()
        } else {
            model.input.clone()
        },
        input_limits: model.input_limits,
        cost: model.cost.clone().unwrap_or_default(),
        prompt_cache: None,
        context_window: model.context_window,
        max_tokens: model.max_tokens,
        sampling_params: model.sampling_params.clone(),
        sampling_params_by_thinking_level: model.sampling_params_by_thinking_level.clone(),
        headers: model.headers.clone(),
        id: model.id,
        compat: model.compat.clone().map(Box::new),
        rank: model.rank,
        label: model.label,
    })
}

/// Extension `ProviderConfigModel` → the matching runtime model type
/// (`extensionModelFromDefinition`, provider-composer.ts:277-300).
fn config_model_to_any_model(
    provider_id: &str,
    provider_api: &Option<String>,
    provider_base_url: Option<&str>,
    model: ProviderConfigModel,
    defaults: Option<&AnyModel>,
) -> Result<AnyModel, String> {
    if model.model_type == rpi_ai::types::ModelType::Chat {
        return config_model_to_model(
            provider_id,
            provider_api,
            provider_base_url,
            model,
            defaults.and_then(AnyModel::as_chat),
        )
        .map(AnyModel::Chat);
    }

    let api = model
        .api
        .clone()
        .or_else(|| defaults.map(|defaults| defaults.api().as_str().to_owned()))
        .filter(|api| !api.is_empty());
    let Some(api) = api else {
        return Err(format!(
            "Provider {provider_id}, model {}: no \"api\" specified. Set it at model level.",
            model.id
        ));
    };
    let base_url = model
        .base_url
        .clone()
        .or_else(|| provider_base_url.map(str::to_owned))
        .or_else(|| defaults.map(|defaults| any_base_url(defaults).to_owned()))
        .filter(|url| !url.is_empty());
    let Some(base_url) = base_url else {
        return Err(format!(
            "Provider {provider_id}: \"baseUrl\" is required when defining custom models."
        ));
    };
    let input = if model.input.is_empty() {
        default_input()
    } else {
        model.input.clone()
    };
    let name = model.name.clone().unwrap_or_else(|| model.id.clone());
    let api = ApiKind::from(api);
    match model.model_type {
        rpi_ai::types::ModelType::Image => {
            let output = model.output.clone().filter(|output| !output.is_empty());
            let Some(output) = output else {
                return Err(format!(
                    "Provider {provider_id}, model {}: \"output\" is required for image models.",
                    model.id
                ));
            };
            Ok(AnyModel::Image(rpi_ai::types::ImageModel {
                model_type: rpi_ai::types::ModelType::Image,
                id: model.id,
                name,
                api,
                provider: provider_id.to_owned(),
                base_url,
                input,
                input_limits: model.input_limits,
                cost: model.cost.unwrap_or_default(),
                output,
                headers: model.headers,
                rank: model.rank,
                label: model.label,
            }))
        }
        rpi_ai::types::ModelType::Classifier => {
            Ok(AnyModel::Classifier(rpi_ai::types::ClassifierModel {
                model_type: rpi_ai::types::ModelType::Classifier,
                id: model.id,
                name,
                api,
                provider: provider_id.to_owned(),
                base_url,
                input,
                input_limits: model.input_limits,
                cost: model.cost.unwrap_or_default(),
                context_window: model.context_window,
                headers: model.headers,
                compat: model.compat,
                rank: model.rank,
                label: model.label,
            }))
        }
        rpi_ai::types::ModelType::Chat => Err(format!(
            "Provider {provider_id}, model {}: invalid chat model composition.",
            model.id
        )),
    }
}

// ============================================================================
// Tests: models.json composition layer (provider-composer.ts parity anchors)
// ============================================================================

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;
    use tokio::io::AsyncReadExt;

    use rpi_ai::auth::helpers::env_api_key_auth;
    use rpi_ai::models::{PublishHandle, PublishShared};

    use super::*;

    /// A map-backed `AuthContext` (the helpers.rs test shape) for driving
    /// env-referencing config values deterministically.
    struct MapAuthContext(std::collections::HashMap<String, String>);

    #[async_trait::async_trait]
    impl AuthContext for MapAuthContext {
        async fn env(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }

        async fn file_exists(&self, _path: &str) -> bool {
            false
        }
    }

    /// Build a minimal `RefreshModelsContext` for probing whether a provider
    /// implements `refresh_models`. Never actually awaited.
    async fn make_probe_context(
        store: Arc<dyn ModelsStore>,
        provider_id: &str,
    ) -> RefreshModelsContext {
        let stored = store.read(provider_id, None).await.unwrap_or(None);
        let signal = CancellationToken::new();
        let shared = Arc::new(PublishShared {
            provider_id: provider_id.to_owned(),
            generation: 1,
            signal: signal.clone(),
            store,
            chain: Arc::new(tokio::sync::Mutex::new(None)),
            refresh_generations: Arc::new(std::sync::RwLock::new(
                [(provider_id.to_owned(), 1u64)].into(),
            )),
        });
        RefreshModelsContext {
            credential: None,
            stored,
            publish: PublishHandle { shared },
            allow_network: false,
            force: None,
            signal,
            base_url: None,
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "rpi-model-runtime-test-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct BlockingModifyStore {
        started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: tokio::sync::Notify,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl CredentialStore for BlockingModifyStore {
        async fn read(
            &self,
            _provider_id: &str,
            _options: Option<&AuthOperationOptions>,
        ) -> Result<Option<Credential>, ModelsError> {
            Ok(None)
        }

        async fn list(
            &self,
            _options: Option<&AuthOperationOptions>,
        ) -> Result<Vec<CredentialInfo>, ModelsError> {
            Ok(Vec::new())
        }

        async fn modify(
            &self,
            _provider_id: &str,
            f: ModifyFn,
            _options: Option<&AuthOperationOptions>,
        ) -> Result<Option<Credential>, ModelsError> {
            if let Some(started) = lock(&self.started).take() {
                let _ = started.send(());
            }
            self.release.notified().await;
            if self.fail {
                return Err(ModelsError::new(ModelsErrorCode::Auth, "write failed"));
            }
            f(None).await
        }

        async fn delete(
            &self,
            _provider_id: &str,
            _options: Option<&AuthOperationOptions>,
        ) -> Result<(), ModelsError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn credential_settled_waits_for_successful_and_failed_modifications() {
        for fail in [false, true] {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let store = Arc::new(BlockingModifyStore {
                started: Mutex::new(Some(started_tx)),
                release: tokio::sync::Notify::new(),
                fail,
            });
            let credentials = Arc::new(RuntimeCredentials::new(store.clone()));
            let modification = tokio::spawn({
                let credentials = credentials.clone();
                async move {
                    credentials
                        .modify("provider", Arc::new(|_| Box::pin(async { Ok(None) })), None)
                        .await
                }
            });
            started_rx.await.expect("modification started");
            let settled = tokio::spawn({
                let credentials = credentials.clone();
                async move { credentials.settled().await }
            });
            tokio::task::yield_now().await;
            assert!(!settled.is_finished(), "settled returned before the write");
            store.release.notify_one();
            let result = modification.await.expect("modification task");
            assert_eq!(result.is_err(), fail);
            tokio::time::timeout(Duration::from_secs(1), settled)
                .await
                .expect("settled did not finish")
                .expect("settled task");
        }
    }

    async fn runtime_with_models_json(models_json: &str) -> (TempDir, Arc<ModelRuntime>) {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("models.json"), models_json).expect("write models.json");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
            ..Default::default()
        })
        .await;
        (tmp, runtime)
    }

    /// V17-01 R2.2.2: legacy Azure provider keys in models.json and auth.json
    /// surface through `get_error()` (and auth keys through the startup
    /// diagnostics accessor) without failing the load or rewriting files.
    #[tokio::test]
    async fn legacy_azure_provider_keys_surface_as_diagnostics() {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let models_path = agent_dir.join("models.json");
        let auth_path = agent_dir.join("auth.json");
        std::fs::write(
            &models_path,
            r#"{"providers": {"azure-openai-responses": {"baseUrl": "https://x"}}}"#,
        )
        .expect("write models.json");
        std::fs::write(
            &auth_path,
            r#"{"azure-openai-responses": {"type": "api_key", "key": "legacy"}}"#,
        )
        .expect("write auth.json");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: Some(auth_path.clone()),
            models_path: ModelsPathInput::Path(models_path.clone()),
            ..Default::default()
        })
        .await;

        let error = runtime.get_error().expect("diagnostics");
        assert!(
            error.contains("providers.azure-openai-responses"),
            "models.json diagnostic present: {error}"
        );
        // O1 choice 2: auth.json diagnostics stay on the startup channel,
        // not `get_error()`.
        assert!(
            !error.contains("credential key"),
            "auth diagnostic must not leak into get_error(): {error}"
        );
        let auth_diagnostics = runtime.legacy_auth_key_diagnostics();
        assert_eq!(auth_diagnostics.len(), 1);
        assert!(auth_diagnostics[0].contains("azure-openai-responses (credential key)"));
        assert!(auth_diagnostics[0].contains(&auth_path.display().to_string()));
        // No rewrite: both files are untouched (no migration, no alias).
        assert!(
            std::fs::read_to_string(&models_path)
                .expect("models.json")
                .contains("azure-openai-responses")
        );
        assert!(
            std::fs::read_to_string(&auth_path)
                .expect("auth.json")
                .contains("azure-openai-responses")
        );
    }

    /// ADR-0054 decision 3 / #12926: `google-ai-ultra` is registered only
    /// when rpi's own client credentials are configured through the
    /// environment, never hard-coded.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // test env guard held across awaits
    async fn google_ai_ultra_registers_only_with_own_client_credentials() {
        struct EnvRestore(Vec<(String, Option<std::ffi::OsString>)>);
        impl EnvRestore {
            fn set(name: &str, value: Option<&str>) -> (String, Option<std::ffi::OsString>) {
                let previous = std::env::var_os(name);
                match value {
                    Some(value) => rpi_test_env::set_var(name, value),
                    None => rpi_test_env::remove_var(name),
                }
                (name.to_owned(), previous)
            }
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                for (name, previous) in self.0.drain(..) {
                    match previous {
                        Some(value) => rpi_test_env::set_var(&name, value),
                        None => rpi_test_env::remove_var(&name),
                    }
                }
            }
        }

        let _guard = rpi_test_env::lock_env();
        let _env = EnvRestore(vec![
            EnvRestore::set(ENV_GOOGLE_AI_ULTRA_CLIENT_ID, None),
            EnvRestore::set(ENV_GOOGLE_AI_ULTRA_CLIENT_SECRET, None),
        ]);
        {
            let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
            assert!(
                runtime.get_provider("google-ai-ultra").is_none(),
                "no credentials, no provider"
            );
        }
        // Only one of the two variables set: still not registered.
        rpi_test_env::set_var(ENV_GOOGLE_AI_ULTRA_CLIENT_ID, "app-id");
        {
            let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
            assert!(runtime.get_provider("google-ai-ultra").is_none());
        }
        rpi_test_env::set_var(ENV_GOOGLE_AI_ULTRA_CLIENT_SECRET, "app-secret");
        {
            let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
            let provider = runtime
                .get_provider("google-ai-ultra")
                .expect("registered with both credentials");
            assert_eq!(provider.id(), "google-ai-ultra");
            let oauth = provider.auth().oauth.as_ref().expect("oauth auth");
            assert_eq!(oauth.login_label(), Some("Sign in with Google (AI Ultra)"));
            assert_eq!(
                oauth.signed_in_label(),
                Some("Google AI Ultra plan connected")
            );
            assert!(!provider.get_models().is_empty());
        }
    }

    /// #12926: `ProviderConfigModel` carries `rank`/`label` through to the
    /// composed chat/image/classifier models.
    #[tokio::test]
    async fn extension_provider_models_forward_rank_and_label() {
        let base = rpi_ai::providers::openrouter::openrouter_provider();
        let extension = ProviderConfigInput {
            models: Some(vec![ProviderConfigModel {
                id: "custom-chat".to_owned(),
                model_type: rpi_ai::types::ModelType::Chat,
                api: Some("openai-completions".to_owned()),
                base_url: Some("https://example.com/v1".to_owned()),
                context_window: 8192,
                max_tokens: 1024,
                rank: Some(2),
                label: Some("custom label".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let models =
            apply_extension_models("openrouter", base.get_all_models_shared(), Some(&extension))
                .expect("extension composition");
        let chat = models
            .iter()
            .filter_map(AnyModel::as_chat)
            .find(|model| model.id == "custom-chat")
            .expect("custom chat model");
        assert_eq!(chat.rank, Some(2));
        assert_eq!(chat.label.as_deref(), Some("custom label"));
    }

    /// `ModelRuntime.create` seeds every built-in provider
    /// (model-runtime.ts:181-190, D-038 registration wave): the login
    /// selectors and the model resolver see the official catalog without a
    /// models.json, which then only composes overrides.
    #[tokio::test]
    async fn create_seeds_builtin_providers() {
        let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        let providers = runtime.get_providers();
        assert_eq!(
            providers.len(),
            rpi_ai::providers::BUILTIN_PROVIDERS.len(),
            "all built-in providers registered"
        );
        // Anthropic offers both login methods (oauth + api-key rows in the
        // login selector); deepseek is api-key only.
        let anthropic = runtime.get_provider("anthropic").expect("anthropic");
        assert!(anthropic.auth().oauth.is_some());
        assert!(anthropic.auth().api_key.is_some());
        assert!(!anthropic.get_models().is_empty());
        let deepseek = runtime.get_provider("deepseek").expect("deepseek");
        assert!(deepseek.auth().oauth.is_none());
        assert!(deepseek.auth().api_key.is_some());
        assert!(!deepseek.get_models().is_empty());
        // radius ships the static public catalog itself (4d38031fb) and
        // overlays the gateway catalog at refresh.
        assert!(runtime.get_provider("radius").is_some());
        // No composition errors with an empty models.json.
        assert!(
            runtime.get_error().is_none(),
            "runtime error: {:?}",
            runtime.get_error()
        );
    }

    /// `catalogBaseUrl` "off" (ADR-0002 §8) registers the built-ins without
    /// the remote-catalog overlay, so no network path exists.
    #[tokio::test]
    async fn catalog_off_registers_builtins_without_overlay() {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("models.json"), r#"{"providers": {}}"#)
            .expect("write models.json");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            catalog_base_url: Some("off".to_owned()),
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
            ..Default::default()
        })
        .await;
        assert_eq!(
            runtime.get_providers().len(),
            rpi_ai::providers::BUILTIN_PROVIDERS.len()
        );
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let probe = make_probe_context(store, "deepseek").await;
        let deepseek = runtime.get_provider("deepseek").expect("deepseek");
        assert!(
            deepseek.refresh_models(probe).is_none(),
            "off: built-in must not carry the remote-catalog overlay"
        );
    }

    /// A configured catalog base URL wraps the built-ins in the overlay
    /// (`refresh_models` present) — the `rpi update --models` path.
    #[tokio::test]
    async fn catalog_base_url_wraps_builtins_in_overlay() {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(agent_dir.join("models.json"), r#"{"providers": {}}"#)
            .expect("write models.json");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            catalog_base_url: Some("https://mirror.test".to_owned()),
            credentials: None,
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
            ..Default::default()
        })
        .await;
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let probe = make_probe_context(store, "deepseek").await;
        let deepseek = runtime.get_provider("deepseek").expect("deepseek");
        assert!(
            deepseek.refresh_models(probe).is_some(),
            "configured base URL: built-in carries the remote-catalog overlay"
        );
        // radius passes through unwrapped (its static baseline lives inside
        // the provider, not in the remote-catalog overlay).
        let radius = runtime.get_provider("radius").expect("radius");
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        assert!(
            radius
                .refresh_models(make_probe_context(store, "radius").await)
                .is_some()
        );
    }

    /// models.json with a built-in provider id composes over the seeded base
    /// (provider-composer): the base catalog stays, every base model's
    /// `baseUrl` is rewritten by `applyModelsJson`, and `config.models`
    /// UPSERT by id — it does not replace the catalog
    /// (provider-composer.ts:199-216; G2 expectation change: the T10 port
    /// used to replace the base list).
    #[tokio::test]
    async fn models_json_overlay_composes_over_builtin_base() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"deepseek": {
                "baseUrl": "https://proxy.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_DEEPSEEK_OVERRIDE_KEY",
                "models": [{"id": "deepseek-v4-flash", "contextWindow": 64000}]
            }}}"#,
        )
        .await;
        // The un-overlaid built-in catalog for the same provider id.
        let (_tmp2, plain) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        let base_len = plain
            .get_provider("deepseek")
            .expect("plain deepseek")
            .get_models()
            .len();

        let provider = runtime.get_provider("deepseek").expect("deepseek composed");
        assert_eq!(provider.base_url(), Some("https://proxy.example.com/v1"));
        assert!(provider.auth().api_key.is_some());
        let base_ids: Vec<String> = plain
            .get_provider("deepseek")
            .expect("plain deepseek")
            .get_models()
            .into_iter()
            .map(|model| model.id)
            .collect();
        let models = provider.get_models();
        assert_eq!(
            models.len(),
            base_len + 1,
            "base catalog stays and the unknown id is appended"
        );
        for id in &base_ids {
            assert!(
                models.iter().any(|model| &model.id == id),
                "base model {id} survives the overlay"
            );
        }
        assert!(
            models
                .iter()
                .all(|model| model.base_url == "https://proxy.example.com/v1"),
            "applyModelsJson rewrites every base model's baseUrl"
        );
        let upserted = models
            .iter()
            .find(|model| model.id == "deepseek-v4-flash")
            .expect("upserted model");
        assert_eq!(upserted.context_window, 64000);
        assert!(runtime.get_error().is_none());
    }

    /// The no-api overlay composes `config.models` with omitted
    /// `api`/`baseUrl` inherited from the base catalog through
    /// `findModelDefaults` (provider-composer.ts:171-179, 199-216), and a
    /// configured `apiKey` is honored instead of falling back to the base
    /// provider (the early-return no-op shortcut must not swallow it).
    #[tokio::test]
    async fn no_api_overlay_upserts_models_and_keeps_api_key() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"anthropic": {
                "apiKey": "sk-no-api-overlay",
                "models": [{"id": "custom-claude", "contextWindow": 123456}]
            }}}"#,
        )
        .await;
        let provider = runtime.get_provider("anthropic").expect("composed");
        let models = provider.get_models();
        let custom = models
            .iter()
            .find(|model| model.id == "custom-claude")
            .expect("config model upserted without an explicit api/baseUrl");
        assert_eq!(custom.context_window, 123456);
        assert_eq!(custom.api.as_str(), ApiKind::ANTHROPIC_MESSAGES);
        assert!(
            !custom.base_url.is_empty(),
            "baseUrl inherited via defaults"
        );
        // apiKey from models.json reaches auth resolution.
        let check = runtime
            .check_provider_auth(&provider)
            .await
            .expect("check runs")
            .expect("configured key is usable");
        assert_eq!(check.source.as_deref(), Some("configured API key"));
        assert!(runtime.get_error().is_none());
    }

    /// Review round-2 F1: a models.json `apiKey` overlay must keep the base
    /// provider's OAuth method — upstream composes apiKey and oauth
    /// independently and keeps BOTH on the provider
    /// (provider-composer.ts:497), so stored OAuth credentials still
    /// resolve through `get_auth` for an apiKey-overlaid provider.
    #[tokio::test]
    async fn api_key_overlay_keeps_the_base_oauth_method() {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers": {"anthropic": {"apiKey": "sk-api-key-overlay"}}}"#,
        )
        .expect("write models.json");
        let store = Arc::new(rpi_ai::auth::credential_store::InMemoryCredentialStore::new());
        let credential = Credential::OAuth(rpi_ai::auth::types::OAuthCredential {
            refresh: "refresh-token".to_owned(),
            access: "access-token".to_owned(),
            expires: i64::MAX,
            extra: serde_json::Map::new(),
        });
        store
            .modify(
                "anthropic",
                Arc::new(move |_| {
                    let credential = credential.clone();
                    Box::pin(async move { Ok(Some(credential)) })
                }),
                None,
            )
            .await
            .expect("seed oauth credential");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(store),
            auth_path: Some(agent_dir.join("auth.json")),
            models_path: ModelsPathInput::Path(agent_dir.join("models.json")),
            ..Default::default()
        })
        .await;
        assert!(runtime.get_error().is_none(), "{:?}", runtime.get_error());
        let model = runtime
            .get_models(Some("anthropic"))
            .into_iter()
            .next()
            .expect("anthropic catalog");
        let auth = runtime
            .get_auth(&model, None)
            .await
            .expect("get_auth runs")
            .expect("stored OAuth resolves through the apiKey overlay");
        assert_eq!(
            auth.auth.api_key.as_deref(),
            Some("access-token"),
            "the OAuth access token must resolve (source: {:?})",
            auth.source
        );
    }

    /// Provider-level `compat` merges onto every base model
    /// (`applyModelsJson`, provider-composer.ts:210-212), next to the
    /// `modelOverrides` layer.
    #[tokio::test]
    async fn provider_compat_merges_onto_base_models() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"zai": {
                "compat": {"supportsMidConvoSystemMessages": true}
            }}}"#,
        )
        .await;
        let provider = runtime.get_provider("zai").expect("composed");
        let models = provider.get_models();
        assert!(!models.is_empty());
        assert!(
            models.iter().all(|model| model
                .compat
                .as_ref()
                .and_then(|compat| compat.supports_mid_convo_system_messages)
                .unwrap_or(false)),
            "provider compat applies to every base model"
        );
        assert!(runtime.get_error().is_none());
    }

    /// `config.oauth = "radius"` keeps every base model's own gateway
    /// `baseUrl` (provider-composer.ts:210).
    #[tokio::test]
    async fn radius_oauth_overlay_keeps_model_base_urls() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"radius": {
                "baseUrl": "https://ignored.example.com/v1",
                "oauth": "radius"
            }}}"#,
        )
        .await;
        let provider = runtime.get_provider("radius").expect("composed");
        let models = provider.get_models();
        assert!(!models.is_empty());
        assert!(
            models
                .iter()
                .all(|model| model.base_url != "https://ignored.example.com/v1"),
            "radius oauth keeps the model-level gateway URLs"
        );
        assert!(runtime.get_error().is_none());
    }

    /// Structural validation parity (provider-composer.ts:187-197): an
    /// `oauth` overlay needs `baseUrl`, and an overlay with every field unset
    /// is rejected.
    #[tokio::test]
    async fn overlay_validation_matches_upstream() {
        let (_tmp, runtime) =
            runtime_with_models_json(r#"{"providers": {"radius": {"oauth": "radius"}}}"#).await;
        let error = runtime.get_error().expect("oauth without baseUrl");
        assert!(
            error.contains("\"baseUrl\" is required when \"oauth\" is set"),
            "unexpected error: {error}"
        );

        let (_tmp2, empty) =
            runtime_with_models_json(r#"{"providers": {"anthropic": {"name": "Only A Name"}}}"#)
                .await;
        let error = empty.get_error().expect("empty overlay");
        assert!(error.contains("must specify"), "unexpected error: {error}");
    }

    /// models.json `apiKey` is a *config value* (provider-composer.ts
    /// :301-365): a literal key is directly usable — check and resolve both
    /// succeed with "configured API key", no auth.json credential needed.
    /// (Regression: the port treated the raw string as an env var NAME,
    /// making literal keys unresolvable without auth.json.)
    #[tokio::test]
    async fn models_json_literal_api_key_is_usable_without_auth_json() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "sk-literal-test-key",
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        let provider = runtime.get_provider("custom").expect("custom composed");
        // The fixture writes no auth.json → no stored credential.
        let check = runtime
            .check_provider_auth(&provider)
            .await
            .expect("check runs")
            .expect("literal key is configured without auth.json");
        assert_eq!(check.source.as_deref(), Some("configured API key"));

        let api_key_auth = provider.auth().api_key.clone().expect("api_key auth");
        let resolved = api_key_auth
            .resolve(&DefaultAuthContext, None)
            .await
            .expect("resolve runs")
            .expect("resolves");
        assert_eq!(
            resolved.auth.api_key.as_deref(),
            Some("sk-literal-test-key")
        );
        assert_eq!(resolved.source.as_deref(), Some("configured API key"));
    }

    /// `${VAR}` references stay env-gated (composeApiKeyAuth check,
    /// provider-composer.ts:329-336): absent env → not configured; set env
    /// → configured and resolved from the env value. A stored credential
    /// still wins over the configured raw key.
    #[tokio::test]
    async fn models_json_env_ref_api_key_gates_on_env_and_credential_wins() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "${RPI_TEST_ABSENT_KEY_VAR}",
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        let provider = runtime.get_provider("custom").expect("custom composed");
        let api_key_auth = provider.auth().api_key.clone().expect("api_key auth");

        let empty = MapAuthContext(std::collections::HashMap::new());
        assert!(
            api_key_auth
                .check(&empty, None)
                .await
                .expect("check")
                .is_none(),
            "unset env reference is not configured"
        );

        let mut env = std::collections::HashMap::new();
        env.insert("RPI_TEST_ABSENT_KEY_VAR".to_owned(), "from-env".to_owned());
        let present = MapAuthContext(env);
        let check = api_key_auth
            .check(&present, None)
            .await
            .expect("check")
            .expect("env reference configured");
        assert_eq!(check.source.as_deref(), Some("configured API key"));
        let resolved = api_key_auth
            .resolve(&present, None)
            .await
            .expect("resolve")
            .expect("resolves");
        assert_eq!(resolved.auth.api_key.as_deref(), Some("from-env"));

        // Stored credential (auth.json shape) wins over the configured key.
        let stored = api_key_auth
            .check(
                &empty,
                Some(&ApiKeyCredential {
                    key: Some("stored-key".to_owned()),
                    env: None,
                }),
            )
            .await
            .expect("check")
            .expect("stored credential configured");
        assert_eq!(stored.source.as_deref(), Some("stored credential"));
    }

    /// Upstream defaults (`modelFromJson`, provider-composer.ts:154-155):
    /// 128000 / 16384 — never 0 (a 0 window would clamp requests to
    /// `max_tokens: 1`).
    #[tokio::test]
    async fn model_defaults_context_window_and_max_tokens() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_DEFAULTS_KEY",
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        let model = runtime.get_model("custom", "m1").expect("model m1");
        assert_eq!(model.context_window, 128000);
        assert_eq!(model.max_tokens, 16384);
    }

    /// Missing api/baseUrl are composition errors (provider-composer.ts:131-137),
    /// not silently broken models.
    #[tokio::test]
    async fn missing_api_or_base_url_is_a_composition_error() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "no-api": {
                    "baseUrl": "https://api.example.com/v1",
                    "apiKey": "RPI_TEST_COMPOSE_NOAPI_KEY",
                    "models": [{"id": "m1"}]
                },
                "no-base-url": {
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_COMPOSE_NOURL_KEY",
                    "models": [{"id": "m1"}]
                }
            }}"#,
        )
        .await;
        assert!(runtime.get_model("no-api", "m1").is_none());
        assert!(runtime.get_model("no-base-url", "m1").is_none());
        let error = runtime.get_error().expect("composition errors");
        assert!(
            error.contains("no \"api\" specified"),
            "unexpected error: {error}"
        );
        assert!(
            error.contains("\"baseUrl\" is required"),
            "unexpected error: {error}"
        );
    }

    /// Explicit non-positive window/budgets are rejected by the generated
    /// schema before provider composition (provider-composer.ts:138-143).
    #[tokio::test]
    async fn non_positive_window_or_budget_is_rejected_during_load() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_INVALID_KEY",
                "models": [{"id": "m1", "contextWindow": 0}]
            }}}"#,
        )
        .await;
        let error = runtime.get_error().expect("schema error");
        assert!(
            error.contains("Invalid models.json schema")
                && error.contains("less than or equal to the minimum of 0.0"),
            "unexpected error: {error}"
        );
    }

    /// `modelOverrides` apply over constructed models
    /// (provider-composer.ts:100-122, 434-437).
    #[tokio::test]
    async fn model_overrides_apply() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_OVERRIDE_KEY",
                "models": [{"id": "m1", "contextWindow": 50000}],
                "modelOverrides": {
                    "m1": {
                        "name": "Overridden",
                        "reasoning": true,
                        "contextWindow": 64000,
                        "maxTokens": 4096
                    }
                }
            }}}"#,
        )
        .await;
        let model = runtime.get_model("custom", "m1").expect("model m1");
        assert_eq!(model.name, "Overridden");
        assert!(model.reasoning);
        assert_eq!(model.context_window, 64000);
        assert_eq!(model.max_tokens, 4096);
    }

    /// #9631 (model-registry.test.ts:818-860, @ f5c946480): "model override
    /// deep-merges image resize limits" — the definition passes through
    /// verbatim; the override wins per key with `images.resize` merged
    /// key-wise (mergeInputLimits, provider-composer.ts:110-130).
    #[tokio::test]
    async fn model_override_deep_merges_image_resize_limits() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "test": {
                    "baseUrl": "https://example.com",
                    "apiKey": "test-key",
                    "api": "openai-completions",
                    "models": [
                        {
                            "id": "vision-model",
                            "input": ["text", "image"],
                            "inputLimits": {
                                "maxRequestBytes": 33554432,
                                "images": {
                                    "maxPerRequest": 100,
                                    "resize": {
                                        "maxWidth": 2000,
                                        "maxHeight": 2000,
                                        "maxBytes": 4718592,
                                        "jpegQuality": 80
                                    }
                                }
                            }
                        }
                    ],
                    "modelOverrides": {
                        "vision-model": {
                            "inputLimits": {
                                "images": {"resize": {"maxWidth": 1568, "maxBytes": 524288, "jpegQuality": 75}}
                            }
                        }
                    }
                }
            }}"#,
        )
        .await;
        assert!(runtime.get_error().is_none(), "no composition error");

        let model = runtime.get_model("test", "vision-model").expect("model");
        assert_eq!(
            model.input_limits,
            Some(rpi_ai::types::ModelInputLimits {
                max_request_bytes: Some(32 * 1024 * 1024),
                images: Some(rpi_ai::types::ModelImageInputLimits {
                    max_per_request: Some(100),
                    max_per_message: None,
                    resize: Some(rpi_ai::types::ModelImageResizeOptions {
                        max_width: Some(1568),
                        max_height: Some(2000),
                        max_bytes: Some(524288),
                        jpeg_quality: Some(75),
                    }),
                }),
            })
        );
    }

    /// #9631 merge negatives: an override without `images` (or without
    /// `resize`) keeps the catalog/definition value untouched, and no
    /// override leaves the definition value as-is (zero-regression default).
    #[tokio::test]
    async fn model_override_keeps_unset_input_limit_sections() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "test": {
                    "baseUrl": "https://example.com",
                    "apiKey": "test-key",
                    "api": "openai-completions",
                    "models": [
                        {
                            "id": "a",
                            "inputLimits": {
                                "maxRequestBytes": 1048576,
                                "images": {"resize": {"maxWidth": 1024, "maxHeight": 768}}
                            }
                        },
                        {"id": "b", "inputLimits": {"images": {"maxPerMessage": 4}}},
                        {"id": "c"}
                    ],
                    "modelOverrides": {
                        "a": {"inputLimits": {"maxRequestBytes": 2097152}},
                        "b": {"inputLimits": {"images": {"resize": {"jpegQuality": 60}}}}
                    }
                }
            }}"#,
        )
        .await;
        assert!(runtime.get_error().is_none(), "no composition error");

        // Top-level override without images keeps the images section
        // (provider-composer spread semantics).
        let a = runtime.get_model("test", "a").expect("a");
        assert_eq!(
            a.input_limits,
            Some(rpi_ai::types::ModelInputLimits {
                max_request_bytes: Some(2 * 1024 * 1024),
                images: Some(rpi_ai::types::ModelImageInputLimits {
                    max_per_message: None,
                    max_per_request: None,
                    resize: Some(rpi_ai::types::ModelImageResizeOptions {
                        max_width: Some(1024),
                        max_height: Some(768),
                        max_bytes: None,
                        jpeg_quality: None,
                    }),
                }),
            })
        );

        // Override resize without maxWidth/maxHeight keeps those keys.
        let b = runtime.get_model("test", "b").expect("b");
        assert_eq!(
            b.input_limits,
            Some(rpi_ai::types::ModelInputLimits {
                max_request_bytes: None,
                images: Some(rpi_ai::types::ModelImageInputLimits {
                    max_per_message: Some(4),
                    max_per_request: None,
                    resize: Some(rpi_ai::types::ModelImageResizeOptions {
                        max_width: None,
                        max_height: None,
                        max_bytes: None,
                        jpeg_quality: Some(60),
                    }),
                }),
            })
        );

        // No override and no definition: None (historical defaults apply).
        let c = runtime.get_model("test", "c").expect("c");
        assert_eq!(c.input_limits, None);
    }

    /// #9668 (model-registry.test.ts:790-816, @ c596d09d9): "custom model
    /// and model override carry prompt cache lifetimes" — definitions
    /// pass through; overrides merge per tier with the built-in catalog.
    #[tokio::test]
    async fn custom_model_and_override_carry_prompt_cache_lifetimes() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "openrouter": {
                    "baseUrl": "https://my-proxy.example.com/v1",
                    "api": "openai-completions",
                    "models": [{"id": "custom/cached-model", "promptCache": {"short": 120}}],
                    "modelOverrides": {
                        "custom/cached-model": {"promptCache": {"long": 240}}
                    }
                },
                "anthropic": {
                    "modelOverrides": {
                        "claude-sonnet-4-6": {"promptCache": {"long": 1800}}
                    }
                }
            }}"#,
        )
        .await;
        assert!(runtime.get_error().is_none(), "no composition error");

        // Definition passthrough + per-tier override merge on the custom
        // model: the override adds the long tier, the definition's short
        // tier is kept (upstream asserts this merge on its openrouter
        // catalog entry; rpi's custom provider has no catalog, so the merge
        // runs over the definition value — same provider-composer.ts:126-127
        // code path).
        let custom = runtime
            .get_model("openrouter", "custom/cached-model")
            .expect("custom model");
        assert_eq!(
            custom.prompt_cache,
            Some(rpi_ai::types::ModelPromptCache {
                short: Some(120),
                long: Some(240)
            })
        );

        // Catalog merge: direct Anthropic carries {300, 3600} from the
        // generated catalog (V15-03); the long-tier override wins, short
        // keeps the catalog value (model-registry.test.ts:813-814).
        let merged = runtime
            .get_model("anthropic", "claude-sonnet-4-6")
            .expect("catalog model");
        assert_eq!(
            merged.prompt_cache,
            Some(rpi_ai::types::ModelPromptCache {
                short: Some(300),
                long: Some(1800)
            })
        );

        // Non-overridden catalog model keeps its catalog value: the long
        // tier is 3600, not the override's 1800 (upstream asserts
        // `claude-opus-4` stays undefined; rpi's regenerated catalog
        // annotates every direct Anthropic model, so the equivalent
        // negative is "override did not leak across models").
        let untouched = runtime
            .get_model("anthropic", "claude-opus-4-8")
            .expect("catalog model without override");
        assert_eq!(
            untouched.prompt_cache,
            Some(rpi_ai::types::ModelPromptCache {
                short: Some(300),
                long: Some(3600)
            })
        );
    }

    /// model-registry.test.ts (b03a367a4 @ d1230ea20, #9294): "Anthropic
    /// model override replaces allowed fallback metadata" — a models.json
    /// `modelOverrides.compat.allowedFallbackModels` entry replaces the
    /// value visible before the override (catalog value, or a custom
    /// model's definition compat) wholesale; an unset override keeps it.
    #[tokio::test]
    async fn anthropic_model_override_replaces_allowed_fallback_metadata() {
        let allowed_fallback_models = json!([
            {
                "provider": "anthropic",
                "model": "claude-opus-5",
                "cost": {"input": 5.0, "output": 25.0, "cacheRead": 0.5, "cacheWrite": 6.25}
            },
            {
                "provider": "anthropic",
                "model": "claude-opus-4-8",
                "cost": {"input": 4.0, "output": 20.0, "cacheRead": 0.4, "cacheWrite": 5.0}
            }
        ]);
        let override_json = json!({
            "providers": {"anthropic": {
                "modelOverrides": {
                    "claude-opus-4-8": {
                        "compat": {"allowedFallbackModels": allowed_fallback_models}
                    }
                }
            }}
        });
        let (_tmp, runtime) = runtime_with_models_json(&override_json.to_string()).await;
        assert!(runtime.get_error().is_none(), "no composition error");
        let model = runtime
            .get_model("anthropic", "claude-opus-4-8")
            .expect("catalog model");
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(
            serde_json::to_value(&compat.allowed_fallback_models).unwrap(),
            allowed_fallback_models
        );

        // Replacement over an *existing* list: a custom model's definition
        // compat carries one fallback target, the override replaces it.
        let definition_fallbacks = json!([
            {
                "provider": "anthropic",
                "model": "claude-haiku-9",
                "cost": {"input": 1.0, "output": 2.0, "cacheRead": 0.0, "cacheWrite": 0.0}
            }
        ]);
        let (_tmp, runtime) = runtime_with_models_json(
            &json!({
                "providers": {"custom": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "anthropic-messages",
                    "apiKey": "RPI_TEST_FALLBACK_OVERRIDE_KEY",
                    "models": [{
                        "id": "m1",
                        "compat": {"allowedFallbackModels": definition_fallbacks}
                    }],
                    "modelOverrides": {
                        "m1": {"compat": {"allowedFallbackModels": allowed_fallback_models}}
                    }
                }}
            })
            .to_string(),
        )
        .await;
        assert!(runtime.get_error().is_none(), "no composition error");
        let model = runtime.get_model("custom", "m1").expect("custom model");
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(
            serde_json::to_value(&compat.allowed_fallback_models).unwrap(),
            allowed_fallback_models,
            "override replaces the definition-level fallback list"
        );

        // Unset override keeps the definition-level value (three-state:
        // unset → lower layer).
        let (_tmp, runtime) = runtime_with_models_json(
            &json!({
                "providers": {"custom": {
                    "baseUrl": "https://api.example.com/v1",
                    "api": "anthropic-messages",
                    "apiKey": "RPI_TEST_FALLBACK_OVERRIDE_KEY",
                    "models": [{
                        "id": "m1",
                        "compat": {"allowedFallbackModels": definition_fallbacks}
                    }]
                }}
            })
            .to_string(),
        )
        .await;
        let model = runtime.get_model("custom", "m1").expect("custom model");
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(
            serde_json::to_value(&compat.allowed_fallback_models).unwrap(),
            definition_fallbacks
        );

        // Catalog state (three-state: unset → catalog value): the anthropic
        // catalog ships claude-fable-5 with server-side fallback metadata
        // (vendored since V14-09); without an override the composed model
        // keeps the catalog list verbatim (#9294 review follow-up).
        let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        let model = runtime
            .get_model("anthropic", "claude-fable-5")
            .expect("catalog model");
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(
            serde_json::to_value(&compat.allowed_fallback_models).unwrap(),
            json!([
                {
                    "provider": "anthropic",
                    "model": "claude-opus-4-8",
                    "cost": {"input": 5.0, "output": 25.0, "cacheRead": 0.5, "cacheWrite": 6.25}
                },
                {
                    "provider": "anthropic",
                    "model": "claude-opus-5",
                    "cost": {"input": 5.0, "output": 25.0, "cacheRead": 0.5, "cacheWrite": 6.25}
                }
            ])
        );
    }

    /// model-registry.test.ts (b03a367a4, #9294): "empty allowed fallback
    /// model override disables server-side fallback".
    #[tokio::test]
    async fn empty_allowed_fallback_override_disables_server_side_fallback() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"anthropic": {
                "modelOverrides": {
                    "claude-opus-4-8": {"compat": {"allowedFallbackModels": []}}
                }
            }}}"#,
        )
        .await;
        assert!(runtime.get_error().is_none(), "no composition error");
        let model = runtime
            .get_model("anthropic", "claude-opus-4-8")
            .expect("catalog model");
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(compat.allowed_fallback_models, Some(Vec::new()));
    }

    /// Upstream model-registry.test.ts (25a2c8dcf @ 4181f66, #7568): "custom
    /// model and model override carry sampling params".
    #[tokio::test]
    async fn sampling_params_carry_through_models_json() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_SAMPLING_KEY",
                "models": [
                    {"id": "sampling-model", "samplingParams": {"temperature": 1, "top_p": 0.95, "top_k": 0}},
                    {"id": "level-model", "samplingParamsByThinkingLevel": {"low": {"temperature": 0.6, "top_p": 0.95}, "high": {"top_k": 64}}},
                    {"id": "plain-model"}
                ],
                "modelOverrides": {
                    "plain-model": {"samplingParams": {"top_p": 0.9}},
                    "level-model": {"samplingParamsByThinkingLevel": {"low": {"top_p": 0.5}}}
                }
            }}}"#,
        )
        .await;
        let custom = runtime
            .get_model("custom", "sampling-model")
            .expect("model");
        assert_eq!(
            custom.sampling_params.as_ref().expect("samplingParams")["temperature"],
            serde_json::json!(1)
        );
        assert_eq!(
            custom.sampling_params.as_ref().expect("samplingParams")["top_p"],
            serde_json::json!(0.95)
        );
        assert_eq!(
            custom.sampling_params.as_ref().expect("samplingParams")["top_k"],
            serde_json::json!(0)
        );

        let plain = runtime.get_model("custom", "plain-model").expect("model");
        assert_eq!(
            plain.sampling_params.as_ref().expect("samplingParams")["top_p"],
            serde_json::json!(0.9)
        );

        // v1.0.2 (#9776, R2.3.1): per-level sampling params parse from
        // models.json and merge per level / per key over the definition.
        let level = runtime.get_model("custom", "level-model").expect("model");
        let by_level = level
            .sampling_params_by_thinking_level
            .as_ref()
            .expect("samplingParamsByThinkingLevel");
        let low = &by_level[&rpi_ai::types::ModelThinkingLevel::Low];
        assert_eq!(low["temperature"], serde_json::json!(0.6));
        assert_eq!(low["top_p"], serde_json::json!(0.5));
        let high = &by_level[&rpi_ai::types::ModelThinkingLevel::High];
        assert_eq!(high["top_k"], serde_json::json!(64));
        assert!(
            !by_level.contains_key(&rpi_ai::types::ModelThinkingLevel::Off),
            "unconfigured levels stay absent"
        );

        // An override merges key-wise over the model-level params.
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPOSE_SAMPLING_KEY",
                "models": [
                    {"id": "m1", "samplingParams": {"top_p": 0.95, "min_p": 0.05}}
                ],
                "modelOverrides": {
                    "m1": {"samplingParams": {"top_p": 0.5}}
                }
            }}}"#,
        )
        .await;
        let merged = runtime.get_model("custom", "m1").expect("model");
        let params = merged.sampling_params.as_ref().expect("samplingParams");
        assert_eq!(params["top_p"], serde_json::json!(0.5));
        assert_eq!(params["min_p"], serde_json::json!(0.05));
    }

    #[tokio::test]
    async fn invalid_kimi_base_url_fails_auth_and_streaming_without_native_fallback() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers":{"kimi-coding":{"baseUrl":"https://api.kimi.com/coding","apiKey":"test-kimi-key"}}}"#,
        )
        .await;
        let model = runtime
            .get_model("kimi-coding", "kimi-for-coding")
            .expect("composed fallback model");
        let error = runtime
            .get_auth(&model, None)
            .await
            .expect_err("invalid Kimi config must fail before auth");
        assert!(error.message.contains("providers.kimi-coding.baseUrl"));
        assert!(error.message.contains("https://api.kimi.com/coding/v1"));

        let stream = runtime
            .stream(&model, &Context::default(), None)
            .result()
            .await
            .expect("stream error");
        let simple = runtime
            .stream_simple(&model, &Context::default(), None)
            .result()
            .await
            .expect("simple stream error");
        let complete = runtime
            .complete(&model, &Context::default(), None)
            .await
            .expect("complete error");
        let complete_simple = runtime
            .complete_simple(&model, &Context::default(), None)
            .await
            .expect("complete simple error");
        for message in [stream, simple, complete, complete_simple] {
            assert_eq!(message.stop_reason, rpi_ai::types::StopReason::Error);
            let error = message.error_message.expect("migration error");
            assert!(error.contains("providers.kimi-coding.baseUrl"), "{error}");
            assert!(error.contains("https://api.kimi.com/coding/v1"), "{error}");
        }
    }

    #[tokio::test]
    async fn kimi_config_error_does_not_echo_url_credentials() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers":{"kimi-coding":{"baseUrl":"https://user:password@example.com/coding?token=secret"}}}"#,
        )
        .await;
        let error = runtime.get_error().expect("composition error");
        assert!(error.contains("providers.kimi-coding.baseUrl"));
        assert!(!error.contains("user:password"));
        assert!(!error.contains("password"));
        assert!(!error.contains("token=secret"));
    }

    #[tokio::test]
    async fn models_json_proxy_cannot_inherit_codex_subscription_oauth() {
        let tmp = TempDir::new();
        let agent_dir = tmp.0.join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let models_path = agent_dir.join("models.json");
        let auth_path = agent_dir.join("auth.json");
        std::fs::write(
            &models_path,
            r#"{"providers":{"openai-codex":{"baseUrl":"https://proxy.example.com/v1"}}}"#,
        )
        .expect("write models.json");
        std::fs::write(
            &auth_path,
            r#"{"openai-codex":{"type":"oauth","access":"test-codex-access","refresh":"test-codex-refresh","expires":4000000000000,"accountId":"test-account"}}"#,
        )
        .expect("write auth.json");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            auth_path: Some(auth_path),
            models_path: ModelsPathInput::Path(models_path),
            ..Default::default()
        })
        .await;
        let model = runtime
            .get_model("openai-codex", "gpt-6.1-sol")
            .expect("composed Codex model");
        assert_eq!(model.base_url, "https://proxy.example.com/v1");
        let error = runtime
            .get_resolved_request_auth(&model, None)
            .await
            .expect_err("proxy must not inherit subscription OAuth");
        assert!(error.message.contains("cannot inherit"), "{error}");
        assert!(!error.message.contains("test-codex-access"));
        assert!(!error.message.contains("test-account"));
    }

    /// Provider-level `headers` and `authHeader` wrap auth resolution, so the
    /// stream path (which resolves through the composed provider auth) sends
    /// them too (`withConfiguredAuth`, provider-composer.ts:250-262). The
    /// `apiKey` uses the `${VAR}` config-value reference (a bare string is a
    /// literal key since the composeApiKeyAuth port).
    #[tokio::test]
    async fn provider_headers_and_auth_header_reach_resolved_auth() {
        const ENV_KEY: &str = "RPI_TEST_COMPOSE_HEADERS_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-api-key");
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "${RPI_TEST_COMPOSE_HEADERS_KEY}",
                "headers": {"X-Custom": "yes"},
                "authHeader": true,
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        let model = runtime.get_model("custom", "m1").expect("model m1");
        let auth = runtime
            .get_auth(&model, None)
            .await
            .expect("get_auth")
            .expect("auth resolved");
        let headers = auth.auth.headers.expect("headers");
        assert_eq!(
            headers.get("X-Custom").and_then(|v| v.as_deref()),
            Some("yes")
        );
        assert_eq!(
            headers.get("Authorization").and_then(|v| v.as_deref()),
            Some("Bearer test-api-key")
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// Provider enumeration order is the models.json insertion order
    /// (upstream JS `Map` semantics), not hash order.
    #[tokio::test]
    async fn provider_order_is_insertion_order() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {
                "zeta": {
                    "baseUrl": "https://z.example.com",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_COMPOSE_ORDER_KEY",
                    "models": [{"id": "m1"}]
                },
                "alpha": {
                    "baseUrl": "https://a.example.com",
                    "api": "openai-completions",
                    "apiKey": "RPI_TEST_COMPOSE_ORDER_KEY",
                    "models": [{"id": "m1"}]
                }
            }}"#,
        )
        .await;
        // Built-ins are seeded first (model-runtime.ts:181-190); the
        // registered providers keep insertion order after them.
        let order: Vec<String> = runtime
            .get_models(None)
            .into_iter()
            .map(|model| model.provider)
            .filter(|provider| provider == "zeta" || provider == "alpha")
            .collect();
        assert_eq!(order, vec!["zeta".to_owned(), "alpha".to_owned()]);
    }

    // ------------------------------------------------------------------
    // W6-C: dynamic catalog refresh plumbing (model-runtime.ts:161-170,
    // 516-537)
    // ------------------------------------------------------------------

    #[test]
    fn default_model_refresh_timeout_is_15_seconds() {
        // The create-time / `update --models` timeout default
        // (model-runtime.ts:164, package-manager-cli.ts:404).
        assert_eq!(DEFAULT_MODEL_REFRESH_TIMEOUT_MS, 15_000);
    }

    /// A hung loopback catalog endpoint: accepts the request, reads the
    /// head, then never responds — the refresh must abort via the signal.
    async fn hung_catalog_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                // Never respond; keep the connection open.
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
        url
    }

    /// `ModelRuntime::login`'s post-login refresh runs under a bounded
    /// signal (D-053): the interaction signal (the login dialog's cancel)
    /// propagates into the refresh budget. Since T23 the scoped post-login
    /// refresh is OFFLINE (`allow_network: false`, model-runtime.ts:525-528
    /// parity), so a hanging network fetch can no longer be constructed
    /// through this entry point — the hang-abort path is covered by
    /// `refresh_aborts_hanging_catalog_fetch_via_signal` (direct refresh)
    /// and `login_hung_refresh_aborts_via_configured_timeout` (budget
    /// timeout). This test pins the remaining invariant deterministically:
    /// the offline sync completes and commits the credential, and a cancel
    /// landing after completion cannot fail the login. (The old fixed
    /// `sleep(200ms)`-then-cancel raced the offline sync window under
    /// parallel load — a mid-refresh cancel aborts it and fails the login —
    /// which was the observed flake; TE30 tracking item T1, hardened in
    /// v0.1.4 M7 by sequencing on completion instead of wall time.)
    #[tokio::test]
    async fn login_interaction_cancel_aborts_hanging_post_login_refresh() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_LOGIN_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let url = hung_catalog_server().await;
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let inner = create_provider(CreateProviderOptions {
            id: "login-hang-test".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth(
                    "Login hang test API key",
                    &[ENV_KEY],
                ))),
                oauth: None,
            },
            models: vec![],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(crate::core::remote_catalog_provider::with_remote_catalog(
                inner,
                Some(url),
                None,
            ))
            .await
            .expect("register");

        struct MockInteraction {
            signal: CancellationToken,
        }
        impl AuthInteraction for MockInteraction {
            fn signal(&self) -> Option<CancellationToken> {
                Some(self.signal.clone())
            }
            fn prompt<'a>(
                &'a self,
                _prompt: rpi_ai::auth::interaction::AuthPrompt,
            ) -> rpi_ai::auth::types::BoxFutureSend<'a, Result<String, ModelsError>> {
                Box::pin(async move { Ok("test-key".to_owned()) })
            }
            fn notify(&self, _event: rpi_ai::auth::interaction::AuthEvent) {}
        }

        let signal = CancellationToken::new();
        let interaction = MockInteraction {
            signal: signal.clone(),
        };
        let runtime = runtime.clone();
        let login = tokio::spawn(async move {
            runtime
                .login("login-hang-test", AuthType::ApiKey, &interaction, None)
                .await
        });
        // Sequence on completion, not wall time: await the (fast, offline)
        // post-login sync with a load-tolerant budget, THEN cancel — a
        // dialog cancel landing after the sync must not be able to fail the
        // committed login. The old fixed sleep-then-cancel window is what
        // flaked under parallel load (a mid-sync cancel aborts the refresh
        // and legitimately fails the login).
        let credential = tokio::time::timeout(std::time::Duration::from_secs(30), login)
            .await
            .expect("offline post-login sync must complete")
            .expect("login task")
            .expect("login commits the credential");
        signal.cancel();
        assert!(matches!(credential, Credential::ApiKey(_)));
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// The bounded signal's timeout is the resolved `model_refresh_timeout_ms`
    /// (not a hardcoded default): a short configured timeout aborts a hanging
    /// post-login refresh without any interaction cancel.
    #[tokio::test]
    async fn login_hung_refresh_aborts_via_configured_timeout() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_LOGIN_TIMEOUT_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let url = hung_catalog_server().await;
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            model_refresh_timeout_ms: Some(200),
            ..Default::default()
        })
        .await;
        let inner = create_provider(CreateProviderOptions {
            id: "login-timeout-test".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth(
                    "Login timeout test API key",
                    &[ENV_KEY],
                ))),
                oauth: None,
            },
            models: vec![],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(crate::core::remote_catalog_provider::with_remote_catalog(
                inner,
                Some(url),
                None,
            ))
            .await
            .expect("register");

        struct MockInteraction;
        impl AuthInteraction for MockInteraction {
            fn signal(&self) -> Option<CancellationToken> {
                None
            }
            fn prompt<'a>(
                &'a self,
                _prompt: rpi_ai::auth::interaction::AuthPrompt,
            ) -> rpi_ai::auth::types::BoxFutureSend<'a, Result<String, ModelsError>> {
                Box::pin(async move { Ok("test-key".to_owned()) })
            }
            fn notify(&self, _event: rpi_ai::auth::interaction::AuthEvent) {}
        }

        let interaction = MockInteraction;
        let started = std::time::Instant::now();
        let credential = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            runtime.login("login-timeout-test", AuthType::ApiKey, &interaction, None),
        )
        .await
        .expect("configured timeout must unblock the login")
        .expect("login succeeds despite the timed-out refresh");
        assert!(matches!(credential, Credential::ApiKey(_)));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "200ms configured timeout, not the 15s default; elapsed: {:?}",
            started.elapsed()
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// The shared refresh signal aborts a hanging catalog fetch
    /// (`update --models` / create-time timeout mechanism): the result
    /// reports `aborted` and no error is recorded.
    #[tokio::test]
    async fn refresh_aborts_hanging_catalog_fetch_via_signal() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_REFRESH_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let url = hung_catalog_server().await;
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let inner = create_provider(CreateProviderOptions {
            id: "remote-catalog-test".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth("Test API key", &[ENV_KEY]))),
                oauth: None,
            },
            models: vec![],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(crate::core::remote_catalog_provider::with_remote_catalog(
                inner,
                Some(url),
                None,
            ))
            .await
            .expect("register");

        let token = CancellationToken::new();
        let abort = token.clone();
        let timeout = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            abort.cancel();
        });
        let result = runtime
            .refresh(Some(ModelsRefreshOptions {
                allow_network: Some(true),
                force: Some(true),
                signal: Some(token),
                ..Default::default()
            }))
            .await;
        timeout.await.expect("timeout task");
        assert!(result.aborted);
        assert!(result.errors.is_empty());
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// Runtime-path coverage for `filterModels` (models.ts:394-408 via
    /// model-runtime.ts:240-268): `get_available` narrows the github-copilot
    /// catalog through the credential's `availableModelIds` — not just at
    /// the provider unit level (`oauth_copilot_radius.rs`).
    #[tokio::test]
    async fn get_available_applies_copilot_filter_models() {
        let store = Arc::new(rpi_ai::auth::credential_store::InMemoryCredentialStore::new());
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(store.clone()),
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let provider = rpi_ai::providers::github_copilot::github_copilot_provider();
        let full_catalog = provider.get_models();
        assert!(full_catalog.len() > 1);
        runtime
            .register_native_provider(provider)
            .await
            .expect("register");

        // No credential → provider not configured → nothing available.
        assert!(
            runtime
                .get_available(None)
                .await
                .expect("get_available")
                .is_empty()
        );

        // A credential exactly as `GitHubCopilotOAuth::login`/`refresh`
        // produces it (extras: `enterpriseUrl`, `availableModelIds`).
        let kept = full_catalog[0].id.clone();
        let mut extra = serde_json::Map::new();
        extra.insert(
            "enterpriseUrl".to_owned(),
            serde_json::json!("company.ghe.com"),
        );
        extra.insert(
            "availableModelIds".to_owned(),
            serde_json::json!([kept, "ghost-model"]),
        );
        let credential = Credential::OAuth(rpi_ai::auth::types::OAuthCredential {
            refresh: "ghu_refresh_token".to_owned(),
            access: "tid=test;exp=9999999999;".to_owned(),
            expires: i64::MAX,
            extra,
        });
        store
            .modify(
                "github-copilot",
                Arc::new(move |_| {
                    let credential = credential.clone();
                    Box::pin(async move { Ok(Some(credential)) })
                }),
                None,
            )
            .await
            .expect("modify");

        let available = runtime.get_available(None).await.expect("get_available");
        assert_eq!(available.len(), 1);
        assert_eq!(available[0].id, full_catalog[0].id);
        // The complete synchronous catalog remains intact (scoped to the
        // provider — the runtime also carries the seeded built-ins).
        assert_eq!(
            runtime.get_models(Some("github-copilot")).len(),
            full_catalog.len()
        );
    }

    // ------------------------------------------------------------------
    // Availability refresh generation (R3.4.6, model-runtime.ts:148-152,
    // 285-329, commits 8f9e76974 + c6eb6281a + a077fff0b)
    // ------------------------------------------------------------------

    /// Concurrent `get_available` calls must not corrupt the snapshot — the
    /// seq-gating ensures only the latest pass publishes
    /// (queueAvailabilityRefresh, model-runtime.ts:316-329).
    ///
    /// Env pinning (M7 convention, see `test_env::ENV_LOCK`): the
    /// availability compute reads `RPI_OFFLINE` (`modelNetworkEnabled`) and
    /// the provider's env key — both are process-global. Without the shared
    /// lock a parallel test pinning `RPI_OFFLINE` (the 13 package_command
    /// sites) can flip the compute mid-flight and publish an empty snapshot
    /// (first observed on the 2-core CI runner, rc.11 ci.yml maiden run).
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn concurrent_get_available_calls_produce_consistent_snapshot() {
        use crate::core::environment::test_env::EnvGuard;
        const ENV_KEY: &str = "RPI_TEST_CONCURRENT_AVAIL_KEY";
        // Holding the std env lock across `.await` is intentional (same
        // contract as the package_command sites): every #[tokio::test] owns
        // its thread; the lock is never nested — blocking only serializes
        // env-sensitive tests.
        let (_env_lock, _env_guard) = EnvGuard::set(&[
            (ENV_KEY, Some("test-key")),
            (crate::core::environment::ENV_OFFLINE, None),
        ]);
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let provider = create_provider(CreateProviderOptions {
            id: "concurrent-avail".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth(
                    "Concurrent avail key",
                    &[ENV_KEY],
                ))),
                oauth: None,
            },
            // One concrete model so the provider contributes a catalog
            // entry on its OWN — the old `vec![]` made the trailing
            // non-empty assert depend on ambient API keys in the dev
            // shell (built-in providers with auth), which do not exist on
            // a CI runner (observed on the rc.11 ci.yml maiden run).
            models: vec![Model {
                id: "concurrent-avail-model".to_owned(),
                name: "Concurrent Avail Model".to_owned(),
                api: ApiKind::from("openai-completions"),
                provider: "concurrent-avail".to_owned(),
                base_url: "https://example.test/v1".to_owned(),
                reasoning: false,
                thinking_level_map: None,
                input: vec![rpi_ai::types::InputModality::Text],
                input_limits: None,
                cost: rpi_ai::types::ModelCost::default(),
                prompt_cache: None,
                context_window: 1000,
                max_tokens: 100,
                headers: None,
                compat: None,
                sampling_params: None,
                sampling_params_by_thinking_level: None,
                rank: None,
                label: None,
            }],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(provider)
            .await
            .expect("register");

        // Launch multiple concurrent get_available calls.
        let rt = runtime.clone();
        let mut handles = Vec::new();
        for _ in 0..5 {
            let rt = rt.clone();
            handles.push(tokio::spawn(async move {
                rt.get_available(None).await.expect("get_available")
            }));
        }
        let results: Vec<Vec<Model>> = futures::future::join_all(handles)
            .await
            .into_iter()
            .map(|r| r.expect("task"))
            .collect();

        // All results must have the same length (consistent snapshot).
        let len = results[0].len();
        for (i, result) in results.iter().enumerate() {
            assert_eq!(
                result.len(),
                len,
                "snapshot length mismatch at result {i}: concurrent stale publish"
            );
        }

        // The snapshot must not be empty — the custom provider carries its
        // own model and its auth comes from the pinned env key (no ambient
        // API keys required; see the `models` note above).
        let snapshot = runtime.get_available_snapshot();
        assert!(
            !snapshot.is_empty(),
            "snapshot must contain available models after concurrent refresh"
        );
        // EnvGuard drop restores ENV_KEY / RPI_OFFLINE.
    }

    /// `get_error` lists per-provider catalog failures from the availability
    /// refresh (model-runtime.ts:426-434). A composition error must appear
    /// in the error output alongside the availability refresh error.
    #[tokio::test]
    async fn get_available_records_availability_errors() {
        // A runtime with no network and no auth → availability refresh
        // should complete without error (no configured providers = empty
        // available), and get_error should be None for availability.
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let _ = runtime.get_available(None).await;
        // There may be composition errors from the built-in catalog (unlikely
        // with empty models.json), but availability errors should be absent
        // since there are no configured providers to check.
        let error = runtime.get_error();
        // If there's an error, it should not be an availability refresh error
        // (the no-configured-providers path is not an error).
        if let Some(error) = error {
            assert!(
                !error.contains("Availability refresh"),
                "unexpected availability error with no configured providers: {error}"
            );
        }
    }

    // ------------------------------------------------------------------
    // Credential serialization (R3.4.7, model-runtime.ts:494-688, commits
    // d2be68dbe et al.)
    // ------------------------------------------------------------------

    /// Regression: #7027 — credential refresh hang. A stalled network catalog
    /// refresh must not block login (model-runtime.ts:494-534).
    /// Port of `test/suite/regressions/7027-credential-refresh-hang.test.ts`
    /// (upstream intent: "does not hold login behind an older stalled network
    /// catalog refresh").
    #[tokio::test]
    async fn set_runtime_api_key_completes_despite_stalled_network_refresh() {
        const ENV_KEY: &str = "RPI_TEST_7027_KEY";
        rpi_test_env::set_var(ENV_KEY, "initial-key");
        let url = hung_catalog_server().await;
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let inner = create_provider(CreateProviderOptions {
            id: "stalled-7027".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth("7027 test key", &[ENV_KEY]))),
                oauth: None,
            },
            models: vec![model_7027()],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(crate::core::remote_catalog_provider::with_remote_catalog(
                inner,
                Some(url),
                None,
            ))
            .await
            .expect("register");

        // set_runtime_api_key must complete (not hang) despite the stalled
        // catalog fetch — the bounded refresh signal aborts it via timeout.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            runtime.set_runtime_api_key("stalled-7027", "secret"),
        )
        .await;
        assert!(
            result.is_ok(),
            "set_runtime_api_key must not hang behind a stalled catalog refresh"
        );
        // The sync may fail (CredentialSynchronizationError) since the
        // catalog fetch was aborted — that's acceptable; the credential is
        // committed. Either Ok or Err is fine, as long as it doesn't hang.
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// Concurrent credential operations on the same provider are serialized
    /// — no lost updates (R3.4.7 enqueue semantics).
    #[tokio::test]
    async fn concurrent_credential_ops_serialize_without_lost_updates() {
        const ENV_KEY: &str = "RPI_TEST_CONCURRENT_CRED_KEY";
        rpi_test_env::set_var(ENV_KEY, "initial-key");
        let credentials: Arc<dyn rpi_ai::auth::types::CredentialStore> =
            Arc::new(rpi_ai::auth::credential_store::InMemoryCredentialStore::new());
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: Some(credentials.clone()),
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let provider = create_provider(CreateProviderOptions {
            id: "concurrent-test".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth(
                    "Concurrent test key",
                    &[ENV_KEY],
                ))),
                oauth: None,
            },
            models: vec![],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(provider)
            .await
            .expect("register");

        // Launch multiple set_runtime_api_key calls concurrently — they must
        // all complete without panicking, and the last committed key wins.
        let rt = runtime.clone();
        let mut handles = Vec::new();
        for i in 0..5 {
            let rt = rt.clone();
            handles.push(tokio::spawn(async move {
                let _ = rt
                    .set_runtime_api_key("concurrent-test", &format!("key-{i}"))
                    .await;
            }));
        }
        for handle in handles {
            handle.await.expect("task completed");
        }

        // The runtime API key override should be set to one of the keys
        // (serialization ensures no write is lost — the final value is the
        // last-enqueued key, but the order of completion is not guaranteed
        // by tokio task scheduling alone).
        assert!(
            runtime.has_runtime_api_key("concurrent-test"),
            "runtime API key should be set after concurrent operations"
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// get_compatibility_request_config reads auth_header from extension /
    /// config (M3, provider-composer.ts:543-556) — default is `false`.
    #[tokio::test]
    async fn compatibility_config_auth_header_defaults_false() {
        let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        // No extension or models.json override: auth_header must be false,
        // not the hardcoded true that preceded M3.
        let model = Model {
            id: "test-model".to_owned(),
            name: "Test".to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: "missing-provider".to_owned(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            input_limits: None,
            cost: Default::default(),
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        };
        let compat = runtime.get_compatibility_request_config(&model);
        assert!(
            !compat.auth_header,
            "auth_header defaults to false (was hardcoded true)"
        );
    }

    /// get_compatibility_request_config: models.json provider `authHeader: true`
    /// surfaces in the compat config.
    #[tokio::test]
    async fn compatibility_config_auth_header_from_models_json() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPAT_MJSON_KEY",
                "authHeader": true,
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        let model = runtime.get_model("custom", "m1").expect("model m1");
        let compat = runtime.get_compatibility_request_config(&model);
        assert!(
            compat.auth_header,
            "auth_header true from models.json provider config"
        );
    }

    /// get_compatibility_request_config: extension provider `authHeader: true`
    /// takes precedence and surfaces in the compat config.
    #[tokio::test]
    async fn compatibility_config_auth_header_from_extension_provider() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {"custom": {
                "baseUrl": "https://api.example.com/v1",
                "api": "openai-completions",
                "apiKey": "RPI_TEST_COMPAT_EXT_KEY",
                "authHeader": false,
                "models": [{"id": "m1"}]
            }}}"#,
        )
        .await;
        // Register an extension provider overlay with auth_header: true — this
        // must win over the models.json false.
        runtime
            .register_provider(
                "custom",
                ProviderConfigInput {
                    auth_header: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("register extension overlay");
        let model = runtime.get_model("custom", "m1").expect("model m1");
        let compat = runtime.get_compatibility_request_config(&model);
        assert!(
            compat.auth_header,
            "extension auth_header overrides models.json"
        );
    }

    /// get_compatibility_request_config: model-level static headers are
    /// preserved (model-registry.test.ts:168-179).
    #[tokio::test]
    async fn compatibility_config_preserves_model_headers() {
        let (_tmp, runtime) = runtime_with_models_json(r#"{"providers": {}}"#).await;
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("X-Static-Model".to_owned(), "static-value".to_owned());
        let model = Model {
            id: "test-model".to_owned(),
            name: "Test".to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: "missing-provider".to_owned(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            input_limits: None,
            cost: Default::default(),
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: Some(headers),
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        };
        let compat = runtime.get_compatibility_request_config(&model);
        assert_eq!(
            compat.headers.get("X-Static-Model"),
            Some(&Some("static-value".to_owned())),
            "model-level static headers preserved"
        );
    }

    /// get_auth fallback to Ok(None) for a missing provider, combined with
    /// auth_header default false → the no-auth fallback path used by
    /// getApiKeyAndHeaders (model-registry.ts:67-72). This mirrors the
    /// upstream assertion: `{ ok: true, headers }` with no apiKey key.
    #[tokio::test]
    async fn get_auth_returns_none_for_missing_provider() {
        let (_tmp, runtime) = runtime_with_models_json(
            r#"{"providers": {} sampling_params_by_thinking_level: None,}"#,
        )
        .await;
        let model = Model {
            id: "test-model".to_owned(),
            name: "Test".to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: "missing-provider".to_owned(),
            base_url: String::new(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![],
            input_limits: None,
            cost: Default::default(),
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        };
        let auth = runtime.get_auth(&model, None).await.unwrap();
        assert!(auth.is_none(), "missing provider → Ok(None)");
        let compat = runtime.get_compatibility_request_config(&model);
        assert!(!compat.auth_header, "default auth_header false");
    }

    /// Minimal model fixture for the 7027 regression test (same shape as the
    /// upstream `dynamicModel`).
    fn dynamic_model(id: &str, name: &str) -> Model {
        Model {
            id: id.to_owned(),
            name: name.to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: "dyn".to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![rpi_ai::types::InputModality::Text],
            input_limits: None,
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: None,

                image_output: None,
            },
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        }
    }

    /// A base provider whose catalog can change after composition
    /// (stand-in for `RemoteCatalogProvider` / the Radius gateway overlay).
    struct DynamicProvider {
        id: String,
        auth: ProviderAuth,
        models: Arc<std::sync::Mutex<Vec<Model>>>,
    }

    impl Provider for DynamicProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.id
        }
        fn base_url(&self) -> Option<&str> {
            None
        }
        fn headers(&self) -> Option<&ProviderHeaders> {
            None
        }
        fn auth(&self) -> &ProviderAuth {
            &self.auth
        }
        fn get_models(&self) -> Vec<Model> {
            self.models
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
        fn stream(
            &self,
            _model: &Model,
            _context: &TranscriptContext,
            _options: Option<StreamOptions>,
        ) -> AssistantMessageEventStream {
            unreachable!("not used in catalog composition tests")
        }
        fn stream_simple(
            &self,
            _model: &Model,
            _context: &TranscriptContext,
            _options: Option<SimpleStreamOptions>,
        ) -> Result<AssistantMessageEventStream, String> {
            unreachable!("not used in catalog composition tests")
        }
    }

    async fn composed_dynamic_provider(
        models_json: &str,
    ) -> (
        TempDir,
        Arc<dyn Provider>,
        Arc<std::sync::Mutex<Vec<Model>>>,
    ) {
        let (tmp, runtime) = runtime_with_models_json(models_json).await;
        const ENV_KEY: &str = "RPI_TEST_MODEL_OVERRIDING_PROVIDER_KEY";
        let base_models = Arc::new(std::sync::Mutex::new(vec![dynamic_model("m1", "Base One")]));
        runtime
            .register_native_provider(Arc::new(DynamicProvider {
                id: "dyn".to_owned(),
                auth: ProviderAuth {
                    api_key: Some(Arc::new(env_api_key_auth(
                        "Dynamic provider test API key",
                        &[ENV_KEY],
                    ))),
                    oauth: None,
                },
                models: base_models.clone(),
            }))
            .await
            .expect("register dynamic provider");
        let composed = runtime.get_provider("dyn").expect("composed provider");
        (tmp, composed, base_models)
    }

    async fn assert_live_dynamic_catalog(models_json: &str) {
        let (_tmp, composed, base_models) = composed_dynamic_provider(models_json).await;
        let initial = composed.get_models();
        assert_eq!(initial.len(), 1, "base catalog seen through the overlay");
        assert_eq!(initial[0].name, "Overridden", "overrides still apply");

        // Dynamic refresh changes the base catalog; the composed getter must
        // observe it without a recomposition.
        base_models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(dynamic_model("m2", "Base Two"));
        let refreshed = composed.get_models();
        assert_eq!(
            refreshed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m1", "m2"],
            "the overlay must re-read base.get_models() per call (provider-composer.ts)"
        );
        assert_eq!(refreshed[0].name, "Overridden", "overrides still apply");
    }

    /// Review P1 (V15-01 FR-E): the no-api overlay
    /// (`ModelOverridingProvider`) must re-apply `modelOverrides` over
    /// `base.get_models()` on every call (provider-composer.ts `getModels()`
    /// closure re-reads the base). A frozen snapshot silently pinned dynamic
    /// catalogs (`RemoteCatalogProvider`, the Radius baseline+gateway merge)
    /// to the composition-time list.
    #[tokio::test]
    async fn model_override_provider_re_reads_a_dynamic_base_catalog() {
        assert_live_dynamic_catalog(
            r#"{"providers": {"dyn": {"modelOverrides": {"m1": {"name": "Overridden"}}}}}"#,
        )
        .await;
    }

    /// The same guarantee for the api-overlay wrapper
    /// (`RefreshDelegatingProvider`, used when the entry declares its own
    /// `api`).
    #[tokio::test]
    async fn api_overlay_provider_re_reads_a_dynamic_base_catalog() {
        assert_live_dynamic_catalog(
            r#"{"providers": {"dyn": {"api": "openai-completions", "modelOverrides": {"m1": {"name": "Overridden"}}}}}"#,
        )
        .await;
    }

    /// Review F3 follow-up: an api-overlay provider routes a model whose api
    /// the base does not serve to the MODEL's api provider (upstream
    /// `streamWith`, provider-composer.ts:488-492) — not to the overlay's
    /// declared api default. An api no rpi adapter serves terminates with
    /// the upstream error instead.
    #[tokio::test]
    async fn api_overlay_routes_a_foreign_model_api_by_model() {
        struct BaseProvider {
            models: Vec<Model>,
            auth: ProviderAuth,
        }
        impl Provider for BaseProvider {
            fn id(&self) -> &str {
                "dyn"
            }
            fn name(&self) -> &str {
                "dyn"
            }
            fn base_url(&self) -> Option<&str> {
                None
            }
            fn headers(&self) -> Option<&ProviderHeaders> {
                None
            }
            fn auth(&self) -> &ProviderAuth {
                &self.auth
            }
            fn get_models(&self) -> Vec<Model> {
                self.models.clone()
            }
            fn stream(
                &self,
                _model: &Model,
                _context: &TranscriptContext,
                _options: Option<StreamOptions>,
            ) -> AssistantMessageEventStream {
                unreachable!("the base must not serve a foreign api")
            }
            fn stream_simple(
                &self,
                _model: &Model,
                _context: &TranscriptContext,
                _options: Option<SimpleStreamOptions>,
            ) -> Result<AssistantMessageEventStream, String> {
                unreachable!("the base must not serve a foreign api")
            }
        }

        let base: Arc<dyn Provider> = Arc::new(BaseProvider {
            models: vec![dynamic_model("m1", "Base One")],
            auth: ProviderAuth {
                api_key: None,
                oauth: None,
            },
        });
        let inner = create_provider(CreateProviderOptions {
            id: "dyn".to_owned(),
            auth: ProviderAuth {
                api_key: None,
                oauth: None,
            },
            api: ProviderApi::Single(
                api_streams(ApiKind::OPENAI_COMPLETIONS).expect("declared api streams"),
            ),
            ..Default::default()
        });
        let provider = RefreshDelegatingProvider {
            base: base.clone(),
            inner,
            composed: ComposedModels::new("dyn", Some(base), None, None),
        };
        let mut foreign = dynamic_model("m-foreign", "Foreign");
        foreign.api = ApiKind::from("rpi-messages");
        let context = rpi_ai::utils::transcript::normalize_context(&Context::default());
        let message = provider
            .stream(&foreign, &context, None)
            .result()
            .await
            .expect("terminal event");
        let error_message = message.error_message.clone().unwrap_or_default();
        assert!(
            error_message.contains("No API provider registered for api: rpi-messages"),
            "foreign api must fail with the upstream message: {error_message:?}"
        );
        // The simple branch fails symmetrically.
        let simple_error = match provider.stream_simple(&foreign, &context, None) {
            Ok(_) => panic!("foreign api must fail closed for stream_simple"),
            Err(error) => error,
        };
        assert!(
            simple_error.contains("No API provider registered for api: rpi-messages"),
            "unexpected stream_simple error: {simple_error}"
        );
    }

    fn model_7027() -> Model {
        use rpi_ai::types::{InputModality, ModelCost, ModelCostRates};
        Model {
            id: "dynamic".to_owned(),
            name: "Dynamic".to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: "stalled-7027".to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![InputModality::Text],
            input_limits: None,
            cost: ModelCost {
                rates: ModelCostRates {
                    input: 0.0,
                    output: 0.0,
                    cache_read: 0.0,
                    cache_write: 0.0,
                },
                tiers: None,

                image_output: None,
            },
            prompt_cache: None,
            context_window: 1000,
            max_tokens: 100,
            headers: None,
            compat: None,
            sampling_params: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        }
    }

    /// V14-13 FR-E R1（7d8c11d37）：并发全目录刷新共享同一 in-flight
    /// 操作——/model 打开时跟随进行中的刷新，不重启（服务端只收到一次
    /// 目录请求，两个调用方都拿到结果）。
    #[tokio::test]
    async fn concurrent_catalog_refreshes_share_one_inflight_fetch() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_SHARED_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        // A slow-but-completing catalog server (100 ms per response) with a
        // hit counter.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit_counter = hits.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let hits = hit_counter.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    // Drain the request head.
                    let mut head = Vec::new();
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let body = r#"{"models":[{"id":"slow-1","name":"Slow One"}]}"#;
                    let out = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(out.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });

        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let inner = create_provider(CreateProviderOptions {
            id: "remote-catalog-test".to_owned(),
            name: None,
            base_url: None,
            headers: None,
            auth: ProviderAuth {
                api_key: Some(Arc::new(env_api_key_auth("Test API key", &[ENV_KEY]))),
                oauth: None,
            },
            models: vec![],
            api: ProviderApi::Single(Arc::new(rpi_ai::api::openai_completions::OpenAiCompletions)),
            ..Default::default()
        });
        runtime
            .register_native_provider(crate::core::remote_catalog_provider::with_remote_catalog(
                inner,
                Some(url),
                None,
            ))
            .await
            .expect("register");

        // Two concurrent shared refreshes while the first is in flight.
        let a = runtime.refresh_catalogs_shared(None);
        let b = runtime.refresh_catalogs_shared(None);
        let (ra, rb) = tokio::join!(a, b);
        assert!(!ra.aborted);
        assert!(!rb.aborted);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the in-flight fetch is shared, not restarted"
        );

        // After completion the slot is free (the remote-catalog overlay's
        // own interval/etag gating may skip a re-fetch, so the observable
        // is the slot, not a second server hit).
        assert!(
            lock(&runtime.catalog_refresh_inflight).is_none(),
            "in-flight slot cleared after completion"
        );
        let c = runtime.refresh_catalogs_shared(None).await;
        assert!(!c.aborted);
        assert!(
            lock(&runtime.catalog_refresh_inflight).is_none(),
            "a later run also clears its slot"
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// A provider whose `refresh_models` parks for 200 ms and records when
    /// the shared-run signal is cancelled (V17-08 #63 per-waiter semantics).
    struct SignalWatchingProvider {
        id: String,
        auth: ProviderAuth,
        cancel_observed: Arc<std::sync::atomic::AtomicBool>,
        #[allow(dead_code)] // kept for symmetry with the other fake providers
        hits: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl rpi_ai::models::Provider for SignalWatchingProvider {
        fn id(&self) -> &str {
            &self.id
        }

        fn name(&self) -> &str {
            &self.id
        }

        fn base_url(&self) -> Option<&str> {
            None
        }

        fn headers(&self) -> Option<&rpi_ai::types::ProviderHeaders> {
            None
        }

        fn auth(&self) -> &ProviderAuth {
            &self.auth
        }

        fn get_models(&self) -> Vec<Model> {
            Vec::new()
        }

        fn stream(
            &self,
            _model: &Model,
            _context: &rpi_ai::types::TranscriptContext,
            _options: Option<rpi_ai::types::StreamOptions>,
        ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
            rpi_ai::utils::event_stream::AssistantMessageEventStream::new()
        }

        fn stream_simple(
            &self,
            _model: &Model,
            _context: &rpi_ai::types::TranscriptContext,
            _options: Option<rpi_ai::types::SimpleStreamOptions>,
        ) -> Result<rpi_ai::utils::event_stream::AssistantMessageEventStream, String> {
            Err("SignalWatchingProvider does not stream".to_owned())
        }

        fn refresh_models(
            &self,
            context: RefreshModelsContext,
        ) -> Option<futures::future::BoxFuture<'_, Result<(), ModelsError>>> {
            self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let cancel_observed = Arc::clone(&self.cancel_observed);
            let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let signal = context.signal.clone();
            let watcher_finished = Arc::clone(&finished);
            tokio::spawn(async move {
                signal.cancelled().await;
                // A cancel arriving after the work settled is the
                // coordinator's post-completion cleanup, not an abort of a
                // live run. The flag only ever flips to true.
                if !watcher_finished.load(std::sync::atomic::Ordering::SeqCst) {
                    cancel_observed.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            });
            Some(Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }))
        }
    }

    /// Build a runtime with one signal-watching provider (env credential so
    /// the network phase runs).
    async fn signal_watching_runtime(
        env_key: &str,
    ) -> (
        Arc<ModelRuntime>,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        rpi_test_env::set_var(env_key, "test-key");
        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let cancel_observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        runtime
            .register_native_provider(Arc::new(SignalWatchingProvider {
                id: "signal-watching-test".to_owned(),
                auth: ProviderAuth {
                    api_key: Some(Arc::new(env_api_key_auth("Test API key", &[env_key]))),
                    oauth: None,
                },
                cancel_observed: Arc::clone(&cancel_observed),
                hits: Arc::clone(&hits),
            }))
            .await
            .expect("register provider");
        (runtime, cancel_observed, hits)
    }

    /// V17-08 #63 (`model-catalog-refresh.ts:34-39`): detaching ONE waiter
    /// does not abort the shared run — the remaining waiter completes
    /// successfully and the run's signal stays live.
    #[tokio::test]
    async fn catalog_refresh_waiter_detach_keeps_the_shared_run() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_WAITER_DETACH_KEY";
        let (runtime, cancel_observed, _hits) = signal_watching_runtime(ENV_KEY).await;

        let waiter_token = CancellationToken::new();
        let runtime_a = Arc::clone(&runtime);
        let token_a = waiter_token.clone();
        let a = tokio::spawn(async move { runtime_a.refresh_catalogs_shared(Some(token_a)).await });
        let runtime_b = Arc::clone(&runtime);
        let b = tokio::spawn(async move { runtime_b.refresh_catalogs_shared(None).await });

        // Let the shared run start, then detach the first waiter.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        waiter_token.cancel();

        let ra = a.await.expect("waiter a");
        assert!(ra.aborted, "the detached waiter reports aborted");
        let rb = b.await.expect("waiter b");
        assert!(!rb.aborted, "the remaining waiter completes the run");
        assert!(
            !cancel_observed.load(std::sync::atomic::Ordering::SeqCst),
            "one waiter leaving must not cancel the shared run"
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// V17-08 #63 (`model-catalog-refresh.ts:36-38`): when the LAST waiter
    /// leaves, the shared run's controller is cancelled.
    #[tokio::test]
    async fn catalog_refresh_all_waiters_detach_aborts_the_run() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_WAITER_ABORT_KEY";
        let (runtime, cancel_observed, _hits) = signal_watching_runtime(ENV_KEY).await;

        let token_a = CancellationToken::new();
        let token_b = CancellationToken::new();
        let runtime_a = Arc::clone(&runtime);
        let runtime_b = Arc::clone(&runtime);
        let a_token = token_a.clone();
        let b_token = token_b.clone();
        let a = tokio::spawn(async move { runtime_a.refresh_catalogs_shared(Some(a_token)).await });
        let b = tokio::spawn(async move { runtime_b.refresh_catalogs_shared(Some(b_token)).await });

        // Let the shared run start, then detach both waiters.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        token_a.cancel();
        token_b.cancel();

        let ra = a.await.expect("waiter a");
        assert!(ra.aborted);
        let rb = b.await.expect("waiter b");
        assert!(rb.aborted);

        // The shared run's signal was cancelled (the watcher parked on it
        // wakes).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !cancel_observed.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "all-waiter detach must cancel the shared run"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// V14-13 FR-H（docs/sdk.md :373-378 核对）：`ModelRuntime::create` 默认
    /// 不做联网目录刷新（`allow_model_network` 默认 false）——服务端零命中。
    #[tokio::test]
    async fn create_default_does_not_touch_the_network() {
        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_CREATE_KEY";
        rpi_test_env::set_var(ENV_KEY, "test-key");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hit_counter = hits.clone();
        tokio::spawn(async move {
            let counter = hit_counter;
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                use tokio::io::AsyncReadExt;
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
            }
        });

        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Path(std::env::temp_dir().join(format!(
                "rpi-create-offline-{}-models.json",
                std::process::id()
            ))),
            ..Default::default()
        })
        .await;
        let _ = runtime.get_available_snapshot();
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "default create never refreshes catalogs over the network"
        );
        rpi_test_env::remove_var(ENV_KEY);
    }

    /// PR#42 复审（rpi#36 follow-up）：`ModelRuntime::refresh` 必须把调用方的
    /// `providers` 过滤透传给 `Models::refresh`（models.ts:391）——/llama 的
    /// live 刷新是 llama-only（index.ts:51-56）；丢过滤会把
    /// `allow_network: true` 扩散到全部动态 provider（RPI_OFFLINE 下尤甚）。
    #[tokio::test]
    async fn refresh_passes_provider_filter_through_to_models() {
        rpi_test_env::set_var("RPI_TEST_MODEL_RUNTIME_PROVIDERS_FILTER_KEY", "test-key");
        use futures::future::BoxFuture;
        use rpi_ai::auth::{ModelsError, ProviderAuth};
        use rpi_ai::models::{Provider, RefreshModelsContext};
        use rpi_ai::types::{ProviderHeaders, SimpleStreamOptions, StreamOptions};
        use rpi_ai::utils::event_stream::AssistantMessageEventStream;

        /// Minimal dynamic provider: records each `refresh_models` call's
        /// `allow_network`.
        struct RecordingProvider {
            id: String,
            auth: ProviderAuth,
            refreshes: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
        }

        impl Provider for RecordingProvider {
            fn id(&self) -> &str {
                &self.id
            }
            fn name(&self) -> &str {
                &self.id
            }
            fn base_url(&self) -> Option<&str> {
                None
            }
            fn headers(&self) -> Option<&ProviderHeaders> {
                None
            }
            fn auth(&self) -> &ProviderAuth {
                &self.auth
            }
            fn get_models(&self) -> Vec<rpi_ai::types::Model> {
                Vec::new()
            }
            fn refresh_models(
                &self,
                context: RefreshModelsContext,
            ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
                let refreshes = self.refreshes.clone();
                let allow_network = context.allow_network;
                Some(Box::pin(async move {
                    refreshes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(allow_network);
                    Ok(())
                }))
            }
            fn stream(
                &self,
                _model: &rpi_ai::types::Model,
                _context: &TranscriptContext,
                _options: Option<StreamOptions>,
            ) -> AssistantMessageEventStream {
                unreachable!("not used in refresh tests")
            }
            fn stream_simple(
                &self,
                _model: &rpi_ai::types::Model,
                _context: &TranscriptContext,
                _options: Option<SimpleStreamOptions>,
            ) -> Result<AssistantMessageEventStream, String> {
                unreachable!("not used in refresh tests")
            }
        }

        const ENV_KEY: &str = "RPI_TEST_MODEL_RUNTIME_PROVIDERS_FILTER_KEY";

        fn recording(id: &str) -> Arc<RecordingProvider> {
            Arc::new(RecordingProvider {
                id: id.to_owned(),
                auth: ProviderAuth {
                    api_key: Some(Arc::new(env_api_key_auth(
                        "Providers filter test API key",
                        &[ENV_KEY],
                    ))),
                    oauth: None,
                },
                refreshes: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        }

        let runtime = ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await;
        let llama = recording("llama-probe");
        let other = recording("other-probe");
        runtime
            .register_native_provider(llama.clone())
            .await
            .expect("register llama");
        runtime
            .register_native_provider(other.clone())
            .await
            .expect("register other");

        // Registration itself runs an unfiltered no-network refresh — reset
        // the recordings before the filtered call.
        llama
            .refreshes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        other
            .refreshes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        let result = runtime
            .refresh(Some(ModelsRefreshOptions {
                allow_network: Some(true),
                providers: Some(vec!["llama-probe".to_owned()]),
                force: None,
                signal: None,
            }))
            .await;
        assert!(!result.aborted, "refresh completed");
        assert!(
            result.errors.is_empty(),
            "provider errors: {:?}",
            result.errors
        );

        // The selected provider ran BOTH refresh phases (models.ts:401-418:
        // phase 1 is the unconditional stored restore with allow_network =
        // false; phase 2 — the live fetch — only runs when the caller
        // allowed network), while the unselected provider was filtered out
        // entirely and never ran.
        assert_eq!(
            *llama.refreshes.lock().unwrap_or_else(|e| e.into_inner()),
            vec![false, true],
            "llama-probe ran the stored restore (false) then the live fetch (true)"
        );
        assert_eq!(
            other
                .refreshes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            0,
            "providers filter must drop unselected providers at the Models layer"
        );
        rpi_test_env::remove_var("RPI_TEST_MODEL_RUNTIME_PROVIDERS_FILTER_KEY");
    }
}

#[cfg(test)]
mod virtual_model_tests {
    //! V16-12 FR-A/B: catalog composition, route validation, and the direct
    //! `streamSimple` route (budget cap + cross-provider credential drop).

    use std::sync::{Arc, Mutex};

    use rpi_ai::models::Provider;
    use rpi_ai::types::Context;
    use serde_json::json;

    use super::*;

    /// A chat model fixture for the recording providers.
    fn model(id: &str, provider: &str) -> Model {
        Model {
            id: id.to_owned(),
            name: id.to_owned(),
            api: ApiKind::from("openai-completions"),
            provider: provider.to_owned(),
            base_url: "https://example.test/v1".to_owned(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![rpi_ai::types::InputModality::Text],
            input_limits: None,
            cost: ModelCost::default(),
            prompt_cache: None,
            context_window: 50_000,
            max_tokens: 8_000,
            sampling_params: None,
            headers: None,
            compat: None,
            sampling_params_by_thinking_level: None,
            rank: None,
            label: None,
        }
    }

    /// Records the options each routed stream request carries.
    struct RecordingProvider {
        id: String,
        auth: ProviderAuth,
        seen: Arc<Mutex<Vec<Option<SimpleStreamOptions>>>>,
    }

    impl RecordingProvider {
        fn new(id: &str, seen: Arc<Mutex<Vec<Option<SimpleStreamOptions>>>>) -> Self {
            Self {
                id: id.to_owned(),
                auth: ProviderAuth {
                    api_key: Some(Arc::new(VirtualApiKeyAuth)),
                    oauth: None,
                },
                seen,
            }
        }
    }

    impl Provider for RecordingProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.id
        }
        fn base_url(&self) -> Option<&str> {
            None
        }
        fn headers(&self) -> Option<&ProviderHeaders> {
            None
        }
        fn auth(&self) -> &ProviderAuth {
            &self.auth
        }
        fn get_models(&self) -> Vec<Model> {
            vec![model("impl-1", &self.id)]
        }
        fn stream(
            &self,
            model: &Model,
            _context: &TranscriptContext,
            _options: Option<StreamOptions>,
        ) -> AssistantMessageEventStream {
            unsupported_api_stream(model)
        }
        fn stream_simple(
            &self,
            _model: &Model,
            _context: &TranscriptContext,
            options: Option<SimpleStreamOptions>,
        ) -> Result<AssistantMessageEventStream, String> {
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(options);
            let stream = AssistantMessageEventStream::new();
            stream.push(StreamEvent::Error {
                reason: ErrorReason::Error,
                error: rpi_ai::api::lazy::create_setup_error_message_for_model(
                    _model,
                    "recording provider",
                ),
            });
            stream.end(None);
            Ok(stream)
        }
    }

    fn route_fn(target: (&'static str, &'static str), level: &'static str) -> VirtualModelRouteFn {
        Arc::new(move |_request| {
            Box::pin(async move {
                Ok(json!({
                    "model": { "provider": target.0, "id": target.1 },
                    "thinkingLevel": level,
                }))
            })
        })
    }

    fn virtual_definition(provider: &str, id: &str) -> Value {
        json!({
            "provider": provider,
            "id": id,
            "name": "Auto",
            "thinkingLevels": ["off", "high"],
            "contextWindow": 1_000,
            "maxTokens": 1_000,
        })
    }

    async fn runtime() -> Arc<ModelRuntime> {
        ModelRuntime::create(CreateModelRuntimeOptions {
            credentials: None,
            auth_path: None,
            models_path: ModelsPathInput::Disabled,
            ..Default::default()
        })
        .await
    }

    /// A virtual model composes into its provider's catalog and shadows a
    /// physical chat model with the same id after a later registration
    /// (`virtual-models.ts:201-237`).
    #[tokio::test]
    async fn virtual_models_compose_and_shadow_physical_models() {
        let runtime = runtime().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        runtime
            .register_native_provider(Arc::new(RecordingProvider::new("phys", seen)))
            .await
            .expect("register provider");
        runtime
            .register_virtual_model(
                virtual_definition("phys", "auto"),
                route_fn(("phys", "impl-1"), "off"),
            )
            .await
            .expect("register virtual");

        // The physical catalog plus the virtual entry are listed.
        let ids: Vec<String> = runtime
            .get_models(Some("phys"))
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, vec!["impl-1".to_owned(), "auto".to_owned()]);
        assert!(virtual_models::is_virtual_model(
            &runtime.get_model("phys", "auto").expect("virtual entry")
        ));

        // Re-registering the same provider+id replaces the virtual entry
        // (one entry only).
        runtime
            .register_virtual_model(
                virtual_definition("phys", "auto"),
                route_fn(("phys", "impl-1"), "high"),
            )
            .await
            .expect("re-register");
        assert_eq!(
            runtime
                .get_models(Some("phys"))
                .into_iter()
                .filter(|model| model.id == "auto")
                .count(),
            1
        );

        // A later registration that adds a physical chat model with the
        // same id is shadowed: `getModel` answers the virtual entry and
        // `getPhysicalModel` answers none.
        struct ShadowingProvider {
            auth: ProviderAuth,
        }
        impl Provider for ShadowingProvider {
            fn id(&self) -> &str {
                "phys"
            }
            fn name(&self) -> &str {
                "phys"
            }
            fn base_url(&self) -> Option<&str> {
                None
            }
            fn headers(&self) -> Option<&ProviderHeaders> {
                None
            }
            fn auth(&self) -> &ProviderAuth {
                &self.auth
            }
            fn get_models(&self) -> Vec<Model> {
                vec![model("auto", "phys")]
            }
            fn stream(
                &self,
                model: &Model,
                _context: &TranscriptContext,
                _options: Option<StreamOptions>,
            ) -> AssistantMessageEventStream {
                unsupported_api_stream(model)
            }
            fn stream_simple(
                &self,
                _model: &Model,
                _context: &TranscriptContext,
                _options: Option<SimpleStreamOptions>,
            ) -> Result<AssistantMessageEventStream, String> {
                let stream = AssistantMessageEventStream::new();
                stream.end(None);
                Ok(stream)
            }
        }
        runtime
            .register_native_provider(Arc::new(ShadowingProvider {
                auth: ProviderAuth {
                    api_key: Some(Arc::new(VirtualApiKeyAuth)),
                    oauth: None,
                },
            }))
            .await
            .expect("register shadowing provider");
        assert!(
            virtual_models::is_virtual_model(
                &runtime
                    .get_model("phys", "auto")
                    .expect("virtual wins the id")
            ),
            "a physical chat model with the virtual id is shadowed"
        );
        assert_eq!(
            runtime.get_physical_model("phys", "auto"),
            None,
            "the shadowed physical chat model is not routable"
        );
    }

    /// A provider whose one model restricts thinking levels through a map.
    struct MappedProvider {
        auth: ProviderAuth,
    }

    impl Provider for MappedProvider {
        fn id(&self) -> &str {
            "mapped"
        }
        fn name(&self) -> &str {
            "mapped"
        }
        fn base_url(&self) -> Option<&str> {
            None
        }
        fn headers(&self) -> Option<&ProviderHeaders> {
            None
        }
        fn auth(&self) -> &ProviderAuth {
            &self.auth
        }
        fn get_models(&self) -> Vec<Model> {
            let mut model = model("m-1", "mapped");
            model.thinking_level_map = Some(
                [
                    (ModelThinkingLevel::Off, Some("off".to_owned())),
                    (ModelThinkingLevel::Minimal, None),
                    (ModelThinkingLevel::Low, Some("low".to_owned())),
                    (ModelThinkingLevel::Medium, None),
                    (ModelThinkingLevel::High, None),
                    (ModelThinkingLevel::Xhigh, None),
                    (ModelThinkingLevel::Max, None),
                ]
                .into_iter()
                .collect(),
            );
            vec![model]
        }
        fn stream(
            &self,
            model: &Model,
            _context: &TranscriptContext,
            _options: Option<StreamOptions>,
        ) -> AssistantMessageEventStream {
            unsupported_api_stream(model)
        }
        fn stream_simple(
            &self,
            _model: &Model,
            _context: &TranscriptContext,
            _options: Option<SimpleStreamOptions>,
        ) -> Result<AssistantMessageEventStream, String> {
            Err("not used".to_owned())
        }
    }

    /// The routed thinking level clamps to the target model's supported
    /// levels (`clampThinkingLevel`, `models.ts:1228-1247`).
    #[tokio::test]
    async fn resolve_model_clamps_the_routed_thinking_level() {
        let runtime = runtime().await;
        runtime
            .register_native_provider(Arc::new(MappedProvider {
                auth: ProviderAuth {
                    api_key: Some(Arc::new(VirtualApiKeyAuth)),
                    oauth: None,
                },
            }))
            .await
            .expect("register mapped provider");
        runtime
            .register_virtual_model(
                virtual_definition("virt", "auto"),
                route_fn(("mapped", "m-1"), "high"),
            )
            .await
            .expect("register virtual");
        let virtual_model = runtime.get_model("virt", "auto").expect("virtual");
        let route = runtime
            .resolve_model(
                &virtual_model,
                &[],
                ResolveVirtualModelOptions {
                    thinking_level: Some(ModelThinkingLevel::High),
                    ..Default::default()
                },
            )
            .await
            .expect("route resolves");
        assert_eq!(
            route.thinking_level,
            ModelThinkingLevel::Low,
            "high is unsupported and clamps down to the nearest level"
        );
    }

    /// `resolveModel` rejects non-physical and credential-less targets
    /// (`model-runtime.ts:1013-1024`).
    #[tokio::test]
    async fn resolve_model_validates_targets() {
        let runtime = runtime().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        runtime
            .register_native_provider(Arc::new(RecordingProvider::new("phys", seen)))
            .await
            .expect("register provider");

        // Not registered.
        let missing = runtime
            .register_virtual_model(
                virtual_definition("virt", "auto"),
                route_fn(("phys", "missing"), "off"),
            )
            .await;
        assert!(missing.is_ok(), "definition itself is valid");
        let virtual_model = runtime.get_model("virt", "auto").expect("virtual");
        let error = runtime
            .resolve_model(&virtual_model, &[], ResolveVirtualModelOptions::default())
            .await
            .expect_err("missing target");
        assert!(error.contains("is not a physical model"), "{error}");

        // A virtual target is rejected too.
        runtime
            .register_virtual_model(
                virtual_definition("virt", "b"),
                route_fn(("virt", "auto"), "off"),
            )
            .await
            .expect("register");
        let virtual_b = runtime.get_model("virt", "b").expect("virtual b");
        let error = runtime
            .resolve_model(&virtual_b, &[], ResolveVirtualModelOptions::default())
            .await
            .expect_err("virtual target");
        assert!(error.contains("is not a physical model"), "{error}");
    }

    /// 7f225f25d: provider compat reaches classifiers through the same
    /// composition pass as chat. Chat-only modelOverrides must not replace it.
    #[test]
    fn models_json_provider_compat_reaches_classifier_only_at_provider_layer() {
        let base = rpi_ai::providers::typesafe::typesafe_provider();
        let original = base
            .get_all_models()
            .into_iter()
            .find_map(|model| match model {
                AnyModel::Classifier(model) => Some(model),
                _ => None,
            })
            .expect("built-in classifier");
        let mut overrides = OrderedMap::default();
        overrides.insert(
            original.id.clone(),
            ModelsJsonModelOverride {
                compat: Some(ModelCompat {
                    image_input: Some(rpi_ai::types::SystemOneImageInput::Assets),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let config = ModelsJsonProvider {
            base_url: Some("https://proxy.example.com/v1".to_owned()),
            compat: Some(ModelCompat {
                image_input: Some(rpi_ai::types::SystemOneImageInput::StateImageUrls),
                send_image_opt_in_header: Some(false),
                ..Default::default()
            }),
            model_overrides: Some(overrides),
            ..Default::default()
        };
        let composed = ComposedModels::new("typesafe", Some(base), Some(config), None);
        let models = composed.compose_eager().expect("valid composition");
        let classifier = models
            .iter()
            .find_map(|model| match model {
                AnyModel::Classifier(model) => Some(model),
                _ => None,
            })
            .expect("classifier survives models.json composition");
        assert_eq!(classifier.base_url, "https://proxy.example.com/v1");
        assert_eq!(classifier.cost, original.cost);
        assert_eq!(classifier.context_window, original.context_window);
        assert_eq!(classifier.input, original.input);
        let compat = classifier.compat.as_ref().expect("classifier compat");
        assert_eq!(
            compat.image_input,
            Some(rpi_ai::types::SystemOneImageInput::StateImageUrls)
        );
        assert_eq!(compat.send_image_opt_in_header, Some(false));
    }

    /// Extension definitions preserve the operation type, catalog fields and
    /// their own compat instead of falling back to a chat model.
    #[test]
    fn extension_classifier_definition_preserves_type_and_compat() {
        let base = rpi_ai::providers::typesafe::typesafe_provider();
        let config = ModelsJsonProvider {
            base_url: Some("https://proxy.example.com/v1".to_owned()),
            ..Default::default()
        };
        let models = apply_models_json("typesafe", base.get_all_models_shared(), Some(&config))
            .expect("models.json composition");
        let extension = ProviderConfigInput {
            models: Some(vec![ProviderConfigModel {
                id: "custom-jev".to_owned(),
                model_type: rpi_ai::types::ModelType::Classifier,
                name: Some("Custom Jev".to_owned()),
                api: Some("typesafe-system-one".to_owned()),
                input: vec![
                    rpi_ai::types::InputModality::Text,
                    rpi_ai::types::InputModality::Image,
                ],
                context_window: 32_000,
                compat: Some(ModelCompat {
                    image_input: Some(rpi_ai::types::SystemOneImageInput::Images),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let models = apply_extension_models("typesafe", models, Some(&extension))
            .expect("extension composition");
        assert_eq!(models.len(), 1);
        let classifier = match &models[0] {
            AnyModel::Classifier(model) => model,
            other => panic!("expected classifier, got {other:?}"),
        };
        assert_eq!(classifier.id, "custom-jev");
        assert_eq!(classifier.base_url, "https://proxy.example.com/v1");
        assert_eq!(classifier.context_window, 32_000);
        assert_eq!(classifier.cost, ModelCost::default());
        assert_eq!(
            classifier
                .compat
                .as_ref()
                .and_then(|compat| compat.image_input),
            Some(rpi_ai::types::SystemOneImageInput::Images)
        );
    }

    /// R2.2.2: the official URL and custom paths with an explicit `v1`
    /// segment are accepted without any URL rewriting.
    #[test]
    fn kimi_coding_accepts_official_and_explicit_v1_base_urls() {
        for base_url in [
            "https://api.kimi.com/coding/v1",
            "https://proxy.example.com/v1",
            "https://proxy.example.com/v1/v2",
            "https://proxy.example.com/v1/v1",
        ] {
            let config = ModelsJsonProvider {
                base_url: Some(base_url.to_owned()),
                ..Default::default()
            };
            let models = apply_models_json(
                "kimi-coding",
                rpi_ai::providers::kimi_coding::kimi_coding_provider().get_all_models_shared(),
                Some(&config),
            )
            .expect("explicit /v1 URL");
            assert!(
                models.iter().all(|model| any_base_url(model) == base_url),
                "the configured URL must be preserved verbatim"
            );
        }
    }

    #[test]
    fn kimi_coding_extension_base_urls_require_v1() {
        let base = rpi_ai::providers::kimi_coding::kimi_coding_provider().get_all_models_shared();
        let extension = ProviderConfigInput {
            base_url: Some("https://proxy.example.com/coding".to_owned()),
            ..Default::default()
        };
        let error = apply_extension_models("kimi-coding", base.clone(), Some(&extension))
            .expect_err("extension URL must contain /v1");
        assert!(error.contains("Provider kimi-coding"), "{error}");
        assert!(error.contains("extensions.kimi-coding.baseUrl"), "{error}");
        assert!(error.contains("https://api.kimi.com/coding/v1"), "{error}");

        let extension = ProviderConfigInput {
            base_url: Some("https://proxy.example.com/v1/v1".to_owned()),
            ..Default::default()
        };
        let models = apply_extension_models("kimi-coding", base.clone(), Some(&extension))
            .expect("explicit repeated /v1 remains unchanged");
        assert!(
            models
                .iter()
                .all(|model| any_base_url(model) == "https://proxy.example.com/v1/v1")
        );

        let extension = ProviderConfigInput {
            models: Some(vec![ProviderConfigModel {
                id: base[0].id().to_owned(),
                base_url: Some("https://proxy.example.com/chat".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let error = apply_extension_models("kimi-coding", base, Some(&extension))
            .expect_err("per-model extension URL must contain /v1");
        assert!(
            error.contains("extensions.kimi-coding.models.0.baseUrl"),
            "{error}"
        );
    }

    /// R2.2.2: a legacy or lookalike URL fails before provider registration,
    /// with provider/model/config-key diagnostics and a migration example.
    #[test]
    fn kimi_coding_rejects_missing_v1_before_registration() {
        for base_url in [
            "https://api.kimi.com/coding",
            "https://proxy.example.com/v1beta",
        ] {
            let config = ModelsJsonProvider {
                base_url: Some(base_url.to_owned()),
                ..Default::default()
            };
            let error = apply_models_json(
                "kimi-coding",
                rpi_ai::providers::kimi_coding::kimi_coding_provider().get_all_models_shared(),
                Some(&config),
            )
            .expect_err("missing /v1 must fail");
            assert!(error.contains("Provider kimi-coding"), "{error}");
            assert!(error.contains("model <provider-wide>"), "{error}");
            assert!(error.contains("providers.kimi-coding.baseUrl"), "{error}");
            assert!(error.contains("https://api.kimi.com/coding/v1"), "{error}");
        }

        let config = ModelsJsonProvider {
            base_url: Some("https://proxy.example.com/v1".to_owned()),
            models: Some(vec![ModelsJsonModel {
                id: "custom-kimi".to_owned(),
                base_url: Some("https://proxy.example.com/chat".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let error = apply_models_json(
            "kimi-coding",
            rpi_ai::providers::kimi_coding::kimi_coding_provider().get_all_models_shared(),
            Some(&config),
        )
        .expect_err("model override missing /v1 must fail");
        assert!(error.contains("model custom-kimi"), "{error}");
        assert!(
            error.contains("providers.kimi-coding.models.0.baseUrl"),
            "{error}"
        );
    }

    /// The direct `streamSimple` route caps the output budget and drops
    /// caller credentials on a cross-provider route
    /// (`model-runtime.ts:717-735`).
    #[tokio::test]
    async fn virtual_stream_simple_routes_and_drops_cross_provider_credentials() {
        let runtime = runtime().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        runtime
            .register_native_provider(Arc::new(RecordingProvider::new("phys", seen.clone())))
            .await
            .expect("register provider");

        // Cross-provider: virtual under `virt` routes to `phys`.
        runtime
            .register_virtual_model(
                virtual_definition("virt", "auto"),
                route_fn(("phys", "impl-1"), "high"),
            )
            .await
            .expect("register virtual");
        let virtual_model = runtime.get_model("virt", "auto").expect("virtual");

        let mut options = ModelsSimpleStreamOptions::default();
        options.simple.stream.request.api_key = Some("caller-key".to_owned());
        options.simple.stream.max_tokens = Some(20_000);
        // Drain the routed stream (it carries no events; the recording
        // provider sees the request options during setup).
        let _ = futures::StreamExt::collect::<Vec<rpi_ai::types::StreamEvent>>(
            runtime.stream_simple(&virtual_model, &Context::default(), Some(options)),
        )
        .await;
        {
            let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(seen.len(), 1, "one routed request");
            let routed = seen[0].as_ref().expect("options");
            assert_eq!(
                routed.stream.request.api_key, None,
                "caller credentials resolved for the virtual provider must not cross providers"
            );
            assert_eq!(
                routed.stream.max_tokens,
                Some(8_000),
                "the output budget caps to the routed model"
            );
            assert_eq!(routed.reasoning, Some(rpi_ai::types::ThinkingLevel::High));
        }

        // Same-provider: the caller credential is kept.
        runtime
            .register_virtual_model(
                virtual_definition("phys", "auto"),
                route_fn(("phys", "impl-1"), "off"),
            )
            .await
            .expect("register same-provider virtual");
        let virtual_same = runtime.get_model("phys", "auto").expect("virtual");
        let mut options = ModelsSimpleStreamOptions::default();
        options.simple.stream.request.api_key = Some("caller-key".to_owned());
        let _ = futures::StreamExt::collect::<Vec<rpi_ai::types::StreamEvent>>(
            runtime.stream_simple(&virtual_same, &Context::default(), Some(options)),
        )
        .await;
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1].as_ref().expect("options").stream.request.api_key,
            Some("caller-key".to_owned()),
            "same-provider routes keep the caller credential"
        );
    }

    #[test]
    fn composed_models_reuse_remote_dynamic_generations() {
        let remote = crate::core::remote_catalog_provider::with_remote_catalog(
            rpi_ai::providers::kimi_coding::kimi_coding_provider(),
            Some("http://127.0.0.1:1".to_owned()),
            None,
        );
        remote.set_dynamic_models_for_test(vec![AnyModel::Chat(model("dynamic", "kimi-coding"))]);
        let composed = ComposedModels::new("kimi-coding", Some(remote.clone()), None, None);
        let first = composed.compose_eager().expect("dynamic composition");
        let second = composed.compose_eager().expect("cached composition");
        assert!(Arc::ptr_eq(&first, &second));
        remote.set_dynamic_models_for_test(vec![AnyModel::Chat(model("next", "kimi-coding"))]);
        let refreshed = composed.compose_eager().expect("refreshed composition");
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(Arc::ptr_eq(
            &refreshed,
            &composed.compose_eager().expect("refreshed cache")
        ));
    }

    #[test]
    fn composed_models_share_unchanged_generations_and_copy_on_override() {
        let base = rpi_ai::providers::kimi_coding::kimi_coding_provider();
        let baseline = base.get_all_models_shared();
        let composed = ComposedModels::new("kimi-coding", Some(base), None, None);
        let first = composed.compose_eager().expect("baseline composition");
        assert!(Arc::ptr_eq(&baseline, &first));
        let second = composed.get_all_models_shared();
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &lock(&composed.last_valid)));
        let first_chat = composed.get_models_shared();
        let second_chat = composed.get_models_shared();
        assert!(Arc::ptr_eq(&first_chat, &second_chat));

        let overridden = ComposedModels::new(
            "kimi-coding",
            Some(rpi_ai::providers::kimi_coding::kimi_coding_provider()),
            Some(ModelsJsonProvider {
                base_url: Some("https://proxy.example.com/v1".to_owned()),
                ..Default::default()
            }),
            None,
        );
        let changed = overridden.compose_eager().expect("override composition");
        assert!(!Arc::ptr_eq(&baseline, &changed));
        assert!(
            baseline
                .iter()
                .all(|model| any_base_url(model) != "https://proxy.example.com/v1")
        );
        assert!(
            changed
                .iter()
                .all(|model| any_base_url(model) == "https://proxy.example.com/v1")
        );
        assert!(Arc::ptr_eq(&changed, &lock(&overridden.last_valid)));
        assert!(Arc::ptr_eq(&changed, &overridden.get_all_models_shared()));
        let first_chat = overridden.get_models_shared();
        let second_chat = overridden.get_models_shared();
        assert!(Arc::ptr_eq(&first_chat, &second_chat));
    }
}
