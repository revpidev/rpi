//! MCP server configuration (port of
//! `packages/coding-agent/src/extensions/mcp/config.ts` and the config half
//! of `core/mcp-servers.ts` @ b4afdddf).
//!
//! Servers are read from `mcp.json` in the agent directory and, for trusted
//! projects, from `<project>/.rpi/mcp.json`. Both use the `mcpServers`
//! shape shared by other MCP clients. Project entries replace global
//! entries with the same name; a repository cannot pick where a credential
//! goes (`auth` is global-only).

use std::path::Path;
use std::sync::Arc;

use rpi_ext_host::types::ToolExposure;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::tool_names::tool_pattern_matches;

/// `.rpi` project directory name.
pub const CONFIG_DIR_NAME: &str = crate::config::CONFIG_DIR_NAME;

/// `McpExposure` (mcp-servers.ts): server-side exposure tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpExposure {
    Codemode,
    Deferred,
    Direct,
    Hidden,
}

impl McpExposure {
    pub const ALL: [McpExposure; 4] = [
        McpExposure::Codemode,
        McpExposure::Deferred,
        McpExposure::Direct,
        McpExposure::Hidden,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "codemode" | "codemode-deferred" => Some(McpExposure::Codemode),
            "deferred" => Some(McpExposure::Deferred),
            "direct" => Some(McpExposure::Direct),
            "hidden" => Some(McpExposure::Hidden),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            McpExposure::Codemode => "codemode",
            McpExposure::Deferred => "deferred",
            McpExposure::Direct => "direct",
            McpExposure::Hidden => "hidden",
        }
    }

    /// `toToolExposure` (tools.ts): `codemode` maps to the host's
    /// `deferred` tier (registered, not declared; the codemode tool reaches
    /// it). `direct`/`hidden` map through.
    pub fn to_tool_exposure(self) -> ToolExposure {
        match self {
            McpExposure::Codemode => ToolExposure::Codemode,
            McpExposure::Deferred => ToolExposure::Deferred,
            McpExposure::Direct => ToolExposure::Direct,
            McpExposure::Hidden => ToolExposure::Hidden,
        }
    }
}

/// `McpOAuthConfig` (mcp-servers.ts).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// May reference environment variables or commands; resolved at use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// `client_name` for dynamic client registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// How the client identifies itself without `clientId`: `dcr` (default)
    /// registers dynamically; `cimd` uses rpi's Client ID Metadata Document
    /// (mcp-servers.ts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_registration: Option<String>,
    /// Authorization server metadata document used instead of discovery
    /// (v1.0.0 `d850edee9`); https except on loopback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_server_metadata_url: Option<String>,
}

/// Common server options (mcp-servers.ts).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerCommon {
    /// Default: `codemode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_exposure: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Per-request timeout in seconds (default 60).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    /// MCP protocol revision to use: `"auto"` or `"2026-07-28"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
}

/// `McpStdioServerConfig` (mcp-servers.ts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStdioServerConfig {
    #[serde(flatten)]
    pub common: McpServerCommon,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `McpHttpServerConfig` (mcp-servers.ts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpHttpServerConfig {
    #[serde(flatten)]
    pub common: McpServerCommon,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuthConfig>,
    /// Reuse a pi provider's `/login` token as bearer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<McpAuthConfig>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `auth: { provider }` (mcp-servers.ts).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpAuthConfig {
    pub provider: String,
}

/// `McpServerConfig` (mcp-servers.ts).
#[derive(Debug, Clone, PartialEq)]
pub enum McpServerConfig {
    Stdio(McpStdioServerConfig),
    Http(McpHttpServerConfig),
}

impl McpServerConfig {
    pub fn common(&self) -> &McpServerCommon {
        match self {
            McpServerConfig::Stdio(config) => &config.common,
            McpServerConfig::Http(config) => &config.common,
        }
    }

    pub fn common_mut(&mut self) -> &mut McpServerCommon {
        match self {
            McpServerConfig::Stdio(config) => &mut config.common,
            McpServerConfig::Http(config) => &mut config.common,
        }
    }

    pub fn enabled(&self) -> bool {
        self.common().enabled.unwrap_or(true)
    }

    pub fn exposure(&self) -> McpExposure {
        self.common()
            .exposure
            .as_deref()
            .and_then(McpExposure::parse)
            .unwrap_or(McpExposure::Codemode)
    }

    pub fn timeout_ms(&self) -> u64 {
        self.common()
            .timeout
            .filter(|timeout| *timeout > 0.0)
            .map(|timeout| (timeout * 1000.0) as u64)
            .unwrap_or(60_000)
    }

    /// Configured protocol mode; `None` means the field was not set (the
    /// stdio auto-restart only applies then).
    pub fn protocol(&self) -> Option<rpi_mcp::McpProtocolMode> {
        self.common()
            .protocol
            .as_deref()
            .and_then(rpi_mcp::McpProtocolMode::parse)
    }

    /// URL for HTTP servers.
    pub fn url(&self) -> Option<&str> {
        match self {
            McpServerConfig::Http(config) => Some(&config.url),
            McpServerConfig::Stdio(_) => None,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            McpServerConfig::Stdio(config) => serde_json::to_value(config).unwrap_or(Value::Null),
            McpServerConfig::Http(config) => serde_json::to_value(config).unwrap_or(Value::Null),
        }
    }
}

/// `McpScope` (config.ts): where an entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpScope {
    Global,
    Project,
    Extension,
}

