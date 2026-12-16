//! `HostActions` implementation bound to an `AgentSession` (T15 W3) — the
//! action half of upstream `runner.bindCore(...)` (agent-session.ts:2356-2439)
//! plus `exec` (exec.ts `execCommand`) and provider registration
//! (agent-session.ts:2433-2438).
//!
//! The actions hold a [`WeakAgentSession`] to break the session → runner
//! ref → host → actions → session Arc cycle; after the session drops,
//! value-returning methods degrade to empty defaults and the rest no-op.

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{ImageContent, UserContent};
use rpi_ext_host::api::{
    DeliverAs, ExecOptions, ExecResult, ExecuteToolOptions, ExecuteToolOutcome, HostActions,
    SendMessageOptions, SendUserMessageOptions, ToolCallApproval,
};
use rpi_ext_host::error::ExtError;
use serde_json::Value;

use crate::core::agent_session::{AgentSession, CustomDeliverAs, WeakAgentSession};
use crate::core::extensions::StreamingBehavior;

/// An error `ClassifierResult` (`classify` never rejects;
/// model-registry.ts:173-179).
fn classifier_error_result(message: impl Into<String>) -> Value {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let result = rpi_ai::types::ClassifierResult {
        api: rpi_ai::types::ApiKind::from(""),
        provider: String::new(),
        model: String::new(),
        answers: std::collections::BTreeMap::new(),
        usage: None,
        stop_reason: rpi_ai::types::ClassifierStopReason::Error,
        error_message: Some(message.into()),
        timestamp,

        response_id: None,
    };
    serde_json::to_value(result).unwrap_or(Value::Null)
}

/// Parse the portable subset of `ModelsClassifierOptions` from the JSON
/// boundary (camelCase). Callback-bearing fields cannot cross and are
/// ignored; `signal` is absorbed by the request-time credential paths.
fn parse_classifier_options(options: &Value) -> Option<rpi_ai::types::ClassifierOptions> {
    let object = options.as_object()?;
    let mut parsed = rpi_ai::types::ClassifierOptions {
        api_key: object
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::to_owned),
        headers: object
            .get("headers")
            .and_then(|headers| serde_json::from_value(headers.clone()).ok()),
        env: object
            .get("env")
            .and_then(|env| serde_json::from_value(env.clone()).ok()),
        timeout_ms: object.get("timeoutMs").and_then(Value::as_u64),
        max_retries: object
            .get("maxRetries")
            .and_then(Value::as_u64)
            .map(|value| value as u32),
        max_retry_delay_ms: object.get("maxRetryDelayMs").and_then(Value::as_u64),
        temperature: object.get("temperature").and_then(Value::as_f64),
        ..Default::default()
    };
    // An all-empty options object is equivalent to none (upstream
    // `options?` semantics).
    if parsed
        .headers
        .as_ref()
        .is_some_and(|headers| headers.is_empty())
    {
        parsed.headers = None;
    }
    Some(parsed)
}

/// A stream that terminates immediately with an `error` event (and error
/// result) — the `ctx.modelRegistry.stream()` answer for setup failures
/// (#8964: "Setup failures produce error events and error results",
/// docs/extensions.md streaming-model-calls section).
fn setup_error_stream(message: &str) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
    use rpi_ai::types::{
        ApiKind, AssistantMessage, AssistantRole, ErrorReason, StopReason, StreamEvent, Usage,
    };
    let stream = rpi_ai::utils::event_stream::AssistantMessageEventStream::new();
    stream.push(StreamEvent::Error {
        reason: ErrorReason::Error,
        error: AssistantMessage {
            role: AssistantRole::Assistant,
            content: vec![],
            api: ApiKind::from(""),
            provider: String::new(),
            model: String::new(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            error_message: Some(message.to_owned()),
            timestamp: 0,
            deferred: None,
            end_turn: None,
            raw_stop_reason: None,
            duration_ms: None,
        },
    });
    stream.end(None);
    stream
}

/// Build and bind the session-backed host actions
/// (`runner.bindCore(actions, ...)`, agent-session.ts:2356).
pub async fn bind_session_actions(
    host: &Arc<rpi_ext_host::host::NativeExtensionHost>,
    session: &AgentSession,
) {
    let actions = Arc::new(SessionHostActions {
        session: session.downgrade(),
        usage: session.usage_registry(),
        host_handle: tokio::runtime::Handle::current(),
    });
    host.bind_actions(actions).await;
    // V16-08 FR-E/H: extensions registering or unregistering an MCP server
    // notify every `mcp_servers_change` handler (loader.ts:464-492 +
    // runner.ts `applyRuntimeChange`). The listener holds a weak session so
    // a stale registry never keeps one alive.
    {
        let registry = host.runtime().mcp_servers();
        let weak = session.downgrade();
        let host_handle = tokio::runtime::Handle::current();
        let registry_for_emit = registry.clone();
        let listener: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let weak = weak.clone();
            let registry = registry_for_emit.clone();
            let handle = host_handle.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                handle.spawn(async move {
                    if let Some(session) = weak.upgrade() {
                        let servers = registry
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .to_json();
                        session
                            .extension_runner()
                            .emit_event(
                                rpi_ext_host::types::EVENT_MCP_SERVERS_CHANGE,
                                serde_json::json!({
                                    "type": rpi_ext_host::types::EVENT_MCP_SERVERS_CHANGE,
                                    "servers": servers,
                                }),
                            )
                            .await;
                    }
                });
            }));
        });
        registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .set_change_listener(Some(listener));
    }
    // `ExtensionContextActions` half (agent-session.ts:2405-2431,
    // runner.ts:336-347).
    host.runtime().set_context_actions(Some(Arc::new(
        crate::core::extension_context::SessionContextActions::new(session),
    )));
}

struct SessionHostActions {
    session: WeakAgentSession,
    /// V16-05 FR-A: the session's usage-provider registry (created with the
    /// session; shared across rebinds of the same session).
    usage: Arc<crate::core::usage_providers::UsageProviderRegistry>,
    /// Host runtime handle captured at bind time. `sendMessage` /
    /// `sendUserMessage` arrive as SYNCHRONOUS extension-ABI callbacks, so
    /// the calling thread can be a plugin-owned runtime worker or even a
    /// bare `std::thread` — `tokio::spawn` there would either land the
    /// future on the wrong runtime or panic with "there is no reactor
    /// running" (and that panic crosses the `extern "C"` trampoline, which
    /// aborts the process). Spawning on this handle keeps the future on
    /// the host runtime regardless of the caller's thread.
    host_handle: tokio::runtime::Handle,
}

