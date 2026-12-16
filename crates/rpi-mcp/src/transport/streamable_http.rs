//! streamable HTTP transport (port of
//! `packages/mcp/src/transports/streamable-http.ts` @ 23b38e60,
//! v1.10.0; first ported @ b4afdddf, v1.5.2).
//!
//! POST carries requests/notifications; responses arrive as JSON or as an
//! SSE stream on the POST response, and the server may additionally expose a
//! GET SSE stream for server-to-client messages. 401 (or 403 asking for
//! more scope) is handed to the [`AuthProvider`] once. SSE streams resume
//! with `Last-Event-ID` and reconnect with exponential backoff.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{DEFAULT_MAX_MESSAGE_BYTES, McpTransport, McpTransportError, TransportEvents};
use crate::auth_provider::{AuthProvider, UnauthorizedContext};
use crate::http_headers::standard_request_headers;
use crate::protocol::{
    JSON_RPC_ERROR_INTERNAL, JsonRpcErrorObject, JsonRpcId, JsonRpcMessage,
    is_json_rpc_notification, is_json_rpc_request, parse_json_rpc_id, parse_json_rpc_message,
};
use crate::types::STATELESS_PROTOCOL_VERSION;

/// `MAX_ERROR_BODY_BYTES` (streamable-http.ts:16).
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
/// `ERROR_MESSAGE_BODY_CHARS` (streamable-http.ts:17).
const ERROR_MESSAGE_BODY_CHARS: usize = 500;
/// `DEFAULT_RECONNECT_INITIAL_DELAY_MS` (streamable-http.ts:18).
const DEFAULT_RECONNECT_INITIAL_DELAY_MS: u64 = 1_000;
/// `DEFAULT_RECONNECT_MAX_DELAY_MS` (streamable-http.ts:19).
const DEFAULT_RECONNECT_MAX_DELAY_MS: u64 = 30_000;
/// `DEFAULT_RECONNECT_MAX_RETRIES` (streamable-http.ts:20).
const DEFAULT_RECONNECT_MAX_RETRIES: u32 = 5;

/// `StreamableHttpReconnectOptions` (streamable-http.ts:83).
#[derive(Debug, Clone)]
pub struct StreamableHttpReconnectOptions {
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub max_retries: u32,
}

impl Default for StreamableHttpReconnectOptions {
    fn default() -> Self {
        Self {
            initial_delay_ms: DEFAULT_RECONNECT_INITIAL_DELAY_MS,
            max_delay_ms: DEFAULT_RECONNECT_MAX_DELAY_MS,
            max_retries: DEFAULT_RECONNECT_MAX_RETRIES,
        }
    }
}

/// `StreamableHttpTransportOptions` (streamable-http.ts:94).
#[derive(Clone)]
pub struct StreamableHttpTransportOptions {
    pub url: String,
    pub headers: HashMap<String, String>,
    /// Injectable HTTP client (tests); the default client otherwise.
    pub client: Option<reqwest::Client>,
    /// Open the server-to-client GET stream after initialization
    /// (default: true).
    pub open_get_stream: bool,
    pub max_message_bytes: Option<usize>,
    pub auth_provider: Option<Arc<dyn AuthProvider>>,
    pub reconnect: StreamableHttpReconnectOptions,
}

impl StreamableHttpTransportOptions {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: HashMap::new(),
            client: None,
            open_get_stream: true,
            max_message_bytes: None,
            auth_provider: None,
            reconnect: StreamableHttpReconnectOptions::default(),
        }
    }
}

/// `SseEvent` (streamable-http.ts:22).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

/// `ConsumeSseOptions` (streamable-http.ts:28).
pub struct ConsumeSseOptions<'a> {
    pub max_event_bytes: usize,
    pub on_event: &'a mut (dyn FnMut(SseEvent) + Send),
    pub on_id: &'a mut (dyn FnMut(&str) + Send),
    pub on_retry: &'a mut (dyn FnMut(u64) + Send),
}