impl McpScope {
    pub fn as_str(self) -> &'static str {
        match self {
            McpScope::Global => "global",
            McpScope::Project => "project",
            McpScope::Extension => "extension",
        }
    }
}

/// `McpServerEntry` (config.ts).
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerEntry {
    pub name: String,
    pub config: McpServerConfig,
    /// Config file that defined the entry, or the extension path.
    pub source: String,
    pub scope: Option<McpScope>,
    /// Project `mcp.json` with an override of this global server's
    /// `enabled`, `exposure`, or `toolExposure` (config.ts).
    pub override_path: Option<String>,
}

/// `LoadedMcpConfig` (config.ts).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedMcpConfig {
    pub servers: Vec<McpServerEntry>,
    /// Activate codemode when `codemode` servers connect (default true).
    pub auto_enable_codemode: Option<bool>,
    pub errors: Vec<String>,
    /// The project `mcp.json` when the project is trusted, where `/mcp`
    /// saves project overrides (config.ts).
    pub project_config: Option<String>,
}

/// `mcpNamespace` (mcp-servers.ts): `mcp__<server>` with `-` → `_`.
pub fn mcp_namespace(server: &str) -> String {
    rpi_mcp::mcp_namespace(server)
}

/// `getMcpToolExposure` (mcp-servers.ts): an exact `toolExposure` key
/// wins; otherwise the first matching `*` pattern; otherwise the server's
/// exposure (default `codemode`).
pub fn get_mcp_tool_exposure(config: &McpServerConfig, tool_name: &str) -> McpExposure {
    let overrides = config.common().tool_exposure.as_ref();
    if let Some(overrides) = overrides {
        if let Some(value) = overrides.get(tool_name).and_then(Value::as_str)
            && let Some(exposure) = McpExposure::parse(value)
        {
            return exposure;
        }
        for (pattern, value) in overrides {
            if pattern.contains('*')
                && let Some(exposure) = value.as_str().and_then(McpExposure::parse)
                && tool_pattern_matches(pattern, tool_name)
            {
                return exposure;
            }
        }
    }
    config.exposure()
}

/// `LOOPBACK_HOSTS` (mcp-servers.ts).
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// `isLoopbackHost`: `url::Url::host_str()` keeps the brackets on IPv6
/// literals, so both sides are normalized. The previous comparison trimmed
/// only the constant and could never match `[::1]` (v0.1.6 review P3).
fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim_matches(['[', ']']);
    LOOPBACK_HOSTS
        .iter()
        .any(|candidate| candidate.trim_matches(['[', ']']) == normalized)
}

/// `isLoopbackRedirectUri` (mcp-servers.ts): an http URI on a loopback
/// host without query or fragment.
pub fn is_loopback_redirect_uri(value: &str) -> bool {
    rpi_mcp::is_loopback_redirect_uri(value)
}

fn is_exposure(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| McpExposure::parse(text).is_some())
}

fn resolve_exposure_alias(value: &Value) -> Value {
    match value.as_str() {
        Some("codemode-deferred") => Value::String("codemode".to_owned()),
        _ => value.clone(),
    }
}

/// `resolveExposureAliases` (mcp-servers.ts).
/// S32 (#3201/#3238): `directTools` is the upstream selector alias:
/// `true` = direct, `"search"` = reachable through tool_search/deferred,
/// an array = those tools direct and the rest codemode. `false` leaves the
/// server's normal exposure. Unknown values are rejected by validation.
fn apply_direct_tools_alias(value: &mut Map<String, Value>) {
    let Some(direct) = value.get("directTools").cloned() else {
        return;
    };
    if value.contains_key("exposure") {
        return;
    }
    match direct {
        Value::Bool(true) => {
            value.insert("exposure".to_owned(), Value::String("direct".to_owned()));
        }
        Value::String(search) if search == "search" => {
            value.insert("exposure".to_owned(), Value::String("deferred".to_owned()));
        }
        Value::Array(tools) => {
            let mut overrides = value
                .get("toolExposure")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for tool in tools {
                if let Some(tool) = tool.as_str() {
                    overrides.insert(tool.to_owned(), Value::String("direct".to_owned()));
                }
            }
            value.insert("toolExposure".to_owned(), Value::Object(overrides));
        }
        _ => {}
    }
}