impl SessionHostActions {
    fn session(&self) -> Option<AgentSession> {
        self.session.upgrade()
    }

    /// Fire-and-forget with the upstream `.catch(emitError)` mapping
    /// (agent-session.ts:2357-2374).
    fn spawn_reporting(
        &self,
        event: &'static str,
        future: impl std::future::Future<Output = Result<(), crate::error::RpiError>> + Send + 'static,
    ) {
        let Some(session) = self.session() else {
            return;
        };
        let future = async move {
            if let Err(error) = future.await {
                session.extension_runner().emit_error(
                    crate::core::extensions::ExtensionErrorInfo {
                        extension_path: "<runtime>".to_owned(),
                        event: event.to_owned(),
                        error: error.to_string(),
                    },
                );
            }
        };
        // Late calls can race host-runtime shutdown at process exit (a
        // plugin's background runner delivering its final notification):
        // `Handle::spawn` panics once the runtime is dropped, and this
        // whole call chain sits under the `extern "C"` ABI trampoline
        // where a panic aborts. Swallow that shutdown race — there is no
        // session loop left to receive the report anyway.
        let handle = self.host_handle.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            handle.spawn(future);
        }));
    }
}

#[async_trait]
impl HostActions for SessionHostActions {
    /// `sendMessage` → `sendCustomMessage` (agent-session.ts:2357-2365).
    fn send_message(&self, message: Value, options: Option<SendMessageOptions>) {
        let Some(session) = self.session() else {
            return;
        };
        let custom_type = message
            .get("customType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let content: Option<UserContent> = message
            .get("content")
            .cloned()
            .filter(|c| !c.is_null())
            .and_then(|c| serde_json::from_value(c).ok());
        let display = message
            .get("display")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let details = message.get("details").cloned().filter(|d| !d.is_null());
        let options = options.unwrap_or_default();
        let deliver_as = options.deliver_as.map(|deliver| match deliver {
            DeliverAs::Steer => CustomDeliverAs::Steer,
            DeliverAs::FollowUp => CustomDeliverAs::FollowUp,
            DeliverAs::NextTurn => CustomDeliverAs::NextTurn,
        });
        self.spawn_reporting("send_message", async move {
            session
                .send_custom_message(
                    &custom_type,
                    content,
                    display,
                    details,
                    // `triggerTurn` crosses as `undefined` when unset — the
                    // session branches on `!= Some(false)` (steer) vs
                    // `== Some(true)` (run), mirroring agent-session.ts:1497-1508.
                    options.trigger_turn,
                    deliver_as,
                )
                .await
        });
    }

    /// `sendUserMessage` → `sendUserMessage` (agent-session.ts:2366-2373);
    /// content normalization at agent-session.ts:1476-1492.
    /// `expandPromptTemplates` rides through (b987ead35, V14-11 FR-D).
    fn send_user_message(&self, content: Value, options: Option<SendUserMessageOptions>) {
        let Some(session) = self.session() else {
            return;
        };
        let (text, images) = normalize_user_message_content(content);
        let (deliver_as, expand_prompt_templates) = options
            .map(|options| {
                let deliver_as = options.deliver_as.map(|deliver| match deliver {
                    DeliverAs::FollowUp => StreamingBehavior::FollowUp,
                    // `sendUserMessage` has no `nextTurn` upstream (types.ts:1292).
                    DeliverAs::Steer | DeliverAs::NextTurn => StreamingBehavior::Steer,
                });
                (deliver_as, options.expand_prompt_templates)
            })
            .unwrap_or((None, None));
        self.spawn_reporting("send_user_message", async move {
            session
                .send_user_message(&text, images, deliver_as, expand_prompt_templates)
                .await
        });
    }

    /// `appendEntry` (agent-session.ts:2375-2382).
    fn append_entry(&self, custom_type: &str, data: Option<Value>) {
        if let Some(session) = self.session() {
            session.append_entry(custom_type, data);
        }
    }

    /// `appendUsage` (agent-session.ts:3656-3659 @ 23b38e60): validate the
    /// raw usage JSON into `Usage` and append the entry (emits
    /// `entry_appended` inside the session).
    fn append_usage(
        &self,
        record: rpi_ext_host::types::UsageRecord,
    ) -> Result<(), rpi_ext_host::error::ExtError> {
        let usage: rpi_ai::types::Usage = serde_json::from_value(record.usage)
            .map_err(|error| rpi_ext_host::error::ExtError::InvalidInput(error.to_string()))?;
        if let Some(session) = self.session() {
            session.append_usage(
                &record.kind,
                &record.provider,
                &record.model,
                usage,
                record.note.as_deref(),
            );
        }
        Ok(())
    }

    /// `setSessionName` (agent-session.ts:2383-2385) — fires
    /// `session_info_changed` inside.
    fn set_session_name(&self, name: &str) {
        if let Some(session) = self.session() {
            session.set_session_name(name);
        }
    }

    /// `getSessionName` (agent-session.ts:2386-2388).
    fn get_session_name(&self) -> Option<String> {
        self.session().and_then(|session| session.session_name())
    }

    /// `setLabel` (agent-session.ts:2389-2391); `None` clears.
    fn set_label(&self, entry_id: &str, label: Option<&str>) {
        if let Some(session) = self.session() {
            let result = session
                .session_manager()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .append_label_change(entry_id, label);
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
        }
    }

    /// `exec` (loader.ts:334-337 → exec.ts `execCommand`): the default cwd
    /// is the extension's load-time cwd, which the host sets to the session
    /// cwd (`resolvePath(cwd)`, loader.ts:493).
    async fn exec(
        &self,
        command: &str,
        args: &[String],
        options: Option<ExecOptions>,
    ) -> Result<ExecResult, ExtError> {
        let cwd = options
            .as_ref()
            .and_then(|o| o.cwd.clone())
            .unwrap_or_else(|| {
                self.session()
                    .map(|session| session.cwd().to_owned())
                    .unwrap_or_else(|| "/".to_owned())
            });
        exec_command(command, args, &cwd, options).await
    }

    /// `getActiveTools` (agent-session.ts:2393).
    fn get_active_tools(&self) -> Vec<String> {
        self.session()
            .map(|session| session.get_active_tool_names())
            .unwrap_or_default()
    }

    /// `getAllTools` (agent-session.ts:2394) — `ToolInfo[]` JSON.
    fn get_all_tools(&self) -> Vec<Value> {
        self.session()
            .map(|session| session.get_all_tools())
            .unwrap_or_default()
    }

    fn tool_reaches(&self, name: &str, input: Value) -> Option<Value> {
        self.session()
            .and_then(|session| session.tool_reaches(name, input))
    }

    /// `setActiveTools` (agent-session.ts:2395 → :926-941): unknown names
    /// are silently ignored inside `set_active_tools_by_name`.
    fn set_active_tools(&self, tool_names: Vec<String>) {
        if let Some(session) = self.session() {
            session.set_active_tools_by_name(tool_names);
        }
    }

    /// `setToolExposures` (V16-14): session-scoped exposure overrides; the
    /// session rebuilds the registry once and answers the applied names.
    fn set_tool_exposures(
        &self,
        exposures: Vec<(String, rpi_ext_host::types::ToolExposure)>,
    ) -> Vec<String> {
        self.session()
            .map(|session| session.set_tool_exposures(&exposures))
            .unwrap_or_default()
    }

    /// `clearToolExposures` (V16-14): drop the overrides so the named tools
    /// return to their registered exposure.
    fn clear_tool_exposures(&self, names: Vec<String>) -> Vec<String> {
        self.session()
            .map(|session| session.clear_tool_exposures(&names))
            .unwrap_or_default()
    }

    /// `refreshTools` (agent-session.ts:2395 → `_refreshToolRegistry`).
    fn refresh_tools(&self) {
        if let Some(session) = self.session() {
            session.refresh_extension_tools();
        }
    }

    /// `getCommands` (agent-session.ts:2396 → :2332-2355).
    fn get_commands(&self) -> Vec<Value> {
        self.session()
            .map(|session| session.get_commands_info())
            .unwrap_or_default()
    }

    /// `setModel` (agent-session.ts:2397-2400): no configured auth → false,
    /// no switch. Thinking-level re-clamping happens inside `set_model`.
    async fn set_model(&self, model: Value) -> bool {
        let Some(session) = self.session() else {
            return false;
        };
        let model: rpi_ai::types::Model = match serde_json::from_value(model) {
            Ok(model) => model,
            Err(error) => {
                tracing::warn!("extension setModel with malformed model: {error}");
                return false;
            }
        };
        if !session.model_runtime().has_configured_auth(&model.provider) {
            return false;
        }
        session.set_model(model).await.is_ok()
    }

    /// `getThinkingLevel` (agent-session.ts:2401).
    fn get_thinking_level(&self) -> String {
        self.session()
            .map(|session| thinking_level_str(session.thinking_level()).to_owned())
            .unwrap_or_else(|| "off".to_owned())
    }

    /// `setThinkingLevel` (agent-session.ts:2402): clamps inside
    /// `set_thinking_level`, fires `thinking_level_select` on change.
    fn set_thinking_level(&self, level: &str) {
        if let Some(session) = self.session() {
            match crate::cli::args::parse_thinking_level(level) {
                Some(level) => session.set_thinking_level(level),
                None => tracing::warn!("extension setThinkingLevel with invalid level: {level}"),
            }
        }
    }

    /// `getMode()` (V16-05 FR-B R4): the session's permission mode wire
    /// value. Non-interactive sessions answer `"default"` (the gate lives
    /// in `AgentSession::permission_mode`).
    fn get_mode(&self) -> String {
        self.session()
            .map(|session| session.permission_mode().as_str().to_owned())
            .unwrap_or_else(|| "default".to_owned())
    }

    /// `setMode(mode)` (V16-05 FR-B R4): unknown values are ignored; the
    /// session path dispatches `mode_change` on an actual change.
    fn set_mode(&self, mode: &str) {
        let Some(session) = self.session() else {
            return;
        };
        match crate::core::permission_mode::PermissionMode::parse(mode) {
            Some(mode) => session.set_permission_mode(mode),
            None => tracing::warn!("extension setMode with invalid mode: {mode}"),
        }
    }

    // -- V16-05 FR-A usage-provider framework ---------------------------

    /// `ctx.usage.listProviders()`: explicit settings ∪ user dir ∪ plugin
    /// registrations.
    fn usage_list_providers(&self) -> Vec<String> {
        self.usage.list_providers()
    }

    /// `ctx.usage.fetch(provider, force?)`: serialized script execution with
    /// the last-success cache; failures answer the cached success.
    async fn usage_fetch(&self, provider: &str, force: bool) -> Option<Value> {
        self.usage.fetch(provider, force).await
    }

    /// `ctx.usage.fetchDetailed(provider, force?)`: the detailed
    /// source/stale/error combination; no implicit second request.
    async fn usage_fetch_detailed(&self, provider: &str, force: bool) -> Value {
        self.usage.fetch_detailed(provider, force).await.to_json()
    }

    /// `ctx.usage.cached(provider)`: cache-only, zero scripts and no network.
    async fn usage_cached(&self, provider: &str) -> Value {
        self.usage.cached_result(provider).await.to_json()
    }

    /// `ctx.usage.register(provider, scriptPath)`: plugin registrations are
    /// the lowest resolution priority.
    fn usage_register(&self, provider: &str, script_path: &str) -> Result<(), String> {
        self.usage.register(provider, script_path)
    }

    /// `registerProvider(name, config)` (agent-session.ts:2433-2436 +
    /// runner.ts:387-393). Closure-bearing `ProviderConfig` fields
    /// (`streamSimple` / `oauth` / `refreshModels`) cannot cross the JSON
    /// boundary — they are rejected loudly, not silently dropped.
    async fn register_provider(&self, name: &str, config: Value) -> Result<(), String> {
        let Some(session) = self.session() else {
            return Err("session is gone".to_owned());
        };
        for key in ["streamSimple", "oauth", "refreshModels"] {
            if config.get(key).is_some_and(|v| !v.is_null()) {
                return Err(format!(
                    "ProviderConfig.{key} is not supported by the rpi host (T15 candidate deviation)"
                ));
            }
        }
        let input: crate::core::model_runtime::ProviderConfigInput =
            serde_json::from_value(config).map_err(|error| error.to_string())?;
        session
            .model_runtime()
            .register_provider(name, input)
            .await?;
        Ok(())
    }

    /// `registerProvider(provider)` — native overload
    /// (agent-session.ts:2437-2439).
    async fn register_native_provider(
        &self,
        provider: Arc<dyn rpi_ai::models::Provider>,
    ) -> Result<(), String> {
        let Some(session) = self.session() else {
            return Err("session is gone".to_owned());
        };
        session
            .model_runtime()
            .register_native_provider(provider)
            .await
    }

    /// `unregisterProvider` (agent-session.ts:2440-2442 →
    /// custom-provider.md:190-217): the runtime recomposes the provider and
    /// restores built-in models.
    async fn unregister_provider(&self, name: &str) {
        if let Some(session) = self.session() {
            session.model_runtime().unregister_provider(name).await;
        }
    }

    /// `registerVirtualModel(definition)` (agent-session.ts:2443-2446 @
    /// upstream v0.99.0 + `virtual-models.ts:955-974`). The route callback is
    /// created by the carrier's host-call layer (wasm/native), which is the
    /// only place that holds the guest dispatch handle.
    async fn register_virtual_model(
        &self,
        definition: Value,
        route: rpi_ext_host::types::VirtualModelRouteFn,
    ) -> Result<(), String> {
        let Some(session) = self.session() else {
            return Err("session is gone".to_owned());
        };
        session
            .model_runtime()
            .register_virtual_model(definition, route)
            .await
    }

    /// `unregisterVirtualModel(provider, id)` (agent-session.ts:2447-2450).
    async fn unregister_virtual_model(&self, provider: &str, id: &str) {
        if let Some(session) = self.session() {
            session
                .model_runtime()
                .unregister_virtual_model(provider, id)
                .await;
        }
    }

    // -- v0.11 model-registry actions (model-registry.ts @ 4181f66) ---------

    /// `ctx.modelRegistry.complete(model, context, options?)`
    /// (model-registry.ts:138-142 @ 4181f66). `options` is accepted but not
    /// deserialized — the extension host call path passes `None` (the full
    /// `StreamOptions` includes non-serializable callback fields).
    async fn model_registry_complete(
        &self,
        model: Value,
        context: Value,
        _options: Option<Value>,
    ) -> Option<Value> {
        let session = self.session()?;
        let model: rpi_ai::types::Model = serde_json::from_value(model).ok()?;
        let context: rpi_ai::types::Context = serde_json::from_value(context).ok()?;
        let message = session
            .model_runtime()
            .complete(&model, &context, None)
            .await?;
        serde_json::to_value(message).ok()
    }

    /// `ctx.modelRegistry.find(provider, modelId)` (model-registry.ts:70).
    fn model_registry_find(&self, provider: &str, model_id: &str) -> Option<Value> {
        let session = self.session()?;
        let model = session.model_runtime().find_model(provider, model_id)?;
        serde_json::to_value(model).ok()
    }

    /// `ctx.modelRegistry.findOfType(type, provider, modelId)`
    /// (model-registry.ts:76-77 @ b4afdddf): non-chat catalog lookup over
    /// the runtime's typed accessors (V16-06 R2.5.2).
    fn model_registry_find_of_type(
        &self,
        model_type: &str,
        provider: &str,
        model_id: &str,
    ) -> Option<Value> {
        let model_type = match model_type {
            "chat" => rpi_ai::types::ModelType::Chat,
            "image" => rpi_ai::types::ModelType::Image,
            "classifier" => rpi_ai::types::ModelType::Classifier,
            _ => return None,
        };
        let session = self.session()?;
        let model = session
            .model_runtime()
            .get_model_of_type(model_type, provider, model_id)?;
        serde_json::to_value(model).ok()
    }

    /// `ctx.modelRegistry.classify(model, context, options?)`
    /// (model-registry.ts:173-179 @ b4afdddf): structured classification
    /// with request-time authentication. Never rejects — parse failures and
    /// an unbound session produce an error `ClassifierResult`. The
    /// callback-bearing option fields (`signal`/`fetch`/`onPayload`/
    /// `onResponse`) cannot cross the JSON boundary and are ignored.
    async fn model_registry_classify(
        &self,
        model: Value,
        context: Value,
        options: Option<Value>,
    ) -> Option<Value> {
        let Some(session) = self.session() else {
            return Some(classifier_error_result("session is gone"));
        };
        let model: rpi_ai::types::ClassifierModel = match serde_json::from_value(model) {
            Ok(model) => model,
            Err(error) => {
                return Some(classifier_error_result(format!(
                    "bad classifier model JSON: {error}"
                )));
            }
        };
        let context: rpi_ai::types::ClassifierContext = match serde_json::from_value(context) {
            Ok(context) => context,
            Err(error) => {
                return Some(classifier_error_result(format!(
                    "bad classifier context JSON: {error}"
                )));
            }
        };
        let options = options.as_ref().and_then(parse_classifier_options);
        let result = session
            .model_runtime()
            .classify(&model, &context, options.as_ref())
            .await;
        serde_json::to_value(result).ok()
    }

    /// `ctx.modelRegistry.stream(model, context, options)` (#8964,
    /// 1f78cea7a — model-registry.ts:105-110): direct delegation to the
    /// runtime's streaming facade (same lazy auth resolution + header merge
    /// as built-in requests). An unbound session answers with an error
    /// event stream — upstream setup failures "produce error events and
    /// error results" (docs/extensions.md, #8964 section).
    fn model_registry_stream(
        &self,
        model: rpi_ai::types::Model,
        context: rpi_ai::types::Context,
        options: Option<rpi_ai::models::ModelsStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        match self.session() {
            Some(session) => session.model_runtime().stream(&model, &context, options),
            None => setup_error_stream("model registry is not bound to a session"),
        }
    }

    /// `ctx.modelRegistry.streamSimple(model, context, options)` (#8964,
    /// model-registry.ts:112-116).
    fn model_registry_stream_simple(
        &self,
        model: rpi_ai::types::Model,
        context: rpi_ai::types::Context,
        options: Option<rpi_ai::models::ModelsSimpleStreamOptions>,
    ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
        match self.session() {
            Some(session) => session
                .model_runtime()
                .stream_simple(&model, &context, options),
            None => setup_error_stream("model registry is not bound to a session"),
        }
    }

    /// `ctx.modelRegistry.hasConfiguredAuth(providerId)`
    /// (model-registry.ts:76).
    fn model_registry_has_configured_auth(&self, provider_id: &str) -> bool {
        self.session()
            .map(|session| session.model_runtime().has_configured_auth(provider_id))
            .unwrap_or(false)
    }

    /// `ctx.modelRegistry.getApiKeyAndHeaders(model)` (model-registry.ts:64-93
    /// @ 4181f66). Aligns with upstream key-omission semantics: JS
    /// `JSON.stringify` drops `undefined` keys, so `apiKey`/`headers`/`baseUrl`
    /// /`env` are each omitted when absent. **#7030**: null header deletion
    /// markers inside the headers map still serialize as JSON `null`.
    async fn get_api_key_and_headers(&self, model: Value) -> Value {
        let Some(session) = self.session() else {
            return serde_json::json!({"ok": false, "error": "session is gone"});
        };
        let model: rpi_ai::types::Model = match serde_json::from_value(model) {
            Ok(m) => m,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": e.to_string()});
            }
        };
        let runtime = session.model_runtime();
        match runtime.get_auth(&model, None).await {
            Ok(Some(auth_result)) => {
                let auth = &auth_result.auth;
                // model-registry.ts:74-80: success branch emits `{ ok, apiKey,
                // headers, baseUrl?, env }` but JS `JSON.stringify` omits
                // `undefined` keys — so apiKey/headers/baseUrl/env are each
                // omitted when absent. #7030: null header deletion markers
                // inside the headers map are still serialized as `null`.
                let mut result = serde_json::json!({"ok": true});
                if let Some(api_key) = &auth.api_key {
                    result["apiKey"] = serde_json::json!(api_key);
                }
                if let Some(headers) = &auth.headers
                    && !headers.is_empty()
                {
                    let headers_map: std::collections::HashMap<String, Option<String>> =
                        headers.clone();
                    result["headers"] = serde_json::json!(headers_map);
                }
                if let Some(base_url) = &auth.base_url {
                    result["baseUrl"] = serde_json::json!(base_url);
                }
                if let Some(env) = &auth_result.env {
                    result["env"] = serde_json::json!(env);
                }
                result
            }
            Ok(None) => {
                // No auth resolved: check if provider requires an auth header
                let compat = runtime.get_compatibility_request_config(&model);
                if compat.auth_header {
                    serde_json::json!({"ok": false, "error": format!("No API key found for \"{}\"", model.provider)})
                } else {
                    // model-registry.ts:72: `{ ok: true, headers }` — `headers`
                    // is omitted when the map is empty (JS `undefined`).
                    if compat.headers.is_empty() {
                        serde_json::json!({"ok": true})
                    } else {
                        let headers_map: std::collections::HashMap<String, Option<String>> =
                            compat.headers.clone();
                        serde_json::json!({"ok": true, "headers": headers_map})
                    }
                }
            }
            Err(error) => serde_json::json!({"ok": false, "error": error.message}),
        }
    }

