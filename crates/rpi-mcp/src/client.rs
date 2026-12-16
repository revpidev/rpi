//! The MCP client session (port of `packages/mcp/src/client.ts` @
//! `23b38e60`, v1.10.0; first ported @ `b4afdddf`, v1.5.2): initialize
//! handshake (and the 2026-07-28 stateless revision), request/notification
//! dispatching, paginated listings, tool calls, subscriptions, progress and
//! cancellation handling.
//!
//! The client is always used through an `Arc` (like the upstream runtime
//! holds one client per server): detached timeout/abort/cancellation tasks
//! need to outlive the calling borrow.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::content::{LlmContent, to_llm_content};
use crate::http_headers::{
    ToolHeaderBinding, ToolHeaderBindings, tool_header_bindings, tool_param_headers,
};
use crate::protocol::{
    JSON_RPC_ERROR_INTERNAL, JSON_RPC_ERROR_METHOD_NOT_FOUND, JsonRpcErrorObject, JsonRpcId,
    JsonRpcMessage, McpError, matching_key, normalize_own_request_id, parse_json_rpc_id,
};
use crate::stateless::{
    HEADER_MISMATCH_ERROR_CODE, STATELESS_ERROR_CODES, StatelessRequestMeta, StatelessResult,
    read_stateless_result, read_subscription_filter, subscription_id_of, validate_discover_result,
    with_stateless_meta,
};
use crate::transport::McpTransport;
use crate::types::{
    CallToolResult, Implementation, InitializeResult, ListPage, LoggingLevel, McpProtocolMode,
    ProgressNotification, Resource, ResourceTemplate, STATELESS_PROTOCOL_VERSION,
    SUPPORTED_PROTOCOL_VERSIONS, SubscriptionFilter, Tool, validate_call_tool_result,
    validate_initialize_result, validate_list_page, validate_read_resource_result,
};

/// `DEFAULT_REQUEST_TIMEOUT_MS` (client.ts:40).
pub const DEFAULT_REQUEST_TIMEOUT_MS: u64 = 30_000;
/// `MAX_LIST_PAGES` (client.ts:41).
const MAX_LIST_PAGES: usize = 1_000;
/// `DISCOVER_AFTER_INITIALIZE_TIMEOUT_MS` (client.ts:45): bounds
/// `server/discover` after a rejected `initialize`.
const DISCOVER_AFTER_INITIALIZE_TIMEOUT_MS: u64 = 10_000;
/// `MAX_INPUT_ROUNDS` (client.ts:51): rounds of input a server may ask for
/// before one request completes.
const MAX_INPUT_ROUNDS: usize = 16;
/// `INPUT_METHODS` (client.ts:53): methods whose results may ask for input.
const INPUT_METHODS: [&str; 3] = ["tools/call", "resources/read", "prompts/get"];

/// `McpClientOptions` (client.ts:60).
#[derive(Clone)]
pub struct McpClientOptions {
    pub name: String,
    pub version: String,
    pub title: Option<String>,
    /// `ClientCapabilities` JSON; `roots` is added from [`Self::roots`].
    pub capabilities: Value,
    pub protocol_version: Option<String>,
    /// How the protocol is picked (see [`McpProtocolMode`]). Default: `auto`.
    pub protocol: McpProtocolMode,
    /// Servers on the stateless revision send log messages only for requests
    /// that name a level, so every such request names this one.
    pub log_level: Option<LoggingLevel>,
    pub request_timeout_ms: Option<u64>,
    /// Timeout of the request that opens the connection (`initialize` or
    /// `server/discover`). Default: `request_timeout_ms`.
    pub connect_timeout_ms: Option<u64>,
    pub roots: Vec<crate::types::Root>,
}

impl McpClientOptions {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            title: None,
            capabilities: json!({}),
            protocol_version: None,
            protocol: McpProtocolMode::Auto,
            log_level: None,
            request_timeout_ms: None,
            connect_timeout_ms: None,
            roots: Vec::new(),
        }
    }
}

/// `McpRequestOptions` (client.ts:68).
#[derive(Clone, Default)]
pub struct McpRequestOptions {
    /// Abort signal: cancels the request and, unless it is `initialize`,
    /// notifies the server.
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
    pub on_progress: Option<ProgressCallback>,
    /// `onExtensionResult` (client.ts:82): answers a result whose
    /// `resultType` an MCP extension defines and returns the `requestState`
    /// to send the request again with.
    pub on_extension_result: Option<ExtensionResultHandler>,
}

/// `onProgress` callback (client.ts:73).
pub type ProgressCallback = Arc<dyn Fn(&ProgressNotification) + Send + Sync>;

/// `McpExtensionResultHandler` (client.ts:82).
pub type ExtensionResultFuture = Pin<Box<dyn Future<Output = Result<String, McpError>> + Send>>;
pub type ExtensionResultHandler =
    Arc<dyn Fn(Value, CancellationToken) -> ExtensionResultFuture + Send + Sync>;

impl std::fmt::Debug for McpRequestOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpRequestOptions")
            .field("signal", &self.signal)
            .field("timeout_ms", &self.timeout_ms)
            .field("on_progress", &self.on_progress.is_some())
            .field("on_extension_result", &self.on_extension_result.is_some())
            .finish()
    }
}

/// `ClientState` (client.ts:43).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientState {
    Idle,
    Connecting,
    Connected,
    Closed,
}

impl ClientState {
    fn as_str(self) -> &'static str {
        match self {
            ClientState::Idle => "idle",
            ClientState::Connecting => "connecting",
            ClientState::Connected => "connected",
            ClientState::Closed => "closed",
        }
    }
}

type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value, McpError>> + Send>>;
type RequestHandler = Arc<dyn Fn(Value) -> HandlerFuture + Send + Sync>;
type NotificationListener = Arc<dyn Fn(&Value) + Send + Sync>;
type ErrorListener = Arc<dyn Fn(&McpError) + Send + Sync>;
type CloseListener = Arc<dyn Fn() + Send + Sync>;

/// RAII handle that removes one listener/handler when `dispose()` is
/// called. Dropping the guard alone keeps the listener (upstream returns an
/// unsubscribe function callers may ignore).
pub struct ListenerGuard {
    remove: Option<Box<dyn FnOnce() + Send>>,
}

impl ListenerGuard {
    fn new(remove: impl FnOnce() + Send + 'static) -> Self {
        Self {
            remove: Some(Box::new(remove)),
        }
    }

    pub fn dispose(mut self) {
        if let Some(remove) = self.remove.take() {
            remove();
        }
    }
}