/// Expand `${NAME:-default}` in string values (S32). Unset/empty variables
/// use the default; an unterminated expression is left verbatim.
fn expand_env_defaults(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let expression = &after[..end];
        if let Some((name, default)) = expression.split_once(":-") {
            let value = std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| default.to_string());
            out.push_str(&value);
        } else {
            out.push_str(&rest[start..start + 2 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_env_defaults_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = expand_env_defaults(text),
        Value::Array(items) => items.iter_mut().for_each(expand_env_defaults_value),
        Value::Object(map) => map.values_mut().for_each(expand_env_defaults_value),
        _ => {}
    }
}

fn resolve_exposure_aliases(mut value: Map<String, Value>) -> Map<String, Value> {
    apply_direct_tools_alias(&mut value);
    for value in value.values_mut() {
        expand_env_defaults_value(value);
    }
    if let Some(exposure) = value.get("exposure").cloned() {
        value.insert("exposure".to_owned(), resolve_exposure_alias(&exposure));
    }
    if let Some(tool_exposure) = value.get("toolExposure").and_then(Value::as_object) {
        let resolved: Map<String, Value> = tool_exposure
            .iter()
            .map(|(tool, exposure)| (tool.clone(), resolve_exposure_alias(exposure)))
            .collect();
        value.insert("toolExposure".to_owned(), Value::Object(resolved));
    }
    value
}

/// `OVERRIDE_KEYS` (config.ts): the only keys a project override may
/// set.
const OVERRIDE_KEYS: [&str; 3] = ["enabled", "exposure", "toolExposure"];

/// `isOverride` (config.ts): an entry without `command`, `url`, and
/// `type` overrides a server defined elsewhere instead of defining one.
fn is_override(value: &Map<String, Value>) -> bool {
    rpi_mcp::is_mcp_server_override(value)
}

/// `validateMcpServerConfig` (mcp-servers.ts): shared transport and OAuth
/// validation, followed by rpi's exposure and auth-provider checks.
pub fn validate_mcp_server_config(name: &str, raw: &Value) -> Result<McpServerConfig, String> {
    let Some(raw) = raw.as_object() else {
        return Err(format!("server \"{name}\" must be an object"));
    };
    let value = resolve_exposure_aliases(raw.clone());
    let options = rpi_mcp::McpServerConfigOptions {
        check_metadata_document_callback: Some(Arc::new(|callback_url| {
            let path = callback_url
                .and_then(|url| url::Url::parse(url).ok())
                .map(|url| {
                    (
                        url.host_str().unwrap_or_default().to_owned(),
                        url.path().to_owned(),
                    )
                });
            if path
                .as_ref()
                .is_some_and(|(host, path)| host == "[::1]" || path != "/callback")
            {
                Some(
                    "oauth.clientRegistration \"cimd\" requires oauth.callbackUrl on localhost or 127.0.0.1 with path /callback"
                        .to_owned(),
                )
            } else {
                None
            }
        })),
    };
    let raw = Value::Object(value.clone());
    let (transport, raw) = match rpi_mcp::validate_mcp_server_config(name, &raw, &options) {
        rpi_mcp::McpServerConfigResult::Http(raw) => (true, raw),
        rpi_mcp::McpServerConfigResult::Stdio(raw) => (false, raw),
        rpi_mcp::McpServerConfigResult::Invalid(error) => return Err(error),
    };
    let exposures = "\"codemode\", \"deferred\", \"direct\", \"hidden\"";
    if let Some(exposure) = value.get("exposure")
        && !is_exposure(exposure)
    {
        return Err(format!(
            "server \"{name}\": exposure must be one of {exposures}"
        ));
    }
    if let Some(direct_tools) = value.get("directTools") {
        let valid = direct_tools.is_boolean()
            || direct_tools.as_str() == Some("search")
            || direct_tools
                .as_array()
                .is_some_and(|tools| tools.iter().all(Value::is_string));
        if !valid {
            return Err(format!(
                "server \"{name}\": directTools must be a boolean, \"search\", or an array of tool names"
            ));
        }
    }
    if let Some(tool_exposure) = value.get("toolExposure") {
        let Some(map) = tool_exposure.as_object() else {
            return Err(format!(
                "server \"{name}\": toolExposure must map tool names to exposures"
            ));
        };
        for (tool, exposure) in map {
            if !is_exposure(exposure) {
                return Err(format!(
                    "server \"{name}\": toolExposure \"{tool}\" must be one of {exposures}"
                ));
            }
        }
    }
    if transport && let Some(auth) = value.get("auth") {
        let valid = auth
            .as_object()
            .and_then(|auth| auth.get("provider"))
            .and_then(Value::as_str)
            .is_some_and(|provider| !provider.is_empty());
        if !valid {
            return Err(format!(
                "server \"{name}\": auth.provider must be a provider name"
            ));
        }
        let url = value.get("url").and_then(Value::as_str).unwrap_or_default();
        let url = url::Url::parse(url).expect("validated above");
        let loopback = is_loopback_host(url.host_str().unwrap_or_default());
        if url.scheme() != "https" && !loopback {
            return Err(format!(
                "server \"{name}\": auth requires an https URL, or http on localhost, 127.0.0.1, or [::1]"
            ));
        }
    }
    if transport {
        let config: McpHttpServerConfig =
            serde_json::from_value(raw).map_err(|error| format!("server \"{name}\": {error}"))?;
        Ok(McpServerConfig::Http(config))
    } else {
        let config: McpStdioServerConfig =
            serde_json::from_value(raw).map_err(|error| format!("server \"{name}\": {error}"))?;
        Ok(McpServerConfig::Stdio(config))
    }
}

/// Strip a UTF-8 BOM before parsing (#11191).
fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{FEFF}').unwrap_or(text)
}