    /// `ctx.setRuntimeApiKey(providerId, apiKey)` (model-runtime.ts:536-547
    /// @ 4181f66) — async, serialized per-provider.
    async fn set_runtime_api_key(
        &self,
        provider_id: &str,
        api_key: &str,
        _options: Option<rpi_ext_host::types::AuthOperationOptions>,
    ) -> Result<(), String> {
        let Some(session) = self.session() else {
            return Err("session is gone".to_owned());
        };
        session
            .model_runtime()
            .set_runtime_api_key(provider_id, api_key)
            .await
            .map_err(|e| e.to_string())
    }

    /// `ctx.removeRuntimeApiKey(providerId)` (model-runtime.ts:549-560).
    async fn remove_runtime_api_key(&self, provider_id: &str) -> Result<(), String> {
        let Some(session) = self.session() else {
            return Err("session is gone".to_owned());
        };
        session
            .model_runtime()
            .remove_runtime_api_key(provider_id)
            .await
            .map_err(|e| e.to_string())
    }

    /// V19-03 S13 additive (`approveToolCall` host call): run the session's
    /// `tool_call` handler chain for a synthetic call without dispatching a
    /// tool. Used by workflow child launches (`subagent_launch`).
    async fn approve_tool_call(
        &self,
        tool_name: &str,
        input: Value,
    ) -> Result<ToolCallApproval, ExtError> {
        let Some(session) = self.session() else {
            return Err(ExtError::Unbound("session is gone".to_owned()));
        };
        let synthetic_id = format!(
            "subagent-launch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        let outcome = session
            .extension_runner()
            .emit_tool_call(&synthetic_id, tool_name, input, None)
            .await;
        Ok(match outcome {
            Some(outcome) => ToolCallApproval {
                block: outcome.block.unwrap_or(false),
                reason: outcome.reason,
                input: outcome.input,
            },
            None => ToolCallApproval::default(),
        })
    }

    /// Backs `ExtensionToolContext.executeTool()` (types.ts:390-394 @
    /// b4afdddf; V16-06 FR-E): run a nested tool call through the session's
    /// nested-call runner (same validation, hooks, and permission checks as
    /// model-issued calls). Tool failures come back as `is_error: true`.
    async fn execute_tool(
        &self,
        caller_id: &str,
        name: &str,
        args: Value,
        options: Option<ExecuteToolOptions>,
    ) -> Result<ExecuteToolOutcome, ExtError> {
        let Some(session) = self.session() else {
            return Err(ExtError::Unbound("session is gone".to_owned()));
        };
        let options = options.unwrap_or_default();
        let outcome = session
            .execute_nested_tool_call(
                caller_id,
                name,
                args,
                rpi_agent::nested_tool_calls::NestedToolCallOptions {
                    signal: options.signal,
                    on_update: options.on_update,
                },
            )
            .await
            .map_err(|error| ExtError::Call(error.to_string()))?;
        Ok(ExecuteToolOutcome {
            tool_call: serde_json::to_value(&outcome.tool_call).unwrap_or(Value::Null),
            result: outcome.result,
            is_error: outcome.is_error,
        })
    }
}

/// `sendUserMessage` content normalization (agent-session.ts:1476-1492):
/// string passes through; block arrays split into joined text + images.
fn normalize_user_message_content(content: Value) -> (String, Option<Vec<ImageContent>>) {
    if let Some(text) = content.as_str() {
        return (text.to_owned(), None);
    }
    let mut text_parts: Vec<String> = Vec::new();
    let mut images: Vec<ImageContent> = Vec::new();
    for part in content.as_array().cloned().unwrap_or_default() {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    text_parts.push(text.to_owned());
                }
            }
            Some("image") => {
                if let Ok(image) = serde_json::from_value::<ImageContent>(part) {
                    images.push(image);
                }
            }
            _ => {}
        }
    }
    let images = if images.is_empty() {
        None
    } else {
        Some(images)
    };
    (text_parts.join("\n"), images)
}

