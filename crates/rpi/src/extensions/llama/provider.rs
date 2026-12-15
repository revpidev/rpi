//! Port of `packages/coding-agent/src/extensions/llama/provider.ts`
//! @ pi 0.82.1 (2efa728).
//!
//! `createLlamaProvider` — the dynamic `"llama.cpp"` provider plus its
//! api-key auth (login/check/resolve). Streams delegate to the
//! openai-completions adapter (`rpi_ai::api::openai_completions::
//! OpenAiCompletions`), the Rust counterpart of upstream's
//! `stream`/`streamSimple` from `@earendil-works/pi-ai/compat`; no new
//! public surface in rpi-ai was needed.
//!
//! Intentional differences:
//! - `create_llama_provider` builds a controller around a concrete
//!   [`LlamaProvider`] (the `Provider` trait impl) with a `set_catalog`
//!   method — upstream returns `{ provider, setCatalog }` closures.
//! - Errors from URL normalization surface as [`LlamaError`] mapped into
//!   `ModelsError` on the auth/refresh paths (upstream lets them throw).
//! - The provider-level `baseUrl` is computed at construction; the
//!   `DEFAULT_LLAMA_SERVER_URL` constant is valid, so the fallback keeps the
//!   literal concatenation the normalize step would produce.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};

use rpi_ai::api::openai_completions::OpenAiCompletions;
use rpi_ai::api::typesafe_system_one::{TYPESAFE_SYSTEM_ONE_API, typesafe_system_one_api};
use rpi_ai::auth::{
    ApiKeyAuth, ApiKeyCredential, AuthCheck, AuthContext, AuthInteraction, AuthPrompt, AuthResult,
    AuthType, Credential, ModelAuth, ModelsError, ModelsErrorCode, ProviderAuth,
};
use rpi_ai::models::{Provider, ProviderStreams, RefreshModelsContext, now_millis};
use rpi_ai::models_store::ModelsStoreEntry;
use rpi_ai::types::{
    AnyModel, ApiKind, ClassifierModel, InputModality, MaxTokensField, Model, ModelCompat,
    ModelType, ProviderClassifier, ProviderEnv, SimpleStreamOptions, StreamOptions,
    TranscriptContext,
};
use rpi_ai::utils::event_stream::AssistantMessageEventStream;
use tokio_util::sync::CancellationToken;

use super::client::{
    LlamaClient, LlamaError, LlamaModelInfo, LlamaModelStatusValue, llama_inference_url,
    normalize_llama_server_url,
};

/// `LLAMA_PROVIDER_ID` (provider.ts:13).
pub const LLAMA_PROVIDER_ID: &str = "llama.cpp";

/// `DEFAULT_LLAMA_SERVER_URL` (provider.ts:25 @ fb0fe823): the llama-server
/// default port (9931 since #12001; 8080 before).
pub const DEFAULT_LLAMA_SERVER_URL: &str = "http://127.0.0.1:9931";

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}

fn auth_error(error: LlamaError) -> ModelsError {
    ModelsError::new(ModelsErrorCode::Auth, error.message)
}

/// `credentialServerUrl(credential)` (provider.ts:15-18).
fn credential_server_url(
    credential: Option<&ApiKeyCredential>,
) -> Result<Option<String>, LlamaError> {
    let Some(value) = credential
        .and_then(|credential| credential.env.as_ref())
        .and_then(|env| env.get("LLAMA_BASE_URL"))
    else {
        return Ok(None);
    };
    if value.trim().is_empty() {
        return Ok(None);
    }
    normalize_llama_server_url(value).map(Some)
}

/// `resolveServerUrl(ctx, credential)` (provider.ts:20-26).
async fn resolve_server_url(
    ctx: &dyn AuthContext,
    credential: Option<&ApiKeyCredential>,
) -> Result<Option<String>, LlamaError> {
    let configured = match credential_server_url(credential)? {
        Some(server_url) => Some(server_url),
        None => ctx
            .env("LLAMA_BASE_URL")
            .await
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
    };
    match configured {
        Some(value) => normalize_llama_server_url(&value).map(Some),
        None => Ok(None),
    }
}

/// `toPiModel(model, serverUrl)` (provider.ts:28-51).
/// `modelIsSelectable` (provider.ts:29-37 @ dcd461925): loaded and sleeping
/// presets are directly routable (requests wake sleeping models); unloaded
/// presets are routable only when the llama.cpp router autoloads on first
/// use (`models_autoload`).
fn model_is_selectable(model: &LlamaModelInfo, router_autoload: bool) -> bool {
    if model.status.value == LlamaModelStatusValue::LOADED {
        return true;
    }
    // llama.cpp reports idle-slept models as "sleeping"; requests wake them
    // automatically.
    if model.status.value == LlamaModelStatusValue::SLEEPING {
        return true;
    }
    // Unloaded presets are routable only when llama.cpp router autoload can
    // load them on first use.
    router_autoload
        && model.status.value == LlamaModelStatusValue::UNLOADED
        && !model.status.failed
        && model.source.as_deref() == Some("preset")
}