struct PendingRequest {
    resolve: oneshot::Sender<Result<Value, McpError>>,
    /// `None` means no timeout (`Number.POSITIVE_INFINITY`).
    timeout_ms: Option<u64>,
    /// Cancels the timeout/abort watches when the request settles.
    settled: CancellationToken,
    /// The live timeout timer; re-armed on progress (upstream `armTimeout`).
    timer: Option<CancellationToken>,
    cancellable: bool,
    on_progress: Option<ProgressCallback>,
    progress_token: Option<JsonRpcId>,
}

struct SubscriptionState {
    acknowledge: Option<oneshot::Sender<SubscriptionFilter>>,
    ended: Arc<AtomicBool>,
}

/// An open `subscriptions/listen` stream of a server on the stateless
/// revision (`McpSubscription`, client.ts:103).
pub struct McpSubscription {
    /// The notification types the server agreed to send.
    pub notifications: SubscriptionFilter,
    closed: Shared<BoxFuture<'static, Result<(), McpError>>>,
    close_token: CancellationToken,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for McpSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpSubscription")
            .field("notifications", &self.notifications)
            .finish_non_exhaustive()
    }
}

impl McpSubscription {
    /// Settles when the subscription ends: resolves when the server ended it
    /// or `close()` was called, rejects when the connection or the stream
    /// failed.
    pub async fn closed(self) -> Result<(), McpError> {
        let closed = self.closed.clone();
        closed.await
    }

    /// `close()`: end the subscription.
    pub fn close(&self) {
        self.close_token.cancel();
    }
}

impl Drop for McpSubscription {
    fn drop(&mut self) {
        self.close_token.cancel();
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

type OnIdCallback = Box<dyn FnOnce(&JsonRpcId) + Send>;

#[derive(Default)]
struct RequestSend {
    headers: Option<HashMap<String, String>>,
    on_id: Option<OnIdCallback>,
}

enum InitializeFailure {
    Mcp(McpError),
    StatelessAnswered,
}

/// `McpClient` (client.ts:158).
pub struct McpClient {
    options: McpClientOptions,
    state: Mutex<ClientState>,
    transport: Mutex<Option<Arc<dyn McpTransport>>>,
    next_request_id: AtomicU64,
    next_listener_id: AtomicU64,
    server_info: Mutex<Option<crate::types::Implementation>>,
    server_capabilities: Mutex<Option<crate::types::ServerCapabilities>>,
    instructions: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    /// Whether the connection speaks the stateless revision: every request
    /// carries [`Self::meta`].
    stateless: AtomicBool,
    meta: StatelessRequestMeta,
    /// `Mcp-Param-*` bindings of the tools last listed, for servers on the
    /// stateless revision.
    tool_headers: Mutex<HashMap<String, Vec<ToolHeaderBinding>>>,
    /// Open `subscriptions/listen` requests by id.
    subscriptions: Mutex<HashMap<JsonRpcId, SubscriptionState>>,
    pending: Mutex<HashMap<JsonRpcId, PendingRequest>>,
    progress_requests: Mutex<HashMap<JsonRpcId, JsonRpcId>>,
    incoming: Mutex<HashMap<JsonRpcId, CancellationToken>>,
    request_handlers: Mutex<HashMap<String, RequestHandler>>,
    notification_listeners: Mutex<HashMap<String, Vec<(u64, NotificationListener)>>>,
    error_listeners: Mutex<Vec<(u64, ErrorListener)>>,
    close_listeners: Mutex<Vec<(u64, CloseListener)>>,
    disposers: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    closed_emitted: Mutex<bool>,
}

impl McpClient {
    pub fn new(options: McpClientOptions) -> Arc<Self> {
        let mut request_handlers: HashMap<String, RequestHandler> = HashMap::new();
        request_handlers.insert(
            "ping".to_owned(),
            Arc::new(|_params| Box::pin(async { Ok(json!({})) })),
        );
        if !options.roots.is_empty() {
            let roots: Vec<Value> = options
                .roots
                .iter()
                .map(|root| serde_json::to_value(root).unwrap_or(Value::Null))
                .collect();
            request_handlers.insert(
                "roots/list".to_owned(),
                Arc::new(move |_params| {
                    let roots = roots.clone();
                    Box::pin(async move { Ok(json!({ "roots": roots })) })
                }),
            );
        }
        let mut capabilities = options.capabilities.clone();
        if capabilities.is_null() {
            capabilities = json!({});
        }
        if !options.roots.is_empty()
            && capabilities.get("roots").is_none_or(Value::is_null)
            && let Some(map) = capabilities.as_object_mut()
        {
            map.insert("roots".to_owned(), json!({}));
        }
        let mut client_info = json!({
            "name": options.name,
            "version": options.version,
        });
        if let Some(title) = &options.title {
            client_info["title"] = Value::String(title.clone());
        }
        let meta = StatelessRequestMeta {
            protocol_version: STATELESS_PROTOCOL_VERSION.to_owned(),
            client_info,
            client_capabilities: capabilities,
            log_level: options.log_level,
        };
        Arc::new(Self {
            options,
            state: Mutex::new(ClientState::Idle),
            transport: Mutex::new(None),
            next_request_id: AtomicU64::new(1),
            next_listener_id: AtomicU64::new(1),
            server_info: Mutex::new(None),
            server_capabilities: Mutex::new(None),
            instructions: Mutex::new(None),
            protocol_version: Mutex::new(None),
            stateless: AtomicBool::new(false),
            meta,
            tool_headers: Mutex::new(HashMap::new()),
            subscriptions: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            progress_requests: Mutex::new(HashMap::new()),
            incoming: Mutex::new(HashMap::new()),
            request_handlers: Mutex::new(request_handlers),
            notification_listeners: Mutex::new(HashMap::new()),
            error_listeners: Mutex::new(Vec::new()),
            close_listeners: Mutex::new(Vec::new()),
            disposers: Mutex::new(Vec::new()),
            closed_emitted: Mutex::new(false),
        })
    }

    /// `get connectionState` (client.ts:196).
    pub fn connection_state(&self) -> ClientState {
        *lock(&self.state)
    }

    /// `get serverInfo` (client.ts:200).
    pub fn server_info(&self) -> Option<crate::types::Implementation> {
        lock(&self.server_info).clone()
    }

    /// `get serverCapabilities` (client.ts:204).
    pub fn server_capabilities(&self) -> Option<crate::types::ServerCapabilities> {
        lock(&self.server_capabilities).clone()
    }

    /// `get instructions` (client.ts:208).
    pub fn instructions(&self) -> Option<String> {
        lock(&self.instructions).clone()
    }

    /// `get protocolVersion` (client.ts:212).
    pub fn protocol_version(&self) -> Option<String> {
        lock(&self.protocol_version).clone()
    }

    /// `connect(transport)` (client.ts:216).
    pub async fn connect(
        self: &Arc<Self>,
        transport: Arc<dyn McpTransport>,
    ) -> Result<InitializeResult, McpError> {
        if self.connection_state() != ClientState::Idle {
            return Err(McpError::Invalid(format!(
                "Cannot connect MCP client in {} state",
                self.connection_state().as_str()
            )));
        }
        *lock(&self.state) = ClientState::Connecting;
        *lock(&self.transport) = Some(transport.clone());
        {
            let events = transport.events();
            let on_message = {
                let client = self.clone();
                events.on_message(Arc::new(move |message| client.handle_message(message)))
            };
            let on_error = {
                let client = self.clone();
                events.on_error(Arc::new(move |error| {
                    client.emit_error(McpError::Transport(error.to_string()))
                }))
            };
            let on_close = {
                let client = self.clone();
                events.on_close(Arc::new(move || client.handle_transport_close()))
            };
            let mut disposers = lock(&self.disposers);
            disposers.push(Box::new(move || drop(on_message)));
            disposers.push(Box::new(move || drop(on_error)));
            disposers.push(Box::new(move || drop(on_close)));
        }

        let result: Result<InitializeResult, McpError> = async {
            transport
                .start()
                .await
                .map_err(|error| error.into_mcp_error())?;
            let result = if self.options.protocol == McpProtocolMode::Stateless20260728 {
                self.discover(&transport, self.connect_timeout_ms()).await?
            } else {
                self.initialize_or_discover(&transport).await?
            };
            *lock(&self.state) = ClientState::Connected;
            Ok(result)
        }
        .await;

        if result.is_err() {
            let _ = self.close().await;
        }
        result
    }

    /// `requestTimeoutMs` (client.ts:472).
    fn request_timeout_ms(&self) -> u64 {
        self.options
            .request_timeout_ms
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS)
    }

    /// `connectTimeoutMs` (client.ts:476).
    fn connect_timeout_ms(&self) -> u64 {
        self.options
            .connect_timeout_ms
            .unwrap_or_else(|| self.request_timeout_ms())
    }

    /// `initializeOrDiscover` (client.ts:243): `initialize` first, so servers
    /// of every earlier revision see what they always saw. Only a server
    /// that rejects it is asked with `server/discover`.
    async fn initialize_or_discover(
        self: &Arc<Self>,
        transport: &Arc<dyn McpTransport>,
    ) -> Result<InitializeResult, McpError> {
        let (rejection, rejection_error) = match self.initialize(transport).await {
            Ok(result) => return Ok(result),
            Err(InitializeFailure::StatelessAnswered) => (
                "stateless",
                McpError::Invalid(
                    "MCP server answered initialize with the stateless protocol revision"
                        .to_owned(),
                ),
            ),
            Err(InitializeFailure::Mcp(error)) => match initialize_rejection(&error) {
                Some(rejection) => (rejection, error),
                None => return Err(error),
            },
        };
        let timeout_ms = if rejection == "stateless" {
            self.connect_timeout_ms()
        } else {
            self.connect_timeout_ms()
                .min(DISCOVER_AFTER_INITIALIZE_TIMEOUT_MS)
        };
        match self.discover(transport, timeout_ms).await {
            Ok(result) => Ok(result),
            Err(discover_error) => {
                let answered = matches!(discover_error, McpError::Rpc { .. });
                if rejection == "stateless" && !answered && !is_connection_lost(&discover_error) {
                    return Err(discover_error);
                }
                let message = if rejection == "stateless" && answered {
                    discover_error.to_string()
                } else {
                    rejection_error.to_string()
                };
                Err(McpError::InitializeRejected {
                    message,
                    rejection: Box::new(rejection_error),
                    discover_error: Box::new(discover_error),
                })
            }
        }
    }

    /// `initialize` (client.ts:271).
    async fn initialize(
        self: &Arc<Self>,
        transport: &Arc<dyn McpTransport>,
    ) -> Result<InitializeResult, InitializeFailure> {
        let params = json!({
            "protocolVersion": self
                .options
                .protocol_version
                .clone()
                .unwrap_or_else(|| crate::types::LATEST_PROTOCOL_VERSION.to_owned()),
            "capabilities": self.meta.client_capabilities,
            "clientInfo": self.meta.client_info,
        });
        let result = self
            .request_internal(
                "initialize",
                Some(params),
                &McpRequestOptions::default(),
                true,
                RequestSend::default(),
                Some(Some(self.connect_timeout_ms())),
            )
            .await
            .map_err(InitializeFailure::Mcp)?;
        let result = validate_initialize_result(&result).map_err(InitializeFailure::Mcp)?;
        if result.protocol_version == STATELESS_PROTOCOL_VERSION {
            return Err(InitializeFailure::StatelessAnswered);
        }
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&result.protocol_version.as_str()) {
            return Err(InitializeFailure::Mcp(McpError::Invalid(format!(
                "MCP server selected unsupported protocol version {}",
                result.protocol_version
            ))));
        }
        *lock(&self.protocol_version) = Some(result.protocol_version.clone());
        *lock(&self.server_info) = Some(result.server_info.clone());
        *lock(&self.server_capabilities) = Some(result.capabilities.clone());
        *lock(&self.instructions) = result.instructions.clone();
        transport.set_protocol_version(&result.protocol_version);
        self.notify_internal("notifications/initialized", None, true)
            .await
            .map_err(InitializeFailure::Mcp)?;
        Ok(result)
    }

