//! Client session tests, ported from
//! `packages/mcp/test/client.test.ts` @ b4afdddf.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rpi_mcp::protocol::{JsonRpcMessage, McpError};
use rpi_mcp::transport::in_memory::{InMemoryTransport, create_in_memory_transport_pair};
use rpi_mcp::{
    LATEST_PROTOCOL_VERSION, McpClient, McpClientOptions, McpRequestOptions, McpTransport,
    McpTransportError,
};
use serde_json::{Value, json};

type Handler = Arc<
    dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value, McpError>> + Send>> + Send + Sync,
>;

fn handler<F>(function: F) -> Handler
where
    F: Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value, McpError>> + Send>>
        + Send
        + Sync
        + 'static,
{
    Arc::new(function)
}

fn ok<F>(function: F) -> Handler
where
    F: Fn(Value) -> Value + Send + Sync + 'static,
{
    handler(move |params| {
        let result = function(params);
        Box::pin(async move { Ok(result) })
    })
}

struct TestServer {
    transport: Arc<InMemoryTransport>,
    messages: Arc<Mutex<Vec<Value>>>,
    handlers: Arc<Mutex<HashMap<String, Handler>>>,
    /// Methods whose responses echo the request id as a JSON float
    /// (`1` -> `1.0`), exercising numeric id matching.
    float_id_methods: Arc<Mutex<HashSet<String>>>,
    _subscription: rpi_mcp::Unsubscribe,
}

impl TestServer {
    fn set_handler(&self, method: &str, value: Handler) {
        self.handlers
            .lock()
            .unwrap()
            .insert(method.to_owned(), value);
    }

    fn messages(&self) -> Vec<Value> {
        self.messages.lock().unwrap().clone()
    }

    fn set_float_id(&self, method: &str) {
        self.float_id_methods
            .lock()
            .unwrap()
            .insert(method.to_owned());
    }
}

async fn create_server() -> (Arc<InMemoryTransport>, TestServer) {
    let (client_transport, server_transport) = create_in_memory_transport_pair();
    let messages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let handlers: Arc<Mutex<HashMap<String, Handler>>> = Arc::new(Mutex::new(HashMap::new()));
    let float_id_methods: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let subscription = {
        let transport = server_transport.clone();
        let messages = messages.clone();
        let handlers = handlers.clone();
        let float_id_methods = float_id_methods.clone();
        server_transport.events().on_message(Arc::new(move |message: &JsonRpcMessage| {
            messages.lock().unwrap().push(message.to_json());
            let JsonRpcMessage::Request { id, method, params } = message else {
                return;
            };
            let id = id.clone();
            let method = method.clone();
            let params = params.clone();
            let transport = transport.clone();
            let handlers = handlers.clone();
            let float_id_methods = float_id_methods.clone();
            tokio::spawn(async move {
                let handler = handlers.lock().unwrap().get(&method).cloned();
                let response = match handler {
                    Some(handler) => match handler(params).await {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err(error) => match error {
                            McpError::Rpc { code, message, data } => {
                                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message, "data": data}})
                            }
                            other => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": other.to_string()}}),
                        },
                    },
                    None => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": format!("Method not found: {method}")},
                    }),
                };
                let mut response = response;
                if float_id_methods.lock().unwrap().contains(&method)
                    && let Some(number) = response.get("id").and_then(Value::as_f64)
                {
                    response["id"] = Value::from(number);
                }
                let _ = transport.send(response).await;
            });
        }))
    };
    server_transport.start().await.unwrap();
    let server = TestServer {
        transport: server_transport,
        messages,
        handlers,
        float_id_methods,
        _subscription: subscription,
    };
    server.set_handler(
        "initialize",
        ok(|_| {
            json!({
                "protocolVersion": LATEST_PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "test-server", "version": "1.0.0"},
                "instructions": "Use test tools.",
            })
        }),
    );
    (client_transport, server)
}

async fn connect() -> (Arc<McpClient>, TestServer) {
    let (client_transport, server) = create_server().await;
    let client = McpClient::new(McpClientOptions::new("test-client", "2.0.0"));
    client.connect(client_transport).await.unwrap();
    (client, server)
}

/// v0.1.6 review P3: a server answering with `1.0` must settle the request
/// sent with id `1` (upstream compares JS numbers).
#[tokio::test]
async fn numeric_response_ids_match_by_value() {
    let (client, server) = connect().await;
    server.set_handler("tools/echo", ok(|_| json!({"ok": true})));
    server.set_float_id("tools/echo");
    let result = client
        .request("tools/echo", None, McpRequestOptions::default())
        .await
        .expect("1.0 must match the pending request id 1");
    assert_eq!(result, json!({"ok": true}));
    client.close().await.unwrap();
}