#[cfg(test)]
thread_local! {
    /// Bytes examined by the SSE line scan on this thread since the last
    /// [`take_scanned_bytes`] (V110-08 R4.4.2 count invariant; test support,
    /// inert otherwise).
    static SCANNED_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_scanned(bytes: usize) {
    SCANNED_BYTES.with(|count| count.set(count.get() + bytes as u64));
}

#[cfg(not(test))]
fn note_scanned(_bytes: usize) {}

/// Bytes examined by the SSE line scan since the last call (test support for
/// the R4.4.2 linearity invariant; inert otherwise).
#[cfg(test)]
pub(crate) fn take_scanned_bytes() -> u64 {
    SCANNED_BYTES.with(std::cell::Cell::take)
}

/// Per-event SSE parse state of [`consume_sse_stream`] (the local variables of
/// upstream `consumeSseStream`, streamable-http.ts:39-140).
#[derive(Default)]
struct SseEventParser {
    /// Bytes at the start of the buffered pending line already examined and
    /// known to hold no delimiter: a chunk is scanned only from here, so a
    /// line arriving in many chunks is measured and scanned once (#12224;
    /// upstream `pendingLineBytes`).
    scanned: usize,
    /// The last chunk ended with CR, so a leading LF of the next chunk
    /// completes that CRLF instead of starting an empty line.
    skip_leading_lf: bool,
    event_name: Option<String>,
    event_id: Option<String>,
    data_lines: Vec<String>,
    /// Bytes of the pending event's `data` lines including the `"\n"` joins,
    /// so an event streamed as many short lines without a terminating blank
    /// line cannot grow without bound.
    data_bytes: usize,
}

impl SseEventParser {
    fn dispatch(&mut self, options: &mut ConsumeSseOptions<'_>) {
        if self.data_lines.is_empty() {
            self.event_name = None;
            self.event_id = None;
            return;
        }
        let data = std::mem::take(&mut self.data_lines).join("\n");
        (options.on_event)(SseEvent {
            event: self.event_name.take(),
            data,
            id: self.event_id.take(),
        });
        self.data_bytes = 0;
    }

    fn process_line(
        &mut self,
        raw_line: &[u8],
        options: &mut ConsumeSseOptions<'_>,
    ) -> Result<(), McpTransportError> {
        let raw_line = String::from_utf8_lossy(raw_line);
        let line = raw_line.as_ref();
        if line.is_empty() {
            self.dispatch(options);
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }
        let (field, value) = match line.find(':') {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line, ""),
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "data" => {
                self.data_bytes += value.len() + usize::from(!self.data_lines.is_empty());
                if self.data_bytes > options.max_event_bytes {
                    return Err(McpTransportError::Other(format!(
                        "MCP SSE event exceeds {} bytes",
                        options.max_event_bytes
                    )));
                }
                self.data_lines.push(value.to_owned());
            }
            "event" => self.event_name = Some(value.to_owned()),
            "id" => {
                if !value.contains('\0') {
                    self.event_id = Some(value.to_owned());
                    (options.on_id)(value);
                }
            }
            "retry" => {
                if !value.is_empty()
                    && value.bytes().all(|byte| byte.is_ascii_digit())
                    && let Ok(delay) = value.parse::<u64>()
                {
                    (options.on_retry)(delay);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Consumes every complete line of `buffered`. Only the bytes not yet
    /// examined are scanned: the scan starts at `scanned`, the length of the
    /// pending line prefix that already held no delimiter.
    fn consume_complete_lines(
        &mut self,
        buffered: &mut Vec<u8>,
        options: &mut ConsumeSseOptions<'_>,
    ) -> Result<(), McpTransportError> {
        let mut start = 0;
        let mut index = self.scanned;
        note_scanned(buffered.len() - index);
        while index < buffered.len() {
            let delimiter = buffered[index];
            if !matches!(delimiter, b'\r' | b'\n') {
                index += 1;
                continue;
            }
            self.process_line(&buffered[start..index], options)?;
            if delimiter == b'\r' {
                if buffered.get(index + 1) == Some(&b'\n') {
                    index += 1;
                } else if index + 1 == buffered.len() {
                    self.skip_leading_lf = true;
                }
            }
            index += 1;
            start = index;
        }
        if start > 0 {
            buffered.drain(..start);
        }
        // Every byte left in `buffered` was examined by this pass.
        self.scanned = buffered.len();
        Ok(())
    }

    /// End of stream: a CRLF split across the last chunks, the remaining
    /// lines, the unterminated last line and the pending event.
    fn finish(
        &mut self,
        buffered: &mut Vec<u8>,
        options: &mut ConsumeSseOptions<'_>,
    ) -> Result<(), McpTransportError> {
        if self.skip_leading_lf && buffered.first() == Some(&b'\n') {
            buffered.remove(0);
            self.scanned = self.scanned.saturating_sub(1);
        }
        self.consume_complete_lines(buffered, options)?;
        if !buffered.is_empty() {
            self.process_line(buffered, options)?;
        }
        self.dispatch(options);
        Ok(())
    }
}

/// `consumeSseStream` (streamable-http.ts:39): incremental SSE decoding with
/// per-event size accounting so half-open events cannot grow unbounded.
pub async fn consume_sse_stream<S>(
    stream: S,
    options: &mut ConsumeSseOptions<'_>,
) -> Result<(), McpTransportError>
where
    S: Stream<Item = Result<Bytes, McpTransportError>> + Unpin,
{
    let mut stream = stream;
    let mut buffered: Vec<u8> = Vec::new();
    let mut at_stream_start = true;
    let mut parser = SseEventParser::default();

    while let Some(chunk) = stream.next().await {
        let mut chunk = chunk?;
        if parser.skip_leading_lf && !chunk.is_empty() {
            if chunk.first() == Some(&b'\n') {
                chunk = chunk.slice(1..);
            }
            parser.skip_leading_lf = false;
        }
        buffered.extend_from_slice(&chunk);
        if at_stream_start && buffered.len() >= 3 {
            // A leading UTF-8 BOM would otherwise turn the first `data`
            // field into `\u{FEFF}data` and drop the event (v0.1.6 review
            // P3). The check waits for three bytes so a split BOM still
            // matches.
            if buffered.starts_with(&[0xEF, 0xBB, 0xBF]) {
                buffered.drain(..3);
                // Nothing has been examined before the first line scan.
                parser.scanned = 0;
            }
            at_stream_start = false;
        }
        parser.consume_complete_lines(&mut buffered, options)?;
        if buffered.len() > options.max_event_bytes {
            return Err(McpTransportError::Other(format!(
                "MCP SSE event exceeds {} bytes",
                options.max_event_bytes
            )));
        }
    }
    parser.finish(&mut buffered, options)
}

type BodyStream = Pin<Box<dyn Stream<Item = Result<Bytes, McpTransportError>> + Send>>;

#[derive(Default)]
struct StreamCursor {
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
    /// Whether the stream delivered any event since it was (re)opened.
    received: bool,
}

fn content_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
}

/// `needsAuthorization` (streamable-http.ts:168): 401, or 403 with an
/// `insufficient_scope` bearer challenge (step-up authorization).
fn needs_authorization(response: &reqwest::Response) -> bool {
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return true;
    }
    if response.status() != reqwest::StatusCode::FORBIDDEN {
        return false;
    }
    www_authenticate(response).is_some_and(|header| insufficient_scope_challenge(&header))
}

fn insufficient_scope_challenge(header: &str) -> bool {
    header
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter_map(|part| part.split_once('='))
        .any(|(name, value)| {
            name.eq_ignore_ascii_case("error")
                && value
                    .trim_matches('"')
                    .eq_ignore_ascii_case("insufficient_scope")
        })
}

fn www_authenticate(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// `isTransientStatus` (streamable-http.ts:173): statuses worth retrying
/// when a stream fails to (re)open.
fn is_transient_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

/// `describeHttpFailure` (streamable-http.ts:185).
fn describe_http_failure(status: u16, body: &str) -> String {
    let text = body.trim();
    let snippet = if text.chars().count() > ERROR_MESSAGE_BODY_CHARS {
        let prefix: String = text.chars().take(ERROR_MESSAGE_BODY_CHARS - 3).collect();
        format!("{prefix}...")
    } else {
        text.to_owned()
    };
    if snippet.is_empty() {
        format!("MCP HTTP request failed with status {status}")
    } else {
        format!("MCP HTTP request failed with status {status}: {snippet}")
    }
}

fn http_error(
    status: u16,
    message: impl Into<String>,
    body: impl Into<String>,
) -> McpTransportError {
    McpTransportError::http(status, message, body)
}

/// The JSON-RPC error in an HTTP error body, which servers on the stateless
/// revision send with 4xx statuses (`jsonRpcErrorIn`, streamable-http.ts:251).
pub fn json_rpc_error_in(body: &str) -> Option<JsonRpcErrorObject> {
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    let object = parsed.as_object()?;
    if object.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        return None;
    }
    let error = object.get("error")?.as_object()?;
    let code = error.get("code").and_then(|value| {
        value.as_i64().or_else(|| {
            value
                .as_f64()
                .filter(|code| code.fract() == 0.0)
                .map(|code| code as i64)
        })
    })?;
    let message = error.get("message")?.as_str()?.to_owned();
    let data = error.get("data").cloned();
    Some(JsonRpcErrorObject {
        code,
        message,
        data,
    })
}

/// `isRetryable` (streamable-http.ts:495): network failures and transient
/// statuses are retried; auth, session, and protocol errors are not.
fn is_retryable(error: &McpTransportError) -> bool {
    match error {
        McpTransportError::Http { status, .. } => is_transient_status(*status),
        McpTransportError::Io(_) => true,
        _ => false,
    }
}

fn map_reqwest_error(error: reqwest::Error) -> McpTransportError {
    McpTransportError::Io(error.to_string())
}

/// Box a response body as a byte stream of transport errors.
fn body_stream(response: reqwest::Response) -> BodyStream {
    Box::pin(
        response
            .bytes_stream()
            .map(|chunk| chunk.map_err(map_reqwest_error)),
    )
}

#[derive(Default)]
struct BodyText {
    text: String,
    truncated: bool,
}

async fn read_body_text_stream(
    mut stream: BodyStream,
    max_bytes: usize,
) -> Result<BodyText, McpTransportError> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let remaining = max_bytes.saturating_sub(bytes.len());
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    drop(stream);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(BodyText { text, truncated })
}

async fn read_body_text(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<BodyText, McpTransportError> {
    read_body_text_stream(body_stream(response), max_bytes).await
}

/// State shared between the transport and the detached stream readers.
struct HttpShared {
    url: Url,
    http: reqwest::Client,
    options: StreamableHttpTransportOptions,
    controller: CancellationToken,
    closed: AtomicBool,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    /// MCP 2026-07-28: no session, `Mcp-Method` and `Mcp-Name` headers,
    /// response streams that cannot be resumed, and closing a request's
    /// response stream cancels it.
    stateless: AtomicBool,
    /// Access token of the latest request, which `close()` reuses instead
    /// of asking the auth provider (streamable-http.ts:198).
    last_token: Mutex<Option<String>>,
    events: Arc<TransportEvents>,
}

impl HttpShared {
    /// `headers()` (streamable-http.ts:303-307): resolve the token and
    /// record it for `close()`.
    async fn headers(
        &self,
        extra: &[(String, String)],
    ) -> Result<(reqwest::header::HeaderMap, Option<String>), McpTransportError> {
        let token = match &self.options.auth_provider {
            Some(auth) => auth.token().await,
            None => None,
        };
        *lock(&self.last_token) = token.clone();
        Ok((self.build_headers(extra, token.as_deref()), token))
    }

    /// `buildHeaders(extra, token)` (streamable-http.ts:310-318).
    fn build_headers(
        &self,
        extra: &[(String, String)],
        token: Option<&str>,
    ) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in &self.options.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        for (name, value) in extra {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        if let Some(session) = lock(&self.session_id).clone()
            && let Ok(value) = reqwest::header::HeaderValue::from_str(&session)
        {
            headers.insert("Mcp-Session-Id", value);
        }
        if let Some(version) = lock(&self.protocol_version).clone()
            && let Ok(value) = reqwest::header::HeaderValue::from_str(&version)
        {
            headers.insert("MCP-Protocol-Version", value);
        }
        if let Some(token) = token
            && let Ok(header) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        {
            headers.insert(reqwest::header::AUTHORIZATION, header);
        }
        headers
    }

    /// `authorizedFetch` (streamable-http.ts:307): a 401 (or 403 asking for
    /// more scope) is handed to the auth provider once and the request is
    /// retried with the credentials it left behind.
    async fn authorized_fetch(
        &self,
        method: reqwest::Method,
        extra: Vec<(String, String)>,
        body: Option<String>,
        signal: Option<&tokio_util::sync::CancellationToken>,
        abort_fetch: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<reqwest::Response, McpTransportError> {
        let mut attempt = 0;
        loop {
            let (headers, token) = self.headers(&extra).await?;
            // The sender may have given up while the shared authorization
            // recovery was in progress; do not dispatch (or retry) then.
            if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return Err(McpTransportError::Aborted);
            }
            let mut request = self
                .http
                .request(method.clone(), self.url.clone())
                .headers(headers);
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let response = match abort_fetch {
                Some(abort) => tokio::select! {
                    biased;
                    () = self.controller.cancelled() => return Err(McpTransportError::ConnectionClosed),
                    () = abort.cancelled() => return Err(McpTransportError::Aborted),
                    result = request.send() => result.map_err(map_reqwest_error)?,
                },
                None => tokio::select! {
                    biased;
                    () = self.controller.cancelled() => return Err(McpTransportError::ConnectionClosed),
                    result = request.send() => result.map_err(map_reqwest_error)?,
                },
            };
            let provider = self.options.auth_provider.clone();
            if attempt > 0 || provider.is_none() || !needs_authorization(&response) {
                return Ok(response);
            }
            let provider = provider.expect("checked");
            let context = UnauthorizedContext {
                status: response.status().as_u16(),
                www_authenticate: www_authenticate(&response),
                server_url: self.url.clone(),
                token,
            };
            attempt += 1;
            let result = provider.on_unauthorized(context).await;
            drop(response);
            match result {
                Ok(()) => {}
                Err(crate::protocol::McpError::AuthorizationRequired) => {
                    return Err(McpTransportError::AuthorizationRequired);
                }
                Err(error) => return Err(McpTransportError::Other(error.to_string())),
            }
        }
    }

    async fn read_body(
        &self,
        response: reqwest::Response,
        max_bytes: usize,
    ) -> Result<BodyText, McpTransportError> {
        tokio::select! {
            biased;
            () = self.controller.cancelled() => Err(McpTransportError::ConnectionClosed),
            result = read_body_text(response, max_bytes) => result,
        }
    }

    /// `checkResponse` (streamable-http.ts:354).
    async fn check_response(
        &self,
        response: reqwest::Response,
    ) -> Result<reqwest::Response, McpTransportError> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = self
            .read_body(response, MAX_ERROR_BODY_BYTES)
            .await
            .map(|body| body.text)
            .unwrap_or_default();
        if status == 401 {
            return Err(McpTransportError::AuthRequired {
                www_authenticate: headers
                    .get(reqwest::header::WWW_AUTHENTICATE)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
                body,
            });
        }
        if status == 404 && lock(&self.session_id).is_some() {
            return Err(McpTransportError::SessionExpired { body });
        }
        Err(http_error(
            status,
            describe_http_failure(status, &body),
            body,
        ))
    }

    fn capture_session(&self, response: &reqwest::Response) {
        if self.stateless.load(Ordering::SeqCst) {
            return;
        }
        if let Some(value) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            *lock(&self.session_id) = Some(value.to_owned());
        }
    }

    /// `reconnectDelay` (streamable-http.ts:503).
    fn reconnect_delay(&self, attempt: u32, server_delay_ms: Option<u64>) -> u64 {
        if let Some(server_delay) = server_delay_ms {
            return server_delay;
        }
        self.options
            .reconnect
            .initial_delay_ms
            .saturating_mul(2u64.saturating_pow(attempt))
            .min(self.options.reconnect.max_delay_ms)
    }

    /// `sleep` (streamable-http.ts:515): `false` when the transport closed
    /// while waiting.
    async fn sleep(&self, ms: u64) -> bool {
        tokio::select! {
            () = self.controller.cancelled() => false,
            () = tokio::time::sleep(Duration::from_millis(ms)) => true,
        }
    }

    /// `openSseStream` (streamable-http.ts:481). `None` when the server
    /// answers 405 (no GET stream).
    async fn open_sse_stream(
        &self,
        last_event_id: Option<&str>,
    ) -> Result<Option<BodyStream>, McpTransportError> {
        let mut extra = vec![("accept".to_owned(), "text/event-stream".to_owned())];
        if let Some(last_event_id) = last_event_id {
            extra.push(("last-event-id".to_owned(), last_event_id.to_owned()));
        }
        let response = self
            .authorized_fetch(reqwest::Method::GET, extra, None, None, None)
            .await?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(None);
        }
        let response = self.check_response(response).await?;
        self.capture_session(&response);
        let content_type = content_type(&response);
        if content_type.as_deref() != Some("text/event-stream") {
            return Err(http_error(
                response.status().as_u16(),
                format!(
                    "Unsupported MCP GET response content type: {}",
                    content_type.unwrap_or_else(|| "missing".to_owned())
                ),
                String::new(),
            ));
        }
        Ok(Some(body_stream(response)))
    }

    /// `consumeSse` (streamable-http.ts:369): parse events, deliver messages
    /// through `on_message` first (the response-stream answered flag), then
    /// emit them on the shared bus.
    async fn consume_sse(
        &self,
        stream: BodyStream,
        cursor: &mut StreamCursor,
        mut on_message: Option<&mut (dyn FnMut(&JsonRpcMessage) + Send)>,
    ) -> Result<(), McpTransportError> {
        let max_event_bytes = self
            .options
            .max_message_bytes
            .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES);
        let events = self.events.clone();
        let mut parse_errors: Vec<McpTransportError> = Vec::new();
        let last_event_id = &mut cursor.last_event_id;
        let retry_ms = &mut cursor.retry_ms;
        let received = &mut cursor.received;
        {
            let mut options = ConsumeSseOptions {
                max_event_bytes,
                on_event: &mut |event| {
                    *received = true;
                    // Events without data prime resumption; other event types
                    // are not JSON-RPC.
                    if event.data.trim().is_empty()
                        || event.event.as_deref().is_some_and(|name| name != "message")
                    {
                        return;
                    }
                    match serde_json::from_str::<serde_json::Value>(&event.data)
                        .ok()
                        .and_then(parse_json_rpc_message)
                    {
                        Some(message) => {
                            if let Some(callback) = on_message.as_deref_mut() {
                                callback(&message);
                            }
                            events.emit_message(&message);
                        }
                        None => parse_errors.push(McpTransportError::Other(
                            "MCP SSE event is not a valid JSON-RPC message".to_owned(),
                        )),
                    }
                },
                on_id: &mut |id| *last_event_id = Some(id.to_owned()),
                on_retry: &mut |delay| *retry_ms = Some(delay),
            };
            tokio::select! {
                biased;
                () = self.controller.cancelled() => return Err(McpTransportError::ConnectionClosed),
                result = consume_sse_stream(stream, &mut options) => result?,
            }
        }
        for error in parse_errors {
            self.events.emit_error(&error);
        }
        Ok(())
    }

    /// `consumeResponseStream` (streamable-http.ts:407): read the SSE stream
    /// answering one request; when it ends or breaks before the response
    /// arrives and the server assigned event IDs, resume it with GET and
    /// `Last-Event-ID`. Otherwise only this request fails.
    async fn consume_response_stream(
        self: &Arc<Self>,
        first: BodyStream,
        request_id: JsonRpcId,
        signal: Option<CancellationToken>,
    ) {
        let mut cursor = StreamCursor::default();
        let mut answered = false;
        let mut failure: Option<McpTransportError> = None;
        let mut stream = Some(first);
        let mut attempt = 0u32;
        loop {
            if let Some(current) = stream.take() {
                let answered_flag = &mut answered;
                let mut on_message = |message: &JsonRpcMessage| {
                    if let JsonRpcMessage::Response { id, .. } = message
                        // Numeric identity (v0.1.6 review round 2, O2): the
                        // client id `1` and a server echo `1.0` are the same
                        // JavaScript number; exact `==` left the stream
                        // "unanswered", triggering a spurious GET resume and
                        // an "unknown request" error after the response had
                        // already been consumed.
                        && crate::protocol::normalize_own_request_id(id).numerically_eq(&request_id)
                    {
                        *answered_flag = true;
                    }
                };
                let result = match &signal {
                    Some(signal) => tokio::select! {
                        biased;
                        () = signal.cancelled() => return,
                        result = self.consume_sse(current, &mut cursor, Some(&mut on_message)) => result,
                    },
                    None => {
                        self.consume_sse(current, &mut cursor, Some(&mut on_message))
                            .await
                    }
                };
                failure = result.err();
            }
            if answered || self.closed.load(Ordering::SeqCst) {
                return;
            }
            if signal
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                return;
            }
            if let Some(error) = &failure
                && !is_retryable(error)
            {
                break;
            }
            if self.stateless.load(Ordering::SeqCst) {
                break;
            }
            let Some(last_event_id) = cursor.last_event_id.clone() else {
                break;
            };
            if attempt >= self.options.reconnect.max_retries {
                break;
            }
            if cursor.received {
                attempt = 0;
            }
            cursor.received = false;
            let delay = self.reconnect_delay(attempt, cursor.retry_ms);
            attempt += 1;
            if !self.sleep(delay).await {
                return;
            }
            match self.open_sse_stream(Some(&last_event_id)).await {
                Ok(Some(next)) => stream = Some(next),
                Ok(None) => break,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let reason = match failure {
            Some(error) => error.to_string(),
            None => "stream ended without a response".to_owned(),
        };
        self.events.emit_message(&JsonRpcMessage::Response {
            id: request_id,
            result: None,
            error: Some(crate::protocol::JsonRpcErrorObject {
                code: JSON_RPC_ERROR_INTERNAL,
                message: format!("MCP response stream failed: {reason}"),
                data: None,
            }),
        });
    }

    /// `runGetStream` (streamable-http.ts:452): keep the server-to-client
    /// stream open, reconnecting with backoff when it drops.
    async fn run_get_stream(self: Arc<Self>) {
        let mut cursor = StreamCursor::default();
        let mut attempt = 0u32;
        while !self.closed.load(Ordering::SeqCst) {
            match self.open_sse_stream(cursor.last_event_id.as_deref()).await {
                Ok(Some(stream)) => {
                    if self.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let opened_at = tokio::time::Instant::now();
                    match self.consume_sse(stream, &mut cursor, None).await {
                        Ok(()) => {}
                        Err(error) => {
                            if self.closed.load(Ordering::SeqCst) {
                                return;
                            }
                            if !is_retryable(&error) {
                                self.events.emit_error(&error);
                                return;
                            }
                        }
                    }
                    // A stream that stayed up for a while counts as healthy,
                    // even if it was idle.
                    if cursor.received
                        || opened_at.elapsed()
                            > Duration::from_millis(self.options.reconnect.max_delay_ms)
                    {
                        attempt = 0;
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    if self.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    if !is_retryable(&error) {
                        self.events.emit_error(&error);
                        return;
                    }
                }
            }
            cursor.received = false;
            if attempt >= self.options.reconnect.max_retries {
                self.events.emit_error(&McpTransportError::Other(
                    "MCP server-to-client stream dropped and could not be reopened".to_owned(),
                ));
                return;
            }
            let delay = self.reconnect_delay(attempt, cursor.retry_ms);
            attempt += 1;
            if !self.sleep(delay).await {
                return;
            }
        }
    }
}

/// `StreamableHttpTransport` (streamable-http.ts:216).
pub struct StreamableHttpTransport {
    shared: Arc<HttpShared>,
    started: AtomicBool,
    get_stream_started: AtomicBool,
}

impl StreamableHttpTransport {
    pub fn new(options: StreamableHttpTransportOptions) -> Result<Self, McpTransportError> {
        let url = Url::parse(&options.url).map_err(|error| {
            McpTransportError::Other(format!("invalid MCP server URL: {error}"))
        })?;
        let http = options.client.clone().unwrap_or_default();
        Ok(Self {
            shared: Arc::new(HttpShared {
                url,
                http,
                options,
                controller: CancellationToken::new(),
                closed: AtomicBool::new(false),
                session_id: Mutex::new(None),
                protocol_version: Mutex::new(None),
                stateless: AtomicBool::new(false),
                last_token: Mutex::new(None),
                events: Arc::new(TransportEvents::default()),
            }),
            started: AtomicBool::new(false),
            get_stream_started: AtomicBool::new(false),
        })
    }

    /// URL the transport posts to.
    pub fn url(&self) -> &Url {
        &self.shared.url
    }

    /// `get sessionId` (streamable-http.ts:240).
    pub fn session_id(&self) -> Option<String> {
        lock(&self.shared.session_id).clone()
    }

    fn start_get_stream(&self) {
        if !self.shared.options.open_get_stream
            || self.get_stream_started.swap(true, Ordering::SeqCst)
            || self.shared.closed.load(Ordering::SeqCst)
        {
            return;
        }
        let shared = self.shared.clone();
        tokio::spawn(async move { shared.run_get_stream().await });
    }
}

#[async_trait]
impl McpTransport for StreamableHttpTransport {
    async fn start(&self) -> Result<(), McpTransportError> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(McpTransportError::Other(
                "MCP streamable HTTP transport already started".to_owned(),
            ));
        }
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(McpTransportError::ConnectionClosed);
        }
        Ok(())
    }

    async fn send(&self, message: serde_json::Value) -> Result<(), McpTransportError> {
        self.send_with_options(message, Default::default()).await
    }

    async fn send_with_options(
        &self,
        message: serde_json::Value,
        options: crate::transport::McpTransportSendOptions,
    ) -> Result<(), McpTransportError> {
        if !self.started.load(Ordering::SeqCst) || self.shared.closed.load(Ordering::SeqCst) {
            return Err(McpTransportError::ConnectionClosed);
        }
        let body = serde_json::to_string(&message).map_err(|error| {
            McpTransportError::Other(format!("failed to serialize MCP message: {error}"))
        })?;
        let stateless = self.shared.stateless.load(Ordering::SeqCst);
        let stateless_request = stateless && is_json_rpc_request(&message);
        // Aborting the request's response stream already cancelled it.
        if stateless
            && is_json_rpc_notification(&message)
            && message.get("method").and_then(serde_json::Value::as_str)
                == Some("notifications/cancelled")
        {
            return Ok(());
        }
        let mut extra = vec![
            (
                "accept".to_owned(),
                "application/json, text/event-stream".to_owned(),
            ),
            ("content-type".to_owned(), "application/json".to_owned()),
        ];
        if stateless_request {
            if let Some(headers) = &options.headers {
                for (name, value) in headers {
                    extra.push((name.clone(), value.clone()));
                }
            }
            let params = message
                .get("params")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let method = message
                .get("method")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            for (name, value) in standard_request_headers(method, &params) {
                extra.push((name, value));
            }
        }
        let response = self
            .shared
            .authorized_fetch(
                reqwest::Method::POST,
                extra,
                Some(body),
                options.signal.as_ref(),
                if stateless_request {
                    options.signal.as_ref()
                } else {
                    None
                },
            )
            .await?;
        if stateless_request {
            let status = response.status().as_u16();
            if (400..500).contains(&status) && status != 401 {
                let body = self
                    .shared
                    .read_body(response, MAX_ERROR_BODY_BYTES)
                    .await
                    .map(|body| body.text)
                    .unwrap_or_default();
                if let Some(error) = json_rpc_error_in(&body) {
                    let id = message
                        .get("id")
                        .and_then(parse_json_rpc_id)
                        .unwrap_or(JsonRpcId::Number(serde_json::Number::from(0)));
                    self.shared.events.emit_message(&JsonRpcMessage::Response {
                        id,
                        result: None,
                        error: Some(error),
                    });
                    return Ok(());
                }
                return Err(http_error(
                    status,
                    describe_http_failure(status, &body),
                    body,
                ));
            }
        }
        let response = self.shared.check_response(response).await?;
        self.shared.capture_session(&response);

        if !is_json_rpc_request(&message) {
            // Notifications and responses are acknowledged with 202 and carry
            // no reply; ignore any body. The server-to-client stream may only
            // open once the session is initialized.
            let is_initialized = message
                .get("method")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|method| method == "notifications/initialized");
            drop(response);
            if is_initialized {
                self.start_get_stream();
            }
            return Ok(());
        }
        if response.status() == reqwest::StatusCode::ACCEPTED
            || response.status() == reqwest::StatusCode::NO_CONTENT
        {
            return Err(http_error(
                response.status().as_u16(),
                "MCP server accepted request without a response".to_owned(),
                String::new(),
            ));
        }
        let content_type = content_type(&response);
        match content_type.as_deref() {
            Some("application/json") => {
                let max_bytes = self
                    .shared
                    .options
                    .max_message_bytes
                    .unwrap_or(DEFAULT_MAX_MESSAGE_BYTES);
                let body = self.shared.read_body(response, max_bytes).await?;
                if body.truncated {
                    return Err(McpTransportError::Other(format!(
                        "MCP JSON response exceeds {max_bytes} bytes"
                    )));
                }
                let body: serde_json::Value = serde_json::from_str(&body.text)
                    .map_err(|error| McpTransportError::Other(error.to_string()))?;
                let messages = match body {
                    serde_json::Value::Array(items) => items,
                    other => vec![other],
                };
                for item in messages {
                    match parse_json_rpc_message(item) {
                        Some(message) => self.shared.events.emit_message(&message),
                        None => self.shared.events.emit_error(&McpTransportError::Other(
                            "MCP server sent an invalid JSON-RPC message".to_owned(),
                        )),
                    }
                }
                Ok(())
            }
            Some("text/event-stream") => {
                let request_id = message
                    .get("id")
                    .and_then(parse_json_rpc_id)
                    .expect("checked request");
                let shared = self.shared.clone();
                let stream = body_stream(response);
                let signal = options.signal.clone();
                tokio::spawn(async move {
                    shared
                        .consume_response_stream(stream, request_id, signal)
                        .await;
                });
                Ok(())
            }
            other => Err(http_error(
                response.status().as_u16(),
                format!(
                    "Unsupported MCP response content type: {}",
                    other.unwrap_or("missing")
                ),
                String::new(),
            )),
        }
    }

    async fn close(&self) -> Result<(), McpTransportError> {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.shared.controller.cancel();
        // Best-effort session termination, bounded to 1s. The auth provider
        // may refresh tokens over the network, so it is not asked here and
        // closing never waits for a refresh: the DELETE reuses the token of
        // the last request (streamable-http.ts:262-273).
        if self.started.load(Ordering::SeqCst) && self.session_id().is_some() {
            let shared = self.shared.clone();
            let _ = tokio::time::timeout(Duration::from_millis(1_000), async move {
                let token = lock(&shared.last_token).clone();
                let headers = shared.build_headers(&[], token.as_deref());
                let request = shared
                    .http
                    .request(reqwest::Method::DELETE, shared.url.clone())
                    .headers(headers)
                    .timeout(Duration::from_millis(1_000));
                let _ = request.send().await;
            })
            .await;
        }
        self.shared.events.emit_close();
        Ok(())
    }

    fn set_protocol_version(&self, version: &str) {
        *lock(&self.shared.protocol_version) = Some(version.to_owned());
        let stateless = version == STATELESS_PROTOCOL_VERSION;
        self.shared.stateless.store(stateless, Ordering::SeqCst);
        // A server that answered `initialize` with the stateless revision may
        // have started a session.
        if stateless {
            *lock(&self.shared.session_id) = None;
        }
    }

    fn sends_headers(&self) -> bool {
        true
    }

    fn events(&self) -> Arc<TransportEvents> {
        self.shared.events.clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_events(input: &'static [u8]) -> (Vec<SseEvent>, Vec<String>, Vec<u64>) {
        let mut events = Vec::new();
        let mut ids = Vec::new();
        let mut retries = Vec::new();
        let stream = futures::stream::iter(vec![Ok(Bytes::from_static(input))]);
        let mut options = ConsumeSseOptions {
            max_event_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            on_event: &mut |event| events.push(event),
            on_id: &mut |id| ids.push(id.to_owned()),
            on_retry: &mut |delay| retries.push(delay),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime
            .block_on(consume_sse_stream(Box::pin(stream), &mut options))
            .expect("sse parses");
        (events, ids, retries)
    }

    #[test]
    fn insufficient_scope_requires_an_exact_error_field() {
        for header in [
            r#"Bearer error="insufficient_scope""#,
            "Bearer realm=\"mcp\", error=insufficient_scope",
            "bearer ERROR=INSUFFICIENT_SCOPE",
        ] {
            assert!(insufficient_scope_challenge(header), "{header}");
        }
        for header in [
            r#"Bearer error="not_insufficient_scope""#,
            r#"Bearer not_error="insufficient_scope""#,
            r#"Bearer error="insufficient_scope_extra""#,
            "Bearer realm=\"insufficient_scope\"",
        ] {
            assert!(!insufficient_scope_challenge(header), "{header}");
        }
    }

    #[test]
    fn parses_sse_events_like_upstream() {
        let (events, ids, retries) = collect_events(
            b": comment\nevent: message\ndata: {\"a\":\nid: 7\nretry: 250\ndata: 1}\n\n",
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message"));
        assert_eq!(events[0].data, "{\"a\":\n1}");
        assert_eq!(events[0].id.as_deref(), Some("7"));
        assert_eq!(ids, vec!["7".to_owned()]);
        assert_eq!(retries, vec![250]);
    }

    /// v0.1.6 review P3: a leading UTF-8 BOM must not eat the first event.
    #[test]
    fn strips_a_leading_utf8_bom() {
        let (events, _, _) = collect_events(b"\xef\xbb\xbfdata: hello\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        // A split BOM across chunks matches too.
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from_static(b"\xef\xbb")),
            Ok(Bytes::from_static(b"\xbfdata: hi\n\n")),
        ]);
        let mut events = Vec::new();
        let mut options = ConsumeSseOptions {
            max_event_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            on_event: &mut |event| events.push(event),
            on_id: &mut |_| {},
            on_retry: &mut |_| {},
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime
            .block_on(consume_sse_stream(Box::pin(stream), &mut options))
            .expect("sse parses");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hi");
    }

    #[test]
    fn flushes_a_trailing_event_without_blank_line() {
        let (events, _, _) = collect_events(b"data: hello");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "hello");
        assert_eq!(events[0].event, None);
    }

    #[test]
    fn id_nul_and_bad_retry_are_ignored() {
        let (_, ids, retries) = collect_events(b"id: bad\0id\nretry: nope\ndata: x\n\n");
        assert!(ids.is_empty());
        assert!(retries.is_empty());
    }

    #[test]
    fn rejects_oversized_events() {
        let mut events = Vec::new();
        let mut options = ConsumeSseOptions {
            max_event_bytes: 4,
            on_event: &mut |event: SseEvent| events.push(event),
            on_id: &mut |_| {},
            on_retry: &mut |_| {},
        };
        let stream = futures::stream::iter(vec![Ok(Bytes::from_static(b"data: 12345\n\n"))]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        assert!(
            runtime
                .block_on(consume_sse_stream(Box::pin(stream), &mut options))
                .is_err()
        );
    }

    #[test]
    fn body_reader_bounds_owned_text_and_decodes_split_utf8() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let chunks = vec![
            Bytes::from_static(b"\xef"),
            Bytes::from_static(b"\xbb\xbf{\"text\":\"\xc3"),
            Bytes::from_static(b"\xa9\xe2\x82\xac\"}"),
        ];
        let body = runtime
            .block_on(read_body_text_stream(
                Box::pin(futures::stream::iter(
                    chunks.into_iter().map(Ok::<_, McpTransportError>),
                )),
                128,
            ))
            .expect("body text");
        assert!(!body.truncated);
        assert_eq!(body.text, "{\"text\":\"é€\"}");

        let body = runtime
            .block_on(read_body_text_stream(
                Box::pin(futures::stream::iter(vec![
                    Ok::<_, McpTransportError>(Bytes::from_static(b"abc")),
                    Ok::<_, McpTransportError>(Bytes::from_static(b"def")),
                ])),
                4,
            ))
            .expect("bounded body");
        assert!(body.truncated);
        assert_eq!(body.text, "abcd");
    }

    #[test]
    fn sse_recognizes_cr_lf_and_crlf_at_every_split() {
        for separator in ["\n", "\r\n", "\r"] {
            let text = ["id: 1", "data: a", "data: b", "", "data: c", "", ""].join(separator);
            for chunk_size in [1, text.len()] {
                let chunks: Vec<Result<Bytes, McpTransportError>> = text
                    .as_bytes()
                    .chunks(chunk_size)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect();
                let mut events = Vec::new();
                let mut options = ConsumeSseOptions {
                    max_event_bytes: 1024,
                    on_event: &mut |event| events.push(event),
                    on_id: &mut |_| {},
                    on_retry: &mut |_| {},
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                runtime
                    .block_on(consume_sse_stream(
                        Box::pin(futures::stream::iter(chunks)),
                        &mut options,
                    ))
                    .expect("SSE line endings");
                assert_eq!(events.len(), 2, "{separator:?} at {chunk_size}");
                assert_eq!(events[0].data, "a\nb");
                assert_eq!(events[0].id.as_deref(), Some("1"));
                assert_eq!(events[1].data, "c");
            }
        }
    }

    fn collect_chunked(chunks: Vec<&[u8]>, max_event_bytes: usize) -> (Vec<SseEvent>, ()) {
        let items: Vec<Result<Bytes, McpTransportError>> = chunks
            .iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let mut events = Vec::new();
        let mut options = ConsumeSseOptions {
            max_event_bytes,
            on_event: &mut |event| events.push(event),
            on_id: &mut |_| {},
            on_retry: &mut |_| {},
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime
            .block_on(consume_sse_stream(
                Box::pin(futures::stream::iter(items)),
                &mut options,
            ))
            .expect("sse parses");
        (events, ())
    }

    /// `packages/mcp/test/streamable-http.test.ts` "reads a large event split
    /// across many chunks in linear time" @ fb0fe823 (#12451, closes
    /// #12224): the pending line is measured and scanned once, not once per
    /// chunk.
    #[test]
    fn reads_a_large_event_split_across_many_chunks_in_linear_time() {
        let text = format!("data: {}\n\n", "x".repeat(1024 * 1024));
        let chunks: Vec<&[u8]> = text.as_bytes().chunks(4096).collect();
        let _ = take_scanned_bytes();
        let (events, _) = collect_chunked(chunks, DEFAULT_MAX_MESSAGE_BYTES);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x".repeat(1024 * 1024));
        let scanned = take_scanned_bytes();
        assert!(
            scanned <= 2 * text.len() as u64,
            "scanned {scanned} bytes for a {}-byte event",
            text.len()
        );
    }

    /// `streamable-http.test.ts:127` @ fb0fe823: a stream mixing lone CR,
    /// CRLF and LF (split across two chunks) dispatches the same two events.
    #[test]
    fn sse_dispatches_a_stream_with_mixed_line_endings() {
        let (events, ()) = collect_chunked(
            vec![
                b"id: 1\rdata: a\r\ndata: b\n\r".as_slice(),
                b"\ndata: c\r\r".as_slice(),
            ],
            1024,
        );
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "a\nb");
        assert_eq!(events[0].id.as_deref(), Some("1"));
        assert_eq!(events[1].data, "c");
    }

    /// `rejects a line that exceeds the limit before its line ending arrives`
    /// @ fb0fe823: the running pending-line size rejects a line that never
    /// ends well before the stream closes.
    #[test]
    fn rejects_a_line_that_exceeds_the_limit_before_its_line_ending_arrives() {
        let filler: &[u8] = b"xxxxxxxxxxxxxxxx";
        let mut chunks: Vec<&[u8]> = vec![b"data: "];
        chunks.extend(std::iter::repeat_n(filler, 1000));
        let items: Vec<Result<Bytes, McpTransportError>> = chunks
            .iter()
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let mut options = ConsumeSseOptions {
            max_event_bytes: 256,
            on_event: &mut |_| {},
            on_id: &mut |_| {},
            on_retry: &mut |_| {},
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let error = runtime
            .block_on(consume_sse_stream(
                Box::pin(futures::stream::iter(items)),
                &mut options,
            ))
            .expect_err("a line that never ends is rejected");
        assert!(
            error
                .to_string()
                .contains("MCP SSE event exceeds 256 bytes"),
            "{error}"
        );
    }

    struct DropTrackedStream {
        dropped: Arc<std::sync::atomic::AtomicBool>,
        sent: bool,
    }

    impl Drop for DropTrackedStream {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Stream for DropTrackedStream {
        type Item = Result<Bytes, McpTransportError>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            _context: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            if self.sent {
                std::task::Poll::Pending
            } else {
                self.sent = true;
                std::task::Poll::Ready(Some(Ok(Bytes::from_static(b"data: oversized\n\n"))))
            }
        }
    }

    #[test]
    fn oversized_sse_drops_the_open_stream() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = DropTrackedStream {
            dropped: dropped.clone(),
            sent: false,
        };
        let mut options = ConsumeSseOptions {
            max_event_bytes: 4,
            on_event: &mut |_| {},
            on_id: &mut |_| {},
            on_retry: &mut |_| {},
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        assert!(
            runtime
                .block_on(consume_sse_stream(Box::pin(stream), &mut options))
                .is_err()
        );
        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn close_cancels_an_open_sse_stream() {
        let transport = StreamableHttpTransport::new(StreamableHttpTransportOptions::new(
            "http://127.0.0.1:1/mcp",
        ))
        .expect("transport");
        let shared = transport.shared.clone();
        let stream: BodyStream = Box::pin(futures::stream::pending());
        let consumer = tokio::spawn(async move {
            let mut cursor = StreamCursor::default();
            shared.consume_sse(stream, &mut cursor, None).await
        });
        tokio::task::yield_now().await;
        transport.close().await.expect("close");
        let result = tokio::time::timeout(Duration::from_secs(1), consumer)
            .await
            .expect("SSE stops on close")
            .expect("consumer task");
        assert!(
            matches!(result, Err(McpTransportError::ConnectionClosed)),
            "{result:?}"
        );
    }

    #[test]
    fn transient_statuses_match_upstream() {
        for status in [408, 429, 500, 501, 502] {
            assert!(is_transient_status(status));
        }
        for status in [400, 401, 403, 404, 405] {
            assert!(!is_transient_status(status));
        }
    }
}
