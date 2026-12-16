//! `McpServerConnection` runtime tests (V16-08 FR-C): background connect,
//! tool listing, needs-auth marking, lazy reconnect after the transport
//! drops and read-only retry classification.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rpi::extensions::mcp::config::{
    McpScope, McpServerConfig, McpServerEntry, validate_mcp_server_config,
};
use rpi::extensions::mcp::oauth::McpOAuthCredentialStore;
use rpi::extensions::mcp::runtime::{
    McpServerConnection, McpServerConnectionOptions, McpTransportFactory, ServerState,
};
use rpi_mcp::protocol::McpError;
use rpi_mcp::transport::in_memory::{InMemoryTransport, create_in_memory_transport_pair};
use rpi_mcp::{ClientState, McpTransport, McpTransportError};
use serde_json::{Value, json};

/// A scripted in-memory MCP server: initialize, tools/list and echo
/// tools/call.
struct ScriptedServer {
    transport: Arc<InMemoryTransport>,
    _subscription: rpi_mcp::Unsubscribe,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl ScriptedServer {
    async fn start() -> Self {
        Self::start_with_capabilities(json!({"tools": {}})).await
    }

    async fn start_with_capabilities(capabilities: Value) -> Self {
        let (client, server) = create_in_memory_transport_pair();
        let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let subscription = {
            let transport = server.clone();
            let requests = requests.clone();
            let capabilities = capabilities.clone();
            server.events().on_message(Arc::new(move |message: &rpi_mcp::JsonRpcMessage| {
                requests.lock().unwrap().push(message.to_json());
                let rpi_mcp::JsonRpcMessage::Request { id, method, .. } = message else {
                    return;
                };
                let id = id.clone();
                let method = method.clone();
                let transport = transport.clone();
                let capabilities = capabilities.clone();
                tokio::spawn(async move {
                    let result = match method.as_str() {
                        "initialize" => json!({
                            "protocolVersion": "2025-11-25",
                            "capabilities": capabilities,
                            "serverInfo": {"name": "scripted", "version": "1.0.0"},
                        }),
                        "tools/list" => {
                            json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]})
                        }
                        "resources/list" => {
                            json!({"resources": [{"uri": "file:///x", "name": "x"}]})
                        }
                        "resources/templates/list" => json!({"resourceTemplates": []}),
                        "ping" => json!({}),
                        _ => json!({}),
                    };
                    let _ = transport
                        .send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        .await;
                });
            }))
        };
        server.start().await.unwrap();
        Self {
            // The factory hands the *client* half to the connection; the
            // server half stays here for scripting.
            transport: client,
            _subscription: subscription,
            requests,
        }
    }
}

fn stdio_entry(name: &str) -> McpServerEntry {
    McpServerEntry {
        name: name.to_owned(),
        config: validate_mcp_server_config(name, &json!({"command": "scripted"})).unwrap(),
        source: "test".to_owned(),
        scope: Some(McpScope::Global),
        override_path: None,
    }
}

fn http_entry(name: &str, url: &str) -> McpServerEntry {
    McpServerEntry {
        name: name.to_owned(),
        config: validate_mcp_server_config(name, &json!({"url": url})).unwrap(),
        source: "test".to_owned(),
        scope: Some(McpScope::Global),
        override_path: None,
    }
}

type TransportQueue = Arc<Mutex<VecDeque<Arc<dyn McpTransport>>>>;

fn queued_factory(transports: Vec<Arc<dyn McpTransport>>) -> (McpTransportFactory, TransportQueue) {
    let queue = Arc::new(Mutex::new(VecDeque::from(transports)));
    let factory: McpTransportFactory = {
        let queue = queue.clone();
        Arc::new(move |_entry, _cwd, _auth| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "no scripted transport left".to_owned())
        })
    };
    (factory, queue)
}

/// A transport whose `start` fails with 401.
struct AuthRequiredTransport;

#[async_trait::async_trait]
impl McpTransport for AuthRequiredTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        Err(McpTransportError::AuthRequired {
            www_authenticate: Some("Bearer".to_owned()),
            body: String::new(),
        })
    }

    async fn send(&self, _message: Value) -> Result<(), McpTransportError> {
        Err(McpTransportError::ConnectionClosed)
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        Ok(())
    }

    fn events(&self) -> Arc<rpi_mcp::TransportEvents> {
        Arc::new(rpi_mcp::TransportEvents::default())
    }
}