/// `readConfigFile` (config.ts) into one loaded config.
fn read_config_file(path: &Path, scope: McpScope, state: &mut LoadedMcpConfig) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let parsed: Value = match serde_json::from_str(strip_bom(&text)) {
        Ok(parsed) => parsed,
        Err(error) => {
            state.errors.push(format!("{}: {error}", path.display()));
            return;
        }
    };
    let Some(parsed) = parsed.as_object() else {
        state.errors.push(format!(
            "{}: expected an object with an \"mcpServers\" object",
            path.display()
        ));
        return;
    };
    if let Some(servers) = parsed.get("mcpServers")
        && !servers.is_object()
    {
        state.errors.push(format!(
            "{}: expected an object with an \"mcpServers\" object",
            path.display()
        ));
        return;
    }
    match parsed.get("autoEnableCodemode") {
        Some(Value::Bool(value)) => state.auto_enable_codemode = Some(*value),
        Some(_) => state.errors.push(format!(
            "{}: autoEnableCodemode must be a boolean",
            path.display()
        )),
        None => {}
    }
    let Some(servers) = parsed.get("mcpServers").and_then(Value::as_object) else {
        return;
    };
    for (name, raw) in servers {
        // `scope === "project" && isRecord(value) && isOverride(value)`
        // (config.ts): a project entry without `command`, `url`, and
        // `type` changes only the listed keys of the global server with
        // the same name and keeps everything else.
        if scope == McpScope::Project
            && let Some(entry) = raw.as_object()
            && is_override(entry)
        {
            let base = state
                .servers
                .iter()
                .find(|server| server.name == *name)
                .cloned();
            let extra: Vec<&str> = entry
                .keys()
                .filter(|key| !OVERRIDE_KEYS.contains(&key.as_str()))
                .map(String::as_str)
                .collect();
            match base {
                None => state.errors.push(format!(
                    "{}: server \"{name}\" needs \"command\" or \"url\", or a global server to override",
                    path.display()
                )),
                Some(_) if !extra.is_empty() => state.errors.push(format!(
                    "{}: server \"{name}\": an override can only set {}",
                    path.display(),
                    OVERRIDE_KEYS.join(", ")
                )),
                Some(base) => {
                    let mut merged = base.config.to_json();
                    if let Some(merged) = merged.as_object_mut() {
                        for (key, value) in entry {
                            merged.insert(key.clone(), value.clone());
                        }
                    }
                    match validate_mcp_server_config(name, &merged) {
                        Ok(config) => {
                            // `servers.set(name, ...)`: replace in place so
                            // the entry keeps its position (config.ts).
                            let entry = McpServerEntry {
                                config,
                                override_path: Some(path.display().to_string()),
                                ..base
                            };
                            match state.servers.iter().position(|server| server.name == *name) {
                                Some(index) => state.servers[index] = entry,
                                None => state.servers.push(entry),
                            }
                        }
                        Err(error) => {
                            state.errors.push(format!("{}: {error}", path.display()))
                        }
                    }
                }
            }
            continue;
        }
        let config = match validate_mcp_server_config(name, raw) {
            Ok(config) => config,
            Err(error) => {
                state.errors.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        // Names that differ only in `-` and `_` would share a namespace.
        if let Some(clash) = state
            .servers
            .iter()
            .find(|other| other.name != *name && mcp_namespace(&other.name) == mcp_namespace(name))
        {
            state.errors.push(format!(
                "{}: server \"{name}\" conflicts with \"{}\"",
                path.display(),
                clash.name
            ));
            continue;
        }
        if scope == McpScope::Project
            && config.url().is_some()
            && matches!(&config, McpServerConfig::Http(http) if http.auth.is_some())
        {
            state.errors.push(format!(
                "{}: server \"{name}\": auth is only allowed in the global mcp.json",
                path.display()
            ));
            continue;
        }
        // `servers.set(name, ...)`: replace in place so the entry keeps
        // its position (config.ts).
        let next = McpServerEntry {
            name: name.clone(),
            config,
            source: path.display().to_string(),
            scope: Some(scope),
            override_path: None,
        };
        match state.servers.iter().position(|server| server.name == *name) {
            Some(index) => state.servers[index] = next,
            None => state.servers.push(next),
        }
    }
}

/// `loadMcpConfig` (config.ts): global and (when trusted) project MCP
/// configuration. Disabled servers are included with `enabled: false`.
pub fn load_mcp_config(agent_dir: &Path, cwd: &Path, project_trusted: bool) -> LoadedMcpConfig {
    let mut state = LoadedMcpConfig::default();
    read_config_file(&agent_dir.join("mcp.json"), McpScope::Global, &mut state);
    if project_trusted {
        let project_config = cwd.join(CONFIG_DIR_NAME).join("mcp.json");
        read_config_file(&project_config, McpScope::Project, &mut state);
        state.project_config = Some(project_config.display().to_string());
    }
    state
}

/// `McpServerConfigPatch` (config.ts): `/mcp` changes. Defaults
/// (`enabled: true`, `exposure: "codemode"`) remove the key.
#[derive(Debug, Clone, Copy, Default)]
pub struct McpServerConfigPatch {
    pub enabled: Option<bool>,
    pub exposure: Option<McpExposure>,
}

/// `updateMcpServerConfig` (config.ts). With `override_mode`, a
/// missing entry is added as an override; overrides keep default values,
/// since they replace the global server's (config.ts).
pub fn update_mcp_server_config(
    path: &Path,
    name: &str,
    patch: McpServerConfigPatch,
    override_mode: bool,
) -> Result<(), String> {
    edit_mcp_servers(path, |servers| {
        if servers.get(name).is_none() && override_mode {
            servers.insert(name.to_owned(), Value::Object(Map::new()));
        }
        let Some(server) = servers.get_mut(name).and_then(Value::as_object_mut) else {
            return Err(format!(
                "{} does not define MCP server \"{name}\"",
                path.display()
            ));
        };
        let keep_defaults = is_override(server);
        if let Some(enabled) = patch.enabled {
            if enabled && !keep_defaults {
                server.remove("enabled");
            } else {
                server.insert("enabled".to_owned(), Value::Bool(enabled));
            }
        }
        if let Some(exposure) = patch.exposure {
            if exposure == McpExposure::Codemode && !keep_defaults {
                server.remove("exposure");
            } else {
                server.insert(
                    "exposure".to_owned(),
                    Value::String(exposure.as_str().to_owned()),
                );
            }
        }
        Ok(())
    })
}

/// `addMcpServerConfig` (config.ts): true when an entry was replaced.
pub fn add_mcp_server_config(
    path: &Path,
    name: &str,
    config: &McpServerConfig,
) -> Result<bool, String> {
    let mut replaced = false;
    edit_mcp_servers(path, |servers| {
        replaced = servers.contains_key(name);
        servers.insert(name.to_owned(), config.to_json());
        Ok(())
    })?;
    Ok(replaced)
}

/// `removeMcpServerConfig` (config.ts): false when the file does not
/// define it.
pub fn remove_mcp_server_config(path: &Path, name: &str) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    let mut removed = false;
    edit_mcp_servers(path, |servers| {
        removed = servers.remove(name).is_some();
        Ok(())
    })?;
    Ok(removed)
}

