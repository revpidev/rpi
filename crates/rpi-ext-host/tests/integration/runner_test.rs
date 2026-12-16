//! Tests for `ExtensionRunnerCore` — conflict rules and emit dispatch
//! semantics, anchored to `external/pi/packages/coding-agent/src/core/
//! extensions/runner.ts` @ 2efa728 (line numbers per assertion).

use std::sync::{Arc, Mutex};

use rpi_ext_host::api::{EventHandler, ExtensionApi};
use rpi_ext_host::host::NativeExtensionHost;
use rpi_ext_host::loader::{ExtensionFactory, InlineExtension};
use rpi_ext_host::types::{
    self as ext, EVENT_BEFORE_PROVIDER_HEADERS, EVENT_BEFORE_PROVIDER_REQUEST,
    EVENT_SESSION_BEFORE_SWITCH, EVENT_SESSION_START, ExtensionError, ToolDefinition,
};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A sync JSON handler wrapped into the async [`EventHandler`] shape.
fn json_handler(
    f: impl Fn(Value) -> Result<Value, String> + Send + Sync + 'static,
) -> EventHandler {
    Arc::new(move |payload, _ctx| {
        let result = f(payload);
        Box::pin(async move { result })
    })
}

/// An inline extension whose factory runs `register` against the API.
fn inline_ext(
    name: &str,
    register: impl Fn(&ExtensionApi) + Send + Sync + 'static,
) -> InlineExtension {
    let factory: ExtensionFactory = Arc::new(move |api| {
        register(&api);
        Box::pin(async { Ok(()) })
    });
    InlineExtension::Named {
        name: name.to_owned(),
        factory,
        hidden: false,
        replaceable: false,
        builtin: false,
    }
}

async fn host_with(extensions: Vec<InlineExtension>) -> NativeExtensionHost {
    let host = NativeExtensionHost::new("/test-cwd");
    let errors = host.load_inline(&extensions).await;
    assert!(errors.is_empty(), "unexpected load errors: {errors:?}");
    host
}

fn minimal_tool(name: &str, label: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        label: label.to_owned(),
        description: format!("{name} description"),
        prompt_snippet: None,
        prompt_guidelines: None,
        parameters: json!({"type": "object"}),
        constrained_sampling: None,
        render_shell: None,
        prepare_arguments: None,
        execution_mode: None,
        execute: Arc::new(|_req, _ctx| {
            Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
        }),
        render_call: None,
        render_result: None,

        exposure: Default::default(),
        namespace: None,
        annotations: None,
        output_schema: None,
        default_active: None,
        prepare_loadout: None,
        reaches_tools: None,
    }
}

fn noop_command_handler() -> ext::CommandHandlerFn {
    Arc::new(|_args, _ctx| Box::pin(async { Ok(()) }))
}

fn noop_shortcut_handler() -> ext::ShortcutHandlerFn {
    Arc::new(|_ctx| Box::pin(async { Ok(()) }))
}

fn collect_errors(host: &NativeExtensionHost) -> Arc<Mutex<Vec<ExtensionError>>> {
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    // Dropping the unsubscribe closure does NOT unsubscribe (it must be
    // called), so the listener stays active for the test's duration.
    let _unsub = host.on_error(Arc::new(move |error| {
        sink.lock().unwrap_or_else(|e| e.into_inner()).push(error);
    }));
    errors
}

// ---------------------------------------------------------------------------
// Tool conflict rules (runner.ts:446-468)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_resolves_tool_conflicts_first_registration_wins() {
    // runner.ts:447-457 — across extensions the first registration wins.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_tool(minimal_tool("dup", "from-a")).unwrap();
            api.register_tool(minimal_tool("only-a", "a")).unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_tool(minimal_tool("dup", "from-b")).unwrap();
            api.register_tool(minimal_tool("only-b", "b")).unwrap();
        }),
    ])
    .await;

    let tools = host.get_all_registered_tools();
    let names: Vec<&str> = tools.iter().map(|t| t.definition.name.as_str()).collect();
    assert_eq!(names, ["dup", "only-a", "only-b"]);
    let dup = &tools[0];
    assert_eq!(dup.definition.label, "from-a");
    assert_eq!(dup.source_info.path, "<inline:ext-a>");

    // getToolDefinition follows the same first-wins rule (runner.ts:460-468).
    assert_eq!(host.get_tool_definition("dup").unwrap().label, "from-a");
}

#[tokio::test]
async fn runner_tool_reregister_within_same_extension_overwrites_in_place() {
    // JS `Map.set` keeps the original insertion position
    // (loader.ts:245-252).
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.register_tool(minimal_tool("one", "v1")).unwrap();
        api.register_tool(minimal_tool("two", "t")).unwrap();
        api.register_tool(minimal_tool("one", "v2")).unwrap();
    })])
    .await;

    let tools = host.get_all_registered_tools();
    let summary: Vec<(&str, &str)> = tools
        .iter()
        .map(|t| (t.definition.name.as_str(), t.definition.label.as_str()))
        .collect();
    assert_eq!(summary, [("one", "v2"), ("two", "t")]);
}

#[tokio::test]
async fn runner_reports_tool_and_flag_conflicts_as_diagnostics() {
    // resource-loader.ts:1003-1038 — conflicts are diagnostics; every
    // extension stays loaded.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_tool(minimal_tool("dup", "a")).unwrap();
            api.register_flag("verbose", None, ext::FlagType::Boolean, None)
                .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_tool(minimal_tool("dup", "b")).unwrap();
            api.register_flag("verbose", None, ext::FlagType::Boolean, None)
                .unwrap();
        }),
    ])
    .await;

    let diagnostics = host.detect_extension_conflicts();
    let messages: Vec<(&str, &str)> = diagnostics
        .iter()
        .map(|d| (d.message.as_str(), d.path.as_deref().unwrap_or("")))
        .collect();
    assert_eq!(
        messages,
        [
            (
                "Tool \"dup\" conflicts with <inline:ext-a>",
                "<inline:ext-b>"
            ),
            (
                "Flag \"--verbose\" conflicts with <inline:ext-a>",
                "<inline:ext-b>"
            ),
        ]
    );
    // Both extensions remain registered.
    assert_eq!(
        host.get_extension_paths(),
        ["<inline:ext-a>", "<inline:ext-b>"]
    );
}

// ---------------------------------------------------------------------------
// Flag rules (runner.ts:470-488, loader.ts:274-283)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_resolves_flag_conflicts_first_registration_wins() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_flag(
                "output",
                Some("a".to_owned()),
                ext::FlagType::String,
                Some(ext::FlagValue::String("a-default".to_owned())),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_flag(
                "output",
                Some("b".to_owned()),
                ext::FlagType::String,
                Some(ext::FlagValue::String("b-default".to_owned())),
            )
            .unwrap();
        }),
    ])
    .await;

    let flags = host.get_flags();
    let flag = flags.get("output").unwrap();
    assert_eq!(flag.description.as_deref(), Some("a"));
    assert_eq!(flag.extension_path, "<inline:ext-a>");
    // The first registration's default seeds the flag values
    // (loader.ts:280-282 — first writer wins).
    assert_eq!(
        host.runtime().get_flag_value("output"),
        Some(ext::FlagValue::String("a-default".to_owned()))
    );
}

// ---------------------------------------------------------------------------
// Command conflict rules (runner.ts:595-629)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_resolves_command_conflicts_with_numeric_suffix() {
    // runner.ts:609-628 — all commands are kept; names registered more than
    // once get `:N` suffixes; a clashing literal name bumps the suffix.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_command("dup", None, noop_command_handler())
                .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_command("dup", None, noop_command_handler())
                .unwrap();
            api.register_command("dup:2", None, noop_command_handler())
                .unwrap();
            api.register_command("solo", None, noop_command_handler())
                .unwrap();
        }),
    ])
    .await;

    let resolved = host.get_registered_commands();
    let invocations: Vec<&str> = resolved
        .iter()
        .map(|c| c.invocation_name.as_str())
        .collect();
    // "dup" x2 → dup:1, dup:2; the literal "dup:2" command collides with
    // the taken suffix and bumps by re-suffixing its own name
    // (`${name}:${suffix}`, runner.ts:615-621); unique names keep theirs.
    assert_eq!(invocations, ["dup:1", "dup:2", "dup:2:2", "solo"]);

    assert_eq!(
        host.get_command("dup:2").unwrap().source_info.path,
        "<inline:ext-b>"
    );
    assert!(host.get_command("missing").is_none());
}

// ---------------------------------------------------------------------------
// Shortcut rules (runner.ts:67-111, 490-537)
// ---------------------------------------------------------------------------

fn test_keybindings() -> Vec<(String, Vec<String>)> {
    vec![
        ("app.interrupt".to_owned(), vec!["ctrl+c".to_owned()]),
        // Not in RESERVED_KEYBINDINGS_FOR_EXTENSION_CONFLICTS.
        ("app.session.new".to_owned(), vec!["ctrl+n".to_owned()]),
    ]
}

#[tokio::test]
async fn runner_shortcut_reserved_builtin_key_skips_extension() {
    // runner.ts:507-513 — reserved keys skip the extension shortcut with a
    // diagnostic.
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.register_shortcut("Ctrl+C", None, noop_shortcut_handler())
            .unwrap();
        api.register_shortcut("ctrl+x", None, noop_shortcut_handler())
            .unwrap();
    })])
    .await;

    let shortcuts = host.get_shortcuts(&test_keybindings());
    assert!(shortcuts.get("ctrl+c").is_none());
    assert!(shortcuts.get("ctrl+x").is_some());

    let diagnostics = host.get_shortcut_diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Extension shortcut 'ctrl+c' from <inline:ext-a> conflicts with built-in shortcut. Skipping."
    );
}

#[tokio::test]
async fn runner_shortcut_non_reserved_builtin_conflict_extension_wins() {
    // runner.ts:515-520 — non-reserved built-in conflict: diagnostic, the
    // extension shortcut wins.
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.register_shortcut("ctrl+n", None, noop_shortcut_handler())
            .unwrap();
    })])
    .await;

    let shortcuts = host.get_shortcuts(&test_keybindings());
    assert_eq!(
        shortcuts.get("ctrl+n").unwrap().extension_path,
        "<inline:ext-a>"
    );
    let diagnostics = host.get_shortcut_diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Extension shortcut conflict: 'ctrl+n' is built-in shortcut for app.session.new and <inline:ext-a>. Using <inline:ext-a>."
    );
}

#[tokio::test]
async fn runner_shortcut_conflicts_last_wins_with_diagnostic() {
    // runner.ts:522-530 — extension-vs-extension conflict: last wins.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_shortcut("ctrl+x", None, noop_shortcut_handler())
                .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_shortcut("ctrl+x", None, noop_shortcut_handler())
                .unwrap();
        }),
    ])
    .await;

    let shortcuts = host.get_shortcuts(&test_keybindings());
    assert_eq!(
        shortcuts.get("ctrl+x").unwrap().extension_path,
        "<inline:ext-b>"
    );
    let diagnostics = host.get_shortcut_diagnostics();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].message,
        "Extension shortcut conflict: 'ctrl+x' registered by both <inline:ext-a> and <inline:ext-b>. Using <inline:ext-b>."
    );
}