#[tokio::test]
async fn connects_lists_tools_and_closes() {
    let server = ScriptedServer::start().await;
    let (factory, _queue) = queued_factory(vec![server.transport.clone()]);
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: stdio_entry("scripted"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    assert_eq!(connection.state(), ServerState::Connecting);
    let client = connection.get_client().await.unwrap();
    assert_eq!(client.connection_state(), ClientState::Connected);
    assert_eq!(connection.state(), ServerState::Connected);
    assert_eq!(connection.tools().len(), 1);
    assert_eq!(connection.tools()[0].name, "echo");
    assert_eq!(connection.instructions(), None);
    // The runtime announced itself as `rpi` with a session root.
    let initialize = {
        let requests = server.requests.lock().unwrap();
        requests
            .iter()
            .find(|request| request.get("method").and_then(Value::as_str) == Some("initialize"))
            .cloned()
            .expect("initialize sent")
    };
    assert_eq!(initialize["params"]["clientInfo"]["name"], "rpi");
    assert!(
        initialize["params"]["clientInfo"]["version"]
            .as_str()
            .is_some_and(|version| !version.is_empty())
    );
    connection.close().await;
    assert_eq!(connection.state(), ServerState::Closed);
    assert!(connection.get_client().await.is_err());
}

/// #10526: connecting no longer lists resources; the connection only reports
/// whether the server offers them, and the resource tools list on demand.
#[tokio::test]
async fn reports_resources_without_listing_them_at_connect() {
    use rpi::extensions::mcp::resources::McpResourceServer;
    use rpi::extensions::mcp::runtime::McpServerConnectionHandle;

    let server =
        ScriptedServer::start_with_capabilities(json!({"tools": {}, "resources": {}})).await;
    let (factory, _queue) = queued_factory(vec![server.transport.clone()]);
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: stdio_entry("scripted"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    connection.get_client().await.unwrap();
    assert!(connection.has_resources());
    let list_requests = |requests: &[Value]| {
        requests
            .iter()
            .filter(|request| {
                matches!(
                    request.get("method").and_then(Value::as_str),
                    Some("resources/list" | "resources/templates/list")
                )
            })
            .count()
    };
    assert_eq!(
        list_requests(&server.requests.lock().unwrap()),
        0,
        "connecting must not list resources"
    );
    let handle = McpServerConnectionHandle(connection.clone());
    let resources = handle
        .all_resources(rpi_mcp::McpRequestOptions::default())
        .await
        .unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(
        list_requests(&server.requests.lock().unwrap()),
        1,
        "the resource tool lists on demand"
    );
    connection.close().await;
}

#[tokio::test]
async fn oauth_server_needing_sign_in_is_marked() {
    let (entry, factory) = {
        let entry = http_entry("remote", "https://mcp.example/mcp");
        let factory: McpTransportFactory = Arc::new(move |_entry, _cwd, _auth| {
            Ok(Arc::new(AuthRequiredTransport) as Arc<dyn McpTransport>)
        });
        (entry, factory)
    };
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry,
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    let error = match connection.get_client().await {
        Ok(_) => panic!("expected a sign-in error"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("requires sign-in"), "{error}");
    assert_eq!(connection.state(), ServerState::NeedsAuth);
    connection.close().await;
}

#[tokio::test]
async fn reconnects_lazily_after_the_transport_drops() {
    let first = ScriptedServer::start().await;
    let second = ScriptedServer::start().await;
    let (factory, queue) = queued_factory(vec![first.transport.clone(), second.transport.clone()]);
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: stdio_entry("scripted"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    connection.get_client().await.unwrap();
    assert_eq!(connection.state(), ServerState::Connected);
    // Dropping the server closes the client transport, which marks the
    // connection disconnected; the next call reconnects from the queue.
    first.transport.close().await.unwrap();
    for _ in 0..100 {
        if connection.state() == ServerState::Disconnected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(connection.state(), ServerState::Disconnected);
    let client = connection.get_client().await.unwrap();
    assert_eq!(client.connection_state(), ClientState::Connected);
    assert_eq!(connection.state(), ServerState::Connected);
    assert!(queue.lock().unwrap().is_empty(), "both transports used");
    connection.close().await;
}

#[tokio::test]
async fn non_oauth_auth_failure_is_a_connection_failure() {
    let factory: McpTransportFactory =
        Arc::new(
            |_entry, _cwd, _auth| Ok(Arc::new(AuthRequiredTransport) as Arc<dyn McpTransport>),
        );
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: stdio_entry("plain"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    let error = match connection.get_client().await {
        Ok(_) => panic!("expected a connection failure"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("failed to connect"), "{error}");
    assert_eq!(connection.state(), ServerState::Failed);
    assert!(connection.error().is_some());
    connection.close().await;
}

/// A transport whose `start` never finishes, to model a server that is
/// still connecting when the session shuts down (#10249).
struct HangingTransport {
    events: Arc<rpi_mcp::TransportEvents>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl McpTransport for HangingTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        std::future::pending::<()>().await;
        Ok(())
    }

    async fn send(&self, _message: Value) -> Result<(), McpTransportError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    fn events(&self) -> Arc<rpi_mcp::TransportEvents> {
        self.events.clone()
    }
}

/// #10249: `close()` aborts a connect that is still in progress, closes its
/// transport, and waits for the attempt to settle before returning.
#[tokio::test]
async fn close_aborts_a_connect_still_in_progress() {
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let transport_closed = closed.clone();
    let factory: McpTransportFactory = Arc::new(move |_entry, _cwd, _auth| {
        Ok(Arc::new(HangingTransport {
            events: Arc::new(rpi_mcp::TransportEvents::default()),
            closed: transport_closed.clone(),
        }) as Arc<dyn McpTransport>)
    });
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: http_entry("slow", "https://mcp.example/mcp"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    let connecting = {
        let connection = connection.clone();
        tokio::spawn(async move { connection.get_client().await })
    };
    // Let the connect attempt reach the hanging transport before closing.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), connection.close())
        .await
        .expect("close waits for the in-flight connect to settle");
    assert_eq!(connection.state(), ServerState::Closed);
    assert!(
        closed.load(std::sync::atomic::Ordering::SeqCst),
        "the in-flight transport was closed"
    );
    let result = connecting.await.unwrap();
    assert!(result.is_err(), "the aborted connect reports an error");
}

/// A transport whose `start` fails with a transient (network) error, so
/// `open()` enters its retry wait.
struct FlakyTransport;

#[async_trait::async_trait]
impl McpTransport for FlakyTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        Err(McpTransportError::Io("connection refused".to_owned()))
    }

    async fn send(&self, _message: Value) -> Result<(), McpTransportError> {
        Err(McpTransportError::ConnectionClosed)
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        Ok(())
    }

    fn events(&self) -> Arc<rpi_mcp::TransportEvents> {
        Arc::new(rpi_mcp::TransportEvents::default())
    }
}

/// #10249: `close()` interrupts the wait between HTTP connect retries
/// instead of waiting out the full retry schedule.
#[tokio::test]
async fn close_interrupts_the_retry_wait() {
    let factory: McpTransportFactory =
        Arc::new(|_entry, _cwd, _auth| Ok(Arc::new(FlakyTransport) as Arc<dyn McpTransport>));
    let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry: http_entry("flaky", "http://127.0.0.1:9/mcp"),
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log: None,
    }));
    let connecting = {
        let connection = connection.clone();
        tokio::spawn(async move { connection.get_client().await })
    };
    // Let the first attempt fail and the retry wait start (250 ms).
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let started = std::time::Instant::now();
    tokio::time::timeout(std::time::Duration::from_secs(2), connection.close())
        .await
        .expect("close returns during the retry wait");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "close must not wait out the retry schedule (took {:?})",
        started.elapsed()
    );
    assert_eq!(connection.state(), ServerState::Closed);
    assert!(connecting.await.unwrap().is_err());
}

/// The `McpServerConfig` shape used by the tests stays the same as the
/// validated runtime shape.
#[test]
fn test_entries_validate() {
    assert!(matches!(stdio_entry("x").config, McpServerConfig::Stdio(_)));
    assert!(matches!(
        http_entry("y", "https://x/mcp").config,
        McpServerConfig::Http(_)
    ));
}

/// Keeps the unused-import check honest for the sign-in error helper.
#[test]
fn authorization_error_classification() {
    assert!(McpError::AuthorizationRequired.is_authorization_required());
}

// -- V111-02 R2-M01: stateless MCP 2026-07-28 connections -------------------

struct StatelessFixture {
    client: Arc<InMemoryTransport>,
    server: Arc<InMemoryTransport>,
    _subscription: rpi_mcp::Unsubscribe,
}

async fn stateless_fixture(
    mode: &'static str,
    list_changed: bool,
    requests: Arc<Mutex<Vec<Value>>>,
) -> StatelessFixture {
    let (client, server) = create_in_memory_transport_pair();
    let rejected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let subscription = {
        let transport = server.clone();
        let rejected = rejected.clone();
        server
            .events()
            .on_message(Arc::new(move |message: &rpi_mcp::JsonRpcMessage| {
                let rpi_mcp::JsonRpcMessage::Request { id, method, .. } = message else {
                    return;
                };
                requests.lock().unwrap().push(message.to_json());
                let id = id.clone();
                let method = method.clone();
                let transport = transport.clone();
                let rejected = rejected.clone();
                tokio::spawn(async move {
                    if rejected.load(std::sync::atomic::Ordering::SeqCst) {
                        match mode {
                            "exit" => {
                                let _ = transport.close().await;
                                return;
                            }
                            "refuse" => {
                                let _ = transport
                                    .send(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": {
                                            "code": -32600,
                                            "message": "This connection serves the handshake protocol era"
                                        }
                                    }))
                                    .await;
                                return;
                            }
                            "ignore" => return,
                            _ => {}
                        }
                    }
                    let response = match method.as_str() {
                        "initialize" => {
                            rejected.store(true, std::sync::atomic::Ordering::SeqCst);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32022,
                                    "message": "Unsupported protocol version",
                                    "data": {"supported": ["2026-07-28"]}
                                }
                            })
                        }
                        "server/discover" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "supportedVersions": ["2026-07-28"],
                                "capabilities": {"tools": {"listChanged": list_changed}}
                            }
                        }),
                        "subscriptions/listen" => json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/subscriptions/acknowledged",
                            "params": {
                                "_meta": {"io.modelcontextprotocol/subscriptionId": id},
                                "notifications": {"toolsListChanged": true}
                            }
                        }),
                        "tools/list" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{"name": "echo", "inputSchema": {"type": "object"}}]
                            }
                        }),
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "resultType": "complete",
                                "content": [{"type": "text", "text": "ok"}]
                            }
                        }),
                    };
                    let _ = transport.send(response).await;
                });
            }))
    };
    server.start().await.unwrap();
    StatelessFixture {
        client,
        server,
        _subscription: subscription,
    }
}