const DEFAULT_EXEC_MAX_BUFFER: usize = 256 * 1024 * 1024;
const EXEC_RUNTIME_STRING_LIMIT: usize = isize::MAX as usize;
const FORCE_KILL_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Default)]
struct ExecStreamCapture {
    pending: Vec<u8>,
    text: String,
}

impl ExecStreamCapture {
    fn append(&mut self, data: &[u8]) {
        self.pending.extend_from_slice(data);
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    self.text.push_str(text);
                    self.pending.clear();
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        self.text
                            .push_str(std::str::from_utf8(&self.pending[..valid]).unwrap_or(""));
                    }
                    match error.error_len() {
                        None => {
                            self.pending = self.pending[valid..].to_vec();
                            return;
                        }
                        Some(invalid) => {
                            self.text.push('\u{fffd}');
                            self.pending = self.pending[valid + invalid..].to_vec();
                            if self.pending.is_empty() {
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self) {
        if !self.pending.is_empty() {
            self.text.push_str(&String::from_utf8_lossy(&self.pending));
            self.pending.clear();
        }
    }
}

struct ExecCapture {
    stdout: ExecStreamCapture,
    stderr: ExecStreamCapture,
    output_bytes: usize,
    truncated: bool,
    max_buffer: usize,
}

impl ExecCapture {
    fn new(max_buffer: usize) -> Self {
        Self {
            stdout: ExecStreamCapture::default(),
            stderr: ExecStreamCapture::default(),
            output_bytes: 0,
            truncated: false,
            max_buffer,
        }
    }

    fn append(&mut self, stdout: bool, data: &[u8]) -> bool {
        if self.truncated {
            return false;
        }
        let remaining = self.max_buffer.saturating_sub(self.output_bytes);
        let accepted = remaining.min(data.len());
        let overflow = data.len() > remaining;
        if accepted > 0 {
            let stream = if stdout {
                &mut self.stdout
            } else {
                &mut self.stderr
            };
            stream.append(&data[..accepted]);
            self.output_bytes += accepted;
        }
        if overflow {
            self.truncated = true;
        }
        overflow
    }

    fn finish(mut self) -> (String, String, bool) {
        if !self.truncated {
            self.stdout.finish();
            self.stderr.finish();
        }
        (self.stdout.text, self.stderr.text, self.truncated)
    }
}

async fn read_exec_stream<R>(
    reader: R,
    stdout: bool,
    capture: Arc<std::sync::Mutex<ExecCapture>>,
    cancel: tokio_util::sync::CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let mut reader = reader;
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                let overflow = {
                    let mut capture = capture.lock().unwrap_or_else(|error| error.into_inner());
                    capture.append(stdout, &buffer[..read])
                };
                if overflow {
                    cancel.cancel();
                    return;
                }
            }
        }
    }
}