/// `editMcpServers` (config.ts): read an `mcp.json` (empty when
/// missing), let `edit` change its `mcpServers`, write it back with its
/// indentation. Other content is kept.
fn edit_mcp_servers(
    path: &Path,
    edit: impl FnOnce(&mut Map<String, Value>) -> Result<(), String>,
) -> Result<(), String> {
    let text = std::fs::read_to_string(path).ok();
    let parsed: Value = match &text {
        Some(text) => serde_json::from_str(strip_bom(text))
            .map_err(|error| format!("{}: {error}", path.display()))?,
        None => Value::Object(Map::new()),
    };
    let mut parsed = match parsed {
        Value::Object(map) => map,
        _ => {
            return Err(format!(
                "{}: expected an object with an \"mcpServers\" object",
                path.display()
            ));
        }
    };
    if let Some(servers) = parsed.get("mcpServers")
        && !servers.is_object()
    {
        return Err(format!(
            "{}: expected an object with an \"mcpServers\" object",
            path.display()
        ));
    }
    let mut servers = parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    edit(&mut servers)?;
    parsed.insert("mcpServers".to_owned(), Value::Object(servers));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", path.display()))?;
    }
    let indent = text
        .as_deref()
        .map(detect_indent)
        .unwrap_or_else(|| "  ".to_owned());
    let mut body = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(indent.as_bytes());
    let mut serializer = serde_json::Serializer::with_formatter(&mut body, formatter);
    serde::Serialize::serialize(&Value::Object(parsed), &mut serializer)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    body.push(b'\n');
    std::fs::write(path, body).map_err(|error| format!("{}: {error}", path.display()))
}