fn connection_with(
    entry: McpServerEntry,
    factory: McpTransportFactory,
    log: Option<Arc<rpi::extensions::mcp::log::McpServerLog>>,
) -> Arc<McpServerConnection> {
    Arc::new(McpServerConnection::new(McpServerConnectionOptions {
        entry,
        cwd: "/tmp".to_owned(),
        create_transport: factory,
        credentials: Arc::new(McpOAuthCredentialStore::new(std::path::Path::new(
            "/tmp/rpi-mcp-test",
        ))),
        provider_token: None,
        on_tools: Arc::new(|_| {}),
        on_change: None,
        log,
    }))
}

fn methods(requests: &Arc<Mutex<Vec<Value>>>) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn stateless_restarts_a_stdio_server_once_when_initialize_is_rejected() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let first = stateless_fixture("exit", false, requests.clone()).await;
    let second = stateless_fixture("exit", false, requests.clone()).await;
    let (factory, queue) = queued_factory(vec![
        first.client.clone() as Arc<dyn McpTransport>,
        second.client.clone() as Arc<dyn McpTransport>,
    ]);
    let connection = connection_with(stdio_entry("fake"), factory, None);
    let client = connection.get_client().await.unwrap();
    assert_eq!(
        client.protocol_version().as_deref(),
        Some(rpi_mcp::STATELESS_PROTOCOL_VERSION)
    );
    assert_eq!(connection.tools().len(), 1);
    assert!(queue.lock().unwrap().is_empty(), "both transports used");
    assert_eq!(
        methods(&requests),
        [
            "initialize",
            "server/discover",
            "server/discover",
            "tools/list"
        ]
    );
    connection.close().await;
    drop((first, second));
}

