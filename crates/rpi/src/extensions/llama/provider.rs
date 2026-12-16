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

use std::collections::{BTreeMap, HashMap};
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
    AnyModel, ApiKind, ChatTemplateKwargValue, ChatTemplateKwargVar, ChatTemplateKwargVarKind,
    ClassifierModel, InputModality, MaxTokensField, Model, ModelCompat, ModelThinkingLevel,
    ModelType, ProviderClassifier, ProviderEnv, SimpleStreamOptions, StreamOptions,
    SystemOneImageInput, ThinkingFormat, ThinkingLevelMap, TranscriptContext,
};
use rpi_ai::utils::event_stream::AssistantMessageEventStream;
use tokio_util::sync::CancellationToken;

use super::client::{
    LlamaClient, LlamaError, LlamaModelInfo, LlamaModelStatusValue, LlamaServerProps,
    llama_inference_url, normalize_llama_server_url,
};
use super::model_kind::{
    LlamaCatalogEntry, classify_llama_models, compare_llama_entries, llama_model_is_loaded,
    llama_model_label, llama_model_rank,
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

/// `configuredServerUrl(credential, envServerUrl)` (provider.ts:20-26):
/// the server URL from the stored credential, else from `LLAMA_BASE_URL`.
fn configured_server_url(
    credential: Option<&ApiKeyCredential>,
    env_server_url: Option<&str>,
) -> Result<Option<String>, LlamaError> {
    if let Some(server_url) = credential_server_url(credential)? {
        return Ok(Some(server_url));
    }
    match env_server_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => normalize_llama_server_url(value).map(Some),
        None => Ok(None),
    }
}

/// `resolveServerUrl(ctx, credential)` (provider.ts:20-26).
async fn resolve_server_url(
    ctx: &dyn AuthContext,
    credential: Option<&ApiKeyCredential>,
) -> Result<Option<String>, LlamaError> {
    let env_server_url = ctx.env("LLAMA_BASE_URL").await;
    configured_server_url(credential, env_server_url.as_deref())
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
    // Unloaded models of any source (preset, models directory, HF cache) are
    // routable when llama.cpp router autoload can load them on first use
    // (provider.ts:29-37 @ 23b38e60).
    router_autoload && model.status.value == LlamaModelStatusValue::UNLOADED && !model.status.failed
}