// ---------------------------------------------------------------------------
// Renderer rules (runner.ts:575-593)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_renderer_first_registration_wins_silently() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_message_renderer(
                "card",
                Arc::new(|_msg, _opts| Ok(Some(json!({"type": "text", "props": {"text": "a"}})))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_message_renderer(
                "card",
                Arc::new(|_msg, _opts| Ok(Some(json!({"type": "text", "props": {"text": "b"}})))),
            )
            .unwrap();
        }),
    ])
    .await;

    let renderer = host.get_message_renderer("card").unwrap();
    let tree = renderer(
        json!({}),
        ext::MessageRenderOptions {
            expanded: false,
            output_pad: 0,
            keybinding_hints: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(tree["props"]["text"], "a");
    // Silent: no diagnostics channel for renderer conflicts.
    assert!(host.get_command_diagnostics().is_empty());
    assert!(host.get_shortcut_diagnostics().is_empty());
    assert!(host.get_message_renderer("other").is_none());
}

/// Entry renderer: same first-registration-wins-silently rule as
/// `registerMessageRenderer` (runner.ts:628-629 handles both maps).
#[tokio::test]
async fn runner_entry_renderer_first_registration_wins_silently() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_entry_renderer(
                "card",
                Arc::new(|_entry, _opts| Ok(Some(json!({"type": "text", "props": {"text": "a"}})))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_entry_renderer(
                "card",
                Arc::new(|_entry, _opts| Ok(Some(json!({"type": "text", "props": {"text": "b"}})))),
            )
            .unwrap();
        }),
    ])
    .await;

    let renderer = host.get_entry_renderer("card").unwrap();
    let tree = renderer(
        json!({}),
        ext::EntryRenderOptions {
            expanded: false,
            keybinding_hints: Default::default(),
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(tree["props"]["text"], "a");
    assert!(host.get_command_diagnostics().is_empty());
    assert!(host.get_entry_renderer("other").is_none());
}

// ---------------------------------------------------------------------------
// Tool renderer resolvers (runner.ts:790-796 @ b4afdddf, #10285)
// ---------------------------------------------------------------------------

fn caller_text(text: &str) -> ext::RenderCallFn {
    let text = text.to_owned();
    Arc::new(move |_ctx| Ok(json!({"type": "text", "props": {"text": text}})))
}

fn render_context() -> ext::ToolRenderContext {
    ext::ToolRenderContext {
        args: json!({}),
        tool_call_id: "call-1".to_owned(),
        cwd: "/test-cwd".to_owned(),
        execution_started: true,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        is_error: false,
        duration_ms: None,
        output_pad: 1,
        terminal_width: None,
        keybinding_hints: Default::default(),
    }
}

/// Port of `extensions-runner.test.ts` "resolves tool renderers in extension
/// load order, each able to defer to the next" (:894-913 @ b4afdddf).
#[tokio::test]
async fn runner_resolves_tool_renderers_in_load_order() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.register_tool_renderer(Arc::new(
                |tool_name: &str, next: &dyn Fn() -> Option<ext::ToolRenderers>| {
                    if tool_name == "a" {
                        return Some(ext::ToolRenderers {
                            render_call: Some(caller_text("from-a")),
                            ..Default::default()
                        });
                    }
                    next()
                },
            ))
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.register_tool_renderer(Arc::new(
                |_tool_name: &str, next: &dyn Fn() -> Option<ext::ToolRenderers>| {
                    next().or(Some(ext::ToolRenderers {
                        render_shell: Some("self".to_owned()),
                        ..Default::default()
                    }))
                },
            ))
            .unwrap();
        }),
    ])
    .await;

    let base_none = || None;
    let a = host.resolve_tool_renderers("a", &base_none).expect("a");
    assert!(a.render_call.is_some());
    assert!(a.render_shell.is_none());

    // `next() ?? { renderShell: "self" }`: the second resolver's fallback
    // wins when nothing before it (or the base) matched.
    let b = host.resolve_tool_renderers("b", &base_none).expect("b");
    assert_eq!(b.render_shell.as_deref(), Some("self"));
    assert!(b.render_call.is_none());

    // `next()` may return the base unchanged (registered-tool renderers).
    let base = || {
        Some(ext::ToolRenderers {
            render_call: Some(caller_text("base")),
            ..Default::default()
        })
    };
    let with_base = host.resolve_tool_renderers("b", &base).expect("b");
    assert!(with_base.render_call.is_some());
    assert!(with_base.render_shell.is_none());

    assert!(host.has_tool_renderer_resolvers());
    // No resolvers and no base → None (v0.1.6 behavior).
    let empty_host = NativeExtensionHost::new("/test-cwd");
    assert!(!empty_host.has_tool_renderer_resolvers());
    assert!(empty_host.resolve_tool_renderers("x", &base_none).is_none());
}

/// #10285: the resolver matches unregistered tool names (a resumed session
/// renders MCP tool calls before their server connected).
#[tokio::test]
async fn runner_tool_renderer_resolver_matches_unregistered_tools() {
    let host = host_with(vec![inline_ext("mcp-ish", |api| {
        api.register_tool_renderer(Arc::new(
            |tool_name: &str, next: &dyn Fn() -> Option<ext::ToolRenderers>| {
                if let Some(renderers) = next() {
                    return Some(renderers);
                }
                let rest = tool_name.strip_prefix("mcp__")?;
                let (server, tool) = rest.split_once("__")?;
                if server.is_empty() || tool.is_empty() {
                    return None;
                }
                Some(ext::ToolRenderers {
                    render_call: Some(caller_text(&format!("{server}/{tool}"))),
                    ..Default::default()
                })
            },
        ))
        .unwrap();
    })])
    .await;

    let base_none = || None;
    let matched = host
        .resolve_tool_renderers("mcp__my_docs__search", &base_none)
        .expect("resolver matches the unregistered tool name");
    let component =
        (matched.render_call.expect("renderCall"))(render_context()).expect("component");
    assert_eq!(component["props"]["text"], json!("my_docs/search"));

    // A registered tool's own renderers win over the fallback (`next()`
    // first, exactly like `next() ?? createMcpToolRenderers(...)`).
    let registered = host
        .resolve_tool_renderers("read", &|| {
            Some(ext::ToolRenderers {
                render_call: Some(caller_text("registered")),
                ..Default::default()
            })
        })
        .expect("registered");
    let component =
        (registered.render_call.expect("renderCall"))(render_context()).expect("component");
    assert_eq!(component["props"]["text"], json!("registered"));

    // Malformed `mcp__` names fall through.
    assert!(host.resolve_tool_renderers("mcp__", &base_none).is_none());
    assert!(
        host.resolve_tool_renderers("mcp__server__", &base_none)
            .is_none()
    );
    assert!(
        host.resolve_tool_renderers("mcp__x__y", &base_none)
            .is_some()
    );
}

/// `ToolRenderContext` additive fields (types.ts:494-498 @ b4afdddf):
/// camelCase, `durationMs` omitted when absent, `outputPad` defaulted.
#[test]
fn tool_render_context_duration_and_output_pad_wire_shape() {
    let with_fields = ext::ToolRenderContext {
        args: json!({}),
        tool_call_id: "call-1".to_owned(),
        cwd: "/w".to_owned(),
        execution_started: true,
        args_complete: true,
        is_partial: false,
        expanded: false,
        show_images: false,
        is_error: false,
        duration_ms: Some(1_500),
        output_pad: 2,
        terminal_width: Some(120),
        keybinding_hints: Default::default(),
    };
    let value = serde_json::to_value(&with_fields).expect("serialize");
    assert_eq!(value["durationMs"], json!(1500));
    assert_eq!(value["outputPad"], json!(2));
    let without_duration = ext::ToolRenderContext {
        duration_ms: None,
        ..with_fields.clone()
    };
    let value = serde_json::to_value(&without_duration).expect("serialize");
    assert!(value.get("durationMs").is_none(), "absent, not null");
    // Pre-V17 carriers omit both keys on the wire; deserialization defaults
    // them (`durationMs` absent, `outputPad: 0`).
    let legacy: ext::ToolRenderContext = serde_json::from_value(json!({
        "args": {},
        "toolCallId": "call-1",
        "cwd": "/w",
        "executionStarted": true,
        "argsComplete": true,
        "isPartial": false,
        "expanded": false,
        "showImages": false,
        "isError": false,
    }))
    .expect("legacy payload");
    assert_eq!(legacy.duration_ms, None);
    assert_eq!(legacy.output_pad, 0);
}

/// Markdown transformers (runner.ts:589-591 @ 4181f66): one per extension,
/// flattened in load order; extensions without one contribute nothing.
#[tokio::test]
async fn runner_markdown_transformers_chain_in_load_order() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let calls_a = Arc::clone(&calls);
    let calls_b = Arc::clone(&calls);

    let host = host_with(vec![
        inline_ext("ext-a", move |api| {
            let calls = Arc::clone(&calls_a);
            api.register_markdown_transformer(Arc::new(move |md, ctx| {
                calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(format!(
                        "a:{}:{}:{}",
                        ctx.message_type, ctx.is_streaming, ctx.available_width
                    ));
                format!("A({md})")
            }))
            .unwrap();
        }),
        // No transformer registered — contributes nothing to the chain.
        inline_ext("ext-none", |_api| {}),
        inline_ext("ext-b", move |api| {
            let calls = Arc::clone(&calls_b);
            api.register_markdown_transformer(Arc::new(move |md, ctx| {
                calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(format!(
                        "b:{}:{}:{}",
                        ctx.message_type, ctx.is_streaming, ctx.available_width
                    ));
                format!("B({md})")
            }))
            .unwrap();
        }),
    ])
    .await;

    let transformers = host.get_markdown_transformers();
    assert_eq!(transformers.len(), 2, "unregistered extension skipped");

    // Chain in load order, sharing the same context (markdown-transform.ts).
    let context = ext::MarkdownTransformContext {
        message_type: "assistant".to_owned(),
        is_streaming: true,
        available_width: 76,
        ..Default::default()
    };
    let step_a = transformers[0]("hello".to_owned(), context.clone());
    let step_b = transformers[1](step_a, context.clone());
    assert_eq!(step_b, "B(A(hello))");
    assert_eq!(
        *calls.lock().unwrap_or_else(|e| e.into_inner()),
        ["a:assistant:true:76", "b:assistant:true:76"]
    );
}

#[tokio::test]
async fn runner_markdown_transformers_filter_new_surfaces() {
    let host = host_with(vec![
        inline_ext("ext-default", |api| {
            api.register_markdown_transformer(Arc::new(|md, _| format!("default({md})")))
                .unwrap();
        }),
        inline_ext("ext-changelog", |api| {
            api.register_markdown_transformer_with_options(
                Arc::new(|md, _| format!("changelog({md})")),
                ext::MarkdownTransformerOptions {
                    message_types: Some(vec![ext::MarkdownMessageType::Changelog]),
                },
            )
            .unwrap();
        }),
    ])
    .await;
    let transformers = host.get_markdown_transformers();
    let apply = |message_type: &str| {
        transformers
            .iter()
            .fold("body".to_owned(), |markdown, transform| {
                transform(
                    markdown,
                    ext::MarkdownTransformContext {
                        message_type: message_type.to_owned(),
                        ..Default::default()
                    },
                )
            })
    };
    assert_eq!(apply("assistant"), "default(body)");
    assert_eq!(apply("changelog"), "changelog(body)");
    assert_eq!(apply("summary"), "body");
}

// ---------------------------------------------------------------------------
// Generic emit (runner.ts:788-820)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_emit_dispatches_serially_in_load_then_registration_order() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let make = |name: &'static str, log: Arc<Mutex<Vec<&'static str>>>| {
        inline_ext(name, move |api| {
            for suffix in ["1", "2"] {
                let entry: &'static str = match (name, suffix) {
                    ("ext-a", "1") => "a1",
                    ("ext-a", _) => "a2",
                    ("ext-b", "1") => "b1",
                    _ => "b2",
                };
                let log = log.clone();
                api.on(
                    EVENT_SESSION_START,
                    json_handler(move |_| {
                        log.lock().unwrap_or_else(|e| e.into_inner()).push(entry);
                        Ok(Value::Null)
                    }),
                )
                .unwrap();
            }
        })
    };
    let host = host_with(vec![make("ext-a", log.clone()), make("ext-b", log.clone())]).await;

    assert!(host.has_handlers(EVENT_SESSION_START));
    assert!(!host.has_handlers(ext::EVENT_AGENT_START));
    host.emit(EVENT_SESSION_START, json!({"type": EVENT_SESSION_START}))
        .await;
    assert_eq!(
        log.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["a1", "a2", "b1", "b2"]
    );
}