/// `routerAutoloadEnabled` (provider.ts:39-50 @ dcd461925): probe `/props`
/// only when the catalog has unloaded preset candidates; probe failures
/// read as disabled.
pub(crate) async fn router_autoload_enabled(
    client: &crate::extensions::llama::client::LlamaClient,
    catalog: &[LlamaModelInfo],
    signal: &CancellationToken,
) -> bool {
    let has_candidates = catalog.iter().any(|model| {
        model.status.value == LlamaModelStatusValue::UNLOADED
            && model.source.as_deref() == Some("preset")
    });
    if !has_candidates {
        return false;
    }
    match client.props(Some(signal)).await {
        Ok(props) => props.models_autoload == Some(true),
        Err(_) => false,
    }
}

/// Whether llama.cpp reports a native decision model. Since llama.cpp 0.6.0,
/// `GET /models` lists `decisions` in `architecture.output_modalities` for
/// these models, including unloaded and sleeping ones. Older servers report
/// `["text"]` or omit `architecture`, so their models are treated as chat
/// models (R2.4.3 ①, provider.ts:78-88 @ f6127a1bf).
fn is_decision_model(model: &LlamaModelInfo) -> bool {
    model.architecture.as_ref().is_some_and(|architecture| {
        architecture
            .output_modalities
            .iter()
            .any(|modality| modality == "decisions")
    })
}

/// Decision-only models cannot generate text and are not listed for chat
/// (provider.ts:91-94).
fn is_chat_model(model: &LlamaModelInfo) -> bool {
    !is_decision_model(model)
        || model.architecture.as_ref().is_some_and(|architecture| {
            architecture
                .output_modalities
                .iter()
                .any(|modality| modality == "text")
        })
}

/// `contextWindowOf(model, cachedContextWindow?)` (provider.ts:72-79): the
/// runtime `n_ctx` wins, `n_ctx_train` fills in, 128000 otherwise. The
/// upstream `configuredContextWindow` probe (`--ctx-size`/`-c`/`-ctx` args)
/// and the refreshed-catalog `cachedContextWindow` fallback remain the
/// v0.1.4 shape difference (V17-16 §7.3); chat and classifier entries share
/// this one computation.
fn context_window_of(model: &LlamaModelInfo) -> u32 {
    let reported_context_window = model
        .meta
        .as_ref()
        .and_then(|meta| meta.n_ctx)
        .or_else(|| model.meta.as_ref().and_then(|meta| meta.n_ctx_train));
    reported_context_window
        .filter(|window| *window > 0)
        .and_then(|window| u32::try_from(window).ok())
        .unwrap_or(128_000)
}

/// `toPiClassifierModel` (provider.ts:96-112): a llama.cpp model used as a
/// classifier. Decision models answer natively through llama.cpp's System
/// One endpoint (`/v1/systemone`), so their base URL is the inference URL
/// (`{server}/v1`) and the `typesafe-system-one` transport appends
/// `/systemone`. The upstream chat-model label-probability fallback
/// classifier is not ported ([N/A-struct], ADR-0034 decision 6 / V17-16).
fn to_rpi_classifier_model(
    model: &LlamaModelInfo,
    server_url: &str,
) -> Result<ClassifierModel, LlamaError> {
    Ok(ClassifierModel {
        model_type: ModelType::Classifier,
        id: model.id.clone(),
        name: model.id.clone(),
        api: ApiKind::from(TYPESAFE_SYSTEM_ONE_API),
        provider: LLAMA_PROVIDER_ID.to_owned(),
        base_url: llama_inference_url(server_url)?,
        input: vec![InputModality::Text],
        input_limits: None,
        cost: rpi_ai::types::ModelCost::default(),
        context_window: context_window_of(model),
        headers: None,
        compat: None,
        rank: None,
        label: None,
    })
}

fn to_rpi_model(model: &LlamaModelInfo, server_url: &str) -> Result<Model, LlamaError> {
    let context_window = context_window_of(model);
    let mut input = vec![InputModality::Text];
    if model
        .architecture
        .as_ref()
        .map(|architecture| &architecture.input_modalities)
        .is_some_and(|modalities| modalities.iter().any(|modality| modality == "image"))
    {
        input.push(InputModality::Image);
    }
    Ok(Model {
        id: model.id.clone(),
        name: model.id.clone(),
        api: ApiKind::from(ApiKind::OPENAI_COMPLETIONS),
        provider: LLAMA_PROVIDER_ID.to_owned(),
        base_url: llama_inference_url(server_url)?,
        reasoning: false,
        thinking_level_map: None,
        input,
        input_limits: None,
        cost: rpi_ai::types::ModelCost::default(),
        prompt_cache: None,
        context_window,
        max_tokens: context_window,
        headers: None,
        compat: Some(Box::new(ModelCompat {
            supports_store: Some(false),
            supports_developer_role: Some(false),
            supports_reasoning_effort: Some(false),
            // 0c32e83a3 (#7258): llama-server supports
            // `stream_options.include_usage` since b2b6b55a59 (Sep 2025); any
            // server new enough for router mode sends the final usage chunk.
            supports_usage_in_streaming: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            supports_strict_mode: Some(false),
            ..Default::default()
        })),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        rank: None,
        label: None,
    })
}

/// `setCatalog(catalog, serverUrl, options?)` options bag
/// (provider.ts:127-129).
#[derive(Debug, Clone, Copy, Default)]
pub struct LlamaSetCatalogOptions {
    /// `routerAutoload` (provider.ts:44): the llama.cpp router's
    /// `models_autoload` capability — when true, unloaded presets stay
    /// selectable (the router loads them on first use).
    pub router_autoload: bool,
}

struct LlamaCatalogGeneration {
    models: Arc<[Model]>,
    classifiers: Arc<[ClassifierModel]>,
    all_models: OnceLock<Arc<[AnyModel]>>,
}

