//! The built-in `mcp` extension (port of
//! `packages/coding-agent/src/extensions/mcp/index.ts` and `ui.ts` @
//! b4afdddf): connects `mcp.json` and extension-registered servers when a
//! session starts, registers their tools, renders the `mcp_servers` system
//! prompt section and drives `/mcp`.
//!
//! `/mcp` uses the generic select/input UI primitives (the upstream
//! full-screen manager collapses into menu steps here); sign-in URLs are
//! emitted as OSC 8 hyperlinks in TUI mode.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use rpi_ext_host::api::{ExtensionApi, ExtensionCommandContext, ExtensionContext, NotifyType};
use rpi_ext_host::types::{EVENT_MCP_SERVERS_CHANGE, ToolDefinition, ToolExposure, ToolNamespace};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::config::{
    McpExposure, McpScope, McpServerConfig, McpServerConfigPatch, McpServerEntry, load_mcp_config,
    mcp_namespace, validate_mcp_server_config,
};
use super::log::McpServerLog;
use super::oauth::{McpOAuthCredentialStore, McpSignInPrompt, sign_in_mcp_server};
use super::resources::{
    CreateResourceToolOptions, create_mcp_resource_tool_definitions, is_resource_tool,
};
use super::runtime::{
    McpServerConnection, McpServerConnectionHandle, McpServerConnectionOptions,
    McpTransportFactory, ServerState, create_default_transport, uses_oauth,
};
use super::tools::{
    CreateMcpToolOptions, create_mcp_tool_definition, create_mcp_tool_name,
    create_mcp_tool_renderers,
};

/// `MCP_SERVERS_SECTION` (index.ts:149).
pub const MCP_SERVERS_SECTION: &str = "mcp_servers";
/// `MAX_SERVER_DESCRIPTION_CHARS` (index.ts:152).
const MAX_SERVER_DESCRIPTION_CHARS: usize = 250;
/// `MAX_SERVERS_SECTION_CHARS` (index.ts:157).
pub const MAX_SERVERS_SECTION_CHARS: usize = 4096;
/// `DEFAULT_STARTUP_WAIT_MS` (index.ts:75).
const DEFAULT_STARTUP_WAIT_MS: u64 = 10_000;
/// `MCP_USAGE` (index.ts:388).
const MCP_USAGE: &str =
    "Usage: /mcp, /mcp login [server], /mcp logout [server], /mcp reconnect [server]";

fn error_message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or_default()
}

/// `hasDirectTools` (index.ts:129).
pub fn has_direct_tools(entry: &McpServerEntry) -> bool {
    let mut exposures: HashSet<McpExposure> = HashSet::new();
    exposures.insert(entry.config.exposure());
    if let Some(overrides) = &entry.config.common().tool_exposure {
        for value in overrides.values() {
            if let Some(exposure) = value.as_str().and_then(McpExposure::parse) {
                exposures.insert(exposure);
            }
        }
    }
    exposures.contains(&McpExposure::Direct)
}

/// `hasIndirectTools` (index.ts:135).
pub fn has_indirect_tools(entry: &McpServerEntry) -> bool {
    let mut exposures: HashSet<McpExposure> = HashSet::new();
    exposures.insert(entry.config.exposure());
    if let Some(overrides) = &entry.config.common().tool_exposure {
        for value in overrides.values() {
            if let Some(exposure) = value.as_str().and_then(McpExposure::parse) {
                exposures.insert(exposure);
            }
        }
    }
    exposures.contains(&McpExposure::Codemode) || exposures.contains(&McpExposure::Deferred)
}

/// `isDemoted` (index.ts:154): a tool configured `direct` with parameter
/// names providers reject would make every request fail if declared, so it
/// gets tool exposure `codemode`: callable from scripts, never declared, not
/// even by tool_search.
pub fn is_demoted(entry: &McpServerEntry, tool: &rpi_mcp::types::Tool) -> bool {
    super::config::get_mcp_tool_exposure(&entry.config, &tool.name) == McpExposure::Direct
        && !rpi_mcp::is_mcp_input_schema_declarable(&tool.input_schema)
}

/// Exposure a tool is registered with: a demoted `direct` tool gets
/// `codemode` exposure.
pub fn tool_exposure_for(entry: &McpServerEntry, tool: &rpi_mcp::types::Tool) -> McpExposure {
    if is_demoted(entry, tool) {
        McpExposure::Codemode
    } else {
        super::config::get_mcp_tool_exposure(&entry.config, &tool.name)
    }
}

/// Whether a server's tools include one demoted to codemode, so the codemode
/// tool must be activated when it connects.
pub fn has_demoted_tools(entry: &McpServerEntry, tools: &[rpi_mcp::types::Tool]) -> bool {
    tools.iter().any(|tool| is_demoted(entry, tool))
}

/// The startup warning for a server's demoted tools (`index.ts:715-720`).
fn demoted_tools_warning(entry: &McpServerEntry, tools: &[rpi_mcp::types::Tool]) -> Option<String> {
    let demoted: Vec<String> = tools
        .iter()
        .filter(|tool| is_demoted(entry, tool))
        .map(|tool| tool.name.clone())
        .collect();
    if demoted.is_empty() {
        None
    } else {
        Some(format!(
            "{}: {} only reachable from codemode (parameter names providers reject)",
            entry.name,
            demoted.join(", ")
        ))
    }
}

/// Namespaces of the registered tools the `codemode` section lists, taken
/// from `pi.getAllTools()` JSON. Only computed when the event carries a
/// `codemode` section (`index.ts:1262-1272`).
fn codemode_listed_namespaces(
    event: &Value,
    tools: &[Value],
    pending: &[rpi_ext_host::types::PendingNamespace],
) -> HashSet<String> {
    let present = event
        .get("systemPromptOptions")
        .and_then(|options| options.get("sections"))
        .and_then(Value::as_object)
        .is_some_and(|sections| {
            sections
                .get(super::super::codemode::tool::CODEMODE_TOOL_NAME)
                .is_some_and(|section| !section.is_null())
        });
    if !present {
        return HashSet::new();
    }
    let mut listed: HashSet<String> = tools
        .iter()
        .filter_map(|tool| {
            let object = tool.as_object()?;
            let exposure = object
                .get("exposure")
                .and_then(|value| serde_json::from_value::<ToolExposure>(value.clone()).ok())?;
            if !matches!(exposure, ToolExposure::Codemode | ToolExposure::Deferred) {
                return None;
            }
            let namespace = object
                .get("namespace")
                .filter(|value| !value.is_null())
                .and_then(|value| serde_json::from_value::<ToolNamespace>(value.clone()).ok())?;
            Some(namespace.name)
        })
        .collect();
    listed.extend(pending.iter().map(|entry| entry.namespace.name.clone()));
    listed
}

/// `serversSectionIntro` (index.ts:165).
fn servers_section_intro(reaches_codemode: bool, reaches_tool_search: bool) -> String {
    let mut intro = "MCP servers whose tools are not declared to you.".to_owned();
    if reaches_codemode {
        intro.push_str(" Call the tools of `codemode` servers from codemode scripts.");
    }
    if reaches_tool_search {
        intro.push_str(" Load the tools of `tool_search` servers with `tool_search`.");
    }
    intro
}

fn truncate_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    if max <= 1 {
        return String::new();
    }
    let prefix: String = text.chars().take(max - 1).collect();
    format!("{}…", prefix.trim_end())
}

/// `McpServerListing` (index.ts:192).
pub struct McpServerListing {
    pub entry: McpServerEntry,
    pub instructions: Option<String>,
}

/// `serverSummary` (index.ts:199): delegates to `mcpServerSummary`.
fn server_summary(listing: &McpServerListing) -> String {
    rpi_mcp::mcp_server_summary(
        listing.entry.config.common().description.as_deref(),
        listing.instructions.as_deref(),
    )
}

/// `renderServersSection` (index.ts:209): the `mcp_servers` section, or
/// `None` when there are no such servers.
pub fn render_servers_section(servers: &[McpServerListing]) -> Option<String> {
    let mut listed: Vec<&McpServerListing> = servers
        .iter()
        .filter(|listing| listing.entry.config.enabled() && has_indirect_tools(&listing.entry))
        .collect();
    listed.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    if listed.is_empty() {
        return None;
    }
    let reaches: Vec<&str> = listed
        .iter()
        .map(|listing| {
            let codemode = {
                let mut exposures: HashSet<McpExposure> = HashSet::new();
                exposures.insert(listing.entry.config.exposure());
                if let Some(overrides) = &listing.entry.config.common().tool_exposure {
                    for value in overrides.values() {
                        if let Some(exposure) = value.as_str().and_then(McpExposure::parse) {
                            exposures.insert(exposure);
                        }
                    }
                }
                exposures.contains(&McpExposure::Codemode)
            };
            if codemode { "codemode" } else { "tool_search" }
        })
        .collect();
    let intro = servers_section_intro(
        reaches.contains(&"codemode"),
        reaches.contains(&"tool_search"),
    );
    let heads: Vec<String> = listed
        .iter()
        .zip(&reaches)
        .map(|(listing, reach)| format!("- {} ({reach})", mcp_namespace(&listing.entry.name)))
        .collect();
    let omitted = |count: usize| -> Vec<String> {
        if count == 0 {
            Vec::new()
        } else {
            vec![format!(
                "- … {count} more server{}; find their tools with api()",
                if count == 1 { "" } else { "s" }
            )]
        }
    };
    let size = |kept: usize| -> usize {
        let mut lines = vec![intro.clone()];
        lines.extend(heads.iter().take(kept).cloned());
        lines.extend(omitted(listed.len() - kept));
        lines.join("\n").chars().count()
    };
    let mut kept = listed.len();
    while kept > 0 && size(kept) > MAX_SERVERS_SECTION_CHARS {
        kept -= 1;
    }
    let per_server = if kept == 0 {
        0
    } else {
        let available = MAX_SERVERS_SECTION_CHARS.saturating_sub(size(kept));
        (available / kept)
            .saturating_sub(2)
            .min(MAX_SERVER_DESCRIPTION_CHARS)
    };
    let mut lines = vec![intro];
    for (index, listing) in listed.iter().take(kept).enumerate() {
        let summary = if per_server > 0 {
            truncate_text(&server_summary(listing), per_server)
        } else {
            String::new()
        };
        if summary.is_empty() {
            lines.push(heads[index].clone());
        } else {
            lines.push(format!("{}: {summary}", heads[index]));
        }
    }
    lines.extend(omitted(listed.len() - kept));
    Some(lines.join("\n"))
}

/// Replaceable-coexistence detection (FR-H, `resource-loader.ts:116-146`):
/// the source path of the extension that registered an `mcp` tool or `/mcp`
/// command other than the built-in itself, or `None` when the built-in owns
/// both surfaces. Pure so the tool and command paths are unit-testable
/// without a host.
fn find_replacer(own_path: &str, tools: &[Value], commands: &[Value]) -> Option<String> {
    let owner = |entries: &[Value]| {
        entries.iter().find_map(|entry| {
            if entry.get("name").and_then(Value::as_str) != Some("mcp") {
                return None;
            }
            let path = entry
                .get("sourceInfo")
                .and_then(|info| info.get("path"))
                .and_then(Value::as_str)?;
            (path != own_path).then(|| path.to_owned())
        })
    };
    owner(tools).or_else(|| owner(commands))
}

/// The active `mcp__*` names a resumed/reloaded loadout references that no
/// server has registered yet (`_restoreToolsFromTranscript` pending set,
/// agent-session.ts:1763-1768 @ b4afdddf, v1.0.0 `c662ec7e3`).
pub fn pending_mcp_tools(active_tools: &[String], registered: &HashSet<String>) -> HashSet<String> {
    active_tools
        .iter()
        .filter(|name| name.starts_with("mcp__") && !registered.contains(*name))
        .cloned()
        .collect()
}

/// The subset of [`pending_mcp_tools`] a server has registered since and
/// that is not active yet — re-attached on registration
/// (`_refreshToolRegistry` pending activation, agent-session.ts:3534-3539).
pub fn attachable_pending_tools(
    pending: &HashSet<String>,
    active_tools: &[String],
    registered: &HashSet<String>,
) -> Vec<String> {
    let active: HashSet<&String> = active_tools.iter().collect();
    let mut names: Vec<String> = pending
        .iter()
        .filter(|name| registered.contains(*name) && !active.contains(*name))
        .cloned()
        .collect();
    names.sort();
    names
}

/// The `before_agent_start` result (`index.ts:1002-1015`): the
/// `mcp_servers` section write, `null` when there is no such section (the
/// `sections` diff mechanism decides whether it is appended).
fn servers_section_options(section: Option<String>) -> Value {
    json!({
        "systemPromptOptions": {
            "sections": {
                MCP_SERVERS_SECTION: section.map(Value::String).unwrap_or(Value::Null),
            },
        },
    })
}

/// The sign-in URL rendering (`/mcp`, #10186, `ui.ts:183`): OSC 8
/// hyperlinks in TUI mode, the bare URL otherwise.
fn sign_in_url_display(url: &url::Url, tui_mode: bool) -> String {
    if tui_mode {
        format!(
            "{}\n{}",
            rpi_tui::terminal_image::hyperlink(url.as_str(), url.as_str()),
            rpi_tui::terminal_image::hyperlink(
                if cfg!(target_os = "macos") {
                    "Cmd+click to open"
                } else {
                    "Ctrl+click to open"
                },
                url.as_str(),
            )
        )
    } else {
        url.as_str().to_owned()
    }
}