/// v0.1.6 review follow-up (P1-2): an awaited event dispatch into an
/// extension blocked in a synchronous host call (`executeTool`) is
/// skipped: the extension's thread cannot answer, and a nested-call event
/// emitted to the caller must not deadlock. Other extensions still run,
/// and delivery resumes once the host call returns.
#[tokio::test]
async fn emit_skips_an_extension_blocked_in_a_host_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let blocked_hits = Arc::new(AtomicUsize::new(0));
    let other_hits = Arc::new(AtomicUsize::new(0));
    let guard_slot: Arc<Mutex<Option<Arc<rpi_ext_host::api::RouteGuard>>>> =
        Arc::new(Mutex::new(None));
    let blocked_hits_for_ext = blocked_hits.clone();
    let guard_slot_for_ext = guard_slot.clone();
    let blocked = inline_ext("blocked", move |api| {
        *guard_slot_for_ext
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(api.extension().host_call_guard().clone());
        let hits = blocked_hits_for_ext.clone();
        api.on(
            EVENT_SESSION_START,
            json_handler(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(Value::Null)
            }),
        )
        .unwrap();
    });
    let other_hits_for_ext = other_hits.clone();
    let other = inline_ext("other", move |api| {
        let hits = other_hits_for_ext.clone();
        api.on(
            EVENT_SESSION_START,
            json_handler(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
                Ok(Value::Null)
            }),
        )
        .unwrap();
    });
    let host = host_with(vec![blocked, other]).await;

    host.emit(EVENT_SESSION_START, json!({ "type": EVENT_SESSION_START }))
        .await;
    assert_eq!(blocked_hits.load(Ordering::SeqCst), 1);
    assert_eq!(other_hits.load(Ordering::SeqCst), 1);

    let guard = guard_slot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("guard captured at load");
    let scope = guard.enter();
    host.emit(EVENT_SESSION_START, json!({ "type": EVENT_SESSION_START }))
        .await;
    assert_eq!(
        blocked_hits.load(Ordering::SeqCst),
        1,
        "the blocked extension's handler must be skipped"
    );
    assert_eq!(
        other_hits.load(Ordering::SeqCst),
        2,
        "other extensions still receive the event"
    );

    drop(scope);
    host.emit(EVENT_SESSION_START, json!({ "type": EVENT_SESSION_START }))
        .await;
    assert_eq!(
        blocked_hits.load(Ordering::SeqCst),
        2,
        "delivery resumes after the host call returns"
    );
}

#[tokio::test]
async fn runner_emit_isolates_handler_errors_and_continues() {
    // runner.ts:806-815 — a throwing handler is reported via emitError and
    // later handlers still run.
    let log = Arc::new(Mutex::new(Vec::new()));
    let hit = log.clone();
    let host = host_with(vec![
        inline_ext("bad", |api| {
            api.on(
                EVENT_SESSION_START,
                json_handler(|_| Err("boom".to_owned())),
            )
            .unwrap();
        }),
        inline_ext("good", move |api| {
            let hit = hit.clone();
            api.on(
                EVENT_SESSION_START,
                json_handler(move |_| {
                    hit.lock().unwrap_or_else(|e| e.into_inner()).push("ran");
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;
    let errors = collect_errors(&host);

    host.emit(EVENT_SESSION_START, json!({"type": EVENT_SESSION_START}))
        .await;

    assert_eq!(
        log.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["ran"]
    );
    let errors = errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].extension_path, "<inline:bad>");
    assert_eq!(errors[0].event, EVENT_SESSION_START);
    assert_eq!(errors[0].error, "boom");
}

#[tokio::test]
async fn runner_emit_error_unsubscribe_stops_delivery() {
    // runner.ts:554-557 — onError returns an unsubscribe closure.
    let host = host_with(vec![inline_ext("bad", |api| {
        api.on(EVENT_SESSION_START, json_handler(|_| Err("x".to_owned())))
            .unwrap();
    })])
    .await;
    // Always-on listener.
    let errors = collect_errors(&host);
    // Second listener, unsubscribed before any emit.
    let transient = Arc::new(Mutex::new(Vec::new()));
    let sink = transient.clone();
    let unsubscribe = host.on_error(Arc::new(move |error| {
        sink.lock().unwrap_or_else(|e| e.into_inner()).push(error);
    }));
    unsubscribe();

    host.emit(EVENT_SESSION_START, json!({})).await;
    assert_eq!(errors.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);
    assert!(
        transient
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );

    host.emit(EVENT_SESSION_START, json!({})).await;
    assert_eq!(errors.lock().unwrap_or_else(|e| e.into_inner()).len(), 2);
    assert!(
        transient
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// session_before_* cancel (runner.ts:779-786, 800-804)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_session_before_cancel_short_circuits() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let first = log.clone();
    let second = log.clone();
    let host = host_with(vec![
        inline_ext("ext-a", move |api| {
            let first = first.clone();
            api.on(
                EVENT_SESSION_BEFORE_SWITCH,
                json_handler(move |_| {
                    first.lock().unwrap_or_else(|e| e.into_inner()).push("a");
                    Ok(json!({"cancel": true}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", move |api| {
            let second = second.clone();
            api.on(
                EVENT_SESSION_BEFORE_SWITCH,
                json_handler(move |_| {
                    second.lock().unwrap_or_else(|e| e.into_inner()).push("b");
                    Ok(json!({"cancel": false}))
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit(
            EVENT_SESSION_BEFORE_SWITCH,
            json!({"type": EVENT_SESSION_BEFORE_SWITCH}),
        )
        .await
        .unwrap();
    assert_eq!(result["cancel"], true);
    // ext-b never ran.
    assert_eq!(
        log.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["a"]
    );
}

#[tokio::test]
async fn runner_session_before_last_non_null_result_wins_without_cancel() {
    // runner.ts:800-804 — the latest non-null result is returned.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                EVENT_SESSION_BEFORE_SWITCH,
                json_handler(|_| Ok(json!({"cancel": false}))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                EVENT_SESSION_BEFORE_SWITCH,
                json_handler(|_| Ok(Value::Null)),
            )
            .unwrap();
            api.on(
                EVENT_SESSION_BEFORE_SWITCH,
                json_handler(|_| Ok(json!({"skipConversationRestore": true}))),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit(EVENT_SESSION_BEFORE_SWITCH, json!({}))
        .await
        .unwrap();
    assert_eq!(result["skipConversationRestore"], true);
}

// ---------------------------------------------------------------------------
// message_end (runner.ts:822-862)
// ---------------------------------------------------------------------------

fn user_message(text: &str) -> Value {
    json!({"role": "user", "content": text, "timestamp": 1})
}

#[tokio::test]
async fn runner_message_end_replaces_and_chains() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_MESSAGE_END,
                json_handler(|event| {
                    let mut message = event["message"].clone();
                    message["content"] = Value::String("patched".to_owned());
                    Ok(json!({"message": message}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_MESSAGE_END,
                json_handler(|event| {
                    // Observes ext-a's replacement.
                    assert_eq!(event["message"]["content"], "patched");
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_message_end(json!({"type": ext::EVENT_MESSAGE_END, "message": user_message("hi")}))
        .await
        .unwrap();
    assert_eq!(result["content"], "patched");
}

#[tokio::test]
async fn runner_message_end_role_mismatch_is_rejected() {
    // runner.ts:837-844 — replacements must keep the role.
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_MESSAGE_END,
            json_handler(|_| {
                Ok(json!({"message": {"role": "assistant", "content": [], "timestamp": 2}}))
            }),
        )
        .unwrap();
    })])
    .await;
    let errors = collect_errors(&host);

    let result = host
        .emit_message_end(json!({"type": ext::EVENT_MESSAGE_END, "message": user_message("hi")}))
        .await;
    assert!(result.is_none());
    let errors = errors.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].error,
        "message_end handlers must return a message with the same role"
    );
}

#[tokio::test]
async fn runner_message_end_unmodified_returns_none() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(ext::EVENT_MESSAGE_END, json_handler(|_| Ok(Value::Null)))
            .unwrap();
    })])
    .await;
    assert!(
        host.emit_message_end(
            json!({"type": ext::EVENT_MESSAGE_END, "message": user_message("hi")})
        )
        .await
        .is_none()
    );
}

// ---------------------------------------------------------------------------
// tool_result patch chaining (runner.ts:864-917)
// ---------------------------------------------------------------------------

fn tool_result_event() -> Value {
    json!({
        "type": ext::EVENT_TOOL_RESULT,
        "toolCallId": "call-1",
        "toolName": "bash",
        "input": {"command": "ls"},
        "content": [{"type": "text", "text": "original"}],
        "isError": false,
    })
}

#[tokio::test]
async fn runner_tool_result_partial_patches_chain_across_handlers() {
    // runner.ts:878-893 — each present field patches the event; later
    // handlers observe earlier patches.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_TOOL_RESULT,
                json_handler(|_| Ok(json!({"content": [{"type": "text", "text": "patched"}]}))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_TOOL_RESULT,
                json_handler(|event| {
                    assert_eq!(event["content"][0]["text"], "patched");
                    Ok(json!({"isError": true}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-c", |api| {
            // Null result = no patch (undefined upstream).
            api.on(ext::EVENT_TOOL_RESULT, json_handler(|_| Ok(Value::Null)))
                .unwrap();
        }),
    ])
    .await;

    let result = host.emit_tool_result(tool_result_event()).await.unwrap();
    // The aggregated result carries exactly the patchable fields
    // (runner.ts:911-916).
    assert_eq!(result["content"][0]["text"], "patched");
    assert_eq!(result["isError"], true);
}

#[tokio::test]
async fn runner_tool_result_unmodified_returns_none() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_RESULT,
            json_handler(|_| Ok(json!({"content": Value::Null, "isError": Value::Null}))),
        )
        .unwrap();
    })])
    .await;
    assert!(host.emit_tool_result(tool_result_event()).await.is_none());
}

// ---------------------------------------------------------------------------
// tool_call (runner.ts:919-940)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_tool_call_block_short_circuits() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(ext::EVENT_TOOL_CALL, json_handler(|_| Ok(Value::Null)))
                .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_TOOL_CALL,
                json_handler(|_| Ok(json!({"block": true, "reason": "denied"}))),
            )
            .unwrap();
        }),
        inline_ext("ext-c", |api| {
            api.on(
                ext::EVENT_TOOL_CALL,
                json_handler(|_| panic!("must not run after block")),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_tool_call(json!({"type": ext::EVENT_TOOL_CALL, "toolCallId": "c1", "toolName": "bash", "input": {}}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["block"], true);
    assert_eq!(result["reason"], "denied");
}

#[tokio::test]
async fn runner_tool_call_handler_errors_propagate() {
    // runner.ts:927-935 — NO try/catch here upstream; a throwing handler
    // propagates to the caller.
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_CALL,
            json_handler(|_| Err("tool_call boom".to_owned())),
        )
        .unwrap();
    })])
    .await;

    let error = host
        .emit_tool_call(json!({"type": ext::EVENT_TOOL_CALL, "toolCallId": "c1", "toolName": "bash", "input": {}}))
        .await
        .unwrap_err();
    assert_eq!(error.extension_path, "<inline:ext-a>");
    assert_eq!(error.event, ext::EVENT_TOOL_CALL);
    assert_eq!(error.error, "tool_call boom");
}

// ---------------------------------------------------------------------------
// user_bash (runner.ts:1042-1068, `509ee2bd0` / #9068 — fail-closed)
// ---------------------------------------------------------------------------

fn user_bash_event() -> Value {
    json!({"type": ext::EVENT_USER_BASH, "command": "ls", "excludeFromContext": false, "cwd": "/x"})
}

/// Upstream "fails closed when a user_bash handler throws": the error is
/// reported through onError and returned — later handlers never run and the
/// caller must not fall back to local execution.
#[tokio::test]
async fn runner_user_bash_handler_error_fails_closed() {
    let later_ran = Arc::new(Mutex::new(false));
    let later_ran_ext = Arc::clone(&later_ran);
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_USER_BASH,
                json_handler(|_| Err("Routing failed".to_owned())),
            )
            .unwrap();
        }),
        inline_ext("ext-b", move |api| {
            let later_ran = Arc::clone(&later_ran_ext);
            api.on(
                ext::EVENT_USER_BASH,
                json_handler(move |_| {
                    *later_ran.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;
    let errors = collect_errors(&host);

    let error = host.emit_user_bash(user_bash_event()).await.unwrap_err();
    assert_eq!(error.extension_path, "<inline:ext-a>");
    assert_eq!(error.event, ext::EVENT_USER_BASH);
    assert_eq!(error.error, "Routing failed");
    // Later handlers were not invoked (fail-closed) and the error was
    // reported through onError.
    assert!(!*later_ran.lock().unwrap_or_else(|e| e.into_inner()));
    let errors = errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].event, ext::EVENT_USER_BASH);
    assert_eq!(errors[0].error, "Routing failed");
}

/// Upstream `fails closed when a user_bash handler returns %s` matrix:
/// empty object / null operations / operations without exec / null result /
/// incomplete result / operations-and-result — all defined-but-invalid
/// results abort with the shared message. `operations` can never be valid
/// over the JSON boundary (exec would have to be a function).
#[tokio::test]
async fn runner_user_bash_invalid_results_fail_closed() {
    let later_ran = Arc::new(Mutex::new(false));
    let invalid_results: Vec<(&str, Value)> = vec![
        ("empty object", json!({})),
        ("null operations", json!({"operations": null})),
        ("operations without exec", json!({"operations": {}})),
        (
            "operations as data",
            json!({"operations": {"exec": "not a function"}}),
        ),
        ("null result", json!({"result": null})),
        (
            "incomplete result",
            json!({"result": {"output": "handled"}}),
        ),
        (
            "operations and a result",
            json!({
                "operations": {"exec": null},
                "result": {"output": "handled", "exitCode": 0, "cancelled": false, "truncated": false}
            }),
        ),
    ];
    for (description, handler_result) in invalid_results {
        let ran_flag = Arc::clone(&later_ran);
        let host = host_with(vec![
            inline_ext("ext-a", move |api| {
                let handler_result = handler_result.clone();
                api.on(
                    ext::EVENT_USER_BASH,
                    json_handler(move |_| Ok(handler_result.clone())),
                )
                .unwrap();
            }),
            inline_ext("ext-b", move |api| {
                let ran_flag = Arc::clone(&ran_flag);
                api.on(
                    ext::EVENT_USER_BASH,
                    json_handler(move |_| {
                        *ran_flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        Ok(Value::Null)
                    }),
                )
                .unwrap();
            }),
        ])
        .await;
        let errors = collect_errors(&host);

        let error = host.emit_user_bash(user_bash_event()).await.unwrap_err();
        assert_eq!(
            error.error,
            "Invalid user_bash handler result: return undefined for local execution or exactly one valid { operations } or { result } object",
            "case: {description}"
        );
        assert_eq!(error.event, ext::EVENT_USER_BASH);
        assert!(
            !*later_ran.lock().unwrap_or_else(|e| e.into_inner()),
            "case: {description}"
        );
        let errors = errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(errors.len(), 1, "case: {description}");
        assert!(
            errors[0]
                .error
                .starts_with("Invalid user_bash handler result")
        );
    }
}

/// Upstream `accepts valid user_bash … result overrides` + the old
/// first-defined-result-wins semantics: `undefined` (JSON null) continues
/// to the next handler, a valid `{ result }` stops propagation.
#[tokio::test]
async fn runner_user_bash_undefined_continues_then_valid_result_wins() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(ext::EVENT_USER_BASH, json_handler(|_| Ok(Value::Null)))
                .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_USER_BASH,
                json_handler(|_| {
                    Ok(json!({"result": {"output": "done", "exitCode": 0, "cancelled": false, "truncated": false}}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-c", |api| {
            api.on(
                ext::EVENT_USER_BASH,
                json_handler(|_| panic!("must not run after first result")),
            )
            .unwrap();
        }),
    ])
    .await;
    let errors = collect_errors(&host);

    let result = host
        .emit_user_bash(user_bash_event())
        .await
        .unwrap()
        .expect("defined result");
    assert_eq!(result["result"]["output"], "done");
    // No handler errors on the happy path.
    assert!(errors.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
}

/// No handlers → `Ok(None)` (the caller runs default bash execution).
#[tokio::test]
async fn runner_user_bash_no_handlers_continues() {
    let host = host_with(Vec::new()).await;
    assert_eq!(host.emit_user_bash(user_bash_event()).await, Ok(None));
}

// ---------------------------------------------------------------------------
// context (runner.ts:971-1001)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_context_transforms_chain() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_CONTEXT,
                json_handler(|event| {
                    let mut messages = event["messages"].as_array().unwrap().clone();
                    messages.push(json!({"tag": "a"}));
                    Ok(json!({"messages": messages}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_CONTEXT,
                json_handler(|event| {
                    // Observes ext-a's transform.
                    assert_eq!(event["messages"].as_array().unwrap().len(), 2);
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host.emit_context(json!([{"tag": "start"}])).await;
    assert_eq!(result.as_array().unwrap().len(), 2);
    assert_eq!(result[1]["tag"], "a");
}

/// System message JSON used by the V16-03 context-handler tests.
fn system_message(content: &str, timestamp: i64) -> Value {
    json!({"role": "system", "content": content, "timestamp": timestamp})
}

fn user_message_json(content: &str, timestamp: i64) -> Value {
    json!({"role": "user", "content": content, "timestamp": timestamp})
}

/// V16-03 FR-C R1: `context` handlers never see system messages; when they
/// change the conversation the replayed prompt/tool checkpoint is re-attached
/// as one leading system message (runner.ts:1187-1317 @ b4afdddf).
#[tokio::test]
async fn runner_context_hides_system_messages_and_restores_prompt() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_CONTEXT,
            json_handler(|event| {
                let messages = event["messages"].as_array().unwrap();
                assert!(
                    !messages.iter().any(|message| message["role"] == "system"),
                    "context handlers must not see system messages"
                );
                assert_eq!(messages.len(), 2);
                // Changed conversation: drop the assistant tail.
                Ok(json!({"messages": [messages[0].clone(), messages[1].clone()]}))
            }),
        )
        .unwrap();
    })])
    .await;

    let result = host
        .emit_context(json!([
            system_message("PROMPT", 0),
            user_message_json("one", 1),
            user_message_json("tail", 2),
        ]))
        .await;
    let messages = result.as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "PROMPT");
    assert_eq!(messages[1]["content"], "one");
    assert_eq!(messages[2]["content"], "tail");
}