fn signal_exec_process(pid: Option<u32>, force: bool) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: the child was placed in its own process group. Signalling
        // the negative pid reaches only that group; the positive-pid fallback
        // is restricted to the child we still own.
        unsafe {
            if libc::kill(-(pid as i32), signal) != 0 {
                libc::kill(pid as i32, signal);
            }
        }
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        use std::process::{Command, Stdio};
        let (taskkill, args) = windows_taskkill_invocation(pid);
        let args = if force {
            args.to_vec()
        } else {
            vec!["/T".to_owned(), "/PID".to_owned(), pid.to_string()]
        };
        let _ = Command::new(taskkill)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, force);
}

/// `execCommand` (exec.ts:47-158 @ b4afdddf): shared stdout/stderr byte cap,
/// streaming UTF-8 decoding and bounded SIGTERM→SIGKILL escalation.
async fn exec_command(
    command: &str,
    args: &[String],
    cwd: &str,
    options: Option<ExecOptions>,
) -> Result<ExecResult, ExtError> {
    let options = options.unwrap_or_default();
    let max_buffer = options
        .max_buffer
        .unwrap_or_else(|| DEFAULT_EXEC_MAX_BUFFER.min(EXEC_RUNTIME_STRING_LIMIT));
    if max_buffer > EXEC_RUNTIME_STRING_LIMIT {
        return Err(ExtError::Call(format!(
            "maxBuffer must be an integer between 0 and {EXEC_RUNTIME_STRING_LIMIT} bytes"
        )));
    }

    let mut process = tokio::process::Command::new(command);
    process
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    process.process_group(0);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ok(ExecResult {
                stdout: String::new(),
                stderr: error.to_string(),
                code: 1,
                killed: false,
                truncated: false,
            });
        }
    };

    let pid = child.id();
    let capture = Arc::new(std::sync::Mutex::new(ExecCapture::new(max_buffer)));
    let cancel = tokio_util::sync::CancellationToken::new();
    let stdout_task = child.stdout.take().map(|stdout| {
        tokio::spawn(read_exec_stream(
            stdout,
            true,
            Arc::clone(&capture),
            cancel.clone(),
        ))
    });
    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(read_exec_stream(
            stderr,
            false,
            Arc::clone(&capture),
            cancel.clone(),
        ))
    });

    let wait = child.wait();
    tokio::pin!(wait);
    let timeout_ms = options.timeout;
    let signal = options.signal;
    let cancel_or_timeout = async {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = async {
                if let Some(token) = signal {
                    token.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(timeout_ms) = timeout_ms.filter(|timeout| *timeout > 0) {
                    tokio::time::sleep(std::time::Duration::from_millis(timeout_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    };
    tokio::pin!(cancel_or_timeout);

    let mut killed = false;
    let status = tokio::select! {
        status = &mut wait => status.ok(),
        _ = &mut cancel_or_timeout => {
            killed = true;
            signal_exec_process(pid, false);
            match tokio::time::timeout(FORCE_KILL_DELAY, &mut wait).await {
                Ok(status) => status.ok(),
                Err(_) => {
                    signal_exec_process(pid, true);
                    wait.await.ok()
                }
            }
        }
    };
    if let Some(task) = stdout_task {
        let _ = task.await;
    }
    if let Some(task) = stderr_task {
        let _ = task.await;
    }
    let capture = Arc::try_unwrap(capture)
        .map_err(|_| ExtError::Call("exec output capture is still shared".to_owned()))?;
    let (stdout, stderr, truncated) = capture
        .into_inner()
        .unwrap_or_else(|error| error.into_inner())
        .finish();
    killed |= truncated;
    // `code ?? (proc.signalCode ? 128 + signal : 1)` (exec.ts:153 @
    // fb0fe823, #12088/#12089): a command ended by a signal reports
    // 128 + the signal number like a shell (143 for SIGTERM, 137 for
    // SIGKILL) instead of the exit code 0 Node used to report.
    let mut code = status.map(exit_code_or_signal).unwrap_or(1);
    if truncated && code == 0 {
        code = 1;
    }
    Ok(ExecResult {
        stdout,
        stderr,
        code,
        killed,
        truncated,
    })
}

/// Exit-code mapping shared with the usage-provider script runner: a
/// signal-terminated child reports `128 + signal` (#12088/#12089). Compiled
/// on every platform (the non-unix branch keeps the plain exit code): the
/// `exec` and script runner call sites are not platform-gated.
pub(crate) fn exit_code_or_signal(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| 128 + signal))
            .unwrap_or(1)
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(1)
    }
}

/// One request through the shared exec channel ([`exec_script`]).
///
/// The optional knobs are host-internal additions for the V16-05 usage
/// provider runner (stdin context, credential environment, stdout cap);
/// `HostActions::exec` leaves them empty and keeps the upstream shape.
/// `ScriptExecRequest` is `pub(crate)` because spawning must stay on this
/// channel — no second subprocess API is exposed.
pub(crate) struct ScriptExecRequest<'a> {
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a str,
    pub timeout_ms: Option<u64>,
    pub stdin: Option<&'a str>,
    pub env: &'a [(String, String)],
    pub max_stdout_bytes: Option<usize>,
}

