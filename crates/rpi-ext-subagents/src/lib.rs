//! rpi-subagents: delegation extension (L0 native plugin, TE04 P0 core).
//!
//! Port of pi-subagents v0.76.1 (7d072b91d, TE48/V17-00 rebase under ADR-0036;
//! previously v0.74.0/b6bda32f at v0.1.6 (TE45/M0.75, ADR-0034),
//! v0.70.0/b72714de at v0.1.5 and v0.66.0/0fc0eebb at v0.1.4,
//! originally ported from v0.48.0/56f97234 — see per-file provenance
//! headers) — registers the `subagent` tool
//! (structured single delegation + management actions) and the `/run`,
//! `/subagents`, `/subagents-doctor` commands; spawns child `rpi --mode json
//! -p` sessions with per-agent prompts, tool allowlists and depth limits.
//! See docs: `rpi-docs/extensions/pi-subagents/` (requirements/design),
//! ADR-0016 (structured entry), ADR-0017 (missing-tool policy).
//!
//! Two runtime modes, split on `RPI_SUBAGENT_CHILD` (mirrors upstream
//! `extension/index.ts:345-347` + `fanout-child.ts:147-189`):
//! - parent (default): full tool/command surface;
//! - child: no tool registration unless `RPI_SUBAGENT_FANOUT_CHILD=1`
//!   (child-safe tool), plus the required-tools diagnostic on session_start.

#![allow(non_camel_case_types)]

mod actions;
mod agents;
mod artifacts;
mod commands;
mod compaction_wake;
mod config;
mod description;
mod diagnostic;
mod disabled_features;
mod error;
/// TE11 FR-C fleet strip (`pub` for the e2e linger test seam).
pub mod fleet;
mod launch;
mod messages;
mod missions;
mod notice_marker;
mod p1;
mod paths;
mod prompts;
/// V19-03 S11: trusted recovery records + runner launchers.
pub mod recovery;
mod render;
mod runner;
mod runtime;
mod scalars;
mod session_fork;
mod session_switch;
mod settings_lease;
mod structured_output;
mod tool;
mod tool_activation;

use std::path::PathBuf;

use abi_stable::prefix_type::PrefixTypeTrait;
use abi_stable::std_types::RVec;
use rpi_ext_host::native::{PluginCookie, RpiHostCalls, RpiNativeModule, RpiNativeModule_Ref};
use serde_json::{Value, json};

pub use runtime::PluginRuntime;

use crate::runner::foreground::StreamFrameSink;

/// Host-call handle + plugin-owned runtime, established by
/// `rpi_extension_init`. The cookie is stored as `usize` to keep the state
/// `Send + Sync`.
struct PluginState {
    calls: RpiHostCalls,
    cookie: usize,
    runtime: PluginRuntime,
    mode: PluginMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginMode {
    Parent,
    ChildPlain,
    ChildFanout,
}

/// Active plugin state — LAST-WINS (M4, TE-D16 follow-up). A session
/// switch (`/new`, `/resume`, `/fork`, `/clone`, `/import`) makes the host
/// build a fresh `NativeExtensionHost` and re-run `rpi_extension_init` on
/// this same cdylib (statics are process-global). The plugin must follow
/// the NEWEST host channel: its `SessionContextActions` are bound to the
/// live session, so `ctx.sessionFile` answers authoritatively; the first
/// host's weak session refs are dead and would answer empty shapes. The
/// pre-M4 `OnceLock` pinning silently kept the first channel forever,
/// degrading every post-switch lookup to the directory heuristic.
static STATE: std::sync::Mutex<Option<std::sync::Arc<PluginState>>> = std::sync::Mutex::new(None);

/// States replaced by a newer host. Retired, NOT dropped: the old plugin
/// runtime may still stream background child processes started under the
/// previous session (background runs outlive session switches by design),
/// so tearing the runtime down on re-init would orphan them. The first
/// host stays alive through the loader's Arc cycle; host calls through the
/// old channel are harmless no-ops.
static RETIRED_STATES: std::sync::Mutex<Vec<std::sync::Arc<PluginState>>> =
    std::sync::Mutex::new(Vec::new());

fn lock_state() -> std::sync::MutexGuard<'static, Option<std::sync::Arc<PluginState>>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The state the dispatcher should use (newest host). `None` only before
/// the first successful `rpi_extension_init`.
fn current_state() -> Option<std::sync::Arc<PluginState>> {
    lock_state().clone()
}

/// Fire-and-forget on the installed plugin's runtime (V110-04 R110-S23: the
/// non-blocking status.json catch-up). No-op without an installed state
/// (pure unit tests drive the retry loop directly).
pub(crate) fn spawn_on_plugin_runtime<F>(future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if let Some(state) = current_state() {
        state.runtime.spawn(future);
    }
}

/// Install a freshly built state, last-wins (M4). The replaced state — if
/// any — moves to [`RETIRED_STATES`] to keep its runtime alive.
fn adopt_state(state: PluginState) {
    let previous = lock_state().replace(std::sync::Arc::new(state));
    if let Some(previous) = previous {
        RETIRED_STATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(previous);
    }
}

/// Clonable host-call channel for background tasks (FR-P1-04): the runner
/// task outlives the dispatch call that started it and needs `sendMessage` /
/// `events.emit` from the plugin runtime.
#[derive(Clone, Copy)]
pub struct AsyncHostCalls {
    pub call: extern "C" fn(
        rpi_ext_host::native::PluginCookie,
        abi_stable::std_types::RVec<u8>,
    ) -> abi_stable::std_types::RVec<u8>,
    pub cookie: usize,
}

/// Fire one host call from a background context; returns the raw envelope.
pub fn host_call_static(channel: &AsyncHostCalls, method: &str, args: Value) -> Value {
    let request = serde_json::to_vec(&json!({
        "call": method,
        "args": args,
        "seq": 0,
    }))
    .unwrap_or_default();
    let response = (channel.call)(
        channel.cookie as rpi_ext_host::native::PluginCookie,
        RVec::from(request),
    );
    serde_json::from_slice(&response[..]).unwrap_or(Value::Null)
}

/// Authoritative parent session identity (V13-02, ADR-0022 `ctx.sessionFile`).
/// `id` is always present; `file` is `None` only for a not-yet-persisted
/// in-memory session — fork refuses to branch from those (FR-A R2, upstream
/// fork-context.ts:160 «Forked subagent context requires a persisted parent
/// session»).
#[derive(Debug, Clone)]
pub struct ParentSession {
    pub file: Option<PathBuf>,
    pub id: String,
}

/// mtime floor grace for the parent-session fallback heuristic (V13-02
/// FR-B R3): the host may create the session file shortly before the plugin
/// loads, so the floor is process-start (approx) minus this grace. Same
/// value as statusline `LATCH_MTIME_GRACE` (state.rs:263).
const LATCH_FALLBACK_MTIME_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Approximate plugin-process start in wall-clock terms (captured on first
/// use ~= load time); base for the fallback mtime floor. The fallback only
/// ever runs when the authoritative `ctx.sessionFile` is unavailable.
fn process_start_wall_clock() -> std::time::SystemTime {
    static START: std::sync::OnceLock<std::time::SystemTime> = std::sync::OnceLock::new();
    *START.get_or_init(std::time::SystemTime::now)
}

/// V19-03 S13: synchronous seam that offers a synthetic tool call to the
/// session's `tool_call` handler chain (host call `approveToolCall`). The
/// returned JSON is `{block, reason?, input?}`.
pub type ApprovalSeam = std::sync::Arc<dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync>;

/// Host bridge the tool layer uses (cwd, parent model, parent session,
/// and — from TE05 — the scoped model registry for fuzzy resolution).
pub trait HostContext {
    fn cwd(&self) -> PathBuf;
    fn parent_model(&self) -> Option<String>;
    /// Authoritative parent session identity (V13-02): prefers `ctx.sessionFile`,
    /// directory-heuristic fallback when the host call is unavailable.
    fn parent_session(&self, settings: &config::SettingsPair) -> Option<ParentSession>;
    /// `ctx.hasUI`: authority-gated actions (grant-spawn-budget) are limited
    /// to the root interactive parent session (upstream
    /// subagent-executor.ts:5241-5260). Defaults to `false` — test fakes
    /// must opt in explicitly.
    fn has_ui(&self) -> bool {
        false
    }
    /// `ctx.isProjectTrusted` (#2570): the parent session's project-trust
    /// decision, passed to children so they do not load an untrusted
    /// project's resources. `None` means the host cannot answer (default
    /// trusted, matching a session without a trust decision).
    fn project_trusted(&self) -> Option<bool> {
        None
    }
    /// `ctx.scopedModels` projection: `(provider, id)` pairs for
    /// `launch::model` fuzzy resolution (FR-P1-05). Returns an empty list
    /// when the host reports none — resolution then falls back to verbatim.
    fn scoped_models(&self) -> Vec<launch::model::AvailableModel> {
        Vec::new()
    }

    /// V19-03 S13: approval seam for workflow child launches; `None` in
    /// contexts without a live host session (test fakes) skips the logical
    /// `subagent_launch` call.
    fn approval_seam(&self) -> Option<ApprovalSeam> {
        None
    }

    /// Host tool names from `getAllTools` (R7.1.4.3 / #2034, TE18 FR-C):
    /// `Ok(list)` is the authoritative host set (possibly empty), `Err`
    /// means the host call failed. Defaults to `Err` — a context that
    /// cannot answer keeps the pre-spawn gate fail-closed for allowlisted
    /// agents, exactly like an errored `getAllTools`.
    fn host_tool_names(&self) -> Result<Vec<String>, String> {
        Err("host tool face unavailable".to_string())
    }

    /// Async notification channel for background runs (FR-P1-04); `None` in
    /// test fakes disables host notification (result files still land).
    fn async_calls(&self) -> Option<AsyncHostCalls> {
        None
    }

    /// Streaming seam for a foreground dispatch (TE09 FR-A): the
    /// `toolUpdate` sender addressed to `tool_call_id` (ADR-0015), or `None`
    /// when the caller has no host channel (test fakes stay non-streaming).
    fn tool_update_sink(&self, tool_call_id: &str) -> Option<StreamFrameSink> {
        let _ = tool_call_id;
        None
    }

    /// Abort probe for an in-flight dispatch (extension-ABI abort-channel
    /// gap): polls the host's `ctx.aborted` for `tool_call_id`. `None` when
    /// the caller has no host channel — waits/foreground runs then simply
    /// run to completion (test fakes, detached contexts).
    fn abort_probe(&self, tool_call_id: &str) -> Option<crate::runner::foreground::AbortProbe> {
        let _ = tool_call_id;
        None
    }
}

/// Per-dispatch `toolUpdate` sender (ADR-0015, `tools` capability) — the
/// subagents counterpart of the smart-fetch UpdateSink: one partial
/// AgentToolResult frame; response errors are swallowed (the host drops
/// unknown/stale ids by design, settle semantics).
struct ToolUpdateSink {
    calls: AsyncHostCalls,
    tool_call_id: String,
}

impl ToolUpdateSink {
    fn push(&self, content_text: &str, details: &Value) {
        // Response errors are swallowed: the host drops unknown/stale ids by
        // design (ADR-0015 settle semantics), so a late frame is not this
        // plugin's failure to report.
        let _ = host_call_static(
            &self.calls,
            "toolUpdate",
            json!({
                "toolCallId": self.tool_call_id,
                "update": {
                    "content": [{ "type": "text", "text": content_text }],
                    "details": details,
                }
            }),
        );
    }
}

struct HostCallsContext<'a> {
    calls: &'a RpiHostCalls,
    cookie: usize,
}

impl HostCallsContext<'_> {
    /// Directory-heuristic fallback (upstream `findLatestSessionFile`,
    /// utils.ts:268-282) — used only when `ctx.sessionFile` is unavailable:
    /// newest shape-valid `.jsonl` at `resolve_parent_session_dir`, floored
    /// at process-start − 2s (same `LATCH_MTIME_GRACE` value as statusline
    /// state.rs:263; the plugin loads after the host starts the session) and
    /// filtered to the `<ISO ts>_<uuidv7>` stem shape (excludes `fork*`
    /// artifacts — FR-B).
    fn parent_session_fallback(&self, settings: &config::SettingsPair) -> Option<ParentSession> {
        let cwd = self.cwd();
        let dir = paths::resolve_parent_session_dir(&cwd, settings.session_dir.as_deref());
        let since = process_start_wall_clock()
            .checked_sub(LATCH_FALLBACK_MTIME_GRACE)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let file = paths::find_latest_session_file(&dir, since)?;
        let id = paths::session_id_from_path(&file).unwrap_or_default();
        Some(ParentSession {
            file: Some(file),
            id,
        })
    }
}

