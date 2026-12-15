//! Port of `packages/coding-agent/src/core/remote-catalog-provider.ts`
//! @ pi 0.82.1 (2efa728) — persisted pi.dev catalog overlay for static
//! built-in providers: ETag revalidation (If-None-Match), a 4-hour refresh
//! TTL, `generatedAt` freshness comparison against the built-in catalog, and
//! inflight dedup.
//!
//! Intentional differences (D-036):
//! - `getPiUserAgent` loses the `node/{version}` runtime component: the
//!   runtime is a native binary, so `rust` stands in (`pi-user-agent.ts`).
//! - `parseCatalog` drops entries that fail typed deserialization (upstream
//!   keeps them via an unchecked cast; unrepresentable fields are simply not
//!   carried — same precedent as D-032's radius sanitize).
//! - The 15s create/refresh timeout lives in [`crate::core::model_runtime`]
//!   and the `update --models` command (upstream applies it there too via
//!   `modelRefreshTimeoutMs` / the CLI AbortController); the provider honors
//!   the shared `signal` for every network step.
//! - The `catalogBaseUrl` default is `https://revpi.dev` (ADR-0009); settings/env
//!   configurability is T14 (ADR-0002 §8).

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rpi_ai::auth::{ModelsError, ModelsErrorCode};
use rpi_ai::models::{
    InflightRefresh, ModelsPublication, Provider, RefreshModelsContext, SharedChatProjection,
    SharedMerge, merge_any_models, merge_shared, now_millis, project_shared_chat_models,
};
use rpi_ai::models_store::ModelsStoreEntry;
use rpi_ai::types::{
    AnyModel, ApiKind, ImagesApiKind, Model, ProviderHeaders, SimpleStreamOptions, StreamOptions,
    TranscriptContext,
};
use rpi_ai::utils::event_stream::AssistantMessageEventStream;
use tokio_util::sync::CancellationToken;

use crate::config::VERSION;

/// `REMOTE_CATALOG_REFRESH_INTERVAL_MS` — 4 hours.
pub const REMOTE_CATALOG_REFRESH_INTERVAL_MS: i64 = 4 * 60 * 60 * 1000;

/// `DEFAULT_CATALOG_BASE_URL` (remote-catalog-provider.ts:5).
pub const DEFAULT_CATALOG_BASE_URL: &str = "https://revpi.dev";

/// Resolve the remote catalog base URL (ADR-0002 §8, T14-W6a):
/// `RPI_MODEL_CATALOG_URL` env > `modelCatalogUrl` setting >
/// [`DEFAULT_CATALOG_BASE_URL`]; the literal `off` disables the remote
/// catalog entirely (`None` — callers must not construct the overlay, so no
/// network request can occur). Rpi-specific: upstream has no override
/// (model-runtime.ts:69 `catalogBaseUrl` is an internal option only).
///
/// Wired at `ModelRuntime::create` (D-052): built-in providers are seeded
/// and wrapped per model-runtime.ts:144-150; the services layer passes the
/// `modelCatalogUrl` setting through `CreateModelRuntimeOptions`
/// `catalog_base_url`, env-only callers (SDK, `update --models`) resolve
/// here with `None`.
pub fn model_catalog_endpoint(settings_url: Option<&str>) -> Option<String> {
    crate::config::endpoint_from_env(
        crate::config::ENV_MODEL_CATALOG_URL,
        settings_url,
        DEFAULT_CATALOG_BASE_URL,
    )
}

/// `REMOTE_CATALOG_MODEL_TYPES` (remote-catalog-provider.ts:17-24 @
/// b4afdddf): model types this client can consume, sent as `?types=` so the
/// catalog server returns the full-type shard. A server that ignores the
/// parameter still returns the chat-only shard, which this client handles
/// unchanged.
pub const REMOTE_CATALOG_MODEL_TYPES: [&str; 3] = ["chat", "image", "classifier"];

/// `isSupportedModelType` (remote-catalog-provider.ts:26-33): entries with
/// an unknown/unsupported `type` are ignored.
fn is_supported_model_type(model: &serde_json::Value) -> bool {
    match model.get("type") {
        None => true,
        Some(serde_json::Value::String(model_type)) => {
            REMOTE_CATALOG_MODEL_TYPES.contains(&model_type.as_str())
        }
        Some(_) => false,
    }
}

/// `remoteModels` (remote-catalog-provider.ts:32-41): the stored overlay is
/// ignored when the local built-in catalog is newer or as-new (the
/// `generatedAt` comparison). Schema v6: the overlay carries every type.
fn remote_models(
    entry: Option<&ModelsStoreEntry>,
    local_generated_at: Option<i64>,
) -> Vec<AnyModel> {
    let Some(entry) = entry else {
        return Vec::new();
    };
    if let Some(local) = local_generated_at
        && entry.last_modified.is_none_or(|last| last <= local)
    {
        return Vec::new();
    }
    entry.models.clone()
}

/// `parseCatalog` (remote-catalog-provider.ts:18-33, v6): the catalog body
/// is an array of models, `{ "models": [...] }`, or a keyed object; entries
/// must be objects carrying `id`, an unknown `type` is ignored, and the
/// provider id is stamped onto every model. Schema v6 returns `AnyModel`
/// (chat/image/classifier).
fn parse_catalog(provider_id: &str, value: &serde_json::Value) -> Result<Vec<AnyModel>, String> {
    let entries: Vec<&serde_json::Value> = if let Some(array) = value.as_array() {
        array.iter().collect()
    } else if let Some(models) = value.get("models").and_then(serde_json::Value::as_array) {
        models.iter().collect()
    } else if value.is_object() {
        value
            .as_object()
            .map(|object| object.values().collect())
            .unwrap_or_default()
    } else {
        return Err(format!(
            "Invalid model catalog for provider \"{provider_id}\""
        ));
    };
    let mut models = Vec::new();
    for entry in entries {
        if !entry.is_object() || entry.get("id").is_none() {
            continue;
        }
        if !is_supported_model_type(entry) {
            continue;
        }
        if let Ok(mut model) = serde_json::from_value::<AnyModel>(entry.clone()) {
            model.set_provider(provider_id);
            models.push(model);
        }
        // Entries failing typed deserialization are dropped; upstream keeps
        // them through an unchecked cast (see module docs / D-036).
    }
    Ok(models)
}

/// `migrateOpenRouterChatImageApi` (remote-catalog-provider.ts @ a523974e3):
/// rewrite a saved/remote OpenRouter list from pi 1.7.0 or older, where
/// `openrouter-images` meant the chat-completions image API, to
/// `openrouter-chat-images`. `openrouter-images` now means `POST /images`, so
/// a stale list would send chat-only image models there until the next
/// network refresh (which print mode never runs). A list saved after the
/// rename always holds `openrouter-chat-images` models, so a list with
/// `openrouter-images` models but none of those is old.
pub fn migrate_openrouter_chat_image_api(models: &mut [AnyModel]) {
    if !models
        .iter()
        .any(|model| model.api().as_str() == ImagesApiKind::OPENROUTER_IMAGES)
    {
        return;
    }
    if models
        .iter()
        .any(|model| model.api().as_str() == ImagesApiKind::OPENROUTER_CHAT_IMAGES)
    {
        return;
    }
    for model in models.iter_mut() {
        if model.api().as_str() == ImagesApiKind::OPENROUTER_IMAGES {
            *model.api_mut() = ApiKind::from(ImagesApiKind::OPENROUTER_CHAT_IMAGES);
        }
    }
}