/// Outcome of [`exec_script`]. `stdout_overflow` marks a cap kill; the
/// caller treats it as a failed run.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScriptExecOutcome {
    pub stdout: String,
    pub code: i32,
    pub killed: bool,
    pub stdout_overflow: bool,
    pub spawn_failed: bool,
}

/// Shared exec channel: spawn without a shell, write optional stdin, read
/// stdout/stderr (optionally capped — overflow kills the child), and reap.
/// A timeout kills by pid and still drains/reaps the child so no zombie is
/// left behind (V16-05 FR-A R3, statusline kill+reap precedent).
pub(crate) async fn exec_script(request: ScriptExecRequest<'_>) -> ScriptExecOutcome {
    use tokio::io::AsyncWriteExt;

    let mut command = tokio::process::Command::new(request.command);
    command
        .args(request.args)
        .current_dir(request.cwd)
        // Belt-and-braces process cleanup: the timeout/overflow paths kill
        // by pid, but a dropped child (runtime shutdown, cancelled future)
        // must not outlive the run either (v0.1.6 review P1-8).
        .kill_on_drop(true)
        .stdin(if request.stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (name, value) in request.env {
        command.env(name, value);
    }
    // Linux reports ETXTBSY when another thread's just-written executable
    // still has an inherited write descriptor across a concurrent fork. The
    // condition clears once that descriptor closes, so retry briefly instead
    // of surfacing a spurious runtime-unavailable error (and test flake).
    let mut attempts = 0u32;
    let mut child = loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 =>
            {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(_) => {
                return ScriptExecOutcome {
                    code: 1,
                    spawn_failed: true,
                    ..ScriptExecOutcome::default()
                };
            }
        }
    };

    if let Some(input) = request.stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let output_limit = request.max_stdout_bytes.unwrap_or(usize::MAX);
    let mut stdout_task = tokio::spawn(read_capped(stdout, output_limit, pid));
    let mut stderr_task = tokio::spawn(read_capped(stderr, output_limit, pid));
    let wait = child.wait();
    tokio::pin!(wait);

    let read_and_wait = async {
        let stdout = (&mut stdout_task).await.unwrap_or_default();
        let stderr = (&mut stderr_task).await.unwrap_or_default();
        let status = (&mut wait).await.ok();
        (stdout.0, stdout.1, stderr.0, status)
    };

    let (stdout_text, stdout_overflow, stderr_text, status, timed_out) = match request.timeout_ms {
        Some(timeout_ms) if timeout_ms > 0 => {
            match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), read_and_wait)
                .await
            {
                Ok((stdout, overflow, stderr, status)) => (stdout, overflow, stderr, status, false),
                Err(_) => {
                    // Timeout: kill by pid, then drain/reap under a short
                    // bound so a descendant holding the pipes open cannot
                    // hang the fetch.
                    kill_process(pid);
                    let drained = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                        let stdout = (&mut stdout_task).await.unwrap_or_default();
                        let stderr = (&mut stderr_task).await.unwrap_or_default();
                        let status = (&mut wait).await.ok();
                        (stdout.0, stdout.1, stderr.0, status)
                    })
                    .await
                    .unwrap_or_default();
                    (drained.0, drained.1, drained.2, drained.3, true)
                }
            }
        }
        _ => {
            let (stdout, overflow, stderr, status) = read_and_wait.await;
            (stdout, overflow, stderr, status, false)
        }
    };

    let _ = stderr_text;
    ScriptExecOutcome {
        stdout: stdout_text,
        // Same mapping as `exec` (#12088/#12089): a timeout or abort that
        // ended the command by a signal reports 128 + the signal number.
        code: status.map(exit_code_or_signal).unwrap_or(0),
        killed: timed_out,
        stdout_overflow,
        spawn_failed: false,
    }
}