/// One configured server (`McpServer`, index.ts:84).
struct McpServer {
    entry: Mutex<McpServerEntry>,
    connection: Mutex<Option<Arc<McpServerConnection>>>,
    /// Registered servers: the config as registered, to detect
    /// re-registrations.
    registered_config: Option<String>,
    message: Mutex<Option<String>>,
    ready: Mutex<Option<watch::Receiver<bool>>>,
    /// Bumped by every connection attempt, so a late result from an old
    /// attempt is dropped (index.ts:585).
    attempt: std::sync::atomic::AtomicU64,
    /// Settles when the server's current connection was closed; a new
    /// connection waits for it (index.ts:740-754).
    closing: Mutex<Option<watch::Receiver<bool>>>,
}

/// Tool bookkeeping shared by the registration paths.
#[derive(Default)]
struct ToolState {
    /// pi tool name → the `<server>\0<tool>` it was assigned to.
    tool_owners: HashMap<String, String>,
    /// Tool names currently offered by each server.
    server_tools: HashMap<String, HashSet<String>>,
    /// Last definition registered under each tool name.
    definitions: HashMap<String, ToolDefinition>,
    /// Exposure the resource tools were last registered with.
    resource_tools_exposure: Option<McpExposure>,
}

/// The extension's shared state.
pub struct McpBuiltinState {
    api: ExtensionApi,
    servers: Mutex<Vec<Arc<McpServer>>>,
    configured_entries: Mutex<Vec<McpServerEntry>>,
    config_errors: Mutex<Vec<String>>,
    /// The trusted project's `mcp.json`, where `/mcp` saves project
    /// overrides of global servers (index.ts:292).
    project_config: Mutex<Option<String>>,
    overridden: Mutex<Vec<String>>,
    /// Lifetime of the current session (index.ts:308-312): cancelled on
    /// `session_shutdown`, and before the first `session_start`. Work
    /// captures the token when it starts and drops late results once it is
    /// cancelled.
    session: Mutex<CancellationToken>,
    /// Work registered with [`Self::track`]: manager actions opening or
    /// closing connections, and sign-ins. Shutdown waits for their cleanup.
    background_count: std::sync::atomic::AtomicUsize,
    background_notify: tokio::sync::Notify,
    auto_enable_codemode: AtomicBool,
    warned_unreachable: AtomicBool,
    waited_for_startup: AtomicBool,
    session_cwd: Mutex<String>,
    credentials: Mutex<Option<Arc<McpOAuthCredentialStore>>>,
    server_log: Mutex<Option<Arc<McpServerLog>>>,
    tools: Mutex<ToolState>,
    /// Servers that were waiting for a sign-in, with the token state they
    /// had then.
    tokens_at_sign_in: Mutex<HashMap<String, String>>,
    /// Deferred tool names a resumed/reloaded loadout still references but
    /// no server has registered yet (v1.0.0 `c662ec7e3`).
    pending_tools: Mutex<HashSet<String>>,
    /// Resolves `auth.provider` tokens (`/login` credentials).
    model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
}

/// RAII registration for [`McpBuiltinState::track`].
struct BackgroundGuard(Arc<McpBuiltinState>);

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        if self.0.background_count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.background_notify.notify_waiters();
        }
    }
}

/// `AbortSignal.any([session.signal, cancel])` (index.ts:687): a token that
/// cancels when either input does.
fn merge_signals(
    session: &CancellationToken,
    cancel: Option<CancellationToken>,
) -> CancellationToken {
    let Some(cancel) = cancel else {
        return session.clone();
    };
    let merged = CancellationToken::new();
    if session.is_cancelled() || cancel.is_cancelled() {
        merged.cancel();
        return merged;
    }
    for token in [session.clone(), cancel] {
        let merged = merged.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            merged.cancel();
        });
    }
    merged
}

/// `ensureDiscoveryActive` activation plan (mcp/index.ts:517-540): activate
/// `codemode`/`tool_search` only when the tool declares `reachesTools`, the
/// exposure requires it, and it is not already active. `reachable` is the
/// pre-activation active set plus the newly activated names; callers warn
/// only when neither discovery tool is reachable.
fn discovery_plan(
    active: &[String],
    needs_codemode: bool,
    needs_tool_search: bool,
    has_codemode: bool,
    has_tool_search: bool,
    auto_enable_codemode: bool,
) -> (Vec<String>, Vec<String>) {
    let codemode = super::super::codemode::tool::CODEMODE_TOOL_NAME.to_owned();
    let tool_search = super::super::tool_search::TOOL_SEARCH_TOOL_NAME.to_owned();
    let mut activate = Vec::new();
    if needs_codemode && has_codemode && auto_enable_codemode && !active.contains(&codemode) {
        activate.push(codemode);
    }
    if needs_tool_search && has_tool_search && !active.contains(&tool_search) {
        activate.push(tool_search);
    }
    let mut reachable = active.to_vec();
    reachable.extend(activate.iter().cloned());
    (activate, reachable)
}

impl McpBuiltinState {
    fn new(
        api: ExtensionApi,
        model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
    ) -> Self {
        Self {
            api,
            servers: Mutex::new(Vec::new()),
            configured_entries: Mutex::new(Vec::new()),
            config_errors: Mutex::new(Vec::new()),
            project_config: Mutex::new(None),
            overridden: Mutex::new(Vec::new()),
            session: Mutex::new({
                // Aborted before the first session start, like upstream's
                // initial `session.abort()` (index.ts:313).
                let token = CancellationToken::new();
                token.cancel();
                token
            }),
            background_count: std::sync::atomic::AtomicUsize::new(0),
            background_notify: tokio::sync::Notify::new(),
            auto_enable_codemode: AtomicBool::new(true),
            warned_unreachable: AtomicBool::new(false),
            waited_for_startup: AtomicBool::new(false),
            session_cwd: Mutex::new(String::new()),
            credentials: Mutex::new(None),
            server_log: Mutex::new(None),
            tools: Mutex::new(ToolState::default()),
            tokens_at_sign_in: Mutex::new(HashMap::new()),
            pending_tools: Mutex::new(HashSet::new()),
            model_runtime,
        }
    }

    fn find_server(&self, name: &str) -> Option<Arc<McpServer>> {
        lock(&self.servers)
            .iter()
            .find(|server| lock(&server.entry).name == name)
            .cloned()
    }

    /// The current session's cancellation token (index.ts:312).
    fn session_signal(&self) -> CancellationToken {
        lock(&self.session).clone()
    }

    /// `!signal.aborted` (index.ts:627): whether the current session is
    /// still alive.
    fn session_active(&self) -> bool {
        !lock(&self.session).is_cancelled()
    }

    /// `session = new AbortController()` (index.ts:1120).
    fn start_session(&self) -> CancellationToken {
        let token = CancellationToken::new();
        *lock(&self.session) = token.clone();
        token
    }

    /// `track` (index.ts:315-322): registers work so `session_shutdown`
    /// waits for its cleanup; the returned guard removes it.
    fn track(self: &Arc<Self>) -> BackgroundGuard {
        self.background_count.fetch_add(1, Ordering::SeqCst);
        BackgroundGuard(self.clone())
    }