/// `routerAutoloadEnabled` (provider.ts:39-50 @ dcd461925): probe `/props`
/// only when the catalog has unloaded preset candidates; probe failures
/// read as disabled.
pub(crate) async fn router_autoload_enabled(
    client: &crate::extensions::llama::client::LlamaClient,
    catalog: &[LlamaModelInfo],
    signal: &CancellationToken,
) -> bool {
    if !catalog
        .iter()
        .any(|model| model.status.value == LlamaModelStatusValue::UNLOADED)
    {
        return false;
    }
    match client.props(None, Some(signal)).await {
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

/// `configuredContextWindow` (provider.ts:52-61 @ 23b38e60): a positive
/// `--ctx-size`/`-c`/`-ctx` server argument.
fn configured_context_window(model: &LlamaModelInfo) -> Option<u32> {
    let args = &model.status.args;
    for index in 0..args.len().saturating_sub(1) {
        let flag = &args[index];
        if flag != "--ctx-size" && flag != "-c" && flag != "-ctx" {
            continue;
        }
        if let Ok(value) = args[index + 1].trim().parse::<f64>()
            && value.is_finite()
            && value > 0.0
            && value.fract() == 0.0
            && value <= f64::from(u32::MAX)
        {
            return Some(value as u32);
        }
    }
    None
}

/// `contextWindowOf(model, cachedContextWindow?)` (provider.ts:63-71 @
/// 23b38e60): `meta.n_ctx` → configured (`--ctx-size`/`-c`/`-ctx`) →
/// cached → `meta.n_ctx_train ?? context_length` → 128000. Chat and
/// classifier entries share this computation.
fn context_window_of(model: &LlamaModelInfo, cached_context_window: Option<u32>) -> u32 {
    if let Some(window) = model
        .meta
        .as_ref()
        .and_then(|meta| meta.n_ctx)
        .filter(|window| *window > 0)
        .and_then(|window| u32::try_from(window).ok())
    {
        return window;
    }
    if let Some(configured) = configured_context_window(model) {
        return configured;
    }
    if let Some(cached) = cached_context_window.filter(|cached| *cached > 0) {
        return cached;
    }
    let training = model
        .meta
        .as_ref()
        .and_then(|meta| meta.n_ctx_train)
        .or(model.context_length);
    training
        .filter(|window| *window > 0)
        .and_then(|window| u32::try_from(window).ok())
        .unwrap_or(128_000)
}

/// The thinking fields of a llama.cpp chat model (provider.ts:114-119 @
/// 23b38e60).
#[derive(Debug, Clone, Default, PartialEq)]
struct LlamaThinking {
    reasoning: bool,
    thinking_level_map: Option<ThinkingLevelMap>,
    supports_reasoning_effort: bool,
    thinking_format: Option<ThinkingFormat>,
    chat_template_kwargs: Option<BTreeMap<String, ChatTemplateKwargValue>>,
}

/// Pi's thinking levels above `off`, spelled as llama.cpp's
/// `reasoning_effort` values (provider.ts:126).
const EFFORT_LEVELS: [ModelThinkingLevel; 6] = [
    ModelThinkingLevel::Minimal,
    ModelThinkingLevel::Low,
    ModelThinkingLevel::Medium,
    ModelThinkingLevel::High,
    ModelThinkingLevel::Xhigh,
    ModelThinkingLevel::Max,
];

fn effort_level_name(level: ModelThinkingLevel) -> &'static str {
    match level {
        ModelThinkingLevel::Minimal => "minimal",
        ModelThinkingLevel::Low => "low",
        ModelThinkingLevel::Medium => "medium",
        ModelThinkingLevel::High => "high",
        ModelThinkingLevel::Xhigh => "xhigh",
        ModelThinkingLevel::Max => "max",
        ModelThinkingLevel::Off => "off",
    }
}

/// Template kwargs for a template with effort levels, as llama-ui sends them
/// (provider.ts:136-139).
fn effort_kwargs() -> BTreeMap<String, ChatTemplateKwargValue> {
    BTreeMap::from([
        (
            "enable_thinking".to_owned(),
            ChatTemplateKwargValue::Var(ChatTemplateKwargVar {
                var: ChatTemplateKwargVarKind::ThinkingEnabled,
                omit_when_off: None,
            }),
        ),
        (
            "reasoning_effort".to_owned(),
            ChatTemplateKwargValue::Var(ChatTemplateKwargVar {
                var: ChatTemplateKwargVarKind::ThinkingEffort,
                omit_when_off: None,
            }),
        ),
    ])
}

/// `thinkingFromProps` (provider.ts:148-173 @ 23b38e60): how a model thinks,
/// read from its `/props`.
fn thinking_from_props(props: &LlamaServerProps) -> LlamaThinking {
    let levels: &[String] = props
        .chat_template_caps
        .as_ref()
        .map(|caps| caps.reasoning_effort_levels.as_slice())
        .unwrap_or(&[]);
    if EFFORT_LEVELS.iter().any(|level| {
        levels
            .iter()
            .any(|entry| entry == effort_level_name(*level))
    }) {
        let mut thinking_level_map: ThinkingLevelMap = BTreeMap::new();
        if levels.iter().any(|level| level == "none") {
            thinking_level_map.insert(ModelThinkingLevel::Off, Some("none".to_owned()));
        }
        for level in EFFORT_LEVELS {
            let name = effort_level_name(level);
            let mapped = levels
                .iter()
                .any(|entry| entry == name)
                .then(|| name.to_owned());
            thinking_level_map.insert(level, mapped);
        }
        return LlamaThinking {
            reasoning: true,
            thinking_level_map: Some(thinking_level_map),
            supports_reasoning_effort: false,
            thinking_format: Some(ThinkingFormat::ChatTemplate),
            chat_template_kwargs: Some(effort_kwargs()),
        };
    }
    if props
        .chat_template
        .as_deref()
        .is_some_and(|template| template.contains("enable_thinking"))
    {
        let thinking_level_map: ThinkingLevelMap = BTreeMap::from([
            (ModelThinkingLevel::Off, Some("off".to_owned())),
            (ModelThinkingLevel::Minimal, None),
            (ModelThinkingLevel::Low, None),
            (ModelThinkingLevel::Medium, Some("medium".to_owned())),
            (ModelThinkingLevel::High, None),
            (ModelThinkingLevel::Xhigh, None),
        ]);
        return LlamaThinking {
            reasoning: true,
            thinking_level_map: Some(thinking_level_map),
            supports_reasoning_effort: false,
            thinking_format: Some(ThinkingFormat::QwenChatTemplate),
            chat_template_kwargs: None,
        };
    }
    LlamaThinking::default()
}

/// `storedThinking` (provider.ts:176-188 @ 23b38e60): the thinking fields of
/// a stored catalog entry.
fn stored_thinking(model: &Model) -> LlamaThinking {
    LlamaThinking {
        reasoning: model.reasoning,
        thinking_level_map: model.thinking_level_map.clone(),
        supports_reasoning_effort: model
            .compat
            .as_ref()
            .and_then(|compat| compat.supports_reasoning_effort)
            .unwrap_or(false),
        thinking_format: model
            .compat
            .as_ref()
            .and_then(|compat| compat.thinking_format),
        chat_template_kwargs: model
            .compat
            .as_ref()
            .and_then(|compat| compat.chat_template_kwargs.clone()),
    }
}

/// `toPiClassifierModel` (provider.ts:96-112): a llama.cpp model used as a
/// classifier. Decision models answer natively through llama.cpp's System
/// One endpoint (`/v1/systemone`), so their base URL is the inference URL
/// (`{server}/v1`) and the `typesafe-system-one` transport appends
/// `/systemone`. The upstream chat-model label-probability fallback
/// classifier is not ported ([N/A-struct], ADR-0034 decision 6 / V17-16).
fn to_rpi_classifier_model(
    entry: &LlamaCatalogEntry,
    server_url: &str,
    cached_context_window: Option<u32>,
) -> Result<ClassifierModel, LlamaError> {
    let model = &entry.model;
    let decision = is_decision_model(model);
    let image = decision
        && model
            .architecture
            .as_ref()
            .is_some_and(|architecture| architecture.input_modalities.iter().any(|m| m == "image"));
    let input = if image {
        vec![InputModality::Text, InputModality::Image]
    } else {
        vec![InputModality::Text]
    };
    Ok(ClassifierModel {
        model_type: ModelType::Classifier,
        id: model.id.clone(),
        name: model.id.clone(),
        api: ApiKind::from(TYPESAFE_SYSTEM_ONE_API),
        provider: LLAMA_PROVIDER_ID.to_owned(),
        base_url: if decision {
            llama_inference_url(server_url)?
        } else {
            server_url.to_owned()
        },
        input,
        input_limits: None,
        cost: rpi_ai::types::ModelCost::default(),
        context_window: context_window_of(model, cached_context_window),
        headers: None,
        compat: image.then(|| ModelCompat {
            image_input: Some(SystemOneImageInput::Images),
            send_image_opt_in_header: Some(false),
            ..Default::default()
        }),
        rank: Some(llama_model_rank(&entry.kind)),
        label: llama_model_label(&entry.kind),
    })
}

/// `toPiModel` (provider.ts:190-220 @ 23b38e60).
fn to_rpi_model(
    entry: &LlamaCatalogEntry,
    server_url: &str,
    thinking: &LlamaThinking,
    cached_context_window: Option<u32>,
) -> Result<Model, LlamaError> {
    let model = &entry.model;
    let context_window = context_window_of(model, cached_context_window);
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
        reasoning: thinking.reasoning,
        thinking_level_map: thinking.thinking_level_map.clone(),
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
            supports_reasoning_effort: Some(thinking.supports_reasoning_effort),
            // 0c32e83a3 (#7258): llama-server supports
            // `stream_options.include_usage` since b2b6b55a59 (Sep 2025); any
            // server new enough for router mode sends the final usage chunk.
            supports_usage_in_streaming: Some(true),
            max_tokens_field: Some(MaxTokensField::MaxTokens),
            supports_strict_mode: Some(false),
            thinking_format: thinking.thinking_format,
            chat_template_kwargs: thinking.chat_template_kwargs.clone(),
            ..Default::default()
        })),
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        rank: Some(llama_model_rank(&entry.kind)),
        label: llama_model_label(&entry.kind),
    })
}