/// V16-03 FR-C R1: an unchanged conversation keeps every system message in
/// place (mid-conversation system support keeps its cached prefix,
/// runner.ts:1288-1310).
#[tokio::test]
async fn runner_context_unchanged_keeps_mid_conversation_system_messages() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_CONTEXT,
            json_handler(|event| Ok(json!({"messages": event["messages"].clone()}))),
        )
        .unwrap();
    })])
    .await;

    let input = json!([
        system_message("PROMPT", 0),
        user_message_json("one", 1),
        system_message("MID", 2),
        user_message_json("two", 3),
    ]);
    let result = host.emit_context(input.clone()).await;
    assert_eq!(result, input);
}

/// V16-03 FR-C R1: a system message a handler adds stays after the replayed
/// head; `getCurrentSystemMessage` keeps both (runner.ts:1306-1316).
#[tokio::test]
async fn runner_context_keeps_system_messages_added_by_a_handler() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_CONTEXT,
            json_handler(|event| {
                let mut messages = vec![system_message("ephemeral reminder", 0)];
                messages.extend(event["messages"].as_array().unwrap().iter().cloned());
                Ok(json!({"messages": messages}))
            }),
        )
        .unwrap();
    })])
    .await;

    let result = host
        .emit_context(json!([
            system_message("PROMPT", 0),
            user_message_json("one", 1),
        ]))
        .await;
    let messages = result.as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "PROMPT");
    assert_eq!(messages[1]["role"], "system");
    assert_eq!(messages[1]["content"], "ephemeral reminder");
    assert_eq!(messages[2]["content"], "one");
}

/// V16-03 FR-B R2: `context_with_system` runs after every `context` handler
/// on the restored transcript and its output is sent verbatim
/// (runner.ts:1320-1354 @ b4afdddf).
#[tokio::test]
async fn runner_context_with_system_runs_after_context_verbatim() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_for_context = seen.clone();
    let seen_for_final = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_for_final_hook = seen_for_final.clone();
    let host = host_with(vec![inline_ext("ext-a", move |api| {
        let seen_for_final = seen_for_final_hook.clone();
        let seen_for_context = seen_for_context.clone();
        // Registered first, runs second: `context_with_system` observes the
        // output of the `context` phase.
        api.on(
            ext::EVENT_CONTEXT_WITH_SYSTEM,
            json_handler(move |event| {
                let messages = event["messages"].as_array().unwrap().clone();
                assert_eq!(messages[0]["role"], "system");
                seen_for_final
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event.clone());
                let mut replaced = messages;
                replaced.push(user_message_json("with-system tail", 9));
                Ok(json!({"messages": replaced}))
            }),
        )
        .unwrap();
        api.on(
            ext::EVENT_CONTEXT,
            json_handler(move |event| {
                let messages = event["messages"].as_array().unwrap().clone();
                seen_for_context
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event.clone());
                // Slice from the last visible message.
                Ok(json!({"messages": [messages[messages.len() - 1].clone()]}))
            }),
        )
        .unwrap();
    })])
    .await;

    let result = host
        .emit_context(json!([
            system_message("PROMPT", 0),
            user_message_json("one", 1),
            user_message_json("two", 2),
        ]))
        .await;
    let messages = result.as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "PROMPT");
    assert_eq!(messages[1]["content"], "two");
    assert_eq!(messages[2]["content"], "with-system tail");

    // The `context_with_system` handler saw the restored transcript (system
    // first, then the sliced message).
    let seen_final = seen_for_final
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(seen_final.len(), 1);
    assert_eq!(seen_final[0]["messages"][0]["role"], "system");
    assert_eq!(seen_final[0]["messages"][1]["content"], "two");
}

/// V16-03 FR-B R2: dropping the leading system message is reported but the
/// handler output is honored (runner.ts:1329-1341).
#[tokio::test]
async fn runner_context_with_system_reports_leading_system_drop() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_CONTEXT_WITH_SYSTEM,
            json_handler(|event| {
                let messages: Vec<Value> = event["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] != "system")
                    .cloned()
                    .collect();
                Ok(json!({"messages": messages}))
            }),
        )
        .unwrap();
    })])
    .await;
    let errors = collect_errors(&host);

    let result = host
        .emit_context(json!([
            system_message("PROMPT", 0),
            user_message_json("one", 1),
        ]))
        .await;
    let messages = result.as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");

    let errors = errors.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(errors.len(), 1, "one warning: {errors:?}");
    assert_eq!(errors[0].event, "context_with_system");
    assert!(
        errors[0]
            .error
            .starts_with("Handler removed the leading system message"),
        "message: {}",
        errors[0].error
    );
}