impl HostContext for HostCallsContext<'_> {
    fn approval_seam(&self) -> Option<ApprovalSeam> {
        let calls = RpiHostCalls {
            call: self.calls.call,
        };
        let cookie = self.cookie;
        Some(std::sync::Arc::new(move |name: &str, input: Value| {
            let response = host_call(
                &calls,
                cookie,
                "approveToolCall",
                json!({ "name": name, "input": input }),
            );
            if let Some(error) = response.get("error") {
                // An older host that does not know the additive
                // `approveToolCall` method degrades to "no approval seam"
                // (same policy as `ctx.isProjectTrusted`) instead of
                // refusing every tasks/steps launch with "unknown method".
                if error.get("kind").and_then(Value::as_str) == Some("unknownMethod") {
                    tracing::warn!(
                        "approveToolCall is unavailable on this host; workflow child approval is skipped"
                    );
                    return Ok(Value::Null);
                }
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string());
                return Err(message);
            }
            Ok(response.get("ok").cloned().unwrap_or(Value::Null))
        }))
    }

    fn cwd(&self) -> PathBuf {
        if let Some(cwd) = host_call_ok(self.calls, self.cookie, "ctx.cwd", json!({}))
            && let Some(cwd) = cwd.as_str()
            && !cwd.is_empty()
        {
            return PathBuf::from(cwd);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    fn parent_model(&self) -> Option<String> {
        let model = host_call_ok(self.calls, self.cookie, "ctx.model", json!({}))?;
        let provider = model.get("provider").and_then(Value::as_str)?;
        let id = model.get("id").and_then(Value::as_str)?;
        Some(format!("{provider}/{id}"))
    }

    fn has_ui(&self) -> bool {
        host_call_ok(self.calls, self.cookie, "ctx.hasUI", json!({}))
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    fn project_trusted(&self) -> Option<bool> {
        // Runtime twin of the init-time decision (`run_init` above): an old
        // host without `ctx.isProjectTrusted` keeps the trusted default, but
        // every other error or malformed answer fails closed. A `None` from
        // `host_call_ok` would make every `!= Some(false)` caller fail open.
        let response = host_call(self.calls, self.cookie, "ctx.isProjectTrusted", json!({}));
        if let Some(error) = response.get("error") {
            let kind = error.get("kind").and_then(Value::as_str);
            if kind == Some("unknownMethod") {
                return None;
            }
            tracing::warn!(
                kind = kind.unwrap_or("unknown"),
                "ctx.isProjectTrusted failed; treating the project as untrusted"
            );
            return Some(false);
        }
        match response.get("ok") {
            Some(Value::Bool(value)) => Some(*value),
            _ => {
                tracing::warn!(
                    "ctx.isProjectTrusted returned a malformed answer; treating the project as untrusted"
                );
                Some(false)
            }
        }
    }

    /// Authoritative parent session identity (V13-02, closes TE-D16):
    /// prefers `ctx.sessionFile` (`{path, id}`, ADR-0022) — upstream
    /// `ctx.sessionManager.getSessionFile()` (subagent-executor.ts:491,
    /// fork-context.ts:157); the directory heuristic (`findLatestSessionFile`,
    /// utils.ts:268-282) is only the fallback when the host call is
    /// unavailable. No sticky latch (unlike statusline refresh.rs): every
    /// launch re-reads the authoritative value so a session switch is
    /// followed — a latch would pin the old session after /resume.
    fn parent_session(&self, settings: &config::SettingsPair) -> Option<ParentSession> {
        const CTX_SESSION_FILE: &str = "ctx.sessionFile";
        match host_call_ok(self.calls, self.cookie, CTX_SESSION_FILE, json!({})) {
            Some(value) => {
                let id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                match id {
                    Some(id) => {
                        // path == null ⇒ in-memory session not yet on disk;
                        // `file: None` triggers the fork fail-fast (FR-A R2).
                        let file = value
                            .get("path")
                            .and_then(Value::as_str)
                            .filter(|path| !path.is_empty())
                            .map(PathBuf::from);
                        Some(ParentSession {
                            file,
                            id: id.to_owned(),
                        })
                    }
                    None => {
                        tracing::warn!(
                            "{CTX_SESSION_FILE} returned no session id; falling back to directory heuristic"
                        );
                        self.parent_session_fallback(settings)
                    }
                }
            }
            None => {
                tracing::warn!(
                    "{CTX_SESSION_FILE} unavailable; falling back to directory heuristic"
                );
                self.parent_session_fallback(settings)
            }
        }
    }

    fn async_calls(&self) -> Option<AsyncHostCalls> {
        Some(AsyncHostCalls {
            call: self.calls.call,
            cookie: self.cookie,
        })
    }

    fn tool_update_sink(&self, tool_call_id: &str) -> Option<StreamFrameSink> {
        let sink = ToolUpdateSink {
            calls: self.async_calls()?,
            tool_call_id: tool_call_id.to_string(),
        };
        Some(std::sync::Arc::new(move |text: &str, details: &Value| {
            sink.push(text, details)
        }))
    }

    fn abort_probe(&self, tool_call_id: &str) -> Option<crate::runner::foreground::AbortProbe> {
        let calls = self.async_calls()?;
        let tool_call_id = tool_call_id.to_string();
        Some(std::sync::Arc::new(move || {
            host_call_static(&calls, "ctx.aborted", json!({ "toolCallId": tool_call_id }))
                .get("ok")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        }))
    }

    fn scoped_models(&self) -> Vec<launch::model::AvailableModel> {
        let Some(scoped) = host_call_ok(self.calls, self.cookie, "ctx.scopedModels", json!({}))
        else {
            return Vec::new();
        };
        let Some(items) = scoped.as_array() else {
            return Vec::new();
        };
        let mut models = Vec::new();
        for item in items {
            let model = item.get("model");
            let (Some(provider), Some(id)) = (
                model
                    .and_then(|m| m.get("provider"))
                    .and_then(Value::as_str),
                model.and_then(|m| m.get("id")).and_then(Value::as_str),
            ) else {
                continue;
            };
            models.push(launch::model::AvailableModel {
                full_id: format!("{provider}/{id}"),
                provider: provider.to_string(),
                id: id.to_string(),
            });
        }
        models
    }

    /// `getAllTools` projection (R7.1.4.3 / #2034): the host's registered
    /// tool names. A host error or malformed payload is `Err` so the
    /// pre-spawn gate fails closed (rpi deliberately diverges from
    /// upstream's `getHostBuiltinToolNames` fail-open `undefined`).
    fn host_tool_names(&self) -> Result<Vec<String>, String> {
        let tools = host_call_ok(self.calls, self.cookie, "getAllTools", json!({}))
            .ok_or_else(|| "getAllTools host call failed".to_string())?;
        let entries = tools
            .as_array()
            .ok_or_else(|| "getAllTools returned a non-array payload".to_string())?;
        let mut names = Vec::with_capacity(entries.len());
        for entry in entries {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "getAllTools entry missing name".to_string())?;
            names.push(name.to_string());
        }
        Ok(names)
    }
}

/// Shared host-call helper (request envelope per rpi-test-native-plugin).
fn host_call(calls: &RpiHostCalls, cookie: usize, method: &str, args: Value) -> Value {
    let request = serde_json::to_vec(&json!({
        "call": method,
        "args": args,
        "seq": 0,
    }))
    .unwrap_or_default();
    let response = (calls.call)(cookie as PluginCookie, RVec::from(request));
    serde_json::from_slice(&response[..]).unwrap_or(Value::Null)
}

fn host_call_ok(calls: &RpiHostCalls, cookie: usize, method: &str, args: Value) -> Option<Value> {
    let response = host_call(calls, cookie, method, args);
    if response.get("error").is_some() {
        return None;
    }
    let ok = response.get("ok").cloned().unwrap_or(Value::Null);
    if ok.is_null() { None } else { Some(ok) }
}

fn pack(value: &Value) -> RVec<u8> {
    RVec::from(serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec()))
}

/// Command registrations gated by `enableSlashCommands` (#2977/#2989).
/// Extracted so the gate is testable without driving a full init.
fn slash_command_definitions(config: &config::ExtensionConfig) -> Vec<(String, String)> {
    if !config.slash_commands_enabled() {
        return Vec::new();
    }
    let mut definitions = Vec::new();
    for (name, body) in prompts::BUNDLED_PROMPTS {
        let spec = prompts::parse_template(body);
        let description = format!(
            "Prompt shortcut: {}",
            spec.description.as_deref().unwrap_or(name)
        );
        definitions.push((name.to_string(), description));
    }
    definitions.push((
        "prompt-workflow".to_string(),
        "Run a subagent prompt template (/prompt-workflow <name> [args] [--fork|--fresh|--bg|--subagent <agent>])".to_string(),
    ));
    definitions.extend(commands::command_definitions());
    definitions
}

fn plugin_mode() -> PluginMode {
    let child = std::env::var(launch::args::SUBAGENT_CHILD_ENV)
        .ok()
        .as_deref()
        == Some("1");
    if !child {
        return PluginMode::Parent;
    }
    let fanout = std::env::var(launch::args::SUBAGENT_FANOUT_CHILD_ENV)
        .ok()
        .as_deref()
        == Some("1");
    if fanout {
        PluginMode::ChildFanout
    } else {
        PluginMode::ChildPlain
    }
}

/// Child-safe tool description (fanout-child.ts:178-182, P0 action set).
fn child_safe_tool_description() -> String {
    [
        "Delegate to subagents from child-safe fanout mode.",
        "Allowed management/control actions: list, get, status, doctor.",
        "Mutating management actions (create, update, delete, eject, disable, enable, reset, grant-spawn-budget) are blocked in this mode.",
    ]
    .join("\n")
}

/// Required-tools diagnostic in the child (subagent-prompt-runtime.ts:100-107
/// `refreshChildToolDiagnostic`): compare `getAllTools` names against
/// `RPI_SUBAGENT_REQUIRED_TOOLS`, write the ADR-0017 diagnostic.
fn refresh_child_tool_diagnostic(calls: &RpiHostCalls, cookie: usize) {
    let Ok(path_raw) = std::env::var(launch::args::CHILD_TOOL_DIAGNOSTIC_PATH_ENV) else {
        return;
    };
    let path_raw = path_raw.trim().to_string();
    if path_raw.is_empty() {
        return;
    }
    let Ok(required_raw) = std::env::var(launch::args::REQUIRED_CHILD_TOOLS_ENV) else {
        return;
    };
    let Ok(required_value) = serde_json::from_str::<Value>(&required_raw) else {
        return;
    };
    let Some(required_list) = required_value.as_array() else {
        return;
    };
    let required: Vec<String> = required_list
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    if required.is_empty() {
        return;
    }
    let available: Vec<String> = host_call_ok(calls, cookie, "getAllTools", json!({}))
        .and_then(|value| value.as_array().cloned())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|entry| entry.get("name").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if let Some(diagnostic) = diagnostic::write_child_tool_diagnostic(
        &std::path::PathBuf::from(&path_raw),
        &required,
        &available,
        std::env::var(launch::args::SUBAGENT_CHILD_AGENT_ENV)
            .ok()
            .as_deref(),
    ) {
        tracing::warn!(
            missing = ?diagnostic.missing,
            "child subagent missing required tools (ADR-0017)"
        );
    }
}