impl LlamaCatalogGeneration {
    fn new(models: Vec<Model>, classifiers: Vec<ClassifierModel>) -> Self {
        Self {
            models: models.into(),
            classifiers: classifiers.into(),
            all_models: OnceLock::new(),
        }
    }

    fn empty() -> Self {
        Self::new(Vec::new(), Vec::new())
    }

    fn all_models(&self) -> Arc<[AnyModel]> {
        self.all_models
            .get_or_init(|| {
                let mut all: Vec<AnyModel> =
                    self.models.iter().cloned().map(AnyModel::Chat).collect();
                all.extend(self.classifiers.iter().cloned().map(AnyModel::Classifier));
                all.into()
            })
            .clone()
    }
}

/// `LlamaProvider` — the `Provider` implementation behind
/// `createLlamaProvider` (provider.ts:58-131).
pub struct LlamaProvider {
    catalog: Mutex<LlamaCatalogGeneration>,
    base_url: String,
    auth: ProviderAuth,
    api: Arc<dyn ProviderStreams>,
}

impl LlamaProvider {
    fn new() -> Self {
        LlamaProvider {
            catalog: Mutex::new(LlamaCatalogGeneration::empty()),
            // `DEFAULT_LLAMA_SERVER_URL` is a valid http URL, so the fallback
            // is exactly what `llamaInferenceUrl` would produce.
            base_url: llama_inference_url(DEFAULT_LLAMA_SERVER_URL)
                .unwrap_or_else(|_| format!("{DEFAULT_LLAMA_SERVER_URL}/v1")),
            auth: ProviderAuth {
                api_key: Some(Arc::new(LlamaApiKeyAuth)),
                oauth: None,
            },
            api: Arc::new(OpenAiCompletions),
        }
    }

    /// `setCatalog` (provider.ts:172-180 @ f6127a1bf): entries selectable
    /// via [`model_is_selectable`] are published — loaded and sleeping
    /// always; unloaded presets when the router autoloads. Chat entries skip
    /// decision-only models (`isChatModel`, provider.ts:93-94); decision
    /// models additionally become `typesafe-system-one` classifier entries
    /// (`classifiers = selectable.map(toPiClassifierModel)` restricted to
    /// the decision arm; the chat-model fallback classifier is not ported).
    pub fn set_catalog(
        &self,
        catalog: &[LlamaModelInfo],
        server_url: &str,
        options: LlamaSetCatalogOptions,
    ) -> Result<(), LlamaError> {
        let mut models = Vec::new();
        let mut classifiers = Vec::new();
        for model in catalog {
            if !model_is_selectable(model, options.router_autoload) {
                continue;
            }
            if is_chat_model(model) {
                models.push(to_rpi_model(model, server_url)?);
            }
            if is_decision_model(model) {
                classifiers.push(to_rpi_classifier_model(model, server_url)?);
            }
        }
        *lock(&self.catalog) = LlamaCatalogGeneration::new(models, classifiers);
        Ok(())
    }
}

impl Provider for LlamaProvider {
    fn id(&self) -> &str {
        LLAMA_PROVIDER_ID
    }

    fn name(&self) -> &str {
        "llama.cpp"
    }

    fn base_url(&self) -> Option<&str> {
        Some(&self.base_url)
    }

    fn headers(&self) -> Option<&rpi_ai::types::ProviderHeaders> {
        None
    }

    fn auth(&self) -> &ProviderAuth {
        &self.auth
    }

    fn get_models(&self) -> Vec<Model> {
        self.get_models_shared().to_vec()
    }

    fn get_models_shared(&self) -> Arc<[Model]> {
        lock(&self.catalog).models.clone()
    }

    /// `getAllModels: () => [...models, ...classifiers]` (provider.ts:230 @
    /// f6127a1bf): chat entries first, then the decision classifier entries.
    fn get_all_models(&self) -> Vec<AnyModel> {
        self.get_all_models_shared().to_vec()
    }

    fn get_all_models_shared(&self) -> Arc<[AnyModel]> {
        lock(&self.catalog).all_models()
    }

    /// The classifier implementation behind this provider's entries
    /// (`models.ts` provider classifiers registry): the decision models use
    /// the shared `typesafe-system-one` transport, which appends
    /// `/systemone` to the entry's inference base URL.
    fn classifier(&self, api: &str) -> Option<Arc<dyn ProviderClassifier>> {
        (api == TYPESAFE_SYSTEM_ONE_API).then(typesafe_system_one_api)
    }