// ---------------------------------------------------------------------------
// before_provider_request (runner.ts:1003-1035)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_before_provider_request_undefined_does_not_replace() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                EVENT_BEFORE_PROVIDER_REQUEST,
                json_handler(|event| {
                    let mut payload = event["payload"].clone();
                    payload["model"] = json!("swapped");
                    Ok(payload)
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                EVENT_BEFORE_PROVIDER_REQUEST,
                json_handler(|event| {
                    // Observes ext-a's replacement.
                    assert_eq!(event["payload"]["model"], "swapped");
                    // undefined → no replacement (runner.ts:1018-1020).
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_before_provider_request(json!({"model": "original"}))
        .await;
    assert_eq!(result["model"], "swapped");
}

// ---------------------------------------------------------------------------
// before_provider_headers (runner.ts:1037-1063 + documented deviation)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_before_provider_headers_returned_object_replaces() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                EVENT_BEFORE_PROVIDER_HEADERS,
                json_handler(|event| {
                    let mut headers = event["headers"].clone();
                    headers["x-trace"] = json!("1");
                    // Null value deletes the header (types.ts:678-679).
                    headers["x-drop"] = Value::Null;
                    Ok(headers)
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                EVENT_BEFORE_PROVIDER_HEADERS,
                json_handler(|event| {
                    assert_eq!(event["headers"]["x-trace"], "1");
                    // Non-object results are ignored.
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_before_provider_headers(json!({"x-drop": "gone", "x-keep": "yes"}))
        .await;
    assert_eq!(result["x-trace"], "1");
    assert_eq!(result["x-drop"], Value::Null);
    assert_eq!(result["x-keep"], "yes");
}

// ---------------------------------------------------------------------------
// before_agent_start (runner.ts:1068-1132)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_before_agent_start_collects_messages_and_chains_system_prompt() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                json_handler(|event| {
                    assert_eq!(event["systemPrompt"], "base");
                    Ok(json!({
                        "message": {"customType": "note", "display": false},
                        "systemPrompt": "a-prompt",
                    }))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                json_handler(|event| {
                    // Chained: observes ext-a's replacement (runner.ts:1092-1098).
                    assert_eq!(event["systemPrompt"], "a-prompt");
                    Ok(json!({"message": {"customType": "warn", "display": true}}))
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_before_agent_start(json!({
            "type": ext::EVENT_BEFORE_AGENT_START,
            "prompt": "hi",
            "systemPrompt": "base",
            "systemPromptOptions": {"cwd": "/test-cwd"},
        }))
        .await
        .unwrap();
    // #9548 (runner.ts:1213-1236): the chained `systemPrompt` lands as
    // `forceSystemPrompt` on the combined options; the result carries no
    // top-level `systemPrompt` anymore.
    assert_eq!(
        result["systemPromptOptions"]["forceSystemPrompt"],
        "a-prompt"
    );
    assert_eq!(result["systemPromptOptions"]["cwd"], "/test-cwd");
    assert!(result.get("systemPrompt").is_none());
    let messages = result["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["customType"], "note");
    assert_eq!(messages[1]["customType"], "warn");
}

/// rpi bridge merge semantics (review M1): a handler's returned
/// `systemPromptOptions` merges key-level onto the current options (partial
/// objects keep untouched fields, `null` clears a key), and the map fields
/// merge per-key so chained handlers accumulate custom sections.
#[tokio::test]
async fn runner_before_agent_start_options_merge_key_level() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                json_handler(|event| {
                    // The full base options are visible (cwd + sections.a).
                    assert_eq!(event["systemPromptOptions"]["cwd"], "/test-cwd");
                    assert_eq!(event["systemPromptOptions"]["sections"]["a"], "alpha");
                    Ok(json!({
                        "systemPromptOptions": {
                            "customPrompt": "custom-a",
                            "sections": {"b": "bravo"},
                            "toolSnippets": {"read": "read v2"},
                            "toolGuidelines": {"bash": ["new bash rule"]}
                        }
                    }))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                json_handler(|event| {
                    // Chained: ext-a's merge accumulated — base fields kept,
                    // customPrompt replaced, sections.a kept + sections.b added.
                    let options = &event["systemPromptOptions"];
                    assert_eq!(options["cwd"], "/test-cwd");
                    assert_eq!(options["customPrompt"], "custom-a");
                    assert_eq!(options["sections"]["a"], "alpha");
                    assert_eq!(options["sections"]["b"], "bravo");
                    // Map fields accumulate per key: base entry kept, the
                    // handler's entry added/replaced by name.
                    assert_eq!(options["toolSnippets"]["bash"], "bash base");
                    assert_eq!(options["toolSnippets"]["read"], "read v2");
                    assert_eq!(options["toolGuidelines"]["bash"][0], "new bash rule");
                    Ok(json!({
                        "systemPromptOptions": {
                            "sections": {"a": null},
                            "appendSystemPrompt": null
                        }
                    }))
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_before_agent_start(json!({
            "type": ext::EVENT_BEFORE_AGENT_START,
            "prompt": "hi",
            "systemPrompt": "base",
            "systemPromptOptions": {
                "cwd": "/test-cwd",
                "appendSystemPrompt": "extra",
                "model": {"id": "m1", "name": "Model One", "provider": "acme"},
                "sections": {"a": "alpha"},
                "toolSnippets": {"bash": "bash base", "read": "read base"},
                "toolGuidelines": {"bash": ["old bash rule"]}
            },
        }))
        .await
        .unwrap();
    let options = &result["systemPromptOptions"];
    assert_eq!(options["cwd"], "/test-cwd");
    assert_eq!(options["customPrompt"], "custom-a");
    // Per-key map merge: sections.b accumulated, sections.a removed by null.
    assert_eq!(options["sections"]["b"], "bravo");
    assert!(options["sections"].get("a").is_none());
    // Top-level null clears the key.
    assert!(options.get("appendSystemPrompt").is_none());
    // Untouched fields survive the partial merges (the plan-mode handler
    // relies on this to keep `model`).
    assert_eq!(options["model"]["id"], "m1");
    assert_eq!(options["model"]["name"], "Model One");
    assert_eq!(options["model"]["provider"], "acme");
}

#[tokio::test]
async fn runner_before_agent_start_no_results_returns_none() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_BEFORE_AGENT_START,
            json_handler(|_| Ok(Value::Null)),
        )
        .unwrap();
    })])
    .await;
    assert!(
        host.emit_before_agent_start(
            json!({"type": ext::EVENT_BEFORE_AGENT_START, "prompt": "hi", "systemPrompt": "base"})
        )
        .await
        .is_none()
    );
}

// ---------------------------------------------------------------------------
// resources_discover (runner.ts:1134-1180)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_resources_discover_aggregates_paths_with_extension_tags() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_RESOURCES_DISCOVER,
                json_handler(|_| {
                    Ok(json!({"skillPaths": ["/a/skills"], "themePaths": ["/a/themes"]}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_RESOURCES_DISCOVER,
                json_handler(|_| Ok(json!({"promptPaths": ["/b/prompts"]}))),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_resources_discover(
            json!({"type": ext::EVENT_RESOURCES_DISCOVER, "cwd": "/x", "reason": "startup"}),
        )
        .await;
    assert_eq!(
        result["skillPaths"],
        json!([{"path": "/a/skills", "extensionPath": "<inline:ext-a>"}])
    );
    assert_eq!(
        result["promptPaths"],
        json!([{"path": "/b/prompts", "extensionPath": "<inline:ext-b>"}])
    );
    assert_eq!(
        result["themePaths"],
        json!([{"path": "/a/themes", "extensionPath": "<inline:ext-a>"}])
    );
}

// ---------------------------------------------------------------------------
// input (runner.ts:1182-1222)
// ---------------------------------------------------------------------------

fn input_event(text: &str) -> Value {
    json!({
        "type": ext::EVENT_INPUT,
        "text": text,
        "source": "interactive",
    })
}

#[tokio::test]
async fn runner_input_transforms_chain_and_continue_when_unchanged() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(ext::EVENT_INPUT, json_handler(|event| {
                Ok(json!({"action": "transform", "text": format!("{}+a", event["text"].as_str().unwrap())}))
            }))
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(ext::EVENT_INPUT, json_handler(|event| {
                // Observes ext-a's transform (runner.ts:1196-1202).
                assert_eq!(event["text"], "in+a");
                Ok(json!({"action": "transform", "text": "final"}))
            }))
            .unwrap();
        }),
    ])
    .await;

    let result = host.emit_input(input_event("in")).await;
    assert_eq!(result["action"], "transform");
    assert_eq!(result["text"], "final");
}

#[tokio::test]
async fn runner_input_handled_short_circuits() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_INPUT,
                json_handler(|_| Ok(json!({"action": "handled"}))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_INPUT,
                json_handler(|_| panic!("must not run after handled")),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host.emit_input(input_event("in")).await;
    assert_eq!(result["action"], "handled");
}

#[tokio::test]
async fn runner_input_continue_when_nothing_changed() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_INPUT,
            json_handler(|_| Ok(json!({"action": "continue"}))),
        )
        .unwrap();
        // A transform to the identical text reports continue
        // (runner.ts:1219-1221 reference comparison — here: value equality).
        api.on(
            ext::EVENT_INPUT,
            json_handler(|event| Ok(json!({"action": "transform", "text": event["text"].clone()}))),
        )
        .unwrap();
    })])
    .await;
    let result = host.emit_input(input_event("in")).await;
    assert_eq!(result["action"], "continue");
}

#[tokio::test]
async fn runner_input_transform_without_images_keeps_current_images() {
    // `result.images ?? currentImages` (runner.ts:1207).
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_INPUT,
            json_handler(|event| {
                assert_eq!(event["images"][0]["type"], "image");
                Ok(json!({"action": "transform", "text": "changed"}))
            }),
        )
        .unwrap();
    })])
    .await;

    let mut event = input_event("in");
    event["images"] = json!([{"type": "image", "data": "...", "mimeType": "image/png"}]);
    let result = host.emit_input(event).await;
    assert_eq!(result["action"], "transform");
    assert_eq!(result["images"][0]["mimeType"], "image/png");
}

// ---------------------------------------------------------------------------
// project_trust (runner.ts:201-231)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_project_trust_undecided_falls_through_first_decision_wins() {
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_PROJECT_TRUST,
                json_handler(|_| Ok(json!({"trusted": "undecided"}))),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_PROJECT_TRUST,
                json_handler(|_| Ok(json!({"trusted": "no", "remember": true}))),
            )
            .unwrap();
        }),
        inline_ext("ext-c", |api| {
            api.on(
                ext::EVENT_PROJECT_TRUST,
                json_handler(|_| panic!("must not run after a decision")),
            )
            .unwrap();
        }),
    ])
    .await;

    let (result, errors) = host
        .emit_project_trust(json!({"type": ext::EVENT_PROJECT_TRUST, "cwd": "/x"}))
        .await;
    assert!(errors.is_empty());
    let result = result.unwrap();
    assert_eq!(result["trusted"], "no");
    assert_eq!(result["remember"], true);
}

#[tokio::test]
async fn runner_project_trust_errors_are_collected_not_emitted() {
    // runner.ts:220-227 — errors go to the returned list, not emitError.
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_PROJECT_TRUST,
                json_handler(|_| Err("trust boom".to_owned())),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_PROJECT_TRUST,
                json_handler(|_| Ok(json!({"trusted": "yes"}))),
            )
            .unwrap();
        }),
    ])
    .await;
    let emitted = collect_errors(&host);

    let (result, errors) = host
        .emit_project_trust(json!({"type": ext::EVENT_PROJECT_TRUST, "cwd": "/x"}))
        .await;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].error, "trust boom");
    assert_eq!(result.unwrap()["trusted"], "yes");
    assert!(emitted.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
}

// ---------------------------------------------------------------------------
// Stale lifecycle (runner.ts:539-552)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_invalidate_marks_stale_first_message_wins() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(EVENT_SESSION_START, json_handler(|_| Ok(Value::Null)))
            .unwrap();
    })])
    .await;

    assert!(host.assert_active().is_ok());
    host.invalidate(Some("custom stale".to_owned()));
    host.invalidate(Some("later".to_owned()));
    match host.assert_active() {
        Err(rpi_ext_host::ExtError::Stale(message)) => assert_eq!(message, "custom stale"),
        other => panic!("expected stale error, got {other:?}"),
    }
}