/// `encodeURIComponent` — every byte except unreserved characters.
pub(crate) fn encode_uri_component(value: &str) -> String {
    const UNRESERVED: &[char] = &['-', '_', '.', '!', '~', '*', '\'', '(', ')'];
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let ch = byte as char;
        if ch.is_ascii_alphanumeric() || UNRESERVED.contains(&ch) {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `getPiUserAgent` (utils/pi-user-agent.ts) — `pi/{version} ({platform};
/// {runtime}; {arch})` with the rpi naming (ADR-0001) and a `rust` runtime
/// marker (D-036).
fn rpi_user_agent() -> String {
    format!(
        "rpi/{VERSION} ({}; rust; {})",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// `Last-Modified` → Unix epoch milliseconds; `0` when absent/unparseable
/// (upstream `Date.parse` → `NaN` → `0`).
fn parse_last_modified(response: &reqwest::Response) -> i64 {
    let Some(value) = response.headers().get(reqwest::header::LAST_MODIFIED) else {
        return 0;
    };
    let Ok(value) = value.to_str() else {
        return 0;
    };
    match httpdate::parse_http_date(value) {
        Ok(time) => time
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// Add a persisted pi.dev catalog overlay to a static built-in provider
/// (`withRemoteCatalog`, remote-catalog-provider.ts:44-123). `None` base URL
/// uses [`DEFAULT_CATALOG_BASE_URL`]; `local_generated_at` is
/// `getBuiltinModelDataGeneratedAt()` — overlays older than the built-in
/// catalog are never published.
pub fn with_remote_catalog(
    provider: Arc<dyn Provider>,
    catalog_base_url: Option<String>,
    local_generated_at: Option<i64>,
) -> Arc<RemoteCatalogProvider> {
    Arc::new(RemoteCatalogProvider {
        inner: provider,
        catalog_base_url: catalog_base_url.unwrap_or_else(|| DEFAULT_CATALOG_BASE_URL.to_owned()),
        local_generated_at,
        dynamic_models: Arc::new(Mutex::new(Arc::from(Vec::new()))),
        merged_all_models: Mutex::new(None),
        chat_models: Mutex::new(None),
        inflight: InflightRefresh::new(),
    })
}

/// The remote-catalog overlay decorator: `get_models` merges the persisted
/// overlay over the inner provider's static catalog; `refresh_models`
/// restores/revalidates it against `{catalogBaseUrl}/api/models/providers/
/// {id}`.
pub struct RemoteCatalogProvider {
    inner: Arc<dyn Provider>,
    catalog_base_url: String,
    local_generated_at: Option<i64>,
    dynamic_models: Arc<Mutex<Arc<[AnyModel]>>>,
    merged_all_models: Mutex<Option<SharedMerge<AnyModel>>>,
    chat_models: Mutex<Option<SharedChatProjection>>,
    inflight: InflightRefresh,
}

impl RemoteCatalogProvider {
    /// The decorated static provider.
    pub fn inner(&self) -> &Arc<dyn Provider> {
        &self.inner
    }

    #[cfg(test)]
    pub(crate) fn set_dynamic_models_for_test(&self, models: Vec<AnyModel>) {
        *self
            .dynamic_models
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = models.into();
    }
}

impl Provider for RemoteCatalogProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn base_url(&self) -> Option<&str> {
        self.inner.base_url()
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.inner.headers()
    }

    fn auth(&self) -> &rpi_ai::auth::ProviderAuth {
        self.inner.auth()
    }

    fn get_models(&self) -> Vec<Model> {
        self.get_models_shared().to_vec()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        let all = self.get_all_models_shared();
        project_shared_chat_models(&self.chat_models, &all)
    }

    /// `getAllModels` (remote-catalog-provider.ts:64-68): every model type,
    /// keyed by `type\0id`.
    fn get_all_models(&self) -> Vec<AnyModel> {
        self.get_all_models_shared().to_vec()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        let dynamic = self
            .dynamic_models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let baseline = self.inner.get_all_models_shared();
        if dynamic.is_empty() {
            return baseline;
        }
        merge_shared(
            &self.merged_all_models,
            &baseline,
            &dynamic,
            merge_any_models,
        )
    }

    /// `refreshModels` (remote-catalog-provider.ts:55-121): restore the
    /// stored overlay, honor the 4-hour TTL, revalidate with the stored ETag
    /// (If-None-Match) and publish fetched catalogs only when they are newer
    /// than the built-in catalog (`generatedAt`).
    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
        let inner = self.inner.clone();
        let catalog_base_url = self.catalog_base_url.clone();
        let local_generated_at = self.local_generated_at;
        let dynamic_models = self.dynamic_models.clone();
        let inflight = &self.inflight;
        Some(Box::pin(async move {
            inflight
                .join_or_run(async move {
                    // The stored snapshot is already captured by the caller
                    // (models.ts:375-383 @ 4181f66) — no async read needed.
                    let stored = context.stored.clone();
                    {
                        let mut dynamic = dynamic_models.lock().unwrap_or_else(|e| e.into_inner());
                        *dynamic = remote_models(stored.as_ref(), local_generated_at)
                            .into_iter()
                            .filter(|model| model.provider() == inner.id())
                            .collect();
                    }

                    if !context.allow_network || context.signal.is_cancelled() {
                        return Ok(());
                    }
                    // The 4-hour freshness window (remote-catalog-provider.ts:
                    // 61-68): skip the network round-trip entirely unless
                    // forced.
                    let within_ttl = stored.as_ref().is_some_and(|stored| {
                        let Some(checked_at) = stored.checked_at else {
                            return false;
                        };
                        stored.last_modified.is_some()
                            && now_millis() - checked_at < REMOTE_CATALOG_REFRESH_INTERVAL_MS
                    });
                    if !context.force.unwrap_or(false) && within_ttl {
                        return Ok(());
                    }

                    // Only revalidate when a cached body backs the validator,
                    // so a 304 can never leave the overlay empty
                    // (remote-catalog-provider.ts:70-72).
                    let validator = stored
                        .as_ref()
                        .filter(|stored| !stored.models.is_empty())
                        .and_then(|stored| stored.etag.clone());
                    let url = catalog_url(&catalog_base_url, inner.id())?;
                    // Schema v6: request the full-type shard
                    // (remote-catalog-provider.ts:102).
                    let mut url = url;
                    url.query_pairs_mut()
                        .append_pair("types", &REMOTE_CATALOG_MODEL_TYPES.join(","));
                    // `fetchWithRetry` (46b53b995) wraps this management-plane
                    // GET; the factory rebuilds the request per attempt so
                    // headers are always set correctly.
                    let ua = rpi_user_agent();
                    let url_clone = url.clone();
                    let validator_clone = validator.clone();
                    let response = send_with_retry(
                        move || {
                            let url = url_clone.clone();
                            let ua = ua.clone();
                            let validator = validator_clone.clone();
                            Box::pin(async move {
                                let mut request = reqwest::Client::new()
                                    .get(url)
                                    .header(reqwest::header::ACCEPT, "application/json")
                                    .header(reqwest::header::USER_AGENT, ua);
                                if let Some(validator) = &validator {
                                    request =
                                        request.header(reqwest::header::IF_NONE_MATCH, validator);
                                }
                                request
                            })
                        },
                        Some(&context.signal),
                    )
                    .await?;
                    if context.signal.is_cancelled() {
                        return Ok(());
                    }
                    let checked_at = now_millis();

                    // Unchanged: dynamic_models already holds the stored
                    // overlay, so only the freshness window moves.
                    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
                        if let Some(stored) = &stored {
                            let entry = ModelsStoreEntry {
                                credential_fingerprint: None,
                                checked_at: Some(checked_at),
                                ..stored.clone()
                            };
                            context
                                .publish
                                .publish(ModelsPublication {
                                    persist: Some(Some(entry)),
                                    update: None,
                                })
                                .await?;
                        }
                        return Ok(());
                    }
                    let status = response.status();
                    if status == reqwest::StatusCode::NOT_FOUND
                        || status == reqwest::StatusCode::NOT_IMPLEMENTED
                    {
                        // Unavailable overlay: drop the validator so the next
                        // refresh re-downloads instead of 304-ing forever
                        // (remote-catalog-provider.ts:90-98).
                        let entry = ModelsStoreEntry {
                            credential_fingerprint: None,
                            models: stored
                                .as_ref()
                                .map(|stored| stored.models.clone())
                                .unwrap_or_default(),
                            last_modified: Some(0),
                            checked_at: Some(checked_at),
                            etag: None,
                        };
                        context
                            .publish
                            .publish(ModelsPublication {
                                persist: Some(Some(entry)),
                                update: None,
                            })
                            .await?;
                        return Ok(());
                    }
                    if !status.is_success() {
                        // Transient failure: the cached body and its
                        // validator stay valid, so keep the etag and let the
                        // next refresh revalidate instead of downloading the
                        // catalog (remote-catalog-provider.ts:99-104).
                        let entry = ModelsStoreEntry {
                            credential_fingerprint: None,
                            models: stored
                                .as_ref()
                                .map(|stored| stored.models.clone())
                                .unwrap_or_default(),
                            last_modified: stored.as_ref().and_then(|s| s.last_modified),
                            checked_at: Some(checked_at),
                            etag: stored.as_ref().and_then(|s| s.etag.clone()),
                        };
                        context
                            .publish
                            .publish(ModelsPublication {
                                persist: Some(Some(entry)),
                                update: None,
                            })
                            .await?;
                        return Err(ModelsError::new(
                            ModelsErrorCode::ModelSource,
                            format!("Model catalog request failed for {}: {status}", inner.id()),
                        ));
                    }

                    // Capture the validators before consuming the body
                    // (headers are available once the response arrives).
                    let last_modified = parse_last_modified(&response);
                    let etag = response
                        .headers()
                        .get(reqwest::header::ETAG)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let body: serde_json::Value = response.json().await.map_err(|error| {
                        ModelsError::with_cause(
                            ModelsErrorCode::ModelSource,
                            format!("Invalid model catalog from {catalog_base_url}"),
                            &error.to_string(),
                        )
                    })?;
                    let refreshed = parse_catalog(inner.id(), &body).map_err(|message| {
                        ModelsError::new(ModelsErrorCode::ModelSource, message)
                    })?;
                    if context.signal.is_cancelled() {
                        return Ok(());
                    }
                    let entry = ModelsStoreEntry {
                        credential_fingerprint: None,
                        models: refreshed,
                        last_modified: Some(last_modified),
                        checked_at: Some(checked_at),
                        etag,
                    };
                    let dynamic_models = dynamic_models.clone();
                    let overlay = remote_models(Some(&entry), local_generated_at);
                    context
                        .publish
                        .publish(ModelsPublication {
                            persist: Some(Some(entry)),
                            update: Some(Box::new(move || {
                                *dynamic_models.lock().unwrap_or_else(|e| e.into_inner()) =
                                    overlay.into();
                            })),
                        })
                        .await?;
                    Ok(())
                })
                .await
        }))
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.inner.stream_simple(model, context, options)
    }

    fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::AssistantImages>> {
        self.inner.generate_images(model, context, options)
    }

    fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::ClassifierResult>> {
        self.inner.classify(model, context, options)
    }

    fn image_generator(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderImageGenerator>> {
        self.inner.image_generator(api)
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderClassifier>> {
        self.inner.classifier(api)
    }
}

/// Observable source of the OpenRouter catalog currently exposed by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenRouterCatalogSource {
    BuiltIn,
    Cache,
    Network,
}

/// OpenRouter's personalized catalog decorator (withPersonalizedCatalog,
/// ee409a85f). A stored entry is restored only when its irreversible
/// credential fingerprint matches the effective key (R2.3.2).
pub struct OpenRouterCatalogProvider {
    inner: Arc<dyn Provider>,
    catalog_base_url: String,
    local_generated_at: Option<i64>,
    personal_models: Arc<Mutex<Arc<[AnyModel]>>>,
    chat_models: Mutex<Option<SharedChatProjection>>,
    source: Arc<Mutex<OpenRouterCatalogSource>>,
    inflight: InflightRefresh,
}

/// Wrap the built-in OpenRouter provider with remote + per-key catalog refresh.
pub fn with_openrouter_catalog(
    provider: Arc<dyn Provider>,
    catalog_base_url: Option<String>,
    local_generated_at: Option<i64>,
) -> Arc<OpenRouterCatalogProvider> {
    Arc::new(OpenRouterCatalogProvider {
        inner: provider,
        catalog_base_url: catalog_base_url.unwrap_or_else(|| DEFAULT_CATALOG_BASE_URL.to_owned()),
        local_generated_at,
        personal_models: Arc::new(Mutex::new(Arc::from(Vec::new()))),
        chat_models: Mutex::new(None),
        source: Arc::new(Mutex::new(OpenRouterCatalogSource::BuiltIn)),
        inflight: InflightRefresh::new(),
    })
}

impl OpenRouterCatalogProvider {
    pub fn inner(&self) -> &Arc<dyn Provider> {
        &self.inner
    }

    pub fn catalog_source(&self) -> OpenRouterCatalogSource {
        *self.source.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn current_models(&self) -> Vec<AnyModel> {
        self.current_models_shared().to_vec()
    }

    fn current_models_shared(&self) -> Arc<[AnyModel]> {
        let personal = self
            .personal_models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if personal.is_empty() {
            self.inner.get_all_models_shared()
        } else {
            personal
        }
    }
}

impl Provider for OpenRouterCatalogProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn base_url(&self) -> Option<&str> {
        self.inner.base_url()
    }

    fn headers(&self) -> Option<&ProviderHeaders> {
        self.inner.headers()
    }

    fn auth(&self) -> &rpi_ai::auth::ProviderAuth {
        self.inner.auth()
    }

    fn get_models(&self) -> Vec<Model> {
        self.get_models_shared().to_vec()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        let all = self.current_models_shared();
        project_shared_chat_models(&self.chat_models, &all)
    }

    fn get_all_models(&self) -> Vec<AnyModel> {
        self.current_models()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        self.current_models_shared()
    }

    fn filter_models(
        &self,
        models: Vec<Model>,
        credential: Option<&rpi_ai::auth::Credential>,
    ) -> Vec<Model> {
        self.inner.filter_models(models, credential)
    }

    fn filter_all_models(
        &self,
        models: Vec<AnyModel>,
        credential: Option<&rpi_ai::auth::Credential>,
    ) -> Vec<AnyModel> {
        self.inner.filter_all_models(models, credential)
    }

    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<BoxFuture<'_, Result<(), ModelsError>>> {
        let inner = self.inner.clone();
        let catalog_base_url = self.catalog_base_url.clone();
        let local_generated_at = self.local_generated_at;
        let personal_models = self.personal_models.clone();
        let source = self.source.clone();
        let inflight = &self.inflight;
        Some(Box::pin(async move {
            inflight
                .join_or_run(async move {
                    let fingerprint = rpi_ai::providers::openrouter::credential_fingerprint(
                        context.credential.as_ref(),
                    );
                    let mut restored = context
                        .stored
                        .as_ref()
                        .filter(|stored| {
                            fingerprint.is_some() && stored.credential_fingerprint == fingerprint
                        })
                        .map(|stored| {
                            stored
                                .models
                                .iter()
                                .filter(|model| model.provider() == inner.id())
                                .cloned()
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    migrate_openrouter_chat_image_api(&mut restored);
                    let restored_source = if restored.is_empty() {
                        OpenRouterCatalogSource::BuiltIn
                    } else {
                        OpenRouterCatalogSource::Cache
                    };
                    let restored_for_update: Arc<[AnyModel]> = restored.into();
                    let personal_for_update = personal_models.clone();
                    let source_for_update = source.clone();
                    let published = context
                        .publish
                        .publish(ModelsPublication {
                            persist: None,
                            update: Some(Box::new(move || {
                                *personal_for_update
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = restored_for_update;
                                *source_for_update.lock().unwrap_or_else(|e| e.into_inner()) =
                                    restored_source;
                            })),
                        })
                        .await?;
                    if !published || !context.allow_network || context.signal.is_cancelled() {
                        return Ok(());
                    }

                    let url = catalog_url(&catalog_base_url, inner.id())?;
                    let mut url = url;
                    url.query_pairs_mut()
                        .append_pair("types", &REMOTE_CATALOG_MODEL_TYPES.join(","));
                    let ua = rpi_user_agent();
                    let response = send_with_retry(
                        move || {
                            let url = url.clone();
                            let ua = ua.clone();
                            Box::pin(async move {
                                reqwest::Client::new()
                                    .get(url)
                                    .header(reqwest::header::ACCEPT, "application/json")
                                    .header(reqwest::header::USER_AGENT, ua)
                            })
                        },
                        Some(&context.signal),
                    )
                    .await?;
                    if context.signal.is_cancelled() {
                        return Ok(());
                    }
                    let status = response.status();
                    let mut remote = Vec::new();
                    if status != reqwest::StatusCode::NOT_FOUND
                        && status != reqwest::StatusCode::NOT_IMPLEMENTED
                    {
                        if !status.is_success() {
                            return Err(ModelsError::new(
                                ModelsErrorCode::ModelSource,
                                format!(
                                    "Model catalog request failed for {}: {status}",
                                    inner.id()
                                ),
                            ));
                        }
                        let last_modified = parse_last_modified(&response);
                        let body: serde_json::Value = response.json().await.map_err(|error| {
                            ModelsError::with_cause(
                                ModelsErrorCode::ModelSource,
                                format!("Invalid model catalog from {catalog_base_url}"),
                                &error.to_string(),
                            )
                        })?;
                        let catalog = parse_catalog(inner.id(), &body).map_err(|message| {
                            ModelsError::new(ModelsErrorCode::ModelSource, message)
                        })?;
                        if local_generated_at.is_none_or(|local| last_modified > local) {
                            remote = catalog;
                        }
                    }
                    migrate_openrouter_chat_image_api(&mut remote);
                    let merged = merge_any_models(&inner.get_all_models_shared(), &remote);
                    let personalized =
                        rpi_ai::providers::openrouter::personalize_openrouter_catalog(
                            &merged, &context,
                        )
                        .await?;
                    if context.signal.is_cancelled() {
                        return Ok(());
                    }
                    let entry = ModelsStoreEntry {
                        models: personalized.clone(),
                        checked_at: Some(now_millis()),
                        credential_fingerprint: fingerprint,
                        ..Default::default()
                    };
                    let next_source = if personalized.is_empty() {
                        OpenRouterCatalogSource::BuiltIn
                    } else {
                        OpenRouterCatalogSource::Network
                    };
                    let personal_for_update = personal_models.clone();
                    let source_for_update = source.clone();
                    context
                        .publish
                        .publish(ModelsPublication {
                            persist: Some(Some(entry)),
                            update: Some(Box::new(move || {
                                *personal_for_update
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = personalized.into();
                                *source_for_update.lock().unwrap_or_else(|e| e.into_inner()) =
                                    next_source;
                            })),
                        })
                        .await?;
                    Ok(())
                })
                .await
        }))
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        self.inner.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.inner.stream_simple(model, context, options)
    }

    fn generate_images(
        &self,
        model: &rpi_ai::types::ImageModel,
        context: &rpi_ai::types::ImagesContext,
        options: Option<&rpi_ai::types::ImagesOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::AssistantImages>> {
        self.inner.generate_images(model, context, options)
    }

    fn classify(
        &self,
        model: &rpi_ai::types::ClassifierModel,
        context: &rpi_ai::types::ClassifierContext,
        options: Option<&rpi_ai::types::ClassifierOptions>,
    ) -> Option<BoxFuture<'static, rpi_ai::types::ClassifierResult>> {
        self.inner.classify(model, context, options)
    }

    fn image_generator(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderImageGenerator>> {
        self.inner.image_generator(api)
    }

    fn classifier(&self, api: &str) -> Option<Arc<dyn rpi_ai::types::ProviderClassifier>> {
        self.inner.classifier(api)
    }
}

/// `new URL('/api/models/providers/{encodeURIComponent(id)}', base)`.
fn catalog_url(catalog_base_url: &str, provider_id: &str) -> Result<url::Url, ModelsError> {
    let encoded = encode_uri_component(provider_id);
    url::Url::parse(catalog_base_url)
        .map_err(|error| {
            ModelsError::with_cause(
                ModelsErrorCode::ModelSource,
                format!("Invalid catalog base URL {catalog_base_url}"),
                &error.to_string(),
            )
        })?
        .join(&format!("/api/models/providers/{encoded}"))
        .map_err(|error| {
            ModelsError::with_cause(
                ModelsErrorCode::ModelSource,
                format!("Invalid catalog base URL {catalog_base_url}"),
                &error.to_string(),
            )
        })
}

/// Send a management-plane GET with bounded retry
/// (`fetchWithRetry` — 46b53b995), racing against the caller's abort signal.
/// Transient transport failures and retryable status codes (408/425/429/5xx)
/// are retried up to twice; caller cancellation is terminal.
async fn send_with_retry<F, Fut>(
    build: F,
    signal: Option<&CancellationToken>,
) -> Result<reqwest::Response, ModelsError>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = reqwest::RequestBuilder>,
{
    // `REMOTE_CATALOG_ATTEMPT_TIMEOUT_MS = 4_000` (remote-catalog-provider.ts:7
    // @ df018b602, #8198): a hung pi.dev request aborts after 4 s per attempt
    // and the retry loop gets fresh attempts instead of eating the whole
    // refresh deadline in one hang.
    crate::utils::management_http::fetch_with_retry(
        build,
        signal,
        &crate::utils::management_http::FetchRetryOptions {
            attempt_timeout: Some(std::time::Duration::from_millis(4_000)),
            ..Default::default()
        },
    )
    .await
    .map_err(|error| {
        ModelsError::with_cause(
            ModelsErrorCode::ModelSource,
            "Model catalog request failed",
            &error,
        )
    })
}

#[cfg(test)]
mod tests {
    //! Port of `packages/coding-agent/test/remote-catalog-provider.test.ts`
    //! — the upstream `vi.spyOn(globalThis, "fetch", …)` becomes a scripted
    //! loopback HTTP server (no real network).

    use std::sync::Mutex;

    use rpi_ai::models::{PublishHandle, PublishShared, RefreshModelsContext};
    use rpi_ai::models_store::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn model(id: &str) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "api": "openai-completions", "provider": "test-provider",
            "baseUrl": "https://example.test/v1", "reasoning": false, "input": ["text"],
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0},
            "contextWindow": 1000, "maxTokens": 100
        }))
        .expect("model")
    }

    fn test_provider(
        catalog_base_url: &str,
        local_generated_at: Option<i64>,
    ) -> Arc<RemoteCatalogProvider> {
        let inner: Arc<dyn Provider> =
            rpi_ai::models::create_provider(rpi_ai::models::CreateProviderOptions {
                id: "test-provider".to_owned(),
                name: None,
                base_url: None,
                headers: None,
                auth: rpi_ai::auth::ProviderAuth {
                    api_key: Some(Arc::new(rpi_ai::auth::helpers::env_api_key_auth(
                        "Test API key",
                        &["RPI_TEST_REMOTE_CATALOG_KEY"],
                    ))),
                    oauth: None,
                },
                models: vec![model("static")],
                api: rpi_ai::models::ProviderApi::Single(Arc::new(
                    rpi_ai::api::openai_completions::OpenAiCompletions,
                )),
                ..Default::default()
            });
        with_remote_catalog(inner, Some(catalog_base_url.to_owned()), local_generated_at)
    }

    #[test]
    fn dynamic_catalog_reuses_and_retires_merged_generations() {
        let provider = test_provider("http://127.0.0.1:1", None);
        *provider
            .dynamic_models
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            vec![AnyModel::Chat(model("dynamic"))].into();
        let first = provider.get_all_models_shared();
        let second = provider.get_all_models_shared();
        assert!(Arc::ptr_eq(&first, &second));
        let first_chat = provider.get_models_shared();
        let second_chat = provider.get_models_shared();
        assert!(Arc::ptr_eq(&first_chat, &second_chat));
        assert_eq!(
            first_chat
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["static", "dynamic"]
        );
        let retired = Arc::downgrade(&first);

        *provider
            .dynamic_models
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            vec![AnyModel::Chat(model("next"))].into();
        let refreshed = provider.get_all_models_shared();
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(Arc::ptr_eq(&refreshed, &provider.get_all_models_shared()));
        let refreshed_chat = provider.get_models_shared();
        assert!(Arc::ptr_eq(&refreshed_chat, &provider.get_models_shared()));
        assert_eq!(
            refreshed_chat
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["static", "next"]
        );

        drop(first);
        drop(second);
        drop(first_chat);
        drop(second_chat);
        assert!(retired.upgrade().is_none());
    }

    #[test]
    fn dynamic_catalog_concurrent_readers_share_generations() {
        let provider = test_provider("http://127.0.0.1:1", None);
        provider.set_dynamic_models_for_test(vec![AnyModel::Chat(model("dynamic"))]);
        let expected_all = provider.get_all_models_shared();
        let expected_chat = provider.get_models_shared();
        let mut readers = Vec::new();
        for _ in 0..8 {
            let provider = provider.clone();
            let expected_all = expected_all.clone();
            let expected_chat = expected_chat.clone();
            readers.push(std::thread::spawn(move || {
                for _ in 0..32 {
                    assert!(Arc::ptr_eq(
                        &expected_all,
                        &provider.get_all_models_shared()
                    ));
                    assert!(Arc::ptr_eq(&expected_chat, &provider.get_models_shared()));
                }
            }));
        }
        for reader in readers {
            reader.join().expect("reader completes");
        }
    }

    async fn make_context(
        store: Arc<dyn ModelsStore>,
        allow_network: bool,
        force: bool,
    ) -> RefreshModelsContext {
        let stored = store.read("test-provider", None).await.unwrap_or(None);
        let signal = CancellationToken::new();
        let shared = Arc::new(PublishShared {
            provider_id: "test-provider".to_owned(),
            generation: 1,
            signal: signal.clone(),
            store: store.clone(),
            chain: Arc::new(tokio::sync::Mutex::new(None)),
            refresh_generations: Arc::new(std::sync::RwLock::new(
                [("test-provider".to_owned(), 1u64)].into(),
            )),
        });
        RefreshModelsContext {
            credential: None,
            stored,
            publish: PublishHandle { shared },
            allow_network,
            force: if allow_network { Some(force) } else { None },
            signal,
            base_url: None,
        }
    }

    async fn make_context_with_signal(
        store: Arc<dyn ModelsStore>,
        allow_network: bool,
        force: bool,
        signal: CancellationToken,
    ) -> RefreshModelsContext {
        let stored = store.read("test-provider", None).await.unwrap_or(None);
        let shared = Arc::new(PublishShared {
            provider_id: "test-provider".to_owned(),
            generation: 1,
            signal: signal.clone(),
            store: store.clone(),
            chain: Arc::new(tokio::sync::Mutex::new(None)),
            refresh_generations: Arc::new(std::sync::RwLock::new(
                [("test-provider".to_owned(), 1u64)].into(),
            )),
        });
        RefreshModelsContext {
            credential: None,
            stored,
            publish: PublishHandle { shared },
            allow_network,
            force: if allow_network { Some(force) } else { None },
            signal,
            base_url: None,
        }
    }

    async fn make_openrouter_context(
        store: Arc<dyn ModelsStore>,
        credential: Option<rpi_ai::auth::Credential>,
        allow_network: bool,
        base_url: Option<String>,
    ) -> RefreshModelsContext {
        let stored = store.read("openrouter", None).await.unwrap_or(None);
        let signal = CancellationToken::new();
        let shared = Arc::new(PublishShared {
            provider_id: "openrouter".to_owned(),
            generation: 1,
            signal: signal.clone(),
            store: store.clone(),
            chain: Arc::new(tokio::sync::Mutex::new(None)),
            refresh_generations: Arc::new(std::sync::RwLock::new(std::collections::HashMap::from(
                [("openrouter".to_owned(), 1)],
            ))),
        });
        RefreshModelsContext {
            credential,
            stored,
            publish: PublishHandle { shared },
            allow_network,
            force: if allow_network { Some(false) } else { None },
            signal,
            base_url,
        }
    }

    // ----- scripted loopback catalog server -----

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        path: String,
        if_none_match: Option<String>,
        user_agent: Option<String>,
    }

    #[derive(Clone)]
    struct ScriptedResponse {
        status: u16,
        body: String,
        headers: Vec<(String, String)>,
        delay: std::time::Duration,
    }

    impl ScriptedResponse {
        fn json(status: u16, body: serde_json::Value) -> Self {
            Self {
                status,
                body: body.to_string(),
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                delay: std::time::Duration::ZERO,
            }
        }

        fn with_headers(mut self, headers: Vec<(&str, &str)>) -> Self {
            self.headers = headers
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();
            self
        }
    }

    struct MockCatalogServer {
        url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl MockCatalogServer {
        async fn start(responses: Vec<ScriptedResponse>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let responses: Arc<Mutex<Vec<ScriptedResponse>>> = Arc::new(Mutex::new(responses));
            let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let handler_responses = responses;
            let handler_requests = requests.clone();
            tokio::spawn(async move {
                let shutdown = async move {
                    let _ = shutdown_rx.await;
                };
                tokio::pin!(shutdown);
                loop {
                    tokio::select! {
                        () = &mut shutdown => break,
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.expect("accept");
                            let responses = handler_responses.clone();
                            let requests = handler_requests.clone();
                            tokio::spawn(async move {
                                handle_connection(socket, responses, requests).await;
                            });
                        }
                    }
                }
            });
            Self {
                url: format!("http://{addr}"),
                requests,
                shutdown: Some(shutdown_tx),
            }
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }
    }

    impl Drop for MockCatalogServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
        }
    }

    async fn handle_connection(
        mut socket: tokio::net::TcpStream,
        responses: Arc<Mutex<Vec<ScriptedResponse>>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    ) {
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        let mut saw_head_end = false;
        while !saw_head_end {
            let read = match socket.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            head.extend_from_slice(&buf[..read]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                saw_head_end = true;
            }
        }
        let head_text = String::from_utf8_lossy(&head);
        let mut lines = head_text.split("\r\n");
        let path = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_owned();
        let mut if_none_match = None;
        let mut user_agent = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim().to_owned();
                match name.as_str() {
                    "if-none-match" => if_none_match = Some(value),
                    "user-agent" => user_agent = Some(value),
                    _ => {}
                }
            }
        }
        requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedRequest {
                path,
                if_none_match,
                user_agent,
            });

        let response = {
            let mut queue = responses.lock().unwrap_or_else(|e| e.into_inner());
            if queue.is_empty() {
                ScriptedResponse {
                    status: 500,
                    body: "unexpected request".to_owned(),
                    headers: Vec::new(),
                    delay: std::time::Duration::ZERO,
                }
            } else {
                queue.remove(0)
            }
        };
        if !response.delay.is_zero() {
            tokio::time::sleep(response.delay).await;
        }
        let reason = match response.status {
            200 => "OK",
            304 => "Not Modified",
            404 => "Not Found",
            429 => "Too Many Requests",
            501 => "Not Implemented",
            _ => "Internal Server Error",
        };
        let mut head_out = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.status,
            reason,
            response.body.len()
        );
        for (name, value) in &response.headers {
            head_out.push_str(&format!("{name}: {value}\r\n"));
        }
        head_out.push_str("\r\n");
        let _ = socket.write_all(head_out.as_bytes()).await;
        let _ = socket.write_all(response.body.as_bytes()).await;
        let _ = socket.flush().await;
    }

    // ----- tests -----

    #[tokio::test]
    async fn parses_keyed_catalogs_sends_ua_and_observes_ttl_and_force() {
        // Upstream: "parses keyed catalogs, sends version headers, observes
        // the refresh TTL, and supports forced refreshes" — 3 refreshes, 2
        // fetches (the second is inside the 4h TTL).
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({ "dynamic": model("dynamic") })),
            ScriptedResponse::json(200, serde_json::json!({ "dynamic": model("dynamic") })),
        ])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh");
        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh (ttl)");
        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("forced refresh");

        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "dynamic"]);
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        let ids: Vec<String> = stored
            .models
            .into_iter()
            .map(|m| m.id().to_owned())
            .collect();
        assert_eq!(ids, ["dynamic"]);
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].path,
            "/api/models/providers/test-provider?types=chat%2Cimage%2Cclassifier"
        );
        let ua = requests[0].user_agent.as_deref().expect("user-agent");
        assert!(
            ua.contains(&format!("rpi/{VERSION}")),
            "user-agent {ua} missing rpi/{VERSION}"
        );
    }

    #[tokio::test]
    async fn prefers_the_newer_of_generated_and_remote_catalogs() {
        // Upstream: "prefers the newer of the generated and remote catalogs"
        // — a remote catalog older than the built-in generatedAt never
        // reaches the overlay.
        let local_generated_at = 1_785_000_000_000i64; // fixed epoch millis
        let older = httpdate::fmt_http_date(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_millis((local_generated_at - 60_000) as u64),
        );
        let newer = httpdate::fmt_http_date(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_millis((local_generated_at + 60_000) as u64),
        );
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({ "old": model("old") }))
                .with_headers(vec![("last-modified", &older)]),
            ScriptedResponse::json(200, serde_json::json!({ "newer": model("newer") }))
                .with_headers(vec![("last-modified", &newer)]),
        ])
        .await;
        let provider = test_provider(&server.url, Some(local_generated_at));
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh");
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static"]);

        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("forced refresh");
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "newer"]);
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        assert_eq!(stored.last_modified, Some(local_generated_at + 60_000));
    }

    #[tokio::test]
    async fn revalidates_stored_catalog_with_etag_and_keeps_overlay_on_304() {
        // Upstream: "revalidates a stored catalog with its etag and keeps
        // the overlay on 304".
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({ "dynamic": model("dynamic") }))
                .with_headers(vec![("etag", "\"catalog-1\"")]),
            ScriptedResponse {
                status: 304,
                body: String::new(),
                headers: vec![("etag".to_owned(), "\"catalog-1\"".to_owned())],
                delay: std::time::Duration::ZERO,
            },
        ])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh");
        let requests = server.requests();
        assert_eq!(requests[0].if_none_match, None);
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        assert_eq!(stored.etag.as_deref(), Some("\"catalog-1\""));

        let checked_at = stored.checked_at;
        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("forced refresh");

        let requests = server.requests();
        assert_eq!(requests[1].if_none_match.as_deref(), Some("\"catalog-1\""));
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "dynamic"]);
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        let ids: Vec<String> = stored
            .models
            .into_iter()
            .map(|m| m.id().to_owned())
            .collect();
        assert_eq!(ids, ["dynamic"]);
        assert_eq!(stored.etag.as_deref(), Some("\"catalog-1\""));
        assert!(stored.checked_at >= checked_at);
    }

    #[tokio::test]
    async fn drops_stale_etag_when_overlay_becomes_unavailable() {
        // Upstream: "drops a stale etag when the overlay becomes
        // unavailable" (404/501).
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({ "dynamic": model("dynamic") }))
                .with_headers(vec![("etag", "\"catalog-1\"")]),
            ScriptedResponse {
                status: 501,
                body: "not implemented".to_owned(),
                headers: Vec::new(),
                delay: std::time::Duration::ZERO,
            },
        ])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh");
        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("501 resolves");

        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        // The validator is dropped so the next refresh re-downloads; the
        // cached body itself stays valid (remote-catalog-provider.ts:90-98).
        assert_eq!(stored.etag, None);
        assert_eq!(stored.last_modified, Some(0));
        assert_eq!(stored.models.len(), 1);
    }

    #[tokio::test]
    async fn keeps_etag_and_overlay_after_transient_failure() {
        // Upstream: "keeps the etag and overlay after a transient failure" —
        // 429 is a retryable status code, so fetchWithRetry (46b53b995)
        // exhausts the default 2 retries before propagating. The cached body
        // + etag survive, and the next refresh revalidates with
        // If-None-Match.
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({ "dynamic": model("dynamic") }))
                .with_headers(vec![("etag", "\"catalog-1\"")]),
            // fetchWithRetry: initial 429 + 2 retries = 3 consecutive 429s.
            ScriptedResponse::json(429, serde_json::json!({ "error": "rate limited" })),
            ScriptedResponse::json(429, serde_json::json!({ "error": "rate limited" })),
            ScriptedResponse::json(429, serde_json::json!({ "error": "rate limited" })),
            ScriptedResponse {
                status: 304,
                body: String::new(),
                headers: vec![("etag".to_owned(), "\"catalog-1\"".to_owned())],
                delay: std::time::Duration::ZERO,
            },
        ])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("refresh");
        let error = provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect_err("429 rejects after retries");
        assert!(error.message.contains("429"), "message: {}", error.message);

        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        assert_eq!(stored.etag.as_deref(), Some("\"catalog-1\""));
        let ids: Vec<String> = stored
            .models
            .into_iter()
            .map(|m| m.id().to_owned())
            .collect();
        assert_eq!(ids, ["dynamic"]);

        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("304 revalidation");
        assert_eq!(
            server.requests()[4].if_none_match.as_deref(),
            Some("\"catalog-1\"")
        );
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "dynamic"]);
    }

    #[tokio::test]
    async fn treats_unimplemented_routes_as_unavailable_overlay() {
        // Upstream: "treats unimplemented pi.dev catalog routes as an
        // unavailable overlay" — 501 resolves (no error) with an empty
        // persisted overlay.
        let server = MockCatalogServer::start(vec![ScriptedResponse {
            status: 501,
            body: "not implemented".to_owned(),
            headers: Vec::new(),
            delay: std::time::Duration::ZERO,
        }])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("501 resolves");
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static"]);
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        assert!(stored.models.is_empty());
        assert!(stored.checked_at.is_some());
    }

    #[tokio::test]
    async fn offline_refresh_restores_stored_overlay_without_network() {
        // `allowNetwork: false` restores the persisted overlay and never
        // fetches (models.ts:58-60 + remote-catalog-provider.ts:59-60).
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        store
            .write(
                "test-provider",
                ModelsStoreEntry {
                    models: vec![AnyModel::Chat(model("cached"))],
                    last_modified: Some(now_millis()),
                    checked_at: Some(now_millis()),
                    etag: Some("\"catalog-1\"".to_owned()),
                    credential_fingerprint: None,
                },
                None,
            )
            .await
            .expect("write");
        let provider = test_provider("http://catalog.invalid", None);
        provider
            .refresh_models(make_context(store, false, false).await)
            .expect("refresh")
            .await
            .expect("offline refresh");
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "cached"]);
    }

    /// R2.3.2: offline restoration is namespaced by the irreversible
    /// credential fingerprint; another key or no key falls back to built-in.
    #[tokio::test]
    async fn openrouter_offline_restore_requires_the_same_credential() {
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let credential = rpi_ai::auth::Credential::ApiKey(rpi_ai::auth::ApiKeyCredential {
            key: Some("sk-key-a".to_owned()),
            env: None,
        });
        let fingerprint = rpi_ai::providers::openrouter::credential_fingerprint(Some(&credential));
        let mut cached = model("cached-a");
        cached.provider = "openrouter".to_owned();
        store
            .write(
                "openrouter",
                ModelsStoreEntry {
                    models: vec![AnyModel::Chat(cached)],
                    credential_fingerprint: fingerprint,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("write");
        let provider = with_openrouter_catalog(
            rpi_ai::providers::openrouter::openrouter_provider(),
            Some("http://catalog.invalid".to_owned()),
            None,
        );
        provider
            .refresh_models(
                make_openrouter_context(store.clone(), Some(credential.clone()), false, None).await,
            )
            .expect("refresh")
            .await
            .expect("offline restore");
        assert_eq!(provider.catalog_source(), OpenRouterCatalogSource::Cache);
        assert!(
            provider
                .get_models()
                .iter()
                .any(|model| model.id == "cached-a")
        );

        let other = rpi_ai::auth::Credential::ApiKey(rpi_ai::auth::ApiKeyCredential {
            key: Some("sk-key-b".to_owned()),
            env: None,
        });
        provider
            .refresh_models(make_openrouter_context(store.clone(), Some(other), false, None).await)
            .expect("refresh")
            .await
            .expect("other key fallback");
        assert_eq!(provider.catalog_source(), OpenRouterCatalogSource::BuiltIn);
        assert!(
            !provider
                .get_models()
                .iter()
                .any(|model| model.id == "cached-a")
        );

        provider
            .refresh_models(make_openrouter_context(store, None, false, None).await)
            .expect("refresh")
            .await
            .expect("no key fallback");
        assert_eq!(provider.catalog_source(), OpenRouterCatalogSource::BuiltIn);
        assert!(
            !provider
                .get_models()
                .iter()
                .any(|model| model.id == "cached-a")
        );
    }

    /// R2.3.2: remote + per-key refresh persists the personalized result and
    /// restores it offline, rather than persisting the public overlay.
    #[tokio::test]
    async fn openrouter_network_refresh_persists_personalized_catalog() {
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!({"models": []})),
            ScriptedResponse::json(
                200,
                serde_json::json!({"data": [{
                    "id": "auto",
                    "top_provider": {"context_length": 123456, "max_completion_tokens": 789},
                    "pricing": {"prompt": "-1", "completion": "-1"}
                }]}),
            ),
        ])
        .await;
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let credential = rpi_ai::auth::Credential::ApiKey(rpi_ai::auth::ApiKeyCredential {
            key: Some("sk-key-a".to_owned()),
            env: None,
        });
        let provider = with_openrouter_catalog(
            rpi_ai::providers::openrouter::openrouter_provider(),
            Some(server.url.clone()),
            None,
        );
        provider
            .refresh_models(
                make_openrouter_context(
                    store.clone(),
                    Some(credential.clone()),
                    true,
                    Some(format!("{}/api/v1", server.url)),
                )
                .await,
            )
            .expect("refresh")
            .await
            .expect("network refresh");
        assert_eq!(provider.catalog_source(), OpenRouterCatalogSource::Network);
        let models = provider.get_models();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "auto");
        assert!(Arc::ptr_eq(
            &provider.get_models_shared(),
            &provider.get_models_shared()
        ));
        assert_eq!(models[0].context_window, 123_456);
        assert_eq!(models[0].max_tokens, 789);
        assert_eq!(models[0].cost.rates, Default::default());
        assert_eq!(server.requests().len(), 2);
        assert_eq!(server.requests()[1].path, "/api/v1/models/user");

        let stored = store
            .read("openrouter", None)
            .await
            .expect("read")
            .expect("personalized entry");
        assert_eq!(
            stored.credential_fingerprint,
            rpi_ai::providers::openrouter::credential_fingerprint(Some(&credential))
        );
        let offline = with_openrouter_catalog(
            rpi_ai::providers::openrouter::openrouter_provider(),
            Some("http://catalog.invalid".to_owned()),
            None,
        );
        offline
            .refresh_models(make_openrouter_context(store, Some(credential), false, None).await)
            .expect("refresh")
            .await
            .expect("offline restore");
        assert_eq!(offline.catalog_source(), OpenRouterCatalogSource::Cache);
        assert_eq!(offline.get_models()[0].id, "auto");
        assert_eq!(offline.get_models()[0].context_window, 123_456);
    }

    #[tokio::test]
    async fn inflight_refresh_dedups_concurrent_calls() {
        // Two concurrent refreshes share one fetch
        // (`inflightRefresh ??= …`, remote-catalog-provider.ts:56).
        let server = MockCatalogServer::start(vec![ScriptedResponse {
            status: 200,
            body: serde_json::json!({ "dynamic": model("dynamic") }).to_string(),
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            // Keep the fetch in flight so both callers overlap.
            delay: std::time::Duration::from_millis(150),
        }])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let ctx = make_context(store.clone(), true, false).await;
        let provider = Arc::new(provider);

        let provider_a = provider.clone();
        let ctx_a = ctx.clone();
        let a =
            tokio::spawn(async move { provider_a.refresh_models(ctx_a).expect("refresh").await });
        let provider_b = provider.clone();
        let b = tokio::spawn(async move { provider_b.refresh_models(ctx).expect("refresh").await });
        a.await.expect("a").expect("refresh a");
        b.await.expect("b").expect("refresh b");
        assert_eq!(server.requests().len(), 1);
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "dynamic"]);
    }

    #[tokio::test]
    async fn abort_during_fetch_rejects_and_skips_the_store_write() {
        // The shared signal aborts a slow catalog fetch; nothing is written
        // and the cached overlay stays put.
        let server = MockCatalogServer::start(vec![ScriptedResponse {
            status: 200,
            body: serde_json::json!({ "dynamic": model("dynamic") }).to_string(),
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            delay: std::time::Duration::from_secs(30),
        }])
        .await;
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        store
            .write(
                "test-provider",
                ModelsStoreEntry {
                    models: vec![AnyModel::Chat(model("cached"))],
                    last_modified: Some(now_millis()),
                    // Outside the 4h freshness window so the fetch runs.
                    checked_at: Some(now_millis() - REMOTE_CATALOG_REFRESH_INTERVAL_MS * 2),
                    etag: None,
                    credential_fingerprint: None,
                },
                None,
            )
            .await
            .expect("write");
        let provider = test_provider(&server.url, None);
        let token = tokio_util::sync::CancellationToken::new();
        let token_for_abort = token.clone();
        let abort = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            token_for_abort.cancel();
        });
        let result = provider
            .refresh_models(make_context_with_signal(store.clone(), true, true, token).await)
            .expect("refresh")
            .await;
        abort.await.expect("abort");
        assert!(result.is_err());
        let stored = store
            .read("test-provider", None)
            .await
            .expect("read")
            .expect("entry");
        let ids: Vec<String> = stored
            .models
            .into_iter()
            .map(|m| m.id().to_owned())
            .collect();
        assert_eq!(ids, ["cached"]);
    }

    #[tokio::test]
    async fn parses_array_and_models_object_catalogs() {
        // The other two accepted catalog shapes (remote-catalog-provider.ts:
        // 19-25): a bare array and `{ "models": [...] }`.
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(200, serde_json::json!([model("array-model")])),
            ScriptedResponse::json(
                200,
                serde_json::json!({ "models": [model("object-model")] }),
            ),
        ])
        .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());

        provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect("array catalog");
        provider
            .refresh_models(make_context(store.clone(), true, true).await)
            .expect("refresh")
            .await
            .expect("object catalog");
        let ids: Vec<String> = provider.get_models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["static", "object-model"]);
    }

    #[tokio::test]
    async fn invalid_catalog_shape_rejects() {
        let server =
            MockCatalogServer::start(vec![ScriptedResponse::json(200, serde_json::json!(42))])
                .await;
        let provider = test_provider(&server.url, None);
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let error = provider
            .refresh_models(make_context(store.clone(), true, false).await)
            .expect("refresh")
            .await
            .expect_err("invalid catalog");
        assert!(
            error
                .message
                .contains("Invalid model catalog for provider \"test-provider\""),
            "message: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn encode_uri_component_matches_encode_uri_component() {
        assert_eq!(encode_uri_component("test-provider"), "test-provider");
        assert_eq!(encode_uri_component("a b/c"), "a%20b%2Fc");
        assert_eq!(encode_uri_component("un~res'erved!*()"), "un~res'erved!*()");
        assert_eq!(encode_uri_component("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn remote_models_honors_generated_at() {
        let entry = ModelsStoreEntry {
            credential_fingerprint: None,
            models: vec![AnyModel::Chat(model("m"))],
            last_modified: Some(100),
            checked_at: None,
            etag: None,
        };
        // Newer remote catalog: overlay applies.
        assert_eq!(remote_models(Some(&entry), Some(50)).len(), 1);
        // Same-age remote catalog: overlay suppressed.
        assert!(remote_models(Some(&entry), Some(100)).is_empty());
        // Older remote catalog: overlay suppressed.
        assert!(remote_models(Some(&entry), Some(200)).is_empty());
        // Missing lastModified: overlay suppressed when generatedAt is known.
        let entry = ModelsStoreEntry {
            credential_fingerprint: None,
            last_modified: None,
            ..entry
        };
        assert!(remote_models(Some(&entry), Some(200)).is_empty());
        // No local generatedAt: overlay always applies.
        assert_eq!(remote_models(Some(&entry), None).len(), 1);
        assert!(remote_models(None, None).is_empty());
    }

    #[test]
    fn refresh_interval_constant_is_four_hours() {
        assert_eq!(REMOTE_CATALOG_REFRESH_INTERVAL_MS, 4 * 60 * 60 * 1000);
    }

    fn openrouter_image_model(id: &str, api: &str) -> AnyModel {
        serde_json::from_value(serde_json::json!({
            "type": "image",
            "id": id,
            "name": id,
            "api": api,
            "provider": "openrouter",
            "baseUrl": "https://openrouter.ai/api/v1",
            "input": ["text"],
            "output": ["image"],
            "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}
        }))
        .expect("image model")
    }

    #[test]
    fn migrate_openrouter_chat_image_api_rewrites_old_lists_once() {
        // Old list (only openrouter-images): rewritten.
        let mut old = vec![
            openrouter_image_model("old-image", "openrouter-images"),
            AnyModel::Chat({
                let mut model = model("chat");
                model.provider = "openrouter".to_owned();
                model
            }),
        ];
        migrate_openrouter_chat_image_api(&mut old);
        assert_eq!(old[0].api().as_str(), "openrouter-chat-images");
        assert_eq!(old[1].api().as_str(), "openai-completions");

        // Already-migrated list (holds openrouter-chat-images): idempotent.
        let mut migrated = vec![
            openrouter_image_model("new-image", "openrouter-chat-images"),
            openrouter_image_model("other-image", "openrouter-images"),
        ];
        migrate_openrouter_chat_image_api(&mut migrated);
        assert_eq!(migrated[0].api().as_str(), "openrouter-chat-images");
        assert_eq!(migrated[1].api().as_str(), "openrouter-images");

        // No openrouter-images entry: untouched.
        let mut plain = vec![AnyModel::Chat(model("chat"))];
        migrate_openrouter_chat_image_api(&mut plain);
        assert_eq!(plain[0].api().as_str(), "openai-completions");
    }

    #[tokio::test]
    async fn openrouter_offline_restore_migrates_saved_chat_image_api() {
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let credential = rpi_ai::auth::Credential::ApiKey(rpi_ai::auth::ApiKeyCredential {
            key: Some("sk-key-a".to_owned()),
            env: None,
        });
        let fingerprint = rpi_ai::providers::openrouter::credential_fingerprint(Some(&credential));
        store
            .write(
                "openrouter",
                ModelsStoreEntry {
                    models: vec![openrouter_image_model("old-image", "openrouter-images")],
                    credential_fingerprint: fingerprint,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("write");
        let provider = with_openrouter_catalog(
            rpi_ai::providers::openrouter::openrouter_provider(),
            Some("http://catalog.invalid".to_owned()),
            None,
        );
        provider
            .refresh_models(
                make_openrouter_context(store.clone(), Some(credential.clone()), false, None).await,
            )
            .expect("refresh")
            .await
            .expect("offline restore");
        let models = provider.get_all_models();
        let restored = models
            .iter()
            .find(|model| model.id() == "old-image")
            .expect("restored image model");
        assert_eq!(restored.api().as_str(), "openrouter-chat-images");
        assert!(
            models
                .iter()
                .all(|model| model.api().as_str() != "openrouter-images")
        );

        // Second offline restore over the migrated store is idempotent.
        provider
            .refresh_models(make_openrouter_context(store, Some(credential), false, None).await)
            .expect("refresh")
            .await
            .expect("idempotent restore");
        let models = provider.get_all_models();
        assert_eq!(
            models
                .iter()
                .find(|model| model.id() == "old-image")
                .map(|model| model.api().as_str().to_owned()),
            Some("openrouter-chat-images".to_owned())
        );
    }

    #[tokio::test]
    async fn openrouter_remote_catalog_migrates_old_chat_image_api() {
        let server = MockCatalogServer::start(vec![
            ScriptedResponse::json(
                200,
                serde_json::json!({"models": [{
                    "type": "image",
                    "id": "remote-old-image",
                    "name": "Remote Old Image",
                    "api": "openrouter-images",
                    "provider": "openrouter",
                    "baseUrl": "https://openrouter.ai/api/v1",
                    "input": ["text"],
                    "output": ["image"],
                    "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0}
                }]}),
            ),
            // personalizeOpenRouterCatalog GET /models/user: 401 keeps the catalog.
            ScriptedResponse::json(401, serde_json::json!({})),
        ])
        .await;
        let store: Arc<dyn ModelsStore> = Arc::new(InMemoryModelsStore::new());
        let credential = rpi_ai::auth::Credential::ApiKey(rpi_ai::auth::ApiKeyCredential {
            key: Some("sk-key-a".to_owned()),
            env: None,
        });
        let provider = with_openrouter_catalog(
            rpi_ai::providers::openrouter::openrouter_provider(),
            Some(server.url.clone()),
            None,
        );
        provider
            .refresh_models(
                make_openrouter_context(store, Some(credential), true, Some(server.url.clone()))
                    .await,
            )
            .expect("refresh")
            .await
            .expect("network refresh");
        let models = provider.get_all_models();
        let remote = models
            .iter()
            .find(|model| model.id() == "remote-old-image")
            .expect("remote image model");
        assert_eq!(remote.api().as_str(), "openrouter-chat-images");
    }

    // ---- T14-W6a: catalog endpoint resolution (ADR-0002 §8) ----

    /// Read-only env use: no test writes `RPI_MODEL_CATALOG_URL` (the
    /// env-override logic is covered by the pure
    /// [`crate::config::resolve_endpoint`] tests).
    #[test]
    fn model_catalog_endpoint_defaults_and_settings_override() {
        assert_eq!(
            crate::config::ENV_MODEL_CATALOG_URL,
            "RPI_MODEL_CATALOG_URL"
        );
        assert_eq!(
            model_catalog_endpoint(None).as_deref(),
            Some(DEFAULT_CATALOG_BASE_URL)
        );
        assert_eq!(
            model_catalog_endpoint(Some("https://mirror.test")).as_deref(),
            Some("https://mirror.test")
        );
        // Settings `off` disables the endpoint.
        assert_eq!(model_catalog_endpoint(Some("off")), None);
    }
}