fn install(calls: RpiHostCalls, cookie: PluginCookie) -> Value {
    let cookie = cookie as usize;
    let mode = plugin_mode();
    let Some(plugin_runtime) = PluginRuntime::new() else {
        return json!({"error": {"kind": "init", "message": "failed to start plugin tokio runtime"}});
    };
    let register = |method: &str, args: Value| -> Result<(), Value> {
        let response = host_call(&calls, cookie, method, args);
        if response.get("error").is_some() {
            return Err(response);
        }
        Ok(())
    };

    match mode {
        PluginMode::ChildPlain | PluginMode::ChildFanout => {
            // Child sessions get no parent surface. The required-tools
            // diagnostic runs at session_start (ADR-0017).
            if let Err(error) = register("on", json!({ "event": "session_start" })) {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // #2302 tool budget: enforce in the child when the parent
            // carried a resolved budget (the handler counts every tool call,
            // nudges at the soft cap, and blocks past the hard cap for tools
            // in the block list).
            if crate::p1::tool_budget::budget_from_env().is_some()
                && let Err(error) = register("on", json!({ "event": "tool_call" }))
            {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // S17: the parent set an outputSchema — register the child tool
            // whose permissive parameters preserve the raw JSON value.
            if let Ok(raw) = std::env::var("RPI_SUBAGENT_STRUCTURED_OUTPUT_SCHEMA") {
                match serde_json::from_str::<Value>(&raw) {
                    Ok(schema) => {
                        if let Err(error) = crate::structured_output::validate_schema_shape(&schema)
                        {
                            tracing::warn!(error = %error, "invalid structured output schema");
                        } else if let Err(error) = register(
                            "registerTool",
                            json!({
                                "name": "structured_output",
                                "label": "Structured output",
                                "description": "Submit the final result as raw JSON; it is validated against the requested schema before any coercion.",
                                "parameters": crate::structured_output::tool_parameters(&schema),
                            }),
                        ) {
                            tracing::warn!(
                                error = %error.to_string(),
                                "structured_output registration denied; child continues without it"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::warn!(error = %error, "invalid RPI_SUBAGENT_STRUCTURED_OUTPUT_SCHEMA");
                    }
                }
            }
            // #2333/#2426 reviewer diff tool: register whenever the parent
            // requested it (gated by the agent's tools naming it) — a child
            // without a Git baseline registers in unavailable mode instead of
            // failing the review (diff-tool.ts @ b6bda32f).
            let diff_tool_state = crate::p1::diff_tool::baseline_state();
            if !matches!(
                diff_tool_state,
                crate::p1::diff_tool::DiffBaselineState::None
            ) && let Err(error) = register(
                "registerTool",
                json!({
                    "name": crate::p1::diff_tool::WATCHDOG_DIFF_TOOL_NAME,
                    "label": "Watchdog diff",
                    "description": if matches!(
                        diff_tool_state,
                        crate::p1::diff_tool::DiffBaselineState::Unavailable
                    ) {
                        crate::p1::diff_tool::unavailable_tool_description()
                    } else {
                        crate::p1::diff_tool::tool_description()
                    },
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "Restrict the diff to one file or directory, relative to the repo root." },
                            "stat": { "type": "boolean", "description": "Return per-file change counts instead of the full diff." }
                        },
                        "additionalProperties": false
                    }
                }),
            ) {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // #1615: the parent named this child at launch — surface it
            // through `setSessionName` so the child's session file is
            // identifiable in `--resume` and host session browsers (the
            // child keeps the name verbatim; intercom routing targets live
            // in env, not the session name, in rpi's model).
            if let Ok(name) = std::env::var(launch::args::SUBAGENT_SESSION_NAME_ENV) {
                let name = name.trim().to_string();
                if !name.is_empty()
                    && let Err(error) = register("setSessionName", json!({ "name": name }))
                {
                    tracing::warn!(
                        error = %error.to_string(),
                        "setSessionName rejected; child session keeps its default name"
                    );
                }
            }
            // Supervisor client (FR-P1-10): children with a channel dir get
            // contact_supervisor (native-supervisor-channel.ts L298).
            // Registration is best-effort: a bare-file `--extension` injection
            // carries no manifest → capabilities=[] → registerTool is denied;
            // the child must survive that (packaged installs with the
            // manifest register normally).
            if crate::p1::supervisor::ChildSupervisorContext::from_env().is_some()
                && let Err(error) = register(
                    "registerTool",
                    json!({
                        "name": "contact_supervisor",
                        "label": "Contact supervisor",
                        "description": "Contact the parent orchestrator session: need_decision (blocking clarification), interview_request (structured input), or progress_update (non-blocking note).",
                        "parameters": crate::p1::supervisor::ChildSupervisorContext::tool_schema(),
                    }),
                )
            {
                tracing::warn!(
                    error = %error.to_string(),
                    "contact_supervisor registration denied (bare-file extension load carries no capabilities); child continues without it"
                );
            }
            // #2087/#2272 (v0.70): a fanout child that itself coordinates
            // descendants must be able to answer their supervisor asks and
            // wait on its own async runs — register the parent-side
            // supervisor tool and the wait tool in ChildFanout mode too
            // (both operate session-scoped: replies resolve only requests
            // stamped with this session as orchestrator, and the wait polls
            // this process's own run registry).
            if std::env::var(launch::args::SUBAGENT_FANOUT_CHILD_ENV)
                .ok()
                .as_deref()
                == Some("1")
            {
                if let Err(error) = register(
                    "registerTool",
                    json!({
                        "name": "subagent_supervisor",
                        "label": "Subagent supervisor",
                        "description": "Handle child supervisor requests: {action: \"pending\"} lists requests from this session's children; {action: \"reply\", replyTo, message} answers one.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": ["pending", "reply"] },
                                "replyTo": { "type": "string", "description": "Request id being answered (reply)." },
                                "message": { "type": "string", "description": "The reply text." }
                            },
                            "required": ["action"]
                        }
                    }),
                ) {
                    tracing::warn!(
                        error = %error.to_string(),
                        "subagent_supervisor registration denied for nested coordinator"
                    );
                }
                let child_wait_config = config::load_config();
                config::remember_wait_tool_name(&child_wait_config.wait_tool_name());
                if child_wait_config.wait_tool_enabled()
                    && let Err(error) = register(
                        "registerTool",
                        json!({
                            "name": child_wait_config.wait_tool_name(),
                            "label": "Subagent wait",
                            "description": "Wait for background subagent runs to reach a terminal state (first-terminal by default, all with { all: true }); non-blocking with { nonBlocking: true }. Disabled by config.waitTool.",
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string", "description": "Run id or unique id prefix; omit to wait on any background run." },
                                    "all": { "type": "boolean", "description": "Wait for every background run to finish (default: first terminal)." },
                                    "nonBlocking": { "type": "boolean", "description": "Register a wake and return immediately." },
                                    "timeoutMs": { "type": "integer", "description": "Wait timeout in milliseconds (default 30 minutes)." },
                                    "stopOnAttention": { "type": "boolean", "description": "False keeps the wait open through idle attention; pending supervisor requests still stop the wait." }
                                }
                            },
                        }),
                    )
                {
                    tracing::warn!(
                        error = %error.to_string(),
                        "subagent_wait registration denied for nested coordinator"
                    );
                }
                if child_wait_config.wait_tool_enabled()
                    && child_wait_config.wait_tool_name() != "subagent_wait"
                    && let Err(error) = register(
                        "registerTool",
                        json!({
                            "name": "subagent_wait",
                            "label": "Subagent wait",
                            "description": "Compatibility alias for the configured wait tool (default bg_wait).",
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "all": { "type": "boolean" },
                                    "nonBlocking": { "type": "boolean" },
                                    "timeoutMs": { "type": "integer" },
                                    "stopOnAttention": { "type": "boolean" }
                                }
                            },
                        }),
                    )
                {
                    tracing::warn!(error = %error.to_string(), "subagent_wait alias registration denied for nested coordinator");
                }
            }
            // Steer inbox consumer (FR-P1-04, subagent-prompt-runtime.ts
            // registerSteeringInbox L333): when the parent launched this
            // child with a steer inbox, poll it and inject messages through
            // `sendUserMessage` (deliverAs steer|followUp), writing an ack
            // per consumed request.
            if let Ok(inbox) = std::env::var(launch::args::SUBAGENT_STEER_INBOX_ENV)
                && !inbox.trim().is_empty()
            {
                let inbox = std::path::PathBuf::from(inbox);
                let calls_copy = RpiHostCalls { call: calls.call };
                let cookie_copy = cookie;
                plugin_runtime.spawn(async move {
                    steer_inbox_loop(calls_copy, cookie_copy, inbox).await;
                });
            }
            if mode == PluginMode::ChildFanout
                && let Err(error) = register(
                    "registerTool",
                    json!({
                        "name": "subagent",
                        "label": "Subagent",
                        "description": child_safe_tool_description(),
                        "parameters": tool::tool_parameters_schema(),
                        // TE11 FR-A/FR-B: the host attaches the render hooks
                        // and dispatches {"kind":"render","what":"toolCall"|
                        // "toolResult"} back here (host_call.rs render
                        // protocol).
                        "renderCall": true,
                        "renderResult": true,
                    }),
                )
            {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
        }
        PluginMode::Parent => {
            let config = config::load_config();
            config::remember_wait_tool_name(&config.wait_tool_name());
            // R110-S20: the registered schema drops disabled feature groups.
            let parameters = tool::tool_parameters_schema_with(&config.disabled_feature_surface());
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            // #2803/#2805: description discovery must not read project
            // settings/agents/custom text when trust is declined. Old hosts
            // without `ctx.isProjectTrusted` keep the trusted default; a
            // failed trust call on a trust-aware host fails closed.
            let trust_response = host_call(&calls, cookie, "ctx.isProjectTrusted", json!({}));
            let project_trusted = match trust_response
                .get("error")
                .and_then(|error| error.get("kind"))
                .and_then(Value::as_str)
            {
                Some("unknownMethod") => true,
                _ => trust_response
                    .get("ok")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let provider = host_call_ok(&calls, cookie, "ctx.model", json!({})).and_then(|model| {
                model
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            let description = match description::build_subagent_tool_description(
                &config,
                &cwd,
                project_trusted,
                provider.as_deref(),
            ) {
                Ok(description) => description,
                Err(error) => {
                    return json!({"error": {"kind": "init", "message": format!(
                        "invalid subagents settings: {error}"
                    )}});
                }
            };
            if let Err(error) = register(
                "registerTool",
                json!({
                    "name": "subagent",
                    "label": "Subagent",
                    "description": description,
                    "promptSnippet": "Delegate focused subtasks to child agent sessions (scout/researcher/worker/reviewer/oracle/delegate) or manage them via action.",
                    "parameters": parameters,
                    // TE11 FR-A/FR-B render hooks (see the ChildFanout
                    // registration note).
                    "renderCall": true,
                    "renderResult": true,
                }),
            ) {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // #2977/#2989: `enableSlashCommands:false` turns off every
            // command surface this plugin owns (bundled prompt templates,
            // the prompt-workflow command and /run, /subagents*).
            for (name, description) in slash_command_definitions(&config) {
                if let Err(error) = register(
                    "registerCommand",
                    json!({ "name": name, "description": description }),
                ) {
                    return json!({"error": {"kind": "init", "message": error.to_string()}});
                }
            }
            for event in [
                "session_start",
                "session_shutdown",
                "session_before_switch",
                "session_before_fork",
                "session_before_compact",
                "session_compact",
                "session_compact_failed",
                "agent_start",
                "agent_end",
                // FR-J R1 (#3061): the notice-marker transform runs after the
                // host restored prompt/tool state so mid-conversation system
                // messages keep their positions and the prompt cache stays valid.
                notice_marker::CONTEXT_WITH_SYSTEM_EVENT,
            ] {
                if let Err(error) = register("on", json!({ "event": event })) {
                    return json!({"error": {"kind": "init", "message": error.to_string()}});
                }
            }
            // Message renderers (TE09 FR-D, extension/index.ts:481-539 —
            // rpi registers the three with real injectors or defended
            // types): `subagent-notify` (completion notifications),
            // `subagent_steering_notice` and `subagent_control_notice`
            // (underscore constants, steering-notices.ts:4 /
            // control-notices.ts:5). The slash pair stays unregistered —
            // rpi never injects those types (TE09 Out list).
            for custom_type in [
                "subagent-notify",
                "subagent_steering_notice",
                "subagent_control_notice",
            ] {
                if let Err(error) = register(
                    "registerMessageRenderer",
                    json!({ "customType": custom_type }),
                ) {
                    return json!({"error": {"kind": "init", "message": error.to_string()}});
                }
            }
            // Parent-side supervisor tool (FR-P1-10).
            if let Err(error) = register(
                "registerTool",
                json!({
                    "name": "subagent_supervisor",
                    "label": "Subagent supervisor",
                    "description": "Handle child supervisor requests: {action: \"pending\"} lists requests from this session's children; {action: \"reply\", replyTo, message} answers one.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "action": { "type": "string", "enum": ["pending", "reply"] },
                            "replyTo": { "type": "string", "description": "Request id being answered (reply)." },
                            "message": { "type": "string", "description": "The reply text." }
                        },
                        "required": ["action"]
                    },
                }),
            ) {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // `subagent_wait` (FR-P1-04, wait-tool.ts): registered unless
            // disabled by config.waitTool / RPI_SUBAGENT_WAIT_TOOL_ENABLED.
            if config.wait_tool_enabled()
                && let Err(error) = register(
                    "registerTool",
                    json!({
                        "name": config.wait_tool_name(),
                        "label": "Subagent wait",
                        "description": "Wait for background subagent runs to reach a terminal state (first-terminal by default, all with { all: true }); non-blocking with { nonBlocking: true }. Disabled by config.waitTool.",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Run id or unique id prefix; omit to wait on any background run." },
                                "all": { "type": "boolean", "description": "Wait for every background run to finish (default: first terminal)." },
                                "nonBlocking": { "type": "boolean", "description": "Register a wake and return immediately." },
                                "timeoutMs": { "type": "integer", "description": "Wait timeout in milliseconds (default: config waitTool.defaultTimeoutMs, then 30 minutes). Window expiry is a non-error active-work result." },
                                "stopOnAttention": { "type": "boolean", "description": "False keeps the wait open through idle attention; pending supervisor requests still stop the wait." }
                            }
                        },
                    }),
                )
            {
                return json!({"error": {"kind": "init", "message": error.to_string()}});
            }
            // Compatibility alias: the v0.1.8 default name stays callable even
            // though the v0.1.9 default is `bg_wait`.
            if config.wait_tool_enabled()
                && config.wait_tool_name() != "subagent_wait"
                && let Err(error) = register(
                    "registerTool",
                    json!({
                        "name": "subagent_wait",
                        "label": "Subagent wait",
                        "description": "Compatibility alias for the configured wait tool (default bg_wait).",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "all": { "type": "boolean" },
                                "nonBlocking": { "type": "boolean" },
                                "timeoutMs": { "type": "integer" },
                                "stopOnAttention": { "type": "boolean" }
                            }
                        },
                    }),
                )
            {
                tracing::warn!(error = %error.to_string(), "subagent_wait alias registration denied");
            }
            // Startup: stale async-run reconciliation (ADR-0019 crash branch)
            // + artifact cleanup (index.ts:371-372).
            // Orchestration skill ships to the user skill dir (FR-P1-07;
            // parent sessions only — children never resolve it).
            prompts::install_orchestration_skill();
            runner::background::reconcile_stale_runs();
            // V19-03 S09/S33/S42: expired run folders (30/90 days), nested
            // artifact cleanup, and unused fork session copies.
            runner::background::cleanup_expired_runs();
            artifacts::cleanup_fork_copies(config.cleanup_days_or_default());
            artifacts::cleanup_all_artifact_dirs(config.cleanup_days_or_default());
        }
    }

    let state = PluginState {
        calls,
        cookie,
        runtime: plugin_runtime,
        mode,
    };
    // M4: adopt last-wins. The two historical second-load scenarios both
    // rebind correctly now:
    // - ambient + explicit `--extension` of the same file in ONE host: the
    //   loader dedupes canonical paths, so this arm is the safety net and
    //   the replacement is the same channel anyway;
    // - a session switch rebuilt the host: the new channel is the live one
    //   (its session actions bind the current session — this is the fix
    //   that keeps `ctx.sessionFile` authoritative across `/new` //resume).
    adopt_state(state);
    json!({ "ok": true })
}