    /// `refreshModels` (provider.ts:113-128): restore the stored catalog,
    /// then — when network access is allowed, not cancelled, the credential
    /// is an api-key credential and it carries a `LLAMA_BASE_URL` — fetch
    /// the router catalog and persist it.
    fn refresh_models(
        &self,
        context: RefreshModelsContext,
    ) -> Option<Pin<Box<dyn Future<Output = Result<(), ModelsError>> + Send + '_>>> {
        let this = self;
        Some(Box::pin(async move {
            // The stored snapshot is already captured by the caller
            // (models.ts:375-383 @ 4181f66) — no async read needed.
            let stored = context.stored.clone();
            if let Some(stored) = &stored {
                let models = stored
                    .models
                    .iter()
                    .filter_map(AnyModel::as_chat)
                    .filter(|model| {
                        model.provider == LLAMA_PROVIDER_ID
                            && model.api.as_str() == ApiKind::OPENAI_COMPLETIONS
                    })
                    .cloned()
                    .collect();
                // `restoredClassifiers = stored.filter(isLlamaClassifierModel)`
                // (provider.ts:239): only this provider's decision
                // classifiers are restored — the chat-model fallback
                // classifier arm is not ported.
                let classifiers = stored
                    .models
                    .iter()
                    .filter_map(|model| match model {
                        AnyModel::Classifier(classifier) => Some(classifier),
                        _ => None,
                    })
                    .filter(|model| {
                        model.provider == LLAMA_PROVIDER_ID
                            && model.api.as_str() == TYPESAFE_SYSTEM_ONE_API
                    })
                    .cloned()
                    .collect();
                *lock(&this.catalog) = LlamaCatalogGeneration::new(models, classifiers);
            }

            let network_allowed = context.allow_network
                && !context.signal.is_cancelled()
                && matches!(context.credential.as_ref(), Some(Credential::ApiKey(_)));
            if !network_allowed {
                return Ok(());
            }
            let Some(Credential::ApiKey(credential)) = context.credential.as_ref() else {
                return Ok(());
            };
            let Some(server_url) = credential_server_url(Some(credential)).map_err(auth_error)?
            else {
                return Ok(());
            };
            let client =
                LlamaClient::new(&server_url, credential.key.as_deref()).map_err(auth_error)?;
            let catalog = client
                .list(false, Some(&context.signal))
                .await
                .map_err(auth_error)?;
            let router_autoload = router_autoload_enabled(&client, &catalog, &context.signal).await;
            this.set_catalog(
                &catalog,
                &server_url,
                LlamaSetCatalogOptions { router_autoload },
            )
            .map_err(auth_error)?;
            if !context.signal.is_cancelled() {
                let published = lock(&this.catalog).all_models().to_vec();
                context
                    .publish
                    .publish(rpi_ai::models::ModelsPublication {
                        persist: Some(Some(ModelsStoreEntry {
                            models: published,
                            last_modified: None,
                            checked_at: Some(now_millis()),
                            etag: None,
                            credential_fingerprint: None,
                        })),
                        update: None,
                    })
                    .await?;
            }
            Ok(())
        }))
    }

    fn stream(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<StreamOptions>,
    ) -> AssistantMessageEventStream {
        self.api.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &TranscriptContext,
        options: Option<SimpleStreamOptions>,
    ) -> Result<AssistantMessageEventStream, String> {
        self.api.stream_simple(model, context, options)
    }
}

/// `auth.apiKey` of the llama provider (provider.ts:70-110).
struct LlamaApiKeyAuth;

#[async_trait::async_trait]
impl ApiKeyAuth for LlamaApiKeyAuth {
    fn name(&self) -> &str {
        "llama.cpp server"
    }

    fn supports_login(&self) -> bool {
        true
    }

    /// `login` (provider.ts:72-92): prompt for the server URL (placeholder
    /// `$LLAMA_BASE_URL` or the default), then an optional API key; verify
    /// by listing the router catalog; return the credential with the
    /// normalized URL in `env.LLAMA_BASE_URL`.
    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
    ) -> Result<ApiKeyCredential, ModelsError> {
        let fallback = std::env::var("LLAMA_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_LLAMA_SERVER_URL.to_owned());
        let entered = interaction
            .prompt(AuthPrompt::Text {
                message: "llama.cpp server URL".to_owned(),
                placeholder: Some(fallback.clone()),
                signal: interaction.signal(),
            })
            .await?;
        let entered = entered.trim();
        let server_url = normalize_llama_server_url(if entered.is_empty() {
            &fallback
        } else {
            entered
        })
        .map_err(auth_error)?;
        let api_key = interaction
            .prompt(AuthPrompt::Secret {
                message: "API key (optional)".to_owned(),
                placeholder: None,
                signal: interaction.signal(),
            })
            .await?;
        let api_key = api_key.trim();
        let key = (!api_key.is_empty()).then(|| api_key.to_owned());
        let client = LlamaClient::new(&server_url, key.as_deref()).map_err(auth_error)?;
        let signal = interaction.signal();
        client
            .list(false, signal.as_ref())
            .await
            .map_err(auth_error)?;
        Ok(ApiKeyCredential {
            key,
            env: Some(ProviderEnv::from([(
                "LLAMA_BASE_URL".to_owned(),
                server_url,
            )])),
        })
    }

    /// `check` (provider.ts:94-99).
    async fn check(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthCheck>, ModelsError> {
        if resolve_server_url(ctx, credential)
            .await
            .map_err(auth_error)?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(AuthCheck {
            source: Some(if credential.is_some() {
                "stored credential".to_owned()
            } else {
                "LLAMA_BASE_URL".to_owned()
            }),
            kind: AuthType::ApiKey,
        }))
    }

    /// `resolve` (provider.ts:100-109).
    async fn resolve(
        &self,
        ctx: &dyn AuthContext,
        credential: Option<&ApiKeyCredential>,
    ) -> Result<Option<AuthResult>, ModelsError> {
        let Some(server_url) = resolve_server_url(ctx, credential)
            .await
            .map_err(auth_error)?
        else {
            return Ok(None);
        };
        let api_key = credential
            .and_then(|credential| credential.key.clone())
            .or(ctx.env("LLAMA_API_KEY").await)
            .unwrap_or_else(|| "local".to_owned());
        let mut env = ProviderEnv::new();
        if let Some(credential_env) = credential.and_then(|credential| credential.env.clone()) {
            env.extend(credential_env);
        }
        env.insert("LLAMA_BASE_URL".to_owned(), server_url.clone());
        Ok(Some(AuthResult {
            auth: ModelAuth {
                api_key: Some(api_key),
                headers: None,
                base_url: Some(llama_inference_url(&server_url).map_err(auth_error)?),
            },
            env: Some(env),
            source: Some(if credential.is_some() {
                "stored credential".to_owned()
            } else {
                "LLAMA_BASE_URL".to_owned()
            }),
        }))
    }
}