#[tokio::test]
async fn stateless_restarts_a_stdio_server_when_it_refuses_stateless_requests_on_that_process() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let first = stateless_fixture("refuse", false, requests.clone()).await;
    let second = stateless_fixture("refuse", false, requests.clone()).await;
    let (factory, queue) = queued_factory(vec![
        first.client.clone() as Arc<dyn McpTransport>,
        second.client.clone() as Arc<dyn McpTransport>,
    ]);
    let connection = connection_with(stdio_entry("fake"), factory, None);
    let client = connection.get_client().await.unwrap();
    assert_eq!(
        client.protocol_version().as_deref(),
        Some(rpi_mcp::STATELESS_PROTOCOL_VERSION)
    );
    assert!(queue.lock().unwrap().is_empty(), "both transports used");
    assert_eq!(
        methods(&requests),
        [
            "initialize",
            "server/discover",
            "server/discover",
            "tools/list"
        ]
    );
    connection.close().await;
    drop((first, second));
}

#[tokio::test]
async fn stateless_reports_the_first_failure_and_does_not_restart_after_a_timeout() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let first = stateless_fixture("refuse", false, requests.clone()).await;
    let second = ScriptedServer::start().await;
    let (factory, queue) = queued_factory(vec![
        first.client.clone() as Arc<dyn McpTransport>,
        second.transport.clone(),
    ]);
    let connection = connection_with(stdio_entry("fake"), factory, None);
    let error = match connection.get_client().await {
        Ok(_) => panic!("expected a connection failure"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("This connection serves the handshake protocol era"),
        "{error}"
    );
    assert!(queue.lock().unwrap().is_empty(), "restarted once");

    let ignoring = stateless_fixture("ignore", false, Arc::new(Mutex::new(Vec::new()))).await;
    let (factory, queue) = queued_factory(vec![ignoring.client.clone() as Arc<dyn McpTransport>]);
    let mut entry = stdio_entry("fake");
    if let McpServerConfig::Stdio(config) = &mut entry.config {
        config.common.timeout = Some(0.05);
    }
    let connection = connection_with(entry, factory, None);
    let error = match connection.get_client().await {
        Ok(_) => panic!("expected a connection failure"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("MCP request timed out after 50ms"),
        "{error}"
    );
    assert!(queue.lock().unwrap().is_empty(), "no restart after timeout");
    drop((first, second, ignoring));
}

#[tokio::test]
async fn stateless_connection_asks_for_log_messages_and_follows_tool_changes() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let fixture = stateless_fixture("stay", true, requests.clone()).await;
    let (factory, _queue) = queued_factory(vec![fixture.client.clone() as Arc<dyn McpTransport>]);
    let log_path =
        std::env::temp_dir().join(format!("rpi-mcp-v111-test-{}.log", std::process::id()));
    let log = Arc::new(rpi::extensions::mcp::log::McpServerLog::new(&log_path));
    let connection = connection_with(stdio_entry("fake"), factory, Some(log));
    connection.get_client().await.unwrap();
    let discover = requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| request["method"] == "server/discover")
        .cloned()
        .expect("discover sent");
    assert_eq!(
        discover["params"]["_meta"]["io.modelcontextprotocol/logLevel"],
        "info"
    );
    assert_eq!(
        discover["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"],
        "rpi"
    );
    for _ in 0..100 {
        if methods(&requests)
            .iter()
            .any(|method| method == "subscriptions/listen")
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        methods(&requests)
            .iter()
            .any(|method| method == "subscriptions/listen")
    );
    let listen = requests
        .lock()
        .unwrap()
        .iter()
        .find(|request| request["method"] == "subscriptions/listen")
        .cloned()
        .unwrap();
    assert_eq!(listen["params"]["notifications"]["toolsListChanged"], true);
    let _ = fixture
        .server
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
            "params": {}
        }))
        .await;
    for _ in 0..100 {
        if methods(&requests)
            .iter()
            .filter(|method| *method == "tools/list")
            .count()
            == 2
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        methods(&requests)
            .iter()
            .filter(|method| *method == "tools/list")
            .count(),
        2
    );
    connection.close().await;
    let _ = std::fs::remove_file(log_path);
    drop(fixture);
}

#[tokio::test]
async fn explicit_stateless_protocol_skips_initialize_and_legacy_does_not_restart() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let fixture = stateless_fixture("stay", false, requests.clone()).await;
    let (factory, _queue) = queued_factory(vec![fixture.client.clone() as Arc<dyn McpTransport>]);
    let entry = McpServerEntry {
        name: "pinned".to_owned(),
        config: validate_mcp_server_config(
            "pinned",
            &json!({"command": "unused", "protocol": "2026-07-28"}),
        )
        .unwrap(),
        source: "test".to_owned(),
        scope: Some(McpScope::Global),
        override_path: None,
    };
    let connection = connection_with(entry, factory, None);
    connection.get_client().await.unwrap();
    assert_eq!(methods(&requests), ["server/discover", "tools/list"]);
    connection.close().await;
    drop(fixture);

    let legacy = ScriptedServer::start().await;
    let (factory, queue) = queued_factory(vec![legacy.transport.clone()]);
    let connection = connection_with(stdio_entry("legacy"), factory, None);
    connection.get_client().await.unwrap();
    assert!(queue.lock().unwrap().is_empty());
    connection.close().await;
    drop(legacy);
}