/// Cap-bounded pipe reader. Overflow kills the child (so the writer stops)
/// and reports it; the caller treats the run as failed.
async fn read_capped<R>(reader: Option<R>, limit: usize, pid: Option<u32>) -> (String, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;

    let Some(mut reader) = reader else {
        return (String::new(), false);
    };
    let mut buffer = [0u8; 8192];
    let mut collected: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if collected.len().saturating_add(read) > limit {
                    collected.extend_from_slice(&buffer[..limit.saturating_sub(collected.len())]);
                    kill_process(pid);
                    return (String::from_utf8_lossy(&collected).into_owned(), true);
                }
                collected.extend_from_slice(&buffer[..read]);
            }
        }
    }
    (String::from_utf8_lossy(&collected).into_owned(), false)
}

fn kill_process(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // SAFETY: pid belongs to a child process this function spawned and
        // still owns; SIGKILL is always safe to send.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        // `taskkill /F /T /PID` from the trusted System32 path (the bash
        // tool's `kill_process_tree`, shell.ts:216-240). Without this the
        // timeout and stdout-cap paths reported `killed: true` while the
        // child kept running on Windows (v0.1.6 review P1-8).
        use std::process::{Command, Stdio};
        let (taskkill, args) = windows_taskkill_invocation(pid);
        let _ = Command::new(taskkill)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Windows kill invocation builder, split out so it compiles and is unit
/// tested on every platform (mirrors the bash tool's helper).
#[cfg(any(windows, test))]
fn windows_taskkill_invocation(pid: u32) -> (std::path::PathBuf, [String; 4]) {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let taskkill = std::path::Path::new(&system_root)
        .join("System32")
        .join("taskkill.exe");
    (
        taskkill,
        [
            "/F".to_owned(),
            "/T".to_owned(),
            "/PID".to_owned(),
            pid.to_string(),
        ],
    )
}

fn thinking_level_str(level: rpi_agent::types::ThinkingLevel) -> &'static str {
    match level {
        rpi_agent::types::ThinkingLevel::Off => "off",
        rpi_agent::types::ThinkingLevel::Minimal => "minimal",
        rpi_agent::types::ThinkingLevel::Low => "low",
        rpi_agent::types::ThinkingLevel::Medium => "medium",
        rpi_agent::types::ThinkingLevel::High => "high",
        rpi_agent::types::ThinkingLevel::Xhigh => "xhigh",
        rpi_agent::types::ThinkingLevel::Max => "max",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v0.1.6 review P1-8: the Windows kill invocation uses the trusted
    /// System32 path and the same force/tree flags as the bash tool.
    #[test]
    fn windows_taskkill_uses_system32_and_force_tree_flags() {
        let (taskkill, args) = windows_taskkill_invocation(42);
        let rendered = taskkill.to_string_lossy().replace('\\', "/");
        assert!(rendered.ends_with("System32/taskkill.exe"), "{rendered}");
        assert_eq!(args, ["/F", "/T", "/PID", "42"]);
    }

    fn exec_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_combined_cap_is_exact_and_overflow_is_nonzero() {
        let exact = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "printf ab; printf cd >&2"]),
            "/",
            Some(ExecOptions {
                max_buffer: Some(4),
                ..Default::default()
            }),
        )
        .await
        .expect("exact cap");
        assert_eq!(exact.stdout, "ab");
        assert_eq!(exact.stderr, "cd");
        assert!(!exact.truncated);
        assert!(!exact.killed);
        assert_eq!(exact.code, 0);

        let overflow = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "printf abc; printf defgh >&2"]),
            "/",
            Some(ExecOptions {
                max_buffer: Some(5),
                ..Default::default()
            }),
        )
        .await
        .expect("overflow result");
        assert_eq!(overflow.stdout.len() + overflow.stderr.len(), 5);
        assert!(overflow.truncated);
        assert!(overflow.killed);
        assert_ne!(overflow.code, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_decodes_utf8_across_chunks_without_flushing_cut_suffix() {
        let result = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "printf '\\303'; sleep 0.02; printf '\\251'"]),
            "/",
            Some(ExecOptions {
                max_buffer: Some(2),
                ..Default::default()
            }),
        )
        .await
        .expect("utf8 output");
        assert_eq!(result.stdout, "é");
        assert!(!result.truncated);

        let truncated = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "printf '\\303'; sleep 0.02; printf '\\251x'"]),
            "/",
            Some(ExecOptions {
                max_buffer: Some(1),
                ..Default::default()
            }),
        )
        .await
        .expect("truncated utf8 output");
        assert!(truncated.truncated);
        assert!(!truncated.stdout.contains('\u{fffd}'));
    }

    #[tokio::test]
    async fn exec_preserves_spawn_errors_and_supports_abort() {
        let missing = exec_command("/definitely/missing/rpi-exec-command", &[], "/", None)
            .await
            .expect("spawn failure is a result");
        assert_eq!(missing.code, 1);
        assert!(!missing.stderr.is_empty());
        assert!(!missing.killed);

        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let aborted = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "sleep 10"]),
            "/",
            Some(ExecOptions {
                signal: Some(signal),
                ..Default::default()
            }),
        )
        .await
        .expect("abort result");
        assert!(aborted.killed);
        assert!(!aborted.truncated);
    }

    #[cfg(unix)]
    /// #12088/#12089 (exec.ts:153 @ fb0fe823): a command ended by a signal
    /// reports 128 + the signal number like a shell — SIGTERM → 143,
    /// SIGKILL → 137 — instead of the exit code 0 the previous mapping
    /// produced for a signal-only status. The plain exit codes are
    /// unchanged.
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_reports_128_plus_signal_for_signal_terminated_commands() {
        // Self-signalled children: `kill -TERM $$` / `kill -KILL $$`.
        for (signal, expected) in [("TERM", 143), ("KILL", 137)] {
            let result = exec_command(
                "/bin/sh",
                &exec_args(&["-c", &format!("kill -{signal} $$")]),
                "/",
                Some(ExecOptions::default()),
            )
            .await
            .expect("exec result");
            assert_eq!(result.code, expected, "SIG{signal}: {result:?}");
            assert!(!result.killed, "the command ended itself: {result:?}");
        }
        // The shared mapping used by the script runner.
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "kill -TERM $$"])
            .status()
            .expect("status");
        assert_eq!(exit_code_or_signal(status), 143);
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .status()
            .expect("status");
        assert_eq!(exit_code_or_signal(status), 7);
    }

    /// #12088/#12089 combined with the timeout ladder: an abort that ends
    /// in the SIGTERM escalation reports 143 (SIGKILL: 137).
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_timeout_reports_the_signal_number() {
        let result = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "trap '' TERM; while :; do sleep 1; done"]),
            "/",
            Some(ExecOptions {
                timeout: Some(1_500),
                ..Default::default()
            }),
        )
        .await
        .expect("timeout result");
        assert!(result.killed);
        assert_eq!(
            result.code, 137,
            "force-killed after the TERM ladder: {result:?}"
        );
    }

    #[tokio::test]
    async fn exec_timeout_escalates_to_force_kill() {
        let started = std::time::Instant::now();
        let result = exec_command(
            "/bin/sh",
            &exec_args(&["-c", "trap '' TERM; while :; do sleep 1; done"]),
            "/",
            Some(ExecOptions {
                // Leave enough time for the shell to install the TERM trap;
                // 10 ms is shorter than shell startup under a loaded test
                // runner, which made the child exit on the first SIGTERM
                // before the force-kill escalation could run.
                timeout: Some(1_500),
                ..Default::default()
            }),
        )
        .await
        .expect("timeout result");
        assert!(result.killed);
        assert!(started.elapsed() >= FORCE_KILL_DELAY);
        assert!(started.elapsed() < std::time::Duration::from_secs(8));
    }
}