    /// `await Promise.all(backgroundActions)` (index.ts:1246): wait for
    /// every tracked action to clean up.
    async fn wait_background(&self) {
        loop {
            if self.background_count.load(Ordering::SeqCst) == 0 {
                return;
            }
            let notified = self.background_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.background_count.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }

    fn credentials(&self) -> Arc<McpOAuthCredentialStore> {
        let mut credentials = lock(&self.credentials);
        credentials
            .get_or_insert_with(|| {
                Arc::new(McpOAuthCredentialStore::new(&crate::config::get_agent_dir()))
            })
            .clone()
    }

    fn server_log(&self) -> Arc<McpServerLog> {
        let mut log = lock(&self.server_log);
        log.get_or_insert_with(|| {
            Arc::new(McpServerLog::new(
                crate::config::get_agent_dir().join("mcp.log"),
            ))
        })
        .clone()
    }

    fn transport_factory(&self) -> McpTransportFactory {
        Arc::new(create_default_transport)
    }

    /// Replaceable coexistence (FR-H, resource-loader.ts:116-146): when
    /// another extension already registered an `mcp` tool or `/mcp`
    /// command, the built-in stands down (no config read, no connections).
    fn replacer(&self) -> Option<String> {
        find_replacer(
            &self.api.extension().path,
            &self.api.get_all_tools().unwrap_or_default(),
            &self.api.get_commands().unwrap_or_default(),
        )
    }

    /// `ensureDiscoveryActive` (index.ts:456).
    fn ensure_discovery_active(&self, ctx: &ExtensionContext) {
        let mut exposures: HashSet<McpExposure> = HashSet::new();
        for entry in lock(&self.configured_entries).clone() {
            if entry.config.enabled() {
                exposures.insert(entry.config.exposure());
                if let Some(overrides) = &entry.config.common().tool_exposure {
                    for value in overrides.values() {
                        if let Some(exposure) = value.as_str().and_then(McpExposure::parse) {
                            exposures.insert(exposure);
                        }
                    }
                }
            }
        }
        let servers = lock(&self.servers).clone();
        for server in servers {
            let entry = lock(&server.entry).clone();
            if entry.config.enabled() {
                exposures.insert(entry.config.exposure());
                if let Some(overrides) = &entry.config.common().tool_exposure {
                    for value in overrides.values() {
                        if let Some(exposure) = value.as_str().and_then(McpExposure::parse) {
                            exposures.insert(exposure);
                        }
                    }
                }
                if let Some(connection) = server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                    && has_demoted_tools(&entry, &connection.tools())
                {
                    exposures.insert(McpExposure::Codemode);
                }
            }
        }
        let needs_codemode = exposures.contains(&McpExposure::Codemode);
        let needs_tool_search = exposures.contains(&McpExposure::Deferred);
        if !needs_codemode && !needs_tool_search {
            return;
        }
        let tools = self.api.get_all_tools().unwrap_or_default();
        // Upstream requires the registered tool to declare `reachesTools`; a
        // foreign extension's same-named tool without it is never activated
        // or treated as reachable (mcp/index.ts:511-516).
        // Presence comes from ToolInfo (`reachesTools: true`); the callable
        // word list remains behind HostActions::tool_reaches.
        let declares_reach = |name: &str| {
            tools.iter().any(|tool| {
                tool.get("name").and_then(Value::as_str) == Some(name)
                    && tool.get("reachesTools").and_then(Value::as_bool) == Some(true)
            })
        };
        let has_codemode = tools.iter().any(|tool| {
            tool.get("name").and_then(Value::as_str)
                == Some(super::super::codemode::tool::CODEMODE_TOOL_NAME)
                && declares_reach(super::super::codemode::tool::CODEMODE_TOOL_NAME)
        });
        let has_tool_search = tools.iter().any(|tool| {
            tool.get("name").and_then(Value::as_str)
                == Some(super::super::tool_search::TOOL_SEARCH_TOOL_NAME)
                && declares_reach(super::super::tool_search::TOOL_SEARCH_TOOL_NAME)
        });
        let active = self.api.get_active_tools().unwrap_or_default();
        // Only the tools that are active now or were just activated count as
        // reachable (mcp/index.ts:524 `[...active, ...activate]`).
        let (activate, reachable) = discovery_plan(
            &active,
            needs_codemode,
            needs_tool_search,
            has_codemode,
            has_tool_search,
            self.auto_enable_codemode.load(Ordering::SeqCst),
        );
        if !activate.is_empty() {
            let mut all = active.clone();
            all.extend(activate);
            let _ = self.api.set_active_tools(all);
        }
        if has_codemode
            && reachable
                .iter()
                .any(|name| name == super::super::codemode::tool::CODEMODE_TOOL_NAME)
        {
            return;
        }
        if has_tool_search
            && reachable
                .iter()
                .any(|name| name == super::super::tool_search::TOOL_SEARCH_TOOL_NAME)
        {
            return;
        }
        if self.warned_unreachable.swap(true, Ordering::SeqCst) {
            return;
        }
        let reason = if needs_codemode
            && has_codemode
            && !self.auto_enable_codemode.load(Ordering::SeqCst)
        {
            " (autoEnableCodemode is false)"
        } else {
            ""
        };
        if let Ok(ui) = ctx.ui() {
            ui.notify(
                &format!(
                    "MCP tools are only reachable from the codemode or tool_search tool, but neither is active{reason}; they cannot be called."
                ),
                NotifyType::Warning,
            );
        }
    }

    /// `registerTools` (index.ts:284).
    fn register_tools(self: &Arc<Self>, connection: &Arc<McpServerConnection>) {
        let server_name = connection.name().to_owned();
        let entry = self
            .find_server(&server_name)
            .map(|server| lock(&server.entry).clone())
            .unwrap_or_else(|| connection.entry().clone());
        let description = entry
            .config
            .common()
            .description
            .clone()
            .filter(|description| !description.trim().is_empty());
        let namespace = ToolNamespace {
            name: mcp_namespace(&server_name),
            aliases: Some(vec![server_name.clone()]),
            description,
            instructions: connection.instructions(),
        };
        let tools = connection.tools();
        let previous = lock(&self.tools)
            .server_tools
            .get(&server_name)
            .cloned()
            .unwrap_or_default();
        let mut current: HashSet<String> = HashSet::new();
        // Like Codex, all tools whose names sanitize to the same name get the
        // hash suffix, so which one keeps the plain name does not depend on
        // the list order.
        let plain: Vec<String> = {
            let mut unique: Vec<String> = Vec::new();
            for tool in &tools {
                if !unique.contains(&tool.name) {
                    unique.push(tool.name.clone());
                }
            }
            unique
                .iter()
                .map(|tool| create_mcp_tool_name(&server_name, tool, |_| false))
                .collect()
        };
        let mut names_to_register: Vec<(usize, String)> = Vec::new();
        for (index, tool) in tools.iter().enumerate() {
            let owner = format!("{server_name}\u{0}{}", tool.name);
            let mut state = lock(&self.tools);
            let name = create_mcp_tool_name(&server_name, &tool.name, |candidate| {
                let existing = state.tool_owners.get(candidate);
                (existing.is_some_and(|existing| *existing != owner))
                    || current.contains(candidate)
                    || plain.iter().filter(|plain| *plain == candidate).count() > 1
            });
            state.tool_owners.insert(name.clone(), owner);
            drop(state);
            current.insert(name.clone());
            names_to_register.push((index, name));
        }
        for (_, name) in &names_to_register {
            let Some(index) = names_to_register
                .iter()
                .position(|(_, candidate)| candidate == name)
            else {
                continue;
            };
            let tool = tools[index].clone();
            let connection = connection.clone();
            let definition = create_mcp_tool_definition(CreateMcpToolOptions {
                server: server_name.clone(),
                tool: tool.clone(),
                name: name.clone(),
                exposure: tool_exposure_for(&entry, &tool),
                namespace: namespace.clone(),
                timeout_ms: connection.timeout_ms(),
                get_client: {
                    let connection = connection.clone();
                    Arc::new(move || {
                        let connection = connection.clone();
                        Box::pin(async move {
                            Ok(Arc::new(McpServerConnectionHandle(connection))
                                as Arc<dyn super::tools::McpToolCaller>)
                        })
                    })
                },
                readable_resources: {
                    let state = self.clone();
                    let connection = connection.clone();
                    Some(Arc::new(move || {
                        state
                            .resource_servers()
                            .iter()
                            .any(|server| Arc::ptr_eq(server, &connection))
                    }))
                },
            });
            lock(&self.tools)
                .definitions
                .insert(name.clone(), definition.clone());
            let _ = self.api.register_tool(definition);
        }
        {
            let mut state = lock(&self.tools);
            state
                .server_tools
                .insert(server_name.clone(), current.clone());
        }
        // Tools cannot be unregistered, so tools the server dropped are
        // re-registered as hidden.
        for name in previous {
            if !current.contains(&name)
                && let Some(definition) = lock(&self.tools).definitions.get(&name).cloned()
            {
                let hidden = ToolDefinition {
                    exposure: ToolExposure::Hidden,
                    ..definition
                };
                let _ = self.api.register_tool(hidden);
            }
        }
        self.sync_resource_tools();
        // A deferred `mcp__*` name restored from the loadout and still
        // pending becomes active now that its server registered it
        // (agent-session.ts:3534-3539).
        self.attach_pending_tools();
    }

    /// `_refreshToolRegistry` pending activation (agent-session.ts:3534-3539):
    /// re-activate any restored `mcp__*` loadout name that was pending and is
    /// registered by now.
    fn attach_pending_tools(self: &Arc<Self>) {
        if lock(&self.pending_tools).is_empty() {
            return;
        }
        let active = self.api.get_active_tools().unwrap_or_default();
        let registered: HashSet<String> = lock(&self.tools).definitions.keys().cloned().collect();
        let pending = lock(&self.pending_tools).clone();
        let attach = attachable_pending_tools(&pending, &active, &registered);
        if attach.is_empty() {
            return;
        }
        let mut next = active;
        next.extend(attach);
        let _ = self.api.set_active_tools(next);
    }

    /// `hideTools` (index.ts:337).
    fn hide_tools(self: &Arc<Self>, server: &str) {
        let names = lock(&self.tools)
            .server_tools
            .get(server)
            .cloned()
            .unwrap_or_default();
        for name in names {
            // Clone the definition out of the lock before the host call:
            // the `if let` temporary-guard lifetime would otherwise run
            // `api.register_tool` (a synchronous host call) under `tools`.
            let definition = lock(&self.tools).definitions.get(&name).cloned();
            if let Some(definition) = definition {
                let hidden = ToolDefinition {
                    exposure: ToolExposure::Hidden,
                    ..definition
                };
                let _ = self.api.register_tool(hidden);
            }
        }
        lock(&self.tools)
            .server_tools
            .insert(server.to_owned(), HashSet::new());
        self.sync_resource_tools();
    }

    /// `serversWithResources` (index.ts:346).
    fn servers_with_resources(&self) -> Vec<Arc<McpServerConnection>> {
        // Snapshot first — see `pending_servers` for the lock-order rationale.
        let servers = lock(&self.servers).clone();
        servers
            .iter()
            .filter(|server| {
                let entry = lock(&server.entry);
                server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    .is_some_and(|connection| connection.has_resources())
                    && entry.config.enabled()
                    && entry.config.exposure() != McpExposure::Hidden
            })
            .flat_map(|server| {
                server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
            })
            .collect()
    }

    fn resource_servers(&self) -> Vec<Arc<McpServerConnection>> {
        self.servers_with_resources()
    }

    /// `syncResourceTools` (index.ts:362): the widest exposure of the
    /// servers they reach.
    fn sync_resource_tools(self: &Arc<Self>) {
        let servers = self.servers_with_resources();
        let mut exposures: HashSet<McpExposure> = HashSet::new();
        for connection in &servers {
            let entry = connection.entry().clone();
            exposures.insert(entry.config.exposure());
        }
        let exposure = [
            McpExposure::Direct,
            McpExposure::Codemode,
            McpExposure::Deferred,
        ]
        .into_iter()
        .find(|candidate| exposures.contains(candidate));
        let next = exposure.unwrap_or(McpExposure::Hidden);
        let previous = lock(&self.tools).resource_tools_exposure;
        if previous == Some(next) || (previous.is_none() && next == McpExposure::Hidden) {
            return;
        }
        let was_direct = previous == Some(McpExposure::Direct);
        lock(&self.tools).resource_tools_exposure = Some(next);
        let state = Arc::new(ResourceStateHandle(self.clone()));
        let servers_closure: Arc<
            dyn Fn() -> Vec<Arc<dyn super::resources::McpResourceServer>> + Send + Sync,
        > = {
            Arc::new(move || {
                state
                    .resource_servers()
                    .into_iter()
                    .map(|connection| {
                        Arc::new(McpServerConnectionHandle(connection))
                            as Arc<dyn super::resources::McpResourceServer>
                    })
                    .collect()
            })
        };
        let definitions = create_mcp_resource_tool_definitions(CreateResourceToolOptions {
            exposure: next,
            servers: servers_closure,
        });
        for definition in &definitions {
            let _ = self.api.register_tool(definition.clone());
        }
        if was_direct {
            let names: HashSet<String> = definitions
                .into_iter()
                .map(|definition| definition.name)
                .collect();
            let active: Vec<String> = self
                .api
                .get_active_tools()
                .unwrap_or_default()
                .into_iter()
                .filter(|name| !names.contains(name))
                .collect();
            let _ = self.api.set_active_tools(active);
        }
    }

    /// `onConnectionChange` (index.ts:521).
    fn on_connection_change(self: &Arc<Self>, connection: &Arc<McpServerConnection>) {
        let name = connection.name().to_owned();
        if connection.state() != ServerState::NeedsAuth {
            lock(&self.tokens_at_sign_in).remove(&name);
        } else if !lock(&self.tokens_at_sign_in).contains_key(&name) {
            let tokens = self
                .stored_tokens(connection)
                .unwrap_or_else(|| "null".to_owned());
            lock(&self.tokens_at_sign_in).insert(name, tokens);
        }
    }

    /// `storedTokens` (index.ts:518).
    fn stored_tokens(&self, connection: &Arc<McpServerConnection>) -> Option<String> {
        let url = connection.oauth_url()?;
        Some(
            serde_json::to_string(&self.credentials().tokens(connection.name(), &url))
                .unwrap_or_else(|_| "null".to_owned()),
        )
    }

    /// `reconnectSignedIn` (index.ts:529).
    async fn reconnect_signed_in(self: &Arc<Self>, ctx: &ExtensionContext) {
        let candidates: Vec<String> = {
            let tokens = lock(&self.tokens_at_sign_in);
            tokens
                .iter()
                .filter(|(name, old)| {
                    self.find_server(name)
                        .and_then(|server| {
                            server
                                .connection
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .clone()
                        })
                        .and_then(|connection| self.stored_tokens(&connection))
                        .is_some_and(|current| Some(current) != Some((*old).clone()))
                })
                .map(|(name, _)| name.clone())
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        for name in &candidates {
            lock(&self.tokens_at_sign_in).remove(name);
        }
        let mut reconnects = Vec::new();
        for name in &candidates {
            if let Some(server) = self.find_server(name)
                && let Some(connection) = server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
            {
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                self.declare_pending_reconnect(&server, async move {
                    let _ = done_rx.await;
                });
                reconnects.push(tokio::spawn(async move {
                    let _ = connection.reconnect().await;
                    let _ = done_tx.send(());
                }));
            }
        }
        for reconnect in reconnects {
            let _ = reconnect.await;
        }
        self.ensure_discovery_active(ctx);
    }

    /// `createConnection` (index.ts:540).
    async fn create_connection(
        self: &Arc<Self>,
        server: Arc<McpServer>,
    ) -> Result<Arc<McpServerConnection>, String> {
        let entry = lock(&server.entry).clone();
        let cwd = lock(&self.session_cwd).clone();
        let state = self.clone();
        let on_tools = {
            let state = state.clone();
            Arc::new(move |connection: &McpServerConnection| {
                // The callback receives `&McpServerConnection`; the
                // registration needs the owning `Arc`, which the server slot
                // holds.
                if let Some(server) = state.find_server(connection.name()) {
                    // Clone the connection OUT of its lock first: the
                    // `if let` temporary-guard lifetime would otherwise keep
                    // `server.connection` locked across `register_tools`,
                    // which locks `self.servers` / `self.tools` and makes
                    // synchronous host calls. `pending_servers` takes those
                    // locks in the opposite order (`servers` → `connection`),
                    // so holding the connection lock here ABBA-deadlocks the
                    // first prompt while a server is still connecting.
                    let connection = server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if let Some(connection) = connection {
                        state.register_tools(&connection);
                    }
                }
            })
        };
        let on_change = {
            let state = state.clone();
            Some(Arc::new(move |connection: &McpServerConnection| {
                if let Some(server) = state.find_server(connection.name()) {
                    // Same guard-lifetime rule as `on_tools` above.
                    let connection = server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if let Some(connection) = connection {
                        state.on_connection_change(&connection);
                    }
                }
            })
                as Arc<dyn Fn(&McpServerConnection) + Send + Sync>)
        };
        let provider_token = {
            let runtime = self.model_runtime.clone();
            Some(Arc::new(move |provider: String| {
                let runtime = runtime.clone();
                Box::pin(async move {
                    runtime
                        .get_provider_auth(&provider, None)
                        .await
                        .ok()
                        .flatten()
                        .and_then(|auth| auth.auth.api_key)
                }) as futures::future::BoxFuture<'static, Option<String>>
            }) as super::runtime::ProviderTokenFn)
        };
        let connection = Arc::new(McpServerConnection::new(McpServerConnectionOptions {
            entry,
            cwd,
            create_transport: self.transport_factory(),
            credentials: self.credentials(),
            provider_token,
            on_tools,
            on_change,
            log: Some(self.server_log()),
        }));
        *server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(connection.clone());
        Ok(connection)
    }

    /// `startConnection` (index.ts:583): connect the server in the
    /// background after `after` (a previous ready signal), unless the
    /// session ended or a later attempt replaced this one. The returned
    /// receiver settles when the attempt finished (`server.ready`).
    fn start_connection(
        self: &Arc<Self>,
        server: Arc<McpServer>,
        after: Option<watch::Receiver<bool>>,
    ) -> watch::Receiver<bool> {
        let (sender, receiver) = watch::channel(false);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let state = self.clone();
        let session = self.session_signal();
        let attempt = server.attempt.fetch_add(1, Ordering::SeqCst) + 1;
        let pending_server = server.clone();
        tokio::spawn(async move {
            if let Some(mut after) = after {
                let _ = after.wait_for(|ready| *ready).await;
            }
            let is_current = {
                let server = server.clone();
                move || !session.is_cancelled() && server.attempt.load(Ordering::SeqCst) == attempt
            };
            if is_current()
                && let Ok(connection) = state.create_connection(server).await
                && is_current()
            {
                let _ = connection.get_client().await;
            }
            let _ = sender.send(true);
            let _ = done_tx.send(());
        });
        self.declare_pending(&pending_server, async move {
            let _ = done_rx.await;
        });
        receiver
    }

    /// `waitForServers` (index.ts:576).
    async fn wait_for_servers(
        &self,
        waiting: Vec<watch::Receiver<bool>>,
        signal: Option<CancellationToken>,
    ) {
        let mut receivers = waiting;
        if receivers.is_empty() {
            return;
        }
        let wait = async {
            for receiver in &mut receivers {
                let mut receiver = receiver.clone();
                if *receiver.borrow() {
                    continue;
                }
                let _ = receiver.wait_for(|ready| *ready).await;
            }
        };
        match signal {
            Some(signal) => {
                tokio::select! {
                    () = wait => {}
                    () = signal.cancelled() => {}
                }
            }
            None => wait.await,
        }
    }

    fn pending_servers(&self) -> Vec<(Arc<McpServer>, watch::Receiver<bool>, bool)> {
        // Snapshot the server list first: iterating under the `servers`
        // guard while locking each `server.entry` / `connection` / `ready`
        // establishes a `servers` → per-server order. A connection callback
        // that runs `register_tools` while holding `server.connection`
        // (fixed above) or any other per-server → `servers` path would
        // ABBA-deadlock against it.
        let servers = lock(&self.servers).clone();
        servers
            .iter()
            .filter(|server| {
                let entry = lock(&server.entry);
                entry.config.enabled()
            })
            .flat_map(|server| {
                let entry = lock(&server.entry).clone();
                let connection = server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let connected = connection
                    .as_ref()
                    .is_some_and(|connection| connection.state() == ServerState::Connected);
                let ready = server
                    .ready
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                match ready {
                    Some(ready) if !connected => {
                        Some((server.clone(), ready, has_direct_tools(&entry)))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// `reportProblems` (index.ts:600).
    fn report_problems(&self, ctx: &ExtensionContext, only: Option<&[Arc<McpServer>]>) {
        let mut lines: Vec<String> = Vec::new();
        if only.is_none() {
            lines.extend(
                lock(&self.config_errors)
                    .iter()
                    .map(|error| format!("config: {error}")),
            );
        }
        let push_demoted =
            |lines: &mut Vec<String>, entry: &McpServerEntry, server: &Arc<McpServer>| {
                let connection = server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone();
                let Some(connection) = connection else {
                    return;
                };
                if let Some(warning) = demoted_tools_warning(entry, &connection.tools()) {
                    lines.push(warning);
                }
            };
        match only {
            Some(only) => {
                for server in only {
                    let entry = lock(&server.entry);
                    if !entry.config.enabled() {
                        continue;
                    }
                    if let Some(message) = describe_state(server) {
                        lines.push(format!("{}: {message}", entry.name));
                    }
                    push_demoted(&mut lines, &entry, server);
                }
            }
            None => {
                let servers = lock(&self.servers).clone();
                for server in servers {
                    let entry = lock(&server.entry);
                    if !entry.config.enabled() {
                        continue;
                    }
                    if let Some(message) = describe_state(&server) {
                        lines.push(format!("{}: {message}", entry.name));
                    }
                    push_demoted(&mut lines, &entry, &server);
                }
            }
        }
        if lines.is_empty() {
            return;
        }
        if let Ok(ui) = ctx.ui() {
            let body = lines
                .iter()
                .map(|line| format!("  {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            ui.notify(
                &format!("MCP servers need attention:\n{body}\nRun /mcp to fix."),
                NotifyType::Warning,
            );
        }
    }

    /// `setEnabled` (index.ts:647): returns an error message when the config
    /// could not be saved. `in_project` writes a project override for a
    /// global server (index.ts:735-748).
    async fn set_enabled(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
        name: &str,
        enabled: bool,
        in_project: bool,
    ) -> Option<String> {
        let server = self.find_server(name)?;
        if let Some(failure) = self.save_config(
            &server,
            McpServerConfigPatch {
                enabled: Some(enabled),
                exposure: None,
            },
            in_project,
        ) {
            return Some(failure);
        }
        if !enabled {
            // `server.attempt = undefined` + `closing = Promise.all([connection.close(), server.ready])`
            // (index.ts:740-748): a later enable waits for the close.
            server.attempt.fetch_add(1, Ordering::SeqCst);
            let connection = server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            let ready = lock_server_ready(&server).clone();
            let (sender, receiver) = watch::channel(false);
            *lock(&server.closing) = Some(receiver);
            tokio::spawn(async move {
                if let Some(connection) = connection {
                    connection.close().await;
                }
                if let Some(mut ready) = ready {
                    let _ = ready.wait_for(|ready| *ready).await;
                }
                let _ = sender.send(true);
            });
            self.hide_tools(name);
            return None;
        }
        let after = lock(&server.closing).take();
        let server_for_ready = server.clone();
        let ready = self.start_connection(server, after);
        *lock_server_ready(&server_for_ready) = Some(ready);
        self.ensure_discovery_active(ctx);
        None
    }

    /// `saveConfig` (index.ts:625): changes to registered servers apply to
    /// the current session only. `in_project` adds a project override
    /// (index.ts:656-665).
    fn save_config(
        &self,
        server: &Arc<McpServer>,
        patch: McpServerConfigPatch,
        in_project: bool,
    ) -> Option<String> {
        let mut entry = lock(&server.entry).clone();
        // `const override = inProject ? projectConfig : server.entry.override`
        // (index.ts:627).
        if in_project {
            entry.override_path = lock(&self.project_config).clone();
        }
        if entry.scope != Some(McpScope::Extension) {
            let target = entry
                .override_path
                .clone()
                .unwrap_or_else(|| entry.source.clone());
            let path = target.strip_prefix("file:").unwrap_or(&target);
            if let Err(error) = super::config::update_mcp_server_config(
                std::path::Path::new(path),
                &entry.name,
                patch,
                entry.override_path.is_some(),
            ) {
                return Some(format!("Could not update {target}: {error}"));
            }
        }
        if let Some(enabled) = patch.enabled {
            entry.config.common_mut().enabled = Some(enabled);
        }
        if let Some(exposure) = patch.exposure {
            entry.config.common_mut().exposure = Some(exposure.as_str().to_owned());
        }
        *lock(&server.entry) = entry;
        None
    }

    /// `setExposure` (index.ts:663).
    fn set_exposure(self: &Arc<Self>, name: &str, exposure: McpExposure) -> Option<String> {
        let server = self.find_server(name)?;
        if let Some(failure) = self.save_config(
            &server,
            McpServerConfigPatch {
                enabled: None,
                exposure: Some(exposure),
            },
            false,
        ) {
            return Some(failure);
        }
        if let Some(connection) = server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            && connection.state() == ServerState::Connected
        {
            self.register_tools(&connection);
        }
        self.sync_resource_tools();
        None
    }

    /// `runInBackground` (index.ts:930): keep the manager usable while a
    /// connection opens or closes; the result shows in the server's
    /// message. Late results of a replaced attempt are dropped (index.ts:936).
    fn run_in_background<F>(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
        server: &Arc<McpServer>,
        operation: F,
    ) where
        F: std::future::Future<Output = Option<String>> + Send + 'static,
    {
        let state = self.clone();
        let ctx = ctx.clone();
        let server = server.clone();
        let attempt = server.attempt.load(Ordering::SeqCst);
        let guard = self.track();
        tokio::spawn(async move {
            let _guard = guard;
            let message = operation.await;
            if !state.session_active() || server.attempt.load(Ordering::SeqCst) != attempt {
                return;
            }
            *lock(&server.message) = message;
            state.ensure_discovery_active(&ctx);
        });
    }

    /// `formatStatus` (index.ts:807).
    fn format_status(&self) -> String {
        let servers = lock(&self.servers).clone();
        let errors = lock(&self.config_errors).clone();
        let overridden = lock(&self.overridden).clone();
        if servers.is_empty() && errors.is_empty() && overridden.is_empty() {
            return format!(
                "No MCP servers configured. Add them to {} or .rpi/mcp.json.",
                crate::config::get_agent_dir().join("mcp.json").display()
            );
        }
        let mut lines: Vec<String> = Vec::new();
        for server in servers {
            let entry = lock(&server.entry);
            let exposure = entry.config.exposure();
            let connection = server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if connection
                .as_ref()
                .is_some_and(|connection| connection.state() == ServerState::NeedsAuth)
            {
                lines.push(format!(
                    "{}: needs sign-in, run /mcp login {} ({})",
                    entry.name,
                    entry.name,
                    exposure.as_str()
                ));
                continue;
            }
            let tools = if connection
                .as_ref()
                .is_some_and(|connection| connection.state() == ServerState::Connected)
            {
                format!(
                    ", {} tools",
                    connection
                        .as_ref()
                        .map(|connection| connection.tools().len())
                        .unwrap_or(0)
                )
            } else {
                String::new()
            };
            let state = if !entry.config.enabled() {
                "disabled".to_owned()
            } else {
                match connection.as_ref().map(|connection| connection.state()) {
                    Some(ServerState::Disconnected) => {
                        "disconnected, reconnects on next call".to_owned()
                    }
                    Some(state) => state.as_str().to_owned(),
                    None => "starting".to_owned(),
                }
            };
            let error = connection
                .as_ref()
                .filter(|connection| connection.state() != ServerState::Connected)
                .and_then(|connection| connection.error())
                .map(|error| format!("\n    {}", error.replace('\n', "\n    ")))
                .unwrap_or_default();
            lines.push(format!(
                "{}: {state}{tools} ({}){error}",
                entry.name,
                exposure.as_str()
            ));
            lines.push(format!("  {}", describe_transport(&entry)));
        }
        for error in errors {
            lines.push(format!("config error: {error}"));
        }
        for line in overridden {
            lines.push(format!("overridden: {line}"));
        }
        lines.join("\n")
    }

    /// `signIn` (index.ts:677). `cancel` or the session's end stops the
    /// sign-in (index.ts:686-688).
    async fn sign_in(
        self: &Arc<Self>,
        server: &Arc<McpServer>,
        prompt: &dyn McpSignInPrompt,
        cancel: Option<CancellationToken>,
    ) -> Option<String> {
        let connection = server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let Some(connection) = connection else {
            return Some(format!(
                "MCP server \"{}\" does not use OAuth.",
                lock(&server.entry).name
            ));
        };
        let Some(url) = connection.oauth_url() else {
            return Some(format!(
                "MCP server \"{}\" does not use OAuth.",
                lock(&server.entry).name
            ));
        };
        let store = self.credentials().for_server(connection.name(), &url);
        // Shutdown waits for an aborted sign-in to clean up
        // (index.ts:1246-1249).
        let _tracked = self.track();
        let signal = merge_signals(&self.session_signal(), cancel);
        let result = sign_in_mcp_server(super::oauth::SignInOptions {
            server_url: url,
            store: &store,
            settings: connection.oauth_settings(),
            challenge: connection.challenge(),
            prompt,
            signal: Some(signal),
        })
        .await;
        if let Err(error) = result {
            if error.contains("Sign-in cancelled") {
                return Some("Sign-in cancelled.".to_owned());
            }
            return Some(format!("Sign-in failed: {error}"));
        }
        connection.set_challenge(None);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        self.declare_pending_reconnect(server, async move {
            let _ = done_rx.await;
        });
        let result = connection.reconnect().await;
        let _ = done_tx.send(());
        if let Err(error) = result {
            return Some(format!("Signed in, but {error}"));
        }
        None
    }

    /// `signOut` (index.ts:664).
    async fn sign_out(&self, server: &Arc<McpServer>) -> bool {
        let connection = server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let Some(connection) = connection else {
            return false;
        };
        let Some(url) = connection.oauth_url() else {
            return false;
        };
        let removed = self.credentials().remove(connection.name(), &url);
        connection.sign_out().await;
        removed
    }

    fn pick_server(&self, name: &str) -> Option<Arc<McpServer>> {
        self.find_server(name)
    }

    /// Latest server list for the manager.
    fn server_snapshot(&self) -> Vec<Arc<McpServer>> {
        let mut servers = lock(&self.servers).clone();
        servers.sort_by(|a, b| {
            let rank = |server: &Arc<McpServer>| match server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
                .map(|connection| connection.state())
            {
                Some(ServerState::NeedsAuth) => 0,
                Some(ServerState::Failed) => 1,
                Some(ServerState::Disconnected) => 2,
                Some(ServerState::Connecting) => 3,
                Some(ServerState::Connected) => 4,
                _ => 5,
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| lock(&a.entry).name.cmp(&lock(&b.entry).name))
        });
        servers
    }
}

/// `inProject` (index.ts:756): a global server without an override, in a
/// trusted project, gets the "in this project" enable/disable arms.
fn in_project_available(entry: &McpServerEntry, project_config: bool) -> bool {
    entry.scope == Some(McpScope::Global) && entry.override_path.is_none() && project_config
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn lock_server_ready(
    server: &McpServer,
) -> std::sync::MutexGuard<'_, Option<watch::Receiver<bool>>> {
    server
        .ready
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// `describeState` (index.ts:248): short state for lists and the startup
/// report.
fn describe_state(server: &McpServer) -> Option<String> {
    let entry = lock(&server.entry);
    if !entry.config.enabled() {
        return None;
    }
    let connection = server
        .connection
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(connection) = connection else {
        return Some("starting".to_owned());
    };
    Some(match connection.state() {
        ServerState::NeedsAuth => "needs sign-in".to_owned(),
        ServerState::Failed => format!(
            "failed: {}",
            first_line(connection.error().as_deref().unwrap_or("unknown error"))
        ),
        ServerState::Connected => {
            let tools = connection.tools().len();
            let resources = if connection.has_resources() {
                " · resources"
            } else {
                ""
            };
            format!(
                "connected · {tools} tool{}{resources}",
                if tools == 1 { "" } else { "s" }
            )
        }
        ServerState::Connecting => "connecting…".to_owned(),
        state => state.as_str().to_owned(),
    })
}

/// `describeTransport` (index.ts:380).
fn describe_transport(entry: &McpServerEntry) -> String {
    match &entry.config {
        McpServerConfig::Http(config) => config.url.clone(),
        McpServerConfig::Stdio(config) => {
            let mut parts = vec![config.command.clone()];
            parts.extend(config.args.clone().unwrap_or_default());
            parts.join(" ")
        }
    }
}

/// Resource-state handle for the resource-tool closures.
struct ResourceStateHandle(Arc<McpBuiltinState>);

impl ResourceStateHandle {
    fn resource_servers(&self) -> Vec<Arc<McpServerConnection>> {
        self.0.resource_servers()
    }
}

/// Register the built-in extension (`createMcpExtension`, index.ts:386).
pub fn create_mcp_extension(
    api: ExtensionApi,
    model_runtime: Arc<crate::core::model_runtime::ModelRuntime>,
) -> Result<(), String> {
    let state = Arc::new(McpBuiltinState::new(api.clone(), model_runtime));
    state.clone().install(&api)
}

impl McpBuiltinState {
    fn install(self: Arc<Self>, api: &ExtensionApi) -> Result<(), String> {
        // `pi.registerToolRenderer((toolName, next) => next() ?? (match ?
        // createMcpToolRenderers(...) : undefined))` (index.ts:383-385
        // @ b4afdddf, #10285): a resumed session renders calls to MCP tools
        // before their server connected, if it ever does. Registered tools
        // keep their own renderers (the `next()` result wins).
        api.register_tool_renderer(Arc::new(|tool_name, next| {
            if let Some(renderers) = next() {
                return Some(renderers);
            }
            let rest = tool_name.strip_prefix("mcp__")?;
            let (server, tool) = rest.split_once("__")?;
            if server.is_empty() || tool.is_empty() {
                return None;
            }
            Some(create_mcp_tool_renderers(server, tool))
        }))
        .map_err(error_message)?;
        {
            let state = self.clone();
            api.on(
                "session_start",
                Arc::new(move |_event, ctx| {
                    state.clone().on_session_start(ctx);
                    Box::pin(async { Ok(Value::Null) })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.on(
                "before_agent_start",
                Arc::new(move |event, ctx| {
                    let state = state.clone();
                    Box::pin(async move { state.clone().on_before_agent_start(event, &ctx).await })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.on(
                "tool_call",
                Arc::new(move |event, ctx| {
                    let state = state.clone();
                    Box::pin(async move { state.clone().on_tool_call(event, &ctx).await })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.on(
                "turn_start",
                Arc::new(move |_event, ctx| {
                    let state = state.clone();
                    Box::pin(async move {
                        state.clone().reconnect_signed_in(&ctx).await;
                        Ok(Value::Null)
                    })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.on(
                EVENT_MCP_SERVERS_CHANGE,
                Arc::new(move |_event, ctx| {
                    let state = state.clone();
                    Box::pin(async move { state.clone().on_mcp_servers_change(&ctx).await })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.on(
                "session_shutdown",
                Arc::new(move |_event, _ctx| {
                    let state = state.clone();
                    Box::pin(async move { state.clone().on_session_shutdown().await })
                }),
            )
            .map_err(error_message)?;
        }
        {
            let state = self.clone();
            api.register_command_with_completions(
                "mcp",
                Some("Manage MCP servers: sign in, reconnect, enable or disable, and change exposure".to_owned()),
                Some(Arc::new(move |prefix| {
                    let state = state.clone();
                    Box::pin(async move { Ok(state.argument_completions(&prefix)) })
                })),
                Arc::new(move |args, ctx| {
                    let state = self.clone();
                    Box::pin(async move { state.run_command(args, ctx).await })
                }),
            )
            .map_err(error_message)?;
        }
        Ok(())
    }

    fn argument_completions(&self, prefix: &str) -> Option<Value> {
        let parts: Vec<&str> = prefix.split_whitespace().collect();
        let action = parts.first().copied().unwrap_or_default();
        if parts.len() > 2 {
            return None;
        }
        if parts.len() <= 1 {
            let items: Vec<Value> = ["login", "logout", "reconnect"]
                .into_iter()
                .filter(|item| item.starts_with(action))
                .map(|item| json!({"value": format!("{item} "), "label": item}))
                .collect();
            return if items.is_empty() {
                None
            } else {
                Some(Value::Array(items))
            };
        }
        if !matches!(action, "login" | "logout" | "reconnect") {
            return None;
        }
        let server_prefix = parts[1];
        let items: Vec<Value> = self
            .server_snapshot()
            .into_iter()
            .filter(|server| {
                let entry = lock(&server.entry);
                entry.name.starts_with(server_prefix)
                    && if action == "reconnect" {
                        server
                            .connection
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .is_some()
                    } else {
                        uses_oauth(&entry)
                    }
            })
            .map(|server| {
                let entry = lock(&server.entry);
                json!({
                    "value": format!("{action} {}", entry.name),
                    "label": entry.name,
                    "description": describe_state(&server).unwrap_or_default(),
                })
            })
            .collect();
        if items.is_empty() {
            None
        } else {
            Some(Value::Array(items))
        }
    }

    /// `session_start` handler (index.ts:935).
    fn on_session_start(self: &Arc<Self>, ctx: ExtensionContext) {
        if let Some(replacer) = self.replacer() {
            lock(&self.session).cancel();
            *lock(&self.servers) = Vec::new();
            if let Ok(ui) = ctx.ui() {
                ui.notify(
                    &format!(
                        "MCP: extension \"{replacer}\" replaced the built-in MCP extension; its servers are not connected."
                    ),
                    NotifyType::Warning,
                );
            }
            return;
        }
        let cwd = ctx.cwd().unwrap_or_default().to_owned();
        let trusted = ctx.is_project_trusted().unwrap_or(false);
        let loaded = load_mcp_config(
            &crate::config::get_agent_dir(),
            std::path::Path::new(&cwd),
            trusted,
        );
        *lock(&self.config_errors) = loaded.errors.clone();
        *lock(&self.project_config) = loaded.project_config.clone();
        self.auto_enable_codemode.store(
            loaded.auto_enable_codemode.unwrap_or(true),
            Ordering::SeqCst,
        );
        self.warned_unreachable.store(false, Ordering::SeqCst);
        self.waited_for_startup.store(false, Ordering::SeqCst);
        *lock(&self.session_cwd) = cwd;
        self.start_session();
        *lock(&self.configured_entries) = loaded.servers.clone();
        let (registered, overridden) = self.registered_servers();
        *lock(&self.overridden) = overridden;
        // A resumed/reloaded loadout can name MCP tools that no server has
        // registered yet; keep them pending so a later registration attaches
        // (v1.0.0 `c662ec7e3`).
        {
            let registered: HashSet<String> =
                lock(&self.tools).definitions.keys().cloned().collect();
            let pending = pending_mcp_tools(
                &self.api.get_active_tools().unwrap_or_default(),
                &registered,
            );
            *lock(&self.pending_tools) = pending;
        }
        {
            let mut servers: Vec<Arc<McpServer>> = loaded
                .servers
                .into_iter()
                .map(|entry| {
                    Arc::new(McpServer {
                        entry: Mutex::new(entry),
                        connection: Mutex::new(None),
                        registered_config: None,
                        message: Mutex::new(None),
                        ready: Mutex::new(None),
                        attempt: std::sync::atomic::AtomicU64::new(0),
                        closing: Mutex::new(None),
                    })
                })
                .collect();
            servers.extend(registered);
            *lock(&self.servers) = servers;
        }
        self.ensure_discovery_active(&ctx);
        // Snapshot first — see `pending_servers` for the lock-order rationale.
        let servers = lock(&self.servers).clone();
        let enabled: Vec<Arc<McpServer>> = servers
            .iter()
            .filter(|server| lock(&server.entry).config.enabled())
            .cloned()
            .collect();
        if enabled.is_empty() {
            self.report_problems(&ctx, None);
            return;
        }
        for server in &enabled {
            let ready = self.start_connection(server.clone(), None);
            *lock_server_ready(server) = Some(ready);
        }
    }

    /// `registeredServers` (index.ts:426).
    fn registered_servers(&self) -> (Vec<Arc<McpServer>>, Vec<String>) {
        let configured = lock(&self.configured_entries).clone();
        let mut registered = Vec::new();
        let mut overridden = Vec::new();
        for raw in self.api.get_mcp_servers().unwrap_or_default() {
            let name = raw
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let extension_path = raw
                .get("extensionPath")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>")
                .to_owned();
            let config = raw.get("config").cloned().unwrap_or(Value::Null);
            let validated = match validate_mcp_server_config(&name, &config) {
                Ok(config) => config,
                Err(error) => {
                    lock(&self.config_errors).push(format!(
                        "registered by {extension_path}: server \"{name}\": {error}"
                    ));
                    continue;
                }
            };
            if let Some(clash) = configured
                .iter()
                .find(|entry| mcp_namespace(&entry.name) == mcp_namespace(&name))
            {
                overridden.push(format!(
                    "\"{name}\" registered by {extension_path} is overridden by \"{}\" in {}",
                    clash.name, clash.source
                ));
                continue;
            }
            registered.push(Arc::new(McpServer {
                entry: Mutex::new(McpServerEntry {
                    name,
                    config: validated,
                    source: extension_path,
                    scope: Some(McpScope::Extension),
                    override_path: None,
                }),
                connection: Mutex::new(None),
                registered_config: Some(config.to_string()),
                message: Mutex::new(None),
                ready: Mutex::new(None),
                attempt: std::sync::atomic::AtomicU64::new(0),
                closing: Mutex::new(None),
            }));
        }
        (registered, overridden)
    }

    /// `waitForDirectServers` (index.ts:987).
    async fn wait_for_direct_servers(self: &Arc<Self>, ctx: &ExtensionContext) {
        if self.waited_for_startup.swap(true, Ordering::SeqCst) {
            return;
        }
        let ready: Vec<watch::Receiver<bool>> = self
            .pending_servers()
            .into_iter()
            .filter(|(_, _, direct)| *direct)
            .map(|(_, ready, _)| ready)
            .collect();
        if ready.is_empty() {
            return;
        }
        let mut receivers = ready;
        let wait = async {
            for receiver in &mut receivers {
                let mut receiver = receiver.clone();
                if *receiver.borrow() {
                    continue;
                }
                let _ = receiver.wait_for(|ready| *ready).await;
            }
        };
        let finished = tokio::select! {
            () = wait => true,
            () = tokio::time::sleep(Duration::from_millis(DEFAULT_STARTUP_WAIT_MS)) => false,
        };
        if !finished && let Ok(ui) = ctx.ui() {
            ui.notify(
                "MCP servers are still connecting; their tools become available once connected.",
                NotifyType::Info,
            );
        }
    }

    /// `before_agent_start` handler (index.ts:1002). When codemode wrote its
    /// `codemode` section, which lists the namespaces of the registered
    /// tools scripts can call, `mcp_servers` lists only the other servers
    /// (failed, or waiting for a sign-in).
    async fn on_before_agent_start(
        self: &Arc<Self>,
        event: Value,
        ctx: &ExtensionContext,
    ) -> Result<Value, String> {
        let listed = codemode_listed_namespaces(
            &event,
            &self.api.get_all_tools().unwrap_or_default(),
            &self.api.get_pending_namespaces().unwrap_or_default(),
        );
        self.wait_for_direct_servers(ctx).await;
        // A connected server's demoted tools need codemode.
        self.ensure_discovery_active(ctx);
        // Snapshot first — see `pending_servers` for the lock-order rationale.
        let servers = lock(&self.servers).clone();
        let listings: Vec<McpServerListing> = servers
            .iter()
            .map(|server| McpServerListing {
                entry: lock(&server.entry).clone(),
                instructions: server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .as_ref()
                    .and_then(|connection| connection.instructions()),
            })
            .filter(|listing| !listed.contains(&mcp_namespace(&listing.entry.name)))
            .collect();
        let section = render_servers_section(&listings);
        // Tools a resumed loadout named must have been re-registered by the
        // servers' connections by now; the next prompt clears the rest.
        lock(&self.pending_tools).clear();
        let _ = event;
        Ok(servers_section_options(section))
    }

    /// `tool_call` handler (index.ts:1016): wait for the servers a codemode
    /// script names, or for every server when a search/resource tool runs.
    async fn on_tool_call(
        self: &Arc<Self>,
        event: Value,
        ctx: &ExtensionContext,
    ) -> Result<Value, String> {
        let tool_name = event
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let pending = self.pending_servers();
        if pending.is_empty() {
            return Ok(Value::Null);
        }
        // Shared `ToolDefinition.reachesTools` declaration: a tool that
        // reaches other tools waits only for the servers its input may name.
        let reach = ctx
            .tool_reaches(
                tool_name,
                event.get("input").cloned().unwrap_or(Value::Null),
            )
            .ok()
            .flatten();
        let waiting: Vec<watch::Receiver<bool>> = if let Some(reach) = reach {
            pending
                .into_iter()
                .filter(|(server, _, _)| {
                    let name = lock(&server.entry).name.clone();
                    Self::reaches_server(&reach, &name)
                })
                .map(|(_, ready, _)| ready)
                .collect()
        } else if is_resource_tool(tool_name) {
            // The resource tools reach every server.
            pending.into_iter().map(|(_, ready, _)| ready).collect()
        } else {
            // A direct MCP call waits for its own server, including a
            // reconnect that is still closing its old transport
            // (index.ts:1306 at Pi v1.10.0).
            let owner = lock(&self.tools)
                .tool_owners
                .get(tool_name)
                .and_then(|owner| owner.split('\0').next())
                .map(str::to_owned);
            match owner {
                Some(owner) => pending
                    .into_iter()
                    .filter(|(server, _, _)| lock(&server.entry).name == owner)
                    .map(|(_, ready, _)| ready)
                    .collect(),
                None => Vec::new(),
            }
        };
        self.wait_for_servers(waiting, ctx.signal().unwrap_or(None))
            .await;
        Ok(Value::Null)
    }

    /// `reachesServer` (mcp/index.ts:224-228): "all" reaches every server;
    /// otherwise a word contains the server's `mcp__<name>` namespace.
    fn reaches_server(reach: &Value, server: &str) -> bool {
        match reach {
            Value::String(value) if value == "all" => true,
            Value::Array(words) => {
                let namespace = rpi_codemode::comparable_name(&mcp_namespace(server));
                words
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|word| rpi_codemode::comparable_name(word).contains(&namespace))
            }
            _ => false,
        }
    }

    /// `serverNamespace` (mcp/index.ts:258-268 at Pi v1.10.0): the namespace of
    /// a server's tools, with its summary from the config's description or the
    /// server's instructions.
    fn server_namespace(entry: &McpServerEntry, instructions: Option<&str>) -> ToolNamespace {
        let description = truncate_text(
            &rpi_mcp::mcp_server_summary(
                entry.config.common().description.as_deref(),
                instructions,
            ),
            MAX_SERVER_DESCRIPTION_CHARS,
        );
        ToolNamespace {
            name: mcp_namespace(&entry.name),
            aliases: Some(vec![entry.name.clone()]),
            description: (!description.is_empty()).then_some(description),
            instructions: instructions
                .filter(|instructions| !instructions.is_empty())
                .map(str::to_owned),
        }
    }

    /// `declarePending` (mcp/index.ts:577-587 at Pi v1.10.0): make the
    /// server's namespace pending while `attempt` connects it, when some of
    /// its tools are not declared to the model.
    fn declare_pending<F>(self: &Arc<Self>, server: &Arc<McpServer>, attempt: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let entry = lock(&server.entry).clone();
        if !has_indirect_tools(&entry) {
            return;
        }
        let server = server.clone();
        let ready = async move {
            attempt.await;
            let connection = server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(connection) = connection {
                match connection.state() {
                    ServerState::Failed => {
                        let error = connection
                            .error()
                            .unwrap_or_else(|| "unknown error".to_owned());
                        return Err(first_line(&error).to_owned());
                    }
                    ServerState::NeedsAuth => {
                        let name = lock(&server.entry).name.clone();
                        return Err(format!("it needs a sign-in (/mcp login {name})"));
                    }
                    _ => {}
                }
            }
            Ok(())
        }
        .boxed()
        .shared();
        let _ = self
            .api
            .register_pending_namespace(Self::server_namespace(&entry, None), ready);
    }

    /// `declarePendingReconnect` (mcp/index.ts:589-591 at Pi v1.10.0): a
    /// reconnect is pending like a first connect while the server has no tools
    /// registered, such as after a failure.
    fn declare_pending_reconnect<F>(self: &Arc<Self>, server: &Arc<McpServer>, attempt: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let name = lock(&server.entry).name.clone();
        let count = lock(&self.tools)
            .server_tools
            .get(&name)
            .map(HashSet::len)
            .unwrap_or(0);
        if count == 0 {
            self.declare_pending(server, attempt);
        }
    }

    /// `mcp_servers_change` handler (index.ts:1055).
    async fn on_mcp_servers_change(
        self: &Arc<Self>,
        ctx: &ExtensionContext,
    ) -> Result<Value, String> {
        if !self.session_active() {
            return Ok(Value::Null);
        }
        let (registered, overridden) = self.registered_servers();
        *lock(&self.overridden) = overridden;
        let next: HashMap<String, Option<String>> = registered
            .iter()
            .map(|server| {
                (
                    lock(&server.entry).name.clone(),
                    server.registered_config.clone(),
                )
            })
            .collect();
        let mut removed: Vec<Arc<McpServer>> = Vec::new();
        {
            let mut servers = lock(&self.servers);
            servers.retain(|server| {
                let entry = lock(&server.entry);
                if entry.scope != Some(McpScope::Extension) {
                    return true;
                }
                let keep = next
                    .get(&entry.name)
                    .is_some_and(|config| *config == server.registered_config);
                if !keep {
                    removed.push(server.clone());
                }
                keep
            });
            for server in &registered {
                let name = lock(&server.entry).name.clone();
                if !servers
                    .iter()
                    .any(|existing| lock(&existing.entry).name == name)
                {
                    servers.push(server.clone());
                }
            }
        }
        for server in &removed {
            let name = lock(&server.entry).name.clone();
            self.hide_tools(&name);
        }
        self.ensure_discovery_active(ctx);
        for server in &removed {
            let connection = server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(connection) = connection {
                connection.close().await;
            }
        }
        // Snapshot first — see `pending_servers` for the lock-order rationale.
        let servers = lock(&self.servers).clone();
        let added: Vec<Arc<McpServer>> = servers
            .iter()
            .filter(|server| {
                let entry = lock(&server.entry);
                entry.scope == Some(McpScope::Extension)
                    && entry.config.enabled()
                    && server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .is_none()
            })
            .cloned()
            .collect();
        if !self.session_active() || added.is_empty() {
            return Ok(Value::Null);
        }
        for server in &added {
            let ready = self.start_connection(server.clone(), None);
            *lock_server_ready(server) = Some(ready);
        }
        for server in &added {
            let ready = lock_server_ready(server).clone();
            if let Some(mut ready) = ready {
                let _ = ready.wait_for(|ready| *ready).await;
            }
        }
        self.report_problems(ctx, Some(&added));
        Ok(Value::Null)
    }

    /// `session_shutdown` handler (index.ts:1243).
    async fn on_session_shutdown(self: &Arc<Self>) -> Result<Value, String> {
        lock(&self.session).cancel();
        // Shutdown waits for aborted sign-ins and manager actions to clean up
        // (index.ts:1246-1249).
        self.wait_background().await;
        let servers = lock(&self.servers).clone();
        *lock(&self.servers) = Vec::new();
        for server in servers {
            let connection = server
                .connection
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(connection) = connection {
                connection.close().await;
            }
        }
        Ok(Value::Null)
    }

    /// `/mcp` handler (index.ts:1122).
    async fn run_command(
        self: &Arc<Self>,
        args: String,
        ctx: ExtensionCommandContext,
    ) -> Result<(), String> {
        let base = ctx.base().clone();
        let parts: Vec<String> = args.split_whitespace().map(str::to_owned).collect();
        let action = parts.first().cloned();
        let Some(action) = action else {
            return self.manage(&ctx).await;
        };
        if parts.len() > 2 {
            if let Ok(ui) = base.ui() {
                ui.notify(MCP_USAGE, NotifyType::Warning);
            }
            return Ok(());
        }
        let name = parts.get(1).cloned();
        match action.as_str() {
            "login" => {
                if let Some(server) = self.pick_for_oauth(&base, name.as_deref()) {
                    self.login_command(&base, &server).await;
                }
            }
            "logout" => {
                if let Some(server) = self.pick_for_oauth(&base, name.as_deref()) {
                    let name = lock(&server.entry).name.clone();
                    let removed = self.sign_out(&server).await;
                    if let Ok(ui) = base.ui() {
                        ui.notify(
                            &if removed {
                                format!("Signed out of MCP server \"{name}\".")
                            } else {
                                format!("No stored credentials for MCP server \"{name}\".")
                            },
                            NotifyType::Info,
                        );
                    }
                }
            }
            "reconnect" => {
                if let Some(server) = self.pick_for_reconnect(&base, name.as_deref()) {
                    let name = lock(&server.entry).name.clone();
                    let connection = server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    match connection {
                        Some(connection) => {
                            let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                            self.declare_pending_reconnect(&server, async move {
                                let _ = done_rx.await;
                            });
                            let result = connection.reconnect().await;
                            let _ = done_tx.send(());
                            match result {
                                Ok(()) => {
                                    self.ensure_discovery_active(&base);
                                    if let Ok(ui) = base.ui() {
                                        ui.notify(
                                            &format!(
                                                "Reconnected to MCP server \"{name}\" ({}).",
                                                describe_state(&server).unwrap_or_default()
                                            ),
                                            NotifyType::Info,
                                        );
                                    }
                                }
                                Err(error) => {
                                    if let Ok(ui) = base.ui() {
                                        ui.notify(&error.to_string(), NotifyType::Error);
                                    }
                                }
                            }
                        }
                        None => {
                            if let Ok(ui) = base.ui() {
                                ui.notify(
                                    &format!("MCP server \"{name}\" is disabled."),
                                    NotifyType::Error,
                                );
                            }
                        }
                    }
                }
            }
            _ => {
                if let Ok(ui) = base.ui() {
                    ui.notify(MCP_USAGE, NotifyType::Warning);
                }
            }
        }
        Ok(())
    }

    fn pick_for_oauth(&self, ctx: &ExtensionContext, name: Option<&str>) -> Option<Arc<McpServer>> {
        if let Some(name) = name {
            let server = self.pick_server(name);
            if server.is_none() {
                if let Ok(ui) = ctx.ui() {
                    ui.notify(
                        &format!("No MCP server named \"{name}\"."),
                        NotifyType::Error,
                    );
                }
                return None;
            }
            let server = server.expect("checked");
            if !uses_oauth(&lock(&server.entry)) {
                if let Ok(ui) = ctx.ui() {
                    ui.notify(
                        "No enabled MCP server uses OAuth. Only HTTP servers without an Authorization header do.",
                        NotifyType::Error,
                    );
                }
                return None;
            }
            return Some(server);
        }
        let eligible: Vec<Arc<McpServer>> = self
            .server_snapshot()
            .into_iter()
            .filter(|server| uses_oauth(&lock(&server.entry)))
            .collect();
        futures::executor::block_on(pick_from_list(ctx, eligible, "MCP server"))
    }

    fn pick_for_reconnect(
        &self,
        ctx: &ExtensionContext,
        name: Option<&str>,
    ) -> Option<Arc<McpServer>> {
        if let Some(name) = name {
            let server = self.pick_server(name);
            if server.is_none()
                && let Ok(ui) = ctx.ui()
            {
                ui.notify(
                    &format!("No MCP server named \"{name}\"."),
                    NotifyType::Error,
                );
            }
            return server;
        }
        let eligible: Vec<Arc<McpServer>> = self
            .server_snapshot()
            .into_iter()
            .filter(|server| {
                server
                    .connection
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .is_some()
            })
            .collect();
        futures::executor::block_on(pick_from_list(ctx, eligible, "MCP server"))
    }

    /// `loginCommand` (index.ts:876).
    async fn login_command(self: &Arc<Self>, ctx: &ExtensionContext, server: &Arc<McpServer>) {
        let name = lock(&server.entry).name.clone();
        let Ok(ui) = ctx.ui() else {
            return;
        };
        if !ctx.has_ui().unwrap_or(false) {
            ui.notify(
                &format!("Signing in to MCP server \"{name}\" requires interactive mode."),
                NotifyType::Error,
            );
            return;
        }
        let tui_mode = ctx
            .mode()
            .map(|mode| mode == rpi_ext_host::types::ExtensionMode::Tui)
            .unwrap_or(false);
        let prompt = NotifySignInPrompt {
            ui: ui.clone(),
            name: name.clone(),
            tui_mode,
        };
        let failure = self.sign_in(server, &prompt, None).await;
        // The session ended meanwhile, which cancelled the sign-in and made
        // `ctx` stale (index.ts:1101-1102).
        if !self.session_active() {
            return;
        }
        if let Some(failure) = failure {
            let kind = if failure == "Sign-in cancelled." {
                NotifyType::Info
            } else {
                NotifyType::Error
            };
            ui.notify(&failure, kind);
            return;
        }
        self.ensure_discovery_active(ctx);
        let tools = server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|connection| connection.tools().len())
            .unwrap_or(0);
        ui.notify(
            &format!("Signed in to MCP server \"{name}\" ({tools} tools)."),
            NotifyType::Info,
        );
    }

    /// Manager loop (`/mcp` with no action, index.ts:791).
    async fn manage(self: &Arc<Self>, ctx: &ExtensionCommandContext) -> Result<(), String> {
        let base = ctx.base().clone();
        let Ok(ui) = base.ui() else {
            return Ok(());
        };
        if !ctx.has_ui().unwrap_or(false) {
            ui.notify(&self.format_status(), NotifyType::Info);
            return Ok(());
        }
        loop {
            let servers = self.server_snapshot();
            if servers.is_empty() {
                ui.notify(
                    &format!(
                        "No MCP servers configured. Add them to {} or .rpi/mcp.json.",
                        crate::config::get_agent_dir().join("mcp.json").display()
                    ),
                    NotifyType::Info,
                );
                return Ok(());
            }
            let Some(server) = pick_from_list(&base, servers, "MCP servers").await else {
                return Ok(());
            };
            let Some(action) = self.pick_action(&base, &server).await else {
                continue;
            };
            let name = lock(&server.entry).name.clone();
            match action.as_str() {
                "signin" => self.login_command(&base, &server).await,
                "tools" => {
                    let tools = server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .as_ref()
                        .map(|connection| connection.tools())
                        .unwrap_or_default();
                    let description = tools
                        .iter()
                        .map(|tool| {
                            format!(
                                "{} [{}]",
                                tool.name,
                                super::config::get_mcp_tool_exposure(
                                    &lock(&server.entry).config,
                                    &tool.name
                                )
                                .as_str()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    ui.notify(
                        &format!("Tools of {name}:\n{description}"),
                        NotifyType::Info,
                    );
                }
                "exposure" => {
                    let exposures = ["codemode", "deferred", "direct", "hidden"];
                    let choice = ui
                        .select(
                            &format!("Exposure of {name}"),
                            &exposures.map(str::to_owned),
                            None,
                        )
                        .await;
                    if let Some(choice) = choice
                        && let Some(exposure) = McpExposure::parse(&choice)
                    {
                        let failure = self.set_exposure(&name, exposure);
                        *lock(&server.message) = failure.clone();
                        if let Some(failure) = failure {
                            ui.notify(&failure, NotifyType::Error);
                        }
                    }
                }
                "enable" | "disable" | "enable-project" | "disable-project" => {
                    // `const enable = action.startsWith("enable")` /
                    // `action.endsWith("-project")` (index.ts:969-974).
                    let enable = action.starts_with("enable");
                    let in_project = action.ends_with("-project");
                    let state = self.clone();
                    let name = name.clone();
                    let ctx = base.clone();
                    self.run_in_background(&base, &server, async move {
                        state.set_enabled(&ctx, &name, enable, in_project).await
                    });
                }
                "reconnect" => {
                    let connection = server
                        .connection
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .clone();
                    if let Some(connection) = connection {
                        ui.notify(&format!("Reconnecting to {name}…"), NotifyType::Info);
                        let server_for_ready = server.clone();
                        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                        self.declare_pending_reconnect(&server, async move {
                            let _ = done_rx.await;
                        });
                        self.run_in_background(&base, &server, async move {
                            // Reconnect after a pending readiness settles
                            // (index.ts:723-731).
                            let ready = lock_server_ready(&server_for_ready).clone();
                            if let Some(mut ready) = ready {
                                let _ = ready.wait_for(|ready| *ready).await;
                            }
                            let result = connection.reconnect().await;
                            let _ = done_tx.send(());
                            result.err().map(|error| error.to_string())
                        });
                    }
                }
                "signout" => {
                    self.sign_out(&server).await;
                }
                _ => {}
            }
        }
    }

    async fn pick_action(&self, ctx: &ExtensionContext, server: &Arc<McpServer>) -> Option<String> {
        let ui = ctx.ui().ok()?;
        let entry = lock(&server.entry).clone();
        let connection = server
            .connection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // Global servers without an override can be turned on or off for the
        // trusted project alone (index.ts:756-762).
        let in_project = in_project_available(&entry, lock(&self.project_config).is_some());
        let mut options: Vec<String> = Vec::new();
        if !entry.config.enabled() {
            options.push("enable".to_owned());
            if in_project {
                options.push("enable-project".to_owned());
            }
        } else {
            let state = connection.as_ref().map(|connection| connection.state());
            if state == Some(ServerState::NeedsAuth) {
                options.push("signin".to_owned());
            }
            if state == Some(ServerState::Connected) {
                options.push("tools".to_owned());
            }
            if matches!(
                state,
                Some(
                    ServerState::Failed
                        | ServerState::Disconnected
                        | ServerState::Connected
                        | ServerState::NeedsAuth
                )
            ) {
                options.push("reconnect".to_owned());
            }
            if state == Some(ServerState::Connected)
                && connection
                    .as_ref()
                    .is_some_and(|connection| connection.oauth_url().is_some())
            {
                options.push("signout".to_owned());
            }
            options.push("exposure".to_owned());
            options.push("disable".to_owned());
            if in_project {
                options.push("disable-project".to_owned());
            }
        }
        if let Some(message) = lock(&server.message).clone() {
            ui.notify(&message, NotifyType::Warning);
        }
        let choice = ui
            .select(&format!("MCP server {}", entry.name), &options, None)
            .await?;
        Some(choice)
    }
}

async fn pick_from_list(
    ctx: &ExtensionContext,
    servers: Vec<Arc<McpServer>>,
    title: &str,
) -> Option<Arc<McpServer>> {
    let ui = ctx.ui().ok()?;
    if servers.len() == 1 {
        return servers.into_iter().next();
    }
    let labels: Vec<String> = servers
        .iter()
        .map(|server| {
            let entry = lock(&server.entry);
            let state = describe_state(server).unwrap_or_else(|| "disabled".to_owned());
            // `override ? "global, project override" : (scope ?? source)`
            // (index.ts:805).
            let origin = if entry.override_path.is_some() {
                "global, project override".to_owned()
            } else {
                entry
                    .scope
                    .map(McpScope::as_str)
                    .unwrap_or(entry.source.as_str())
                    .to_owned()
            };
            format!("{} ({state}, {origin})", entry.name)
        })
        .collect();
    let choice = ui.select(title, &labels, None).await?;
    let name = choice
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    servers
        .into_iter()
        .find(|server| lock(&server.entry).name == name)
}

/// `McpSignInPrompt` over `ctx.ui` (index.ts:876 + ui.ts redirect view).
struct NotifySignInPrompt {
    ui: Arc<dyn rpi_ext_host::api::UiBridge>,
    name: String,
    tui_mode: bool,
}

#[async_trait::async_trait]
impl McpSignInPrompt for NotifySignInPrompt {
    fn show_authorization_url(&self, url: url::Url) {
        let text = sign_in_url_display(&url, self.tui_mode);
        self.ui.notify(
            &format!(
                "Sign in to MCP server \"{}\" in your browser:\n{text}",
                self.name
            ),
            NotifyType::Info,
        );
        open_browser(url.as_str());
    }

    async fn prompt_for_redirect_url(&self, signal: CancellationToken) -> Option<String> {
        // The callback's signal resolves the prompt when the browser reached
        // the loopback server first; Esc in the dialog resolves `None`.
        let message = format!(
            "Waiting for sign-in to \"{}\". If the browser cannot reach this machine, paste the URL it was redirected to.",
            self.name
        );
        tokio::select! {
            () = signal.cancelled() => None,
            value = self.ui.input(&message, Some("http://127.0.0.1:.../callback?code=..."), None) => value,
        }
    }
}

/// Best-effort platform browser opener (upstream `openBrowser`).
fn open_browser(url: &str) {
    crate::utils::open_browser::open_browser(url);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::mcp::config::validate_mcp_server_config;

    fn entry(name: &str, config: Value) -> McpServerEntry {
        McpServerEntry {
            name: name.to_owned(),
            config: validate_mcp_server_config(name, &config).unwrap(),
            source: "test".to_owned(),
            scope: Some(McpScope::Global),
            override_path: None,
        }
    }

    #[test]
    fn renders_the_mcp_servers_section() {
        let servers = vec![
            McpServerListing {
                entry: entry(
                    "docs",
                    json!({"command": "x", "description": "Documentation search"}),
                ),
                instructions: None,
            },
            McpServerListing {
                entry: entry("direct-only", json!({"command": "x", "exposure": "direct"})),
                instructions: None,
            },
            McpServerListing {
                entry: entry("deferred", json!({"command": "x", "exposure": "deferred"})),
                instructions: None,
            },
        ];
        let section = render_servers_section(&servers).expect("section");
        assert!(
            section.starts_with("MCP servers whose tools are not declared to you."),
            "{section}"
        );
        assert!(
            section.contains("Call the tools of `codemode` servers"),
            "{section}"
        );
        assert!(
            section.contains("Load the tools of `tool_search` servers"),
            "{section}"
        );
        assert!(
            section.contains("- mcp__docs (codemode): Documentation search"),
            "{section}"
        );
        assert!(
            section.contains("- mcp__deferred (tool_search)"),
            "{section}"
        );
        assert!(!section.contains("direct-only"), "{section}");
    }

    #[test]
    fn section_prefers_instructions_and_omits_when_none() {
        let servers = vec![McpServerListing {
            entry: entry("s", json!({"command": "x"})),
            instructions: Some("First line\nsecond".to_owned()),
        }];
        let section = render_servers_section(&servers).unwrap();
        assert!(
            section.contains("mcp__s (codemode): First line"),
            "{section}"
        );
        assert!(render_servers_section(&[]).is_none());
        let direct = vec![McpServerListing {
            entry: entry("d", json!({"command": "x", "exposure": "direct"})),
            instructions: None,
        }];
        assert!(render_servers_section(&direct).is_none());
    }

    #[test]
    fn direct_and_indirect_exposures() {
        assert!(has_direct_tools(&entry(
            "a",
            json!({"command": "x", "exposure": "direct"})
        )));
        assert!(!has_direct_tools(&entry("b", json!({"command": "x"}))));
        assert!(has_indirect_tools(&entry("b", json!({"command": "x"}))));
        assert!(has_indirect_tools(&entry(
            "c",
            json!({"command": "x", "exposure": "hidden", "toolExposure": {"t": "deferred"}})
        )));
    }

    #[test]
    fn find_replacer_detects_tool_and_command_owners() {
        let own = "<inline:mcp>";
        assert_eq!(find_replacer(own, &[], &[]), None);
        // The built-in's own registrations never count.
        assert_eq!(
            find_replacer(
                own,
                &[json!({"name": "mcp", "sourceInfo": {"path": own}})],
                &[]
            ),
            None
        );
        // Another extension's `mcp` tool takes over (tool path).
        assert_eq!(
            find_replacer(
                own,
                &[
                    json!({"name": "other", "sourceInfo": {"path": "<inline:x>"}}),
                    json!({"name": "mcp", "sourceInfo": {"path": "<inline:adapter>"}}),
                ],
                &[]
            ),
            Some("<inline:adapter>".to_owned())
        );
        // Another extension's `/mcp` command takes over (command path).
        assert_eq!(
            find_replacer(
                own,
                &[],
                &[json!({"name": "mcp", "sourceInfo": {"path": "<inline:adapter>"}})]
            ),
            Some("<inline:adapter>".to_owned())
        );
        // A registration without source info is not a replacer.
        assert_eq!(find_replacer(own, &[json!({"name": "mcp"})], &[]), None);
        // Tool detection wins over command detection.
        assert_eq!(
            find_replacer(
                own,
                &[json!({"name": "mcp", "sourceInfo": {"path": "<inline:tool>"}})],
                &[json!({"name": "mcp", "sourceInfo": {"path": "<inline:cmd>"}})]
            ),
            Some("<inline:tool>".to_owned())
        );
    }

    #[test]
    fn pending_mcp_tools_keeps_unregistered_restored_names() {
        let registered = HashSet::from(["mcp__docs__search".to_owned()]);
        let active = [
            "read".to_owned(),
            "mcp__docs__search".to_owned(), // registered → not pending
            "mcp__git__log".to_owned(),     // not registered → pending
            "todo".to_owned(),
        ];
        assert_eq!(
            pending_mcp_tools(&active, &registered),
            HashSet::from(["mcp__git__log".to_owned()])
        );
        // Non-mcp names never become pending.
        assert!(pending_mcp_tools(&["read".to_owned()], &HashSet::new()).is_empty());
    }

    #[test]
    fn attachable_pending_tools_reattaches_registered_names() {
        let pending = HashSet::from(["mcp__git__log".to_owned(), "mcp__late".to_owned()]);
        let registered = HashSet::from(["mcp__git__log".to_owned()]);
        // `mcp__git__log` registered but inactive → attached; `mcp__late` is
        // still missing (pending until the next prompt clears it).
        assert_eq!(
            attachable_pending_tools(&pending, &["read".to_owned()], &registered),
            vec!["mcp__git__log".to_owned()]
        );
        // Already active → not re-attached.
        assert!(
            attachable_pending_tools(&pending, &["mcp__git__log".to_owned()], &registered)
                .is_empty()
        );
        // Nothing registered yet → nothing attached.
        assert!(attachable_pending_tools(&pending, &[], &HashSet::new()).is_empty());
    }

    #[test]
    fn before_agent_start_result_carries_the_section_or_null() {
        let with = servers_section_options(Some("MCP servers whose tools…".to_owned()));
        assert_eq!(
            with["systemPromptOptions"]["sections"][MCP_SERVERS_SECTION],
            json!("MCP servers whose tools…")
        );
        let without = servers_section_options(None);
        assert!(without["systemPromptOptions"]["sections"][MCP_SERVERS_SECTION].is_null());
    }

    #[test]
    fn sign_in_url_is_a_hyperlink_only_in_tui_mode() {
        let url = url::Url::parse("https://as.example/authorize?client_id=x").unwrap();
        let tui = sign_in_url_display(&url, true);
        assert!(
            tui.contains("\u{1b}]8;;https://as.example/authorize?client_id=x"),
            "{tui}"
        );
        assert!(
            tui.contains("https://as.example/authorize?client_id=x\u{1b}\\"),
            "{tui}"
        );
        let plain = sign_in_url_display(&url, false);
        assert_eq!(plain, url.as_str());
        assert!(!plain.contains('\u{1b}'));
    }

    /// `inProject` (index.ts:756): only global servers without an override,
    /// in a trusted project, get the project enable/disable arms.
    #[test]
    fn in_project_arms_only_for_global_servers_without_override() {
        let global = entry("docs", json!({"url": "https://x"}));
        assert!(in_project_available(&global, true));
        assert!(!in_project_available(&global, false));

        let mut overridden = global.clone();
        overridden.override_path = Some("/p/.rpi/mcp.json".to_owned());
        assert!(!in_project_available(&overridden, true));

        let mut project = global.clone();
        project.scope = Some(McpScope::Project);
        assert!(!in_project_available(&project, true));
    }

    /// `AbortSignal.any` (index.ts:687): the merged sign-in signal cancels
    /// when either the session or the cancel key aborts.
    #[tokio::test]
    async fn merged_signals_cancel_with_either_input() {
        let session = CancellationToken::new();
        let cancel = CancellationToken::new();
        let merged = merge_signals(&session, Some(cancel.clone()));
        assert!(!merged.is_cancelled());
        cancel.cancel();
        for _ in 0..100 {
            if merged.is_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            merged.is_cancelled(),
            "the cancel key aborts the merged token"
        );

        let session = CancellationToken::new();
        let merged = merge_signals(&session, None);
        session.cancel();
        assert!(
            merged.is_cancelled(),
            "without a cancel key the session wins"
        );

        let cancelled_session = CancellationToken::new();
        cancelled_session.cancel();
        let merged = merge_signals(&cancelled_session, Some(CancellationToken::new()));
        assert!(
            merged.is_cancelled(),
            "an aborted session cancels immediately"
        );
    }

    // -- state-level manager tests (FR-A R4 / FR-C R3 / FR-D) ---------------

    fn test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-mcp-ui-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn test_state(tag: &str) -> (Arc<McpBuiltinState>, std::path::PathBuf) {
        let dir = test_dir(tag);
        let extension = Arc::new(rpi_ext_host::api::LoadedExtension::new(
            "<test:mcp>",
            "<test:mcp>",
        ));
        let api = ExtensionApi::for_extension(
            extension,
            rpi_ext_host::api::ExtensionRuntime::new(),
            &dir.to_string_lossy(),
        );
        let model_runtime = crate::core::model_runtime::ModelRuntime::create(
            crate::core::model_runtime::CreateModelRuntimeOptions {
                credentials: None,
                auth_path: Some(dir.join("auth.json")),
                models_path: crate::core::model_runtime::ModelsPathInput::Path(
                    dir.join("models.json"),
                ),
                ..Default::default()
            },
        )
        .await;
        (Arc::new(McpBuiltinState::new(api, model_runtime)), dir)
    }

    fn test_server(name: &str, config: Value, source: &str) -> Arc<McpServer> {
        Arc::new(McpServer {
            entry: Mutex::new(McpServerEntry {
                name: name.to_owned(),
                config: validate_mcp_server_config(name, &config).unwrap(),
                source: source.to_owned(),
                scope: Some(McpScope::Global),
                override_path: None,
            }),
            connection: Mutex::new(None),
            registered_config: None,
            message: Mutex::new(None),
            ready: Mutex::new(None),
            attempt: std::sync::atomic::AtomicU64::new(0),
            closing: Mutex::new(None),
        })
    }

    /// FR-A R4 end to end: "Enable/Disable in this project" writes the
    /// project override and leaves the user's file untouched.
    #[tokio::test]
    async fn save_config_in_project_writes_the_project_file_only() {
        let (state, dir) = test_state("in-project").await;
        let global = dir.join("mcp.json");
        let project_dir = dir
            .join("project")
            .join(super::super::config::CONFIG_DIR_NAME);
        let project = project_dir.join("mcp.json");
        std::fs::write(&global, r#"{"mcpServers":{"docs":{"command":"x"}}}"#).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(&project, r#"{"mcpServers":{}}"#).unwrap();
        let global_before = std::fs::read_to_string(&global).unwrap();
        *lock(&state.project_config) = Some(project.display().to_string());
        let server = test_server(
            "docs",
            json!({"command": "x"}),
            &global.display().to_string(),
        );
        lock(&state.servers).push(server.clone());

        let failure = state.save_config(
            &server,
            McpServerConfigPatch {
                enabled: Some(false),
                exposure: None,
            },
            true,
        );
        assert!(failure.is_none(), "{failure:?}");
        let project_raw: Value =
            serde_json::from_str(&std::fs::read_to_string(&project).unwrap()).unwrap();
        assert_eq!(project_raw["mcpServers"]["docs"], json!({"enabled": false}));
        assert_eq!(
            std::fs::read_to_string(&global).unwrap(),
            global_before,
            "the user's mcp.json is not rewritten"
        );
        let entry = lock(&server.entry).clone();
        assert_eq!(
            entry.override_path.as_deref(),
            Some(project.display().to_string().as_str())
        );
        assert!(!entry.config.enabled());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FR-C R3 / FR-D: shutdown waits for tracked work (sign-ins and
    /// manager actions) to clean up.
    #[tokio::test]
    async fn wait_background_waits_for_tracked_work() {
        let (state, dir) = test_state("track").await;
        let guard = state.track();
        let waiter = {
            let state = state.clone();
            tokio::spawn(async move { state.wait_background().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "wait_background blocks while tracked"
        );
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("wait_background returns after the work settles")
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FR-D R2: a background action's result is dropped when a later
    /// connection attempt replaced it, and shown for the live attempt.
    #[tokio::test]
    async fn run_in_background_drops_the_result_of_a_replaced_attempt() {
        let (state, dir) = test_state("background").await;
        state.start_session();
        let ctx = state.api.context();
        let server = test_server("docs", json!({"url": "http://127.0.0.1:9/mcp"}), "test");
        lock(&state.servers).push(server.clone());

        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        state.run_in_background(&ctx, &server, async move {
            let _ = wait.await;
            Some("late".to_owned())
        });
        server.attempt.fetch_add(1, Ordering::SeqCst);
        let _ = release.send(());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            lock(&server.message).is_none(),
            "a replaced attempt's result is dropped"
        );

        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        state.run_in_background(&ctx, &server, async move {
            let _ = wait.await;
            Some("shown".to_owned())
        });
        let _ = release.send(());
        for _ in 0..100 {
            if lock(&server.message).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(lock(&server.message).as_deref(), Some("shown"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// FR-D R2: disabling registers a closing signal that the next enable
    /// consumes, serializing the replacement.
    #[tokio::test]
    async fn disabling_serializes_the_next_enable() {
        let (state, dir) = test_state("closing").await;
        state.start_session();
        let ctx = state.api.context();
        let global = dir.join("mcp.json");
        std::fs::write(
            &global,
            r#"{"mcpServers":{"docs":{"url":"http://127.0.0.1:9/mcp"}}}"#,
        )
        .unwrap();
        let server = test_server(
            "docs",
            json!({"url": "http://127.0.0.1:9/mcp"}),
            &global.display().to_string(),
        );
        lock(&state.servers).push(server.clone());

        assert!(
            state
                .set_enabled(&ctx, "docs", false, false)
                .await
                .is_none()
        );
        assert!(
            lock(&server.closing).is_some(),
            "disable registers the closing receiver"
        );
        assert!(!lock(&server.entry).config.enabled());
        assert!(state.set_enabled(&ctx, "docs", true, false).await.is_none());
        assert!(
            lock(&server.closing).is_none(),
            "enable consumes the closing receiver before connecting"
        );
        assert!(lock(&server.entry).config.enabled());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// R2-K03: `startConnection` registers a pending namespace for servers with
    /// indirect tools, and settles it as failed when the server cannot connect.
    #[tokio::test]
    async fn start_connection_registers_a_pending_namespace_for_indirect_servers_only() {
        let (state, dir) = test_state("pending-namespace").await;
        state.start_session();
        let direct = test_server(
            "direct",
            json!({"url": "http://127.0.0.1:1/mcp", "exposure": "direct"}),
            "test",
        );
        let _direct_ready = state.start_connection(direct, None);
        assert!(
            state.api.get_pending_namespaces().unwrap().is_empty(),
            "a direct server has no pending namespace"
        );
        let indirect = test_server(
            "docs",
            json!({"url": "http://127.0.0.1:1/mcp", "exposure": "codemode"}),
            "test",
        );
        let _ready = state.start_connection(indirect, None);
        let pending = state.api.get_pending_namespaces().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].namespace.name, "mcp__docs");
        assert_eq!(pending[0].namespace.aliases, Some(vec!["docs".to_owned()]));
        let outcome = tokio::time::timeout(Duration::from_secs(15), pending[0].ready.clone())
            .await
            .expect("the attempt settles");
        assert!(
            outcome.is_err(),
            "an unreachable server reports why its tools will not come"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if state.api.get_pending_namespaces().unwrap().is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the settled pending entry is cleaned up");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod v111_mcp_ui_tests {
    use super::*;
    use crate::extensions::mcp::config::validate_mcp_server_config;

    fn entry(name: &str, config: Value) -> McpServerEntry {
        McpServerEntry {
            name: name.to_owned(),
            config: validate_mcp_server_config(name, &config).unwrap(),
            source: "test".to_owned(),
            scope: Some(McpScope::Global),
            override_path: None,
        }
    }

    fn tool(name: &str, input_schema: Value) -> rpi_mcp::types::Tool {
        rpi_mcp::types::Tool {
            name: name.to_owned(),
            title: None,
            description: None,
            input_schema,
            output_schema: None,
            annotations: None,
            execution: None,
            meta: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn summary_skips_colon_headings() {
        let listing = McpServerListing {
            entry: entry("azure", json!({"command": "x"})),
            instructions: Some(
                "Azure MCP server usage rules:\n- Use azd for deployments.".to_owned(),
            ),
        };
        assert_eq!(server_summary(&listing), "- Use azd for deployments.");
        let section = render_servers_section(&[listing]).unwrap();
        assert!(
            section.contains("- mcp__azure (codemode): - Use azd"),
            "{section}"
        );
        let description = McpServerListing {
            entry: entry(
                "docs",
                json!({"command": "x", "description": "Docs search.\nMore."}),
            ),
            instructions: Some("Ignored.".to_owned()),
        };
        assert_eq!(server_summary(&description), "Docs search.");
    }

    #[test]
    fn direct_tools_with_provider_rejected_names_are_demoted() {
        let direct = entry("s", json!({"command": "x", "exposure": "direct"}));
        let bad = tool(
            "vector",
            json!({"type": "object", "properties": {"$vectorSearch": {}}}),
        );
        let bad_nested = tool(
            "range",
            json!({"type": "object", "properties": {"filter": {"properties": {"StartTime<": {}}}}}),
        );
        let good = tool(
            "query",
            json!({"type": "object", "properties": {"query": {"type": "string"}}}),
        );
        assert!(is_demoted(&direct, &bad));
        assert!(is_demoted(&direct, &bad_nested));
        assert!(!is_demoted(&direct, &good));
        assert_eq!(tool_exposure_for(&direct, &bad), McpExposure::Codemode);
        assert_eq!(tool_exposure_for(&direct, &good), McpExposure::Direct);
        assert!(has_demoted_tools(&direct, &[good.clone(), bad.clone()]));
        assert!(!has_demoted_tools(&direct, std::slice::from_ref(&good)));
        assert_eq!(
            demoted_tools_warning(&direct, &[bad.clone(), good.clone()]),
            Some(
                "s: vector only reachable from codemode (parameter names providers reject)"
                    .to_owned()
            )
        );
        assert_eq!(
            demoted_tools_warning(&direct, std::slice::from_ref(&good)),
            None
        );

        let codemode = entry("s", json!({"command": "x"}));
        assert!(!is_demoted(&codemode, &bad));
        let override_direct = entry(
            "s",
            json!({"command": "x", "toolExposure": {"vector": "direct"}}),
        );
        assert!(is_demoted(&override_direct, &bad));
        let definition = create_mcp_tool_definition(CreateMcpToolOptions {
            server: "s".to_owned(),
            tool: bad,
            name: "mcp__s__vector".to_owned(),
            exposure: tool_exposure_for(
                &direct,
                &tool(
                    "vector",
                    json!({"type": "object", "properties": {"$vectorSearch": {}}}),
                ),
            ),
            namespace: ToolNamespace {
                name: "mcp__s".to_owned(),
                aliases: Some(vec!["s".to_owned()]),
                description: None,
                instructions: None,
            },
            timeout_ms: 1_000,
            get_client: Arc::new(|| Box::pin(async { Err("unused".to_owned()) })),
            readable_resources: None,
        });
        assert_eq!(definition.exposure, ToolExposure::Codemode);
    }

    #[test]
    fn codemode_section_hides_its_namespaces_from_mcp_servers() {
        let tools = vec![
            json!({
                "name": "mcp__docs__search",
                "exposure": "codemode",
                "namespace": {"name": "mcp__docs"}
            }),
            json!({
                "name": "mcp__pending__list",
                "exposure": "deferred",
                "namespace": {"name": "mcp__pending"}
            }),
            json!({
                "name": "mcp__direct__run",
                "exposure": "direct",
                "namespace": {"name": "mcp__direct"}
            }),
        ];
        let with_section = json!({
            "systemPromptOptions": {"sections": {"codemode": "MCP namespaces"}}
        });
        let listed = codemode_listed_namespaces(&with_section, &tools, &[]);
        assert!(listed.contains("mcp__docs"));
        assert!(listed.contains("mcp__pending"));
        assert!(!listed.contains("mcp__direct"));
        assert_eq!(listed.len(), 2);
        // Pending namespaces listed by the codemode section hide their
        // servers from `mcp_servers` too.
        let connecting = rpi_ext_host::types::PendingNamespace {
            namespace: ToolNamespace {
                name: "mcp__connecting".to_owned(),
                aliases: None,
                description: None,
                instructions: None,
            },
            ready: futures::future::pending::<Result<(), String>>()
                .boxed()
                .shared(),
        };
        let listed = codemode_listed_namespaces(&with_section, &tools, &[connecting]);
        assert!(listed.contains("mcp__connecting"));
        assert_eq!(listed.len(), 3);
        let without_section = json!({
            "systemPromptOptions": {"sections": {"codemode": null}}
        });
        assert!(codemode_listed_namespaces(&without_section, &tools, &[]).is_empty());
        assert!(codemode_listed_namespaces(&json!({}), &tools, &[]).is_empty());
    }
}
#[cfg(test)]
mod reachability_tests {
    use super::*;

    #[test]
    fn discovery_plan_requires_reaches_declaration_and_auto_enable() {
        let active: Vec<String> = Vec::new();
        let (activate, reachable) = discovery_plan(&active, true, false, true, false, false);
        assert!(activate.is_empty(), "autoEnableCodemode=false");
        assert!(reachable.is_empty());
        let (activate, reachable) = discovery_plan(&active, true, false, true, false, true);
        assert_eq!(activate, ["codemode"]);
        assert_eq!(reachable, ["codemode"]);
        // A foreign same-named tool has no reachesTools declaration.
        let (activate, reachable) = discovery_plan(&active, true, false, false, false, true);
        assert!(activate.is_empty());
        assert!(reachable.is_empty());
        let (activate, reachable) = discovery_plan(&active, false, true, false, true, false);
        assert_eq!(activate, ["tool_search"]);
        assert_eq!(reachable, ["tool_search"]);
    }

    /// R2-K03 (BREAKING): codemode's `reachesTools` returns `[]`; a script's
    /// calls wait for connecting servers through pending namespaces instead.
    #[test]
    fn codemode_reaches_no_server_ahead() {
        let reaches = crate::extensions::codemode::tool::codemode_reaches_tools();
        let reach = reaches(&json!({"code": "return ALL_TOOLS.length"}));
        assert_eq!(reach, json!([]));
        assert!(!McpBuiltinState::reaches_server(&reach, "docs-server"));
        // tool_search still declares `all`.
        assert!(McpBuiltinState::reaches_server(
            &json!("all"),
            "docs-server"
        ));
        // Names compare without case and punctuation (comparableName).
        assert!(McpBuiltinState::reaches_server(
            &json!(["MCP__Docs_Server__Search"]),
            "docs-server"
        ));
    }

    #[test]
    fn reaches_server_matches_all_and_namespace_words() {
        assert!(McpBuiltinState::reaches_server(
            &json!("all"),
            "docs-server"
        ));
        assert!(McpBuiltinState::reaches_server(
            &json!(["mcp__docs_server__search"]),
            "docs-server"
        ));
        assert!(McpBuiltinState::reaches_server(
            &json!(["prefix-mcp__docs_server-suffix"]),
            "docs-server"
        ));
        assert!(!McpBuiltinState::reaches_server(
            &json!(["mcp__other__search"]),
            "docs-server"
        ));
        assert!(!McpBuiltinState::reaches_server(&json!(null), "docs"));
    }
}