/// `LlamaProviderController` (provider.ts:53-56, 133): the provider plus its
/// `setCatalog` controller.
#[derive(Clone)]
pub struct LlamaProviderController {
    provider: Arc<LlamaProvider>,
}

impl LlamaProviderController {
    /// The provider as the trait object to register with
    /// `ModelRuntime::register_native_provider`.
    pub fn provider(&self) -> Arc<dyn Provider> {
        self.provider.clone()
    }

    /// `setCatalog`.
    pub fn set_catalog(
        &self,
        catalog: &[LlamaModelInfo],
        server_url: &str,
        options: LlamaSetCatalogOptions,
    ) -> Result<(), LlamaError> {
        self.provider.set_catalog(catalog, server_url, options)
    }
}

/// `createLlamaProvider()` (provider.ts:58).
pub fn create_llama_provider() -> LlamaProviderController {
    LlamaProviderController {
        provider: Arc::new(LlamaProvider::new()),
    }
}

/// The process-wide controller behind the built-in hidden extension
/// (extensions/index.ts: the single `llama.cpp` entry in
/// `builtInExtensions`). Upstream creates the provider inside the extension
/// factory and closes over it; rpi's registration seam
/// (`create_agent_session_services`) and the `/llama` command handler share
/// this instance instead (D-047).
pub fn shared_llama_provider() -> LlamaProviderController {
    static SHARED: std::sync::OnceLock<LlamaProviderController> = std::sync::OnceLock::new();
    SHARED.get_or_init(create_llama_provider).clone()
}

#[cfg(test)]
mod tests {
    use super::super::client::{LlamaArchitecture, LlamaModelMeta, LlamaModelStatusValue};
    use super::*;

    fn model_info(id: &str, status: &str) -> LlamaModelInfo {
        LlamaModelInfo {
            id: id.to_owned(),
            status: super::super::client::LlamaModelStatus {
                value: status.to_owned(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Upstream: "exposes only loaded models with router metadata"
    /// (llama-extension.test.ts).
    #[test]
    fn exposes_only_loaded_models_with_router_metadata() {
        let controller = create_llama_provider();
        let mut loaded = model_info("loaded", LlamaModelStatusValue::LOADED);
        loaded.status.args = vec![
            "llama-server".to_owned(),
            "--n-gpu-layers".to_owned(),
            "999".to_owned(),
        ];
        loaded.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned(), "image".to_owned()],
            output_modalities: Vec::new(),
        });
        loaded.meta = Some(LlamaModelMeta {
            n_ctx: Some(65536),
            n_ctx_train: Some(131072),
            ..Default::default()
        });
        controller
            .set_catalog(
                &[
                    loaded,
                    model_info("unloaded", LlamaModelStatusValue::UNLOADED),
                    model_info("loading", LlamaModelStatusValue::LOADING),
                ],
                "http://localhost:8080",
                LlamaSetCatalogOptions::default(),
            )
            .expect("set catalog");

        let models = controller.provider().get_models();
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model.id, "loaded");
        assert_eq!(model.provider, LLAMA_PROVIDER_ID);
        assert_eq!(model.api.as_str(), "openai-completions");
        assert_eq!(model.base_url, "http://localhost:8080/v1");
        assert_eq!(model.context_window, 65536);
        assert_eq!(model.max_tokens, 65536);
        assert_eq!(model.input, vec![InputModality::Text, InputModality::Image]);
        let compat = model.compat.as_ref().expect("compat");
        assert_eq!(compat.supports_store, Some(false));
        assert_eq!(compat.supports_developer_role, Some(false));
        assert_eq!(compat.supports_reasoning_effort, Some(false));
        // 0c32e83a3: llama.cpp streams usage since llama-server b2b6b55a59.
        assert_eq!(compat.supports_usage_in_streaming, Some(true));
        assert_eq!(compat.supports_strict_mode, Some(false));
        assert_eq!(compat.max_tokens_field, Some(MaxTokensField::MaxTokens));
    }

    /// V14-13 FR-F R4/R2（dcd461925）：sleeping 模型始终可选；unloaded
    /// preset 仅在 router autoload 开启时可选；失败/非 preset 项不可选。
    #[test]
    fn selectable_statuses_cover_sleeping_and_autoload_presets() {
        let controller = create_llama_provider();
        let mut unloaded_preset = model_info("preset-a", LlamaModelStatusValue::UNLOADED);
        unloaded_preset.source = Some("preset".to_owned());
        let mut failed_preset = model_info("preset-bad", LlamaModelStatusValue::UNLOADED);
        failed_preset.source = Some("preset".to_owned());
        failed_preset.status.failed = true;
        let mut non_preset = model_info("hf-model", LlamaModelStatusValue::UNLOADED);
        non_preset.source = Some("huggingface".to_owned());
        let catalog = vec![
            model_info("sleeping", LlamaModelStatusValue::SLEEPING),
            unloaded_preset.clone(),
            failed_preset,
            non_preset,
        ];

        // Without autoload: only sleeping.
        controller
            .set_catalog(
                &catalog,
                "http://localhost:8080",
                LlamaSetCatalogOptions::default(),
            )
            .expect("set catalog");
        let models = controller.provider().get_models();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["sleeping"]);