    /// `discover` (client.ts:289): speak the stateless revision: no
    /// handshake, `server/discover` tells what the server offers.
    async fn discover(
        self: &Arc<Self>,
        transport: &Arc<dyn McpTransport>,
        timeout_ms: u64,
    ) -> Result<InitializeResult, McpError> {
        self.stateless.store(true, Ordering::SeqCst);
        transport.set_protocol_version(STATELESS_PROTOCOL_VERSION);
        let raw = self
            .request_internal(
                "server/discover",
                None,
                &McpRequestOptions::default(),
                true,
                RequestSend::default(),
                Some(Some(timeout_ms)),
            )
            .await?;
        let (result, server_info) = validate_discover_result(&raw)?;
        if !result
            .supported_versions
            .iter()
            .any(|version| version == STATELESS_PROTOCOL_VERSION)
        {
            return Err(McpError::Invalid(format!(
                "MCP server supports none of this client's protocol versions: {}",
                result.supported_versions.join(",")
            )));
        }
        let server_info = server_info.unwrap_or_else(|| Implementation {
            name: String::new(),
            version: String::new(),
            title: None,
        });
        *lock(&self.protocol_version) = Some(STATELESS_PROTOCOL_VERSION.to_owned());
        *lock(&self.server_info) = Some(server_info.clone());
        *lock(&self.server_capabilities) = Some(result.capabilities.clone());
        *lock(&self.instructions) = result.instructions.clone();
        Ok(InitializeResult {
            protocol_version: STATELESS_PROTOCOL_VERSION.to_owned(),
            capabilities: result.capabilities,
            server_info,
            instructions: result.instructions,
        })
    }