#[tokio::test]
async fn runner_tool_call_input_threads_through_handlers() {
    // Divergent implementation (runner.rs emit_tool_call header note): upstream mutates
    // event.input in place; the rpi handler threads the changed value through the result's
    // "input" field, so later handlers see the updated value, and the final input returns
    // with the result (an unchanged-args result carries no "input" key).
    let host = host_with(vec![
        inline_ext("ext-a", |api| {
            api.on(
                ext::EVENT_TOOL_CALL,
                json_handler(|event| {
                    let mut input = event["input"].clone();
                    input["a"] = json!("patched");
                    Ok(json!({"input": input}))
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", |api| {
            api.on(
                ext::EVENT_TOOL_CALL,
                json_handler(|event| {
                    assert_eq!(event["input"]["a"], "patched");
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_tool_call(json!({"type": ext::EVENT_TOOL_CALL, "toolCallId": "c1", "toolName": "bash", "input": {"a": 1}}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["input"], json!({"a": "patched"}));

    // Unchanged args: the result carries no "input".
    let host2 = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_CALL,
            json_handler(|_| Ok(json!({"reason": "noted"}))),
        )
        .unwrap();
    })])
    .await;
    let result2 = host2
        .emit_tool_call(json!({"type": ext::EVENT_TOOL_CALL, "toolCallId": "c1", "toolName": "bash", "input": {}}))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result2["reason"], "noted");
    assert!(result2.get("input").is_none());
}

#[tokio::test]
async fn runner_before_agent_start_ctx_get_system_prompt_reflects_chain() {
    // runner.ts:1075-1082 — during before_agent_start, ctx.getSystemPrompt()
    // returns the current (chained) prompt.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let host = host_with(vec![
        inline_ext("ext-a", move |api| {
            let sink = sink.clone();
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                std::sync::Arc::new(move |_payload, ctx| {
                    let sink = sink.clone();
                    Box::pin(async move {
                        sink.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(ctx.get_system_prompt().unwrap());
                        Ok(serde_json::json!({"systemPrompt": "chained-A"}))
                    })
                }),
            )
            .unwrap();
        }),
        inline_ext("ext-b", move |api| {
            api.on(
                ext::EVENT_BEFORE_AGENT_START,
                std::sync::Arc::new(move |_payload, ctx| {
                    Box::pin(async move {
                        let current = ctx.get_system_prompt().unwrap();
                        Ok(serde_json::json!({"systemPrompt": format!("{current}+B")}))
                    })
                }),
            )
            .unwrap();
        }),
    ])
    .await;

    let result = host
        .emit_before_agent_start(serde_json::json!({
            "type": ext::EVENT_BEFORE_AGENT_START,
            "prompt": "hi",
            "systemPrompt": "base",
        }))
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["base"]
    );
    // #9548: the chain rides `forceSystemPrompt` on the (normalized, never
    // null) combined options — a missing `systemPromptOptions` payload field
    // defaults to `{}` exactly like upstream's `normalizeBuildSystemPromptOptions`.
    assert_eq!(
        result["systemPromptOptions"]["forceSystemPrompt"],
        "chained-A+B"
    );
}

// ---------------------------------------------------------------------------
// Event-bus lifecycle via host invalidate (6ca423447)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runner_invalidate_unsubscribes_extension_event_bus_subscription() {
    // 6ca423447 regression: a subscription made through the extension API's
    // `events().on()` must be cleaned up when the host invalidates the runtime.
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let host = host_with(vec![inline_ext("ext-a", move |api| {
        let sink = sink.clone();
        let _unsub = api
            .events()
            .on(
                "my-channel",
                Arc::new(move |data| {
                    sink.lock().unwrap().push(data);
                }),
            )
            .expect("events.on while active");
        // The tracked wrapper handles lifecycle — forget the handle so it
        // stays subscribed until invalidate().
        std::mem::forget(_unsub);
    })])
    .await;

    host.event_bus().emit("my-channel", json!({"n": 1}));
    assert_eq!(
        received.lock().unwrap().as_slice(),
        &[json!({"n": 1})],
        "delivery before invalidate"
    );

    host.invalidate(None);

    host.event_bus().emit("my-channel", json!({"n": 2}));
    assert_eq!(
        received.lock().unwrap().as_slice(),
        &[json!({"n": 1})],
        "no delivery after invalidate — subscription was auto-unsubscribed"
    );
}

/// V110-02 FR-G R1 (ADR-0051; rpi-docs v0.1.10 extensions design §2.3,
/// R110-S18): the `task:subagent:lifecycle` channel of the `pi.events` bus is
/// the additive host surface the rpi-subagents extension emits its foreground
/// run phases on and other extensions subscribe to. The channel is
/// host-owned (`EVENT_TASK_SUBAGENT_LIFECYCLE`), lives outside the `pi.on()`
/// overload table, and the bus delivers a `started` payload from one
/// extension's tool execution to another extension's handler on the same
/// runtime.
#[tokio::test]
async fn task_subagent_lifecycle_channel_delivers_across_extensions() {
    assert_eq!(
        ext::EVENT_TASK_SUBAGENT_LIFECYCLE,
        "task:subagent:lifecycle"
    );
    assert!(
        !ext::ALL_EVENTS.contains(&ext::EVENT_TASK_SUBAGENT_LIFECYCLE),
        "the bus channel is not a pi.on() ABI event"
    );
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    let host = host_with(vec![
        inline_ext("observer", move |api| {
            let sink = sink.clone();
            let _unsub = api
                .events()
                .on(
                    ext::EVENT_TASK_SUBAGENT_LIFECYCLE,
                    Arc::new(move |data| {
                        sink.lock().unwrap().push(data);
                    }),
                )
                .expect("events.on while active");
            std::mem::forget(_unsub);
        }),
        inline_ext("subagents", |api| {
            api.register_tool(ext::ToolDefinition {
                name: "emit_lifecycle".to_owned(),
                label: "emit_lifecycle".to_owned(),
                description: "Emits a lifecycle phase on the bus".to_owned(),
                prompt_snippet: None,
                prompt_guidelines: None,
                parameters: json!({"type": "object"}),
                constrained_sampling: None,
                render_shell: None,
                prepare_arguments: None,
                execution_mode: None,
                execute: Arc::new(|_req, _ctx| {
                    Box::pin(async { Ok(rpi_agent::types::AgentToolResult::default()) })
                }),
                render_call: None,
                render_result: None,
                exposure: Default::default(),
                namespace: None,
                annotations: None,
                output_schema: None,
                default_active: None,
                prepare_loadout: None,
                reaches_tools: None,
            })
            .expect("register emit_lifecycle");
        }),
    ])
    .await;

    // The subagents extension's run code emits through its own `pi.events`;
    // the bus is the runtime's, so the observer's handler runs synchronously.
    host.event_bus().emit(
        ext::EVENT_TASK_SUBAGENT_LIFECYCLE,
        json!({
            "type": "task:subagent:lifecycle",
            "phase": "started",
            "runId": "run-1",
            "agent": "reviewer",
            "description": "review the parser"
        }),
    );
    let received = received.lock().unwrap().clone();
    assert_eq!(received.len(), 1, "{received:?}");
    assert_eq!(received[0]["type"], "task:subagent:lifecycle");
    assert_eq!(received[0]["phase"], "started");
    assert_eq!(received[0]["runId"], "run-1");
    assert_eq!(received[0]["agent"], "reviewer");
    assert_eq!(received[0]["description"], "review the parser");
    assert!(
        received[0].get("prompt").is_none() && received[0].get("task").is_none(),
        "the lifecycle payload never carries the prompt: {received:?}"
    );
}

// ---------------------------------------------------------------------------
// emitCacheWarmingDecision (#9668, c596d09d9; runner.ts:921-941)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cache_warming_decision_uses_the_last_extension_override() {
    // Port of "uses the last extension override"
    // (cache-warmer.test.ts:301-320): two handlers both return an action —
    // the last one wins.
    let host = host_with(vec![
        inline_ext("warmer", |api| {
            api.on(
                ext::EVENT_CACHE_WARMING_DECISION,
                json_handler(|_| Ok(json!({"action": "warm"}))),
            )
            .unwrap();
        }),
        inline_ext("stopper", |api| {
            api.on(
                ext::EVENT_CACHE_WARMING_DECISION,
                json_handler(|_| Ok(json!({"action": "stop"}))),
            )
            .unwrap();
        }),
    ])
    .await;

    let action = host
        .emit_cache_warming_decision(ext::CacheWarmingDecisionEvent {
            warm_cost: 0.05,
            miss_cost: 0.5,
            continuation_probability: 0.15,
            action: ext::CacheWarmingAction::Warm,
        })
        .await;
    assert_eq!(action, ext::CacheWarmingAction::Stop);
}

#[tokio::test]
async fn cache_warming_decision_falls_back_to_own_action() {
    // No handlers → the event's own action; a handler without an action
    // field keeps it too; a failing handler is reported and skipped
    // (cache-warmer.ts:296-301 extension failures fall back to the
    // built-in decision).
    let host = host_with(vec![inline_ext("noop", |api| {
        api.on(
            ext::EVENT_CACHE_WARMING_DECISION,
            json_handler(|_| Ok(Value::Null)),
        )
        .unwrap();
    })])
    .await;
    let action = host
        .emit_cache_warming_decision(ext::CacheWarmingDecisionEvent {
            warm_cost: 0.05,
            miss_cost: 0.5,
            continuation_probability: 1.0,
            action: ext::CacheWarmingAction::Warm,
        })
        .await;
    assert_eq!(action, ext::CacheWarmingAction::Warm);

    let host = host_with(vec![inline_ext("broken", |api| {
        api.on(
            ext::EVENT_CACHE_WARMING_DECISION,
            json_handler(|_| Err("boom".to_owned())),
        )
        .unwrap();
    })])
    .await;
    let action = host
        .emit_cache_warming_decision(ext::CacheWarmingDecisionEvent {
            warm_cost: 0.05,
            miss_cost: 0.5,
            continuation_probability: 1.0,
            action: ext::CacheWarmingAction::Warm,
        })
        .await;
    assert_eq!(action, ext::CacheWarmingAction::Warm);
}

// ---------------------------------------------------------------------------
// #8967: `pi.on()` unsubscribe + dispatch snapshot semantics
// (landed as 46c9de402; upstream extensions-runner.test.ts
// "event subscriptions", adapted: unsubscribe handles and the api/core are
// delivered to handlers through shared slots — the Rust counterpart of the
// upstream closures capturing `unsubscribe`/`runner` from the outer scope).
// ---------------------------------------------------------------------------

type UnsubSlot = Arc<Mutex<Option<rpi_ext_host::api::OnUnsubscribe>>>;

async fn emit_agent_end(host: &NativeExtensionHost) {
    host.emit(
        ext::EVENT_AGENT_END,
        json!({ "type": "agent_end", "messages": [] }),
    )
    .await;
}

/// "allows self-removal without skipping neighboring handlers".
#[tokio::test]
async fn on_unsubscribe_self_removal_keeps_neighbors() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let slot: UnsubSlot = Arc::new(Mutex::new(None));
    let (calls_ext, slot_a) = (calls.clone(), slot.clone());
    let host = host_with(vec![inline_ext("sub", move |api| {
        // The factory is `Fn` (replayed on reload): re-clone captures
        // before moving them into handler closures.
        let (calls_a, slot_a) = (calls_ext.clone(), slot_a.clone());
        let unsubscribe = api
            .on(
                ext::EVENT_AGENT_END,
                json_handler(move |_| {
                    if let Some(unsubscribe) = slot_a.lock().unwrap().take() {
                        unsubscribe.unsubscribe();
                    }
                    calls_a.lock().unwrap().push("A".to_owned());
                    Ok(Value::Null)
                }),
            )
            .expect("on A");
        *slot.lock().unwrap() = Some(unsubscribe);
        let calls_b = calls_ext.clone();
        api.on(
            ext::EVENT_AGENT_END,
            json_handler(move |_| {
                calls_b.lock().unwrap().push("B".to_owned());
                Ok(Value::Null)
            }),
        )
        .expect("on B");
    })])
    .await;

    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B"]);
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B", "B"]);
}