        // With router autoload: sleeping + the clean preset.
        controller
            .set_catalog(
                &catalog,
                "http://localhost:8080",
                LlamaSetCatalogOptions {
                    router_autoload: true,
                },
            )
            .expect("set catalog");
        let models = controller.provider().get_models();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, vec!["sleeping", "preset-a"]);
    }

    /// R2.4.3 ① (f6127a1bf #10382): llama.cpp reports native decision models
    /// via `architecture.output_modalities` containing `decisions`; they
    /// cannot generate text and are not listed for chat. A decision model
    /// that also outputs text stays chat; servers without the metadata keep
    /// every model listed as chat.
    #[test]
    fn decision_models_are_not_listed_for_chat() {
        let controller = create_llama_provider();
        let mut decision_only = model_info("lev", LlamaModelStatusValue::LOADED);
        decision_only.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned()],
        });
        let mut decision_text = model_info("kev", LlamaModelStatusValue::LOADED);
        decision_text.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned(), "text".to_owned()],
        });
        let mut legacy = model_info("legacy", LlamaModelStatusValue::LOADED);
        legacy.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["text".to_owned()],
        });
        let no_architecture = model_info("bare", LlamaModelStatusValue::LOADED);

        controller
            .set_catalog(
                &[decision_only, decision_text, legacy, no_architecture],
                "http://localhost:8080",
                LlamaSetCatalogOptions::default(),
            )
            .expect("set catalog");
        let models = controller.provider().get_models();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["kev", "legacy", "bare"],
            "decision-only models must not be listed for chat"
        );
    }

    /// `toPiModel` context fallback (provider.ts:29-30): missing/zero
    /// reported context falls back to 128000; `n_ctx_train` fills in for a
    /// missing `n_ctx`.
    #[test]
    fn to_rpi_model_context_window_fallbacks() {
        let mut model = model_info("m", LlamaModelStatusValue::LOADED);
        let converted = to_rpi_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(converted.context_window, 128_000);

        model.meta = Some(LlamaModelMeta {
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let converted = to_rpi_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(converted.context_window, 8192);

        model.meta = Some(LlamaModelMeta {
            n_ctx: Some(0),
            ..Default::default()
        });
        let converted = to_rpi_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(converted.context_window, 128_000);
    }

    /// V17-16 FR-A/FR-B (R2.4.3 ②, provider.ts:96-112/172-180/230): decision
    /// models become `typesafe-system-one` classifier entries whose base URL
    /// is the inference URL (`{server}/v1`, so the transport requests
    /// `/v1/systemone`); chat entries are unchanged and `get_all_models`
    /// exposes chat + classifiers in catalog order.
    #[test]
    fn decision_models_become_system_one_classifier_entries() {
        let controller = create_llama_provider();
        let mut decision_only = model_info("lev", LlamaModelStatusValue::LOADED);
        decision_only.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned()],
        });
        decision_only.meta = Some(LlamaModelMeta {
            n_ctx: Some(65536),
            ..Default::default()
        });
        let mut decision_text = model_info("kev", LlamaModelStatusValue::LOADED);
        decision_text.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned(), "text".to_owned()],
        });
        let mut legacy = model_info("legacy", LlamaModelStatusValue::LOADED);
        legacy.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["text".to_owned()],
        });
        let no_architecture = model_info("bare", LlamaModelStatusValue::LOADED);
        let mut unloaded_decision = model_info("off", LlamaModelStatusValue::UNLOADED);
        unloaded_decision.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned()],
        });

        controller
            .set_catalog(
                &[
                    decision_only,
                    decision_text,
                    legacy,
                    no_architecture,
                    unloaded_decision,
                ],
                "http://localhost:8080",
                LlamaSetCatalogOptions::default(),
            )
            .expect("set catalog");

        // Chat list: V17-01 semantics unchanged (decision-only excluded).
        let chat_models = controller.provider().get_models();
        let chat_ids: Vec<&str> = chat_models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(chat_ids, vec!["kev", "legacy", "bare"]);

        // All models: chat first, then the selectable decision classifiers.
        let all = controller.provider().get_all_models();
        let shared = controller.provider().get_all_models_shared();
        assert!(Arc::ptr_eq(
            &shared,
            &controller.provider().get_all_models_shared()
        ));
        assert_eq!(shared.as_ref(), all.as_slice());
        let types: Vec<ModelType> = all.iter().map(AnyModel::model_type).collect();
        assert_eq!(
            types,
            vec![
                ModelType::Chat,
                ModelType::Chat,
                ModelType::Chat,
                ModelType::Classifier,
                ModelType::Classifier,
            ]
        );
        let classifier_ids: Vec<&str> = all
            .iter()
            .filter_map(|model| match model {
                AnyModel::Classifier(classifier) => Some(classifier.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            classifier_ids,
            vec!["lev", "kev"],
            "unselectable unloaded decision models stay out"
        );

        let Some(AnyModel::Classifier(lev)) = all.iter().find(|model| model.id() == "lev") else {
            panic!("lev classifier")
        };
        assert_eq!(lev.model_type, ModelType::Classifier);
        assert_eq!(lev.api.as_str(), TYPESAFE_SYSTEM_ONE_API);
        assert_eq!(lev.provider, LLAMA_PROVIDER_ID);
        assert_eq!(
            lev.base_url, "http://localhost:8080/v1",
            "inference URL: the transport appends /systemone"
        );
        assert_eq!(lev.input, vec![InputModality::Text]);
        assert_eq!(lev.cost, rpi_ai::types::ModelCost::default());
        assert_eq!(lev.context_window, 65536);

        // The registry hook resolves the shared transport for this api.
        let provider = controller.provider();
        assert!(provider.classifier(TYPESAFE_SYSTEM_ONE_API).is_some());
        assert!(provider.classifier("other-classifier").is_none());
    }

    /// V17-16 FR-A R1/R2: classifier context windows share the chat
    /// computation (`contextWindowOf`, provider.ts:72-79).
    #[test]
    fn to_rpi_classifier_model_context_window_matches_chat() {
        let mut model = model_info("m", LlamaModelStatusValue::LOADED);
        let classifier = to_rpi_classifier_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(classifier.context_window, 128_000);

        model.meta = Some(LlamaModelMeta {
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let classifier = to_rpi_classifier_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(classifier.context_window, 8192);

        model.meta = Some(LlamaModelMeta {
            n_ctx: Some(4096),
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let classifier = to_rpi_classifier_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(classifier.context_window, 4096);
        let chat = to_rpi_model(&model, "http://localhost:8080").expect("convert");
        assert_eq!(classifier.context_window, chat.context_window);
    }

    struct StaticAuthContext {
        vars: std::collections::HashMap<String, String>,
    }

    #[async_trait::async_trait]
    impl AuthContext for StaticAuthContext {
        async fn env(&self, name: &str) -> Option<String> {
            self.vars.get(name).cloned()
        }

        async fn file_exists(&self, _path: &str) -> bool {
            false
        }
    }

    /// Upstream: "stays dormant until configured…" — the `check`/`resolve`
    /// half (the login half needs a loopback server and lives in
    /// `tests/llama_extension.rs`).
    #[tokio::test]
    async fn stays_dormant_until_configured() {
        let controller = create_llama_provider();
        let auth = controller
            .provider()
            .auth()
            .api_key
            .clone()
            .expect("api key auth");
        let empty = StaticAuthContext {
            vars: Default::default(),
        };
        assert!(auth.check(&empty, None).await.expect("check").is_none());
        assert!(auth.resolve(&empty, None).await.expect("resolve").is_none());

        // LLAMA_BASE_URL env configures without a stored credential.
        let with_env = StaticAuthContext {
            vars: std::collections::HashMap::from([(
                "LLAMA_BASE_URL".to_owned(),
                "http://127.0.0.1:8080/v1/".to_owned(),
            )]),
        };
        let check = auth.check(&with_env, None).await.expect("check");
        assert_eq!(
            check.and_then(|check| check.source).as_deref(),
            Some("LLAMA_BASE_URL")
        );
        let resolved = auth
            .resolve(&with_env, None)
            .await
            .expect("resolve")
            .expect("configured");
        assert_eq!(
            resolved.auth.base_url.as_deref(),
            Some("http://127.0.0.1:8080/v1")
        );
        // No key anywhere: the llama.cpp router default is "local"
        // (provider.ts:103).
        assert_eq!(resolved.auth.api_key.as_deref(), Some("local"));
        assert_eq!(resolved.source.as_deref(), Some("LLAMA_BASE_URL"));
    }

    /// `resolve` precedence (provider.ts:100-109): stored credential wins;
    /// `LLAMA_API_KEY` fills a keyless credential.
    #[tokio::test]
    async fn resolve_merges_credential_and_environment() {
        let controller = create_llama_provider();
        let auth = controller
            .provider()
            .auth()
            .api_key
            .clone()
            .expect("api key auth");
        let with_key = StaticAuthContext {
            vars: std::collections::HashMap::from([(
                "LLAMA_API_KEY".to_owned(),
                "env-key".to_owned(),
            )]),
        };
        let credential = ApiKeyCredential {
            key: None,
            env: Some(ProviderEnv::from([(
                "LLAMA_BASE_URL".to_owned(),
                "http://10.0.0.2:9000".to_owned(),
            )])),
        };
        let resolved = auth
            .resolve(&with_key, Some(&credential))
            .await
            .expect("resolve")
            .expect("configured");
        assert_eq!(resolved.auth.api_key.as_deref(), Some("env-key"));
        assert_eq!(
            resolved.auth.base_url.as_deref(),
            Some("http://10.0.0.2:9000/v1")
        );
        assert_eq!(resolved.source.as_deref(), Some("stored credential"));
        assert_eq!(
            resolved
                .env
                .as_ref()
                .and_then(|env| env.get("LLAMA_BASE_URL"))
                .map(String::as_str),
            Some("http://10.0.0.2:9000")
        );
    }

    /// V14-13 FR-F R1（#8558 核对补缺）：offline/自动刷新（allow_network =
    /// false）先恢复 stored catalog——刷新不丢已发布模型；同时证明该路径
    /// 零网络请求（无 server 可达也不报错，R3 自动刷新 offline 门控）。
    #[tokio::test]
    async fn offline_refresh_restores_stored_catalog_without_network() {
        use rpi_ai::models::{PublishHandle, PublishShared, RefreshModelsContext};
        use rpi_ai::models_store::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};

        let controller = create_llama_provider();
        let provider = controller.provider();

        // A previously published llama model in the stored snapshot.
        let mut stored_model = model_info("kept-model", LlamaModelStatusValue::LOADED);
        stored_model.source = Some("preset".to_owned());
        let rpi_model = to_rpi_model(&stored_model, "http://localhost:8080").expect("model");

        let store = Arc::new(InMemoryModelsStore::new());
        store
            .write(
                LLAMA_PROVIDER_ID,
                ModelsStoreEntry {
                    models: vec![AnyModel::Chat(rpi_model.clone())],
                    last_modified: None,
                    checked_at: None,
                    etag: None,
                    credential_fingerprint: None,
                },
                None,
            )
            .await
            .expect("seed store");

        let signal = CancellationToken::new();
        let context = RefreshModelsContext {
            credential: None,
            stored: store.read(LLAMA_PROVIDER_ID, None).await.unwrap_or(None),
            publish: PublishHandle {
                shared: Arc::new(PublishShared {
                    provider_id: LLAMA_PROVIDER_ID.to_owned(),
                    generation: 1,
                    signal: signal.clone(),
                    store,
                    chain: Arc::new(tokio::sync::Mutex::new(None)),
                    refresh_generations: Arc::new(std::sync::RwLock::new(
                        [(LLAMA_PROVIDER_ID.to_owned(), 1u64)].into(),
                    )),
                }),
            },
            // Offline / automatic path: no network, no credential.
            allow_network: false,
            force: None,
            signal,
            base_url: None,
        };

        // A network attempt would fail loudly (no credential → early Ok);
        // the stored models must be restored either way.
        let refresh = provider.refresh_models(context).expect("refreshable");
        refresh.await.expect("offline refresh ok");

        let models = provider.get_models();
        assert!(
            models.iter().any(|model| model.id == "kept-model"),
            "stored catalog restored, models do not disappear: {:?}",
            models.iter().map(|m| m.id.clone()).collect::<Vec<_>>()
        );
    }

    /// V17-16 FR-C R1 (provider.ts:236-247): the stored snapshot restores
    /// this provider's `typesafe-system-one` classifiers alongside the chat
    /// models; foreign providers and other api ids stay out.
    #[tokio::test]
    async fn offline_refresh_restores_stored_classifiers() {
        use rpi_ai::models::{PublishHandle, PublishShared, RefreshModelsContext};
        use rpi_ai::models_store::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};

        let controller = create_llama_provider();
        let provider = controller.provider();

        let mut chat = model_info("kept-chat", LlamaModelStatusValue::LOADED);
        chat.source = Some("preset".to_owned());
        let chat = to_rpi_model(&chat, "http://localhost:8080").expect("chat");

        let mut decision = model_info("kept-decision", LlamaModelStatusValue::LOADED);
        decision.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned()],
        });
        let stored_classifier =
            to_rpi_classifier_model(&decision, "http://localhost:8080").expect("classifier");
        let mut foreign = stored_classifier.clone();
        foreign.provider = "other".to_owned();
        let mut wrong_api = stored_classifier.clone();
        wrong_api.api = ApiKind::from("other-classifier");

        let store = Arc::new(InMemoryModelsStore::new());
        store
            .write(
                LLAMA_PROVIDER_ID,
                ModelsStoreEntry {
                    models: vec![
                        AnyModel::Chat(chat),
                        AnyModel::Classifier(stored_classifier),
                        AnyModel::Classifier(foreign),
                        AnyModel::Classifier(wrong_api),
                    ],
                    last_modified: None,
                    checked_at: None,
                    etag: None,
                    credential_fingerprint: None,
                },
                None,
            )
            .await
            .expect("seed store");

        let signal = CancellationToken::new();
        let context = RefreshModelsContext {
            credential: None,
            stored: store.read(LLAMA_PROVIDER_ID, None).await.unwrap_or(None),
            publish: PublishHandle {
                shared: Arc::new(PublishShared {
                    provider_id: LLAMA_PROVIDER_ID.to_owned(),
                    generation: 1,
                    signal: signal.clone(),
                    store,
                    chain: Arc::new(tokio::sync::Mutex::new(None)),
                    refresh_generations: Arc::new(std::sync::RwLock::new(
                        [(LLAMA_PROVIDER_ID.to_owned(), 1u64)].into(),
                    )),
                }),
            },
            allow_network: false,
            force: None,
            signal,
            base_url: None,
        };
        provider
            .refresh_models(context)
            .expect("refreshable")
            .await
            .expect("offline refresh ok");

        let chat_models = provider.get_models();
        let chat_ids: Vec<&str> = chat_models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(chat_ids, vec!["kept-chat"]);
        let classifiers: Vec<ClassifierModel> = provider
            .get_all_models()
            .into_iter()
            .filter_map(|model| match model {
                AnyModel::Classifier(classifier) => Some(classifier),
                _ => None,
            })
            .collect();
        assert_eq!(classifiers.len(), 1, "foreign classifiers stay out");
        assert_eq!(classifiers[0].id, "kept-decision");
        assert_eq!(classifiers[0].api.as_str(), TYPESAFE_SYSTEM_ONE_API);
    }
}
