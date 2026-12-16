//! `rpi_host_call` method dispatch (T15 W6) — the JSON method table of ABI
//! v1 (docs/extension-abi.md). Every method maps onto the same surface the
//! native (L0) API uses: registration → `ExtensionApi`, actions →
//! `HostActions`, context → `ContextActions`, commands →
//! `CommandContextActions`, UI → `UiBridge`, bus → `EventBus`.
//!
//! Returns `Ok(value)` for the `{"ok": value}` envelope, or
//! `Err((kind, message))` — kinds: `capabilityDenied` (checked by the
//! caller before dispatch), `unbound`, `stale`, `invalidRequest`,
//! `unknownMethod`, `call`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Capability, HostState};
use crate::api::{DeliverAs, ExecuteToolOptions, SendMessageOptions, SendUserMessageOptions};
use crate::types as ext;
use crate::types::{FlagType, FlagValue};

/// Capability gate outcome for a host method (docs/extension-abi.md table).
pub enum CapabilityRequirement {
    /// No capability required: `capabilities: []` guests may subscribe to
    /// events (`on`/`off` — #8967 removal is the same surface), and a flag
    /// read (`getFlag`) only ever sees the extension's own flags.
    Free,
    /// The method requires the given manifest capability.
    Requires(Capability),
    /// Not a host method at all. The caller rejects it as `unknownMethod`
    /// without any capability check. This arm exists so the mapping is
    /// fail-closed for maintenance: a new dispatch arm whose author forgets
    /// to classify it here is unreachable (guests get `unknownMethod`) until
    /// it is assigned a capability — instead of silently inheriting one.
    UnknownMethod,
}

/// method → capability mapping (docs/extension-abi.md table). Every known
/// top-level method is listed explicitly; the `ui.`/`command.` prefixes are
/// safe to map wholesale because their sub-dispatchers are themselves
/// fail-closed (`unknownMethod` for unlisted sub-methods).
pub fn required_capability(method: &str) -> CapabilityRequirement {
    use CapabilityRequirement::{Free, Requires, UnknownMethod};
    match method {
        "on" | "off" | "getFlag" => Free,
        // ADR-0015 additions: unregisterTool (registry removal) and
        // toolUpdate (partial-result report) belong to the same capability
        // as registerTool — they write/affect only this extension's tools.
        // V16-14 additions: setToolExposures/clearToolExposures write the
        // session exposure override layer (the same surface setActiveTools
        // already exposes through the tools capability).
        "registerTool" | "unregisterTool" | "toolUpdate" | "executeTool" | "approveToolCall"
        | "setToolExposures" | "clearToolExposures" => Requires(Capability::Tools),
        // V16-08 FR-E: MCP server registration is tools-capability surface.
        "registerMcpServer" | "unregisterMcpServer" | "getMcpServers" => {
            Requires(Capability::Tools)
        }
        "registerCommand" | "registerShortcut" | "registerFlag" => Requires(Capability::Commands),
        "registerMessageRenderer" | "registerEntryRenderer" | "registerMarkdownTransformer" => {
            Requires(Capability::Ui)
        }
        // v0.1.4 C0 (ADR-0024): the seven interactive custom UI host-calls
        // are frozen in the method table but not implemented yet. They are
        // listed explicitly (before the `ui.` prefix arm) so the capability
        // classification is independent of the prefix rule; the dispatch arm
        // in `ui_dispatch` answers `unknownMethod` until C1/C2 land.
        "ui.mountComponent"
        | "ui.pollComponent"
        | "ui.renderComponent"
        | "ui.setComponentHidden"
        | "ui.wakeComponent"
        | "ui.disposeComponent"
        | "ui.editExternal" => Requires(Capability::Ui),
        "exec" => Requires(Capability::Exec),
        "registerProvider" | "unregisterProvider" => Requires(Capability::Provider),
        // V16-12 FR-A: virtual-model registration is provider-capability
        // surface, like `registerProvider`.
        "registerVirtualModel" | "unregisterVirtualModel" => Requires(Capability::Provider),
        "events.emit" | "events.on" => Requires(Capability::Events),
        m if m.starts_with("ui.") => Requires(Capability::Ui),
        m if m.starts_with("command.") => Requires(Capability::Session),
        // Session-level actions and context reads, including the v0.11
        // additions (ctx.scopedModels / ctx.modelRegistry.* /
        // ctx.setRuntimeApiKey / ctx.removeRuntimeApiKey /
        // ctx.getSystemPromptSource / ctx.getAppendSystemPromptSources).
        "sendMessage"
        | "sendUserMessage"
        | "appendEntry"
        | "appendUsage"
        | "setSessionName"
        | "getSessionName"
        | "setLabel"
        | "getActiveTools"
        | "getAllTools"
        | "setActiveTools"
        | "getCommands"
        | "setModel"
        | "getThinkingLevel"
        | "setThinkingLevel"
        // V16-05 FR-B R4: permission-mode read/write is session surface.
        | "getMode"
        | "setMode"
        // V16-05 FR-A R5: the usage-provider framework is session surface
        // (the script execution itself stays host-internal).
        | "ctx.usage.listProviders"
        | "ctx.usage.fetch"
        | "ctx.usage.cached"
        | "ctx.usage.fetchDetailed"
        | "ctx.usage.register"
        | "ctx.isIdle"
        | "ctx.isProjectTrusted"
        | "ctx.hasPendingMessages"
        | "ctx.getContextUsage"
        | "ctx.getSystemPrompt"
        | "ctx.model"
        | "ctx.cwd"
        | "ctx.mode"
        | "ctx.hasUI"
        | "ctx.abort"
        | "ctx.aborted"
        | "ctx.shutdown"
        | "ctx.compact"
        | "ctx.scopedModels"
        | "ctx.getSystemPromptSource"
        | "ctx.getAppendSystemPromptSources"
        | "ctx.modelRegistry.complete"
        | "ctx.modelRegistry.stream"
        | "ctx.modelRegistry.streamSimple"
        | "ctx.modelRegistry.find"
        // V16-12 FR-A (§8-7 example port): the non-chat catalog lookup and
        // the structured classifier execution face are session-capability
        // reads/actions, like the rest of ctx.modelRegistry.*.
        | "ctx.modelRegistry.findOfType"
        | "ctx.modelRegistry.classify"
        | "ctx.modelRegistry.hasConfiguredAuth"
        | "ctx.modelRegistry.getApiKeyAndHeaders"
        | "ctx.setRuntimeApiKey"
        | "ctx.removeRuntimeApiKey"
        | "ctx.sessionFile"
        | "ctx.sessionEntries"
        | "ctx.sessionToolResults"
        | "ctx.sessionStats" => Requires(Capability::Session),
        _ => UnknownMethod,
    }
}

type CallResult = Result<Value, (&'static str, String)>;

fn err<T>(kind: &'static str, message: impl Into<String>) -> Result<T, (&'static str, String)> {
    Err((kind, message.into()))
}

pub(super) fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

pub(super) fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

/// Async host work from the guest thread: spawn onto the ambient runtime,
/// block the (dedicated) guest thread on a std channel.
pub(super) fn block_on<R: Send + 'static>(
    handle: &tokio::runtime::Handle,
    future: impl std::future::Future<Output = R> + Send + 'static,
) -> Result<R, (&'static str, String)> {
    let (tx, rx) = std::sync::mpsc::channel();
    handle.spawn(async move {
        let _ = tx.send(future.await);
    });
    rx.recv()
        .map_err(|_| ("internal", "host runtime dropped the response".to_owned()))
}

// ============================================================================
// Current tool call (V16-06 FR-E)
// ============================================================================

