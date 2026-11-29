//! Rust SDK surface (requirements §2.5): `create_agent_session` and
//! re-exports, mirroring `packages/coding-agent/src/core/sdk.ts` @ pi 0.82.1
//! (2efa728).
//!
//! The `setDefaultStreamFn(streamSimple)` fallback (sdk.ts:36) has no rpi
//! counterpart: the assembly layer always injects a `StreamFn`
//! (coding-standards §4.2). The injected stream fn does mirror sdk.ts:312
//! by converting the plain-`StreamOptions` shape into
//! `SimpleStreamOptions` at the `stream_simple` boundary (reasoning +
//! thinking_budgets), so the agent path reaches the adapters' reasoning
//! mapping exactly like upstream `modelRuntime.streamSimple(...)`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use rpi_agent::session::SessionEntry;
use rpi_agent::types::ThinkingLevel;
use rpi_agent::{Agent, AgentMessage, AgentOptions, AgentTool, InitialAgentState};
use rpi_ai::types::{Message, Model, StreamOptions, TextContent};

use crate::config::{get_agent_dir, get_default_session_dir_path};
use crate::core::agent_session::{AgentSession, AgentSessionConfig};
use crate::core::agent_session_services::CreateAgentSessionServicesOptions;
use crate::core::auth_guidance::format_no_models_available_message;
use crate::core::extensions::{
    NoopExtensionRunner, SessionStartEvent, extension_after_tool_call_hook,
    new_extension_runner_ref,
};
use crate::core::model_resolver::{
    DEFAULT_THINKING_LEVEL, FindInitialModelOptions, ResumedThinking, ScopedModel, ThinkingInputs,
    find_initial_model, resolve_initial_thinking,
};
use crate::core::model_runtime::{CreateModelRuntimeOptions, ModelRuntime, ModelsPathInput};
use crate::core::session_manager::{NewSessionOptions, SessionManager};
use crate::core::settings_manager::{SettingsManager, SettingsManagerCreateOptions};
use crate::error::RpiError;
use crate::tools::path_utils::resolve_path;

pub use crate::core::agent_session_runtime::{
    AgentSessionRuntime, CreateAgentSessionRuntimeResult, CreateRuntimeOptions,
    create_agent_session_runtime,
};
pub use crate::core::agent_session_services::{
    AgentSessionRuntimeDiagnostic, AgentSessionServices, create_agent_session_services,
};

/// `noTools: "all" | "builtin"` (sdk.ts:60-61).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoTools {
    /// Start with no tools enabled.
    All,
    /// Disable the default built-in tools but keep extension/custom tools.
    Builtin,
}

/// `CreateAgentSessionOptions` (sdk.ts:38-85), T10 subset.
#[derive(Default)]
pub struct CreateAgentSessionOptions {
    /// Working directory for project-local discovery. Default: process cwd.
    pub cwd: Option<PathBuf>,
    /// Global config directory. Default: `~/.rpi/agent`.
    pub agent_dir: Option<PathBuf>,
    /// Canonical model/auth runtime.
    pub model_runtime: Option<Arc<ModelRuntime>>,
    /// Model to use. Default: from settings, else first available.
    pub model: Option<Model>,
    /// Thinking level. Default: from settings, else `medium` (clamped).
    pub thinking_level: Option<ThinkingLevel>,
    /// Models available for cycling (`--models` scope).
    pub scoped_models: Vec<ScopedModel>,
    pub no_tools: Option<NoTools>,
    /// Tool allowlist (only these are enabled).
    pub tools: Option<Vec<String>>,
    /// Tool denylist, applied after `tools`.
    pub exclude_tools: Option<Vec<String>>,
    /// Custom tools to register (in addition to built-in tools).
    pub custom_tools: Vec<Arc<dyn AgentTool>>,
    /// Pre-built services (skips internal service creation; the services'
    /// model runtime is used unless `model_runtime` overrides it).
    pub services: Option<AgentSessionServices>,
    /// Session manager. Default: `SessionManager::create(cwd)`.
    pub session_manager: Option<Arc<Mutex<SessionManager>>>,
    /// Session start event metadata for extension runtime startup.
    pub session_start_event: Option<SessionStartEvent>,
    /// Loaded extension host (T15 W2). When present, the session's
    /// `ExtensionRunnerRef` is seeded with the host adapter instead of the
    /// no-op runner.
    pub extension_host: Option<Arc<rpi_ext_host::host::NativeExtensionHost>>,
}

/// `CreateAgentSessionResult` (sdk.ts:88-95), T10 subset (no extensions
/// result until T15).
pub struct CreateAgentSessionResult {
    pub session: AgentSession,
    /// Warning if the session was restored with a different model than saved.
    pub model_fallback_message: Option<String>,
    /// The services passed in via `options.services`
    /// (`createAgentSessionFromServices`, agent-session-services.ts:200-219).
    pub services: Option<AgentSessionServices>,
}