/// First indentation unit in the file (`/^([ \t]+)\S/m`).
fn detect_indent(text: &str) -> String {
    for line in text.lines() {
        let indent: String = line
            .chars()
            .take_while(|character| *character == ' ' || *character == '\t')
            .collect();
        if !indent.is_empty() && line.chars().count() > indent.chars().count() {
            return indent;
        }
    }
    "  ".to_owned()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// v0.1.6 review P3: `Url::host_str()` keeps IPv6 brackets, so the
    /// `[::1]` loopback form must match too.
    #[test]
    fn ipv6_loopback_redirects_and_auth_urls_are_accepted() {
        assert!(is_loopback_redirect_uri("http://[::1]:8080/callback"));
        assert!(is_loopback_redirect_uri("http://localhost:8080/callback"));
        assert!(is_loopback_redirect_uri("http://127.0.0.1:8080/callback"));
        assert!(!is_loopback_redirect_uri(
            "http://[::1]:8080/callback?code=x"
        ));
        let http = validate_mcp_server_config(
            "docs",
            &json!({"url": "http://[::1]:9000/mcp", "auth": {"provider": "radius"}}),
        );
        assert!(http.is_ok(), "{http:?}");
        let metadata = validate_mcp_server_config(
            "docs",
            &json!({
                "url": "https://example.com/mcp",
                "oauth": {"authServerMetadataUrl": "http://[::1]:9000/metadata"},
            }),
        );
        assert!(metadata.is_ok(), "{metadata:?}");
    }

    #[test]
    fn validates_http_and_stdio_shapes() {
        let http = validate_mcp_server_config(
            "docs",
            &json!({"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer x"}}),
        )
        .unwrap();
        assert_eq!(http.exposure(), McpExposure::Codemode);
        assert!(http.enabled());
        assert_eq!(http.timeout_ms(), 60_000);

        let stdio = validate_mcp_server_config(
            "fs",
            &json!({"command": "npx", "args": ["-y", "server"], "env": {"A": "B"}}),
        )
        .unwrap();
        assert!(matches!(stdio, McpServerConfig::Stdio(_)));

        for (name, raw, needle) in [
            ("bad name!", json!({"command": "x"}), "invalid server name"),
            (
                "sse",
                json!({"type": "sse", "url": "https://x"}),
                "legacy SSE",
            ),
            ("t", json!({"command": "x", "args": "nope"}), "args must be"),
            (
                "t",
                json!({"command": "x", "timeout": 0}),
                "timeout must be",
            ),
            ("t", json!({}), "needs either"),
            ("t", json!({"url": "ftp://x"}), "http or https"),
        ] {
            let error = validate_mcp_server_config(name, &raw).unwrap_err();
            assert!(error.contains(needle), "{error}");
        }
    }

    #[test]
    fn exposure_alias_and_tool_overrides() {
        let config = validate_mcp_server_config(
            "s",
            &json!({
                "url": "https://x",
                "exposure": "codemode-deferred",
                "toolExposure": {"write_*": "direct", "read": "hidden"},
            }),
        )
        .unwrap();
        assert_eq!(config.exposure(), McpExposure::Codemode);
        assert_eq!(get_mcp_tool_exposure(&config, "read"), McpExposure::Hidden);
        assert_eq!(
            get_mcp_tool_exposure(&config, "write_file"),
            McpExposure::Direct
        );
        assert_eq!(
            get_mcp_tool_exposure(&config, "other"),
            McpExposure::Codemode
        );
        // An exact name wins over a pattern.
        let config = validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "toolExposure": {"write_*": "direct", "write_x": "hidden"}}),
        )
        .unwrap();
        assert_eq!(
            get_mcp_tool_exposure(&config, "write_x"),
            McpExposure::Hidden
        );
    }

    #[test]
    fn direct_tools_alias_and_env_defaults() {
        let config = validate_mcp_server_config(
            "s",
            &json!({
                "url": "https://x",
                "directTools": "search",
                "headers": {"Authorization": "Bearer ${RPI_TEST_MCP_TOKEN:-fallback}"}
            }),
        )
        .unwrap();
        assert_eq!(config.exposure(), McpExposure::Deferred);
        let config = validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "directTools": ["read", "write"]}),
        )
        .unwrap();
        assert_eq!(get_mcp_tool_exposure(&config, "read"), McpExposure::Direct);
        assert_eq!(
            get_mcp_tool_exposure(&config, "other"),
            McpExposure::Codemode
        );
        assert!(
            validate_mcp_server_config("s", &json!({"url": "https://x", "directTools": "nope"}))
                .is_err()
        );
    }

    #[test]
    fn accepts_protocol_and_streamable_http_types() {
        let stateless = validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "type": "streamable-http", "protocol": "2026-07-28"}),
        )
        .unwrap();
        assert_eq!(
            stateless.protocol(),
            Some(rpi_mcp::McpProtocolMode::Stateless20260728)
        );
        let auto =
            validate_mcp_server_config("s", &json!({"command": "x", "protocol": "auto"})).unwrap();
        assert_eq!(auto.protocol(), Some(rpi_mcp::McpProtocolMode::Auto));
        let unset = validate_mcp_server_config("s", &json!({"command": "x"})).unwrap();
        assert_eq!(unset.protocol(), None);
        let error = validate_mcp_server_config("s", &json!({"command": "x", "protocol": "legacy"}))
            .unwrap_err();
        assert_eq!(
            error,
            "server \"s\": protocol must be \"auto\" or \"2026-07-28\""
        );
    }

    #[test]
    fn published_mcp_schema_agrees_with_the_loader() {
        let schema = crate::core::config_schemas::mcp_schema();
        let validator = jsonschema::Validator::new(&schema).expect("mcp schema");
        let document = |raw: &Value| json!({"mcpServers": {"server": raw}});
        for raw in [
            json!({"command": "npx", "args": ["-y", "server"], "env": {"KEY": "value"}, "cwd": "./tools"}),
            json!({"type": "stdio", "command": "server", "description": "Local tools", "enabled": false, "timeout": 30, "protocol": "auto"}),
        ] {
            validate_mcp_server_config("server", &raw).unwrap();
            assert!(validator.validate(&document(&raw)).is_ok(), "{raw}");
        }
        for raw in [
            json!({"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer x"}}),
            json!({"type": "streamable-http", "url": "https://example.com/mcp", "protocol": "2026-07-28"}),
            json!({"url": "https://example.com/mcp", "oauth": {"clientId": "client", "callbackUrl": "http://127.0.0.1:8080/cb", "callbackPort": 8080, "scope": "read write", "clientName": "app", "clientRegistration": "dcr", "authServerMetadataUrl": "https://example.okta.com/.well-known/openid-configuration"}}),
        ] {
            validate_mcp_server_config("server", &raw).unwrap();
            assert!(validator.validate(&document(&raw)).is_ok(), "{raw}");
        }
        for raw in [
            json!({"command": "server", "timeout": 0}),
            json!({"command": "server", "args": "-y server"}),
            json!({"command": "server", "env": {"KEY": 42}}),
            json!({"command": "server", "protocol": "legacy"}),
            json!({"url": "ftp://example.com/mcp"}),
            json!({"url": "https://example.com/mcp", "oauth": {"callbackPort": 0}}),
            json!({"url": "https://example.com/mcp", "oauth": {"callbackUrl": "http://example.com/cb"}}),
            json!({"url": "https://example.com/mcp", "oauth": {"clientName": "  "}}),
            json!({"url": "https://example.com/mcp", "oauth": {"clientRegistration": "manual"}}),
            json!({"url": "https://example.com/mcp", "oauth": {"authServerMetadataUrl": "http://example.com/metadata"}}),
        ] {
            assert!(validate_mcp_server_config("server", &raw).is_err(), "{raw}");
            assert!(validator.validate(&document(&raw)).is_err(), "{raw}");
        }
        // The closed published schema rejects unknown fields the loader keeps
        // for applications.
        let unknown = json!({"command": "server", "unknownField": true});
        validate_mcp_server_config("server", &unknown).unwrap();
        assert!(validator.validate(&document(&unknown)).is_err());
    }

    #[test]
    fn auth_and_metadata_url_constraints() {
        let error = validate_mcp_server_config(
            "s",
            &json!({"url": "http://example.com/mcp", "auth": {"provider": "radius"}}),
        )
        .unwrap_err();
        assert!(error.contains("auth requires an https URL"), "{error}");
        validate_mcp_server_config(
            "s",
            &json!({"url": "http://127.0.0.1:8080/mcp", "auth": {"provider": "radius"}}),
        )
        .unwrap();
        let error = validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "oauth": {"authServerMetadataUrl": "http://as.example/meta"}}),
        )
        .unwrap_err();
        assert!(error.contains("authServerMetadataUrl"), "{error}");
        validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "oauth": {"authServerMetadataUrl": "http://localhost:1/meta"}}),
        )
        .unwrap();
    }

    /// `oauth.clientRegistration` validation (mcp-servers.ts).
    #[test]
    fn client_registration_validates_cimd_rules() {
        // `dcr` (the default) and `cimd` pass.
        validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "oauth": {"clientRegistration": "dcr"}}),
        )
        .unwrap();
        validate_mcp_server_config(
            "s",
            &json!({"url": "https://x", "oauth": {"clientRegistration": "cimd"}}),
        )
        .unwrap();
        validate_mcp_server_config(
            "s",
            &json!({
                "url": "https://x",
                "oauth": {"clientRegistration": "cimd", "callbackUrl": "http://localhost:8080/callback"}
            }),
        )
        .unwrap();
        validate_mcp_server_config(
            "s",
            &json!({
                "url": "https://x",
                "oauth": {"clientRegistration": "cimd", "callbackUrl": "http://127.0.0.1/callback"}
            }),
        )
        .unwrap();
        for (oauth, needle) in [
            (
                json!({"clientRegistration": "other"}),
                "must be \"auto\", \"dcr\", or \"cimd\"",
            ),
            (
                json!({"clientRegistration": 5}),
                "must be \"auto\", \"dcr\", or \"cimd\"",
            ),
            (
                json!({"clientRegistration": "cimd", "clientId": "id"}),
                "cannot be combined with oauth.clientId or oauth.clientName",
            ),
            (
                json!({"clientRegistration": "cimd", "clientName": "name"}),
                "cannot be combined with oauth.clientId or oauth.clientName",
            ),
            (
                json!({"clientRegistration": "cimd", "callbackUrl": "http://[::1]/callback"}),
                "requires oauth.callbackUrl on localhost or 127.0.0.1 with path /callback",
            ),
            (
                json!({"clientRegistration": "cimd", "callbackUrl": "http://localhost/oauth/callback"}),
                "requires oauth.callbackUrl on localhost or 127.0.0.1 with path /callback",
            ),
        ] {
            let error =
                validate_mcp_server_config("s", &json!({"url": "https://x", "oauth": oauth}))
                    .unwrap_err();
            assert!(error.contains(needle), "{error}");
        }
    }

    #[test]
    fn namespace_replaces_dashes() {
        assert_eq!(mcp_namespace("dev-radius"), "mcp__dev_radius");
        assert_eq!(mcp_namespace("docs"), "mcp__docs");
    }

    #[test]
    fn loads_global_then_project_with_override_and_conflicts() {
        let dir = tempdir();
        let agent = dir.join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("mcp.json"),
            r#"{"mcpServers": {"a": {"command": "x"}, "b-c": {"url": "https://x"}, "auto": {"command": "y", "enabled": false}}, "autoEnableCodemode": false}"#,
        )
        .unwrap();
        let cwd = dir.join("project");
        std::fs::create_dir_all(cwd.join(CONFIG_DIR_NAME)).unwrap();
        std::fs::write(
            cwd.join(CONFIG_DIR_NAME).join("mcp.json"),
            r#"{"mcpServers": {"a": {"url": "https://project.example/mcp"}, "b_c": {"url": "https://clash"}, "auth": {"url": "http://localhost:9/mcp", "auth": {"provider": "p"}}}}"#,
        )
        .unwrap();
        let loaded = load_mcp_config(&agent, &cwd, true);
        assert_eq!(loaded.auto_enable_codemode, Some(false));
        assert!(
            loaded
                .errors
                .iter()
                .any(|error| error.contains("conflicts")),
            "{:?}",
            loaded.errors
        );
        assert!(
            loaded
                .errors
                .iter()
                .any(|error| error.contains("auth is only allowed")),
            "{:?}",
            loaded.errors
        );
        let a = loaded
            .servers
            .iter()
            .find(|server| server.name == "a")
            .unwrap();
        assert_eq!(a.config.url(), Some("https://project.example/mcp"));
        assert_eq!(a.scope, Some(McpScope::Project));
        // The untrusted project is ignored entirely.
        let untrusted = load_mcp_config(&agent, &cwd, false);
        assert_eq!(
            untrusted
                .servers
                .iter()
                .find(|server| server.name == "a")
                .unwrap()
                .config
                .url(),
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #10277 (upstream `mcp-extension.test.ts`): project entries without
    /// `command`/`url` override `enabled`/`exposure`/`toolExposure` of the
    /// global server with the same name.
    #[test]
    fn project_entries_override_global_servers() {
        let dir = tempdir();
        let agent = dir.join("agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("mcp.json"),
            r#"{"mcpServers": {"tools": {"command": "x", "env": {"TOKEN": "secret"}}}}"#,
        )
        .unwrap();
        let cwd = dir.join("project");
        std::fs::create_dir_all(cwd.join(CONFIG_DIR_NAME)).unwrap();
        let project = cwd.join(CONFIG_DIR_NAME).join("mcp.json");
        // An override cannot change the command, which would run with the
        // global env.
        std::fs::write(
            &project,
            r#"{"mcpServers": {"tools": {"enabled": false, "args": ["y"]}, "missing": {"enabled": false}}}"#,
        )
        .unwrap();
        let loaded = load_mcp_config(&agent, &cwd, true);
        assert_eq!(
            loaded.project_config.as_deref(),
            Some(project.display().to_string().as_str())
        );
        assert_eq!(loaded.servers.len(), 1, "{:?}", loaded.servers);
        let tools = &loaded.servers[0];
        assert_eq!(tools.name, "tools");
        assert_eq!(tools.override_path, None);
        assert!(tools.config.enabled(), "{tools:?}");
        assert!(
            loaded.errors.iter().any(|error| error.contains(
                "server \"tools\": an override can only set enabled, exposure, toolExposure"
            )),
            "{:?}",
            loaded.errors
        );
        assert!(
            loaded.errors.iter().any(|error| error.contains(
                "server \"missing\" needs \"command\" or \"url\", or a global server to override"
            )),
            "{:?}",
            loaded.errors
        );

        std::fs::write(&project, r#"{"mcpServers": {"tools": {"enabled": false}}}"#).unwrap();
        let loaded = load_mcp_config(&agent, &cwd, true);
        let tools = &loaded.servers[0];
        assert_eq!(
            tools.override_path.as_deref(),
            Some(project.display().to_string().as_str())
        );
        assert!(!tools.config.enabled());
        let McpServerConfig::Stdio(stdio) = &tools.config else {
            panic!("stdio config expected: {tools:?}");
        };
        assert_eq!(
            stdio
                .env
                .as_ref()
                .and_then(|env| env.get("TOKEN"))
                .and_then(Value::as_str),
            Some("secret")
        );

        // Overrides keep `enabled: true`, since it replaces the global value.
        update_mcp_server_config(
            &project,
            "tools",
            McpServerConfigPatch {
                enabled: Some(true),
                exposure: None,
            },
            false,
        )
        .unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&project).unwrap()).unwrap();
        assert_eq!(raw["mcpServers"]["tools"], json!({"enabled": true}));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `updateMcpServerConfig({ override: true })`: a missing entry is
    /// added as an override and default values stay as keys.
    #[test]
    fn override_write_adds_missing_entries_and_keeps_defaults() {
        let dir = tempdir();
        let path = dir.join("mcp.json");
        update_mcp_server_config(
            &path,
            "tools",
            McpServerConfigPatch {
                enabled: Some(true),
                exposure: Some(McpExposure::Codemode),
            },
            true,
        )
        .unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            raw["mcpServers"]["tools"],
            json!({"enabled": true, "exposure": "codemode"})
        );
        // Without override mode a missing entry is an error.
        let error = update_mcp_server_config(
            &path,
            "other",
            McpServerConfigPatch {
                enabled: Some(false),
                exposure: None,
            },
            false,
        )
        .unwrap_err();
        assert!(error.contains("does not define MCP server"), "{error}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edits_preserve_other_content_and_indent() {
        let dir = tempdir();
        let path = dir.join("mcp.json");
        std::fs::write(&path, "{\n    \"other\": 1,\n    \"mcpServers\": {\n        \"s\": {\n            \"command\": \"x\"\n        }\n    }\n}\n").unwrap();
        update_mcp_server_config(
            &path,
            "s",
            McpServerConfigPatch {
                enabled: Some(false),
                exposure: Some(McpExposure::Deferred),
            },
            false,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"other\": 1"));
        assert!(text.contains("\"enabled\": false"));
        assert!(text.contains("\"exposure\": \"deferred\""));
        assert!(text.contains("\n    \"other\""), "indent preserved: {text}");
        assert!(remove_mcp_server_config(&path, "s").unwrap());
        assert!(!remove_mcp_server_config(&path, "s").unwrap());
        let added = add_mcp_server_config(
            &path,
            "new",
            &validate_mcp_server_config("new", &json!({"command": "x"})).unwrap(),
        )
        .unwrap();
        assert!(!added);
        std::fs::remove_dir_all(&dir).ok();
    }

    // Regression: #11191. A BOM at the start of either file must not skip
    // its servers, and editing it must keep working.
    #[test]
    fn reads_and_edits_mcp_json_files_with_a_utf8_bom() {
        let dir = tempdir();
        let agent = dir.join("agent");
        let cwd = dir.join("project");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let global = agent.join("mcp.json");
        let project = cwd.join(".rpi").join("mcp.json");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(
            &global,
            "\u{FEFF}{\"mcpServers\":{\"demo\":{\"command\":\"echo\",\"enabled\":false}}}\n",
        )
        .unwrap();
        std::fs::write(
            &project,
            "\u{FEFF}{\"mcpServers\":{\"local\":{\"command\":\"local-cmd\"}}}\n",
        )
        .unwrap();

        let loaded = load_mcp_config(&agent, &cwd, true);
        assert!(loaded.errors.is_empty(), "{:?}", loaded.errors);
        let servers: Vec<(&str, McpScope)> = loaded
            .servers
            .iter()
            .map(|server| {
                (
                    server.name.as_str(),
                    server.scope.unwrap_or(McpScope::Global),
                )
            })
            .collect();
        assert_eq!(
            servers,
            vec![("demo", McpScope::Global), ("local", McpScope::Project)]
        );

        assert!(
            !add_mcp_server_config(
                &global,
                "other",
                &validate_mcp_server_config("other", &json!({"command": "other-cmd"})).unwrap(),
            )
            .unwrap()
        );
        let raw: Value =
            serde_json::from_str(strip_bom(&std::fs::read_to_string(&global).unwrap())).unwrap();
        assert_eq!(
            raw["mcpServers"],
            json!({
                "demo": {"command": "echo", "enabled": false},
                "other": {"command": "other-cmd"},
            })
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn tempdir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rpi-mcp-config-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