thread_local! {
    /// The `toolExecute` call currently being forwarded on this thread. The
    /// `executeTool` host call made by the guest/plugin resolves its caller
    /// id from the top of this stack (nested calls push their own ids while
    /// they run).
    static CURRENT_TOOL_CALL_IDS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Push the id of a tool execution that is about to be forwarded to the
/// guest/plugin (popped when the forward returns).
pub(crate) fn push_current_tool_call(tool_call_id: String) {
    CURRENT_TOOL_CALL_IDS.with(|ids| ids.borrow_mut().push(tool_call_id));
}

/// Pop the id pushed by [`push_current_tool_call`].
pub(crate) fn pop_current_tool_call() {
    CURRENT_TOOL_CALL_IDS.with(|ids| {
        ids.borrow_mut().pop();
    });
}

/// The top of the current-tool stack, or `None` outside a tool execution.
fn current_tool_call_id() -> Option<String> {
    CURRENT_TOOL_CALL_IDS.with(|ids| ids.borrow().last().cloned())
}

pub(crate) fn dispatch(state: &mut HostState, method: &str, args: Value) -> CallResult {
    match method {
        // ------------------------------------------------------------------
        // Registration (ExtensionApi)
        // ------------------------------------------------------------------
        "on" => {
            let event = str_arg(&args, "event")
                .ok_or_else(|| ("invalidRequest", "on: missing event".to_owned()))?
                .to_owned();
            let forward = state.forward.clone();
            let dispatch_event = event.clone();
            // rpi#78 A1/1.3 (additive, rpi-own): only cumulative
            // `message_update` snapshots may be coalesced. Delta streams and
            // result-bearing events would lose content or decisions.
            let throttle_ms = args.get("throttleMs").and_then(Value::as_u64).unwrap_or(0);
            if throttle_ms > 0 && event != ext::EVENT_MESSAGE_UPDATE {
                return Err((
                    "invalidRequest",
                    format!(
                        "on: throttleMs is only supported for {}",
                        ext::EVENT_MESSAGE_UPDATE
                    ),
                ));
            }
            let unsubscribe = state
                .api
                .on_with_throttle(
                    &event,
                    Arc::new(move |payload, _ctx| {
                        let forward = forward.clone();
                        let dispatch_event = dispatch_event.clone();
                        Box::pin(async move {
                            forward
                                .dispatch(
                                    json!({
                                        "kind": "event",
                                        "event": dispatch_event,
                                        "payload": payload,
                                    }),
                                    false,
                                )
                                .await
                        })
                    }),
                    throttle_ms,
                )
                .map_err(|e| ("stale", e.to_string()))?;
            // #8967 (V15-09): park the unsubscribe in the per-extension pool
            // and hand the id back — the additive `off` method removes
            // exactly this registration. Additive on the wire: pre-V15-09
            // guests received `null` and ignored the response.
            let subscription_id = state
                .subscriptions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(unsubscribe);
            Ok(json!({ "subscriptionId": subscription_id }))
        }

        "off" => {
            // #8967 (V15-09): remove one `on` registration by id. Unknown
            // ids are a silent no-op (upstream `indexOf === -1` guard,
            // loader.ts:290-291 @ 46c9de402) — double-unsubscribe and
            // off-after-unload both land here harmlessly.
            let subscription_id = args
                .get("subscriptionId")
                .and_then(Value::as_u64)
                .ok_or_else(|| ("invalidRequest", "off: missing subscriptionId".to_owned()))?;
            let unsubscribe = state
                .subscriptions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(subscription_id);
            if let Some(unsubscribe) = unsubscribe {
                unsubscribe.unsubscribe();
            }
            Ok(Value::Null)
        }

        "registerTool" => {
            let definition = args.get("definition").cloned().unwrap_or(args.clone());
            let name = str_arg(&definition, "name")
                .ok_or_else(|| ("invalidRequest", "registerTool: missing name".to_owned()))?
                .to_owned();
            let forward_exec = state.forward.clone();
            let tool_name = name.clone();
            let execute_updates = state.tool_updates.clone();
            let execute_aborts = state.tool_aborts.clone();
            // v0.1.6 review P1-2: while this extension is blocked in a
            // synchronous host call (executeTool) its thread cannot answer a
            // tool dispatch; re-entry must fail closed instead of deadlocking.
            let execute_guard = state.api.extension().host_call_guard().clone();
            // The component owner identity the wire calls stamp
            // (`NamespacedUiBridge`), precomputed for the tool-abort watcher
            // below (V14-23 C3).
            let owner_namespace = crate::api::extension_namespace(&state.api.extension().path);
            let render_call = state.forward.clone();
            let render_result = state.forward.clone();
            let has_render_call = definition
                .get("renderCall")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let has_render_result = definition
                .get("renderResult")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // A misspelled exposure must not silently become `direct`
            // (v0.1.6 review P2-8): validate like `setToolExposures` does.
            let exposure = match definition.get("exposure") {
                None | Some(Value::Null) => ext::ToolExposure::Direct,
                Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
                    (
                        "invalidRequest",
                        format!("registerTool: invalid exposure for tool \"{name}\""),
                    )
                })?,
            };
            state
                .api
                .register_tool(ext::ToolDefinition {
                    label: str_arg(&definition, "label").unwrap_or(&name).to_owned(),
                    description: str_arg(&definition, "description")
                        .unwrap_or_default()
                        .to_owned(),
                    prompt_snippet: str_arg(&definition, "promptSnippet").map(str::to_owned),
                    prompt_guidelines: definition
                        .get("promptGuidelines")
                        .and_then(|v| serde_json::from_value(v.clone()).ok()),
                    parameters: definition
                        .get("parameters")
                        .cloned()
                        // Missing/non-object schemas are rejected by
                        // `register_tool` (loader.ts:273-281 @ pin,
                        // `acaa253cc` /
                        // #9300) instead of silently defaulting — pass the
                        // raw value (Null when absent) through.
                        .unwrap_or(Value::Null),
                    constrained_sampling: definition.get("constrainedSampling").cloned(),
                    render_shell: str_arg(&definition, "renderShell").map(str::to_owned),
                    prepare_arguments: None,
                    exposure,
                    namespace: definition
                        .get("namespace")
                        .cloned()
                        .and_then(|value| serde_json::from_value(value).ok()),
                    // The upstream field is a callback; a wasm guest can
                    // declare a static `"all"` or word array instead.
                    reaches_tools: definition.get("reachesTools").cloned().and_then(|reach| {
                        match reach {
                            Value::String(_) | Value::Array(_) => {
                                Some(std::sync::Arc::new(move |_input: &Value| reach.clone())
                                    as crate::types::ReachesToolsFn)
                            }
                            _ => None,
                        }
                    }),
                    execution_mode: definition.get("executionMode").and_then(Value::as_str).map(
                        |mode| match mode {
                            "sequential" => rpi_agent::types::ToolExecutionMode::Sequential,
                            _ => rpi_agent::types::ToolExecutionMode::Parallel,
                        },
                    ),
                    execute: Arc::new(move |request, ctx| {
                        let forward = forward_exec.clone();
                        let tool_name = tool_name.clone();
                        let tool_updates = execute_updates.clone();
                        let tool_aborts = execute_aborts.clone();
                        let watcher_owner = owner_namespace.clone();
                        let execute_guard = execute_guard.clone();
                        Box::pin(async move {
                            if execute_guard.is_active() {
                                // Deliberately conservative (round-2 review):
                                // the guard is per-extension, so every tool
                                // of an extension blocked in a synchronous
                                // host call fails closed, including a
                                // dispatch from an independent caller that
                                // could not deadlock. The alternative —
                                // answering some callers while the guest
                                // thread is blocked — cannot be
                                // distinguished safely at this layer.
                                return Err(format!(
                                    "tool \"{tool_name}\" cannot run while its extension is blocked in a host call"
                                ));
                            }
                            let tool_call_id = request.tool_call_id.clone();
                            // ADR-0015: stash the agent's on_update sink so
                            // `toolUpdate` host calls made by the guest/plugin
                            // during this dispatch stream partial results back.
                            // The entry is removed on return — late updates are
                            // dropped (upstream settle semantics).
                            if let Some(on_update) = request.on_update {
                                let sink: Arc<
                                    dyn Fn(rpi_agent::types::AgentToolResult) + Send + Sync,
                                > = on_update.into();
                                tool_updates
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(tool_call_id.clone(), sink);
                            }
                            // Abort-channel gap: the native dispatch below is
                            // a synchronous FFI call the runtime cannot cancel,
                            // so expose the execution's CancellationToken to
                            // the plugin (`ctx.aborted`) for the dispatch
                            // duration. A blocking tool polls it and returns
                            // promptly on a user abort.
                            tool_aborts
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(tool_call_id.clone(), request.signal.clone());
                            // V14-23 C3 (R-U1.5 / design §3.6): when the
                            // turn is aborted, the extension's mounted
                            // interactive component (e.g. a dialog mounted by
                            // this very tool) receives `dispose{toolAbort}`
                            // and its grace window. Owner-scoped so an
                            // aborted extension never disposes another
                            // extension's component; a stale runtime (post
                            // reload) makes `ui()` fail — the extensionUnload
                            // path owns that case. The watcher dies with the
                            // dispatch; without an ambient runtime there is
                            // no abort to observe.
                            let abort_watcher = {
                                let signal = request.signal.clone();
                                let watcher_ctx = ctx.clone();
                                let owner = watcher_owner;
                                tokio::runtime::Handle::try_current().ok().map(|handle| {
                                    handle.spawn(async move {
                                        signal.cancelled().await;
                                        if let Ok(ui) = watcher_ctx.ui() {
                                            ui.begin_forced_dispose(
                                                Some(&owner),
                                                crate::interactive_ui::DisposeReason::ToolAbort,
                                            );
                                        }
                                    })
                                })
                            };
                            // V16-06 FR-E (native carrier): a native plugin
                            // calls `executeTool` synchronously on this same
                            // thread while its dispatch is running, so the
                            // current-tool stack lives here. Wasm guests push
                            // in their dispatch loop instead (the forward runs
                            // on the host runtime, not the guest thread).
                            let is_native =
                                matches!(forward, crate::wasm::DispatchTarget::Native(_));
                            if is_native {
                                push_current_tool_call(tool_call_id.clone());
                            }
                            let result = forward
                                .dispatch(
                                    json!({
                                        "kind": "toolExecute",
                                        "toolName": tool_name,
                                        "toolCallId": tool_call_id,
                                        "params": request.params,
                                    }),
                                    false,
                                )
                                .await;
                            if is_native {
                                pop_current_tool_call();
                            }
                            if let Some(watcher) = abort_watcher {
                                watcher.abort();
                            }
                            tool_aborts
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&tool_call_id);
                            tool_updates
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&tool_call_id);
                            let result = result?;
                            serde_json::from_value(result)
                                .map_err(|e| format!("tool result JSON: {e}"))
                        })
                    }),
                    render_call: if has_render_call {
                        let render_tool_name = name.clone();
                        Some(Arc::new(move |context| {
                            let value =
                                serde_json::to_value(&context).map_err(|e| e.to_string())?;
                            let forward = render_call.clone();
                            let result = forward.dispatch_blocking(
                                json!({
                                    "kind": "render",
                                    "what": "toolCall",
                                    "toolName": render_tool_name,
                                    "context": value
                                }),
                                false,
                            )?;
                            if result.is_null() {
                                return Err("guest returned no component".to_owned());
                            }
                            Ok(result)
                        }))
                    } else {
                        None
                    },
                    render_result: if has_render_result {
                        let render_tool_name = name.clone();
                        Some(Arc::new(move |result, options, context| {
                            let forward = render_result.clone();
                            let payload = json!({
                                "kind": "render",
                                "what": "toolResult",
                                "toolName": render_tool_name,
                                "result": result,
                                "options": options,
                                "context": context,
                            });
                            let outcome = forward.dispatch_blocking(payload, false)?;
                            if outcome.is_null() {
                                return Err("guest returned no component".to_owned());
                            }
                            Ok(outcome)
                        }))
                    } else {
                        None
                    },
                    name,

                    annotations: definition
                        .get("annotations")
                        .cloned()
                        .and_then(|value| serde_json::from_value(value).ok()),
                    output_schema: definition.get("outputSchema").cloned(),
                    default_active: definition.get("defaultActive").and_then(Value::as_bool),
                    prepare_loadout: None,
                })
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }

        // ADR-0015: `unregisterTool(name)` — removes this extension's own
        // registry entry (returns bool); post-bind the session refreshes and
        // the tool leaves the active set. Unknown names → false, no error.
        "registerMcpServer" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        "invalidRequest",
                        "registerMcpServer: missing name".to_owned(),
                    )
                })?
                .to_owned();
            let config = args.get("config").cloned().unwrap_or(Value::Null);
            state
                .api
                .register_mcp_server(&name, config)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "unregisterMcpServer" => {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    (
                        "invalidRequest",
                        "unregisterMcpServer: missing name".to_owned(),
                    )
                })?
                .to_owned();
            state
                .api
                .unregister_mcp_server(&name)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "getMcpServers" => Ok(Value::Array(
            state
                .api
                .get_mcp_servers()
                .map_err(|e| (error_kind(&e), e.to_string()))?,
        )),
        "unregisterTool" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "unregisterTool: missing name".to_owned()))?;
            let removed = state
                .api
                .unregister_tool(name)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(json!(removed))
        }

        // V16-06 FR-E: `executeTool(name, args?)` — the calling tool runs
        // another tool through the session's nested-call pipeline. The
        // caller id comes from the in-flight `toolExecute` forward on this
        // thread; `onUpdate`/`signal` are native-carrier options and are not
        // portable over this boundary (see docs/extension-abi.md).
        "executeTool" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "executeTool: missing name".to_owned()))?
                .to_owned();
            let call_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
            let Some(caller_id) = current_tool_call_id() else {
                return Err((
                    "invalidRequest",
                    "executeTool: only available during a tool execution".to_owned(),
                ));
            };
            let actions = state
                .api
                .runtime()
                .require_actions()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            let handle = state.async_handle.clone();
            // Mark the synchronous wait so a nested dispatch back into this
            // extension fails closed (v0.1.6 review P1-2).
            let _guard = state.api.extension().host_call_guard().clone().enter();
            // The caller's cancellation token flows into the nested call so
            // an abort reaches it too (v0.1.6 review P2-7). `on_update`
            // cannot cross this synchronous host-call boundary.
            let nested_options = state
                .tool_aborts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&caller_id)
                .cloned()
                .map(|signal| ExecuteToolOptions {
                    signal: Some(signal),
                    on_update: None,
                });
            let outcome = block_on(&handle, async move {
                actions
                    .execute_tool(&caller_id, &name, call_args, nested_options)
                    .await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            serde_json::to_value(&outcome).map_err(|e| ("internal", format!("executeTool: {e}")))
        }

        // V19-03 S13 (additive): run the session's `tool_call` handler chain
        // for a synthetic call without executing a tool. Native plugins use it
        // to offer workflow child launches (`subagent_launch`) to permission
        // extensions. No current-tool binding is required.
        "approveToolCall" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "approveToolCall: missing name".to_owned()))?
                .to_owned();
            let input = args.get("input").cloned().unwrap_or_else(|| json!({}));
            let actions = state
                .api
                .runtime()
                .require_actions()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            let handle = state.async_handle.clone();
            // Reentrancy guard: this host call synchronously waits on the
            // handler chain, so a dispatch back into this extension would
            // deadlock (same rule as executeTool).
            let _guard = state.api.extension().host_call_guard().clone().enter();
            let approval = block_on(&handle, async move {
                actions.approve_tool_call(&name, input).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            serde_json::to_value(approval)
                .map_err(|e| ("internal", format!("approveToolCall: {e}")))
        }

        // ADR-0015: `toolUpdate(toolCallId, update)` — guest/plugin reports a
        // partial `AgentToolResult` for its in-flight toolExecute. The sink
        // lives in the per-extension pending table for the dispatch duration;
        // unknown/stale ids are dropped (upstream ignores post-execute
        // updates), still answering ok so the guest need not track lifetimes.
        "toolUpdate" => {
            let tool_call_id = str_arg(&args, "toolCallId").ok_or_else(|| {
                (
                    "invalidRequest",
                    "toolUpdate: missing toolCallId".to_owned(),
                )
            })?;
            let update = args
                .get("update")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "toolUpdate: missing update".to_owned()))?;
            let update: rpi_agent::types::AgentToolResult = serde_json::from_value(update)
                .map_err(|e| {
                    (
                        "invalidRequest",
                        format!("toolUpdate: malformed update: {e}"),
                    )
                })?;
            let sink = state
                .tool_updates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tool_call_id)
                .cloned();
            match sink {
                // Invoke outside the lock (coding-standards §6.5).
                Some(sink) => sink(update),
                None => {
                    tracing::debug!(
                        tool_call_id,
                        "toolUpdate dropped: no in-flight execution for this id"
                    );
                }
            }
            Ok(Value::Null)
        }

        // Abort-channel query (see PendingToolAborts): is the in-flight
        // toolExecute for this toolCallId cancelled? Unknown ids answer
        // false — a late poll after the dispatch returned is not an abort.
        "ctx.aborted" => {
            let tool_call_id = str_arg(&args, "toolCallId").ok_or_else(|| {
                (
                    "invalidRequest",
                    "ctx.aborted: missing toolCallId".to_owned(),
                )
            })?;
            let cancelled = state
                .tool_aborts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tool_call_id)
                .map(|token| token.is_cancelled())
                .unwrap_or(false);
            Ok(json!(cancelled))
        }

        "registerCommand" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "registerCommand: missing name".to_owned()))?
                .to_owned();
            let forward = state.forward.clone();
            let command_name = name.clone();
            state
                .api
                .register_command(
                    &name,
                    str_arg(&args, "description").map(str::to_owned),
                    Arc::new(move |args_text, _ctx| {
                        let forward = forward.clone();
                        let command_name = command_name.clone();
                        Box::pin(async move {
                            forward
                                .dispatch(
                                    json!({
                                        "kind": "command",
                                        "name": command_name,
                                        "args": args_text,
                                    }),
                                    true,
                                )
                                .await
                                .map(|_| ())
                        })
                    }),
                )
                .map_err(|e| ("stale", e.to_string()))?;
            Ok(Value::Null)
        }

        "registerShortcut" => {
            let shortcut = str_arg(&args, "shortcut")
                .ok_or_else(|| {
                    (
                        "invalidRequest",
                        "registerShortcut: missing shortcut".to_owned(),
                    )
                })?
                .to_owned();
            let forward = state.forward.clone();
            let shortcut_key = shortcut.clone();
            state
                .api
                .register_shortcut(
                    &shortcut,
                    str_arg(&args, "description").map(str::to_owned),
                    Arc::new(move |_ctx| {
                        let forward = forward.clone();
                        let shortcut = shortcut_key.clone();
                        Box::pin(async move {
                            forward
                                .dispatch(json!({"kind": "shortcut", "shortcut": shortcut}), false)
                                .await
                                .map(|_| ())
                        })
                    }),
                )
                .map_err(|e| ("stale", e.to_string()))?;
            Ok(Value::Null)
        }

        "registerFlag" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "registerFlag: missing name".to_owned()))?
                .to_owned();
            let flag_type = match str_arg(&args, "type") {
                Some("string") => FlagType::String,
                _ => FlagType::Boolean,
            };
            let raw_default = args.get("default").filter(|v| !v.is_null());
            let default = raw_default.and_then(|v| match v {
                Value::Bool(b) => Some(FlagValue::Boolean(*b)),
                Value::String(s) => Some(FlagValue::String(s.clone())),
                _ => None,
            });
            // f47faf459 (V14-11 FR-E): reject a default whose JSON type does
            // not match the declared flag type — including kinds that have
            // no FlagValue variant (upstream compares `typeof`).
            if let Some(raw) = raw_default {
                let matches = matches!(
                    (&default, flag_type),
                    (Some(FlagValue::Boolean(_)), FlagType::Boolean)
                        | (Some(FlagValue::String(_)), FlagType::String)
                );
                if !matches {
                    let expected = match flag_type {
                        FlagType::Boolean => "boolean",
                        FlagType::String => "string",
                    };
                    let got = match raw {
                        Value::Bool(_) => "boolean",
                        Value::String(_) => "string",
                        Value::Number(_) => "number",
                        _ => "object",
                    };
                    return err(
                        "call",
                        format!(
                            "Invalid default for flag \"{name}\": expected {expected}, got {got}"
                        ),
                    );
                }
            }
            state
                .api
                .register_flag(
                    &name,
                    str_arg(&args, "description").map(str::to_owned),
                    flag_type,
                    default,
                )
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }

        "getFlag" => {
            let name = str_arg(&args, "name")
                .ok_or_else(|| ("invalidRequest", "getFlag: missing name".to_owned()))?;
            let value = state
                .api
                .get_flag(name)
                .map_err(|e| ("stale", e.to_string()))?;
            Ok(match value {
                Some(FlagValue::Boolean(b)) => json!(b),
                Some(FlagValue::String(s)) => json!(s),
                None => Value::Null,
            })
        }

        "registerMessageRenderer" | "registerEntryRenderer" => {
            let custom_type = str_arg(&args, "customType")
                .ok_or_else(|| ("invalidRequest", "missing customType".to_owned()))?
                .to_owned();
            let forward = state.forward.clone();
            let is_message = method == "registerMessageRenderer";
            let result = if is_message {
                state.api.register_message_renderer(
                    &custom_type,
                    Arc::new(move |message, options| {
                        let forward = forward.clone();
                        forward
                            .dispatch_blocking(
                                json!({
                                    "kind": "render",
                                    "what": "message",
                                    "message": message,
                                    "options": options,
                                }),
                                false,
                            )
                            .map(Some)
                    }),
                )
            } else {
                state.api.register_entry_renderer(
                    &custom_type,
                    Arc::new(move |entry, options| {
                        let forward = forward.clone();
                        forward
                            .dispatch_blocking(
                                json!({
                                    "kind": "render",
                                    "what": "entry",
                                    "entry": entry,
                                    "options": options,
                                }),
                                false,
                            )
                            .map(Some)
                    }),
                )
            };
            result.map_err(|e| ("stale", e.to_string()))?;
            Ok(Value::Null)
        }

        // v0.11: registerMarkdownTransformer (types.ts:1292 @ 4181f66).
        // Chained Markdown source transformer — TUI rendering wiring is T29;
        // the host stores one transformer per extension. The guest dispatch
        // for `render` kind "markdownTransform" is handled by the forward
        // path (same as message/entry renderers).
        "registerMarkdownTransformer" => {
            let options = args
                .get("options")
                .cloned()
                .map(serde_json::from_value::<crate::types::MarkdownTransformerOptions>)
                .transpose()
                .map_err(|error| ("invalidRequest", error.to_string()))?
                .unwrap_or_default();
            let forward = state.forward.clone();
            state
                .api
                .register_markdown_transformer_with_options(
                    Arc::new(move |markdown, context| {
                        let forward = forward.clone();
                        // On error, return the input unchanged (upstream
                        // applyMarkdownTransformers catches and continues).
                        match forward.dispatch_blocking(
                            json!({
                                "kind": "render",
                                "what": "markdownTransform",
                                "markdown": markdown,
                                "context": context,
                            }),
                            false,
                        ) {
                            // markdown-transform.ts:19-23: non-string Ok return
                            // preserves the current markdown (do not assign).
                            Ok(result) => result
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| markdown.to_owned()),
                            Err(_) => markdown,
                        }
                    }),
                    options,
                )
                .map_err(|e| ("stale", e.to_string()))?;
            Ok(Value::Null)
        }

        // ------------------------------------------------------------------
        // Actions (HostActions)
        // ------------------------------------------------------------------
        "sendMessage" => {
            let message = args.get("message").cloned().unwrap_or(Value::Null);
            let options = args.get("options").cloned().map(parse_send_message_options);
            state
                .api
                .send_message(message, options)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "sendUserMessage" => {
            let content = args.get("content").cloned().unwrap_or(Value::Null);
            let options = args
                .get("options")
                .cloned()
                .map(|options| SendUserMessageOptions {
                    deliver_as: options.get("deliverAs").and_then(parse_deliver_as),
                    expand_prompt_templates: options
                        .get("expandPromptTemplates")
                        .and_then(Value::as_bool),
                });
            state
                .api
                .send_user_message(content, options)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "appendEntry" => {
            let custom_type = str_arg(&args, "customType").unwrap_or_default();
            state
                .api
                .append_entry(custom_type, args.get("data").cloned())
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "appendUsage" => {
            let record: crate::types::UsageRecord = serde_json::from_value(args.clone())
                .map_err(|e| ("invalidRequest", format!("appendUsage: {e}")))?;
            state
                .api
                .append_usage(record)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "setSessionName" => {
            state
                .api
                .set_session_name(str_arg(&args, "name").unwrap_or_default())
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "getSessionName" => Ok(state
            .api
            .get_session_name()
            .map_err(|e| (error_kind(&e), e.to_string()))?
            .map(Value::from)
            .unwrap_or(Value::Null)),
        "setLabel" => {
            state
                .api
                .set_label(
                    str_arg(&args, "entryId").unwrap_or_default(),
                    str_arg(&args, "label"),
                )
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "exec" => {
            let command = str_arg(&args, "command").unwrap_or_default().to_owned();
            let exec_args: Vec<String> = args
                .get("args")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let options = args
                .get("options")
                .cloned()
                .map(serde_json::from_value::<crate::api::ExecOptions>)
                .transpose()
                .map_err(|error| ("invalidRequest", error.to_string()))?;
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move {
                api.exec(&command, &exec_args, options).await
            })
            .and_then(|result| {
                result
                    .map(|r| serde_json::to_value(r).unwrap_or(Value::Null))
                    .map_err(|e| (error_kind(&e), e.to_string()))
            })
        }
        "getActiveTools" => Ok(json!(
            state
                .api
                .get_active_tools()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "getAllTools" => Ok(json!(
            state
                .api
                .get_all_tools()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "setActiveTools" => {
            let names: Vec<String> = args
                .get("toolNames")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            state
                .api
                .set_active_tools(names)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        // V16-14: session-scoped exposure overrides (TE43 dependency).
        "setToolExposures" => {
            let exposures = parse_tool_exposures(&args)?;
            let applied = state
                .api
                .set_tool_exposures(exposures)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(json!({ "updated": applied }))
        }
        "clearToolExposures" => {
            let names = parse_tool_names(&args)?;
            let cleared = state
                .api
                .clear_tool_exposures(names)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(json!({ "cleared": cleared }))
        }
        "getCommands" => Ok(json!(
            state
                .api
                .get_commands()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "setModel" => {
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            let model = args.get("model").cloned().unwrap_or(Value::Null);
            let result = block_on(&handle, async move { api.set_model(model).await })?
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(json!(result))
        }
        "getThinkingLevel" => Ok(json!(
            state
                .api
                .get_thinking_level()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "setThinkingLevel" => {
            state
                .api
                .set_thinking_level(str_arg(&args, "level").unwrap_or("off"))
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        // V16-05 FR-B R4: permission-mode read/write (`getMode`/`setMode`).
        "getMode" => Ok(Value::String(
            state
                .api
                .get_mode()
                .map_err(|e| (error_kind(&e), e.to_string()))?,
        )),
        "setMode" => {
            state
                .api
                .set_mode(str_arg(&args, "mode").unwrap_or("default"))
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        // V16-05 FR-A R5: usage-provider framework (`ctx.usage.*`).
        "ctx.usage.listProviders" => Ok(json!(
            state
                .api
                .usage_list_providers()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.usage.fetch" => {
            let provider = str_arg(&args, "provider").unwrap_or_default().to_owned();
            if provider.is_empty() {
                return err("invalidRequest", "ctx.usage.fetch: missing provider");
            }
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(
                &handle,
                async move { api.usage_fetch(&provider, force).await },
            )?
            .map(|value| value.unwrap_or(Value::Null))
            .map_err(|e| (error_kind(&e), e.to_string()))
        }
        "ctx.usage.register" => {
            let provider = str_arg(&args, "provider").unwrap_or_default().to_owned();
            let script_path = str_arg(&args, "scriptPath").unwrap_or_default().to_owned();
            if provider.is_empty() || script_path.is_empty() {
                return err(
                    "invalidRequest",
                    "ctx.usage.register: provider and scriptPath are required",
                );
            }
            state
                .api
                .usage_register(&provider, &script_path)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "ctx.usage.cached" => {
            let provider = str_arg(&args, "provider").unwrap_or_default().to_owned();
            if provider.is_empty() {
                return err("invalidRequest", "ctx.usage.cached: missing provider");
            }
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move { api.usage_cached(&provider).await })?
                .map_err(|e| (error_kind(&e), e.to_string()))
        }
        "ctx.usage.fetchDetailed" => {
            let provider = str_arg(&args, "provider").unwrap_or_default().to_owned();
            if provider.is_empty() {
                return err(
                    "invalidRequest",
                    "ctx.usage.fetchDetailed: missing provider",
                );
            }
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move {
                api.usage_fetch_detailed(&provider, force).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))
        }
        "registerProvider" => {
            let name = str_arg(&args, "name").unwrap_or_default().to_owned();
            let config = args.get("config").cloned().unwrap_or(Value::Null);
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move {
                api.register_provider(&name, config).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "unregisterProvider" => {
            let name = str_arg(&args, "name").unwrap_or_default().to_owned();
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move { api.unregister_provider(&name).await })?
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        // V16-12 FR-A: `registerVirtualModel(definition)` — the route
        // callback is created here because only the host-call layer holds
        // the guest's dispatch handle. It round-trips
        // `{"kind":"virtualModelRoute","request":...}` into the guest and
        // fails closed while the same extension is blocked inside a model
        // host call (§8-1 reentrancy guard).
        "registerVirtualModel" => {
            let definition = args.get("definition").cloned().unwrap_or(Value::Null);
            let forward = state.forward.clone();
            let route_guard = state.api.extension().route_guard().clone();
            let route: crate::types::VirtualModelRouteFn = std::sync::Arc::new(move |request| {
                let forward = forward.clone();
                let route_guard = route_guard.clone();
                Box::pin(async move {
                    if route_guard.is_active() {
                        return Err(
                            "virtual model cannot be routed from within its own extension's model call"
                                .to_owned(),
                        );
                    }
                    forward
                        .dispatch(
                            json!({"kind": "virtualModelRoute", "request": request}),
                            false,
                        )
                        .await
                })
            });
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move {
                api.register_virtual_model(definition, route).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "unregisterVirtualModel" => {
            let provider = str_arg(&args, "provider").unwrap_or_default().to_owned();
            let id = str_arg(&args, "id").unwrap_or_default().to_owned();
            let api = state.api.clone();
            let handle = state.async_handle.clone();
            block_on(&handle, async move {
                api.unregister_virtual_model(&provider, &id).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }

        // ------------------------------------------------------------------
        // Event bus
        // ------------------------------------------------------------------
        "events.emit" => {
            let channel = str_arg(&args, "channel").unwrap_or_default();
            state
                .api
                .events()
                .emit(channel, args.get("data").cloned().unwrap_or(Value::Null))
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "events.on" => {
            let channel = str_arg(&args, "channel")
                .ok_or_else(|| ("invalidRequest", "events.on: missing channel".to_owned()))?
                .to_owned();
            let forward = state.forward.clone();
            let bus_channel = channel.clone();
            let _unsubscribe = state
                .api
                .events()
                .on(
                    &channel,
                    Arc::new(move |data| {
                        forward.dispatch_forget(json!({
                            "kind": "bus",
                            "channel": bus_channel,
                            "data": data,
                        }));
                    }),
                )
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            // 6ca423447: subscriptions are tracked by the runtime and
            // auto-unsubscribed on `invalidate()`. The handle is dropped —
            // calling it would unsubscribe immediately, and keeping it alive
            // in JS land is unnecessary since the runtime tracks it.
            std::mem::forget(_unsubscribe);
            Ok(Value::Null)
        }

        // ------------------------------------------------------------------
        // Context (ContextActions via ExtensionContext)
        // ------------------------------------------------------------------
        "ctx.isIdle" => Ok(json!(
            state
                .api
                .context()
                .is_idle()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.isProjectTrusted" => Ok(json!(
            state
                .api
                .context()
                .is_project_trusted()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.hasPendingMessages" => Ok(json!(
            state
                .api
                .context()
                .has_pending_messages()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.getContextUsage" => {
            let usage = state
                .api
                .context()
                .get_context_usage()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(usage).unwrap_or(Value::Null))
        }
        "ctx.sessionFile" => {
            // rpi additive (ADR-0022): `{path: string|null, id: string}`;
            // unbound hosts answer the all-null shape rather than an error
            // so guests can feature-detect.
            let info = state
                .api
                .context()
                .session_file()
                .map_err(|e| (error_kind(&e), e.to_string()))?
                .unwrap_or(ext::SessionFileInfo {
                    path: None,
                    id: String::new(),
                });
            Ok(serde_json::to_value(info).unwrap_or(Value::Null))
        }
        "ctx.sessionEntries" => {
            // rpi additive (ADR-0027): read-only `custom` entries of the
            // active branch. Both arguments are optional; invalid values
            // (non-string `customType`, non-positive/non-integer `limit`)
            // are treated as absent, and an explicit `limit` is capped at
            // SESSION_ENTRIES_MAX_LIMIT. Unbound hosts fail closed with [].
            let custom_type = str_arg(&args, "customType");
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| *limit > 0)
                .map(|limit| limit.min(ext::SESSION_ENTRIES_MAX_LIMIT));
            let entries = state
                .api
                .context()
                .session_entries(custom_type, limit)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(entries).unwrap_or(Value::Array(Vec::new())))
        }
        "ctx.sessionToolResults" => {
            // rpi additive (ADR-0030): read-only `role:"toolResult"`
            // entries of the active branch, filtered by exact `toolName`.
            // `toolName` is REQUIRED (missing/non-string → `invalidRequest`,
            // unlike sessionEntries' optional `customType` — the wider
            // read face must never degenerate into "all tools"); `limit`
            // follows the ADR-0027 contract (invalid values treated as
            // absent, explicit limits capped at SESSION_ENTRIES_MAX_LIMIT).
            // Unbound hosts fail closed with [].
            let Some(tool_name) = str_arg(&args, "toolName") else {
                return err(
                    "invalidRequest",
                    "ctx.sessionToolResults: required string arg `toolName`",
                );
            };
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .filter(|limit| *limit > 0)
                .map(|limit| limit.min(ext::SESSION_ENTRIES_MAX_LIMIT));
            let results = state
                .api
                .context()
                .session_tool_results(tool_name, limit)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(results).unwrap_or(Value::Array(Vec::new())))
        }
        "ctx.sessionStats" => {
            // rpi additive (ADR-0040 / V18-02): the host's absolute session
            // snapshot. Empty args; unbound hosts answer `null` (feature
            // probe), live hosts answer one consistent object.
            //
            // V19-07 (ADR-0049 decision 8 / R5.2.8): the OPTIONAL additive
            // argument `{countsOnly: true}` asks for the O(1) identity +
            // counts shape instead (no entry clone/iteration, no usage
            // aggregation). Only the boolean `true` selects it; anything else
            // keeps the legacy full-snapshot behavior. A host that does not
            // implement the probe falls back to the full snapshot, so the
            // guest code is the same on every host (`rpiAbi` stays 1).
            let counts_only = matches!(args.get("countsOnly"), Some(Value::Bool(true)));
            let context = state.api.context();
            let value = if counts_only {
                let counts = context
                    .session_counts()
                    .map_err(|e| (error_kind(&e), e.to_string()))?;
                match counts {
                    Some(counts) => serde_json::to_value(counts).unwrap_or(Value::Null),
                    None => {
                        let stats = context
                            .session_stats()
                            .map_err(|e| (error_kind(&e), e.to_string()))?;
                        serde_json::to_value(stats).unwrap_or(Value::Null)
                    }
                }
            } else {
                let stats = context
                    .session_stats()
                    .map_err(|e| (error_kind(&e), e.to_string()))?;
                serde_json::to_value(stats).unwrap_or(Value::Null)
            };
            Ok(value)
        }
        "ctx.getSystemPrompt" => Ok(json!(
            state
                .api
                .context()
                .get_system_prompt()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.model" => Ok(state
            .api
            .context()
            .model()
            .map_err(|e| (error_kind(&e), e.to_string()))?
            .unwrap_or(Value::Null)),
        "ctx.cwd" => Ok(json!(
            state
                .api
                .context()
                .cwd()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.mode" => {
            let mode = state
                .api
                .context()
                .mode()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(mode).unwrap_or(Value::Null))
        }
        "ctx.hasUI" => Ok(json!(
            state
                .api
                .context()
                .has_ui()
                .map_err(|e| (error_kind(&e), e.to_string()))?
        )),
        "ctx.abort" => {
            state
                .api
                .context()
                .abort()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "ctx.shutdown" => {
            state
                .api
                .context()
                .shutdown()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "ctx.compact" => {
            state
                .api
                .context()
                .compact(crate::api::CompactOptions {
                    custom_instructions: str_arg(&args, "customInstructions").map(str::to_owned),
                    on_complete: None,
                    on_error: None,
                })
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }

        // --------------------------------------------------------------
        // v0.11 context additions (types.ts @ 4181f66)
        // --------------------------------------------------------------
        "ctx.scopedModels" => {
            let scoped = state
                .api
                .context()
                .scoped_models()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(&scoped).unwrap_or(Value::Null))
        }
        "ctx.getSystemPromptSource" => {
            let path = state
                .api
                .context()
                .get_system_prompt_source()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(match path {
                Some(p) => json!(p),
                None => Value::Null,
            })
        }
        "ctx.getAppendSystemPromptSources" => {
            let paths = state
                .api
                .context()
                .get_append_system_prompt_sources()
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(serde_json::to_value(&paths).unwrap_or_else(|_| json!([])))
        }
        "ctx.modelRegistry.complete" => {
            let model = args
                .get("model")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing model".to_owned()))?;
            let context = args
                .get("context")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing context".to_owned()))?;
            let options = args.get("options").cloned();
            let api = state.api.clone();
            // §8-1 guard: draining the request here blocks the guest thread,
            // so a route callback must not dispatch back into this guest.
            let _route_guard = state.api.extension().route_guard().clone().enter();
            let result = block_on(&state.async_handle.clone(), async move {
                api.model_registry_complete(model, context, options).await
            })?;
            let result = result.map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(result.unwrap_or(Value::Null))
        }
        "ctx.modelRegistry.stream" | "ctx.modelRegistry.streamSimple" => {
            // #8964 (1f78cea7a): the collected form of the upstream
            // `AssistantMessageEventStream` — the synchronous JSON host-call
            // boundary cannot carry a live async iterable, so the stream is
            // drained server-side: every event plus the final message in
            // one reply. Setup failures (bad model JSON, unbound session)
            // surface as error events + error result, matching upstream's
            // "setup failures produce error events and error results".
            let model = args
                .get("model")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing model".to_owned()))?;
            let context = args
                .get("context")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing context".to_owned()))?;
            let options = args.get("options").cloned();
            let simple = method == "ctx.modelRegistry.streamSimple";
            let api = state.api.clone();
            // §8-1 guard: the stream is drained while the guest thread waits,
            // so a route callback must not dispatch back into this guest.
            let _route_guard = state.api.extension().route_guard().clone().enter();
            let outcome = block_on(&state.async_handle.clone(), async move {
                let stream = if simple {
                    api.model_registry_stream_simple(model, context, options)
                } else {
                    api.model_registry_stream(model, context, options)
                };
                let stream = stream?;
                let events: Vec<rpi_ai::types::StreamEvent> =
                    futures::StreamExt::collect(stream.clone()).await;
                let result = stream.result().await;
                Ok::<serde_json::Value, crate::error::ExtError>(json!({
                    "events": events,
                    "result": result,
                }))
            })?;
            let outcome = outcome.map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(outcome)
        }
        "ctx.modelRegistry.find" => {
            let provider = str_arg(&args, "provider").unwrap_or_default();
            let model_id = str_arg(&args, "modelId").unwrap_or_default();
            let result = state
                .api
                .model_registry_find(provider, model_id)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(result.unwrap_or(Value::Null))
        }
        // V16-12 §8-7 example port: the non-chat catalog lookup and the
        // structured classifier face (`model-registry.ts:76-77`, `:173-179`).
        "ctx.modelRegistry.findOfType" => {
            let model_type = str_arg(&args, "type").unwrap_or("chat");
            let provider = str_arg(&args, "provider").unwrap_or_default();
            let model_id = str_arg(&args, "modelId").unwrap_or_default();
            let result = state
                .api
                .model_registry_find_of_type(model_type, provider, model_id)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(result.unwrap_or(Value::Null))
        }
        "ctx.modelRegistry.classify" => {
            let model = args
                .get("model")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing model".to_owned()))?;
            let context = args
                .get("context")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing context".to_owned()))?;
            let options = args.get("options").cloned();
            let api = state.api.clone();
            let result = block_on(&state.async_handle.clone(), async move {
                api.model_registry_classify(model, context, options).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(result.unwrap_or(Value::Null))
        }
        "ctx.modelRegistry.hasConfiguredAuth" => {
            let provider_id = str_arg(&args, "providerId").unwrap_or_default();
            let result = state
                .api
                .model_registry_has_configured_auth(provider_id)
                .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(json!(result))
        }
        "ctx.modelRegistry.getApiKeyAndHeaders" => {
            // #7030: null header deletion markers MUST pass through unchanged.
            let model = args
                .get("model")
                .cloned()
                .ok_or_else(|| ("invalidRequest", "missing model".to_owned()))?;
            let api = state.api.clone();
            let result = block_on(&state.async_handle.clone(), async move {
                api.get_api_key_and_headers(model).await
            })?;
            let result = result.map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(result)
        }
        "ctx.setRuntimeApiKey" => {
            let provider_id = str_arg(&args, "providerId")
                .ok_or_else(|| ("invalidRequest", "missing providerId".to_owned()))?
                .to_owned();
            let api_key = str_arg(&args, "apiKey")
                .ok_or_else(|| ("invalidRequest", "missing apiKey".to_owned()))?
                .to_owned();
            let api = state.api.clone();
            block_on(&state.async_handle.clone(), async move {
                api.set_runtime_api_key(&provider_id, &api_key, None).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }
        "ctx.removeRuntimeApiKey" => {
            let provider_id = str_arg(&args, "providerId")
                .ok_or_else(|| ("invalidRequest", "missing providerId".to_owned()))?
                .to_owned();
            let api = state.api.clone();
            block_on(&state.async_handle.clone(), async move {
                api.remove_runtime_api_key(&provider_id).await
            })?
            .map_err(|e| (error_kind(&e), e.to_string()))?;
            Ok(Value::Null)
        }

        // ------------------------------------------------------------------
        // Command context (CommandContextActions) — command dispatches only
        // ------------------------------------------------------------------
        m if m.starts_with("command.") => {
            if !state.in_command.get() {
                return err(
                    "invalidRequest",
                    format!("{m} is only available inside a command handler"),
                );
            }
            let command_actions = state.api.runtime().command_actions();
            let Some(actions) = command_actions else {
                // Unbound: upstream defaults (runner.ts:421-427).
                return Ok(json!({"cancelled": false}));
            };
            let handle = state.async_handle.clone();
            match m {
                "command.waitForIdle" => {
                    block_on(&handle, async move { actions.wait_for_idle().await })?;
                    Ok(Value::Null)
                }
                "command.newSession" => {
                    let parent = str_arg(&args, "parentSession").map(str::to_owned);
                    let cancelled =
                        block_on(
                            &handle,
                            async move { actions.new_session(parent, None).await },
                        )?;
                    Ok(json!({"cancelled": cancelled}))
                }
                "command.fork" => {
                    let entry_id = str_arg(&args, "entryId").unwrap_or_default().to_owned();
                    let position = str_arg(&args, "position").map(str::to_owned);
                    let cancelled = block_on(&handle, async move {
                        actions.fork(&entry_id, position, None).await
                    })?;
                    Ok(json!({"cancelled": cancelled}))
                }
                "command.navigateTree" => {
                    let target_id = str_arg(&args, "targetId").unwrap_or_default().to_owned();
                    let options: crate::api::NavigateTreeOptions = args
                        .get("options")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                        .unwrap_or_default();
                    let cancelled = block_on(&handle, async move {
                        actions.navigate_tree(&target_id, options).await
                    })?;
                    Ok(json!({"cancelled": cancelled}))
                }
                "command.switchSession" => {
                    let path = str_arg(&args, "sessionPath").unwrap_or_default().to_owned();
                    let cancelled =
                        block_on(
                            &handle,
                            async move { actions.switch_session(&path, None).await },
                        )?;
                    Ok(json!({"cancelled": cancelled}))
                }
                "command.reload" => {
                    block_on(&handle, async move { actions.reload().await })?;
                    Ok(Value::Null)
                }
                _ => err("unknownMethod", format!("unknown host call: {m}")),
            }
        }

        // ------------------------------------------------------------------
        // UI bridge (28 methods, "ui.<name>")
        // ------------------------------------------------------------------
        m if m.starts_with("ui.") => super::ui_dispatch::dispatch(state, m, args),

        _ => err("unknownMethod", format!("unknown host call: {method}")),
    }
}

fn error_kind(error: &crate::error::ExtError) -> &'static str {
    match error {
        crate::error::ExtError::Stale(_) => "stale",
        crate::error::ExtError::Unbound(_) => "unbound",
        crate::error::ExtError::CapabilityDenied(_) => "capabilityDenied",
        crate::error::ExtError::InvalidInput(_) => "invalidRequest",
        _ => "call",
    }
}

fn parse_deliver_as(value: &Value) -> Option<DeliverAs> {
    match value.as_str()? {
        "steer" => Some(DeliverAs::Steer),
        "followUp" => Some(DeliverAs::FollowUp),
        "nextTurn" => Some(DeliverAs::NextTurn),
        _ => None,
    }
}

fn parse_send_message_options(options: Value) -> SendMessageOptions {
    SendMessageOptions {
        trigger_turn: bool_arg(&options, "triggerTurn"),
        deliver_as: options.get("deliverAs").and_then(parse_deliver_as),
    }
}

/// `setToolExposures` args (V16-14): `{"exposures": {"<name>": "<exposure>"}}`.
/// The whole map is validated before any override is applied
/// (all-or-nothing: an invalid value rejects the call before the host
/// touches session state).
fn parse_tool_exposures(
    args: &Value,
) -> Result<Vec<(String, ext::ToolExposure)>, (&'static str, String)> {
    let object = args
        .get("exposures")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            (
                "invalidRequest",
                "setToolExposures: missing exposures object".to_owned(),
            )
        })?;
    let mut parsed: Vec<(String, ext::ToolExposure)> = Vec::with_capacity(object.len());
    for (name, value) in object {
        let exposure: ext::ToolExposure = serde_json::from_value(value.clone()).map_err(|_| {
            (
                "invalidRequest",
                format!("setToolExposures: invalid exposure for tool \"{name}\""),
            )
        })?;
        parsed.push((name.clone(), exposure));
    }
    Ok(parsed)
}

/// `clearToolExposures` args (V16-14): `{"names": ["<name>", ...]}`.
fn parse_tool_names(args: &Value) -> Result<Vec<String>, (&'static str, String)> {
    let values = args.get("names").and_then(Value::as_array).ok_or_else(|| {
        (
            "invalidRequest",
            "clearToolExposures: missing names array".to_owned(),
        )
    })?;
    values
        .iter()
        .map(|value| {
            value.as_str().map(str::to_owned).ok_or_else(|| {
                (
                    "invalidRequest",
                    "clearToolExposures: names must be strings".to_owned(),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The capability gate is fail-closed: methods not listed in
    /// `required_capability` are classified `UnknownMethod` and rejected
    /// before dispatch, instead of silently inheriting a capability.
    #[test]
    fn unknown_methods_are_unclassified() {
        assert!(matches!(
            required_capability("ctx.totallyMadeUp"),
            CapabilityRequirement::UnknownMethod
        ));
        assert!(matches!(
            required_capability("registerSomethingNew"),
            CapabilityRequirement::UnknownMethod
        ));
        assert!(matches!(
            required_capability(""),
            CapabilityRequirement::UnknownMethod
        ));
    }

    #[test]
    fn known_methods_map_to_their_documented_capabilities() {
        use CapabilityRequirement::{Free, Requires};
        assert!(matches!(required_capability("on"), Free));
        assert!(matches!(required_capability("off"), Free));
        assert!(matches!(required_capability("getFlag"), Free));

        assert!(matches!(
            required_capability("registerTool"),
            Requires(Capability::Tools)
        ));
        assert!(matches!(
            required_capability("registerCommand"),
            Requires(Capability::Commands)
        ));
        assert!(matches!(
            required_capability("registerMarkdownTransformer"),
            Requires(Capability::Ui)
        ));
        assert!(matches!(
            required_capability("exec"),
            Requires(Capability::Exec)
        ));
        assert!(matches!(
            required_capability("registerProvider"),
            Requires(Capability::Provider)
        ));
        assert!(matches!(
            required_capability("events.emit"),
            Requires(Capability::Events)
        ));
        // Prefix arms: sub-dispatchers reject unlisted sub-methods.
        assert!(matches!(
            required_capability("ui.select"),
            Requires(Capability::Ui)
        ));
        assert!(matches!(
            required_capability("command.newSession"),
            Requires(Capability::Session)
        ));
        // v0.11 additions are Session-gated.
        assert!(matches!(
            required_capability("ctx.modelRegistry.getApiKeyAndHeaders"),
            Requires(Capability::Session)
        ));
        assert!(matches!(
            required_capability("ctx.scopedModels"),
            Requires(Capability::Session)
        ));
        assert!(matches!(
            required_capability("ctx.setRuntimeApiKey"),
            Requires(Capability::Session)
        ));
        // ADR-0022 addition is Session-gated (same family as ctx.*).
        assert!(matches!(
            required_capability("ctx.sessionFile"),
            Requires(Capability::Session)
        ));
        // ADR-0027 addition is Session-gated too (same family as ctx.*).
        assert!(matches!(
            required_capability("ctx.sessionEntries"),
            Requires(Capability::Session)
        ));
        // ADR-0030 addition is Session-gated too (same family as ctx.*).
        assert!(matches!(
            required_capability("ctx.sessionToolResults"),
            Requires(Capability::Session)
        ));
        // v0.1.4 C0 interactive UI additions are all `ui`-gated, additive.
        for method in crate::interactive_ui::INTERACTIVE_UI_METHODS {
            assert!(
                matches!(required_capability(method), Requires(Capability::Ui)),
                "{method}"
            );
        }
        // V16-14 additions are `tools`-gated (same family as registerTool).
        assert!(matches!(
            required_capability("setToolExposures"),
            Requires(Capability::Tools)
        ));
        assert!(matches!(
            required_capability("clearToolExposures"),
            Requires(Capability::Tools)
        ));
    }

    /// V16-14: the whole `exposures` map is validated before the host
    /// applies anything (all-or-nothing), and the `codemode-deferred`
    /// alias parses like it does in tool registration.
    #[test]
    fn parse_tool_exposures_accepts_wire_names_and_the_alias() {
        let parsed = parse_tool_exposures(&json!({
            "exposures": {
                "read": "direct",
                "run": "model-only",
                "scripted": "codemode",
                "late": "deferred",
                "secret": "hidden",
                "alias": "codemode-deferred",
            }
        }))
        .expect("parsed");
        let mut pairs = parsed;
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            pairs,
            vec![
                ("alias".to_owned(), ext::ToolExposure::Codemode),
                ("late".to_owned(), ext::ToolExposure::Deferred),
                ("read".to_owned(), ext::ToolExposure::Direct),
                ("run".to_owned(), ext::ToolExposure::ModelOnly),
                ("scripted".to_owned(), ext::ToolExposure::Codemode),
                ("secret".to_owned(), ext::ToolExposure::Hidden),
            ]
        );
    }

    #[test]
    fn parse_tool_exposures_rejects_missing_and_invalid_values() {
        assert!(parse_tool_exposures(&json!({})).is_err());
        assert!(parse_tool_exposures(&json!({"exposures": []})).is_err());
        let error = parse_tool_exposures(&json!({"exposures": {"read": "nope"}}))
            .expect_err("invalid value");
        assert_eq!(error.0, "invalidRequest");
        assert!(error.1.contains("read"));
    }

    #[test]
    fn parse_tool_names_requires_a_string_array() {
        assert!(parse_tool_names(&json!({})).is_err());
        assert!(parse_tool_names(&json!({"names": "read"})).is_err());
        assert!(parse_tool_names(&json!({"names": ["read", 4]})).is_err());
        assert_eq!(
            parse_tool_names(&json!({"names": ["read", "bash"]})).expect("parsed"),
            vec!["read".to_owned(), "bash".to_owned()]
        );
    }
}

/// V14-25 (ADR-0027): `ctx.sessionEntries` dispatch-level behavior — arg
/// parsing/validation/clamping at the ABI boundary, fail-closed `[]` for
/// unbound hosts, and the capability gate. Branch/filter/order semantics
/// against a real `SessionManager` live in
/// `rpi/tests/extension_ctx_session_entries_test.rs`.
#[cfg(test)]
mod session_entries_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::dispatch;
    use crate::api::{
        CompactOptions, ContextActions, ContextUsage, ExtensionApi, ExtensionRuntime,
        LoadedExtension,
    };
    use crate::types::SessionEntryInfo;
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};

    /// ContextActions recorder: captures the (customType, limit) pair the
    /// dispatch layer hands to the trait boundary.
    struct RecordingActions {
        calls: std::sync::Mutex<Vec<(Option<String>, Option<u64>)>>,
    }

    #[async_trait]
    impl ContextActions for RecordingActions {
        fn get_model(&self) -> Option<Value> {
            None
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn get_signal(&self) -> Option<tokio_util::sync::CancellationToken> {
            None
        }
        fn abort(&self) {}
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<ContextUsage> {
            None
        }
        fn compact(&self, _options: CompactOptions) {}
        fn get_system_prompt(&self) -> String {
            String::new()
        }
        fn get_system_prompt_options(&self) -> Value {
            Value::Null
        }
        fn get_session_entries(
            &self,
            custom_type: Option<&str>,
            limit: Option<u64>,
        ) -> Vec<SessionEntryInfo> {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((custom_type.map(str::to_owned), limit));
            vec![SessionEntryInfo {
                id: "stub".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                custom_type: custom_type.unwrap_or_default().to_owned(),
                data: Value::Null,
            }]
        }
    }

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v14-25>", "<inline:v14-25>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    /// A5 (dispatch level): a host with no bound ContextActions fails
    /// closed with `[]`, not an error.
    #[test]
    fn ctx_session_entries_unbound_answers_empty_array() {
        let mut state = host_state(HashSet::from([Capability::Session]));
        let value =
            dispatch(&mut state, "ctx.sessionEntries", json!({})).expect("unbound host answers []");
        assert_eq!(value, json!([]));
    }

    /// Arg contract at the trait boundary: optional `customType`/`limit`,
    /// non-positive / non-integer / non-string values treated as absent,
    /// explicit limits clamped to SESSION_ENTRIES_MAX_LIMIT.
    #[test]
    fn ctx_session_entries_arg_parsing_and_clamp() {
        let actions = Arc::new(RecordingActions {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions.clone() as Arc<dyn ContextActions>));

        dispatch(
            &mut state,
            "ctx.sessionEntries",
            json!({"customType": "mcp-approval-v1", "limit": 100}),
        )
        .expect("filtered call");
        dispatch(&mut state, "ctx.sessionEntries", json!({})).expect("empty-object call is legal");
        dispatch(
            &mut state,
            "ctx.sessionEntries",
            json!({"limit": 0, "customType": 42}),
        )
        .expect("invalid values are treated as absent");
        dispatch(&mut state, "ctx.sessionEntries", json!({"limit": u64::MAX}))
            .expect("oversized limit is clamped, not rejected");

        let calls = calls(&actions);
        assert_eq!(
            calls,
            vec![
                (Some("mcp-approval-v1".to_owned()), Some(100)),
                (None, None),
                (None, None),
                (None, Some(crate::types::SESSION_ENTRIES_MAX_LIMIT)),
            ],
            "limit 0 / non-string customType are absent; limit clamps at the host cap"
        );
    }

    /// The reply serializes the trait result through the `{"ok": [...]}`
    /// envelope shape (camelCase fields, verbatim data).
    #[test]
    fn ctx_session_entries_serializes_the_entry_shape() {
        let actions = Arc::new(RecordingActions {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions.clone() as Arc<dyn ContextActions>));
        let value = dispatch(
            &mut state,
            "ctx.sessionEntries",
            json!({"customType": "mcp-approval-v1"}),
        )
        .expect("call");
        assert_eq!(
            value,
            json!([{
                "id": "stub",
                "parentId": null,
                "timestamp": "",
                "customType": "mcp-approval-v1",
                "data": null,
            }]),
            "camelCase wire shape with data: null when the entry carries none"
        );
    }

    /// A9: without capability `session` the guest-call gate (checked in
    /// `handle_host_call` before dispatch) rejects with `capabilityDenied`.
    #[test]
    fn ctx_session_entries_requires_session_capability() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        let response = crate::wasm::handle_host_call(
            &mut state,
            b"{\"call\": \"ctx.sessionEntries\", \"args\": {}}",
        );
        let response: Value = serde_json::from_slice(&response).expect("envelope JSON");
        assert_eq!(
            response["error"]["kind"],
            json!("capabilityDenied"),
            "full envelope: {response}"
        );
    }

    fn calls(actions: &RecordingActions) -> Vec<(Option<String>, Option<u64>)> {
        actions
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// V18-02 (ADR-0040): `ctx.sessionStats` dispatch-level behavior — empty
/// args, unbound `null`, camelCase snapshot shape and the capability gate.
/// The absolute aggregation against a real session lives in
/// `rpi/src/core/extension_context.rs` tests.
#[cfg(test)]
mod session_stats_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::dispatch;
    use crate::api::{
        CompactOptions, ContextActions, ContextUsage, ExtensionApi, ExtensionRuntime,
        LoadedExtension,
    };
    use crate::types::{SessionCountsSnapshot, SessionStatsSnapshot, SessionTokenStats};
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};

    struct StatsActions {
        stats: Option<SessionStatsSnapshot>,
        /// `None` models a host that predates the counts-only probe.
        counts: Option<SessionCountsSnapshot>,
        /// How many times each probe ran (the budget: ≤ 1 per terminal).
        probes: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ContextActions for StatsActions {
        fn get_model(&self) -> Option<Value> {
            None
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn get_signal(&self) -> Option<tokio_util::sync::CancellationToken> {
            None
        }
        fn abort(&self) {}
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<ContextUsage> {
            None
        }
        fn compact(&self, _options: CompactOptions) {}
        fn get_system_prompt(&self) -> String {
            String::new()
        }
        fn get_system_prompt_options(&self) -> Value {
            Value::Null
        }
        fn session_stats(&self) -> Option<SessionStatsSnapshot> {
            self.stats.clone()
        }
        fn session_counts(&self) -> Option<SessionCountsSnapshot> {
            self.probes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.counts.clone()
        }
    }

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v18-02>", "<inline:v18-02>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    #[test]
    fn ctx_session_stats_is_session_capability() {
        assert!(matches!(
            super::required_capability("ctx.sessionStats"),
            super::CapabilityRequirement::Requires(Capability::Session)
        ));
    }

    #[test]
    fn unbound_host_answers_null() {
        let mut state = host_state(HashSet::from([Capability::Session]));
        let value = dispatch(&mut state, "ctx.sessionStats", json!({})).expect("unbound");
        assert_eq!(value, Value::Null);
    }

    #[test]
    fn snapshot_serializes_camel_case_and_omits_memory_session_file() {
        let actions = Arc::new(StatsActions {
            counts: None,
            probes: std::sync::atomic::AtomicUsize::new(0),
            stats: Some(SessionStatsSnapshot {
                session_id: "s1".to_owned(),
                session_file: None,
                started_at: "2026-10-27T10:00:00Z".to_owned(),
                entry_count: 9,
                user_messages: 4,
                assistant_messages: 5,
                tokens: SessionTokenStats {
                    input: 10,
                    output: 20,
                    cache_read: 30,
                    cache_write: 40,
                },
                cost: 1.5,
            }),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions as Arc<dyn ContextActions>));
        let value = dispatch(&mut state, "ctx.sessionStats", json!({})).expect("call");
        assert_eq!(
            value,
            json!({
                "sessionId": "s1",
                "startedAt": "2026-10-27T10:00:00Z",
                "entryCount": 9,
                "userMessages": 4,
                "assistantMessages": 5,
                "tokens": {
                    "input": 10,
                    "output": 20,
                    "cacheRead": 30,
                    "cacheWrite": 40
                },
                "cost": 1.5
            })
        );
        assert!(value.get("sessionFile").is_none());
        assert!(value.get("tokens").and_then(|t| t.get("total")).is_none());
    }

    fn full_snapshot() -> SessionStatsSnapshot {
        SessionStatsSnapshot {
            session_id: "s1".to_owned(),
            session_file: Some("/tmp/s1.jsonl".to_owned()),
            started_at: "2026-10-27T10:00:00Z".to_owned(),
            entry_count: 9,
            user_messages: 4,
            assistant_messages: 5,
            tokens: SessionTokenStats {
                input: 10,
                output: 20,
                cache_read: 30,
                cache_write: 40,
            },
            cost: 1.5,
        }
    }

    /// V19-07 (R5.2.8): `{countsOnly: true}` answers the identity + counts
    /// shape — no `tokens`, no `cost` — from the O(1) probe, and nothing
    /// else selects it.
    #[test]
    fn counts_only_arg_selects_the_counts_shape() {
        let actions = Arc::new(StatsActions {
            stats: Some(full_snapshot()),
            counts: Some(SessionCountsSnapshot {
                session_id: "s1".to_owned(),
                session_file: Some("/tmp/s1.jsonl".to_owned()),
                started_at: "2026-10-27T10:00:00Z".to_owned(),
                entry_count: 9,
                user_messages: 4,
                assistant_messages: 5,
            }),
            probes: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions.clone() as Arc<dyn ContextActions>));
        let value =
            dispatch(&mut state, "ctx.sessionStats", json!({"countsOnly": true})).expect("probe");
        assert_eq!(
            value,
            json!({
                "sessionId": "s1",
                "sessionFile": "/tmp/s1.jsonl",
                "startedAt": "2026-10-27T10:00:00Z",
                "entryCount": 9,
                "userMessages": 4,
                "assistantMessages": 5,
            })
        );
        assert!(
            value.get("tokens").is_none(),
            "the probe never aggregates usage"
        );
        assert!(value.get("cost").is_none());
        assert_eq!(actions.probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Every other argument shape keeps the full snapshot (and never
        // runs the probe).
        for args in [
            json!({}),
            json!({"countsOnly": false}),
            json!({"countsOnly": "true"}),
            json!({"countsOnly": 1}),
            json!({"countsOnly": null}),
        ] {
            let value = dispatch(&mut state, "ctx.sessionStats", args.clone()).expect("full");
            assert_eq!(value["tokens"]["output"], 20, "{args}");
            assert!(value.get("cost").is_some(), "{args}");
        }
        assert_eq!(actions.probes.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A host without the O(1) probe answers `{countsOnly:true}` with its
    /// full snapshot: the argument is additive and `rpiAbi` stays 1.
    #[test]
    fn counts_only_falls_back_to_the_full_snapshot_on_an_old_host() {
        let actions = Arc::new(StatsActions {
            stats: Some(full_snapshot()),
            counts: None,
            probes: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions as Arc<dyn ContextActions>));
        let value = dispatch(&mut state, "ctx.sessionStats", json!({"countsOnly": true}))
            .expect("fallback");
        assert_eq!(value["assistantMessages"], 5);
        assert_eq!(value["tokens"]["cacheWrite"], 40);
        // Unbound stays `null` for both shapes.
        let mut state = host_state(HashSet::from([Capability::Session]));
        assert_eq!(
            dispatch(&mut state, "ctx.sessionStats", json!({"countsOnly": true})).expect("unbound"),
            Value::Null
        );
    }

    #[test]
    fn file_backed_session_keeps_the_path() {
        let actions = Arc::new(StatsActions {
            counts: None,
            probes: std::sync::atomic::AtomicUsize::new(0),
            stats: Some(SessionStatsSnapshot {
                session_id: "s2".to_owned(),
                session_file: Some("/tmp/s2.jsonl".to_owned()),
                started_at: "2026-10-27T10:00:00Z".to_owned(),
                entry_count: 0,
                user_messages: 0,
                assistant_messages: 0,
                tokens: SessionTokenStats::default(),
                cost: 0.0,
            }),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions as Arc<dyn ContextActions>));
        let value = dispatch(&mut state, "ctx.sessionStats", json!({})).expect("call");
        assert_eq!(value["sessionFile"], "/tmp/s2.jsonl");
    }
}

/// V15-14 (ADR-0030): `ctx.sessionToolResults` dispatch-level behavior —
/// required `toolName`, limit validation/clamping at the ABI boundary,
/// fail-closed `[]` for unbound hosts, and the capability gate.
/// Branch/filter/order semantics against a real `SessionManager` live in
/// `rpi/tests/extension_ctx_session_tool_results_test.rs`.
#[cfg(test)]
mod session_tool_results_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};

    use super::dispatch;
    use crate::api::{
        CompactOptions, ContextActions, ContextUsage, ExtensionApi, ExtensionRuntime,
        LoadedExtension,
    };
    use crate::types::SessionToolResultInfo;
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};

    /// ContextActions recorder: captures the (toolName, limit) pair the
    /// dispatch layer hands to the trait boundary.
    struct RecordingActions {
        calls: std::sync::Mutex<Vec<(String, Option<u64>)>>,
    }

    #[async_trait]
    impl ContextActions for RecordingActions {
        fn get_model(&self) -> Option<Value> {
            None
        }
        fn is_idle(&self) -> bool {
            true
        }
        fn is_project_trusted(&self) -> bool {
            true
        }
        fn get_signal(&self) -> Option<tokio_util::sync::CancellationToken> {
            None
        }
        fn abort(&self) {}
        fn has_pending_messages(&self) -> bool {
            false
        }
        fn shutdown(&self) {}
        fn get_context_usage(&self) -> Option<ContextUsage> {
            None
        }
        fn compact(&self, _options: CompactOptions) {}
        fn get_system_prompt(&self) -> String {
            String::new()
        }
        fn get_system_prompt_options(&self) -> Value {
            Value::Null
        }
        fn get_session_tool_results(
            &self,
            tool_name: &str,
            limit: Option<u64>,
        ) -> Vec<SessionToolResultInfo> {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((tool_name.to_owned(), limit));
            vec![SessionToolResultInfo {
                id: "stub".to_owned(),
                parent_id: None,
                timestamp: String::new(),
                tool_name: tool_name.to_owned(),
                is_error: false,
                details: Value::Null,
            }]
        }
    }

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v15-14>", "<inline:v15-14>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    fn calls(actions: &RecordingActions) -> Vec<(String, Option<u64>)> {
        actions
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Fail-closed: a host with no bound ContextActions answers `[]`, not
    /// an error.
    #[test]
    fn ctx_session_tool_results_unbound_answers_empty_array() {
        let mut state = host_state(HashSet::from([Capability::Session]));
        let value = dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo"}),
        )
        .expect("unbound host answers []");
        assert_eq!(value, json!([]));
    }

    /// Arg contract at the trait boundary: `toolName` REQUIRED (missing /
    /// non-string → `invalidRequest` — the wider read face must never
    /// degenerate into "all tools"); `limit` follows ADR-0027 (invalid
    /// values absent, explicit limits clamped to SESSION_ENTRIES_MAX_LIMIT).
    #[test]
    fn ctx_session_tool_results_arg_contract() {
        let actions = Arc::new(RecordingActions {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions.clone() as Arc<dyn ContextActions>));

        dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo", "limit": 100}),
        )
        .expect("filtered call");
        dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo"}),
        )
        .expect("limit is optional");
        dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo", "limit": 0}),
        )
        .expect("invalid limit treated as absent");
        dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo", "limit": u64::MAX}),
        )
        .expect("oversized limit is clamped, not rejected");

        assert_eq!(
            calls(&actions),
            vec![
                ("todo".to_owned(), Some(100)),
                ("todo".to_owned(), None),
                ("todo".to_owned(), None),
                (
                    "todo".to_owned(),
                    Some(crate::types::SESSION_ENTRIES_MAX_LIMIT)
                ),
            ],
            "limit 0 absent; limit clamps at the host cap"
        );

        // toolName missing / non-string → invalidRequest, nothing read.
        for bad_args in [json!({}), json!({"toolName": 42}), json!({"limit": 5})] {
            let error = dispatch(&mut state, "ctx.sessionToolResults", bad_args.clone())
                .expect_err("required toolName");
            assert_eq!(error.0, "invalidRequest", "args: {bad_args}");
        }
        assert_eq!(
            calls(&actions).len(),
            4,
            "rejected calls never reach the trait boundary"
        );
    }

    /// The reply serializes the six-field ADR-0030 shape (camelCase,
    /// `details` always present, no content key).
    #[test]
    fn ctx_session_tool_results_serializes_the_frozen_shape() {
        let actions = Arc::new(RecordingActions {
            calls: std::sync::Mutex::new(Vec::new()),
        });
        let mut state = host_state(HashSet::from([Capability::Session]));
        state
            .api
            .runtime()
            .set_context_actions(Some(actions.clone() as Arc<dyn ContextActions>));
        let value = dispatch(
            &mut state,
            "ctx.sessionToolResults",
            json!({"toolName": "todo"}),
        )
        .expect("call");
        assert_eq!(
            value,
            json!([{
                "id": "stub",
                "parentId": null,
                "timestamp": "",
                "toolName": "todo",
                "isError": false,
                "details": null,
            }]),
            "camelCase six-field wire shape with details: null when absent"
        );
    }

    /// Without capability `session` the guest-call gate (checked in
    /// `handle_host_call` before dispatch) rejects with `capabilityDenied`.
    #[test]
    fn ctx_session_tool_results_requires_session_capability() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        let response = crate::wasm::handle_host_call(
            &mut state,
            b"{\"call\": \"ctx.sessionToolResults\", \"args\": {\"toolName\": \"todo\"}}",
        );
        let response: Value = serde_json::from_slice(&response).expect("envelope JSON");
        assert_eq!(
            response["error"]["kind"],
            json!("capabilityDenied"),
            "full envelope: {response}"
        );
    }
}

#[cfg(test)]
mod c3_dispose_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    use super::dispatch;
    use crate::api::{ExtensionApi, ExtensionRuntime, LoadedExtension};
    use crate::interactive_ui::DisposeReason;
    use crate::test_bridge::TestUiBridge;
    use crate::types::{ExtensionMode, ToolExecuteRequest};
    use crate::wasm::{Capability, DispatchTarget, GuestCommand, HostState, WasmForward};

    fn wasm_host_state(
        capabilities: HashSet<Capability>,
    ) -> (
        HostState,
        tokio::runtime::Runtime,
        std::sync::mpsc::Receiver<GuestCommand>,
        Arc<TestUiBridge>,
    ) {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:c0>", "<inline:c0>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let bridge = Arc::new(TestUiBridge::new());
        api.runtime()
            .set_ui_bridge(Some(bridge.clone()), ExtensionMode::Tui);
        let state = HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        };
        (state, runtime, rx, bridge)
    }

    /// V14-23 C3 (R-U1.5 / design §3.6): cancelling the tool execution's
    /// abort token delivers `dispose{toolAbort}` to the extension's mounted
    /// component through the bridge — owner-stamped with the extension
    /// namespace, before the tool dispatch returns. A completed tool (no
    /// cancellation) never fires the dispose.
    #[test]
    fn component_dispose_tool_abort_watcher_fires_on_cancel() {
        let (mut state, runtime, rx, bridge) = wasm_host_state(HashSet::from([Capability::Tools]));

        dispatch(
            &mut state,
            "registerTool",
            json!({"definition": {
                "name": "dialog_tool",
                "label": "Dialog Tool",
                "description": "mounts a component",
                "parameters": {"type": "object"},
            }}),
        )
        .expect("registerTool dispatch");
        let tools = state.api.extension().tools();
        let execute = tools
            .get("dialog_tool")
            .expect("registered tool")
            .definition
            .execute
            .clone();

        // Cancellation case: the "guest" cancels the run signal while the
        // toolExecute dispatch is in flight, then answers.
        {
            let signal = CancellationToken::new();
            let cancel_signal = signal.clone();
            let bridge_probe = bridge.clone();
            let guest = runtime.spawn(async move {
                while let Ok(command) = rx.recv() {
                    let GuestCommand::Dispatch {
                        message, respond, ..
                    } = command
                    else {
                        continue;
                    };
                    let message: Value = serde_json::from_slice(&message).expect("guest message");
                    if message["kind"] == "toolExecute" {
                        // The user aborts the turn mid-tool.
                        cancel_signal.cancel();
                        // Let the watcher observe the cancellation BEFORE the
                        // tool returns (deterministic, no scheduler race).
                        for _ in 0..200 {
                            if !bridge_probe.aborts().is_empty() {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                        respond
                            .send(Ok(json!({
                                "content": [{"type": "text", "text": "aborted-but-returned"}],
                                "details": null,
                            })))
                            .expect("respond");
                        // Exit after one round-trip: a worker blocked in
                        // `rx.recv()` cannot park and would deadlock runtime
                        // shutdown while the sender still lives in HostState.
                        break;
                    }
                }
            });
            let request = ToolExecuteRequest {
                tool_call_id: "call_1".to_owned(),
                params: json!({}),
                signal,
                on_update: None,
            };
            let ctx = state.api.context();
            let result = runtime
                .block_on(async { execute(request, ctx).await })
                .expect("tool result after abort");
            let text = match result.content.first() {
                Some(rpi_ai::types::ToolResultContent::Text(text)) => text.text.clone(),
                other => panic!("expected text content: {other:?}"),
            };
            assert_eq!(text, "aborted-but-returned");
            guest.abort();

            let aborts = bridge.aborts();
            assert_eq!(
                aborts,
                vec![("inline".to_owned(), DisposeReason::ToolAbort)],
                "owner = the registering extension's namespace, reason = toolAbort"
            );
        }

        // No-cancellation case: a normally completing tool never disposes.
        {
            let (mut state2, runtime2, rx2, bridge2) =
                wasm_host_state(HashSet::from([Capability::Tools]));
            dispatch(
                &mut state2,
                "registerTool",
                json!({"definition": {"name": "plain_tool", "parameters": {"type": "object"}}}),
            )
            .expect("registerTool");
            let tools = state2.api.extension().tools();
            let execute = tools
                .get("plain_tool")
                .expect("registered")
                .definition
                .execute
                .clone();
            // One round-trip then exit (same shutdown-hazard note as above).
            let guest = runtime2.spawn(async move {
                if let Ok(GuestCommand::Dispatch { respond, .. }) = rx2.recv() {
                    let _ = respond.send(Ok(json!({
                        "content": [{"type": "text", "text": "done"}],
                        "details": null,
                    })));
                }
            });
            let request = ToolExecuteRequest {
                tool_call_id: "call_2".to_owned(),
                params: json!({}),
                signal: CancellationToken::new(),
                on_update: None,
            };
            let ctx = state2.api.context();
            let result = runtime2
                .block_on(async { execute(request, ctx).await })
                .expect("tool result");
            let text = match result.content.first() {
                Some(rpi_ai::types::ToolResultContent::Text(text)) => text.text.clone(),
                other => panic!("expected text content: {other:?}"),
            };
            assert_eq!(text, "done");
            guest.abort();
            assert!(
                bridge2.aborts().is_empty(),
                "no cancellation → no dispose: {:?}",
                bridge2.aborts()
            );
        }
    }
}

/// #8967 (V15-09): the `on`/`off` host-call protocol — `on` answers a
/// per-registration `subscriptionId`, `off` removes exactly that
/// registration (dispatch-order semantics live in runner_test.rs
/// "event subscriptions").
#[cfg(test)]
mod on_off_tests {
    use super::*;
    use crate::api::{ExtensionApi, ExtensionRuntime, LoadedExtension};
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};
    use std::collections::HashSet;

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v15-09>", "<inline:v15-09>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    #[test]
    fn on_returns_subscription_id_and_off_removes_registration() {
        let mut state = host_state(HashSet::new());
        let first = dispatch(&mut state, "on", json!({ "event": "agent_end" }))
            .expect("first on succeeds on a bare guest (Free capability)");
        let second = dispatch(&mut state, "on", json!({ "event": "agent_end" }))
            .expect("second on registers independently");
        let first_id = first.get("subscriptionId").and_then(Value::as_u64);
        let second_id = second.get("subscriptionId").and_then(Value::as_u64);
        assert!(first_id.is_some(), "on answers a subscriptionId: {first}");
        assert_ne!(first_id, second_id, "ids are per-registration");
        assert!(state.api.extension().has_handlers("agent_end"));

        // off with an unknown id: silent no-op (upstream indexOf === -1
        // guard, loader.ts:290-291 @ 46c9de402).
        let unknown = second_id.map(|id| id + 1_000).unwrap_or(9_999);
        dispatch(&mut state, "off", json!({ "subscriptionId": unknown }))
            .expect("unknown id is a silent no-op");
        assert!(state.api.extension().has_handlers("agent_end"));

        // off removes exactly its own registration; the last removal drops
        // the event registration entirely.
        dispatch(
            &mut state,
            "off",
            json!({ "subscriptionId": first_id.unwrap() }),
        )
        .expect("off first");
        assert!(state.api.extension().has_handlers("agent_end"));
        dispatch(
            &mut state,
            "off",
            json!({ "subscriptionId": second_id.unwrap() }),
        )
        .expect("off second");
        assert!(
            !state.api.extension().has_handlers("agent_end"),
            "last removal drops the event registration"
        );
    }

    #[test]
    fn on_missing_event_and_off_missing_id_are_invalid_requests() {
        let mut state = host_state(HashSet::new());
        let error = dispatch(&mut state, "on", json!({})).expect_err("missing event");
        assert_eq!(error.0, "invalidRequest");
        let error = dispatch(&mut state, "off", json!({})).expect_err("missing subscriptionId");
        assert_eq!(error.0, "invalidRequest");
        let error = dispatch(
            &mut state,
            "off",
            json!({ "subscriptionId": "not-a-number" }),
        )
        .expect_err("non-numeric subscriptionId");
        assert_eq!(error.0, "invalidRequest");
    }
}

/// #8964 (V15-09): the collected-stream host-call reply shape. The
/// `on_off_tests` host state has no session bound — the setup failure
/// surfaces as ONE error event plus an error result (upstream:
/// "Setup failures produce error events and error results"), not as a
/// host-call error envelope.
#[cfg(test)]
mod model_registry_stream_tests {
    use super::*;
    use crate::api::{ExtensionApi, ExtensionRuntime, LoadedExtension};
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};
    use std::collections::HashSet;

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        // The handle must outlive host_state: the stream host-call blocks
        // on a task spawned onto it. Leaked per test invocation.
        let runtime = Box::leak(Box::new(
            tokio::runtime::Runtime::new().expect("tokio runtime"),
        ));
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v15-09b>", "<inline:v15-09b>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    fn model_json() -> Value {
        json!({
            "id": "test-model",
            "name": "Test",
            "api": "openai-completions",
            "provider": "missing-provider",
            "baseUrl": "https://example.test/v1",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 1000,
            "maxTokens": 100,
        })
    }

    #[test]
    fn stream_methods_require_the_session_capability() {
        // The gate runs in `handle_host_call` (before `dispatch`).
        use CapabilityRequirement::Requires;
        for method in ["ctx.modelRegistry.stream", "ctx.modelRegistry.streamSimple"] {
            assert!(
                matches!(required_capability(method), Requires(Capability::Session)),
                "{method} requires capability session"
            );
        }
        let mut state = host_state(HashSet::new());
        let response = crate::wasm::handle_host_call(
            &mut state,
            br#"{"call":"ctx.modelRegistry.stream","args":{}}"#,
        );
        let parsed: Value = serde_json::from_slice(&response).expect("envelope");
        assert_eq!(parsed["error"]["kind"], "capabilityDenied");
    }

    #[test]
    fn stream_unbound_answers_the_unbound_error_envelope() {
        // No actions bound: the ABI error-kind table answers `unbound`
        // (extension-abi.md §4) — the collected error-event shape fires for
        // a BOUND-but-dead session (SessionHostActions::session() → None,
        // covered by the extension_host_model_registry_test fixture).
        for method in ["ctx.modelRegistry.stream", "ctx.modelRegistry.streamSimple"] {
            let mut state = host_state(HashSet::from([Capability::Session]));
            let error = dispatch(
                &mut state,
                method,
                json!({"model": model_json(), "context": {"messages": []}}),
            )
            .expect_err("unbound answers the error envelope");
            assert_eq!(error.0, "unbound", "{method}");
        }
    }

    #[test]
    fn stream_missing_args_are_invalid_requests() {
        let mut state = host_state(HashSet::from([Capability::Session]));
        let error =
            dispatch(&mut state, "ctx.modelRegistry.stream", json!({})).expect_err("no model");
        assert_eq!(error.0, "invalidRequest");
        let error = dispatch(
            &mut state,
            "ctx.modelRegistry.stream",
            json!({"model": model_json()}),
        )
        .expect_err("no context");
        assert_eq!(error.0, "invalidRequest");
    }
}

/// V16-06 FR-E: `executeTool` dispatch-level behavior — capability gate,
/// caller resolution from the in-flight `toolExecute` stack, and the
/// unbound/absent-caller error kinds. The full nested pipeline is covered by
/// `rpi/tests/tool_orchestration_test.rs`.
#[cfg(test)]
mod execute_tool_tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use serde_json::json;

    use super::{
        CapabilityRequirement, dispatch, pop_current_tool_call, push_current_tool_call,
        required_capability,
    };
    use crate::api::{ExtensionApi, ExtensionRuntime, LoadedExtension};
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};

    fn host_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v16-06>", "<inline:v16-06>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    /// v0.1.6 review P1-2: a tool dispatch into an extension that is
    /// blocked in a synchronous host call (`executeTool`) must fail closed
    /// instead of deadlocking on the blocked guest/plugin thread.
    #[test]
    fn reentrant_tool_dispatch_fails_closed_while_blocked_in_a_host_call() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        dispatch(
            &mut state,
            "registerTool",
            json!({
                "definition": {
                    "name": "echo",
                    "description": "echo",
                    "parameters": {"type": "object"},
                }
            }),
        )
        .expect("registerTool");
        let extension = state.api.extension();
        let tool = extension
            .tools()
            .get("echo")
            .expect("registered tool")
            .definition
            .clone();
        let execute = tool.execute.clone();
        let _guard = extension.host_call_guard().clone().enter();
        let request = crate::types::ToolExecuteRequest {
            tool_call_id: "call-1".to_owned(),
            params: json!({}),
            signal: tokio_util::sync::CancellationToken::new(),
            on_update: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let result = runtime.block_on((execute)(request, state.api.context()));
        let error = result.expect_err("reentrant dispatch must fail closed");
        assert!(error.contains("blocked in a host call"), "{error}");
        drop(_guard);
        // After the host call returns, calls are allowed again.
        let ok_request = crate::types::ToolExecuteRequest {
            tool_call_id: "call-2".to_owned(),
            params: json!({}),
            signal: tokio_util::sync::CancellationToken::new(),
            on_update: None,
        };
        let outcome = runtime.block_on((execute)(ok_request, state.api.context()));
        assert!(
            outcome.is_err(),
            "no guest harness: dispatch fails differently"
        );
        assert!(
            !outcome.unwrap_err().contains("blocked in a host call"),
            "the guard must be released"
        );
    }

    /// v0.1.6 review P2-8: a misspelled exposure must be rejected, not
    /// silently downgraded to `direct`.
    #[test]
    fn register_tool_rejects_an_invalid_exposure() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        let error = dispatch(
            &mut state,
            "registerTool",
            json!({
                "definition": {
                    "name": "typo",
                    "description": "typo",
                    "parameters": {"type": "object"},
                    "exposure": "hiddden",
                }
            }),
        )
        .expect_err("invalid exposure must fail closed");
        assert_eq!(error.0, "invalidRequest");
        assert!(error.1.contains("invalid exposure"), "{error:?}");
    }

    #[test]
    fn execute_tool_is_tools_gated() {
        assert!(matches!(
            required_capability("executeTool"),
            CapabilityRequirement::Requires(Capability::Tools)
        ));
    }

    #[test]
    fn execute_tool_without_a_caller_is_invalid_request() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        let error =
            dispatch(&mut state, "executeTool", json!({"name": "echo"})).expect_err("rejected");
        assert_eq!(error.0, "invalidRequest");
        assert!(error.1.contains("during a tool execution"), "{error:?}");
    }

    #[test]
    fn execute_tool_with_a_caller_but_unbound_actions_reports_unbound() {
        let mut state = host_state(HashSet::from([Capability::Tools]));
        push_current_tool_call("call-1".to_owned());
        let error =
            dispatch(&mut state, "executeTool", json!({"name": "echo"})).expect_err("rejected");
        pop_current_tool_call();
        assert_eq!(error.0, "unbound");
    }

    /// V16-12 FR-A: `registerVirtualModel` queues a registration pre-bind
    /// and its route callback round-trips a `virtualModelRoute` dispatch into
    /// the guest.
    #[test]
    fn register_virtual_model_queues_and_routes_into_the_guest() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new(
                "<inline:vm-route>",
                "<inline:vm-route>",
            )),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = HostState {
            api,
            capabilities: HashSet::from([Capability::Provider]),
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        };
        let guest = std::thread::spawn(move || {
            if let Ok(crate::wasm::GuestCommand::Dispatch {
                respond, message, ..
            }) = rx.recv()
            {
                let message: serde_json::Value =
                    serde_json::from_slice(&message).expect("dispatch json");
                assert_eq!(message["kind"], "virtualModelRoute");
                assert_eq!(message["request"]["reason"], "user");
                respond
                    .send(Ok(json!({
                        "model": { "provider": "faux", "id": "impl-1" },
                        "thinkingLevel": "medium",
                        "state": { "phase": "planning" },
                    })))
                    .expect("respond");
            }
        });
        dispatch(
            &mut state,
            "registerVirtualModel",
            json!({
                "definition": {
                    "provider": "router", "id": "auto", "name": "Auto",
                    "thinkingLevels": ["off"], "contextWindow": 1000, "maxTokens": 1000,
                }
            }),
        )
        .expect("registerVirtualModel");
        let pending = state
            .api
            .runtime()
            .take_pending_virtual_model_registrations();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].definition["provider"], "router");
        let route = pending[0].route.clone();
        let result = runtime
            .block_on(route(json!({
                "reason": "user",
                "model": { "provider": "router", "id": "auto" },
            })))
            .expect("route result");
        assert_eq!(result["model"]["id"], "impl-1");
        assert_eq!(result["state"]["phase"], "planning");
        guest.join().expect("guest thread");
    }

    /// V16-12 §8-1: the route callback fails closed while the same guest is
    /// blocked inside a model host call (a dispatch would deadlock).
    #[test]
    fn route_callback_fails_closed_while_the_guest_is_in_a_model_call() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new(
                "<inline:vm-guard>",
                "<inline:vm-guard>",
            )),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = HostState {
            api,
            capabilities: HashSet::from([Capability::Provider]),
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        };
        dispatch(
            &mut state,
            "registerVirtualModel",
            json!({
                "definition": {
                    "provider": "router", "id": "auto", "name": "Auto",
                    "thinkingLevels": ["off"], "contextWindow": 1000, "maxTokens": 1000,
                }
            }),
        )
        .expect("registerVirtualModel");
        let pending = state
            .api
            .runtime()
            .take_pending_virtual_model_registrations();
        let route = pending[0].route.clone();
        let guard = state.api.extension().route_guard().clone();
        let _scope = guard.enter();
        let error = runtime
            .block_on(route(json!({})))
            .expect_err("guard rejects");
        assert!(
            error.contains("cannot be routed from within"),
            "unexpected error: {error}"
        );
    }

    /// `registerVirtualModel` requires the `provider` capability (checked
    /// before dispatch).
    #[test]
    fn register_virtual_model_requires_provider_capability() {
        let mut state = host_state(HashSet::new());
        let response = crate::wasm::handle_host_call(
            &mut state,
            br#"{"call":"registerVirtualModel","args":{}}"#,
        );
        let parsed: serde_json::Value = serde_json::from_slice(&response).expect("envelope");
        assert_eq!(parsed["error"]["kind"], "capabilityDenied");
    }
}

/// V16-05 (permission mode + usage-provider framework) wire-table tests:
/// the method names, their `session` capability classification, and the
/// unbound error envelope. Behavior over bound actions is covered by the
/// `rpi` integration tests (`tests/permission_mode_test.rs`,
/// `tests/usage_providers_test.rs`).
#[cfg(test)]
mod v16_05_wire_tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::{Capability, CapabilityRequirement, dispatch, required_capability};
    use crate::wasm::{DispatchTarget, HostState, WasmForward};

    /// A bare state with no actions bound (all `HostActions` calls answer
    /// the `unbound` envelope).
    fn unbound_state(capabilities: HashSet<Capability>) -> HostState {
        let runtime = Box::leak(Box::new(
            tokio::runtime::Runtime::new().expect("tokio runtime"),
        ));
        let api = crate::api::ExtensionApi::for_extension(
            std::sync::Arc::new(crate::api::LoadedExtension::new(
                "<inline:v16-05>",
                "<inline:v16-05>",
            )),
            crate::api::ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    /// All seven V16-05 methods are classified as `session` capability
    /// (never `unknownMethod`).
    #[test]
    fn v16_05_methods_require_session_capability() {
        let methods = [
            "getMode",
            "setMode",
            "ctx.usage.listProviders",
            "ctx.usage.fetch",
            "ctx.usage.cached",
            "ctx.usage.fetchDetailed",
            "ctx.usage.register",
        ];
        for method in methods {
            assert!(
                matches!(
                    required_capability(method),
                    CapabilityRequirement::Requires(Capability::Session)
                ),
                "{method} must require the session capability"
            );
        }
    }

    /// With the capability granted but no actions bound, the read/fetch
    /// dispatch arms exist and answer `unbound` (a misspelled method would
    /// answer `unknownMethod`). `ctx.usage.register` is exempt: pre-bind it
    /// queues instead (next test).
    #[test]
    fn v16_05_unbound_answers_the_unbound_envelope() {
        for method in ["getMode", "setMode"] {
            let mut state = unbound_state(HashSet::from([Capability::Session]));
            let value =
                dispatch(&mut state, method, json!({"mode": "plan"})).expect_err("unbound actions");
            assert_eq!(value.0, "unbound", "{method}: {value:?}");
        }
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        let value = dispatch(&mut state, "ctx.usage.listProviders", json!({}))
            .expect_err("unbound actions");
        assert_eq!(value.0, "unbound");
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        let value = dispatch(
            &mut state,
            "ctx.usage.fetch",
            json!({"provider": "p", "force": true}),
        )
        .expect_err("unbound actions");
        assert_eq!(value.0, "unbound");
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        let value = dispatch(&mut state, "ctx.usage.cached", json!({"provider": "p"}))
            .expect_err("unbound actions");
        assert_eq!(value.0, "unbound");
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        let value = dispatch(
            &mut state,
            "ctx.usage.fetchDetailed",
            json!({"provider": "p", "force": true}),
        )
        .expect_err("unbound actions");
        assert_eq!(value.0, "unbound");
    }

    /// Pre-bind `ctx.usage.register` queues in the runtime (the flush is
    /// covered by the `rpi` integration test).
    #[test]
    fn usage_register_queues_pre_bind() {
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        dispatch(
            &mut state,
            "ctx.usage.register",
            json!({"provider": "p", "scriptPath": "/tmp/p.py"}),
        )
        .expect("queued registration");
        let pending = state.api.runtime().take_pending_usage_registrations();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].provider, "p");
        assert_eq!(pending[0].script_path, "/tmp/p.py");
    }

    /// Missing provider / scriptPath are rejected before the queue.
    #[test]
    fn usage_register_validates_arguments() {
        let mut state = unbound_state(HashSet::from([Capability::Session]));
        let value = dispatch(
            &mut state,
            "ctx.usage.register",
            json!({"provider": "", "scriptPath": "/tmp/p.py"}),
        )
        .expect_err("empty provider");
        assert_eq!(value.0, "invalidRequest");
        let value =
            dispatch(&mut state, "ctx.usage.fetch", json!({})).expect_err("missing provider");
        assert_eq!(value.0, "invalidRequest");
        let value =
            dispatch(&mut state, "ctx.usage.cached", json!({})).expect_err("missing provider");
        assert_eq!(value.0, "invalidRequest");
        let value = dispatch(&mut state, "ctx.usage.fetchDetailed", json!({}))
            .expect_err("missing provider");
        assert_eq!(value.0, "invalidRequest");
    }
}

/// V16-14: `setToolExposures` / `clearToolExposures` dispatch-level behavior —
/// argument validation runs before the action surface, the method names route
/// to the action layer (`unbound` instead of `unknownMethod`), and a bound
/// action set receives the parsed pairs and answers the `updated`/`cleared`
/// envelopes.
#[cfg(test)]
mod tool_exposure_tests {
    use super::*;
    use crate::api::{
        ExecOptions, ExecResult, ExtensionApi, ExtensionRuntime, HostActions, LoadedExtension,
    };
    use crate::error::ExtError;
    use crate::wasm::{Capability, DispatchTarget, HostState, WasmForward};
    use std::collections::HashSet;

    /// Records the exposure calls. Every other action is unused by these
    /// tests (`unimplemented!()` keeps the mock minimal).
    #[derive(Default)]
    struct ExposureRecorder {
        exposures: std::sync::Mutex<Vec<(String, ext::ToolExposure)>>,
        cleared: std::sync::Mutex<Vec<String>>,
        usage_records: std::sync::Mutex<Vec<crate::types::UsageRecord>>,
    }

    #[async_trait::async_trait]
    impl HostActions for ExposureRecorder {
        fn set_tool_exposures(&self, exposures: Vec<(String, ext::ToolExposure)>) -> Vec<String> {
            let applied: Vec<String> = exposures.iter().map(|(name, _)| name.clone()).collect();
            self.exposures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(exposures);
            applied
        }

        fn clear_tool_exposures(&self, names: Vec<String>) -> Vec<String> {
            self.cleared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(names.clone());
            names
        }
        fn append_usage(
            &self,
            record: crate::types::UsageRecord,
        ) -> Result<(), crate::error::ExtError> {
            self.usage_records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(record);
            Ok(())
        }
        fn send_message(&self, _message: Value, _options: Option<SendMessageOptions>) {
            unimplemented!()
        }
        fn send_user_message(&self, _content: Value, _options: Option<SendUserMessageOptions>) {
            unimplemented!()
        }
        fn append_entry(&self, _custom_type: &str, _data: Option<Value>) {
            unimplemented!()
        }
        fn set_session_name(&self, _name: &str) {
            unimplemented!()
        }
        fn get_session_name(&self) -> Option<String> {
            unimplemented!()
        }
        fn set_label(&self, _entry_id: &str, _label: Option<&str>) {
            unimplemented!()
        }
        async fn exec(
            &self,
            _command: &str,
            _args: &[String],
            _options: Option<ExecOptions>,
        ) -> Result<ExecResult, ExtError> {
            unimplemented!()
        }
        fn get_active_tools(&self) -> Vec<String> {
            unimplemented!()
        }
        fn get_all_tools(&self) -> Vec<Value> {
            unimplemented!()
        }
        fn set_active_tools(&self, _tool_names: Vec<String>) {
            unimplemented!()
        }
        fn refresh_tools(&self) {
            unimplemented!()
        }
        fn get_commands(&self) -> Vec<Value> {
            unimplemented!()
        }
        async fn set_model(&self, _model: Value) -> bool {
            unimplemented!()
        }
        fn get_thinking_level(&self) -> String {
            unimplemented!()
        }
        fn set_thinking_level(&self, _level: &str) {
            unimplemented!()
        }
        async fn register_provider(&self, _name: &str, _config: Value) -> Result<(), String> {
            unimplemented!()
        }
        async fn register_native_provider(
            &self,
            _provider: Arc<dyn rpi_ai::models::Provider>,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn unregister_provider(&self, _name: &str) {
            unimplemented!()
        }
        async fn register_virtual_model(
            &self,
            _definition: Value,
            _route: crate::types::VirtualModelRouteFn,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn unregister_virtual_model(&self, _provider: &str, _id: &str) {
            unimplemented!()
        }
        async fn model_registry_complete(
            &self,
            _model: Value,
            _context: Value,
            _options: Option<Value>,
        ) -> Option<Value> {
            unimplemented!()
        }
        fn model_registry_find(&self, _provider: &str, _model_id: &str) -> Option<Value> {
            unimplemented!()
        }
        fn model_registry_find_of_type(
            &self,
            _model_type: &str,
            _provider: &str,
            _model_id: &str,
        ) -> Option<Value> {
            unimplemented!()
        }
        async fn model_registry_classify(
            &self,
            _model: Value,
            _context: Value,
            _options: Option<Value>,
        ) -> Option<Value> {
            unimplemented!()
        }
        fn model_registry_stream(
            &self,
            _model: rpi_ai::types::Model,
            _context: rpi_ai::types::Context,
            _options: Option<rpi_ai::models::ModelsStreamOptions>,
        ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
            unimplemented!()
        }
        fn model_registry_stream_simple(
            &self,
            _model: rpi_ai::types::Model,
            _context: rpi_ai::types::Context,
            _options: Option<rpi_ai::models::ModelsSimpleStreamOptions>,
        ) -> rpi_ai::utils::event_stream::AssistantMessageEventStream {
            unimplemented!()
        }
        fn model_registry_has_configured_auth(&self, _provider_id: &str) -> bool {
            unimplemented!()
        }
        async fn get_api_key_and_headers(&self, _model: Value) -> Value {
            unimplemented!()
        }
        async fn set_runtime_api_key(
            &self,
            _provider_id: &str,
            _api_key: &str,
            _options: Option<crate::types::AuthOperationOptions>,
        ) -> Result<(), String> {
            unimplemented!()
        }
        async fn remove_runtime_api_key(&self, _provider_id: &str) -> Result<(), String> {
            unimplemented!()
        }
    }

    fn host_state(capabilities: HashSet<Capability>, actions: Arc<dyn HostActions>) -> HostState {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v16-14>", "<inline:v16-14>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        api.runtime().bind_actions(actions);
        let (tx, _rx) = std::sync::mpsc::channel();
        HostState {
            api,
            capabilities,
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        }
    }

    #[test]
    fn set_tool_exposures_validates_before_the_action_layer() {
        let actions = Arc::new(ExposureRecorder::default());
        let mut state = host_state(HashSet::from([Capability::Tools]), actions.clone());

        let error = dispatch(&mut state, "setToolExposures", json!({})).expect_err("missing");
        assert_eq!(error.0, "invalidRequest");
        let error = dispatch(
            &mut state,
            "setToolExposures",
            json!({"exposures": {"read": "bogus"}}),
        )
        .expect_err("invalid exposure");
        assert_eq!(error.0, "invalidRequest");
        assert!(error.1.contains("read"), "{error:?}");
        // Nothing reached the action layer.
        assert!(
            actions
                .exposures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
    }

    #[test]
    fn set_and_clear_tool_exposures_round_trip_through_a_bound_action_set() {
        let actions = Arc::new(ExposureRecorder::default());
        let mut state = host_state(HashSet::from([Capability::Tools]), actions.clone());

        let result = dispatch(
            &mut state,
            "setToolExposures",
            json!({"exposures": {"read": "hidden", "scripted": "codemode-deferred"}}),
        )
        .expect("set ok");
        assert_eq!(result, json!({"updated": ["read", "scripted"]}));
        assert_eq!(
            *actions.exposures.lock().unwrap_or_else(|e| e.into_inner()),
            vec![
                ("read".to_owned(), ext::ToolExposure::Hidden),
                ("scripted".to_owned(), ext::ToolExposure::Codemode),
            ]
        );

        let result = dispatch(&mut state, "clearToolExposures", json!({"names": ["read"]}))
            .expect("clear ok");
        assert_eq!(result, json!({"cleared": ["read"]}));
        assert_eq!(
            *actions.cleared.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["read".to_owned()]
        );
    }

    #[test]
    fn clear_tool_exposures_validates_before_the_action_layer() {
        let actions = Arc::new(ExposureRecorder::default());
        let mut state = host_state(HashSet::from([Capability::Tools]), actions.clone());

        let error = dispatch(&mut state, "clearToolExposures", json!({})).expect_err("missing");
        assert_eq!(error.0, "invalidRequest");
        let error = dispatch(&mut state, "clearToolExposures", json!({"names": "read"}))
            .expect_err("shape");
        assert_eq!(error.0, "invalidRequest");
        assert!(
            actions
                .cleared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
    }

    #[test]
    fn append_usage_requires_the_session_capability() {
        use CapabilityRequirement::Requires;
        assert!(
            matches!(
                required_capability("appendUsage"),
                Requires(Capability::Session)
            ),
            "appendUsage is session surface"
        );
        let actions = Arc::new(ExposureRecorder::default());
        let mut state = host_state(HashSet::new(), actions.clone());
        let response = crate::wasm::handle_host_call(
            &mut state,
            br#"{"call":"appendUsage","args":{"kind":"subagent","provider":"acme","model":"m1","usage":{"input":1}}}"#,
        );
        let parsed: Value = serde_json::from_slice(&response).expect("envelope");
        assert_eq!(parsed["error"]["kind"], "capabilityDenied");
        assert!(
            actions
                .usage_records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "denied calls never reach the action layer"
        );
    }

    #[test]
    fn append_usage_validates_the_record_and_forwards_it() {
        let actions = Arc::new(ExposureRecorder::default());
        let mut state = host_state(HashSet::from([Capability::Session]), actions.clone());

        let error = dispatch(&mut state, "appendUsage", json!({"kind": "subagent"}))
            .expect_err("missing fields");
        assert_eq!(error.0, "invalidRequest");
        assert!(
            actions
                .usage_records
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );

        let result = dispatch(
            &mut state,
            "appendUsage",
            json!({
                "kind": "subagent",
                "provider": "acme",
                "model": "m1",
                "usage": {"input": 1},
                "note": "n"
            }),
        )
        .expect("valid record");
        assert_eq!(result, Value::Null);
        let records = actions
            .usage_records
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "subagent");
        assert_eq!(records[0].note.as_deref(), Some("n"));
    }

    #[test]
    fn valid_calls_on_unbound_actions_report_unbound() {
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let api = ExtensionApi::for_extension(
            Arc::new(LoadedExtension::new("<inline:v16-14>", "<inline:v16-14>")),
            ExtensionRuntime::new(),
            "/test-cwd",
        );
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut state = HostState {
            api,
            capabilities: HashSet::from([Capability::Tools]),
            async_handle: runtime.handle().clone(),
            forward: DispatchTarget::Wasm(WasmForward { tx }),
            in_command: std::cell::Cell::new(false),
            tool_updates: Default::default(),
            tool_aborts: Default::default(),
            subscriptions: Default::default(),
            memory_limiter: crate::wasm::MemoryLimiter,
        };
        for (method, args) in [
            ("setToolExposures", json!({"exposures": {"read": "hidden"}})),
            ("clearToolExposures", json!({"names": ["read"]})),
        ] {
            let error = dispatch(&mut state, method, args).expect_err("unbound");
            assert_eq!(error.0, "unbound", "{method}");
        }
    }
}