    /// `request()` (client.ts:308).
    pub async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
        options: McpRequestOptions,
    ) -> Result<Value, McpError> {
        self.request_connected(method, params, &options, None).await
    }

    /// `notify()` (client.ts:275).
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        self.notify_internal(method, params, false).await
    }

    /// `setRequestHandler()` (client.ts:279). The guard removes the handler
    /// it installed (only when it was not replaced meanwhile).
    pub fn set_request_handler(
        self: &Arc<Self>,
        method: &str,
        handler: RequestHandler,
    ) -> ListenerGuard {
        lock(&self.request_handlers).insert(method.to_owned(), handler.clone());
        let client = self.clone();
        let method = method.to_owned();
        ListenerGuard::new(move || {
            let mut handlers = lock(&client.request_handlers);
            let same = handlers
                .get(&method)
                .is_some_and(|current| Arc::ptr_eq(current, &handler));
            if same {
                handlers.remove(&method);
            }
        })
    }

    /// `onNotification()` (client.ts:287).
    pub fn on_notification(
        self: &Arc<Self>,
        method: &str,
        listener: NotificationListener,
    ) -> ListenerGuard {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.notification_listeners)
            .entry(method.to_owned())
            .or_default()
            .push((id, listener));
        let client = self.clone();
        let method = method.to_owned();
        ListenerGuard::new(move || {
            let mut listeners = lock(&client.notification_listeners);
            if let Some(entries) = listeners.get_mut(&method) {
                entries.retain(|(existing, _)| *existing != id);
                if entries.is_empty() {
                    listeners.remove(&method);
                }
            }
        })
    }

    /// `onError()` (client.ts:298).
    pub fn on_error(self: &Arc<Self>, listener: ErrorListener) -> ListenerGuard {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.error_listeners).push((id, listener));
        let client = self.clone();
        ListenerGuard::new(move || {
            lock(&client.error_listeners).retain(|(existing, _)| *existing != id);
        })
    }

    /// `onClose()` (client.ts:304): called once when the connection closes,
    /// whether the transport dropped or `close()` was called.
    pub fn on_close(self: &Arc<Self>, listener: CloseListener) -> ListenerGuard {
        let id = self.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.close_listeners).push((id, listener));
        let client = self.clone();
        ListenerGuard::new(move || {
            lock(&client.close_listeners).retain(|(existing, _)| *existing != id);
        })
    }

    /// `ping()` (client.ts:311): `ping`, or `server/discover` on the
    /// stateless revision, which has no `ping`.
    pub async fn ping(self: &Arc<Self>, options: McpRequestOptions) -> Result<(), McpError> {
        let method = if self.stateless.load(Ordering::SeqCst) {
            "server/discover"
        } else {
            "ping"
        };
        self.request(method, None, options).await.map(|_| ())
    }

    /// `armTimeout` (client.ts:497): (re)start the request's timeout timer,
    /// cancelling any previous one.
    fn arm_timeout(self: &Arc<Self>, id: &JsonRpcId) {
        let (timer, timeout_ms, cancellable) = {
            let mut pending = lock(&self.pending);
            let Some(entry) = pending.get_mut(id) else {
                return;
            };
            if let Some(previous) = entry.timer.take() {
                previous.cancel();
            }
            let Some(timeout_ms) = entry.timeout_ms else {
                return;
            };
            let timer = entry.settled.child_token();
            entry.timer = Some(timer.clone());
            (timer, timeout_ms, entry.cancellable)
        };
        let client = self.clone();
        let id = id.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {
                    client.cancel_pending(
                        &id,
                        McpError::Timeout { timeout_ms },
                        cancellable,
                        Some("Request timed out".to_owned()),
                    );
                }
                () = timer.cancelled() => {}
            }
        });
    }

    /// `listTools()` (client.ts:315): on the stateless revision over HTTP,
    /// tools whose `x-mcp-header` annotations are invalid are left out and
    /// reported through `on_error`.
    pub async fn list_tools(
        self: &Arc<Self>,
        options: McpRequestOptions,
    ) -> Result<Vec<Tool>, McpError> {
        let items = self
            .list_all("tools/list", "tools", Tool::is_tool, options)
            .await?;
        let tools: Vec<Tool> = items
            .iter()
            .map(Tool::parse)
            .collect::<Result<Vec<_>, _>>()?;
        if !self.stateless.load(Ordering::SeqCst) {
            return Ok(tools);
        }
        let sends_headers = lock(&self.transport)
            .as_ref()
            .is_some_and(|transport| transport.sends_headers());
        if !sends_headers {
            return Ok(tools);
        }
        let mut kept = Vec::new();
        let mut headers: HashMap<String, Vec<ToolHeaderBinding>> = HashMap::new();
        for tool in tools {
            match tool_header_bindings(&tool.input_schema) {
                ToolHeaderBindings::Invalid(reason) => {
                    self.emit_error(McpError::Transport(format!(
                        "Excluded MCP tool \"{}\": {reason}",
                        tool.name
                    )));
                }
                ToolHeaderBindings::Valid(bindings) => {
                    if !bindings.is_empty() {
                        headers.insert(tool.name.clone(), bindings);
                    }
                    kept.push(tool);
                }
            }
        }
        *lock(&self.tool_headers) = headers;
        Ok(kept)
    }

    /// `listResources()` (client.ts:320).
    pub async fn list_resources(
        self: &Arc<Self>,
        options: McpRequestOptions,
    ) -> Result<Vec<Resource>, McpError> {
        let items = self
            .list_all(
                "resources/list",
                "resources",
                Resource::is_resource,
                options,
            )
            .await?;
        items.iter().map(Resource::parse).collect()
    }

    /// `listResourcesPage()` (client.ts:325).
    pub async fn list_resources_page(
        self: &Arc<Self>,
        cursor: Option<String>,
        options: McpRequestOptions,
    ) -> Result<(Vec<Resource>, Option<String>), McpError> {
        let page = self
            .list_page(
                "resources/list",
                "resources",
                Resource::is_resource,
                cursor,
                options,
            )
            .await?;
        let resources = page
            .items
            .iter()
            .map(Resource::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((resources, page.next_cursor))
    }

    /// `listResourceTemplates()` (client.ts:331).
    pub async fn list_resource_templates(
        self: &Arc<Self>,
        options: McpRequestOptions,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        let items = self
            .list_all(
                "resources/templates/list",
                "resourceTemplates",
                ResourceTemplate::is_resource_template,
                options,
            )
            .await?;
        items.iter().map(ResourceTemplate::parse).collect()
    }

    /// `listResourceTemplatesPage()` (client.ts:340).
    pub async fn list_resource_templates_page(
        self: &Arc<Self>,
        cursor: Option<String>,
        options: McpRequestOptions,
    ) -> Result<(Vec<ResourceTemplate>, Option<String>), McpError> {
        let page = self
            .list_page(
                "resources/templates/list",
                "resourceTemplates",
                ResourceTemplate::is_resource_template,
                cursor,
                options,
            )
            .await?;
        let templates = page
            .items
            .iter()
            .map(ResourceTemplate::parse)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((templates, page.next_cursor))
    }

    /// `readResource()` (client.ts:355).
    pub async fn read_resource(
        self: &Arc<Self>,
        uri: &str,
        options: McpRequestOptions,
    ) -> Result<Value, McpError> {
        let result = self
            .request("resources/read", Some(json!({ "uri": uri })), options)
            .await?;
        validate_read_resource_result(&result)?;
        Ok(result)
    }

    /// `callTool()` (client.ts:411): on the stateless revision, arguments
    /// the tool marks with `x-mcp-header` go into `Mcp-Param-*` headers too;
    /// when the server reports that they do not match, the tools are listed
    /// again for their current annotations and the call is sent once more.
    pub async fn call_tool(
        self: &Arc<Self>,
        name: &str,
        args: Option<Value>,
        options: McpRequestOptions,
    ) -> Result<CallToolResult, McpError> {
        let mut params = serde_json::Map::new();
        params.insert("name".to_owned(), Value::String(name.to_owned()));
        if let Some(args) = &args {
            params.insert("arguments".to_owned(), args.clone());
        }
        let params = Value::Object(params);
        match self
            .call_tool_once(name, args.as_ref(), &params, &options)
            .await
        {
            Ok(result) => Ok(result),
            Err(error) => {
                let header_mismatch = self.stateless.load(Ordering::SeqCst)
                    && matches!(&error, McpError::Rpc { code, .. } if *code == HEADER_MISMATCH_ERROR_CODE);
                if !header_mismatch {
                    return Err(error);
                }
                self.list_tools(McpRequestOptions {
                    signal: options.signal.clone(),
                    ..Default::default()
                })
                .await?;
                self.call_tool_once(name, args.as_ref(), &params, &options)
                    .await
            }
        }
    }

    async fn call_tool_once(
        self: &Arc<Self>,
        name: &str,
        args: Option<&Value>,
        params: &Value,
        options: &McpRequestOptions,
    ) -> Result<CallToolResult, McpError> {
        let bindings = lock(&self.tool_headers).get(name).cloned();
        let headers = bindings.map(|bindings| tool_param_headers(&bindings, args));
        let result = self
            .request_connected("tools/call", Some(params.clone()), options, headers)
            .await?;
        validate_call_tool_result(&result)
    }

    /// `listen()` (client.ts:451): open a `subscriptions/listen` stream of a
    /// server on the stateless revision, which delivers the notifications
    /// `filter` names to `onNotification` listeners. Resolves once the
    /// server acknowledged it.
    pub async fn listen(
        self: &Arc<Self>,
        filter: SubscriptionFilter,
        signal: Option<CancellationToken>,
    ) -> Result<McpSubscription, McpError> {
        if !self.stateless.load(Ordering::SeqCst) {
            return Err(McpError::Invalid(
                "subscriptions/listen needs a server on the stateless revision".to_owned(),
            ));
        }
        let close_token = CancellationToken::new();
        if let Some(signal) = &signal {
            let signal = signal.clone();
            let close_token = close_token.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = signal.cancelled() => close_token.cancel(),
                    () = close_token.cancelled() => {}
                }
            });
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        let ended = Arc::new(AtomicBool::new(false));
        let id_slot: Arc<Mutex<Option<JsonRpcId>>> = Arc::new(Mutex::new(None));
        let params = json!({ "notifications": filter.to_json() });
        let options = McpRequestOptions {
            signal: Some(close_token.clone()),
            ..Default::default()
        };
        let (outcome_tx, outcome_rx) = oneshot::channel();
        {
            let request_client = self.clone();
            let subscribe_client = self.clone();
            let ended = ended.clone();
            let id_slot = id_slot.clone();
            let on_id: OnIdCallback = Box::new(move |id| {
                *lock(&id_slot) = Some(id.clone());
                lock(&subscribe_client.subscriptions).insert(
                    id.clone(),
                    SubscriptionState {
                        acknowledge: Some(ack_tx),
                        ended: ended.clone(),
                    },
                );
            });
            tokio::spawn(async move {
                let result = request_client
                    .request_internal(
                        "subscriptions/listen",
                        Some(params),
                        &options,
                        false,
                        RequestSend {
                            headers: None,
                            on_id: Some(on_id),
                        },
                        Some(None),
                    )
                    .await;
                let _ = outcome_tx.send(result);
            });
        }
        let closed_future: Shared<BoxFuture<'static, Result<(), McpError>>> = {
            let client = self.clone();
            let ended = ended.clone();
            let close_token = close_token.clone();
            let id_slot = id_slot.clone();
            async move {
                let outcome = match outcome_rx.await {
                    Ok(result) => result,
                    Err(_) => Err(McpError::connection_closed()),
                };
                if let Some(id) = lock(&id_slot).clone() {
                    let mut subscriptions = lock(&client.subscriptions);
                    if let Some(key) = matching_key(&subscriptions, &id) {
                        subscriptions.remove(&key);
                    }
                }
                match outcome {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        if ended.load(Ordering::SeqCst) || close_token.is_cancelled() {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    }
                }
            }
            .boxed()
            .shared()
        };
        let early = closed_future.clone();
        let notifications = tokio::select! {
            ack = ack_rx => match ack {
                Ok(filter) => filter,
                Err(_) => {
                    return Err(McpError::Invalid(
                        "MCP subscription ended before the server acknowledged it".to_owned(),
                    ));
                }
            },
            _ = early => {
                close_token.cancel();
                return Err(McpError::Invalid(
                    "MCP subscription ended before the server acknowledged it".to_owned(),
                ));
            }
        };
        let cleanup = {
            let client = self.clone();
            let id_slot = id_slot.clone();
            Some(Box::new(move || {
                if let Some(id) = lock(&id_slot).clone() {
                    let mut subscriptions = lock(&client.subscriptions);
                    if let Some(key) = matching_key(&subscriptions, &id) {
                        subscriptions.remove(&key);
                    }
                }
            }) as Box<dyn FnOnce() + Send>)
        };
        Ok(McpSubscription {
            notifications,
            closed: closed_future,
            close_token,
            cleanup,
        })
    }

    /// `requestConnected` (client.ts:518): on the stateless revision, a
    /// result that asks for input is answered with the handlers of the input
    /// requests' methods, and one of an extension result type with
    /// `on_extension_result`; the request is sent again with the answers
    /// until it completes.
    async fn request_connected(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
        options: &McpRequestOptions,
        headers: Option<HashMap<String, String>>,
    ) -> Result<Value, McpError> {
        if !self.stateless.load(Ordering::SeqCst) {
            return self
                .request_internal(
                    method,
                    params,
                    options,
                    false,
                    RequestSend {
                        headers,
                        on_id: None,
                    },
                    None,
                )
                .await;
        }
        let mut input: Map<String, Value> = Map::new();
        let mut round = 0usize;
        loop {
            let merged = merge_params(params.as_ref(), &input);
            let value = self
                .request_internal(
                    method,
                    merged,
                    options,
                    false,
                    RequestSend {
                        headers: headers.clone(),
                        on_id: None,
                    },
                    None,
                )
                .await?;
            match read_stateless_result(method, &value)? {
                StatelessResult::Complete(result) => return Ok(result),
                other => {
                    if round + 1 >= MAX_INPUT_ROUNDS {
                        return Err(McpError::Invalid(format!(
                            "MCP {method} still asks for input after {MAX_INPUT_ROUNDS} rounds"
                        )));
                    }
                    input = self.answer_result(method, other, options).await?;
                    round += 1;
                }
            }
        }
    }

    /// `answerResult` (client.ts:540): the params that answer a result asking
    /// for more, which the request is sent again with.
    async fn answer_result(
        self: &Arc<Self>,
        method: &str,
        result: StatelessResult,
        options: &McpRequestOptions,
    ) -> Result<Map<String, Value>, McpError> {
        let signal = options.signal.clone().unwrap_or_default();
        match result {
            StatelessResult::Extension {
                result_type,
                result,
            } => {
                let Some(handler) = &options.on_extension_result else {
                    return Err(McpError::Invalid(format!(
                        "Unsupported MCP {method} result type: {result_type}"
                    )));
                };
                let request_state = handler(result, signal).await?;
                let mut map = Map::new();
                map.insert("requestState".to_owned(), Value::String(request_state));
                Ok(map)
            }
            StatelessResult::InputRequired {
                input_requests,
                request_state,
            } => {
                if !INPUT_METHODS.contains(&method) {
                    return Err(McpError::Transport(format!(
                        "MCP {method} result asks for input, which it may not"
                    )));
                }
                let mut responses = Map::new();
                for (key, request) in input_requests {
                    let request_method = request
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let handler = lock(&self.request_handlers).get(&request_method).cloned();
                    let Some(handler) = handler else {
                        return Err(McpError::Transport(format!(
                            "MCP server asked for input this client does not provide: {request_method}"
                        )));
                    };
                    let params = request.get("params").cloned().unwrap_or(Value::Null);
                    let response = handler(params).await?;
                    responses.insert(
                        key,
                        if response.is_null() {
                            json!({})
                        } else {
                            response
                        },
                    );
                }
                let mut map = Map::new();
                map.insert("inputResponses".to_owned(), Value::Object(responses));
                if let Some(state) = request_state {
                    map.insert("requestState".to_owned(), Value::String(state));
                }
                Ok(map)
            }
            StatelessResult::Complete(_) => Ok(Map::new()),
        }
    }

    /// Convenience: the LLM-facing text/image conversion of a tool result.
    pub fn call_tool_llm_content(result: &CallToolResult) -> Vec<LlmContent> {
        to_llm_content(result)
    }

    /// `close()` (client.ts:419): idempotent.
    pub async fn close(self: &Arc<Self>) -> Result<(), McpError> {
        let transport = lock(&self.transport).take();
        for dispose in lock(&self.disposers).drain(..) {
            dispose();
        }
        self.mark_closed(McpError::connection_closed());
        if let Some(transport) = transport {
            transport
                .close()
                .await
                .map_err(|error| error.into_mcp_error())?;
        }
        Ok(())
    }

    // -- internals ---------------------------------------------------------

    async fn request_internal(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
        options: &McpRequestOptions,
        allow_connecting: bool,
        send: RequestSend,
        timeout_override: Option<Option<u64>>,
    ) -> Result<Value, McpError> {
        let transport = self.require_transport(allow_connecting)?;
        if options
            .signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(McpError::Aborted);
        }
        let RequestSend { headers, on_id } = send;
        let id = JsonRpcId::Number(self.next_request_id.fetch_add(1, Ordering::SeqCst).into());
        if let Some(on_id) = on_id {
            on_id(&id);
        }
        let progress_token = options.on_progress.is_some().then(|| id.clone());
        let meta_params = if self.stateless.load(Ordering::SeqCst) {
            Some(with_stateless_meta(params.as_ref(), &self.meta))
        } else {
            params
        };
        let request_params = match &progress_token {
            None => meta_params,
            Some(token) => {
                let mut params = match meta_params {
                    Some(value) if value.is_object() => value,
                    _ => json!({}),
                };
                if let Some(map) = params.as_object_mut() {
                    let meta = map.entry("_meta").or_insert_with(|| json!({}));
                    if !meta.is_object() {
                        *meta = json!({});
                    }
                    if let Some(meta_map) = meta.as_object_mut() {
                        meta_map.insert(
                            "progressToken".to_owned(),
                            serde_json::to_value(token).unwrap_or(Value::Null),
                        );
                    }
                }
                Some(params)
            }
        };
        let mut message = json!({
            "jsonrpc": "2.0",
            "id": serde_json::to_value(&id).unwrap_or(Value::Null),
            "method": method,
        });
        if let Some(params) = &request_params {
            message["params"] = params.clone();
        }
        let timeout_ms: Option<u64> = match timeout_override {
            Some(value) => value,
            None => Some(
                options
                    .timeout_ms
                    .or(self.options.request_timeout_ms)
                    .unwrap_or(DEFAULT_REQUEST_TIMEOUT_MS),
            ),
        };
        let (resolve, receiver) = oneshot::channel();
        let entry = PendingRequest {
            resolve,
            timeout_ms,
            settled: CancellationToken::new(),
            timer: None,
            cancellable: method != "initialize",
            on_progress: options.on_progress.clone(),
            progress_token: progress_token.clone(),
        };
        let cancellable = method != "initialize";
        let settled = entry.settled.clone();
        lock(&self.pending).insert(id.clone(), entry);
        self.arm_timeout(&id);
        if let Some(token) = &progress_token {
            lock(&self.progress_requests).insert(token.clone(), id.clone());
        }
        if let Some(signal) = &options.signal {
            let signal = signal.clone();
            let client = self.clone();
            let id = id.clone();
            let settled = settled.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = signal.cancelled() => {
                        client.cancel_pending(&id, McpError::Aborted, cancellable, Some("Aborted".to_owned()));
                    }
                    () = settled.cancelled() => {}
                }
            });
        }
        // Do not await the dispatch: a request that was cancelled or timed
        // out while the transport waited for an authorization refresh must
        // settle promptly, and the transport must not dispatch it afterwards
        // (client.ts:437-442, #10598).
        {
            let client = self.clone();
            let id = id.clone();
            let transport = transport.clone();
            tokio::spawn(async move {
                if let Err(error) = transport
                    .send_with_options(
                        message,
                        crate::transport::McpTransportSendOptions {
                            signal: Some(settled.clone()),
                            headers,
                        },
                    )
                    .await
                {
                    client.cancel_pending(&id, error.into_mcp_error(), false, None);
                }
            });
        }
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(McpError::connection_closed()),
        }
    }

    async fn notify_internal(
        &self,
        method: &str,
        params: Option<Value>,
        allow_connecting: bool,
    ) -> Result<(), McpError> {
        let transport = self.require_transport(allow_connecting)?;
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        transport
            .send(message)
            .await
            .map_err(|error| error.into_mcp_error())
    }

    fn require_transport(&self, allow_connecting: bool) -> Result<Arc<dyn McpTransport>, McpError> {
        let state = self.connection_state();
        let transport = lock(&self.transport).clone();
        match (transport, state) {
            (Some(transport), ClientState::Connected) => Ok(transport),
            (Some(transport), ClientState::Connecting) if allow_connecting => Ok(transport),
            (_, state) => Err(McpError::ConnectionClosed(format!(
                "MCP client is {}",
                state.as_str()
            ))),
        }
    }

    async fn list_page(
        self: &Arc<Self>,
        method: &str,
        key: &str,
        is_item: impl Fn(&Value) -> bool,
        cursor: Option<String>,
        options: McpRequestOptions,
    ) -> Result<ListPage, McpError> {
        let params = cursor.map(|cursor| json!({ "cursor": cursor }));
        let value = self.request(method, params, options).await?;
        validate_list_page(method, key, &value, is_item)
    }

    /// `listAll` (client.ts:376): every page of a paginated list method.
    async fn list_all(
        self: &Arc<Self>,
        method: &str,
        key: &str,
        is_item: impl Fn(&Value) -> bool,
        options: McpRequestOptions,
    ) -> Result<Vec<Value>, McpError> {
        let mut items: Vec<Value> = Vec::new();
        let mut cursors: HashSet<String> = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let page = self
                .list_page(method, key, &is_item, cursor.clone(), options.clone())
                .await?;
            items.extend(page.items);
            match page.next_cursor {
                None => return Ok(items),
                Some(next) => {
                    if !cursors.insert(next.clone()) {
                        return Err(McpError::Invalid(format!(
                            "MCP {method} returned duplicate cursor: {next}"
                        )));
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(McpError::Invalid(format!(
            "MCP {method} exceeded {MAX_LIST_PAGES} pages"
        )))
    }

    fn cancel_pending(
        self: &Arc<Self>,
        id: &JsonRpcId,
        error: McpError,
        notify_server: bool,
        reason: Option<String>,
    ) {
        let id = normalize_own_request_id(id);
        let Some((key, entry)) = (|| {
            let mut pending = lock(&self.pending);
            let key = matching_key(&pending, &id)?;
            let entry = pending.remove(&key)?;
            Some((key, entry))
        })() else {
            return;
        };
        entry.settled.cancel();
        if let Some(token) = &entry.progress_token {
            lock(&self.progress_requests).remove(token);
        }
        let _ = entry.resolve.send(Err(error));
        if notify_server && let Some(transport) = lock(&self.transport).clone() {
            let mut params =
                json!({ "requestId": serde_json::to_value(&key).unwrap_or(Value::Null) });
            if let Some(reason) = reason {
                params["reason"] = Value::String(reason);
            }
            let client = self.clone();
            tokio::spawn(async move {
                if let Err(error) = transport
                    .send(json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": params,
                    }))
                    .await
                {
                    client.emit_error(McpError::Transport(error.to_string()));
                }
            });
        }
    }

    fn handle_message(self: &Arc<Self>, message: &JsonRpcMessage) {
        match message {
            JsonRpcMessage::Response { id, result, error } => {
                self.handle_response(id, result, error)
            }
            JsonRpcMessage::Request { id, method, params } => {
                let client = self.clone();
                let id = id.clone();
                let method = method.clone();
                let params = params.clone();
                tokio::spawn(async move { client.handle_request(id, method, params).await });
            }
            JsonRpcMessage::Notification { method, params } => {
                self.handle_notification(method, params)
            }
        }
    }

    /// Remove the pending entry for `id`, matching `1` and `1.0` as the
    /// same JavaScript number (v0.1.6 review P3): the exact-key miss used
    /// to leave a response unclaimed until its timeout fired.
    fn take_pending(&self, id: &JsonRpcId) -> Option<PendingRequest> {
        let id = crate::protocol::normalize_own_request_id(id);
        let mut pending = lock(&self.pending);
        let key = crate::protocol::matching_key(&pending, &id)?;
        pending.remove(&key)
    }

    fn handle_response(
        &self,
        id: &JsonRpcId,
        result: &Option<Value>,
        error: &Option<JsonRpcErrorObject>,
    ) {
        let Some(entry) = self.take_pending(id) else {
            self.emit_error(McpError::Invalid(format!(
                "Received response for unknown MCP request {id}"
            )));
            return;
        };
        entry.settled.cancel();
        if let Some(token) = &entry.progress_token {
            lock(&self.progress_requests).remove(token);
        }
        let outcome = match error {
            Some(error) => Err(McpError::Rpc {
                code: error.code,
                message: error.message.clone(),
                data: error.data.clone(),
            }),
            None => Ok(result.clone().unwrap_or(Value::Null)),
        };
        let _ = entry.resolve.send(outcome);
    }

    async fn handle_request(self: Arc<Self>, id: JsonRpcId, method: String, params: Value) {
        let Some(transport) = lock(&self.transport).clone() else {
            return;
        };
        let handler = lock(&self.request_handlers).get(&method).cloned();
        let Some(handler) = handler else {
            if let Err(error) = transport
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": JSON_RPC_ERROR_METHOD_NOT_FOUND,
                        "message": format!("Method not found: {method}"),
                    },
                }))
                .await
            {
                self.emit_error(McpError::Transport(error.to_string()));
            }
            return;
        };
        let controller = CancellationToken::new();
        lock(&self.incoming).insert(id.clone(), controller.clone());
        let outcome = tokio::select! {
            result = handler(params) => result,
            () = controller.cancelled() => Err(McpError::Aborted),
        };
        lock(&self.incoming).remove(&id);
        let response = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => match error {
                McpError::Rpc {
                    code,
                    message,
                    data,
                } => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": message, "data": data },
                }),
                other => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": JSON_RPC_ERROR_INTERNAL, "message": other.to_string() },
                }),
            },
        };
        if let Err(error) = transport.send(response).await {
            self.emit_error(McpError::Transport(error.to_string()));
        }
    }

    fn handle_notification(self: &Arc<Self>, method: &str, params: &Value) {
        if method == "notifications/progress" {
            self.handle_progress(params);
        } else if method == "notifications/cancelled" {
            self.handle_cancelled(params);
        } else if method == "notifications/subscriptions/acknowledged" {
            self.handle_subscription_acknowledged(params);
        }
        let listeners = lock(&self.notification_listeners)
            .get(method)
            .map(|entries| {
                entries
                    .iter()
                    .map(|(_, listener)| listener.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for listener in listeners {
            listener(params);
        }
    }

    /// `handleProgress` (client.ts:466): re-arms the request timeout.
    fn handle_progress(self: &Arc<Self>, params: &Value) {
        let Some(token) = params
            .get("progressToken")
            .and_then(crate::protocol::parse_json_rpc_id)
        else {
            return;
        };
        if params.get("progress").and_then(Value::as_f64).is_none() {
            return;
        }
        let token = crate::protocol::normalize_own_request_id(&token);
        let Some(request_id) = ({
            let progress_requests = lock(&self.progress_requests);
            crate::protocol::matching_key(&progress_requests, &token)
                .and_then(|key| progress_requests.get(&key).cloned())
        }) else {
            return;
        };
        let on_progress = {
            let pending = lock(&self.pending);
            match pending.get(&request_id) {
                Some(entry) => entry.on_progress.clone(),
                None => return,
            }
        };
        // `handleProgress` re-arms the request timeout.
        self.arm_timeout(&request_id);
        if let Some(callback) = on_progress
            && let Ok(progress) = serde_json::from_value::<ProgressNotification>(params.clone())
        {
            callback(&progress);
        }
    }

    /// `handleSubscriptionAcknowledged` (client.ts:476).
    fn handle_subscription_acknowledged(&self, params: &Value) {
        let Some(id) = subscription_id_of(params)
            .and_then(parse_json_rpc_id)
            .map(|id| normalize_own_request_id(&id))
        else {
            return;
        };
        let mut subscriptions = lock(&self.subscriptions);
        let Some(key) = matching_key(&subscriptions, &id) else {
            return;
        };
        if let Some(entry) = subscriptions.get_mut(&key)
            && let Some(acknowledge) = entry.acknowledge.take()
        {
            let _ = acknowledge.send(read_subscription_filter(params));
        }
    }

    /// `handleCancelled` (client.ts:483): servers cancel requests they sent,
    /// and on the stateless revision end subscriptions this way.
    fn handle_cancelled(&self, params: &Value) {
        let Some(request_id) = params.get("requestId").filter(|value| !value.is_null()) else {
            return;
        };
        let Some(id) = crate::protocol::parse_json_rpc_id(request_id) else {
            return;
        };
        if let Some(controller) = {
            let incoming = lock(&self.incoming);
            crate::protocol::matching_key(&incoming, &id)
                .and_then(|key| incoming.get(&key).cloned())
        } {
            controller.cancel();
        }
        let normalized = normalize_own_request_id(&id);
        let ended = {
            let subscriptions = lock(&self.subscriptions);
            crate::protocol::matching_key(&subscriptions, &normalized)
                .and_then(|key| subscriptions.get(&key))
                .map(|entry| {
                    entry.ended.store(true, Ordering::SeqCst);
                })
        };
        if ended.is_some() {
            // No transport handle is available here; the caller cancels the
            // pending request through the normal cancel path.
            let entry = {
                let mut pending = lock(&self.pending);
                crate::protocol::matching_key(&pending, &normalized)
                    .and_then(|key| pending.remove(&key))
            };
            if let Some(entry) = entry {
                entry.settled.cancel();
                if let Some(token) = &entry.progress_token {
                    lock(&self.progress_requests).remove(token);
                }
                let _ = entry.resolve.send(Err(McpError::ConnectionClosed(
                    "MCP subscription ended".to_owned(),
                )));
            }
        }
    }

    fn handle_transport_close(self: &Arc<Self>) {
        self.mark_closed(McpError::connection_closed());
    }

    /// `markClosed` (client.ts:514): idempotent.
    fn mark_closed(&self, error: McpError) {
        let was_closed = {
            let mut state = lock(&self.state);
            let was_closed = *state == ClientState::Closed;
            *state = ClientState::Closed;
            was_closed
        };
        for (_, entry) in lock(&self.pending).drain() {
            entry.settled.cancel();
            let _ = entry.resolve.send(Err(error.clone()));
        }
        for (_, controller) in lock(&self.incoming).drain() {
            controller.cancel();
        }
        lock(&self.progress_requests).clear();
        lock(&self.subscriptions).clear();
        if was_closed {
            return;
        }
        if *lock(&self.closed_emitted) {
            return;
        }
        *lock(&self.closed_emitted) = true;
        for (_, listener) in lock(&self.close_listeners).clone() {
            listener();
        }
    }

    fn emit_error(&self, error: McpError) {
        for (_, listener) in lock(&self.error_listeners).clone() {
            listener(&error);
        }
    }
}

/// `{ ...params, ...input }` (client.ts:530): the params that answer a
/// result asking for more.
fn merge_params(params: Option<&Value>, input: &Map<String, Value>) -> Option<Value> {
    let mut merged = match params {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    for (key, value) in input {
        merged.insert(key.clone(), value.clone());
    }
    if merged.is_empty() && params.is_none() && input.is_empty() {
        None
    } else {
        Some(Value::Object(merged))
    }
}

/// `initializeRejection` (client.ts:240): what a failed `initialize` tells
/// about the server.
fn initialize_rejection(error: &McpError) -> Option<&'static str> {
    let code = match error {
        McpError::Rpc { code, .. } => Some(Some(*code)),
        McpError::HttpError {
            status: 400, body, ..
        } => {
            Some(crate::transport::streamable_http::json_rpc_error_in(body).map(|error| error.code))
        }
        _ => None,
    }?;
    Some(match code {
        Some(code) if STATELESS_ERROR_CODES.contains(&code) => "stateless",
        _ => "unknown",
    })
}

/// `isConnectionLost` (client.ts:253): the connection closed under a request.
fn is_connection_lost(error: &McpError) -> bool {
    match error {
        McpError::ConnectionClosed(_) => true,
        McpError::Network(message) | McpError::Transport(message) => {
            message.contains("EPIPE") || message.contains("Broken pipe")
        }
        _ => false,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