/// Steer inbox poll loop (registerSteeringInbox L333 + writeSteerAck):
/// 500ms scan, inject via sendUserMessage, ack per request, stop on the
/// steering-capability file being closed (`steer-inbox-closed.json`).
async fn steer_inbox_loop(calls: RpiHostCalls, cookie: usize, inbox: PathBuf) {
    let _ = std::fs::create_dir_all(&inbox);
    // Capability beacon: the parent can probe readiness.
    let _ = std::fs::write(
        inbox.join("capability.json"),
        json!({ "protocolVersion": 1, "supported": true }).to_string(),
    );
    loop {
        if inbox.join("steer-inbox-closed.json").exists() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&inbox) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(request) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if request.get("type").and_then(Value::as_str) != Some("steer") {
                continue;
            }
            let message = request
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let deliver_as = match request.get("mode").and_then(Value::as_str) {
                Some("follow_up") => "followUp",
                _ => "steer",
            };
            if host_call_ok(
                &calls,
                cookie,
                "sendUserMessage",
                json!({
                    "content": message,
                    "options": { "deliverAs": deliver_as },
                }),
            )
            .is_none()
            {
                // Delivery failed: keep the request queued and do NOT ack it
                // (a failed injection must not look delivered; the bounded
                // drain hold keeps the child alive for a retry).
                continue;
            }
            // Ack + consume.
            if let Some(acks) = inbox.parent() {
                let ack_dir = acks.parent().map(|p| p.join("steer-acks"));
                if let Some(ack_dir) = ack_dir {
                    let _ = std::fs::create_dir_all(&ack_dir);
                    let id = request
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string();
                    let _ = std::fs::write(
                        ack_dir.join(format!("{id}.json")),
                        json!({ "type": "steer-ack", "id": id }).to_string(),
                    );
                }
            }
            let _ = std::fs::remove_file(&path);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Host-dispatched calls (`rpi_dispatch`): toolExecute / command / event.
fn dispatch_message(message: &Value) -> Value {
    let Some(state) = current_state() else {
        return Value::Null;
    };
    match message.get("kind").and_then(Value::as_str) {
        Some("toolExecute") => {
            let tool_name = message
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            // FR-J R3 (#3060): providers may send declared booleans/integers as
            // strings; convert them before any parser reads the params.
            let params = if tool_name == "subagent" {
                scalars::normalize_subagent_params(&params)
            } else {
                params
            };
            // Child-safe mode blocks mutating management actions before
            // execution (fanout-child.ts allowlist, L174-189).
            if state.mode == PluginMode::ChildFanout
                && let Some(action) = params.get("action").and_then(Value::as_str)
                && !matches!(action, "list" | "get" | "status" | "doctor")
            {
                return json!({
                    "content": [{ "type": "text", "text": format!(
                        "Management action \"{action}\" is blocked in child-safe fanout mode. Allowed: list, get, status, doctor."
                    )}],
                    "isError": true,
                    "details": { "mode": "single", "results": [] },
                });
            }
            if tool_name == crate::config::load_config().wait_tool_name()
                || tool_name == "subagent_wait"
            {
                let tool_call_id = message
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty());
                return execute_subagent_wait(&params, &state, tool_call_id);
            }
            if tool_name == "structured_output" {
                let schema = std::env::var("RPI_SUBAGENT_STRUCTURED_OUTPUT_SCHEMA")
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
                let Some(schema) = schema else {
                    return json!({
                        "content": [{ "type": "text", "text":
                            "structured_output is unavailable: this child was launched without an outputSchema."
                        }],
                        "details": { "mode": "single", "results": [] },
                        "isError": true,
                    });
                };
                return match crate::structured_output::capture(&schema, &params) {
                    Ok(value) => {
                        if let Ok(path) = std::env::var("RPI_SUBAGENT_STRUCTURED_OUTPUT_PATH") {
                            let _ = crate::artifacts::write_metadata(
                                std::path::Path::new(&path),
                                &value,
                            );
                        }
                        json!({
                            "content": [{ "type": "text", "text": "Structured output captured." }],
                            "details": { "mode": "single", "results": [], "structuredOutput": value },
                            "isError": false,
                        })
                    }
                    Err(error) => json!({
                        "content": [{ "type": "text", "text": error }],
                        "details": { "mode": "single", "results": [] },
                        "isError": true,
                    }),
                };
            }
            if tool_name == "contact_supervisor" {
                if let Some(context) = crate::p1::supervisor::ChildSupervisorContext::from_env() {
                    return context.execute(&params);
                }
                return json!({
                    "content": [{ "type": "text", "text":
                        "contact_supervisor is unavailable: no supervisor channel was configured for this session."
                    }],
                    "details": { "mode": "single", "results": [] },
                    "isError": true,
                });
            }
            if tool_name == crate::p1::diff_tool::WATCHDOG_DIFF_TOOL_NAME {
                return crate::p1::diff_tool::execute(&params);
            }
            if tool_name == "subagent_supervisor" {
                // The orchestrator identity is THIS process's own session
                // (root: V13-02 `ctx.sessionFile`, ADR-0022; nested
                // coordinator: its own child session — the inherited env
                // value names the ROOT orchestrator and must NOT filter a
                // nested coordinator's own children, #2087).
                let host = HostCallsContext {
                    calls: &state.calls,
                    cookie: state.cookie,
                };
                let settings = match config::read_settings_pair_trusted(
                    &host.cwd(),
                    host.project_trusted() != Some(false),
                ) {
                    Ok(settings) => settings,
                    Err(error) => {
                        return crate::tool::ToolOutcome::error(format!(
                            "Subagent settings error: {error}"
                        ))
                        .to_tool_result();
                    }
                };
                let mut session_id = host
                    .parent_session(&settings)
                    .map(|session| session.id)
                    .unwrap_or_default();
                if session_id.is_empty() && state.mode == PluginMode::Parent {
                    // Root fallback only: the env var is unset in a root
                    // process, so this stays empty in practice.
                    session_id = std::env::var(launch::args::SUBAGENT_ORCHESTRATOR_SESSION_ID_ENV)
                        .unwrap_or_default();
                }
                return crate::p1::supervisor::parent_supervisor_action(
                    params.get("action").and_then(Value::as_str).unwrap_or(""),
                    params.get("replyTo").and_then(Value::as_str),
                    params.get("message").and_then(Value::as_str),
                    &session_id,
                    &crate::p1::supervisor::channels_root(),
                );
            }
            let host = HostCallsContext {
                calls: &state.calls,
                cookie: state.cookie,
            };
            let settings = match config::read_settings_pair_trusted(
                &host.cwd(),
                host.project_trusted() != Some(false),
            )
            .map(|settings| {
                settings.with_provider(
                    host.parent_model()
                        .as_deref()
                        .and_then(|model| model.split('/').next()),
                )
            }) {
                Ok(settings) => settings,
                Err(error) => {
                    return crate::tool::ToolOutcome::error(format!(
                        "Subagent settings error: {error}"
                    ))
                    .to_tool_result();
                }
            };
            let config = config::load_config();
            // ADR-0015: the host forwards the toolCallId so `toolUpdate`
            // frames can address the in-flight execution (test seams may
            // omit it — the run then skips streaming).
            let tool_call_id = message
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty());
            tool::execute_subagent_tool(
                &params,
                &host,
                &settings,
                &config,
                &state.runtime,
                tool_call_id,
            )
        }
        // Render protocol (host_call.rs:454-499): the host dispatches a
        // synchronous `{"kind":"render","what":"message"|"toolCall"|
        // "toolResult",...}`; pure JSON, never touches the runtime.
        // A `null` tree falls back to the host's default rendering.
        Some("render") => {
            let what = message.get("what").and_then(Value::as_str);
            if what == Some("message") {
                let custom_type = message
                    .get("message")
                    .and_then(|m| m.get("customType"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let payload = message.get("message").unwrap_or(&Value::Null);
                let options = message.get("options").unwrap_or(&Value::Null);
                return match custom_type {
                    "subagent-notify" => messages::render_subagent_notify(payload, options),
                    "subagent_steering_notice" => messages::render_subagent_steering(payload),
                    "subagent_control_notice" => messages::render_subagent_control(payload),
                    _ => Value::Null,
                };
            }
            // TE11 FR-A/FR-B: the `subagent` tool's call title and run card
            // (same envelope as the host render protocol).
            if what == Some("toolCall") {
                let args = message
                    .get("context")
                    .and_then(|c| c.get("args"))
                    .unwrap_or(&Value::Null);
                return render::render_subagent_tool_call(args);
            }
            if what == Some("toolResult") {
                let result = message.get("result").unwrap_or(&Value::Null);
                let options = message.get("options").unwrap_or(&Value::Null);
                let call_args = message
                    .get("context")
                    .and_then(|c| c.get("args"))
                    .unwrap_or(&Value::Null);
                return render::render_subagent_tool_result(result, options, call_args);
            }
            Value::Null
        }
        Some("command") => {
            let name = message.get("name").and_then(Value::as_str).unwrap_or("");
            let args = message.get("args").and_then(Value::as_str).unwrap_or("");
            if state.mode != PluginMode::Parent {
                return Value::Null;
            }
            let host = HostCallsContext {
                calls: &state.calls,
                cookie: state.cookie,
            };
            let settings = match config::read_settings_pair_trusted(
                &host.cwd(),
                host.project_trusted() != Some(false),
            )
            .map(|settings| {
                settings.with_provider(
                    host.parent_model()
                        .as_deref()
                        .and_then(|model| model.split('/').next()),
                )
            }) {
                Ok(settings) => settings,
                Err(error) => {
                    return json!({
                        "error": { "kind": "invalidSettings", "message": error }
                    });
                }
            };
            let config = config::load_config();
            if !config.slash_commands_enabled() {
                return json!({
                    "error": {
                        "kind": "invalidRequest",
                        "message": "slash commands are disabled by config.enableSlashCommands."
                    }
                });
            }
            if let Some(outcome) = prompts::handle_prompt_command(
                name,
                args,
                &host,
                &settings,
                &config,
                &state.runtime,
            ) {
                return outcome;
            }
            commands::handle_command(name, args, &host, &settings, &config, &state.runtime)
        }
        Some("event") => {
            let event = message.get("event").and_then(Value::as_str).unwrap_or("");
            match (state.mode, event) {
                (PluginMode::ChildPlain | PluginMode::ChildFanout, "session_start") => {
                    refresh_child_tool_diagnostic(&state.calls, state.cookie);
                    Value::Null
                }
                (PluginMode::ChildPlain | PluginMode::ChildFanout, "tool_call") => {
                    // #2302: the budget handler's block decision returns as
                    // the event result (`{block, reason}`); soft nudges ride
                    // sendUserMessage (deliverAs steer).
                    let calls = &state.calls;
                    let cookie = state.cookie;
                    crate::p1::tool_budget::handle_tool_call_event(message, &|text| {
                        let _ = host_call_ok(
                            calls,
                            cookie,
                            "sendUserMessage",
                            json!({
                                "content": text,
                                "options": { "deliverAs": "steer" }
                            }),
                        );
                    })
                }
                (_, notice_marker::CONTEXT_WITH_SYSTEM_EVENT) => {
                    notice_marker::handle_context_with_system(message)
                }
                (PluginMode::Parent, "session_before_switch") => {
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    let reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("new");
                    session_switch::before_switch(&calls, reason)
                }
                (PluginMode::Parent, "session_before_fork") => {
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    session_switch::before_switch(&calls, "fork")
                }
                (PluginMode::Parent, "agent_start") => {
                    compaction_wake::on_agent_start();
                    Value::Null
                }
                (PluginMode::Parent, "session_before_compact") => {
                    let reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let interrupted = message
                        .get("payload")
                        .and_then(|payload| payload.get("interrupted"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    compaction_wake::on_before_compact(reason, interrupted);
                    Value::Null
                }
                (PluginMode::Parent, "session_compact") => {
                    let reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    compaction_wake::on_compact_end(&calls, reason, true);
                    tool_activation::restore_if_registered(&calls, "compact");
                    Value::Null
                }
                (PluginMode::Parent, "session_compact_failed") => {
                    let reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    compaction_wake::on_compact_end(&calls, reason, false);
                    Value::Null
                }
                (PluginMode::Parent, "session_start") => {
                    agents::discover::bump_discovery_generation();
                    let config = config::load_config();
                    artifacts::cleanup_all_artifact_dirs(config.cleanup_days_or_default());
                    // Session start is the first point where the host's
                    // project-trust decision is authoritative. Rebuild the
                    // tool description against the trusted view so an
                    // install-time pre-trust catalog never leaks project
                    // agents/custom text.
                    let host = HostCallsContext {
                        calls: &state.calls,
                        cookie: state.cookie,
                    };
                    let cwd = host.cwd();
                    artifacts::cleanup_project_artifacts_dir(
                        std::path::Path::new(&cwd),
                        config.cleanup_days_or_default(),
                    );
                    actions::refresh_advertised_catalog(Some(&host), &cwd, &config);
                    // #3025: mark foreground runs cut off by a host exit as
                    // stopped with their persisted child session so `status`
                    // and `resume` can see them.
                    let restored = runner::foreground_history::restore_interrupted();
                    if restored > 0 {
                        tracing::info!(restored, "restored interrupted foreground subagent runs");
                    }
                    // Results whose completion notice never reached the
                    // parent (host call error or the launching Pi exiting)
                    // are resent once on the next session start (#3032).
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    let session_id =
                        host_call_ok(&state.calls, state.cookie, "ctx.sessionFile", json!({}))
                            .and_then(|session| {
                                session
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                            })
                            .filter(|id| !id.is_empty());
                    let start_reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("startup");
                    session_switch::session_start(&calls, start_reason);
                    tool_activation::restore_if_registered(&calls, start_reason);
                    compaction_wake::bind_session(session_id.as_deref());
                    runner::background::bind_current_session(session_id.as_deref());
                    crate::fleet::bind_session(session_id.clone());
                    runner::background::resend_pending_results(&calls, session_id.as_deref());
                    Value::Null
                }
                (PluginMode::Parent, "session_shutdown") => {
                    // Harvest async runs (ADR-0019 interactive branch), then
                    // sweep live children (SIGTERM → 3s → SIGKILL). Blocking
                    // here is the point: `dispose` waits for this dispatch to
                    // return, so a fire-and-forget spawn would be cancelled by
                    // process exit before the signal ladder ran. The ladder is
                    // one shared 3s grace for all children and returns
                    // immediately when nothing is live; finished runs retained
                    // in the registry (status/wait) carry no children and no
                    // longer stall every interactive exit.
                    let shutdown_reason = message
                        .get("payload")
                        .and_then(|payload| payload.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    agents::discover::bump_discovery_generation();
                    session_switch::session_shutdown(shutdown_reason);
                    compaction_wake::session_shutdown(shutdown_reason);
                    state.runtime.block_on(async_runner_shutdown());
                    Value::Null
                }
                (PluginMode::Parent, "agent_end") => {
                    let calls = AsyncHostCalls {
                        call: state.calls.call,
                        cookie: state.cookie,
                    };
                    compaction_wake::on_agent_end(&calls);
                    // Headless auto-drain (ADR-0019 print branch,
                    // auto-drain.ts): wait for outstanding runs before exit.
                    // Dispatch is synchronous, so blocking here blocks the
                    // host's `agent_end` handling — print mode therefore waits
                    // for async runs to finish (upstream parity), bounded by
                    // the 30min drain timeout.
                    let has_ui = host_call_ok(&state.calls, state.cookie, "ctx.hasUI", json!({}))
                        .and_then(|value| value.as_bool())
                        .unwrap_or(false);
                    if !has_ui {
                        // W7 (#2202): pass the owning session id so the drain
                        // can yield on that session's pending supervisor asks.
                        let session_id =
                            host_call_ok(&state.calls, state.cookie, "ctx.sessionFile", json!({}))
                                .and_then(|value| {
                                    value.get("id").and_then(Value::as_str).map(str::to_string)
                                });
                        state
                            .runtime
                            .block_on(async_move_drain(session_id.as_deref()));
                    }
                    Value::Null
                }
                _ => Value::Null,
            }
        }
        _ => Value::Null,
    }
}

/// Named async fn wrappers (async blocks around the registry calls trip the
/// rustc HRTB-closure limitation).
async fn async_runner_shutdown() {
    runner::background::harvest_for_shutdown().await;
    runner::foreground::kill_all_children_for_shutdown().await;
}

async fn async_move_drain(session_id: Option<&str>) {
    // S38 (#3234): a headless parent waits as long as config.timeoutMs allows
    // a run; unset/invalid keeps the 30-minute default (auto-drain.ts:9).
    let timeout_ms = config::load_config()
        .resolve_default_timeout_ms()
        .unwrap_or(crate::runner::foreground::DEFAULT_FOREGROUND_TIMEOUT_MS);
    if let Err(message) = runner::background::drain_outstanding_work(timeout_ms, session_id).await {
        tracing::error!(%message, "auto-drain failed");
    }
}

/// The orchestrator identity for supervisor surfaces: this process's own
/// authoritative session (V13-02 `ctx.sessionFile`, ADR-0022); the env value
/// names the ROOT orchestrator and is only a root-mode fallback.
fn orchestrator_session_id(state: &PluginState) -> Option<String> {
    let host = HostCallsContext {
        calls: &state.calls,
        cookie: state.cookie,
    };
    let session = config::read_settings_pair_trusted(
        &host.cwd(),
        host.project_trusted() != Some(false),
    )
    .map_err(|error| {
        tracing::warn!(%error, "invalid subagents settings; orchestrator session falls back to env");
        error
    })
    .ok()
    .and_then(|settings| host.parent_session(&settings))
    .map(|session| session.id);
    match session {
        Some(id) if !id.is_empty() => Some(id),
        _ if state.mode == PluginMode::Parent => {
            std::env::var(launch::args::SUBAGENT_ORCHESTRATOR_SESSION_ID_ENV)
                .ok()
                .filter(|id| !id.is_empty())
        }
        _ => None,
    }
}

/// `subagent_wait` execution (subagent-wait.ts waitForSubagents subset +
/// the per-cycle asyncWaitUpdate stream, TE09 FR-C).
fn execute_subagent_wait(params: &Value, state: &PluginState, tool_call_id: Option<&str>) -> Value {
    let config = config::load_config();
    if !config.wait_tool_enabled() {
        return json!({
            "content": [{ "type": "text", "text":
                "subagent_wait is disabled by config.waitTool or RPI_SUBAGENT_WAIT_TOOL_ENABLED; returning immediately without blocking background work. Active work keeps going, and you can inspect subagents with subagent({ action: \"status\" }) or rely on completion notifications."
            }],
            "details": { "mode": "management", "disabled": true, "results": [] },
            "isError": false,
        });
    }
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
    let non_blocking = params
        .get("nonBlocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if non_blocking {
        // P0-shape stub for the persistent-subscription mode: return now;
        // completion notifications are the wake channel.
        return json!({
            "content": [{ "type": "text", "text":
                "Registered for background completion notifications; returning without blocking."
            }],
            "details": { "mode": "management", "nonBlocking": true, "results": [] },
            "isError": false,
        });
    }
    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
        // #1591: the default window is configurable
        // (`waitTool.defaultTimeoutMs`, env override) — None falls back to
        // the built-in 30 minutes.
        .or_else(|| config.wait_tool_default_timeout_ms())
        .or_else(|| config.resolve_default_timeout_ms())
        .unwrap_or(crate::runner::foreground::DEFAULT_FOREGROUND_TIMEOUT_MS);
    // Supervisor asks always stop the wait (#1315). Since TE51,
    // `stopOnAttention` also gates the long-running guard's
    // `needs_attention` state; `false` keeps waiting through guard attention.
    let stop_on_attention = params
        .get("stopOnAttention")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    // The live-activity stream rides the same toolUpdate seam as the
    // foreground snapshots (upstream deps.onUpdate, subagent-wait.ts:578).
    let (update_sink, abort_probe) = {
        let host = HostCallsContext {
            calls: &state.calls,
            cookie: state.cookie,
        };
        match tool_call_id {
            Some(tool_call_id) => (
                host.tool_update_sink(tool_call_id),
                host.abort_probe(tool_call_id),
            ),
            None => (None, None),
        }
    };
    let result = state.runtime.block_on(async {
        type WaitUpdate = Box<dyn Fn(&str) + Send + Sync>;
        let on_update: Option<WaitUpdate> = update_sink.as_ref().map(|sink| {
            let sink = std::sync::Arc::clone(sink);
            // Fire-and-forget (2026-08-16 intermittent wait-hang fix): the
            // toolUpdate FFI runs on the plugin runtime's worker; a host-side
            // race that stalls it must not stall the wait loop itself — the
            // loop's correctness (terminal detection, deadline) matters more
            // than any single live-activity frame, which is display-only.
            Box::new(move |text: &str| {
                let sink = std::sync::Arc::clone(&sink);
                let text = text.to_owned();
                tokio::spawn(async move {
                    sink(&text, &wait_update_details());
                });
            }) as WaitUpdate
        });
        let on_update = on_update
            .as_ref()
            .map(|boxed| &**boxed as &(dyn Fn(&str) + Send + Sync));
        let abort_probe = abort_probe
            .as_ref()
            .map(|probe| &**probe as &(dyn Fn() -> bool + Send + Sync));
        runner::background::wait_for_runs_with_session_asks(
            id.as_deref(),
            all,
            timeout_ms,
            on_update,
            abort_probe,
            // The orchestrator identity for the #2345 session barrier: this
            // process's own session (root `ctx.sessionFile` per ADR-0022;
            // nested coordinator = its own session; the inherited env value
            // names the ROOT and must not own a child's barrier).
            orchestrator_session_id(state).as_deref(),
            stop_on_attention,
        )
        .await
    });
    match result {
        Ok(waited) => {
            // The aborted branch must read as an interruption, not a
            // completion — the runs keep going in the background.
            let text = if waited["aborted"].as_bool().unwrap_or(false) {
                format!(
                    "Wait interrupted by user abort: {} run(s) keep running in the background. \
                     Completion still arrives as a session message; inspect with \
                     subagent({{action:\"status\"}}) or wait again with subagent_wait.",
                    waited["runs"].as_array().map(Vec::len).unwrap_or(0)
                )
            }
            // Long-running guard attention (stopOnAttention): inspect/steer
            // the run; unlike a supervisor ask there is no request to reply.
            else if waited["attention"]["reason"].as_str() == Some("needs_attention") {
                let attention = &waited["attention"];
                format!(
                    "Wait stopped: background run {} needs attention. Inspect with subagent({{action:\"status\", id:\"{}\"}}) and steer, resume or stop it; pass stopOnAttention:false to keep waiting through guard attention.",
                    attention
                        .get("runId")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    attention
                        .get("runId")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                )
            }
            // #1315: a run needs a decision — answer it, then wait again.
            else if let Some(attention) = waited["attention"].as_object() {
                format!(
                    "Wait stopped: background run {} is blocked on a pending supervisor request {}. Reply with subagent_supervisor({{action:\"reply\", replyTo:\"{}\", message:\"<explicit answer>\"}}), then wait again.",
                    attention
                        .get("runId")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    attention
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                    attention
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or("?"),
                )
            }
            // The timeout branch (wait_for_runs deadline) must read as a
            // timeout, not as "0 finished" — the model would otherwise
            // misread the run set as empty and re-wait blindly.
            else if waited["timedOut"].as_bool().unwrap_or(false) {
                let active = waited["runs"].as_array().map(Vec::len).unwrap_or(0);
                format!(
                    "Timed out waiting for background run(s): {} run(s) still active. \
                     Wait again with subagent_wait (runs keep going) or inspect with \
                     subagent({{action:\"status\"}}); completion also arrives as a session message.",
                    active
                )
            } else {
                format!(
                    "Wait finished: {} run(s) reached a terminal state.",
                    waited["waited"].as_u64().unwrap_or(0)
                )
            };
            json!({
                "content": [{ "type": "text", "text": text }],
                "details": waited,
                "isError": false,
            })
        }
        Err(message) => json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    }
}

/// The `subagent_wait` partial-frame details: upstream `result()` carries
/// `mode:"management"` (subagent-wait.ts:309-319).
fn wait_update_details() -> Value {
    json!({ "mode": "management", "results": [] })
}

/// Integration-test probes (not part of the plugin surface): budget-ledger
/// access for deterministic rejection scenarios (kept ungated so
/// integration tests share the process state).
#[doc(hidden)]
pub mod test_support {
    /// A test's own scratch directory under the temp root: created atomically
    /// under a random name (never `pid` + nanoseconds, which two tests can
    /// share — KI-06) and removed on drop.
    pub struct ScratchDir(std::path::PathBuf);

    impl ScratchDir {
        pub fn new(tag: &str) -> Self {
            let base = crate::paths::temp_dir()
                .join(format!("rpi-sub-test-{tag}-"))
                .to_string_lossy()
                .to_string();
            for _ in 0..32 {
                let path = std::path::PathBuf::from(format!(
                    "{base}{}",
                    crate::runner::budget::random_run_id()
                ));
                if std::fs::create_dir(&path).is_ok() {
                    return Self(path);
                }
            }
            panic!("no free scratch directory under {base}");
        }
    }

    impl std::ops::Deref for ScratchDir {
        type Target = std::path::Path;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Exposed for integration tests of the skill-layout upgrade path
    /// (ADR-0021).
    pub use crate::prompts::install_orchestration_skill_at;

    /// #55: the supervisor-channel root (intercom detach e2e — the watcher
    /// thread drops a need_decision request into the child's channel).
    pub fn supervisor_channels_root() -> std::path::PathBuf {
        crate::p1::supervisor::channels_root()
    }

    /// Thin wrapper over the session spawn-budget ledger.
    pub struct SpawnBudgetLedgerProbe {
        ledger: crate::runner::background::SpawnBudgetLedger,
        session_id: String,
    }

    impl SpawnBudgetLedgerProbe {
        pub fn open(session_id: &str) -> Self {
            Self {
                ledger: crate::runner::background::SpawnBudgetLedger::open(session_id),
                session_id: session_id.to_string(),
            }
        }

        /// Remove the ledger file (test isolation).
        pub fn reset_for_test(&self) {
            let _ = std::fs::remove_file(
                crate::runner::background::spawn_budgets_dir()
                    .join(format!("{}.json", self.session_id)),
            );
            // The real filename is hashed; remove via the probe path list.
            // (SpawnBudgetLedger paths are hash-keyed; the reset removes
            // every file in the budgets dir for test isolation.)
            if let Ok(entries) = std::fs::read_dir(crate::runner::background::spawn_budgets_dir()) {
                for entry in entries.flatten() {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }

        pub fn reserve_for_test(&self, amount: u64, limit: Option<u64>) -> Result<(), String> {
            self.ledger.reserve(amount, limit)
        }
    }
}

/// Test seam: drive a tool execution against an installed state.
#[doc(hidden)]
pub fn execute_for_test(params: &Value) -> Value {
    dispatch_message(&json!({
        "kind": "toolExecute",
        "toolName": "subagent",
        "toolCallId": "test",
        "params": params,
    }))
}

/// Test seam: drive a named tool execution (subagent_wait, supervisor tools)
#[doc(hidden)]
/// against an installed state.
pub fn execute_tool_for_test(tool_name: &str, params: &Value) -> Value {
    dispatch_message(&json!({
        "kind": "toolExecute",
        "toolName": tool_name,
        "toolCallId": "test",
        "params": params,
    }))
}

/// Test seam: drive the message-render dispatch for a registered customType
/// (TE09 FR-D) — the same `{"kind":"render","what":"message"}` envelope the
/// host forwards through `registerMessageRenderer`.
#[doc(hidden)]
pub fn render_message_for_test(custom_type: &str, message: &Value, options: &Value) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("customType".to_string(), json!(custom_type));
    if let Some(object) = message.as_object() {
        for (key, value) in object {
            payload.insert(key.clone(), value.clone());
        }
    }
    dispatch_message(&json!({
        "kind": "render",
        "what": "message",
        "message": Value::Object(payload),
        "options": options,
    }))
}

/// Test seam: drive the tool render dispatch (TE11 FR-A/FR-B) — the same
/// `{"kind":"render","what":"toolCall"|"toolResult"}` envelope the host
/// forwards through the registerTool render hooks.
#[doc(hidden)]
pub fn render_tool_for_test(
    what: &str,
    context_args: &Value,
    result: &Value,
    options: &Value,
) -> Value {
    dispatch_message(&json!({
        "kind": "render",
        "what": what,
        "context": { "args": context_args },
        "result": result,
        "options": options,
    }))
}

/// Test seam: dispatch one host event through the plugin dispatcher.
#[doc(hidden)]
pub fn dispatch_event_for_test(event: &str, payload: Value) -> Value {
    let mut message = json!({ "kind": "event", "event": event });
    if let (Some(target), Some(source)) = (message.as_object_mut(), payload.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    dispatch_message(&message)
}

/// Test seam: install with a fake host (`install_for_test` pattern; one
#[doc(hidden)]
/// install per test binary because of the OnceLock state).
pub fn install_for_test(calls: RpiHostCalls, cookie: PluginCookie) -> Value {
    install(calls, cookie)
}

#[allow(clippy::missing_safety_doc)]
pub extern "C" fn init(calls: RpiHostCalls, cookie: PluginCookie) -> RVec<u8> {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| install(calls, cookie)))
        .unwrap_or_else(|_| json!({"error": {"kind": "init", "message": "panic during init"}}));
    pack(&result)
}

pub extern "C" fn dispatch(_cookie: PluginCookie, message: RVec<u8>) -> RVec<u8> {
    let parsed: Value = serde_json::from_slice(&message[..]).unwrap_or(Value::Null);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch_message(&parsed)
    }))
    .unwrap_or_else(|_| {
        json!({
            "content": [{ "type": "text", "text": "subagents extension panicked while handling a dispatch" }],
            "isError": true,
        })
    });
    pack(&result)
}

/// The root module export (abi_stable).
#[abi_stable::export_root_module]
pub fn module() -> RpiNativeModule_Ref {
    RpiNativeModule {
        rpi_extension_init: init,
        rpi_dispatch: dispatch,
    }
    .leak_into_prefix()
}

/// Public facade for the parity harness (`examples/parity_runner.rs` +
/// `scripts/subagents-parity/`): mirrors the internal launch/parsing APIs
/// with plain-data types so the harness needs no crate internals.
pub mod parity {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    pub use crate::agents::frontmatter::parse_frontmatter_list as parse_frontmatter_list_public;
    pub use crate::runner::events::get_final_output as get_final_output_public;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum TaskDeliveryPublic {
        Auto,
        File,
    }

    #[derive(Debug, Clone, Default)]
    pub struct BuildArgsInputPublic {
        pub base_args: Vec<String>,
        pub task: String,
        pub task_delivery: Option<TaskDeliveryPublic>,
        pub session_enabled: bool,
        pub session_dir: Option<PathBuf>,
        pub session_file: Option<PathBuf>,
        pub model: Option<String>,
        pub thinking: Option<String>,
        pub system_prompt: Option<String>,
        pub system_prompt_mode: &'static str,
        pub inherit_project_context: bool,
        /// #3206: global AGENTS.md inheritance (false sets the skip env).
        pub inherit_global_context: bool,
        pub inherit_skills: bool,
        pub require_read_tool: bool,
        pub tools: Option<Vec<String>>,
        /// #1776 (TE18): deny-list → `--exclude-tools`.
        pub exclude_tools: Vec<String>,
        pub extensions: Option<Vec<String>>,
        pub subagent_only_extensions: Option<Vec<String>>,
        pub prompt_file_stem: Option<String>,
        pub run_id: Option<String>,
        pub child_agent_name: Option<String>,
        pub child_index: Option<usize>,
        pub parent_session_id: Option<String>,
        pub fanout_authorized: bool,
        pub self_extension: Option<String>,
        /// Steer inbox dir (FR-P1-04); None clears the env.
        pub steer_inbox: Option<PathBuf>,
        /// Supervisor channel dir (FR-P1-10); None clears the env.
        pub supervisor_channel: Option<PathBuf>,
    }

    pub struct BuildArgsResultPublic {
        pub args: Vec<String>,
        pub env: BTreeMap<String, Option<String>>,
    }

    pub fn build_args_public(
        input: &BuildArgsInputPublic,
    ) -> crate::error::Result<BuildArgsResultPublic> {
        let internal = crate::launch::args::BuildArgsInput {
            base_args: input.base_args.clone(),
            task: input.task.clone(),
            task_delivery: input.task_delivery.map(|delivery| match delivery {
                TaskDeliveryPublic::File => crate::launch::args::TaskDelivery::File,
                TaskDeliveryPublic::Auto => crate::launch::args::TaskDelivery::Auto,
            }),
            session_enabled: input.session_enabled,
            session_dir: input.session_dir.clone(),
            session_file: input.session_file.clone(),
            model: input.model.clone(),
            thinking: input.thinking.clone(),
            system_prompt: input.system_prompt.clone(),
            system_prompt_mode: input.system_prompt_mode,
            inherit_project_context: input.inherit_project_context,
            inherit_global_context: input.inherit_global_context,
            inherit_skills: input.inherit_skills,
            require_read_tool: input.require_read_tool,
            tools: input.tools.clone(),
            exclude_tools: input.exclude_tools.clone(),
            extensions: input.extensions.clone(),
            subagent_only_extensions: input.subagent_only_extensions.clone(),
            mcp_direct_tools: Vec::new(),
            prompt_file_stem: input.prompt_file_stem.clone(),
            run_id: input.run_id.clone(),
            child_agent_name: input.child_agent_name.clone(),
            child_index: input.child_index,
            parent_session_id: input.parent_session_id.clone(),
            fanout_authorized: input.fanout_authorized,
            self_extension: input.self_extension.clone(),
            steer_inbox: input.steer_inbox.clone(),
            thinking_ceiling: None,
            session_name: None,
            supervisor_channel: None,
            descendant_allowed_agents: None,
            diff_baseline: None,
            tool_budget_env: None,
            project_trusted: None,
        };
        let result = crate::launch::args::build_rpi_args(&internal)?;
        Ok(BuildArgsResultPublic {
            args: result.args,
            env: result.env,
        })
    }

    #[derive(Debug, Clone)]
    pub struct ParsedFrontmatterPublic {
        pub frontmatter: BTreeMap<String, String>,
        pub body: String,
    }

    pub fn parse_frontmatter_public(content: &str) -> ParsedFrontmatterPublic {
        let parsed = crate::agents::frontmatter::parse_frontmatter(content);
        ParsedFrontmatterPublic {
            frontmatter: parsed.frontmatter,
            body: parsed.body,
        }
    }

    /// `isContextOverflow` parity facade (kept at v0.70 in
    /// model-resolution.ts; TE39 re-anchored).
    pub fn is_context_overflow_public(error: Option<&str>) -> bool {
        crate::launch::model::is_context_overflow(error)
    }

    /// Model-resolution parity facade (TE18 target-track `model` mode,
    /// R7.1.4.4/.5 — strict/required resolution and origin-aware candidate
    /// chain against v0.66 `resolveSubagentModelOverride`/`buildModelCandidates`).
    #[derive(Debug, Clone)]
    pub struct AvailableModelPublic {
        pub full_id: String,
        pub provider: String,
        pub id: String,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ModelSourcePublic {
        Explicit,
        Inherited,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ModelOriginPublic {
        Explicit,
        Inherited,
        Configured,
    }

    fn to_available(
        models: Option<&[AvailableModelPublic]>,
    ) -> Vec<crate::launch::model::AvailableModel> {
        models
            .map(|entries| {
                entries
                    .iter()
                    .map(|entry| crate::launch::model::AvailableModel {
                        full_id: entry.full_id.clone(),
                        provider: entry.provider.clone(),
                        id: entry.id.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Upstream `resolveSubagentModelOverride` shape (TE45: optional scope +
    /// scoped-model snapshot inputs added for the #2538/#2491 parity cases).
    #[allow(clippy::too_many_arguments)]
    pub fn resolve_subagent_model_override_public(
        requested_model: Option<&str>,
        parent_model: Option<&str>,
        available_models: Option<&[AvailableModelPublic]>,
        preferred_provider: Option<&str>,
        scope: Option<&serde_json::Value>,
        scoped_models: Option<&[String]>,
        source: ModelSourcePublic,
    ) -> Result<Option<String>, String> {
        let registry = to_available(available_models);
        let registry_ref = (!registry.is_empty()).then_some(&registry[..]);
        let parent_ref = parent_model.and_then(|model| {
            let (provider, id) = model.split_once('/')?;
            Some((provider, id))
        });
        let source = match source {
            ModelSourcePublic::Explicit => crate::launch::model::ModelSource::Explicit,
            ModelSourcePublic::Inherited => crate::launch::model::ModelSource::Inherited,
        };
        let parsed_scope = crate::launch::model::parse_model_scope_config(scope)?;
        let scoped_ids: Vec<String> = scoped_models.unwrap_or(&[]).to_vec();
        let mut sink = |_violation: &crate::launch::model::ModelScopeViolation| {};
        crate::launch::model::resolve_subagent_model_override(
            requested_model,
            parent_ref,
            registry_ref,
            preferred_provider,
            // The public parity seam has no agent identity; global scopes
            // keep their previous behavior.
            None,
            parsed_scope.as_ref(),
            &scoped_ids,
            source,
            &mut sink,
        )
    }

    /// Launch candidate shape (post-#2270: single-candidate resolution —
    /// TE45 adds optional scope/scoped/agent inputs for the #2538 cases).
    #[allow(clippy::too_many_arguments)]
    pub fn build_model_candidates_public(
        primary_model: Option<&str>,
        available_models: Option<&[AvailableModelPublic]>,
        preferred_provider: Option<&str>,
        scope: Option<&serde_json::Value>,
        scoped_models: Option<&[String]>,
        agent_name: Option<&str>,
        origin: ModelOriginPublic,
    ) -> Result<Vec<String>, String> {
        let registry = to_available(available_models);
        let registry_ref = (!registry.is_empty()).then_some(&registry[..]);
        let origin = match origin {
            ModelOriginPublic::Explicit => crate::launch::model::ModelOrigin::Explicit,
            ModelOriginPublic::Inherited => crate::launch::model::ModelOrigin::Inherited,
            ModelOriginPublic::Configured => crate::launch::model::ModelOrigin::Configured,
        };
        let parsed_scope = crate::launch::model::parse_model_scope_config(scope)?;
        let scoped_ids: Vec<String> = scoped_models.unwrap_or(&[]).to_vec();
        let mut sink = |_violation: &crate::launch::model::ModelScopeViolation| {};
        crate::launch::model::build_model_candidates(
            primary_model,
            registry_ref,
            preferred_provider,
            parsed_scope.as_ref(),
            &scoped_ids,
            agent_name,
            None,
            origin,
            &mut sink,
        )
    }

    /// Discovery parity facade (TE15 target-track discovery leg, R7.1.3).
    #[derive(Debug, Clone)]
    pub struct DiscoveryInputPublic {
        pub cwd: PathBuf,
        pub scope: String,
        pub user_dirs: Vec<PathBuf>,
        pub builtin_dir: Option<PathBuf>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DiscoveredAgentPublic {
        pub name: String,
        pub source: String,
        pub file_path: PathBuf,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DiscoverDiagnosticPublic {
        pub path: PathBuf,
        pub scope: String,
        pub error: String,
    }

    /// Runs the real discovery entry point with explicit user dirs and returns
    /// plain-data agents + diagnostics for the harness.
    pub fn discover_public(
        input: &DiscoveryInputPublic,
    ) -> (Vec<DiscoveredAgentPublic>, Vec<DiscoverDiagnosticPublic>) {
        let settings = crate::config::SettingsPair::default();
        let (agents, diagnostics) =
            crate::agents::discover::discover_agents_with_user_dirs_with_diagnostics(
                &input.cwd,
                &input.scope,
                &settings,
                input.builtin_dir.as_deref(),
                input.user_dirs.clone(),
            );
        (
            agents
                .into_iter()
                .map(|agent| DiscoveredAgentPublic {
                    name: agent.name,
                    source: agent.source.as_str().to_string(),
                    file_path: agent.file_path,
                })
                .collect(),
            diagnostics
                .into_iter()
                .map(|diagnostic| DiscoverDiagnosticPublic {
                    path: diagnostic.path,
                    scope: diagnostic.scope.as_str().to_string(),
                    error: diagnostic.error,
                })
                .collect(),
        )
    }

    /// Completion-notice parity facade (TE17 target-track notify leg,
    /// R7.1.7.2): plain-data mirror of `messages::SubagentNotifyDetails`
    /// plus format/parse entry points. The harness feeds the same fixture
    /// to the upstream v0.66 `formatSingleCompletion` /
    /// `parseSubagentNotifyContent`; `run_id` maps to the first upstream
    /// `childRuns` entry (single-run projection).
    #[derive(Debug, Clone, Default)]
    pub struct NotifyDetailsPublic {
        pub agent: String,
        pub status: String,
        pub source: Option<String>,
        pub task_info: Option<String>,
        pub result_preview: String,
        pub duration_ms: Option<u64>,
        pub run_id: Option<String>,
        pub output_path: Option<String>,
        pub handoff_path: Option<String>,
        /// R110-S06 (#3274): `{branch, tip}` pairs of the kept-branch lines.
        pub kept_branches: Vec<(String, String)>,
        pub session_label: Option<String>,
        pub session_value: Option<String>,
    }

    fn notify_status(status: &str) -> Option<&'static str> {
        match status {
            "completed" => Some("completed"),
            "failed" => Some("failed"),
            "paused" => Some("paused"),
            "stopped" => Some("stopped"),
            _ => None,
        }
    }

    pub fn format_single_completion_public(details: &NotifyDetailsPublic) -> String {
        let internal = crate::messages::SubagentNotifyDetails {
            agent: details.agent.clone(),
            status: notify_status(&details.status).unwrap_or("failed"),
            source: details.source.as_deref().map(|source| match source {
                "foreground" => "foreground",
                _ => "async",
            }),
            task_info: details.task_info.clone(),
            result_preview: details.result_preview.clone(),
            duration_ms: details.duration_ms,
            run_id: details.run_id.clone(),
            output_path: details.output_path.clone(),
            handoff_path: details.handoff_path.clone(),
            kept_branches: details.kept_branches.clone(),
            session_label: details.session_label.clone(),
            session_value: details.session_value.clone(),
        };
        crate::messages::format_single_completion(&internal)
    }

    /// Parse one notice text; the returned projection mirrors the upstream
    /// leg (`agent/status/source?/taskInfo?/resultPreview/handoffPath?/
    /// keptBranches?/runId?/sessionLabel?/sessionValue?`, `None`-valued fields
    /// stripped by the harness comparison).
    pub fn parse_subagent_notify_public(content: &str) -> Option<NotifyDetailsPublic> {
        let parsed = crate::messages::parse_subagent_notify_content(content)?;
        Some(NotifyDetailsPublic {
            agent: parsed.agent,
            status: parsed.status.to_string(),
            source: parsed.source.map(str::to_string),
            task_info: parsed.task_info,
            result_preview: parsed.result_preview,
            duration_ms: parsed.duration_ms,
            run_id: parsed.run_id,
            output_path: parsed.output_path,
            handoff_path: parsed.handoff_path,
            kept_branches: parsed.kept_branches,
            session_label: parsed.session_label,
            session_value: parsed.session_value,
        })
    }
}

/// Replay surface for the recorded child stream fixture
/// (`tests/fixtures/child_stream.jsonl`): feed the captured stdout lines
/// through the real event parser (design §3.3 drift guard).
pub mod child_stream_replay {
    pub use crate::runner::events::ChildRunState as ChildRunStatePublic;

    impl ChildRunStatePublic {
        pub fn process_line_public(&mut self, line: &str) {
            let _ = self.process_line(line, crate::artifacts::now_millis());
        }

        pub fn messages_public(&self) -> &[serde_json::Value] {
            &self.messages
        }
    }
}

/// V13-02: `parent_session` authoritative `ctx.sessionFile` decision matrix
/// (lib.rs FR-A / FR-B). A scripted host channel answers `ctx.sessionFile`
/// per cookie (each test uses a unique cookie so parallel threads don't
/// collide); every other method answers benignly.
#[cfg(test)]
mod parent_session_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static SCRIPTED_ANSWERS: OnceLock<std::sync::Mutex<HashMap<usize, Value>>> = OnceLock::new();

    fn scripted() -> &'static std::sync::Mutex<HashMap<usize, Value>> {
        SCRIPTED_ANSWERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    extern "C" fn scripted_host_call(cookie: PluginCookie, request: RVec<u8>) -> RVec<u8> {
        let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
        let method = parsed.get("call").and_then(Value::as_str).unwrap_or("");
        let response = match method {
            "ctx.sessionFile" => scripted()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(cookie as usize))
                .cloned()
                .unwrap_or_else(|| json!({ "error": { "message": "not scripted" } })),
            "ctx.cwd" => json!({ "ok": "/tmp" }),
            _ => json!({ "ok": Value::Null }),
        };
        RVec::from(serde_json::to_vec(&response).unwrap_or_default())
    }

    fn scripted_trust() -> &'static std::sync::Mutex<HashMap<usize, Value>> {
        static TRUST: std::sync::OnceLock<std::sync::Mutex<HashMap<usize, Value>>> =
            std::sync::OnceLock::new();
        TRUST.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
    }

    extern "C" fn trust_host_call(cookie: PluginCookie, request: RVec<u8>) -> RVec<u8> {
        let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
        let method = parsed.get("call").and_then(Value::as_str).unwrap_or("");
        let response = match method {
            "ctx.isProjectTrusted" => scripted_trust()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(cookie as usize))
                .cloned()
                .unwrap_or_else(|| json!({ "error": { "kind": "unknownMethod" } })),
            "ctx.cwd" => json!({ "ok": "/tmp" }),
            _ => json!({ "ok": Value::Null }),
        };
        RVec::from(serde_json::to_vec(&response).unwrap_or_default())
    }

    fn with_trust_answer(answer: Value, f: impl FnOnce(&HostCallsContext<'_>)) {
        let cookie = unique_cookie();
        scripted_trust()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cookie, answer);
        let calls = RpiHostCalls {
            call: trust_host_call,
        };
        let ctx = HostCallsContext {
            calls: &calls,
            cookie,
        };
        f(&ctx);
        scripted_trust()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cookie);
    }

    #[test]
    fn slash_command_registrations_follow_the_config_gate() {
        let enabled = config::ExtensionConfig::new();
        let definitions = slash_command_definitions(&enabled);
        assert!(
            definitions
                .iter()
                .any(|(name, _)| name == "prompt-workflow")
        );
        assert!(definitions.iter().any(|(name, _)| name == "run"));
        assert!(definitions.iter().any(|(name, _)| name == "subagents"));
        let disabled = config::ExtensionConfig {
            enable_slash_commands: Some(false),
            ..config::ExtensionConfig::new()
        };
        assert!(slash_command_definitions(&disabled).is_empty());
    }

    #[test]
    fn runtime_trust_fails_closed_on_every_error_but_unknown_method() {
        with_trust_answer(json!({ "error": { "kind": "boom" } }), |ctx| {
            assert_eq!(ctx.project_trusted(), Some(false));
        });
        with_trust_answer(json!({ "error": { "message": "transport" } }), |ctx| {
            assert_eq!(ctx.project_trusted(), Some(false));
        });
        with_trust_answer(json!({ "ok": "yes" }), |ctx| {
            assert_eq!(ctx.project_trusted(), Some(false));
        });
        with_trust_answer(Value::Null, |ctx| {
            assert_eq!(ctx.project_trusted(), Some(false));
        });
        with_trust_answer(json!({ "ok": true }), |ctx| {
            assert_eq!(ctx.project_trusted(), Some(true));
        });
        with_trust_answer(json!({ "ok": false }), |ctx| {
            assert_eq!(ctx.project_trusted(), Some(false));
        });
        with_trust_answer(json!({ "error": { "kind": "unknownMethod" } }), |ctx| {
            assert_eq!(ctx.project_trusted(), None);
        });
    }

    fn unique_cookie() -> usize {
        55000
            + (std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos() as usize
                % 1_000_000)
    }

    fn with_answer(answer: Value, f: impl FnOnce(&HostCallsContext<'_>)) {
        let cookie = unique_cookie();
        scripted()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(cookie, answer);
        let calls = RpiHostCalls {
            call: scripted_host_call,
        };
        let ctx = HostCallsContext {
            calls: &calls,
            cookie,
        };
        f(&ctx);
        scripted()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cookie);
    }

    #[test]
    fn authoritative_session_file_wins_over_newer_dir_file() {
        // A shape-valid, mtime-newer session file sits in the dir — the
        // authoritative ctx.sessionFile must win anyway (FR-D: double-open
        // same cwd, the other instance's file is the mtime-newest).
        let dir = std::env::temp_dir().join(format!("rpi-sub-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let uuid = "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        let newer = dir.join(format!("2026-08-19T12-00-00-000_{uuid}.jsonl"));
        std::fs::write(&newer, "{}").unwrap();
        with_answer(
            json!({ "ok": { "id": "auth-id", "path": "/sessions/auth.jsonl" } }),
            |ctx| {
                let settings = config::SettingsPair {
                    session_dir: Some(dir.to_string_lossy().to_string()),
                    ..Default::default()
                };
                let session = ctx.parent_session(&settings).expect("resolves");
                assert_eq!(session.id, "auth-id");
                assert_eq!(session.file, Some(PathBuf::from("/sessions/auth.jsonl")));
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_file_error_falls_back_to_directory_heuristic() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-fb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let uuid = "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        let file = dir.join(format!("2026-08-19T10-00-00-000_{uuid}.jsonl"));
        std::fs::write(&file, "{}").unwrap();
        with_answer(json!({ "error": { "message": "unknownMethod" } }), |ctx| {
            let settings = config::SettingsPair {
                session_dir: Some(dir.to_string_lossy().to_string()),
                ..Default::default()
            };
            let session = ctx.parent_session(&settings).expect("fallback resolves");
            assert_eq!(session.file.as_deref(), Some(file.as_path()));
            assert_eq!(session.id, uuid);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_file_empty_id_falls_back_with_warn() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-fb2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let uuid = "018f6a1e-4c3b-7abc-8d2e-9f0a1b2c3d4e";
        let file = dir.join(format!("2026-08-19T10-00-00-000_{uuid}.jsonl"));
        std::fs::write(&file, "{}").unwrap();
        with_answer(json!({ "ok": { "id": "", "path": null } }), |ctx| {
            let settings = config::SettingsPair {
                session_dir: Some(dir.to_string_lossy().to_string()),
                ..Default::default()
            };
            let session = ctx.parent_session(&settings).expect("fallback resolves");
            assert_eq!(session.file.as_deref(), Some(file.as_path()));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_memory_session_yields_file_none_with_id() {
        // FR-A R2: ctx.sessionFile answers an id but `path: null` — an
        // in-memory session. `file: None` is what triggers the fork
        // fail-fast downstream.
        with_answer(json!({ "ok": { "id": "mem-id", "path": null } }), |ctx| {
            let session = ctx
                .parent_session(&config::SettingsPair::default())
                .expect("resolves");
            assert_eq!(session.id, "mem-id");
            assert_eq!(session.file, None);
        });
    }

    #[test]
    fn no_session_at_all_yields_none() {
        with_answer(json!({ "error": { "message": "unknownMethod" } }), |ctx| {
            let settings = config::SettingsPair {
                session_dir: Some("/nonexistent-rpi-session-dir".to_string()),
                ..Default::default()
            };
            assert!(ctx.parent_session(&settings).is_none());
        });
    }

    /// M4 (TE-D16 follow-up): a second `rpi_extension_init` — what a
    /// session switch (`/new` //resume`//fork`…) triggers by rebuilding the
    /// extension host — must REBIND the plugin's host channel last-wins.
    /// The pre-M4 `OnceLock` pinned the first channel forever; its session
    /// actions pointed at the disposed session, so `ctx.sessionFile`
    /// answered the empty shape and every post-switch lookup degraded to
    /// the directory heuristic (the exact condition TE-D16 closed over).
    #[test]
    fn second_init_rebinds_state_to_the_new_host_channel() {
        let cookie_a = unique_cookie();
        let cookie_b = unique_cookie();
        {
            let mut answers = scripted().lock().unwrap_or_else(|e| e.into_inner());
            answers.insert(
                cookie_a,
                json!({ "ok": { "id": "SESSION-A", "path": "/tmp/session-a.jsonl" } }),
            );
            answers.insert(
                cookie_b,
                json!({ "ok": { "id": "SESSION-B", "path": "/tmp/session-b.jsonl" } }),
            );
        }
        let build = |cookie: usize| PluginState {
            calls: RpiHostCalls {
                call: scripted_host_call,
            },
            cookie,
            runtime: PluginRuntime::new().expect("plugin runtime"),
            mode: PluginMode::Parent,
        };

        // First host installs; a session switch installs again with the
        // NEW host's cookie.
        adopt_state(build(cookie_a));
        adopt_state(build(cookie_b));

        // The dispatcher's channel is the newest host's: the authoritative
        // parent session resolves through cookie B, not the pinned A.
        let state = current_state().expect("state present after two inits");
        assert_eq!(state.cookie, cookie_b, "last-wins rebind");
        let ctx = HostCallsContext {
            calls: &state.calls,
            cookie: state.cookie,
        };
        let session = ctx
            .parent_session(&config::SettingsPair::default())
            .expect("authoritative session via the new channel");
        assert_eq!(session.id, "SESSION-B");
        assert_eq!(session.file, Some(PathBuf::from("/tmp/session-b.jsonl")));

        // The replaced first state stays retired (runtime alive), not
        // dropped.
        assert_eq!(
            RETIRED_STATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            1,
            "replaced state retired, not dropped"
        );

        // Restore the pristine in-binary state for the other tests.
        *lock_state() = None;
        RETIRED_STATES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut answers = scripted().lock().unwrap_or_else(|e| e.into_inner());
        answers.remove(&cookie_a);
        answers.remove(&cookie_b);
    }
}