#[tokio::test]
async fn initializes_the_connection_before_exposing_server_information() {
    let (client, server) = connect().await;
    assert_eq!(client.connection_state(), rpi_mcp::ClientState::Connected);
    assert_eq!(
        client.protocol_version().as_deref(),
        Some(LATEST_PROTOCOL_VERSION)
    );
    let info = client.server_info().unwrap();
    assert_eq!(info.name, "test-server");
    assert_eq!(client.instructions().as_deref(), Some("Use test tools."));
    assert_eq!(
        server.messages(),
        vec![
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": LATEST_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "test-client", "version": "2.0.0"},
                },
            }),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        ]
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn paginates_tools_and_preserves_definitions() {
    let (client, server) = connect().await;
    server.set_handler(
        "tools/list",
        ok(|params| {
            let cursor = params.get("cursor").and_then(Value::as_str);
            if cursor.is_none() {
                json!({
                    "tools": [{"name": "search", "description": "Search", "inputSchema": {"type": "object"}}],
                    "nextCursor": "page-2",
                })
            } else {
                json!({
                    "tools": [{
                        "name": "read",
                        "inputSchema": {"type": "object"},
                        "outputSchema": {"type": "object"},
                        "annotations": {"readOnlyHint": true},
                    }],
                    "nextCursor": "",
                })
            }
        }),
    );
    let tools = client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].name, "search");
    assert_eq!(tools[0].description.as_deref(), Some("Search"));
    assert_eq!(tools[1].name, "read");
    assert_eq!(
        tools[1].annotations.as_ref().unwrap().read_only_hint,
        Some(true)
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn lists_and_reads_resources() {
    let (client, server) = connect().await;
    server.set_handler(
        "resources/list",
        ok(|params| {
            if params.get("cursor").is_none() {
                json!({"resources": [{"uri": "file:///a", "name": "a", "mimeType": "text/plain"}], "nextCursor": "2"})
            } else {
                json!({"resources": [{"uri": "file:///b"}]})
            }
        }),
    );
    server.set_handler(
        "resources/templates/list",
        ok(|_| json!({"resourceTemplates": [{"uriTemplate": "repo://{owner}/{repo}", "name": "repo"}]})),
    );
    server.set_handler(
        "resources/read",
        ok(|params| json!({"contents": [{"uri": params.get("uri").cloned().unwrap_or(Value::Null), "text": "hello"}]})),
    );
    let resources = client
        .list_resources(McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[1].name, "file:///b");
    let templates = client
        .list_resource_templates(McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(templates[0].uri_template, "repo://{owner}/{repo}");
    let (page, next) = client
        .list_resources_page(None, McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(next.as_deref(), Some("2"));
    let (page, next) = client
        .list_resources_page(Some("2".to_owned()), McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert!(next.is_none());
    let read = client
        .read_resource("file:///a", McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(read["contents"][0]["text"], "hello");

    server.set_handler(
        "resources/read",
        ok(|_| json!({"contents": [{"uri": "file:///a"}]})),
    );
    assert!(
        client
            .read_resource("file:///a", McpRequestOptions::default())
            .await
            .is_err()
    );
    server.set_handler(
        "resources/list",
        ok(|_| json!({"resources": [{"name": "no uri"}]})),
    );
    assert!(
        client
            .list_resources(McpRequestOptions::default())
            .await
            .is_err()
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn returns_structured_tool_content_and_surfaces_json_rpc_errors() {
    let (client, server) = connect().await;
    server.set_handler(
        "tools/call",
        handler(|params| {
            Box::pin(async move {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if name == "fail" {
                    return Err(McpError::Rpc {
                        code: 1234,
                        message: "tool failed".to_owned(),
                        data: Some(json!({"retryable": false})),
                    });
                }
                let count = params
                    .get("arguments")
                    .and_then(|args| args.get("count"))
                    .cloned()
                    .unwrap_or(Value::Null);
                Ok(json!({
                    "content": [{"type": "text", "text": "ok"}],
                    "structuredContent": {"count": count},
                }))
            })
        }),
    );
    let result = client
        .call_tool(
            "count",
            Some(json!({"count": 3})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.content[0]["text"], "ok");
    assert_eq!(result.structured_content, Some(json!({"count": 3})));
    let error = client
        .call_tool("fail", None, McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.rpc_code(), Some(1234));
    assert_eq!(error.rpc_data(), Some(&json!({"retryable": false})));
    client.close().await.unwrap();
}

#[tokio::test]
async fn renews_the_timeout_on_progress() {
    let (client, server) = connect().await;
    let progress_calls = Arc::new(Mutex::new(Vec::new()));
    server.set_handler(
        "tools/call",
        handler({
            let server = server.transport.clone();
            move |params| {
                let server = server.clone();
                Box::pin(async move {
                    let token = params
                        .get("_meta")
                        .and_then(|meta| meta.get("progressToken"))
                        .cloned();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let _ = server
                            .send(json!({
                                "jsonrpc": "2.0",
                                "method": "notifications/progress",
                                "params": {"progressToken": token, "progress": 1, "total": 2},
                            }))
                            .await;
                    });
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    Ok(json!({"content": [{"type": "text", "text": "done"}]}))
                })
            }
        }),
    );
    let progress = progress_calls.clone();
    let result = client.call_tool(
        "slow",
        None,
        McpRequestOptions {
            // Rearmed by the progress notification at t=150ms; the handler
            // finishes at t=400ms, so the call succeeds only when rearmed.
            timeout_ms: Some(300),
            on_progress: Some(Arc::new(move |notification| {
                progress.lock().unwrap().push(notification.progress);
            })),
            ..Default::default()
        },
    );
    let result = tokio::time::timeout(Duration::from_secs(5), result)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.content[0]["text"], "done");
    assert_eq!(progress_calls.lock().unwrap().as_slice(), &[1.0]);
    client.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancels_aborted_and_timed_out_requests() {
    let (client, server) = connect().await;
    server.set_handler("tools/call", handler(|_| Box::pin(std::future::pending())));
    let signal = tokio_util::sync::CancellationToken::new();
    let aborted = {
        let client = client.clone();
        let signal = signal.clone();
        tokio::spawn(async move {
            client
                .call_tool(
                    "wait",
                    None,
                    McpRequestOptions {
                        signal: Some(signal),
                        ..Default::default()
                    },
                )
                .await
        })
    };
    // Let the request register and send before aborting (the future is lazy
    // in Rust, unlike the upstream call).
    for _ in 0..100 {
        if server
            .messages()
            .iter()
            .any(|message| message.get("method").and_then(Value::as_str) == Some("tools/call"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    signal.cancel();
    let error = aborted.await.unwrap().unwrap_err();
    assert!(matches!(error, McpError::Aborted), "{error:?}");
    let mut cancelled = false;
    for _ in 0..100 {
        if server.messages().iter().any(|message| {
            message.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
                && message["params"]["requestId"] == 2
        }) {
            cancelled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(cancelled, "{:?}", server.messages());

    let error = client
        .call_tool(
            "wait",
            None,
            McpRequestOptions {
                timeout_ms: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "{error:?}");
    client.close().await.unwrap();
}

#[tokio::test]
async fn reports_transport_errors_without_failing_pending_requests() {
    let (client_transport, server) = create_server().await;
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    client.connect(client_transport.clone()).await.unwrap();
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let errors = errors.clone();
        client.on_error(Arc::new(move |error| {
            errors.lock().unwrap().push(error.to_string());
        }));
    }
    server.set_handler(
        "tools/call",
        handler(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(json!({"content": []}))
            })
        }),
    );
    let call = client.call_tool("wait", None, McpRequestOptions::default());
    tokio::task::yield_now().await;
    client_transport.emit_error_for_test(McpTransportError::Other("stray log line".to_owned()));
    let result = call.await.unwrap();
    assert!(result.content.is_empty());
    assert_eq!(
        errors.lock().unwrap().as_slice(),
        &["stray log line".to_owned()]
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn accepts_servers_that_answer_with_an_older_protocol_version() {
    let (client_transport, server) = create_server().await;
    server.set_handler(
        "initialize",
        ok(|_| {
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "serverInfo": {"name": "old-server", "version": "0.1.0"},
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    client.connect(client_transport).await.unwrap();
    assert_eq!(client.protocol_version().as_deref(), Some("2024-11-05"));
    client.close().await.unwrap();

    let (client_transport, server) = create_server().await;
    server.set_handler(
        "initialize",
        ok(|_| {
            json!({
                "protocolVersion": "1999-01-01",
                "capabilities": {},
                "serverInfo": {"name": "ancient-server", "version": "0.1.0"},
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    let error = client.connect(client_transport).await.unwrap_err();
    assert!(
        error.to_string().contains("unsupported protocol version"),
        "{error}"
    );
    assert_eq!(client.connection_state(), rpi_mcp::ClientState::Closed);
}

#[tokio::test]
async fn defaults_missing_tool_result_content_to_an_empty_list() {
    let (client, server) = connect().await;
    server.set_handler(
        "tools/call",
        ok(|_| json!({"structuredContent": {"ok": true}})),
    );
    let result = client
        .call_tool("structured", None, McpRequestOptions::default())
        .await
        .unwrap();
    assert!(result.content.is_empty());
    server.set_handler("tools/call", ok(|_| json!({"content": "not a list"})));
    assert!(
        client
            .call_tool("broken", None, McpRequestOptions::default())
            .await
            .is_err()
    );
    client.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn does_not_send_notifications_cancelled_for_a_timed_out_initialize() {
    let (client_transport, server) = create_server().await;
    server.set_handler("initialize", handler(|_| Box::pin(std::future::pending())));
    let client = McpClient::new(McpClientOptions {
        request_timeout_ms: Some(5),
        ..McpClientOptions::new("test-client", "1.0.0")
    });
    let error = client.connect(client_transport).await.unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "{error:?}");
    tokio::task::yield_now().await;
    assert!(
        !server
            .messages()
            .iter()
            .any(|message| message.get("method").and_then(Value::as_str)
                == Some("notifications/cancelled"))
    );
}

#[tokio::test]
async fn notifies_close_listeners_once_when_the_transport_drops() {
    let (client, server) = connect().await;
    let closed = Arc::new(Mutex::new(0usize));
    {
        let closed = closed.clone();
        client.on_close(Arc::new(move || {
            *closed.lock().unwrap() += 1;
        }));
    }
    server.set_handler("tools/call", handler(|_| Box::pin(std::future::pending())));
    let pending = client.call_tool("wait", None, McpRequestOptions::default());
    tokio::task::yield_now().await;
    server.transport.close().await.unwrap();
    let error = pending.await.unwrap_err();
    assert!(
        error.to_string().contains("MCP connection closed"),
        "{error}"
    );
    assert_eq!(client.connection_state(), rpi_mcp::ClientState::Closed);
    client.close().await.unwrap();
    assert_eq!(*closed.lock().unwrap(), 1);
}

#[tokio::test]
async fn answers_roots_list_and_dispatches_notifications() {
    let (client_transport, server) = create_server().await;
    let client = McpClient::new(McpClientOptions {
        roots: vec![rpi_mcp::Root {
            uri: "file:///workspace".to_owned(),
            name: Some("workspace".to_owned()),
        }],
        ..McpClientOptions::new("test-client", "1.0.0")
    });
    client.connect(client_transport).await.unwrap();
    let changed = Arc::new(Mutex::new(0usize));
    {
        let changed = changed.clone();
        client.on_notification(
            "notifications/tools/list_changed",
            Arc::new(move |_| {
                *changed.lock().unwrap() += 1;
            }),
        );
    }
    server
        .transport
        .send(json!({"jsonrpc": "2.0", "id": "roots", "method": "roots/list"}))
        .await
        .unwrap();
    server
        .transport
        .send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}))
        .await
        .unwrap();
    let mut responded = false;
    for _ in 0..100 {
        responded = server.messages().iter().any(|message| {
            message.get("id").and_then(Value::as_str) == Some("roots")
                && message["result"]["roots"][0]["uri"] == "file:///workspace"
        });
        if responded && *changed.lock().unwrap() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(responded, "{:?}", server.messages());
    assert_eq!(*changed.lock().unwrap(), 1);
    client.close().await.unwrap();
}

// -- MCP 2026-07-28 stateless revision --------------------------------------

use rpi_mcp::{LoggingLevel, McpProtocolMode, STATELESS_PROTOCOL_VERSION, SubscriptionFilter};
use tokio_util::sync::CancellationToken;

type SentEntry = (String, Option<HashMap<String, String>>);

struct RecordingTransport {
    inner: Arc<InMemoryTransport>,
    sends_headers: bool,
    sent: Arc<Mutex<Vec<SentEntry>>>,
}

#[async_trait::async_trait]
impl McpTransport for RecordingTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        self.inner.start().await
    }

    async fn send(&self, message: Value) -> Result<(), McpTransportError> {
        self.send_with_options(message, Default::default()).await
    }

    async fn send_with_options(
        &self,
        message: Value,
        options: rpi_mcp::McpTransportSendOptions,
    ) -> Result<(), McpTransportError> {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            self.sent
                .lock()
                .unwrap()
                .push((method.to_owned(), options.headers.clone()));
        }
        self.inner.send_with_options(message, options).await
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        self.inner.close().await
    }

    fn events(&self) -> Arc<rpi_mcp::TransportEvents> {
        self.inner.events()
    }

    fn sends_headers(&self) -> bool {
        self.sends_headers
    }
}

struct StatelessSetup {
    client: Arc<McpClient>,
    server: TestServer,
    sent: Arc<Mutex<Vec<SentEntry>>>,
}

async fn create_stateless_server() -> (Arc<InMemoryTransport>, TestServer) {
    let (client_transport, server) = create_server().await;
    server.set_handler(
        "initialize",
        handler(|_| {
            Box::pin(async {
                Err(McpError::Rpc {
                    code: -32022,
                    message: "Unsupported protocol version: 2025-11-25".to_owned(),
                    data: Some(json!({
                        "supported": ["2026-07-28"],
                        "requested": "2025-11-25"
                    })),
                })
            })
        }),
    );
    server.set_handler(
        "server/discover",
        ok(|_| {
            json!({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "instructions": "Stateless tools.",
                "resultType": "complete",
                "_meta": {
                    "io.modelcontextprotocol/serverInfo": {
                        "name": "stateless-server",
                        "version": "3.0.0"
                    }
                }
            })
        }),
    );
    (client_transport, server)
}

async fn connect_stateless(
    protocol: Option<McpProtocolMode>,
    log_level: Option<LoggingLevel>,
    sends_headers: bool,
    capabilities: Option<Value>,
) -> StatelessSetup {
    let (client_transport, server) = create_stateless_server().await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport: Arc<dyn McpTransport> = Arc::new(RecordingTransport {
        inner: client_transport,
        sends_headers,
        sent: sent.clone(),
    });
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.roots = vec![rpi_mcp::Root {
        uri: "file:///workspace".to_owned(),
        name: Some("workspace".to_owned()),
    }];
    if let Some(protocol) = protocol {
        options.protocol = protocol;
    }
    options.log_level = log_level;
    if let Some(capabilities) = capabilities {
        options.capabilities = capabilities;
    }
    let client = McpClient::new(options);
    client.connect(transport).await.unwrap();
    StatelessSetup {
        client,
        server,
        sent,
    }
}

fn requests_of(server: &TestServer) -> Vec<Value> {
    server
        .messages()
        .into_iter()
        .filter(|message| message.get("method").is_some() && message.get("id").is_some())
        .collect()
}

fn stateless_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test-client", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": {"roots": {}}
    })
}

#[tokio::test]
async fn stateless_asks_with_discover_only_when_initialize_is_rejected() {
    let setup = connect_stateless(None, Some(LoggingLevel::Info), true, None).await;
    let client = &setup.client;
    assert_eq!(
        client.protocol_version().as_deref(),
        Some(STATELESS_PROTOCOL_VERSION)
    );
    let info = client.server_info().unwrap();
    assert_eq!(info.name, "stateless-server");
    assert_eq!(info.version, "3.0.0");
    assert_eq!(client.instructions().as_deref(), Some("Stateless tools."));
    setup
        .server
        .set_handler("tools/list", ok(|_| json!({"tools": []})));
    client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    let requests = requests_of(&setup.server);
    let methods: Vec<&str> = requests
        .iter()
        .filter_map(|request| request.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(methods, ["initialize", "server/discover", "tools/list"]);
    // No handshake notification; every request names the version, the
    // client, and the log level.
    assert_eq!(setup.server.messages().len(), requests.len());
    let meta = {
        let mut meta = stateless_meta();
        meta["io.modelcontextprotocol/logLevel"] = json!("info");
        meta
    };
    assert_eq!(requests[1]["params"], json!({"_meta": meta}));
    assert_eq!(requests[2]["params"], json!({"_meta": meta}));
    client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_pinned_mode_speaks_only_the_stateless_revision() {
    let setup = connect_stateless(Some(McpProtocolMode::Stateless20260728), None, true, None).await;
    assert_eq!(
        setup.client.protocol_version().as_deref(),
        Some(STATELESS_PROTOCOL_VERSION)
    );
    let methods: Vec<String> = requests_of(&setup.server)
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, ["server/discover"]);
    setup.client.close().await.unwrap();

    let legacy = create_server().await;
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.protocol = McpProtocolMode::Stateless20260728;
    let pinned = McpClient::new(options);
    let error = pinned.connect(legacy.0).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Method not found: server/discover"),
        "{error}"
    );
    let methods: Vec<String> = requests_of(&legacy.1)
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, ["server/discover"]);
}

#[tokio::test]
async fn stateless_reports_initialize_error_when_discover_fails_too() {
    let (client_transport, server) = create_server().await;
    server.set_handler(
        "initialize",
        handler(|_| {
            Box::pin(async {
                Err(McpError::Rpc {
                    code: -32600,
                    message: "bad initialize".to_owned(),
                    data: None,
                })
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    let error = client.connect(client_transport).await.unwrap_err();
    assert_eq!(error.to_string(), "bad initialize");
    assert!(error.is_initialize_rejected());
    let methods: Vec<String> = requests_of(&server)
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, ["initialize", "server/discover"]);

    // A server that ignores the request does not hold up the error longer
    // than the request timeout.
    let (client_transport, silent) = create_server().await;
    silent.set_handler(
        "initialize",
        handler(|_| {
            Box::pin(async {
                Err(McpError::Rpc {
                    code: -32600,
                    message: "bad initialize".to_owned(),
                    data: None,
                })
            })
        }),
    );
    silent.set_handler(
        "server/discover",
        handler(|_| Box::pin(std::future::pending())),
    );
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.request_timeout_ms = Some(20);
    let waiting = McpClient::new(options);
    let error = waiting.connect(client_transport).await.unwrap_err();
    assert_eq!(error.to_string(), "bad initialize");
}

#[tokio::test]
async fn stateless_discover_when_initialize_is_answered_with_the_stateless_revision() {
    let (client_transport, server) = create_server().await;
    server.set_handler(
        "initialize",
        ok(|_| {
            json!({
                "protocolVersion": "2026-07-28",
                "capabilities": {},
                "serverInfo": {"name": "stateless-server", "version": "3.0.0"}
            })
        }),
    );
    server.set_handler(
        "server/discover",
        ok(|_| {
            json!({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}}
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    client.connect(client_transport).await.unwrap();
    assert_eq!(
        client.protocol_version().as_deref(),
        Some(STATELESS_PROTOCOL_VERSION)
    );
    let methods: Vec<String> = server
        .messages()
        .iter()
        .filter_map(|message| message["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, ["initialize", "server/discover"]);
    client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_reports_discover_error_when_rejection_proved_stateless() {
    let (client_transport, server) = create_stateless_server().await;
    server.set_handler(
        "server/discover",
        handler(|_| {
            Box::pin(async {
                Err(McpError::Rpc {
                    code: -32021,
                    message: "Missing required client capability: elicitation".to_owned(),
                    data: None,
                })
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    let error = client.connect(client_transport).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Missing required client capability: elicitation"
    );
    assert!(error.is_initialize_rejected());
}

#[tokio::test]
async fn stateless_reports_initialize_rejection_when_server_is_gone_after_it() {
    let (client_transport, server) = create_stateless_server().await;
    let server_transport = server.transport.clone();
    server.set_handler(
        "server/discover",
        handler(move |_| {
            let transport = server_transport.clone();
            Box::pin(async move {
                let _ = transport.close().await;
                std::future::pending().await
            })
        }),
    );
    let client = McpClient::new(McpClientOptions::new("test-client", "1.0.0"));
    let error = client.connect(client_transport).await.unwrap_err();
    assert!(error.is_initialize_rejected(), "{error:?}");
    assert_eq!(
        error.to_string(),
        "Unsupported protocol version: 2025-11-25"
    );
    assert!(matches!(
        error.initialize_rejected_discover_error(),
        Some(McpError::ConnectionClosed(_))
    ));
}

#[tokio::test]
async fn stateless_bounds_the_connecting_request_with_connect_timeout() {
    let (client_transport, server) = create_stateless_server().await;
    server.set_handler(
        "server/discover",
        handler(|_| Box::pin(std::future::pending())),
    );
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.protocol = McpProtocolMode::Stateless20260728;
    options.request_timeout_ms = Some(60_000);
    options.connect_timeout_ms = Some(20);
    let client = McpClient::new(options);
    let error = client.connect(client_transport).await.unwrap_err();
    assert_eq!(error.to_string(), "MCP request timed out after 20ms");
}

#[tokio::test]
async fn stateless_does_not_discover_when_initialize_fails_without_an_answer() {
    let (client_transport, server) = create_server().await;
    server.set_handler("initialize", handler(|_| Box::pin(std::future::pending())));
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.request_timeout_ms = Some(5);
    let client = McpClient::new(options);
    let error = client.connect(client_transport).await.unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "{error:?}");
    let methods: Vec<String> = requests_of(&server)
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(methods, ["initialize"]);
}

#[tokio::test]
async fn stateless_rejects_a_discover_result_without_this_clients_version() {
    let (client_transport, server) = create_stateless_server().await;
    server.set_handler(
        "server/discover",
        ok(|_| json!({"supportedVersions": ["2027-01-01"], "capabilities": {}})),
    );
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.protocol = McpProtocolMode::Stateless20260728;
    let client = McpClient::new(options);
    let error = client.connect(client_transport).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP server supports none of this client's protocol versions: 2027-01-01"
    );
}

#[tokio::test]
async fn stateless_answers_input_requests_and_resends_until_complete() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "tools/call",
        ok(|params| {
            if params.get("requestState").is_none() {
                json!({
                    "resultType": "input_required",
                    "inputRequests": {"roots": {"method": "roots/list"}},
                    "requestState": "state-1"
                })
            } else {
                json!({
                    "resultType": "complete",
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&params["inputResponses"]).unwrap()
                    }]
                })
            }
        }),
    );
    let result = setup
        .client
        .call_tool(
            "needs-roots",
            Some(json!({"a": 1})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.content[0]["text"],
        serde_json::to_string(&json!({
            "roots": {"roots": [{"uri": "file:///workspace", "name": "workspace"}]}
        }))
        .unwrap()
    );
    let calls: Vec<Value> = requests_of(&setup.server)
        .into_iter()
        .filter(|request| request["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0]["params"],
        json!({"name": "needs-roots", "arguments": {"a": 1}, "_meta": stateless_meta()})
    );
    assert_eq!(
        calls[1]["params"],
        json!({
            "name": "needs-roots",
            "arguments": {"a": 1},
            "inputResponses": {"roots": {"roots": [{"uri": "file:///workspace", "name": "workspace"}]}},
            "requestState": "state-1",
            "_meta": stateless_meta()
        })
    );
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_fails_requests_that_ask_for_unsupported_input_or_never_complete() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "tools/call",
        ok(|params| {
            if params.get("name").and_then(Value::as_str) == Some("form") {
                json!({
                    "resultType": "input_required",
                    "inputRequests": {"form": {"method": "elicitation/create", "params": {}}}
                })
            } else {
                json!({"resultType": "input_required", "requestState": "again"})
            }
        }),
    );
    let error = setup
        .client
        .call_tool("form", None, McpRequestOptions::default())
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains(
            "MCP server asked for input this client does not provide: elicitation/create"
        ),
        "{error}"
    );
    let error = setup
        .client
        .call_tool("loop", None, McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP tools/call still asks for input after 16 rounds"
    );
    setup.server.set_handler(
        "tools/list",
        ok(|_| json!({"resultType": "input_required", "requestState": "x"})),
    );
    let error = setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP tools/list result asks for input, which it may not"
    );
    setup.server.set_handler(
        "tools/list",
        ok(|_| json!({"resultType": "task", "tools": []})),
    );
    let error = setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported MCP tools/list result type: task"
    );
    setup
        .server
        .set_handler("tools/list", ok(|_| json!({"resultType": 1, "tools": []})));
    let error = setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported MCP tools/list result type: 1"
    );
    setup.server.set_handler(
        "tools/call",
        ok(|_| json!({"resultType": "upload_required", "uploads": [], "requestState": "s"})),
    );
    let error = setup
        .client
        .call_tool("upload", None, McpRequestOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Unsupported MCP tools/call result type: upload_required"
    );
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_declares_extensions_and_reads_the_servers() {
    let extensions = json!({"io.modelcontextprotocol/files": {"upload": {}}});
    let setup = connect_stateless(None, None, true, Some(json!({"extensions": extensions}))).await;
    setup
        .server
        .set_handler("tools/list", ok(|_| json!({"tools": []})));
    setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    let last = requests_of(&setup.server).pop().unwrap();
    assert_eq!(
        last["params"],
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "test-client", "version": "1.0.0"},
            "io.modelcontextprotocol/clientCapabilities": {"extensions": extensions, "roots": {}}
        }})
    );
    setup.client.close().await.unwrap();

    let (client_transport, server) = create_stateless_server().await;
    server.set_handler(
        "server/discover",
        ok(|_| {
            json!({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {
                    "tools": {},
                    "extensions": {"io.modelcontextprotocol/files": {"maxInlineBytes": 1024}}
                }
            })
        }),
    );
    let mut options = McpClientOptions::new("test-client", "1.0.0");
    options.protocol = McpProtocolMode::Stateless20260728;
    let client = McpClient::new(options);
    client.connect(client_transport).await.unwrap();
    assert_eq!(
        client
            .server_capabilities()
            .and_then(|capabilities| capabilities.extensions)
            .and_then(
                |extensions| extensions["io.modelcontextprotocol/files"]["maxInlineBytes"].as_i64()
            ),
        Some(1024)
    );
    client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_answers_extension_results_and_resends_the_same_request() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "tools/list",
        ok(|_| {
            json!({"tools": [{
                "name": "save",
                "inputSchema": {
                    "type": "object",
                    "properties": {"folder": {"type": "string", "x-mcp-header": "Folder"}}
                }
            }]})
        }),
    );
    setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    let upload = json!({
        "resultType": "upload_required",
        "uploads": [{"fileId": "f1"}],
        "requestState": "uploaded"
    });
    let upload_for_handler = upload.clone();
    setup.server.set_handler(
        "tools/call",
        handler(move |params| {
            let upload = upload_for_handler.clone();
            Box::pin(async move {
                if params.get("requestState").is_none() {
                    return Ok(upload);
                }
                if params["requestState"] == "uploaded" {
                    return Ok(json!({
                        "resultType": "input_required",
                        "inputRequests": {"roots": {"method": "roots/list"}},
                        "requestState": "r"
                    }));
                }
                Ok(json!({"content": [{"type": "text", "text": "saved"}]}))
            })
        }),
    );
    let args = json!({"folder": "docs", "file": {"id": "f1", "mimeType": "text/plain", "size": 3}});
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_handler = seen.clone();
    let result = setup
        .client
        .call_tool(
            "save",
            Some(args.clone()),
            McpRequestOptions {
                on_extension_result: Some(Arc::new(move |extension_result, _signal| {
                    let seen = seen_handler.clone();
                    Box::pin(async move {
                        seen.lock().unwrap().push(extension_result);
                        Ok("uploaded".to_owned())
                    })
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.content[0]["text"], "saved");
    assert_eq!(*seen.lock().unwrap(), vec![upload]);
    let calls: Vec<Value> = requests_of(&setup.server)
        .into_iter()
        .filter(|request| request["method"] == "tools/call")
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[0]["params"],
        json!({"name": "save", "arguments": args, "_meta": stateless_meta()})
    );
    assert_eq!(
        calls[1]["params"],
        json!({
            "name": "save",
            "arguments": args,
            "requestState": "uploaded",
            "_meta": stateless_meta()
        })
    );
    assert_eq!(
        calls[2]["params"],
        json!({
            "name": "save",
            "arguments": args,
            "inputResponses": {"roots": {"roots": [{"uri": "file:///workspace", "name": "workspace"}]}},
            "requestState": "r",
            "_meta": stateless_meta()
        })
    );
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert_ne!(calls[1]["id"], calls[2]["id"]);
    let headers: Vec<Option<HashMap<String, String>>> = setup
        .sent
        .lock()
        .unwrap()
        .iter()
        .rev()
        .take(3)
        .map(|(_, headers)| headers.clone())
        .collect();
    let expected = Some(HashMap::from([(
        "Mcp-Param-Folder".to_owned(),
        "docs".to_owned(),
    )]));
    assert_eq!(headers, vec![expected.clone(), expected.clone(), expected]);
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_does_not_resend_when_the_handler_or_next_attempt_fails() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "tools/call",
        handler(|params| {
            Box::pin(async move {
                if params.get("requestState").is_none() {
                    Ok(json!({
                        "resultType": "upload_required",
                        "uploads": [],
                        "requestState": "s"
                    }))
                } else {
                    std::future::pending().await
                }
            })
        }),
    );
    let tool_calls = || {
        requests_of(&setup.server)
            .into_iter()
            .filter(|request| request["method"] == "tools/call")
            .count()
    };
    let error = setup
        .client
        .call_tool(
            "save",
            Some(json!({})),
            McpRequestOptions {
                on_extension_result: Some(Arc::new(|_result, _signal| {
                    Box::pin(async { Err(McpError::Transport("upload failed".to_owned())) })
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "upload failed");
    assert_eq!(tool_calls(), 1);

    let error = setup
        .client
        .call_tool(
            "save",
            Some(json!({})),
            McpRequestOptions {
                timeout_ms: Some(20),
                on_extension_result: Some(Arc::new(|_result, _signal| {
                    Box::pin(async { Ok("s".to_owned()) })
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "{error:?}");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(tool_calls(), 3);
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_mirrors_x_mcp_header_arguments_and_excludes_invalid_tools() {
    let setup = connect_stateless(None, None, true, None).await;
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let errors = errors.clone();
        setup.client.on_error(Arc::new(move |error| {
            errors.lock().unwrap().push(error.to_string());
        }));
    }
    setup.server.set_handler(
        "tools/list",
        ok(|_| {
            json!({"tools": [
                {
                    "name": "deploy",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"region": {"type": "string", "x-mcp-header": "Region"}}
                    }
                },
                {
                    "name": "broken",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"data": {"type": "object", "x-mcp-header": "Data"}}
                    }
                }
            ]})
        }),
    );
    let tools = setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["deploy"]
    );
    assert_eq!(
        *errors.lock().unwrap(),
        vec![
            "Excluded MCP tool \"broken\": x-mcp-header \"Data\" must be on a string, integer, or boolean property"
                .to_owned()
        ]
    );
    setup
        .server
        .set_handler("tools/call", ok(|_| json!({"content": []})));
    setup
        .client
        .call_tool(
            "deploy",
            Some(json!({"region": "us-west1"})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap();
    let last = setup.sent.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.0, "tools/call");
    assert_eq!(
        last.1,
        Some(HashMap::from([(
            "Mcp-Param-Region".to_owned(),
            "us-west1".to_owned()
        )]))
    );
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_keeps_invalid_header_tools_on_transports_without_headers() {
    let setup = connect_stateless(None, None, false, None).await;
    setup.server.set_handler(
        "tools/list",
        ok(|_| {
            json!({"tools": [{
                "name": "broken",
                "inputSchema": {
                    "type": "object",
                    "properties": {"data": {"type": "object", "x-mcp-header": "Data"}}
                }
            }]})
        }),
    );
    let tools = setup
        .client
        .list_tools(McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    setup
        .server
        .set_handler("tools/call", ok(|_| json!({"content": []})));
    setup
        .client
        .call_tool(
            "broken",
            Some(json!({"data": {}})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap();
    let last = setup.sent.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.0, "tools/call");
    assert_eq!(last.1, None);
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_pings_with_server_discover() {
    let setup = connect_stateless(None, None, true, None).await;
    setup
        .client
        .ping(McpRequestOptions::default())
        .await
        .unwrap();
    let last = requests_of(&setup.server).pop().unwrap();
    assert_eq!(last["method"], "server/discover");
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_lists_tools_again_and_retries_once_on_header_mismatch() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "tools/list",
        ok(|_| {
            json!({"tools": [{
                "name": "deploy",
                "inputSchema": {
                    "type": "object",
                    "properties": {"region": {"type": "string", "x-mcp-header": "Region"}}
                }
            }]})
        }),
    );
    let calls = Arc::new(Mutex::new(0usize));
    let calls_for_handler = calls.clone();
    setup.server.set_handler(
        "tools/call",
        handler(move |_| {
            let calls = calls_for_handler.clone();
            Box::pin(async move {
                let mut count = calls.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    return Err(McpError::Rpc {
                        code: -32020,
                        message: "Header mismatch: Mcp-Param-Region".to_owned(),
                        data: None,
                    });
                }
                Ok(json!({"content": [{"type": "text", "text": "ok"}]}))
            })
        }),
    );
    // Called before the tools were listed: no bindings yet.
    let result = setup
        .client
        .call_tool(
            "deploy",
            Some(json!({"region": "eu"})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.content[0]["text"], "ok");
    let sent = setup.sent.lock().unwrap().clone();
    let tail: Vec<_> = sent.iter().rev().take(3).cloned().collect();
    let tail: Vec<_> = tail.into_iter().rev().collect();
    assert_eq!(
        tail,
        vec![
            ("tools/call".to_owned(), None),
            ("tools/list".to_owned(), None),
            (
                "tools/call".to_owned(),
                Some(HashMap::from([(
                    "Mcp-Param-Region".to_owned(),
                    "eu".to_owned()
                )]))
            ),
        ]
    );
    setup.server.set_handler(
        "tools/call",
        handler(|_| {
            Box::pin(async {
                Err(McpError::Rpc {
                    code: -32020,
                    message: "Header mismatch".to_owned(),
                    data: None,
                })
            })
        }),
    );
    let error = setup
        .client
        .call_tool(
            "deploy",
            Some(json!({"region": "eu"})),
            McpRequestOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Header mismatch");
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_subscription_stream_delivers_notifications_and_closes() {
    let setup = connect_stateless(None, None, true, None).await;
    let listens: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    setup.server.set_handler(
        "subscriptions/listen",
        handler(|_| Box::pin(std::future::pending())),
    );
    let _ack_subscription = {
        let transport = setup.server.transport.clone();
        let listens = listens.clone();
        setup
            .server
            .transport
            .events()
            .on_message(Arc::new(move |message: &JsonRpcMessage| {
                let JsonRpcMessage::Request { id, method, params } = message else {
                    return;
                };
                if method != "subscriptions/listen" {
                    return;
                }
                listens.lock().unwrap().push(params.clone());
                let transport = transport.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = transport
                        .send(json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/subscriptions/acknowledged",
                            "params": {
                                "_meta": {"io.modelcontextprotocol/subscriptionId": id},
                                "notifications": {"toolsListChanged": true, "bogus": 1}
                            }
                        }))
                        .await;
                });
            }))
    };
    let changed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let changed = changed.clone();
        setup.client.on_notification(
            "notifications/tools/list_changed",
            Arc::new(move |params| changed.lock().unwrap().push(params.clone())),
        );
    }
    let subscription = setup
        .client
        .listen(
            SubscriptionFilter {
                tools_list_changed: Some(true),
                prompts_list_changed: Some(true),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        subscription.notifications,
        SubscriptionFilter {
            tools_list_changed: Some(true),
            ..Default::default()
        }
    );
    assert_eq!(
        listens.lock().unwrap()[0],
        json!({
            "notifications": {"toolsListChanged": true, "promptsListChanged": true},
            "_meta": stateless_meta()
        })
    );
    let listen_id = requests_of(&setup.server)
        .into_iter()
        .find(|request| request["method"] == "subscriptions/listen")
        .unwrap()["id"]
        .clone();
    let meta = json!({"io.modelcontextprotocol/subscriptionId": listen_id});
    setup
        .server
        .transport
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
            "params": {"_meta": meta}
        }))
        .await
        .unwrap();
    for _ in 0..100 {
        if changed.lock().unwrap().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(changed.lock().unwrap()[0], json!({"_meta": meta}));
    subscription.close();
    subscription.closed().await.unwrap();
    for _ in 0..100 {
        if setup.server.messages().iter().any(|message| {
            message["method"] == "notifications/cancelled"
                && message["params"]["requestId"] == listen_id
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(setup.server.messages().iter().any(|message| {
        message["method"] == "notifications/cancelled"
            && message["params"]["requestId"] == listen_id
    }));
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_subscription_ends_when_server_ends_it() {
    let setup = connect_stateless(None, None, true, None).await;
    let listens: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    setup.server.set_handler(
        "subscriptions/listen",
        handler(|_| Box::pin(std::future::pending())),
    );
    let _ack_subscription = {
        let transport = setup.server.transport.clone();
        let listens = listens.clone();
        setup
            .server
            .transport
            .events()
            .on_message(Arc::new(move |message: &JsonRpcMessage| {
                let JsonRpcMessage::Request { id, method, .. } = message else {
                    return;
                };
                if method != "subscriptions/listen" {
                    return;
                }
                listens
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(id).unwrap());
                let transport = transport.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = transport
                        .send(json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/subscriptions/acknowledged",
                            "params": {
                                "_meta": {"io.modelcontextprotocol/subscriptionId": id},
                                "notifications": {"toolsListChanged": true}
                            }
                        }))
                        .await;
                });
            }))
    };
    let filter = SubscriptionFilter {
        tools_list_changed: Some(true),
        ..Default::default()
    };
    let first = setup.client.listen(filter.clone(), None).await.unwrap();
    let first_id = listens.lock().unwrap()[0].clone();
    setup
        .server
        .transport
        .send(json!({
            "jsonrpc": "2.0",
            "id": first_id,
            "result": {"resultType": "complete"}
        }))
        .await
        .unwrap();
    first.closed().await.unwrap();

    let second = setup.client.listen(filter, None).await.unwrap();
    let second_id = listens.lock().unwrap()[1].clone();
    setup
        .server
        .transport
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": second_id, "reason": "shutdown"}
        }))
        .await
        .unwrap();
    second.closed().await.unwrap();
    // The client does not cancel a subscription the server already ended.
    assert!(!setup.server.messages().iter().any(|message| {
        message["method"] == "notifications/cancelled"
            && message["params"]["requestId"] == second_id
    }));
    setup.client.close().await.unwrap();
}

#[tokio::test]
async fn stateless_subscription_fails_before_ack_or_when_connection_closes() {
    let setup = connect_stateless(None, None, true, None).await;
    setup.server.set_handler(
        "subscriptions/listen",
        ok(|_| json!({"resultType": "complete"})),
    );
    let error = setup
        .client
        .listen(
            SubscriptionFilter {
                tools_list_changed: Some(true),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "MCP subscription ended before the server acknowledged it"
    );

    let open = connect_stateless(None, None, true, None).await;
    let open_listens: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    open.server.set_handler(
        "subscriptions/listen",
        handler(|_| Box::pin(std::future::pending())),
    );
    let _ack_subscription = {
        let transport = open.server.transport.clone();
        let open_listens = open_listens.clone();
        open.server
            .transport
            .events()
            .on_message(Arc::new(move |message: &JsonRpcMessage| {
                let JsonRpcMessage::Request { id, method, .. } = message else {
                    return;
                };
                if method != "subscriptions/listen" {
                    return;
                }
                open_listens
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(id).unwrap());
                let transport = transport.clone();
                let id = id.clone();
                tokio::spawn(async move {
                    let _ = transport
                        .send(json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/subscriptions/acknowledged",
                            "params": {
                                "_meta": {"io.modelcontextprotocol/subscriptionId": id},
                                "notifications": {"toolsListChanged": true}
                            }
                        }))
                        .await;
                });
            }))
    };
    let subscription = open
        .client
        .listen(
            SubscriptionFilter {
                tools_list_changed: Some(true),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    open.server.transport.close().await.unwrap();
    let error = subscription.closed().await.unwrap_err();
    assert!(
        error.to_string().contains("MCP connection closed"),
        "{error}"
    );
    let _ = open.client.close().await;
}

#[tokio::test]
async fn stateless_listen_is_only_for_stateless_servers() {
    let (client, _server) = connect().await;
    let error = client
        .listen(
            SubscriptionFilter {
                tools_list_changed: Some(true),
                ..Default::default()
            },
            Some(CancellationToken::new()),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.to_string(),
        "subscriptions/listen needs a server on the stateless revision"
    );
    client.close().await.unwrap();
}