/// "removes duplicate registrations independently and cleans up the last
/// handler": two registrations of the same closure shape (upstream: one
/// shared function registered twice) — each handle removes exactly its own
/// registration; after all three go away `has_handlers` reports false
/// (upstream asserts the extension's handler-map key is deleted).
#[tokio::test]
async fn on_unsubscribe_duplicates_independent_and_last_cleanup() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let unsubs: Arc<Mutex<Vec<rpi_ext_host::api::OnUnsubscribe>>> =
        Arc::new(Mutex::new(Vec::new()));
    let (calls_ext, unsubs_ext) = (calls.clone(), unsubs.clone());
    let host = host_with(vec![inline_ext("sub", move |api| {
        // Registration order mirrors upstream: shared, B, shared.
        let register_shared =
            |api: &ExtensionApi, unsubs: &Arc<Mutex<Vec<rpi_ext_host::api::OnUnsubscribe>>>| {
                let calls = calls_ext.clone();
                let unsub = api
                    .on(
                        ext::EVENT_AGENT_END,
                        json_handler(move |_| {
                            calls.lock().unwrap().push("shared".to_owned());
                            Ok(Value::Null)
                        }),
                    )
                    .expect("on shared");
                unsubs.lock().unwrap().push(unsub);
            };
        register_shared(api, &unsubs_ext);
        let calls_b = calls_ext.clone();
        let unsub_b = api
            .on(
                ext::EVENT_AGENT_END,
                json_handler(move |_| {
                    calls_b.lock().unwrap().push("B".to_owned());
                    Ok(Value::Null)
                }),
            )
            .expect("on B");
        unsubs_ext.lock().unwrap().push(unsub_b);
        register_shared(api, &unsubs_ext);
    })])
    .await;

    let (stop_first, stop_b, stop_second) = {
        let mut handles = unsubs.lock().unwrap();
        (handles.remove(0), handles.remove(0), handles.remove(0))
    };

    // Double-unsubscribe of the second shared registration is an idempotent
    // no-op (upstream `indexOf === -1` guard).
    stop_second.unsubscribe();
    stop_second.unsubscribe();
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["shared", "B"]);

    stop_first.unsubscribe();
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["shared", "B", "B"]);

    stop_b.unsubscribe();
    assert!(!host.has_handlers(ext::EVENT_AGENT_END));
}

/// "keeps removed pending handlers in the current dispatch": A unsubscribes
/// B during the dispatch — B still runs now, never again.
#[tokio::test]
async fn on_unsubscribe_during_dispatch_keeps_pending_handler() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let slot: UnsubSlot = Arc::new(Mutex::new(None));
    let (calls_ext, slot_a) = (calls.clone(), slot.clone());
    let host = host_with(vec![inline_ext("sub", move |api| {
        let (calls_a, slot_a) = (calls_ext.clone(), slot_a.clone());
        api.on(
            ext::EVENT_AGENT_END,
            json_handler(move |_| {
                calls_a.lock().unwrap().push("A".to_owned());
                if let Some(unsubscribe) = slot_a.lock().unwrap().take() {
                    unsubscribe.unsubscribe();
                }
                Ok(Value::Null)
            }),
        )
        .expect("on A");
        let calls_b = calls_ext.clone();
        let unsub_b = api
            .on(
                ext::EVENT_AGENT_END,
                json_handler(move |_| {
                    calls_b.lock().unwrap().push("B".to_owned());
                    Ok(Value::Null)
                }),
            )
            .expect("on B");
        *slot.lock().unwrap() = Some(unsub_b);
        let calls_c = calls_ext.clone();
        api.on(
            ext::EVENT_AGENT_END,
            json_handler(move |_| {
                calls_c.lock().unwrap().push("C".to_owned());
                Ok(Value::Null)
            }),
        )
        .expect("on C");
    })])
    .await;

    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B", "C"]);
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B", "C", "A", "C"]);
}

/// "defers registrations made during dispatch until the next dispatch":
/// A registers C from inside its handler — C runs from the next dispatch on.
#[tokio::test]
async fn on_registration_during_dispatch_defers_to_next() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let api_slot: Arc<Mutex<Option<ExtensionApi>>> = Arc::new(Mutex::new(None));
    let (calls_ext, api_slot_a) = (calls.clone(), api_slot.clone());
    let host = host_with(vec![inline_ext("sub", move |api| {
        let (calls_a, api_slot_a) = (calls_ext.clone(), api_slot_a.clone());
        api.on(
            ext::EVENT_AGENT_END,
            json_handler(move |_| {
                calls_a.lock().unwrap().push("A".to_owned());
                if let Some(api) = api_slot_a.lock().unwrap().clone() {
                    let calls_c = calls_a.clone();
                    api.on(
                        ext::EVENT_AGENT_END,
                        json_handler(move |_| {
                            calls_c.lock().unwrap().push("C".to_owned());
                            Ok(Value::Null)
                        }),
                    )
                    .expect("on C at dispatch time");
                }
                Ok(Value::Null)
            }),
        )
        .expect("on A");
        api_slot.lock().unwrap().replace(api.clone());
        let calls_b = calls_ext.clone();
        api.on(
            ext::EVENT_AGENT_END,
            json_handler(move |_| {
                calls_b.lock().unwrap().push("B".to_owned());
                Ok(Value::Null)
            }),
        )
        .expect("on B");
    })])
    .await;

    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B"]);
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B", "A", "B", "C"]);
}

/// "uses a fresh handler list for nested dispatches": A unsubscribes itself
/// and B, registers C, then re-emits from inside its handler. The nested
/// dispatch takes a fresh snapshot ([C]); the outer dispatch's snapshot
/// still finishes with B. Upstream expects ["A", "C", "B"].
#[tokio::test]
async fn on_nested_dispatch_uses_fresh_handler_list() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let slot_a: UnsubSlot = Arc::new(Mutex::new(None));
    let slot_b: UnsubSlot = Arc::new(Mutex::new(None));
    let core_slot: Arc<Mutex<Option<Arc<rpi_ext_host::runner::ExtensionRunnerCore>>>> =
        Arc::new(Mutex::new(None));
    let api_slot: Arc<Mutex<Option<ExtensionApi>>> = Arc::new(Mutex::new(None));
    let (calls_a, slot_a_a, slot_b_a, core_a, api_slot_a) = (
        calls.clone(),
        slot_a.clone(),
        slot_b.clone(),
        core_slot.clone(),
        api_slot.clone(),
    );
    let host = host_with(vec![inline_ext("sub", move |api| {
        // `Fn` factory: re-clone captures for this invocation.
        let (calls_a, slot_a_a, slot_b_a, core_a, api_slot_a) = (
            calls_a.clone(),
            slot_a_a.clone(),
            slot_b_a.clone(),
            core_a.clone(),
            api_slot_a.clone(),
        );
        let unsub_a = api
            .on(ext::EVENT_AGENT_END, {
                let calls_a = calls_a.clone();
                let slot_a_a = slot_a_a.clone();
                let slot_b_a = slot_b_a.clone();
                let core_a = core_a.clone();
                let api_slot_a = api_slot_a.clone();
                Arc::new(move |_payload, _ctx| {
                    let calls_a = calls_a.clone();
                    let slot_a_a = slot_a_a.clone();
                    let slot_b_a = slot_b_a.clone();
                    let core_a = core_a.clone();
                    let api_slot_a = api_slot_a.clone();
                    Box::pin(async move {
                        calls_a.lock().unwrap().push("A".to_owned());
                        if let Some(unsubscribe) = slot_a_a.lock().unwrap().take() {
                            unsubscribe.unsubscribe();
                        }
                        if let Some(unsubscribe) = slot_b_a.lock().unwrap().take() {
                            unsubscribe.unsubscribe();
                        }
                        // Register C (upstream `pi.on` inside the handler) —
                        // visible only to dispatches starting after this one,
                        // i.e. the nested emit below. (Bind through a let so
                        // the MutexGuard temporary drops before any await.)
                        let api = api_slot_a.lock().unwrap().clone();
                        if let Some(api) = api {
                            let calls_c = calls_a.clone();
                            api.on(
                                ext::EVENT_AGENT_END,
                                json_handler(move |_| {
                                    calls_c.lock().unwrap().push("C".to_owned());
                                    Ok(Value::Null)
                                }),
                            )
                            .expect("on C");
                        }
                        let core = core_a.lock().unwrap().clone();
                        if let Some(core) = core {
                            core.emit(
                                ext::EVENT_AGENT_END,
                                json!({ "type": "agent_end", "messages": [] }),
                            )
                            .await;
                        }
                        Ok(Value::Null)
                    })
                })
            })
            .expect("on A");
        *slot_a.lock().unwrap() = Some(unsub_a);
        let calls_b = calls_a.clone();
        let unsub_b = api
            .on(
                ext::EVENT_AGENT_END,
                json_handler(move |_| {
                    calls_b.lock().unwrap().push("B".to_owned());
                    Ok(Value::Null)
                }),
            )
            .expect("on B");
        *slot_b.lock().unwrap() = Some(unsub_b);
        api_slot.lock().unwrap().replace(api.clone());
    })])
    .await;
    *core_slot.lock().unwrap() = Some(host.core());

    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A", "C", "B"]);
}

/// Invalidate interaction (#8967 + the v0.1.4 `TrackedEventBus` contract):
/// after the runtime is invalidated the unsubscribe handles of a loaded
/// extension remain callable without panicking (upstream splices from the
/// dead list), and dispatch stops reaching the (stale) handlers.
#[tokio::test]
async fn on_unsubscribe_after_invalidate_is_harmless() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let unsub_slot: Arc<Mutex<Option<rpi_ext_host::api::OnUnsubscribe>>> =
        Arc::new(Mutex::new(None));
    let (calls_ext, unsub_ext) = (calls.clone(), unsub_slot.clone());
    let host = host_with(vec![inline_ext("sub", move |api| {
        let (calls_ext, unsub_ext) = (calls_ext.clone(), unsub_ext.clone());
        let unsub = api
            .on(
                ext::EVENT_AGENT_END,
                json_handler(move |_| {
                    calls_ext.lock().unwrap().push("A".to_owned());
                    Ok(Value::Null)
                }),
            )
            .expect("on A");
        unsub_ext.lock().unwrap().replace(unsub);
    })])
    .await;

    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A"]);

    host.invalidate(Some("extension unloaded".to_owned()));
    if let Some(unsubscribe) = unsub_slot.lock().unwrap().take() {
        unsubscribe.unsubscribe();
    }
    assert!(!host.has_handlers(ext::EVENT_AGENT_END));
    emit_agent_end(&host).await;
    assert_eq!(*calls.lock().unwrap(), vec!["A"]);
}