/// `selectableEntries` (provider.ts:39-44 @ 23b38e60): selectable entries in
/// list order. Kinds come from the whole catalog: an unselectable preset
/// still claims its repos.
fn selectable_entries(catalog: &[LlamaModelInfo], router_autoload: bool) -> Vec<LlamaCatalogEntry> {
    let mut entries: Vec<LlamaCatalogEntry> = classify_llama_models(catalog)
        .into_iter()
        .filter(|entry| model_is_selectable(&entry.model, router_autoload))
        .collect();
    entries.sort_by(compare_llama_entries);
    entries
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
        for entry in selectable_entries(catalog, options.router_autoload) {
            if is_chat_model(&entry.model) {
                models.push(to_rpi_model(
                    &entry,
                    server_url,
                    &LlamaThinking::default(),
                    None,
                )?);
            }
            if is_decision_model(&entry.model) {
                classifiers.push(to_rpi_classifier_model(&entry, server_url, None)?);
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
            let mut cached_context_windows: HashMap<String, u32> = HashMap::new();
            let mut cached_thinking: HashMap<String, LlamaThinking> = HashMap::new();
            if let Some(stored) = &stored {
                let models: Vec<Model> = stored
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
                let classifiers: Vec<ClassifierModel> = stored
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
                for model in &models {
                    cached_context_windows.insert(model.id.clone(), model.context_window);
                }
                for classifier in &classifiers {
                    cached_context_windows.insert(classifier.id.clone(), classifier.context_window);
                }
                for model in &models {
                    cached_thinking.insert(model.id.clone(), stored_thinking(model));
                }
                *lock(&this.catalog) = LlamaCatalogGeneration::new(models, classifiers);
            }

            if !context.allow_network || context.signal.is_cancelled() {
                return Ok(());
            }
            let credential = match context.credential.as_ref() {
                Some(Credential::ApiKey(credential)) => Some(credential),
                _ => None,
            };
            // Refreshes get no AuthContext; the process environment is the
            // fallback (`provider.ts:250-253 @ 23b38e60`).
            let env_base_url = std::env::var("LLAMA_BASE_URL").ok();
            let Some(server_url) =
                configured_server_url(credential, env_base_url.as_deref()).map_err(auth_error)?
            else {
                return Ok(());
            };
            let api_key = credential
                .and_then(|credential| credential.key.clone())
                .or_else(|| {
                    std::env::var("LLAMA_API_KEY")
                        .ok()
                        .filter(|value| !value.is_empty())
                });
            let client = LlamaClient::new(&server_url, api_key.as_deref()).map_err(auth_error)?;
            let catalog = client
                .list(false, Some(&context.signal))
                .await
                .map_err(auth_error)?;
            let router_autoload = router_autoload_enabled(&client, &catalog, &context.signal).await;
            let selectable = selectable_entries(&catalog, router_autoload);
            // Loaded and sleeping models report their chat template without
            // loading anything; unloaded models keep the thinking support
            // found while they last ran (provider.ts:258-271 @ 23b38e60).
            let mut models = Vec::new();
            for entry in &selectable {
                if !is_chat_model(&entry.model) {
                    continue;
                }
                let id = &entry.model.id;
                let cached_context_window = cached_context_windows.get(id).copied();
                let thinking = if llama_model_is_loaded(&entry.model) {
                    let props = client
                        .props(Some(id), Some(&context.signal))
                        .await
                        .map_err(auth_error)?;
                    thinking_from_props(&props)
                } else {
                    cached_thinking.get(id).cloned().unwrap_or_default()
                };
                models.push(
                    to_rpi_model(entry, &server_url, &thinking, cached_context_window)
                        .map_err(auth_error)?,
                );
            }
            let classifiers: Vec<ClassifierModel> = selectable
                .iter()
                .filter(|entry| is_decision_model(&entry.model))
                .map(|entry| {
                    to_rpi_classifier_model(
                        entry,
                        &server_url,
                        cached_context_windows.get(&entry.model.id).copied(),
                    )
                    .map_err(auth_error)
                })
                .collect::<Result<_, _>>()?;
            if context.signal.is_cancelled() {
                return Ok(());
            }
            *lock(&this.catalog) = LlamaCatalogGeneration::new(models, classifiers);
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
    use rpi_ai::models::{PublishHandle, PublishShared};
    use rpi_ai::models_store::{InMemoryModelsStore, ModelsStore, ModelsStoreEntry};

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

    fn entry(model: &LlamaModelInfo) -> LlamaCatalogEntry {
        classify_llama_models(std::slice::from_ref(model)).remove(0)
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

        // With router autoload: every unloaded non-failed model of any
        // source (preset, models dir, HF cache) is selectable, ordered
        // loaded-first then rank then id (provider.ts:29-44 @ 23b38e60).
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
        assert_eq!(ids, vec!["sleeping", "hf-model", "preset-a"]);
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
            vec!["bare", "kev", "legacy"],
            "decision-only models must not be listed for chat (rank then id order)"
        );
    }

    /// `toPiModel` context fallback (provider.ts:29-30): missing/zero
    /// reported context falls back to 128000; `n_ctx_train` fills in for a
    /// missing `n_ctx`.
    #[test]
    fn to_rpi_model_context_window_fallbacks() {
        let mut model = model_info("m", LlamaModelStatusValue::LOADED);
        let converted = to_rpi_model(
            &entry(&model),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("convert");
        assert_eq!(converted.context_window, 128_000);

        model.meta = Some(LlamaModelMeta {
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let converted = to_rpi_model(
            &entry(&model),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("convert");
        assert_eq!(converted.context_window, 8192);

        model.meta = Some(LlamaModelMeta {
            n_ctx: Some(0),
            ..Default::default()
        });
        let converted = to_rpi_model(
            &entry(&model),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("convert");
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
        assert_eq!(chat_ids, vec!["bare", "kev", "legacy"]);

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
            vec!["kev", "lev"],
            "unselectable unloaded decision models stay out (rank then id order)"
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
        let classifier = to_rpi_classifier_model(&entry(&model), "http://localhost:8080", None)
            .expect("convert");
        assert_eq!(classifier.context_window, 128_000);

        model.meta = Some(LlamaModelMeta {
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let classifier = to_rpi_classifier_model(&entry(&model), "http://localhost:8080", None)
            .expect("convert");
        assert_eq!(classifier.context_window, 8192);

        model.meta = Some(LlamaModelMeta {
            n_ctx: Some(4096),
            n_ctx_train: Some(8192),
            ..Default::default()
        });
        let classifier = to_rpi_classifier_model(&entry(&model), "http://localhost:8080", None)
            .expect("convert");
        assert_eq!(classifier.context_window, 4096);
        let chat = to_rpi_model(
            &entry(&model),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("convert");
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
        let rpi_model = to_rpi_model(
            &entry(&stored_model),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("model");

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
        let chat = to_rpi_model(
            &entry(&chat),
            "http://localhost:8080",
            &LlamaThinking::default(),
            None,
        )
        .expect("chat");

        let mut decision = model_info("kept-decision", LlamaModelStatusValue::LOADED);
        decision.architecture = Some(LlamaArchitecture {
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["decisions".to_owned()],
        });
        let stored_classifier =
            to_rpi_classifier_model(&entry(&decision), "http://localhost:8080", None)
                .expect("classifier");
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

    /// Loopback llama.cpp router used by the refresh matrix: serves `/models`
    /// and `/props` from a fixed map and records every request path.
    struct RouterServer {
        url: String,
        paths: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for RouterServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn router_server(
        catalog: serde_json::Value,
        props: std::collections::HashMap<String, serde_json::Value>,
    ) -> RouterServer {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let url = format!(
            "http://127.0.0.1:{}",
            listener.local_addr().expect("addr").port()
        );
        let paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_paths = paths.clone();
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 1024];
                        loop {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(n) => {
                                    request.extend_from_slice(&buffer[..n]);
                                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let first_line = String::from_utf8_lossy(&request)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        let path = first_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned();
                        thread_paths
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(path.clone());
                        let (status, body) = if path.starts_with("/models") {
                            ("200 OK", catalog.clone())
                        } else if path == "/props" {
                            ("200 OK", serde_json::json!({"models_autoload": true}))
                        } else if let Some(rest) = path.strip_prefix("/props?") {
                            match props.get(rest) {
                                Some(value) => ("200 OK", value.clone()),
                                None => (
                                    "404 Not Found",
                                    serde_json::json!({"error": {"message": "unknown props query"}}),
                                ),
                            }
                        } else {
                            (
                                "404 Not Found",
                                serde_json::json!({"error": {"message": "not found"}}),
                            )
                        };
                        let body = body.to_string();
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        RouterServer {
            url,
            paths,
            stop,
            handle: Some(handle),
        }
    }

    struct EnvRestore {
        vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestore {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut restore = Vec::new();
            for (name, value) in vars {
                restore.push((*name, std::env::var_os(name)));
                match value {
                    Some(value) => rpi_test_env::set_var(name, value),
                    None => rpi_test_env::remove_var(name),
                }
            }
            EnvRestore { vars: restore }
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (name, value) in self.vars.drain(..) {
                match value {
                    Some(value) => rpi_test_env::set_var(name, value),
                    None => rpi_test_env::remove_var(name),
                }
            }
        }
    }

    fn refresh_context(
        store: Arc<InMemoryModelsStore>,
        stored: Option<ModelsStoreEntry>,
        signal: CancellationToken,
    ) -> RefreshModelsContext {
        RefreshModelsContext {
            credential: None,
            stored,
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
            allow_network: true,
            force: None,
            signal,
            base_url: None,
        }
    }

    /// V111-04 R2-B07 matrix over a loopback router: env-only refresh
    /// (`LLAMA_BASE_URL`, no stored credential), `/props?model=<id>&autoload=false`
    /// thinking levels (Qwen3.8 effort template), loaded/sleeping query,
    /// unloaded cached thinking preservation, `context_length` fallback,
    /// model-kind ranks/labels and compare order.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // test env guard held across awaits
    async fn refresh_from_llama_base_url_parses_props_thinking_and_kinds() {
        let _env_guard = rpi_test_env::lock_env();
        let catalog = serde_json::json!({
            "data": [
                {
                    "id": "qwen3.8",
                    "source": "preset",
                    "status": {"value": "loaded", "args": ["llama-server", "--hf-repo", "org/qwen", "--ctx-size", "65536"]},
                    "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]},
                    "context_length": 262144
                },
                {
                    "id": "org/qwen:Q4",
                    "source": "cache",
                    "status": {"value": "sleeping"},
                    "context_length": 131072
                },
                {
                    "id": "org/qwen:Q8",
                    "source": "cache",
                    "status": {"value": "unloaded"},
                    "context_length": 131072
                },
                {
                    "id": "local.gguf",
                    "source": "models_dir",
                    "status": {"value": "unloaded"},
                    "context_length": 32768
                }
            ]
        });
        let props = std::collections::HashMap::from([
            (
                "model=qwen3.8&autoload=false".to_owned(),
                serde_json::json!({
                    "chat_template": "{% if reasoning_effort %}...{% endif %}",
                    "chat_template_caps": {"reasoning_effort_levels": ["none", "low", "medium", "xhigh"]}
                }),
            ),
            (
                "model=org%2Fqwen%3AQ4&autoload=false".to_owned(),
                serde_json::json!({"chat_template": "{% if enable_thinking %}on{% endif %}"}),
            ),
        ]);
        let server = router_server(catalog, props);

        // Stored snapshot: the unloaded cache model keeps its cached thinking
        // and context window across a refresh.
        let mut stored_unloaded = model_info("org/qwen:Q8", LlamaModelStatusValue::UNLOADED);
        stored_unloaded.source = Some("cache".to_owned());
        let mut stored_model = to_rpi_model(
            &entry(&stored_unloaded),
            &server.url,
            &LlamaThinking::default(),
            None,
        )
        .expect("stored model");
        stored_model.reasoning = true;
        stored_model.context_window = 4096;
        stored_model.max_tokens = 4096;
        stored_model.thinking_level_map = Some(ThinkingLevelMap::from([
            (ModelThinkingLevel::Off, Some("off".to_owned())),
            (ModelThinkingLevel::Medium, Some("medium".to_owned())),
        ]));
        let compat = stored_model.compat.as_mut().expect("compat");
        compat.supports_reasoning_effort = Some(false);
        compat.thinking_format = Some(ThinkingFormat::QwenChatTemplate);
        let store = Arc::new(InMemoryModelsStore::new());
        store
            .write(
                LLAMA_PROVIDER_ID,
                ModelsStoreEntry {
                    models: vec![AnyModel::Chat(stored_model)],
                    last_modified: None,
                    checked_at: None,
                    etag: None,
                    credential_fingerprint: None,
                },
                None,
            )
            .await
            .expect("seed store");
        let stored = store.read(LLAMA_PROVIDER_ID, None).await.unwrap_or(None);

        let controller = create_llama_provider();
        let provider = controller.provider();
        let signal = CancellationToken::new();
        let _env = EnvRestore::set(&[
            ("LLAMA_BASE_URL", Some(server.url.as_str())),
            ("LLAMA_API_KEY", None),
        ]);
        let context = refresh_context(store, stored, signal);
        provider
            .refresh_models(context)
            .expect("refreshable")
            .await
            .expect("refresh ok");

        let models = provider.get_models();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["qwen3.8", "org/qwen:Q4", "local.gguf", "org/qwen:Q8"],
            "loaded/sleeping first, then rank, then id"
        );

        let loaded = &models[0];
        assert_eq!(
            loaded.context_window, 65536,
            "configured --ctx-size beats context_length"
        );
        assert!(loaded.reasoning);
        let map = loaded.thinking_level_map.as_ref().expect("thinking map");
        assert_eq!(
            map.get(&ModelThinkingLevel::Off),
            Some(&Some("none".to_owned()))
        );
        assert_eq!(
            map.get(&ModelThinkingLevel::Low),
            Some(&Some("low".to_owned()))
        );
        assert_eq!(
            map.get(&ModelThinkingLevel::Medium),
            Some(&Some("medium".to_owned()))
        );
        assert_eq!(map.get(&ModelThinkingLevel::High), Some(&None));
        assert_eq!(
            map.get(&ModelThinkingLevel::Xhigh),
            Some(&Some("xhigh".to_owned()))
        );
        assert_eq!(map.get(&ModelThinkingLevel::Max), Some(&None));
        let compat = loaded.compat.as_ref().expect("compat");
        assert_eq!(compat.thinking_format, Some(ThinkingFormat::ChatTemplate));
        let kwargs = compat.chat_template_kwargs.as_ref().expect("kwargs");
        assert_eq!(
            kwargs.get("enable_thinking"),
            Some(&ChatTemplateKwargValue::Var(ChatTemplateKwargVar {
                var: ChatTemplateKwargVarKind::ThinkingEnabled,
                omit_when_off: None,
            }))
        );
        assert_eq!(
            kwargs.get("reasoning_effort"),
            Some(&ChatTemplateKwargValue::Var(ChatTemplateKwargVar {
                var: ChatTemplateKwargVarKind::ThinkingEffort,
                omit_when_off: None,
            }))
        );
        assert_eq!(loaded.rank, Some(0));
        assert_eq!(loaded.label.as_deref(), Some("preset"));

        let sleeping = &models[1];
        assert_eq!(
            sleeping.context_window, 131_072,
            "context_length fills an unloaded model"
        );
        assert!(sleeping.reasoning);
        let compat = sleeping.compat.as_ref().expect("compat");
        assert_eq!(
            compat.thinking_format,
            Some(ThinkingFormat::QwenChatTemplate)
        );
        let map = sleeping.thinking_level_map.as_ref().expect("map");
        assert_eq!(
            map.get(&ModelThinkingLevel::Off),
            Some(&Some("off".to_owned()))
        );
        assert_eq!(
            map.get(&ModelThinkingLevel::Medium),
            Some(&Some("medium".to_owned()))
        );
        assert_eq!(map.get(&ModelThinkingLevel::Low), Some(&None));
        assert_eq!(sleeping.rank, Some(2));
        assert_eq!(
            sleeping.label.as_deref(),
            Some("hf cache · same repo as qwen3.8")
        );

        let models_dir = &models[2];
        assert_eq!(models_dir.context_window, 32_768);
        assert!(!models_dir.reasoning);
        assert_eq!(models_dir.rank, Some(0));
        assert_eq!(models_dir.label.as_deref(), Some("models-dir"));

        let unloaded = &models[3];
        assert_eq!(
            unloaded.context_window, 4096,
            "cached context window wins over context_length"
        );
        assert!(
            unloaded.reasoning,
            "cached thinking preserved while unloaded"
        );
        let compat = unloaded.compat.as_ref().expect("compat");
        assert_eq!(
            compat.thinking_format,
            Some(ThinkingFormat::QwenChatTemplate)
        );
        assert_eq!(
            unloaded
                .thinking_level_map
                .as_ref()
                .and_then(|map| map.get(&ModelThinkingLevel::Medium)),
            Some(&Some("medium".to_owned()))
        );
        assert_eq!(unloaded.rank, Some(2));
        assert_eq!(
            unloaded.label.as_deref(),
            Some("hf cache · same repo as qwen3.8")
        );

        // The loaded and sleeping models were queried with model=<id>&autoload=false;
        // the unloaded model was not queried.
        let paths = server
            .paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert!(paths.iter().any(|path| path == "/models"));
        assert!(paths.iter().any(|path| path == "/props"));
        assert!(
            paths
                .iter()
                .any(|path| path == "/props?model=qwen3.8&autoload=false")
        );
        assert!(
            paths
                .iter()
                .any(|path| path == "/props?model=org%2Fqwen%3AQ4&autoload=false")
        );
        assert!(
            !paths.iter().any(|path| path.contains("org%2Fqwen%3AQ8")),
            "unloaded models are not queried: {paths:?}"
        );
    }

    /// `contextWindowOf` priority (provider.ts:63-71 @ 23b38e60):
    /// `meta.n_ctx` → configured args → cached → `meta.n_ctx_train ?? context_length`
    /// → 128000.
    #[test]
    fn context_window_priority_matches_upstream_order() {
        let mut model = model_info("m", LlamaModelStatusValue::UNLOADED);
        assert_eq!(context_window_of(&model, None), 128_000);

        model.context_length = Some(131_072);
        assert_eq!(context_window_of(&model, None), 131_072);

        model.meta = Some(LlamaModelMeta {
            n_ctx_train: Some(65_536),
            ..Default::default()
        });
        assert_eq!(
            context_window_of(&model, None),
            65_536,
            "n_ctx_train beats context_length"
        );

        assert_eq!(
            context_window_of(&model, Some(4096)),
            4096,
            "cached beats n_ctx_train"
        );

        model.status.args = vec![
            "llama-server".to_owned(),
            "-c".to_owned(),
            "32768".to_owned(),
        ];
        assert_eq!(
            context_window_of(&model, Some(4096)),
            32_768,
            "configured beats cached"
        );

        model.meta = Some(LlamaModelMeta {
            n_ctx: Some(8192),
            n_ctx_train: Some(65_536),
            ..Default::default()
        });
        assert_eq!(
            context_window_of(&model, Some(4096)),
            8192,
            "meta.n_ctx wins"
        );
    }

    /// `thinkingFromProps` (provider.ts:148-173 @ 23b38e60): effort levels
    /// map to chat-template kwargs, an `enable_thinking` template maps to
    /// qwen-chat-template, and no capabilities mean no thinking.
    #[test]
    fn thinking_from_props_covers_effort_qwen_and_none() {
        let effort = thinking_from_props(&LlamaServerProps {
            chat_template: Some("{{ reasoning_effort }}".to_owned()),
            chat_template_caps: Some(super::super::client::LlamaChatTemplateCaps {
                reasoning_effort_levels: vec![
                    "low".to_owned(),
                    "medium".to_owned(),
                    "high".to_owned(),
                ],
            }),
            ..Default::default()
        });
        assert!(effort.reasoning);
        assert_eq!(effort.thinking_format, Some(ThinkingFormat::ChatTemplate));
        let map = effort.thinking_level_map.expect("map");
        assert_eq!(
            map.get(&ModelThinkingLevel::Off),
            None,
            "off stays unmapped without none"
        );
        assert_eq!(
            map.get(&ModelThinkingLevel::Low),
            Some(&Some("low".to_owned()))
        );
        assert_eq!(map.get(&ModelThinkingLevel::Minimal), Some(&None));
        assert_eq!(map.get(&ModelThinkingLevel::Xhigh), Some(&None));

        let qwen = thinking_from_props(&LlamaServerProps {
            chat_template: Some("{% if enable_thinking %}yes{% endif %}".to_owned()),
            ..Default::default()
        });
        assert!(qwen.reasoning);
        assert_eq!(qwen.thinking_format, Some(ThinkingFormat::QwenChatTemplate));
        assert!(qwen.chat_template_kwargs.is_none());

        let none = thinking_from_props(&LlamaServerProps::default());
        assert!(!none.reasoning);
        assert_eq!(none.thinking_format, None);
    }
}