/// `createAgentSession` (sdk.ts:169-398).
pub async fn create_agent_session(
    options: CreateAgentSessionOptions,
) -> Result<CreateAgentSessionResult, RpiError> {
    let cwd = resolve_path(
        &options
            .cwd
            .clone()
            .or_else(|| {
                options.session_manager.as_ref().map(|manager| {
                    manager
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_cwd()
                        .to_path_buf()
                })
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
            .to_string_lossy(),
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    );
    let agent_dir = options
        .agent_dir
        .clone()
        .map(|dir| {
            resolve_path(
                &dir.to_string_lossy(),
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            )
        })
        .unwrap_or_else(get_agent_dir);

    let provided_services = options.services;
    let (model_runtime, resource_loader) = match (options.model_runtime, provided_services.as_ref())
    {
        (Some(runtime), Some(services)) => (runtime, services.resource_loader.clone()),
        (None, Some(services)) => (
            services.model_runtime.clone(),
            services.resource_loader.clone(),
        ),
        (explicit_runtime, None) => {
            let settings_manager = SettingsManager::create(
                &cwd,
                Some(&agent_dir),
                SettingsManagerCreateOptions::default(),
            );
            // `getClientIdentity()` (client-identity.ts @ fb0fe823): the CLI
            // agent attribution is unconditional now that install telemetry
            // is gone (V110-02 FR-A).
            let identity =
                rpi_ai::utils::identity::ClientIdentity::new(crate::config::VERSION, true);
            let runtime = match explicit_runtime {
                Some(runtime) => runtime,
                None => {
                    // Upstream only passes explicit paths when agentDir was
                    // given; ModelRuntime's defaults cover the default case
                    // (sdk.ts:174-176).
                    ModelRuntime::create(CreateModelRuntimeOptions {
                        credentials: None,
                        auth_path: options
                            .agent_dir
                            .as_ref()
                            .map(|_| agent_dir.join("auth.json")),
                        models_path: match options.agent_dir.as_ref() {
                            Some(_) => ModelsPathInput::Path(agent_dir.join("models.json")),
                            None => ModelsPathInput::Default,
                        },
                        identity: Some(identity),
                        ..Default::default()
                    })
                    .await
                }
            };
            let services = create_agent_session_services(CreateAgentSessionServicesOptions {
                cwd: cwd.clone(),
                agent_dir: Some(agent_dir.clone()),
                settings_manager: Some(settings_manager),
                model_runtime: Some(runtime.clone()),
                extension_flag_values: Vec::new(),
                resource_loader_options: None,
            })
            .await?;
            (runtime, services.resource_loader)
        }
    };

    let session_manager = match options.session_manager {
        Some(session_manager) => session_manager,
        None => {
            let session_dir = get_default_session_dir_path(&cwd, Some(&agent_dir));
            Arc::new(Mutex::new(SessionManager::create(
                &cwd,
                Some(&session_dir),
                NewSessionOptions::default(),
            )?))
        }
    };

    // Extension-registered providers and virtual models flush into the model
    // runtime before the session restores its model
    // (agent-session-services.ts:159-184 @ b4afdddf): a resumed virtual
    // selection has to resolve against the freshly registered catalog. The
    // session's `bindCore` flush then drains an empty queue (post-bind
    // registrations go direct).
    if let Some(host) = &options.extension_host {
        let runtime = host.runtime();
        for registration in runtime.take_pending_provider_registrations() {
            match serde_json::from_value::<crate::core::model_runtime::ProviderConfigInput>(
                registration.config,
            ) {
                Ok(config) => {
                    if let Err(error) = model_runtime
                        .register_provider(&registration.name, config)
                        .await
                    {
                        tracing::warn!(
                            "extension \"{}\" provider error: {error}",
                            registration.extension_path
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    "extension \"{}\" provider error: {error}",
                    registration.extension_path
                ),
            }
        }
        for registration in runtime.take_pending_native_provider_registrations() {
            if let Err(error) = model_runtime
                .register_native_provider(registration.provider)
                .await
            {
                tracing::warn!(
                    "extension \"{}\" provider error: {error}",
                    registration.extension_path
                );
            }
        }
        for registration in runtime.take_pending_virtual_model_registrations() {
            if let Err(error) = model_runtime
                .register_virtual_model(registration.definition, registration.route)
                .await
            {
                tracing::warn!(
                    "extension \"{}\" virtual model error: {error}",
                    registration.extension_path
                );
            }
        }
    }

    // Check if the session has existing data to restore (sdk.ts:187-190).
    let (existing_messages, existing_thinking_level, has_thinking_entry) = {
        let manager = session_manager.lock().unwrap_or_else(|e| e.into_inner());
        let context = manager.build_session_context();
        let has_thinking_entry = manager
            .get_branch(None)
            .iter()
            .any(|entry| entry.type_tag() == "thinking_level_change");
        (context.messages, context.thinking_level, has_thinking_entry)
    };
    let has_existing_session = !existing_messages.is_empty();

    // Assistant messages name the physical model that answered, so a virtual
    // selection is only in `model_change` entries (sdk.ts:196-204).
    let session_selection = {
        let manager = session_manager.lock().unwrap_or_else(|e| e.into_inner());
        let branch = manager.get_branch(None);
        let typed: Vec<SessionEntry> = branch
            .iter()
            .filter_map(|entry| entry.known().cloned())
            .collect();
        drop(manager);
        crate::core::virtual_models::get_branch_selection(&typed, |provider, id| {
            model_runtime.get_model(provider, id)
        })
    };

    let mut model = options.model;
    let mut model_fallback_message: Option<String> = None;

    // If the session has data, try to restore the model from it. The whole
    // branch requires a recorded selection (sdk.ts:196 `existingSession.model`)
    // — a session with messages but no model_change entry falls through to
    // findInitialModel, like upstream.
    if model.is_none()
        && has_existing_session
        && let Some((saved_provider, saved_model_id)) = &session_selection
    {
        if let Some(restored) = model_runtime.get_model(saved_provider, saved_model_id)
            && model_runtime.has_configured_auth(&restored.provider)
        {
            model = Some(restored);
        }
        if model.is_none() {
            model_fallback_message = Some(format!(
                "Could not restore model {saved_provider}/{saved_model_id}"
            ));
        }
    }

    // If still no model, use findInitialModel (sdk.ts:207-222).
    if model.is_none() {
        let (default_provider, default_model_id, default_thinking, default_thinking_levels) = {
            let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
            let settings = loader.settings_manager();
            (
                settings.get_default_provider(),
                settings.get_default_model(),
                settings.get_default_thinking_level(),
                settings.get_all_model_thinking_levels(),
            )
        };
        let result = find_initial_model(FindInitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: has_existing_session,
            default_provider: default_provider.as_deref(),
            default_model_id: default_model_id.as_deref(),
            default_thinking_level: default_thinking,
            model_thinking_levels: Some(&default_thinking_levels),
            model_runtime: &model_runtime,
        })
        .await
        .map_err(RpiError::Session)?;
        model = result.model;
        if model.is_none() {
            model_fallback_message = Some(format_no_models_available_message());
        } else if let (Some(message), Some(current)) =
            (model_fallback_message.take(), model.as_ref())
        {
            model_fallback_message = Some(format!(
                "{message}. Using {}/{}",
                current.provider, current.id
            ));
        }
    }

    // Thinking level (sdk.ts:253-278): CLI > resumed entry > per-model >
    // global > medium. A resumed branch without a thinking entry goes
    // straight to the global default; the per-model override is only
    // consulted for a fresh session (upstream special case, issue #72).
    let resumed = if has_existing_session {
        if has_thinking_entry {
            ResumedThinking::Present(parse_thinking_level_str(&existing_thinking_level))
        } else {
            ResumedThinking::Missing
        }
    } else {
        ResumedThinking::NotResumed
    };
    let (per_model_thinking, default_thinking) = {
        let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
        let settings = loader.settings_manager();
        (
            model
                .as_ref()
                .and_then(|model| settings.get_model_thinking_level(&model.provider, &model.id)),
            settings.get_default_thinking_level(),
        )
    };
    let thinking_level = resolve_initial_thinking(ThinkingInputs {
        cli: options.thinking_level,
        resumed,
        per_model: per_model_thinking,
        global: default_thinking,
    });
    let thinking_level = match &model {
        None => ThinkingLevel::Off,
        Some(model) => rpi_ai::models::clamp_thinking_level(model, thinking_level),
    };

    // Tool set (sdk.ts:281-294 @ 04b97ef00 + 541045ae0):
    // `tools` is either a strict allowlist of names/patterns or a list of
    // only `+name`/`-name` modifiers that adjusts the `defaultTools`
    // selection; `noTools` (all/builtin → none); `excludeTools` matches
    // names and patterns and filters the result last. Extension tools such
    // as `codemode`/`tool_search` are nameable here (R3.10.3).
    if let Some(tools) = &options.tools
        && let Some(error) = crate::core::tool_names::get_tool_list_error(tools)
    {
        return Err(RpiError::Settings(format!("Invalid tools option: {error}")));
    }
    let default_active_tool_names: Vec<String> = crate::core::settings_manager::DEFAULT_TOOL_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let configured_default_tool_names: Option<Vec<String>> = {
        let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
        loader.settings_manager().get_default_tools()
    };
    // `defaultToolNames` (sdk.ts:284): `noTools` (all or builtin) means no
    // default selection.
    let default_tool_names: Vec<String> = match options.no_tools {
        Some(_) => Vec::new(),
        None => configured_default_tool_names.unwrap_or_else(|| default_active_tool_names.clone()),
    };
    // `toolModifiers` (sdk.ts:285-288): a `tools` list of only
    // `+name`/`-name` entries changes the default selection instead of
    // replacing it.
    let tool_modifiers: Option<Vec<String>> = options
        .tools
        .as_ref()
        .filter(|tools| {
            tools
                .iter()
                .any(|entry| crate::core::tool_names::is_tool_modifier(entry))
        })
        .cloned();
    let selected_tool_names: Option<Vec<String>> = match &tool_modifiers {
        Some(modifiers) => Some(crate::core::tool_names::apply_tool_modifiers(
            &default_tool_names,
            modifiers,
        )),
        None => options.tools.clone(),
    };
    let allowed_tool_names: Option<Vec<String>> = match &tool_modifiers {
        Some(_) => {
            if matches!(options.no_tools, Some(NoTools::All)) {
                selected_tool_names.clone()
            } else {
                None
            }
        }
        None => options.tools.clone().or(match options.no_tools {
            Some(NoTools::All) => Some(Vec::new()),
            _ => None,
        }),
    };
    let excluded_matcher = options
        .exclude_tools
        .as_ref()
        .map(|names| crate::core::tool_names::ToolNameMatcher::new(names));
    let initial_active_tool_names: Vec<String> = selected_tool_names
        .clone()
        .unwrap_or_else(|| default_tool_names.clone())
        .into_iter()
        .filter(|name| {
            !excluded_matcher
                .as_ref()
                .is_some_and(|matcher| matcher.matches(name))
        })
        .collect();
    let uses_default_tools =
        (options.tools.is_none() || tool_modifiers.is_some()) && options.no_tools.is_none();

    // convertToLlm with the blockImages filter (sdk.ts:256-290).
    let convert_to_llm = {
        let loader = resource_loader.clone();
        Arc::new(move |messages: Vec<AgentMessage>| {
            let loader = loader.clone();
            Box::pin(async move {
                let converted = rpi_agent::convert_to_llm(&messages);
                let block_images = {
                    let loader = loader.lock().unwrap_or_else(|e| e.into_inner());
                    loader.settings_manager().get_block_images()
                };
                if !block_images {
                    return converted;
                }
                converted
                    .into_iter()
                    .map(|message| match message {
                        Message::User(mut user) => {
                            if let rpi_ai::types::UserContent::Blocks(blocks) = &mut user.content {
                                filter_user_image_blocks(blocks);
                            }
                            Message::User(user)
                        }
                        Message::ToolResult(mut tool_result) => {
                            filter_tool_result_image_blocks(&mut tool_result.content);
                            Message::ToolResult(tool_result)
                        }
                        other => other,
                    })
                    .collect()
            }) as BoxFuture<'static, Vec<Message>>
        })
    };

    // Agent stream function (sdk.ts:302-330) with provider retry/timeout
    // settings and the extension header hook.
    let extension_runner: Arc<dyn crate::core::extensions::ExtensionRunner> =
        match &options.extension_host {
            Some(host) => Arc::new(
                crate::core::extension_host_adapter::ExtensionHostAdapter::new(host.clone()),
            ),
            None => NoopExtensionRunner::shared(),
        };
    let extension_runner_ref = new_extension_runner_ref(extension_runner);
    // Cache warmer (#9668, c596d09d9; sdk.ts:307-312): created before the
    // stream function so session requests can arm it. Mode is re-read per
    // decision; the decide hook routes through the extension runner
    // (sdk.ts:311: `emitCacheWarmingDecision(event) ?? event.action`).
    let cache_warmer = std::sync::Arc::new(crate::core::cache_warming::CacheWarmer::new(
        crate::core::cache_warming::CacheWarmerDeps {
            models: model_runtime.clone(),
            session: session_manager.clone(),
            get_mode: {
                let loader = resource_loader.clone();
                Arc::new(move || {
                    let loader = loader.lock().unwrap_or_else(|e| e.into_inner());
                    loader.settings_manager().get_cache_warming_mode()
                })
            },
            decide: {
                let runner_ref = extension_runner_ref.clone();
                Arc::new(move |event| {
                    let runner_ref = runner_ref.clone();
                    Box::pin(async move {
                        let runner = crate::core::extensions::read_runner(&runner_ref);
                        runner.emit_cache_warming_decision(event).await
                    }) as crate::core::cache_warming::DecideFuture
                })
            },
        },
    ));
    // `agent` is created after the stream function that references it;
    // the OnceLock cell breaks the cycle (upstream assigns the hoisted
    // `let agent` binding, sdk.ts:368-376). Unset → warming never starts
    // (no requests exist before the agent does).
    let agent_cell: Arc<std::sync::OnceLock<Arc<Agent>>> = Arc::new(std::sync::OnceLock::new());
    // `configureHttpDispatcher(this.settingsManager.getHttpIdleTimeoutMs())`
    // (interactive-mode.ts:2063) equivalent: the session's stream function
    // reads the shared slot for its default idle budget, and the settings
    // chain reconfigures it at runtime (`/settings` arm, session rebind,
    // `/reload`). Seeded from the settings manager so construction keeps
    // upstream's startup configuration step.
    let http_dispatcher = {
        let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
        let timeout_ms = loader
            .settings_manager()
            .get_http_idle_timeout_ms()
            .unwrap_or(crate::core::settings_manager::DEFAULT_HTTP_IDLE_TIMEOUT_MS);
        Arc::new(crate::core::http_dispatcher::HttpDispatcher::new(
            timeout_ms,
        ))
    };
    let stream_fn = {
        let model_runtime = model_runtime.clone();
        let loader = resource_loader.clone();
        let runner_ref = extension_runner_ref.clone();
        let cache_warmer = cache_warmer.clone();
        let agent_cell = agent_cell.clone();
        let session_manager_for_warming = session_manager.clone();
        let http_dispatcher = http_dispatcher.clone();
        Arc::new(
            move |model: Model,
                  context: rpi_ai::types::TranscriptContext,
                  options: StreamOptions| {
                let model_runtime = model_runtime.clone();
                let loader = loader.clone();
                let runner_ref = runner_ref.clone();
                let (retry, websocket_connect_timeout_ms) = {
                    let loader = loader.lock().unwrap_or_else(|e| e.into_inner());
                    let settings = loader.settings_manager();
                    (
                        settings.get_provider_retry_settings(),
                        settings.get_websocket_connect_timeout_ms().unwrap_or(None),
                    )
                };
                // SDKs treat timeout=0 as 0ms; use max int32 to effectively
                // disable (sdk.ts:305-308). The value feeds idle-timeout
                // budgets upstream (undici headersTimeout/bodyTimeout): the
                // connect phase, the headers wait, and inter-chunk body gaps
                // — never the stream's total duration (see
                // rpi-ai/src/api/stream_timeouts.rs). The budget lives on
                // the shared dispatcher slot so `/settings` reconfigures
                // the live session without a restart.
                let effective_timeout_ms = effective_http_idle_timeout_ms(&http_dispatcher);
                let mut stream_options = options;
                stream_options.timeout_ms = stream_options
                    .timeout_ms
                    .or(retry.timeout_ms)
                    .or(Some(effective_timeout_ms));
                stream_options.websocket_connect_timeout_ms = stream_options
                    .websocket_connect_timeout_ms
                    .or(websocket_connect_timeout_ms);
                stream_options.max_retries = stream_options
                    .max_retries
                    .or(retry.max_retries.map(|r| r as u32));
                stream_options.max_retry_delay_ms = stream_options
                    .max_retry_delay_ms
                    .or(Some(retry.max_retry_delay_ms));
                // Upstream routes the agent path through `streamSimple`
                // (sdk.ts:36/312) so `reasoning` reaches the adapters'
                // thinking mapping; the rpi `StreamFn` shape (design §4.4)
                // carries plain `StreamOptions`, so the conversion happens
                // here: `StreamOptions.reasoning` (bound by the agent loop
                // each turn) → `SimpleStreamOptions.reasoning`, plus the
                // settings `thinking_budgets` (the same source that seeds
                // `AgentOptions.thinking_budgets` below). The plain `stream`
                // path would drop both fields — adapter reasoning mapping
                // lives only in `stream_simple` (design §3.3), which is why
                // sessions recorded no thinking blocks despite a non-off
                // thinking level.
                //
                // `thinking_budgets` is re-read from settings on every
                // stream call, so mid-session settings changes take effect
                // on the next request. `AgentOptions.thinking_budgets`
                // below is a creation-time snapshot that rides
                // `AgentLoopConfig` for upstream prepareNextTurn parity
                // (D-010) but is never bound into `StreamOptions` — so the
                // two channels intentionally differ in timing, and only
                // this per-call read reaches the provider.
                let thinking_budgets = {
                    let loader = loader.lock().unwrap_or_else(|e| e.into_inner());
                    thinking_budgets_to_ai(loader.settings_manager().get_thinking_budgets())
                };
                let simple = rpi_ai::types::SimpleStreamOptions {
                    reasoning: stream_options
                        .reasoning
                        .and_then(rpi_ai::types::ThinkingLevel::from_model_level),
                    thinking_budgets,
                    stream: stream_options,

                    tool_choice: None,
                };
                let stream_options_with_headers = rpi_ai::models::ModelsSimpleStreamOptions {
                    simple,
                    transform_headers: Some(Arc::new({
                        let runner_ref = runner_ref.clone();
                        move |headers| {
                            let runner = crate::core::extensions::read_runner(&runner_ref);
                            Box::pin(async move {
                                if runner.has_handlers("before_provider_headers") {
                                    runner.emit_before_provider_headers(headers).await
                                } else {
                                    headers
                                }
                            })
                                as BoxFuture<'static, rpi_ai::types::ProviderHeaders>
                        }
                    })),
                };
                // V16-12 FR-B R4: a failed `prepareRequest` route is answered
                // here (upstream rejects the hook promise and
                // `handleRunFailure` synthesizes the error response; the rpi
                // hook has no error channel). The failure names the virtual
                // model, so the error response records it — and the router
                // is not called a second time.
                if let Some(message) = stream_options_with_headers
                    .simple
                    .stream
                    .session_id
                    .as_deref()
                    .and_then(|session_id| {
                        model_runtime.take_virtual_route_failure(
                            session_id,
                            &model.provider,
                            &model.id,
                        )
                    })
                {
                    let stream = rpi_ai::api::lazy::lazy_stream(&model, async move {
                        Err(rpi_ai::auth::resolve::ModelsError::new(
                            rpi_ai::auth::resolve::ModelsErrorCode::Stream,
                            message,
                        ))
                    });
                    return Box::pin(stream)
                        as rpi_agent::BoxStream<'static, rpi_ai::types::StreamEvent>;
                }
                // Arm the cache warmer from session requests only
                // (sdk.ts:383-384, #9668): compaction and summaries carry
                // their own routing ids (`session_id` differs), so only the
                // conversation request replaces the cache entry.
                if stream_options_with_headers
                    .simple
                    .stream
                    .session_id
                    .as_deref()
                    == Some(
                        session_manager_for_warming
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_session_id(),
                    )
                {
                    // `cacheContextIsCurrent(model)` (sdk.ts:340-352): keep
                    // warming while the transcript still extends this
                    // request's prefix and the model is unchanged. Upstream
                    // compares message identity; Rust translates to value
                    // equality (equivalent content at the same indices is
                    // the same conversation prefix for cache purposes —
                    // identity does not exist for value types).
                    if let Some(agent) = agent_cell.get() {
                        let request_model = (model.provider.clone(), model.id.clone());
                        let request_messages = agent.state().messages;
                        let cell = agent_cell.clone();
                        let is_current: crate::core::cache_warming::IsCurrent =
                            Arc::new(move || {
                                let Some(agent) = cell.get() else {
                                    return false;
                                };
                                let state = agent.state();
                                state.model.provider == request_model.0
                                    && state.model.id == request_model.1
                                    && request_messages.len() <= state.messages.len()
                                    && request_messages
                                        .iter()
                                        .zip(state.messages.iter())
                                        .all(|(requested, current)| requested == current)
                            });
                        // #9548: the request context is the normalized
                        // transcript; the facade re-normalizes (no-op).
                        let facade_context = rpi_ai::types::Context {
                            system_prompt: None,
                            messages: context.messages.clone(),
                            tools: None,
                        };
                        cache_warmer.start(
                            crate::core::cache_warming::CacheWarmRequest {
                                model: model.clone(),
                                context: facade_context,
                                options: stream_options_with_headers.clone(),
                            },
                            is_current,
                        );
                    }
                }
                let facade_context = rpi_ai::types::Context {
                    system_prompt: None,
                    messages: context.messages,
                    tools: None,
                };
                let stream = model_runtime.stream_simple(
                    &model,
                    &facade_context,
                    Some(stream_options_with_headers),
                );
                // V16-06 FR-F R1: `provider_stream_event` — a notification per
                // parsed provider stream event, emitted in stream order
                // (handlers awaited before the consumer sees the event) and
                // never persisted. rpi adapters parse straight into pi
                // `StreamEvent`s, so `data` is the parsed event JSON (the
                // closest carrier equivalent of upstream's pre-normalization
                // observation; registered in the task's implementation
                // decisions).
                let runner_ref_for_stream = runner_ref.clone();
                let stream_provider = model.provider.clone();
                let stream_api = model.api.to_string();
                let stream_model = model.id.clone();
                Box::pin(futures::StreamExt::then(stream, move |event| {
                    let runner_ref = runner_ref_for_stream.clone();
                    let provider = stream_provider.clone();
                    let api = stream_api.clone();
                    let model_id = stream_model.clone();
                    async move {
                        let runner = crate::core::extensions::read_runner(&runner_ref);
                        if runner.has_handlers("provider_stream_event") {
                            let data =
                                serde_json::to_value(&event).unwrap_or(serde_json::Value::Null);
                            runner
                                .emit_event(
                                    "provider_stream_event",
                                    serde_json::json!({
                                        "type": "provider_stream_event",
                                        "provider": provider,
                                        "api": api,
                                        "model": model_id,
                                        "data": data,
                                    }),
                                )
                                .await;
                        }
                        event
                    }
                })) as rpi_agent::BoxStream<'static, rpi_ai::types::StreamEvent>
            },
        )
    };

    let session_id = session_manager
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_session_id()
        .to_owned();
    let (steering_mode, follow_up_mode, transport, thinking_budgets, max_retry_delay_ms) = {
        let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
        let settings = loader.settings_manager();
        (
            settings.get_steering_mode(),
            settings.get_follow_up_mode(),
            settings.get_transport(),
            settings.get_thinking_budgets(),
            settings.get_provider_retry_settings().max_retry_delay_ms,
        )
    };

    let runner_ref_for_hooks = extension_runner_ref.clone();
    let mut agent_options = AgentOptions::new(stream_fn);
    agent_options.initial_state = InitialAgentState {
        system_prompt: Some(String::new()),
        model: model.clone(),
        thinking_level: Some(thinking_level),
        tools: Some(Vec::new()),
        messages: None,
    };
    agent_options.convert_to_llm = Some(convert_to_llm);
    agent_options.transform_context = Some(Arc::new(move |messages, _signal| {
        let runner = crate::core::extensions::read_runner(&runner_ref_for_hooks);
        Box::pin(async move { runner.emit_context(messages).await })
            as BoxFuture<'static, Vec<AgentMessage>>
    }));
    agent_options.on_payload = Some(Arc::new({
        let runner_ref = extension_runner_ref.clone();
        move |payload, _model| {
            let runner = crate::core::extensions::read_runner(&runner_ref);
            Box::pin(async move {
                if runner.has_handlers("before_provider_request") {
                    Some(runner.emit_before_provider_request(payload).await)
                } else {
                    Some(payload)
                }
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Option<serde_json::Value>> + Send>,
                >
        }
    }));
    agent_options.session_id = Some(session_id);
    agent_options.steering_mode = Some(steering_mode);
    agent_options.follow_up_mode = Some(follow_up_mode);
    agent_options.transport = Some(transport);
    agent_options.thinking_budgets = thinking_budgets_to_ai(thinking_budgets);
    agent_options.max_retry_delay_ms = Some(max_retry_delay_ms);
    // Tool interception + provider response hooks read the runner at
    // execution time (agent-session.ts:459-462 `_installAgentToolHooks`), so
    // a runner swap needs no reinstall.
    agent_options.before_tool_call = Some(
        crate::core::extensions::extension_before_tool_call_hook(extension_runner_ref.clone()),
    );
    agent_options.after_tool_call = Some(after_tool_call_with_image_normalization(
        extension_runner_ref.clone(),
        resource_loader.clone(),
        agent_cell.clone(),
    ));
    agent_options.on_response = Some(crate::core::extensions::extension_on_response_callback(
        extension_runner_ref.clone(),
    ));

    let agent = Arc::new(Agent::new(agent_options));
    // Complete the cache-warmer cycle: the stream function can now observe
    // agent state for `isCurrent` checks (#9668; sdk.ts:368-376 hoisted
    // assignment).
    let _ = agent_cell.set(agent.clone());

    // Restore messages / save initial entries (sdk.ts:362-374).
    if has_existing_session {
        agent.set_messages(existing_messages);
        if !has_thinking_entry {
            let result = session_manager
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_thinking_level_change(thinking_level_str(thinking_level));
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
        }
    } else {
        if let Some(model) = &model {
            let result = session_manager
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_model_change(&model.provider, &model.id);
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
        }
        let result = session_manager
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_thinking_level_change(thinking_level_str(thinking_level));
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
    }

    let session = AgentSession::new(AgentSessionConfig {
        agent,
        session_manager,
        cwd: cwd.to_string_lossy().into_owned(),
        scoped_models: options.scoped_models,
        resource_loader,
        custom_tools: options.custom_tools,
        model_runtime,
        initial_active_tool_names: Some(initial_active_tool_names),
        uses_default_tools,
        default_tool_modifiers: tool_modifiers.unwrap_or_default(),
        allowed_tool_names,
        excluded_tool_names: options.exclude_tools,
        extension_runner_ref,
        session_start_event: options.session_start_event.unwrap_or(SessionStartEvent {
            reason: crate::core::extensions::SessionStartReason::Startup,
            previous_session_file: None,
        }),
        cache_warmer: Some(cache_warmer),
        http_dispatcher: Some(http_dispatcher),
    });

    Ok(CreateAgentSessionResult {
        session,
        model_fallback_message,
        services: provided_services,
    })
}

/// The effective `StreamOptions::timeout_ms` for a request, read from the
/// session's [`HttpDispatcher`](crate::core::http_dispatcher::HttpDispatcher)
/// slot at call time. Upstream maps a configured `0` ("disabled") to the TS
/// SDKs' max-int32 convention (sdk.ts:305-308); the stream-timeout helpers
/// treat zero as "no budget" themselves, so the mapping preserves the
/// upstream option value in recorded requests.
fn effective_http_idle_timeout_ms(
    dispatcher: &crate::core::http_dispatcher::HttpDispatcher,
) -> u64 {
    match dispatcher.timeout_ms() {
        0 => 2_147_483_647,
        timeout_ms => timeout_ms,
    }
}

/// `Image reading is disabled.` placeholder (sdk.ts:271).
const IMAGE_PLACEHOLDER: &str = "Image reading is disabled.";

/// Filter image blocks out of user content, replacing them with a deduped
/// text placeholder (sdk.ts:262-289).
fn filter_user_image_blocks(blocks: &mut Vec<rpi_ai::types::UserContentBlock>) {
    use rpi_ai::types::UserContentBlock;
    let mut result: Vec<UserContentBlock> = Vec::with_capacity(blocks.len());
    for block in std::mem::take(blocks) {
        let block = match block {
            UserContentBlock::Image(_) => UserContentBlock::Text(TextContent {
                text: IMAGE_PLACEHOLDER.to_owned(),
                text_signature: None,
            }),
            other => other,
        };
        let is_placeholder =
            matches!(&block, UserContentBlock::Text(t) if t.text == IMAGE_PLACEHOLDER);
        let last_placeholder =
            matches!(result.last(), Some(UserContentBlock::Text(t)) if t.text == IMAGE_PLACEHOLDER);
        if !(is_placeholder && last_placeholder) {
            result.push(block);
        }
    }
    *blocks = result;
}

/// Tool-result variant of [`filter_user_image_blocks`].
fn filter_tool_result_image_blocks(blocks: &mut Vec<rpi_ai::types::ToolResultContent>) {
    use rpi_ai::types::ToolResultContent;
    let mut result: Vec<ToolResultContent> = Vec::with_capacity(blocks.len());
    for block in std::mem::take(blocks) {
        let block = match block {
            ToolResultContent::Image(_) => ToolResultContent::Text(TextContent {
                text: IMAGE_PLACEHOLDER.to_owned(),
                text_signature: None,
            }),
            other => other,
        };
        let is_placeholder =
            matches!(&block, ToolResultContent::Text(t) if t.text == IMAGE_PLACEHOLDER);
        let last_placeholder = matches!(result.last(), Some(ToolResultContent::Text(t)) if t.text == IMAGE_PLACEHOLDER);
        if !(is_placeholder && last_placeholder) {
            result.push(block);
        }
    }
    *blocks = result;
}

/// `afterToolCall` hook combining the extension `tool_result` hook with
/// image normalization (agent-session.ts:501-531, upstream commit b0e05b442).
///
/// Upstream runs the extension `tool_result` hook first, then normalizes the
/// resulting content (`hookResult?.content ?? result.content`) through
/// `normalizeToolResultImages` so images injected or replaced by extensions
/// are covered too (agent-session.ts:517-520).
///
/// `images.autoResize` is re-read from settings on every invocation so
/// mid-session changes take effect on the next tool call.
fn after_tool_call_with_image_normalization(
    runner_ref: crate::core::extensions::ExtensionRunnerRef,
    resource_loader: Arc<Mutex<crate::core::resource_loader::DefaultResourceLoader>>,
    agent_cell: Arc<std::sync::OnceLock<Arc<rpi_agent::Agent>>>,
) -> rpi_agent::agent_loop::AfterToolCallFn {
    let extension_hook = extension_after_tool_call_hook(runner_ref);
    Arc::new(
        move |context: rpi_agent::agent_loop::AfterToolCallContext,
              signal: tokio_util::sync::CancellationToken| {
            let extension_hook = extension_hook.clone();
            let resource_loader = resource_loader.clone();
            let agent_cell = agent_cell.clone();
            Box::pin(async move {
                // Step 1: extension tool_result hook (agent-session.ts:501-514).
                let extension_result = extension_hook(context.clone(), signal).await?;

                // Step 2: resolve content (agent-session.ts:516).
                let content = extension_result
                    .as_ref()
                    .and_then(|r| r.content.clone())
                    .unwrap_or_else(|| context.result.content.clone());

                // Step 3: read autoResize from settings and the current
                // model's resize profile (agent-session.ts:517-520
                // @ f5c946480).
                let (auto_resize, resize_options) = {
                    let loader = resource_loader.lock().unwrap_or_else(|e| e.into_inner());
                    let auto_resize = loader.settings_manager().get_image_auto_resize();
                    drop(loader);
                    let resize_options = agent_cell
                        .get()
                        .and_then(|agent| {
                            crate::core::agent_session::model_or_none(&agent.state().model)
                        })
                        .as_ref()
                        .and_then(crate::tools::image_process::resolved_image_resize_options);
                    (auto_resize, resize_options)
                };

                // Step 4: normalize (agent-session.ts:518-520).
                let normalized = crate::tools::tool_result_images::normalize_tool_result_images(
                    content,
                    auto_resize,
                    resize_options,
                );

                // Step 5: assemble final override (agent-session.ts:522-531).
                // If the extension hook returned None and normalization didn't
                // change anything, return None (no override).
                if extension_result.is_none() && !normalized.changed {
                    return Ok(None);
                }

                // `structuredContent: hookResult ? hookResult.structuredContent
                // : result.structuredContent` (agent-session.ts:692 @
                // b4afdddf): without a hook patch the executed result's
                // structured content survives image normalization; with one,
                // the patch decides (null when a handler replaced `content`
                // without restating it).
                let structured_content = match &extension_result {
                    Some(result) => result.structured_content.clone(),
                    None => context.result.structured_content.clone(),
                };
                let extension_result = extension_result.unwrap_or_default();
                Ok(Some(rpi_agent::agent_loop::AfterToolCallResult {
                    content: Some(normalized.content),
                    details: extension_result.details,
                    structured_content,
                    is_error: extension_result.is_error.or(Some(context.is_error)),
                    usage: extension_result.usage,
                    terminate: None,
                }))
            })
                as futures::future::BoxFuture<
                    'static,
                    Result<
                        Option<rpi_agent::agent_loop::AfterToolCallResult>,
                        rpi_agent::AgentError,
                    >,
                >
        },
    )
}

fn parse_thinking_level_str(level: &str) -> ThinkingLevel {
    crate::cli::args::parse_thinking_level(level).unwrap_or(DEFAULT_THINKING_LEVEL)
}

/// Settings `ThinkingBudgetsSettings` → pi-ai `ThinkingBudgets`. Upstream
/// passes the settings value through `Agent.thinkingBudgets` into
/// `SimpleStreamOptions.thinkingBudgets` (sdk.ts); the agent path here uses
/// the same source both for `AgentOptions` and for the per-call
/// `stream_simple` conversion.
fn thinking_budgets_to_ai(
    budgets: Option<crate::core::settings_manager::ThinkingBudgetsSettings>,
) -> Option<rpi_ai::types::ThinkingBudgets> {
    budgets.map(|budgets| rpi_ai::types::ThinkingBudgets {
        minimal: budgets.minimal.map(|v| v as u32),
        low: budgets.low.map(|v| v as u32),
        medium: budgets.medium.map(|v| v as u32),
        high: budgets.high.map(|v| v as u32),
    })
}

fn thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// `ModelRuntime` satisfies the warmer's `streamSimple` view (#9668;
/// cache-warmer.ts:162 `Pick<ModelRuntime, "streamSimple">`).
impl crate::core::cache_warming::WarmingModels for ModelRuntime {
    fn warming_stream_simple(
        &self,
        model: &Model,
        context: &rpi_ai::types::Context,
        options: Option<rpi_ai::models::ModelsSimpleStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        self.stream_simple(model, context, options)
    }
}

#[cfg(test)]
mod default_tools_tests {
    //! Port of `packages/coding-agent/test/default-tools-setting.test.ts`
    //! intent (initial selection + precedence matrix), tested at the
    //! settings/chain layers.

    use crate::core::settings_manager::{Settings, SettingsManager, SettingsManagerCreateOptions};

    #[test]
    fn get_default_tools_resolves_modifiers_and_extension_names() {
        // A modifier-only list adds to `DEFAULT_TOOL_NAMES`; extension tool
        // names (`codemode`/`tool_search`) pass through unchanged
        // (R3.10.3, V16-13 FR-C).
        let mut fields = serde_json::Map::new();
        fields.insert(
            "defaultTools".to_string(),
            serde_json::Value::Array(
                ["+codemode", "-write", "+tool_search"]
                    .iter()
                    .map(|s| serde_json::Value::String(s.to_string()))
                    .collect(),
            ),
        );
        let manager = SettingsManager::in_memory(
            Settings::from_map(fields),
            SettingsManagerCreateOptions::default(),
        );
        assert_eq!(
            manager.get_default_tools(),
            Some(vec![
                "read".to_string(),
                "bash".to_string(),
                "edit".to_string(),
                "codemode".to_string(),
                "tool_search".to_string()
            ])
        );
    }

    #[test]
    fn get_default_tools_reads_global_setting() {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "defaultTools".to_string(),
            serde_json::Value::Array(
                ["bash", "edit", "write"]
                    .iter()
                    .map(|s| serde_json::Value::String(s.to_string()))
                    .collect(),
            ),
        );
        let manager = SettingsManager::in_memory(
            Settings::from_map(fields),
            SettingsManagerCreateOptions::default(),
        );
        assert_eq!(
            manager.get_default_tools(),
            Some(vec![
                "bash".to_string(),
                "edit".to_string(),
                "write".to_string()
            ])
        );
    }

    #[test]
    fn get_default_tools_unset_is_none_and_empty_array_is_some_empty() {
        let unset = SettingsManager::in_memory(
            Settings::default(),
            SettingsManagerCreateOptions::default(),
        );
        assert_eq!(unset.get_default_tools(), None);

        let mut fields = serde_json::Map::new();
        fields.insert(
            "defaultTools".to_string(),
            serde_json::Value::Array(Vec::new()),
        );
        let empty = SettingsManager::in_memory(
            Settings::from_map(fields),
            SettingsManagerCreateOptions::default(),
        );
        // Empty array = no built-in tools, extension/SDK tools preserved
        // (541045ae0).
        assert_eq!(empty.get_default_tools(), Some(Vec::new()));
    }
}

#[cfg(test)]
mod http_dispatcher_tests {
    //! #59 R4: the stream function reads the shared dispatcher slot at
    //! request time, so `apply_settings_change` reaches live sessions.

    use crate::core::http_dispatcher::HttpDispatcher;

    use super::effective_http_idle_timeout_ms;

    #[test]
    fn reads_the_slot_live() {
        let dispatcher = HttpDispatcher::new(0);
        // 0 = disabled maps to the TS SDKs' max-int32 convention
        // (sdk.ts:305-308).
        assert_eq!(effective_http_idle_timeout_ms(&dispatcher), 2_147_483_647);
        // A runtime reconfiguration is visible to the next request.
        dispatcher.configure(600_000);
        assert_eq!(effective_http_idle_timeout_ms(&dispatcher), 600_000);
        dispatcher.configure(0);
        assert_eq!(effective_http_idle_timeout_ms(&dispatcher), 2_147_483_647);
    }
}