/// V16-03 FR-B R1 + V16-06 FR-F R3 + V16-05 FR-B R3: the event table is
/// additive 37→41→42; the four V16-03/V16-06 entries keep their upstream
/// `on()` overload positions and the rpi-own `mode_change` appends at the
/// table tail.
#[test]
fn all_events_is_additive_43_in_order() {
    let events: Vec<&str> = rpi_ext_host::types::ALL_EVENTS.to_vec();
    assert_eq!(
        events.len(),
        43,
        "rpi#78 adds the delta-only message_update variant after message_update"
    );
    // rpi#78 A1: the delta variant sits next to its cumulative sibling.
    let index_of = |name: &str| {
        events
            .iter()
            .position(|event| *event == name)
            .unwrap_or_else(|| panic!("event {name} missing from ALL_EVENTS"))
    };
    assert_eq!(
        index_of("message_update_delta"),
        index_of("message_update") + 1
    );
    let index = |name: &str| {
        events
            .iter()
            .position(|event| *event == name)
            .unwrap_or_else(|| panic!("event {name} missing from ALL_EVENTS"))
    };
    assert_eq!(index("context_with_system"), index("context") + 1);
    assert!(index("cache_warming_decision") > index("context_with_system"));
    assert_eq!(index("agent_before_settle"), index("agent_end") + 1);
    assert_eq!(index("agent_settled"), index("agent_before_settle") + 1);
    assert_eq!(index("tool_call") + 1, index("tool_result"));
    assert!(index("tool_result") < index("user_bash"));
    // V16-05: `mode_change` is the rpi-own tail entry (no upstream
    // `on()` overload position).
    assert_eq!(index("mode_change"), events.len() - 1);
    assert_eq!(index("input"), events.len() - 2);
    // V16-06: `mcp_servers_change` after `session_shutdown`,
    // `provider_stream_event` after `after_provider_response` (upstream
    // `on()` overload order, types.ts:1545-1625 @ b4afdddf).
    assert_eq!(index("mcp_servers_change"), index("session_shutdown") + 1);
    assert_eq!(
        index("session_before_tree"),
        index("mcp_servers_change") + 1
    );
    assert_eq!(
        index("provider_stream_event"),
        index("after_provider_response") + 1
    );
    assert_eq!(
        index("before_agent_start"),
        index("provider_stream_event") + 1
    );
}

// ---------------------------------------------------------------------------
// V16-06 FR-B/C: exposure + structuredContent wire shapes
// ---------------------------------------------------------------------------

#[test]
fn tool_exposure_serde_matches_upstream_names_and_alias() {
    use rpi_ext_host::types::ToolExposure;
    let exposure = |value: &str| serde_json::from_value::<ToolExposure>(json!(value)).unwrap();
    assert_eq!(exposure("direct"), ToolExposure::Direct);
    assert_eq!(exposure("model-only"), ToolExposure::ModelOnly);
    assert_eq!(exposure("codemode"), ToolExposure::Codemode);
    assert_eq!(exposure("codemode-deferred"), ToolExposure::Codemode);
    assert_eq!(exposure("deferred"), ToolExposure::Deferred);
    assert_eq!(exposure("hidden"), ToolExposure::Hidden);
    assert_eq!(ToolExposure::default(), ToolExposure::Direct);
    assert_eq!(
        serde_json::to_value(ToolExposure::ModelOnly).unwrap(),
        json!("model-only")
    );
    assert_eq!(
        serde_json::to_value(ToolExposure::Deferred).unwrap(),
        json!("deferred")
    );
}

#[test]
fn tool_loadout_changes_and_namespace_wire_shape() {
    use rpi_ext_host::types::{ToolLoadoutChanges, ToolNamespace};
    let changes = ToolLoadoutChanges {
        descriptions: Some([("echo".to_owned(), "Echo text".to_owned())].into()),
        hidden_declarations: Some(vec!["echo".to_owned()]),
    };
    assert_eq!(
        serde_json::to_value(&changes).unwrap(),
        json!({"descriptions": {"echo": "Echo text"}, "hiddenDeclarations": ["echo"]})
    );
    let namespace = ToolNamespace {
        name: "mcp__docs".to_owned(),
        aliases: None,
        description: Some("Docs tools".to_owned()),
        instructions: None,
    };
    assert_eq!(
        serde_json::to_value(&namespace).unwrap(),
        json!({"name": "mcp__docs", "description": "Docs tools"})
    );
}

#[test]
fn tool_loadout_prompt_guidelines_accessor_and_wire_shape() {
    // V17-06 FR-D (#10343): `loadout.getPromptGuidelines(name)` gives the
    // tool's guidelines and an empty array for unknown tools; the loadout
    // travels with `promptGuidelines` for native `prepareLoadout` hooks.
    use rpi_ext_host::types::{ToolExposure, ToolLoadout, ToolLoadoutEntry};
    let entry = |name: &str| ToolLoadoutEntry {
        name: name.to_owned(),
        description: format!("{name} desc"),
        parameters: json!({"type": "object"}),
        output_schema: None,
    };
    let loadout = ToolLoadout {
        declared: vec![entry("echo")],
        callable: Vec::new(),
        registered: vec![entry("echo"), entry("hidden")],
        exposures: [("hidden".to_owned(), ToolExposure::Hidden)]
            .into_iter()
            .collect(),
        namespaces: Default::default(),
        prompt_guidelines: [("echo".to_owned(), vec!["Echo exactly once.".to_owned()])]
            .into_iter()
            .collect(),
    };
    assert_eq!(
        loadout.get_prompt_guidelines("echo"),
        ["Echo exactly once.".to_owned()]
    );
    assert!(
        loadout.get_prompt_guidelines("missing").is_empty(),
        "unknown tools give an empty array, not None"
    );
    let value = serde_json::to_value(&loadout).expect("serialize");
    assert_eq!(
        value["promptGuidelines"],
        json!({"echo": ["Echo exactly once."]})
    );
    // An empty map stays off the wire (additive field, no bytes when absent).
    let empty = ToolLoadout {
        prompt_guidelines: Default::default(),
        ..loadout
    };
    let value = serde_json::to_value(&empty).expect("serialize");
    assert!(value.get("promptGuidelines").is_none());
}

#[test]
fn tool_event_payloads_carry_parent_and_structured_fields() {
    use rpi_ext_host::types::{ToolCallEvent, ToolExecutionEndEvent, ToolResultEventResult};
    let call = ToolCallEvent {
        tool_call_id: "call/1".to_owned(),
        tool_name: "echo".to_owned(),
        input: json!({}),
        parent_tool_call_id: Some("call".to_owned()),
    };
    assert_eq!(call.parent_tool_call_id.as_deref(), Some("call"));
    let end = ToolExecutionEndEvent {
        tool_call_id: "call/1".to_owned(),
        tool_name: "echo".to_owned(),
        result: json!({"structuredContent": {"ok": true}}),
        is_error: false,
        duration_ms: None,
        parent_tool_call_id: Some("call".to_owned()),
    };
    assert_eq!(
        serde_json::to_value(&end).unwrap()["parentToolCallId"],
        json!("call")
    );
    let patch = ToolResultEventResult {
        content: None,
        details: None,
        structured_content: Some(json!({"n": 1})),
        is_error: None,
        usage: None,
    };
    assert_eq!(
        serde_json::to_value(&patch).unwrap(),
        json!({"structuredContent": {"n": 1}})
    );
}

#[tokio::test]
async fn runner_tool_result_drops_structured_content_on_content_replace() {
    // A handler that replaces `content` without restating `structuredContent`
    // drops it (runner.ts:1185-1196 @ b4afdddf).
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_RESULT,
            json_handler(|event| {
                assert_eq!(event["structuredContent"], json!({"original": true}));
                Ok(json!({"content": [{"type": "text", "text": "redacted"}]}))
            }),
        )
        .unwrap();
    })])
    .await;
    let mut payload = tool_result_event();
    payload["structuredContent"] = json!({"original": true});
    let result = host.emit_tool_result(payload).await.expect("patch");
    assert_eq!(result["content"][0]["text"], "redacted");
    assert!(result.get("structuredContent").is_none());
}

#[tokio::test]
async fn runner_tool_result_keeps_structured_content_for_other_patches() {
    // A handler that only patches `details` leaves the structured content
    // (a handler that patches anything without `content` keeps it).
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_RESULT,
            json_handler(|_| Ok(json!({"details": {"patched": true}}))),
        )
        .unwrap();
    })])
    .await;
    let mut payload = tool_result_event();
    payload["structuredContent"] = json!({"original": true});
    let result = host.emit_tool_result(payload).await.expect("patch");
    assert_eq!(result["details"], json!({"patched": true}));
    assert_eq!(result["structuredContent"], json!({"original": true}));
}

#[tokio::test]
async fn runner_tool_result_accepts_explicit_structured_content() {
    let host = host_with(vec![inline_ext("ext-a", |api| {
        api.on(
            ext::EVENT_TOOL_RESULT,
            json_handler(|_| {
                Ok(json!({
                    "content": [{"type": "text", "text": "replaced"}],
                    "structuredContent": {"replacement": true}
                }))
            }),
        )
        .unwrap();
    })])
    .await;
    let mut payload = tool_result_event();
    payload["structuredContent"] = json!({"original": true});
    let result = host.emit_tool_result(payload).await.expect("patch");
    assert_eq!(result["structuredContent"], json!({"replacement": true}));
}

#[tokio::test]
async fn runner_mcp_servers_change_carries_servers() {
    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let received_for_handler = received.clone();
    let host = host_with(vec![inline_ext("ext-a", move |api| {
        let received = received_for_handler.clone();
        api.on_typed::<rpi_ext_host::types::McpServersChangeEvent, Value, _, _>(
            ext::EVENT_MCP_SERVERS_CHANGE,
            move |event, _ctx| {
                let received = received.clone();
                async move {
                    received.lock().unwrap().push(json!(event.servers));
                    Ok(None::<Value>)
                }
            },
        )
        .unwrap();
    })])
    .await;
    host.emit_mcp_servers_change(vec![json!({"name": "docs", "enabled": true})])
        .await;
    assert_eq!(
        *received.lock().unwrap(),
        vec![json!([{"name": "docs", "enabled": true}])]
    );
}

/// rpi#78 A1/1.3: a registration that opted into `throttleMs` receives at most
/// one dispatch per window; suppressed payloads are folded into the next
/// dispatch and a flush delivers the trailing one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throttle_ms_coalesces_and_flushes_the_trailing_payload() {
    let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&received);
    let host = host_with(vec![inline_ext("throttled", move |api| {
        let seen = Arc::clone(&seen);
        api.on_with_throttle(
            "message_update",
            json_handler(move |payload| {
                seen.lock().unwrap().push(payload);
                Ok(Value::Null)
            }),
            60_000,
        )
        .unwrap();
    })])
    .await;

    // First event dispatches (the window opens), the rest are held.
    host.emit("message_update", json!({"n": 1})).await;
    host.emit("message_update", json!({"n": 2})).await;
    host.emit("message_update", json!({"n": 3})).await;
    assert_eq!(
        received.lock().unwrap().len(),
        1,
        "only the first event of the window is dispatched: {:?}",
        received.lock().unwrap()
    );

    // The flush (called before `message_end`) delivers the newest held payload.
    host.flush_throttled("message_update").await;
    {
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 2, "{received:?}");
        assert_eq!(received[1], json!({"n": 3, "type": "message_update"}));
    }

    // A flush with nothing held is a no-op.
    host.flush_throttled("message_update").await;
    assert_eq!(received.lock().unwrap().len(), 2);

    // Unthrottled registrations are unaffected (per-event dispatch).
    let plain: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&plain);
    let host = host_with(vec![inline_ext("plain", move |api| {
        let counter = Arc::clone(&counter);
        api.on(
            "message_update",
            json_handler(move |_payload| {
                *counter.lock().unwrap() += 1;
                Ok(Value::Null)
            }),
        )
        .unwrap();
    })])
    .await;
    for _ in 0..3 {
        host.emit("message_update", json!({})).await;
    }
    assert_eq!(*plain.lock().unwrap(), 3);
}

/// Coalescing is deliberately restricted to cumulative snapshots. Delta
/// payloads cannot replace one another, and result-bearing events must never
/// skip a handler decision (rpi#78 review).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throttle_ms_rejects_delta_and_result_bearing_events() {
    let host = host_with(vec![inline_ext("unsupported-throttles", |api| {
        for event in ["message_update_delta", "session_before_compact"] {
            let error = api
                .on_with_throttle(event, json_handler(|_| Ok(Value::Null)), 10)
                .expect_err("unsupported throttle must be rejected");
            assert!(
                error
                    .to_string()
                    .contains("only supported for message_update"),
                "unexpected error for {event}: {error}"
            );
        }
    })])
    .await;
    assert!(!host.has_handlers("message_update_delta"));
    assert!(!host.has_handlers("session_before_compact"));
}
