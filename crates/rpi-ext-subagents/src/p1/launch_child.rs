//! Shared per-child launch preparation: the single (P0), parallel, chain and
//! async (TE05) execution paths all resolve a child the same way —
//! timeout/context precedence, fresh/fork session handling, model+thinking
//! chain with fuzzy resolution and scope checks, skill injection, spawn-cap
//! accounting, and the `ForegroundRunInput` assembly (FR-P1-01/02/04/05).
//!
//! Extracted from the P0 single-run path in `tool.rs` (executor
//! `runSingleSubagent` flow, subagent-executor.ts:5450-5700); the single path
//! now routes through here so all four consumers cannot drift.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::agents::discover::{self, AgentConfig, ContextMode};
use crate::agents::skills;
use crate::config::{ExtensionConfig, SettingsPair};
use crate::launch::model::{self, AvailableModel};
use crate::runner::budget;
use crate::runner::foreground::{self, ForegroundRunInput, ForegroundRunResult};
use crate::{ParentSession, PluginRuntime, session_fork};

/// Per-child output override (`normalizeOutputOverride` chain step
/// semantics): a path, disabled, or inherit the agent default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OutputOverride {
    Path(PathBuf),
    Disabled,
    #[default]
    Inherit,
}

/// One child to launch — already agent-resolved with the final task text
/// (chain interpolation and instruction prefixes applied by the caller).
#[derive(Debug, Clone, Default)]
pub struct ChildSpec {
    pub agent_name: String,
    pub task: String,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub context: Option<ContextMode>,
    /// #1303 `context: "profile"`: use the agent's declared
    /// `defaultContext` instead of the call-level default — escapes a
    /// top-level `context` inherited by every task/step.
    pub context_profile: bool,
    pub cwd: Option<PathBuf>,
    pub output: OutputOverride,
    /// S11/S42: a resumed run's recorded output path. It is an *inherited*
    /// output (upstream `inheritedOutputPath`), not a call-level
    /// `params.output`: the new run writes a suffixed file and never
    /// overwrites the original report.
    pub inherited_output: Option<PathBuf>,
    /// #1305 call/step-level `outputMode`: inline | file-only (defaults
    /// through to the agent's own `outputMode`, then "inline").
    pub output_mode: Option<String>,
    pub timeout_ms: Option<u64>,
    pub child_index: u32,
    /// Explicit skill list (chain step `skill`); `None` inherits agent skills.
    pub skills: Option<Vec<String>>,
    /// Resume: launch the child against an existing session file
    /// (`--session <file>`, FR-P1-04 resume semantics).
    pub session_file: Option<PathBuf>,
    /// Steer inbox dir (FR-P1-04): background children poll it for injected
    /// messages; `None` clears the env (foreground runs).
    pub steer_inbox: Option<PathBuf>,
    /// Acceptance gate command (FR-P1-09): runs host-side after the child;
    /// a failing gate fails the run. Inferred gates only record.
    pub gate: Option<String>,
    /// Budget payloads inherited from the top-level call (FR-P1-09).
    pub turn_budget: Option<Value>,
    pub tool_budget: Option<Value>,
    /// S17: outputSchema for this child (validated raw structured_output).
    pub output_schema: Option<Value>,
    /// Skill resolution fallback cwd (chain scratch dir); defaults to base.
    pub skill_fallback_cwd: Option<PathBuf>,
    /// Extra cwd for skill resolution when the chain dir differs.
    pub skill_primary_cwd: Option<PathBuf>,
    /// V110-04 R110-S17 (#3324/#3335, v0.90.0): the launch label — a short
    /// name for this run that names the child session, its status/Fleet row
    /// and the `description` of the lifecycle/async-started events. Direct
    /// launches and `args.tasks[]` items may carry it; chain steps may not
    /// (upstream `runs.run` is the only script-side carrier, and the
    /// structured chain has no label field).
    pub label: Option<String>,
}

/// `launchLabel` (subagent-executor.ts:3640-3643 @ f8248a7d): a trimmed
/// non-empty string is the label; a non-string is ignored. Bounds follow the
/// schema (`schemas.ts:301`: 1..=80 chars) — callers that validate report
/// [`label_bounds_error`] for an out-of-range string.
pub fn launch_label(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
}

/// The schema bound error for a label longer than 80 chars (`schemas.ts:301`
/// `maxLength: 80`); an absent label is fine (an all-blank string already
/// trims to `None` in [`launch_label`], as upstream `launchLabel` does).
pub fn label_bounds_error(label: Option<&str>) -> Result<(), String> {
    if label.is_some_and(|label| label.chars().count() > 80) {
        return Err("label must be a string of 1 to 80 characters.".to_string());
    }
    Ok(())
}

/// `agentRunDescription` (agents.ts:373-375 @ f8248a7d, #3336): what a run is
/// called in lifecycle events — its launch label, else the agent's trimmed
/// description, else the agent name.
pub fn agent_run_description(
    agent_name: &str,
    agent: Option<&discover::AgentConfig>,
    label: Option<&str>,
) -> String {
    if let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) {
        return label.to_string();
    }
    agent
        .map(|agent| agent.description.trim())
        .filter(|description| !description.is_empty())
        .unwrap_or(agent_name)
        .to_string()
}

impl ChildSpec {
    /// Single-run spec from raw tool params (`{agent, task, ...}`).
    pub fn from_params(object: &serde_json::Map<String, Value>) -> Self {
        let output = match object.get("output") {
            Some(Value::Bool(false)) => OutputOverride::Disabled,
            Some(Value::String(path)) if !path.trim().is_empty() => {
                OutputOverride::Path(crate::paths::expand_tilde_and_resolve(path))
            }
            _ => OutputOverride::Inherit,
        };
        Self {
            agent_name: object
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            task: object
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            model: object
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            thinking: object
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            context: match object.get("context").and_then(Value::as_str) {
                Some("fork") => Some(ContextMode::Fork),
                Some("fresh") => Some(ContextMode::Fresh),
                Some("profile") => None,
                Some(_) => Some(ContextMode::Fresh),
                None => None,
            },
            context_profile: object.get("context").and_then(Value::as_str) == Some("profile"),
            cwd: object
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(crate::paths::expand_tilde_and_resolve),
            output,
            inherited_output: object
                .get("inheritedOutput")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .map(crate::paths::expand_tilde_and_resolve),
            output_mode: match object.get("outputMode").and_then(Value::as_str) {
                Some("inline") | Some("file-only") => object
                    .get("outputMode")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            },
            timeout_ms: resolve_call_timeout(object),
            child_index: 0,
            skills: None,
            gate: object
                .get("gate")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
            turn_budget: object.get("turnBudget").cloned(),
            tool_budget: object.get("toolBudget").cloned(),
            output_schema: crate::structured_output::parse_call_schema(object.get("outputSchema")),
            session_file: object
                .get("sessionFile")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from),
            steer_inbox: None,
            skill_fallback_cwd: None,
            skill_primary_cwd: None,
            label: launch_label(object.get("label")),
        }
    }
}

/// `resolveForegroundTimeout` call-level values (aliases must agree).
fn resolve_call_timeout(object: &serde_json::Map<String, Value>) -> Option<u64> {
    let as_positive = |value: Option<&Value>| -> Option<u64> {
        match value {
            Some(Value::Number(n)) if n.is_u64() && n.as_u64().unwrap_or(0) > 0 => n.as_u64(),
            _ => None,
        }
    };
    let timeout = as_positive(object.get("timeoutMs"));
    let max_runtime = as_positive(object.get("maxRuntimeMs"));
    timeout.or(max_runtime)
}

/// Acceptance ledger per child run (FR-P1-09) — keyed by (run id, child
/// index) so parallel children never clobber each other; the details
/// assembly drains it.
pub static GATE_LEDGER: Mutex<BTreeMap<(String, u32), Value>> = Mutex::new(BTreeMap::new());

/// `getSubagentSessionRoot` fallback (extension/index.ts:224-231): no parent
/// session → a fresh temp directory. 0700 like upstream `mkdtempSync` — the
/// child session transcripts are private.
fn mkdtemp_session_root() -> PathBuf {
    let base = crate::paths::temp_dir().join("rpi-subagent-session-");
    let base = base.to_string_lossy().to_string();
    for _ in 0..32 {
        let candidate = format!("{base}{}", budget::random_run_id());
        let path = PathBuf::from(&candidate);
        if crate::paths::create_private_dir_all(&path).is_ok() && path.is_dir() {
            return path;
        }
    }
    PathBuf::from(format!("{base}{}", std::process::id()))
}

/// Everything the composite runners share for one delegation call.
#[derive(Clone)]
pub struct RunCtx {
    pub settings: SettingsPair,
    pub config: ExtensionConfig,
    pub base_cwd: PathBuf,
    /// Authoritative parent session identity (V13-02, ADR-0022); `file` is
    /// `None` only for a not-yet-persisted in-memory parent.
    pub parent_session: Option<ParentSession>,
    pub parent_session_file: Option<PathBuf>,
    /// Parent session id (authoritative `ctx.sessionFile.id`, fallback =
    /// uuidv7 tail of the fallback file stem).
    pub parent_session_id: Option<String>,
    pub parent_model: Option<String>,
    /// Parent session's project-trust decision (#2570); `None` when the host
    /// cannot answer (children keep the trusted default).
    pub project_trusted: Option<bool>,
    pub registry: Vec<AvailableModel>,
    /// Host tool names from `getAllTools` (R7.1.4.3 / #2034): `Ok` = the
    /// authoritative host set (possibly empty), `Err(reason)` = the host
    /// call failed (the pre-spawn gate fails closed on that). Captured once
    /// per delegation call alongside the model registry.
    pub host_builtin_tool_names: Result<Vec<String>, String>,
    /// One id per delegation call; parallel/chain children share it so the
    /// `maxSubagentSpawnsPerRun` cap counts the composite, not per child.
    pub run_id: String,
    /// Top-level defaults children inherit when the child spec omits them.
    pub top_model: Option<String>,
    pub top_thinking: Option<String>,
    pub top_context: Option<ContextMode>,
    pub top_timeout_ms: Option<u64>,
    pub top_turn_budget: Option<Value>,
    pub top_tool_budget: Option<Value>,
    pub usage_budget: Option<Value>,
    pub artifacts_dir: Option<PathBuf>,
    pub session_root: PathBuf,
    /// True when `session_root` is the per-run derived directory (unique to
    /// this `run_id`), false for an explicit `sessionDir`/`defaultSessionDir`
    /// shared by every run.
    pub session_root_is_derived: bool,
    /// Streaming frame sink (TE09 FR-A): foreground dispatches install the
    /// toolUpdate seam here; parallel/async paths leave it None (upstream
    /// wraps only the single and chain foreground flows).
    pub frame_sink: Option<crate::runner::foreground::StreamFrameSink>,
    /// Step activity projection (TE09 FR-C): async runs install a sink that
    /// mirrors currentTool/currentPath into the run status document.
    pub step_status: Option<crate::runner::foreground::StepStatusSink>,
    /// Resolved control config (global `config.control` + per-call override).
    pub control: crate::runner::control::ResolvedControlConfig,
    /// Control-event sink (async status/notices); foreground single runs use
    /// the stream frame's `controlEvents` instead.
    pub control_sink: Option<crate::runner::foreground::ControlEventSink>,
    /// Abort probe for the dispatch this context serves (see
    /// [`crate::runner::foreground::AbortProbe`]); `None` when there is no
    /// host channel or the context outlives its dispatch (async runs).
    pub abort_probe: Option<crate::runner::foreground::AbortProbe>,
    /// V19-03 S13: approval seam for workflow child launches; survives the
    /// async ctx clone (permission handlers must see background children).
    pub approval: Option<crate::ApprovalSeam>,
    /// V19-03 S11: `requireLauncher` for a top-level single launch.
    pub required_launcher: Option<crate::recovery::RequiredLauncher>,
    /// V19-03 S11: trusted-record launcher for a resume (`Some(None)` =
    /// explicitly unwrapped). `None` = a fresh launch uses the agent field.
    pub resume_launcher: Option<Option<crate::recovery::LauncherRecord>>,
    /// True for async background runs: child launches write the trusted
    /// recovery record.
    pub async_recovery: bool,
    /// #55 intercom detach context: Some only on the sync single dispatch
    /// (the blocking face) — a child's blocking `contact_supervisor` ask
    /// detaches the run instead of deadlocking the dispatch. Async paths
    /// clear it (`clone_ctx_for_async`) — their idle parent wakes through
    /// the fleet-loop ask delivery instead.
    pub detach_ctx: Option<crate::runner::foreground::IntercomDetachContext>,
    /// V110-04 R110-S18: host event-bus channel of the foreground dispatch.
    /// Each child announces `started` and its terminal phase on
    /// `task:subagent:lifecycle`; async paths clear it (background children
    /// announce through `subagent:async-started` instead).
    pub lifecycle_calls: Option<crate::AsyncHostCalls>,
}

/// V110-04 R110-S18 (#3318, `emitForegroundLifecycle` subagent-executor.ts
/// :1186-1194 @ f8248a7d): the foreground lifecycle phase of one child run,
/// emitted on the host event bus (`EVENT_TASK_SUBAGENT_LIFECYCLE`,
/// `task:subagent:lifecycle`). The payload carries the rpi-documented shape
/// (`{type, phase, runId, agent, description}`, rpi-ext-host `types.rs`) plus
/// the upstream field aliases host apps written against pi-subagents read
/// (`id`, `status`, `mode: "foreground"`, `success` on terminal phases).
/// `description` is the launch label, else the agent description, else the
/// agent name — never the task prompt. Never fails the run: a missing
/// channel or a failed emit is a no-op.
pub(crate) fn emit_lifecycle(
    calls: Option<&crate::AsyncHostCalls>,
    phase: &str,
    run_id: &str,
    agent: &str,
    description: &str,
) {
    let Some(calls) = calls else {
        return;
    };
    let success = match phase {
        "completed" | "failed" => Some(phase == "completed"),
        _ => None,
    };
    let mut data = json!({
        "type": rpi_ext_host::types::EVENT_TASK_SUBAGENT_LIFECYCLE,
        "phase": phase,
        "runId": run_id,
        "agent": agent,
        "description": description,
        // Upstream aliases (types.ts:2521-2530 @ f8248a7d).
        "id": run_id,
        "status": phase,
        "mode": "foreground",
    });
    if let Some(success) = success {
        data["success"] = json!(success);
    }
    let _ = crate::host_call_static(
        calls,
        "events.emit",
        json!({ "channel": rpi_ext_host::types::EVENT_TASK_SUBAGENT_LIFECYCLE, "data": data }),
    );
}

/// The terminal lifecycle phase of a finished child (`foregroundLifecycleStatus`
/// / `foregroundExecutionStatus`, subagent-executor.ts:1176-1182 @ f8248a7d):
/// a user abort (stop/interrupt) is `aborted`; a clean exit is `completed`;
/// timeouts, stream errors and non-zero exits are `failed`.
fn lifecycle_phase(result: &ForegroundRunResult) -> &'static str {
    if result.error.as_deref() == Some(foreground::ABORTED_BY_USER_ERROR) {
        return "aborted";
    }
    if result.exit_code == 0 {
        "completed"
    } else {
        "failed"
    }
}

impl RunCtx {
    /// Gather host-facing context once per delegation call.
    pub fn from_host(
        host: &dyn crate::HostContext,
        object: &serde_json::Map<String, Value>,
        config: ExtensionConfig,
    ) -> Result<Self, String> {
        crate::recovery::validate_require_launcher_shape(object)?;
        let required_launcher = object
            .get("requireLauncher")
            .map(crate::recovery::RequiredLauncher::parse)
            .transpose()?;
        let resume_context = crate::recovery::resume_context();
        let resume_launcher = resume_context
            .as_ref()
            .and_then(|context| context.launcher.clone());
        let parent_model = host.parent_model();
        let settings = crate::config::read_settings_pair_trusted(
            &host.cwd(),
            host.project_trusted() != Some(false),
        )?
        .with_provider(
            parent_model
                .as_deref()
                .and_then(|model| model.split('/').next()),
        );
        let parent_session = host.parent_session(&settings);
        let parent_session_file = parent_session
            .as_ref()
            .and_then(|session| session.file.clone());
        let parent_session_id = parent_session.as_ref().map(|session| session.id.clone());
        let effective_cwd = object
            .get("cwd")
            .and_then(Value::as_str)
            .map(crate::paths::expand_tilde_and_resolve)
            .unwrap_or_else(|| host.cwd());
        let run_id = budget::random_run_id();
        let session_root = match object.get("sessionDir").and_then(Value::as_str) {
            Some(dir) => crate::paths::expand_tilde_and_resolve(dir),
            None => match &config.default_session_dir {
                Some(dir) => crate::paths::expand_tilde_and_resolve(dir),
                None => parent_session_file
                    .as_ref()
                    .map(|file| {
                        file.parent()
                            .unwrap_or(&effective_cwd)
                            .join(file.file_stem().unwrap_or_default())
                    })
                    .unwrap_or_else(mkdtemp_session_root),
            },
        };
        let session_root_is_derived =
            object.get("sessionDir").is_none() && config.default_session_dir.is_none();
        let session_root = if session_root_is_derived {
            session_root.join(&run_id)
        } else {
            session_root
        };
        let artifacts_enabled = object.get("artifacts") != Some(&Value::Bool(false));
        let preference =
            crate::artifacts::ArtifactDirPreference::parse(Some(config.artifact_dir_preference()))
                .unwrap_or(crate::artifacts::ArtifactDirPreference::Project);
        let artifacts_dir = artifacts_enabled.then(|| {
            crate::artifacts::get_artifacts_dir(
                parent_session_file.as_deref(),
                Some(&effective_cwd),
                preference,
            )
        });
        let control =
            crate::runner::control::resolve(config.control.as_ref(), object.get("control"));
        Ok(Self {
            top_model: object
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            top_thinking: object
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            top_context: match object.get("context").and_then(Value::as_str) {
                Some("fork") => Some(ContextMode::Fork),
                Some("fresh") => Some(ContextMode::Fresh),
                Some(_) => Some(ContextMode::Fresh),
                None => None,
            },
            top_timeout_ms: resolve_call_timeout(object),
            top_turn_budget: object.get("turnBudget").cloned(),
            top_tool_budget: object.get("toolBudget").cloned(),
            usage_budget: object.get("usageBudget").cloned(),
            settings,
            config,
            base_cwd: effective_cwd,
            parent_session,
            parent_session_file,
            parent_session_id,
            parent_model,
            project_trusted: host.project_trusted(),
            registry: host.scoped_models(),
            host_builtin_tool_names: host.host_tool_names(),
            run_id,
            artifacts_dir,
            session_root,
            session_root_is_derived,
            // Streaming sinks are per-dispatch concerns: the tool layer
            // installs them on the assembled ctx (None here keeps the
            // non-streaming default for every other constructor caller).
            frame_sink: None,
            step_status: None,
            control,
            control_sink: None,
            abort_probe: None,
            approval: host.approval_seam(),
            required_launcher,
            resume_launcher,
            async_recovery: false,
            detach_ctx: None,
            lifecycle_calls: None,
        })
    }

    /// Discover agents in both scopes for the effective cwd.
    pub fn discover(&self, scope: &str) -> Result<Vec<AgentConfig>, String> {
        discover::discover_agents_trusted(
            &self.base_cwd,
            scope,
            &self.settings,
            None,
            self.project_trusted.unwrap_or(true),
        )
    }
}

/// `deriveChildSessionName` (#1615, child-session-name.ts @ f8248a7d):
/// `agent: <excerpt>` where the excerpt is `previewDisplayText(source, 60)`
/// and the source is the launch label when present (V110-04 R110-S14/S17,
/// #3315/#3335), else the task; the whole name caps at 80. `None` only when
/// every input is empty.
fn derive_child_session_name(agent: &str, task: &str, label: Option<&str>) -> Option<String> {
    let agent = agent.trim();
    let trimmed_label = label.map(str::trim).unwrap_or_default();
    let excerpt_source = if !trimmed_label.is_empty() {
        trimmed_label
    } else {
        task.trim()
    };
    let excerpt = if excerpt_source.is_empty() {
        String::new()
    } else {
        crate::runner::display::preview_display_text(excerpt_source, 60)
    };
    let base = if !agent.is_empty() && !excerpt.is_empty() {
        format!("{agent}: {excerpt}")
    } else if !agent.is_empty() {
        agent.to_string()
    } else {
        excerpt
    };
    if base.is_empty() {
        return None;
    }
    Some(crate::runner::display::preview_display_text(&base, 80))
}

/// Outcome of one child launch.
pub struct ChildOutcome {
    pub agent_name: String,
    pub context: ContextMode,
    pub result: ForegroundRunResult,
    pub saved_output_path: Option<PathBuf>,
    /// #2302 tool-budget terminal state: attached when the child reported a
    /// hard-block reason generated for this run's budget (exact-message
    /// match); `toolCount` floors at `hard + 1` so blocks before execution
    /// start still read past-hard.
    pub tool_budget: Option<Value>,
    /// #1615 child display name (`deriveChildSessionName`): threaded into
    /// the run status steps and result payloads.
    pub session_name: Option<String>,
    /// Effective output mode (#1305): "inline" | "file-only".
    pub output_mode: &'static str,
}

/// Outcome of the fork attempt (ADR-0026 decision 1, TE18 FR-G): either a
/// usable fork branch, or the structured reason the run degraded to fresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkOutcome {
    Forked(PathBuf),
    Degraded(String),
}

/// Attempt a fork branch for one child, mapping every unusable path to a
/// degradation reason (never `Err`): the in-memory parent (V13-02 FR-A R2
/// wording), the missing parent session, and `create_fork_session` failures
/// (upstream #1137 keeps explicit `context: "fork"` fail-fast for the
/// in-memory/missing-parent cases; ADR-0026 broadened degradation to every
/// path — the e2e scenario-2 expectation change is registered under G2).
/// Root of this run's fork copies (V19-03 S42, #3232).
///
/// Derived roots mirror upstream `fork-context.ts:184-205`: the copy lives
/// under `<parent session dir>/<parent stem>/forks/<run id>/`, never loose
/// next to the parent session file (Pi's non-recursive `-c` discovery would
/// pick a still-running child over the conversation the user left) and never
/// next to the `run-N/` result dirs. An explicit `sessionDir` is a user-owned
/// root, so it keeps the copies but keys them by run id — two fork runs must
/// never share one `fork.jsonl`. The `cleanupDays` sweep in `artifacts.rs`
/// only walks the derived layout (plugin-owned), never a user root.
pub fn fork_session_root(ctx: &RunCtx) -> PathBuf {
    let base = if ctx.session_root_is_derived {
        ctx.session_root
            .parent()
            .map(|parent| parent.join("forks"))
            .unwrap_or_else(|| ctx.session_root.join("forks"))
    } else {
        ctx.session_root.clone()
    };
    base.join(&ctx.run_id)
}

/// Predictable branch file for one fork child inside [`fork_session_root`].
pub fn fork_session_file(ctx: &RunCtx, child_index: u32) -> PathBuf {
    let root = fork_session_root(ctx);
    if child_index == 0 {
        root.join("fork.jsonl")
    } else {
        root.join(format!("fork-{child_index}.jsonl"))
    }
}

pub fn try_fork_session(ctx: &RunCtx, branch_file: &Path, effective_cwd: &Path) -> ForkOutcome {
    if let Some(parent) = &ctx.parent_session
        && parent.file.is_none()
    {
        return ForkOutcome::Degraded(
            "parent session is in-memory and not yet persisted to disk".to_string(),
        );
    }
    match session_fork::create_fork_session(
        ctx.parent_session_file.as_deref(),
        branch_file,
        effective_cwd,
    ) {
        Ok(resolution) => ForkOutcome::Forked(resolution.session_file),
        Err(error) => {
            ForkOutcome::Degraded(format!("failed to create forked subagent session: {error}"))
        }
    }
}

/// Project-tree prompt overlays (agent memory + refinement guidance).
/// An untrusted project contributes none of these: the management path
/// already refuses to read/write refinements there, and the launch path must
/// match it instead of failing open.
fn project_prompt_overlays(
    ctx: &RunCtx,
    agent: &AgentConfig,
    effective_cwd: &std::path::Path,
) -> Vec<String> {
    let mut overlays = Vec::new();
    let project_memory_allowed = ctx.project_trusted != Some(false)
        || agent
            .memory
            .as_ref()
            .is_some_and(|memory| memory.scope == "user");
    if let Some(memory) = &agent.memory
        && project_memory_allowed
        && let Some(dir) = memory.resolve_dir(effective_cwd, &agent.name)
        && let Some(text) = discover::read_agent_memory_file(&dir)
    {
        let writable = agent
            .tools
            .as_ref()
            .map(|tools| {
                tools
                    .iter()
                    .any(|t| matches!(t.as_str(), "edit" | "write" | "bash"))
            })
            .unwrap_or(false);
        overlays.push(discover::build_agent_memory_injection(&text, writable));
    }
    if ctx.project_trusted != Some(false)
        && let Some(overlay) = crate::actions::agent_refinement_overlay(effective_cwd, &agent.name)
    {
        overlays.push(overlay);
    }
    overlays
}

/// Launch one child to completion (foreground, with model fallback chain).
/// Synchronous entry for the single-run path (host dispatch thread).
/// Serialize the synchronous approval host calls: parallel/chain children
/// run concurrently on the plugin runtime, and the native host-call
/// trampoline is not reentrant.
static APPROVAL_LOCK: Mutex<()> = Mutex::new(());

/// V19-03 S13/S46: offer one workflow child launch to the session's
/// `tool_call` handler chain before any process/file action. `Ok(())` keeps
/// the child (possibly with a handler-rewritten task); `Err` is the refusal
/// reason and the caller must not launch it.
pub fn approve_workflow_child(
    ctx: &RunCtx,
    spec: &mut ChildSpec,
    key: &str,
    workflow_identity: Option<&str>,
    agent: Option<&AgentConfig>,
) -> Result<(), String> {
    let Some(seam) = &ctx.approval else {
        return Ok(());
    };
    let cwd = spec.cwd.clone().unwrap_or_else(|| ctx.base_cwd.clone());
    let mut args = json!({
        "workflowRunId": ctx.run_id,
        "key": key,
        "agent": spec.agent_name,
        "task": spec.task,
        "cwd": cwd.to_string_lossy(),
        "async": false,
    });
    if let Some(model) = &spec.model {
        args["model"] = json!(model);
    }
    if let Some(identity) = workflow_identity {
        args["workflow"] = json!(identity);
    }
    if let Some(gate) = spec.gate.as_deref().filter(|gate| !gate.trim().is_empty()) {
        args["commands"] = json!([{
            "command": gate,
            "cwd": cwd.to_string_lossy(),
        }]);
    }
    // The permission handler must see the path the child will actually
    // write: a call-level output wins, otherwise the agent's default output
    // (with the resume suffix applied) is the effective path (R19-S13).
    let output_path = resolved_output_path(
        spec,
        agent.and_then(|agent| agent.output.as_deref()),
        &ctx.run_id,
    );
    if let Some(path) = output_path {
        args["output"] = json!(path.to_string_lossy());
    }
    let approval = {
        let _guard = APPROVAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        seam("subagent_launch", args)?
    };
    if approval.get("block").and_then(Value::as_bool) == Some(true) {
        let reason = approval
            .get("reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or("the subagent_launch call was refused");
        return Err(format!(
            "Workflow child '{key}' was not started: the subagent_launch call was refused: {reason}"
        ));
    }
    // S46: handlers may rewrite `task`; apply it only to a non-resume child
    // and re-run the existing non-empty task validation.
    if spec.session_file.is_none()
        && let Some(task) = approval
            .get("input")
            .and_then(|input| input.get("task"))
            .and_then(Value::as_str)
    {
        if task.trim().is_empty() {
            return Err(format!(
                "Workflow child '{key}' was not started: the subagent_launch task was rewritten to an empty value."
            ));
        }
        spec.task = task.to_string();
    }
    Ok(())
}

pub fn run_child(
    spec: &ChildSpec,
    agent: &AgentConfig,
    ctx: &RunCtx,
    runtime: &PluginRuntime,
) -> Result<ChildOutcome, String> {
    runtime.block_on(run_child_async(spec, agent, ctx))
}
/// Async core shared by every execution path (single / parallel / chain /
/// background). Callers on the host dispatch thread wrap this with
/// `PluginRuntime::block_on`; parallel children call it directly inside one
/// runtime `block_on` — never nest `block_on` on the same runtime.
/// Fanout authorization predicate (#1587, child-tool-plan.ts:329-333):
/// the explicit `tools` allowlist naming `subagent`, OR
/// `allowNestedSubagents: true` while `excludeTools` does not name it.
/// Shared by the child-argv check below and the dispatch-time budget
/// preflight in `tool.rs` (TE18 independent tracking item 1 closure,
/// v0.1.4 M7: the misconfiguration must fail BEFORE the session spawn
/// budget is reserved, not after).
pub fn agent_authorizes_nested_fanout(agent: &crate::agents::discover::AgentConfig) -> bool {
    agent
        .tools
        .as_ref()
        .is_some_and(|tools| tools.iter().any(|t| t == "subagent"))
        || (agent.allow_nested_subagents == Some(true)
            && !agent.exclude_tools.iter().any(|t| t == "subagent"))
}

/// The fanout self-extension precondition error (single source for the
/// dispatch-time preflight and the in-depth child-argv check).
pub fn self_extension_missing_error() -> String {
    "This agent authorizes nested subagents (tools includes \"subagent\") but the subagents extension library path could not be resolved for child injection. Set RPI_SUBAGENT_EXTENSION_PATH to the installed librpi_ext_subagents shared library.".to_string()
}

/// Dispatch-time preflight (TE18 independent tracking item 1 closure,
/// v0.1.4 M7): when the self-extension path cannot be resolved and any
/// referenced agent authorizes nested fanout, reject the run BEFORE the
/// session spawn budget is reserved — previously each attempt burned
/// budget before failing in the child-argv builder, so a missing
/// `RPI_SUBAGENT_EXTENSION_PATH` eventually surfaced as budget exhaustion
/// instead of the actionable config error. Unknown agent names are left to
/// their own existing failure paths.
pub fn preflight_self_extension(
    agent_names: &[String],
    agents: &[crate::agents::discover::AgentConfig],
    self_extension: Option<&std::path::Path>,
) -> Option<String> {
    if self_extension.is_some() {
        return None;
    }
    for name in agent_names {
        if let Ok(Some(agent)) = crate::agents::discover::resolve_agent_name(agents, name)
            && agent_authorizes_nested_fanout(agent)
        {
            return Some(self_extension_missing_error());
        }
    }
    None
}

/// R110-S07 (#3275): remove an earlier report at the declared output path
/// once the child has started. `Ok`/`NotFound` → no warning; any other
/// failure yields the upstream `Output file error: <path>\n<error>` text.
fn remove_earlier_output_file(output_path: Option<&Path>) -> Option<String> {
    let path = output_path?;
    match std::fs::remove_file(path) {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => Some(format!("Output file error: {}\n{error}", path.display())),
    }
}

/// `<dir>/<name>.<suffix><ext>` next to `output_path`, with `.md` when it has
/// no extension (`suffixedOutputPath`, subagent-executor.ts:3737-3740).
/// Effective output path for a child: call-level `output` wins; a resumed
/// run's recorded output is inherited and gets the new run id suffix so the
/// original report is never overwritten; otherwise the agent default applies.
pub(crate) fn resolved_output_path(
    spec: &ChildSpec,
    agent_output: Option<&str>,
    run_id: &str,
) -> Option<std::path::PathBuf> {
    match &spec.output {
        OutputOverride::Path(path) => Some(path.clone()),
        OutputOverride::Disabled => None,
        OutputOverride::Inherit => spec
            .inherited_output
            .clone()
            .or_else(|| agent_output.map(crate::paths::expand_tilde_and_resolve))
            .map(|path| {
                if spec.session_file.is_some() {
                    suffixed_output_path(&path, &run_id.chars().take(8).collect::<String>())
                } else {
                    path
                }
            }),
    }
}

/// TE-D57 completion (execution.ts:1650-1654): the requested report a
/// timeout's recovery summary can observe — a `file-only` run's output file
/// with its pre-launch snapshot (`captureSingleOutputSnapshot`,
/// execution.ts:1989), else the structured-output contract; `None` for an
/// inline run without a schema.
fn requested_report(
    output_mode: &str,
    output_path: Option<&Path>,
    output_schema: Option<&Value>,
) -> Option<crate::p1::mutation_evidence::RequestedReport> {
    // `outputMode === "file-only" && options.outputPath`, else `structuredOutput`:
    // a `file-only` run without a path is refused before this point.
    if output_mode == "file-only"
        && let Some(path) = output_path
    {
        return Some(crate::p1::mutation_evidence::RequestedReport::OutputFile {
            path: path.to_path_buf(),
            before: Some(crate::p1::mutation_evidence::capture_single_output_snapshot(path)),
        });
    }
    output_schema.map(|_| crate::p1::mutation_evidence::RequestedReport::StructuredOutput)
}

fn suffixed_output_path(output_path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let stem = output_path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("output");
    let extension = output_path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|extension| !extension.is_empty())
        .unwrap_or("md");
    output_path.with_file_name(format!("{stem}.{suffix}.{extension}"))
}

pub async fn run_child_async(
    spec: &ChildSpec,
    agent: &AgentConfig,
    ctx: &RunCtx,
) -> Result<ChildOutcome, String> {
    // #2302: the effective tool budget validates at admission with the
    // upstream error texts (spec override > top-level call param).
    let effective_tool_budget = crate::p1::tool_budget::validate_tool_budget_config(
        spec.tool_budget.as_ref().or(ctx.top_tool_budget.as_ref()),
        "toolBudget",
    )?;

    // #2338 descendant agent allowlists: the ceiling this session runs under
    // (inherited via env) gates every launch; it can only be narrowed.
    if let Some(ceiling) = crate::launch::args::DescendantAllowlist::from_env()
        && !ceiling.allows(&agent.name)
    {
        return Err(ceiling.restriction_message(&agent.name));
    }
    // Timeout chain: child override > top-level call > agent frontmatter >
    // config > 30min.
    let timeout = spec
        .timeout_ms
        .or(ctx.top_timeout_ms)
        .or(agent.default_timeout_ms)
        .or_else(|| ctx.config.resolve_default_timeout_ms())
        .or(Some(foreground::DEFAULT_FOREGROUND_TIMEOUT_MS));

    // Context policy: child > top-level > agent default (unknown → fresh).
    let mut context = if spec.context_profile {
        // #1303 `context: "profile"`: the agent's declared `defaultContext`
        // wins over the call-level default (top_context) — the per-step
        // escape from a global context default.
        agent.default_context.unwrap_or(ContextMode::Fresh)
    } else {
        spec.context
            .or(ctx.top_context)
            .or(agent.default_context)
            .unwrap_or(ContextMode::Fresh)
    };

    let effective_cwd = spec.cwd.clone().unwrap_or_else(|| ctx.base_cwd.clone());

    // V19-03 S11: resolve the runner launcher before any process/file action
    // and enforce `requireLauncher` (name + exact definition digest).
    let (resume_launcher, resume_launcher_explicit) = match &ctx.resume_launcher {
        Some(recorded) => (recorded.as_ref(), true),
        None => (None, false),
    };
    let launcher = crate::recovery::resolve_launcher(
        &ctx.config,
        agent,
        resume_launcher,
        resume_launcher_explicit,
    )?;
    if let Some(required) = &ctx.required_launcher {
        crate::recovery::check_required_launcher(
            agent,
            launcher.as_ref().map(|(record, _)| record),
            required,
        )?;
    }

    // Fresh session dir / fork branch file are per child (executor 5929-5966:
    // explicit roots verbatim, derived roots get runId/<child>).
    // Resume overrides the session file regardless of context resolution.
    let (session_file, thinking_override) = if let Some(resume_file) = &spec.session_file {
        (Some(resume_file.clone()), None)
    } else if context == ContextMode::Fork {
        // ADR-0026 decision 1 (TE18 FR-G, upstream #1137): every fork-unusable
        // path degrades to `fresh` with a structured warning instead of
        // failing the run — covering the in-memory parent (V13-02 FR-A R2),
        // the missing parent session, and `create_fork_session` failures.
        // The effective mode is reflected in the result's `context` field.
        let branch_file = fork_session_file(ctx, spec.child_index);
        match try_fork_session(ctx, &branch_file, &effective_cwd) {
            ForkOutcome::Forked(file) => (Some(file), None),
            ForkOutcome::Degraded(reason) => {
                tracing::warn!(
                    reason = %reason,
                    "fork context unavailable; degraded subagent to fresh (ADR-0026)"
                );
                context = ContextMode::Fresh;
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    let session_dir = (context != ContextMode::Fork).then(|| {
        if ctx.session_root == ctx.base_cwd {
            // Explicit roots are used verbatim; children still get distinct
            // session files via rpi's own session-dir behavior (same as P0).
            ctx.session_root.clone()
        } else {
            ctx.session_root.join(format!("run-{}", spec.child_index))
        }
    });

    // Model chain (FR-P1-05): child override > top-level > agent > parent,
    // fuzzy-resolved; fallback candidates built from the resolved primary.
    let parent_ref = ctx.parent_model.as_deref().and_then(|m| {
        let (provider, id) = m.split_once('/')?;
        Some((provider, id))
    });
    let registry_ref: Option<&[AvailableModel]> =
        (!ctx.registry.is_empty()).then_some(&ctx.registry[..]);
    // #2538: the parent session's scoped-model snapshot (`ctx.scopedModels`)
    // backs the `scoped` modelScope token; an empty snapshot degrades it to
    // `inherit` (model-scope.ts @ b6bda32f).
    let scoped_model_ids: Vec<String> = ctx
        .registry
        .iter()
        .map(|entry| entry.full_id.clone())
        .collect();
    // R7.1.4.4 (TE18 FR-D): an empty `ctx.scopedModels` registry is NOT
    // "no usable models" — model strings pass through verbatim and fuzzy
    // resolution is explicitly skipped. The branch must stay visible in
    // diagnostics so a later regression to silent passthrough is caught.
    if let Some(diagnostic) = model::registry_unavailable_diagnostic(
        spec.model.is_some() || ctx.top_model.is_some() || agent.model.is_some(),
    ) {
        tracing::warn!(diagnostic, "subagent model resolution degraded");
    }
    // Model origin (upstream `resolveModelOrigin`, model-fallback.ts:437-450
    // @ 0fc0eebb): explicit call param > parent-inherited > agent-configured.
    // Decides where the required (fail-closed, #1093) check applies.
    let explicit_model = spec.model.as_deref().or(ctx.top_model.as_deref());
    let model_origin =
        model::resolve_model_origin(explicit_model, agent.model.as_deref(), parent_ref);
    // #1393 (execution.ts:1798): the agent's provider (settings
    // `subagents.defaultProvider` fill or builtin override) outranks the
    // parent session's provider as the preferred resolution provider.
    let preferred_provider = agent
        .model_provider
        .as_deref()
        .or_else(|| parent_ref.map(|(provider, _)| provider));
    let scope = ctx.settings.model_scope.as_ref();
    // resolve_effective_subagent_model and build_model_candidates can both
    // enforce the same resolved rules (the Configured origin); dedupe the
    // log lines so one model does not warn twice (round-2 review note).
    let warned = std::sync::Mutex::new(std::collections::HashSet::new());
    let mut warn_sink = |violation: &model::ModelScopeViolation| {
        let fresh = warned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(violation.message.clone());
        if fresh {
            tracing::warn!(violation = %violation.message, "model scope violation");
        }
    };
    let resolved = model::resolve_effective_subagent_model(
        explicit_model,
        agent.model.as_deref(),
        parent_ref,
        registry_ref,
        preferred_provider,
        Some(&agent.name),
        scope,
        &scoped_model_ids,
        &mut warn_sink,
    )?;
    let candidates = model::build_model_candidates(
        resolved.as_deref(),
        registry_ref,
        preferred_provider,
        scope,
        &scoped_model_ids,
        Some(&agent.name),
        parent_ref,
        model_origin,
        &mut warn_sink,
    )?;
    let thinking = match thinking_override {
        Some(level) => Some(level),
        None => crate::launch::args::effective_thinking(
            agent,
            spec.thinking.as_deref().or(ctx.top_thinking.as_deref()),
        ),
    };

    // V19-03 S11: persist the trusted launch facts before the child starts.
    // A write failure fails the launch (resume would otherwise have no
    // trustworthy source). Only async runs carry a recovery folder.
    if ctx.async_recovery {
        crate::recovery::record_child(
            &ctx.run_id,
            crate::recovery::RecoveryChild {
                index: spec.child_index,
                agent: agent.name.clone(),
                agent_path: agent.file_path.to_string_lossy().to_string(),
                definition_digest: crate::recovery::agent_definition_digest(agent),
                cwd: effective_cwd.to_string_lossy().to_string(),
                session_dir: session_dir
                    .as_ref()
                    .map(|dir| dir.to_string_lossy().to_string()),
                session_file: session_file
                    .as_ref()
                    .map(|file| file.to_string_lossy().to_string()),
                model: candidates.first().cloned(),
                thinking: thinking.clone(),
                launcher: launcher.as_ref().map(|(record, _)| record.clone()),
                launcher_recorded: true,
                required_launcher: ctx.required_launcher.clone(),
                output: match &spec.output {
                    OutputOverride::Path(path) => Some(path.to_string_lossy().to_string()),
                    _ => None,
                },
                workflow_key: None,
                state: "running".to_string(),
            },
        )?;
    }

    // #1397 `subagents.maxThinking` (thinking-ceiling.ts @ 0fc0eebb): the
    // settings ceiling (project wins) intersected with the inherited
    // ceiling (env — a child launched under a tighter ancestor keeps it,
    // the rpi mapping of upstream's launch-contract `thinkingCeiling`).
    // Fail-closed: an explicit requested level above the ceiling aborts
    // the launch before the spawn (`assertThinkingWithinCeiling`).
    let thinking_ceiling = model::intersect_thinking_ceilings([
        ctx.settings.max_thinking.as_deref(),
        std::env::var(crate::launch::args::SUBAGENT_THINKING_CEILING_ENV)
            .ok()
            .as_deref(),
    ]);
    if let Some(ceiling) = thinking_ceiling
        && let Some(requested) =
            model::effective_requested_thinking(resolved.as_deref(), thinking.as_deref())
    {
        model::assert_thinking_within_ceiling(&requested, ceiling, &agent.name, &ctx.run_id)?;
    }

    // #1615 `deriveChildSessionName` (child-session-name.ts): display-only
    // `agent: task excerpt` (excerpt ≤60 chars, total cap 80) threaded into
    // the child env (the child's plugin init calls `setSessionName`) and the
    // result/status payloads. V110-04 R110-S14/S17: a launch label is
    // preferred over the task excerpt (`worker: Label`).
    let session_name = derive_child_session_name(&agent.name, &spec.task, spec.label.as_deref());

    // Skills: explicit step/child list > agent frontmatter; missing names
    // fail the run like upstream (`Skills not found: …`, execution.ts:1470).
    let skill_names: Vec<String> = match &spec.skills {
        Some(skills) => skills.clone(),
        None => agent.skills.clone(),
    };
    let skill_cwd = spec
        .skill_primary_cwd
        .clone()
        .unwrap_or_else(|| effective_cwd.clone());
    let (resolved_skills, missing_skills) = skills::resolve_skills_with_fallback(
        &skill_names,
        &skill_cwd,
        spec.skill_fallback_cwd.as_deref(),
    );
    if !missing_skills.is_empty() {
        return Err(format!("Skills not found: {}", missing_skills.join(", ")));
    }
    let mut system_prompt = agent.system_prompt.trim().to_string();
    // Budget instruction injection (FR-P1-09, turn-budget.ts L26-39).
    let budget_prompt = crate::p1::acceptance::build_budget_prompt(
        spec.turn_budget.as_ref().or(ctx.top_turn_budget.as_ref()),
        spec.tool_budget.as_ref().or(ctx.top_tool_budget.as_ref()),
    );
    if !budget_prompt.is_empty() {
        if system_prompt.is_empty() {
            system_prompt = budget_prompt.clone();
        } else {
            system_prompt = format!("{system_prompt}\n\n{budget_prompt}");
        }
    }

    if !resolved_skills.is_empty() {
        let injection = skills::build_skill_injection(&resolved_skills);
        if system_prompt.is_empty() {
            system_prompt = injection;
        } else {
            system_prompt = format!("{system_prompt}\n\n{injection}");
        }
    }
    // Project-scoped prompt overlays (FR-P1-08): per-agent MEMORY.md and the
    // project refinement guidance. Both are read from the project tree, so an
    // untrusted project contributes neither (user-scoped memory is not a
    // project resource and stays).
    for injection in project_prompt_overlays(ctx, agent, &effective_cwd) {
        if system_prompt.is_empty() {
            system_prompt = injection;
        } else {
            system_prompt = format!("{system_prompt}\n\n{injection}");
        }
    }

    // Output path: child override > agent frontmatter. A resumed run without
    // its own output must not overwrite the report the original run owns
    // (#2840): write `<name>.<new run id prefix><ext>` next to it instead.
    let output_path = resolved_output_path(spec, agent.output.as_deref(), &ctx.run_id);

    // Effective output mode (#1305, subagent-executor.ts:3260 @ 0fc0eebb):
    // call/step param > agent frontmatter/builtin override > "inline".
    // `file-only` requires a writable output path
    // (`validateFileOnlyOutputMode`).
    let output_mode: &'static str = match spec.output_mode.as_deref() {
        Some("file-only") => "file-only",
        Some("inline") => "inline",
        Some(_) => "inline",
        None => match agent.output_mode.as_deref() {
            Some("file-only") => "file-only",
            _ => "inline",
        },
    };
    if output_mode == "file-only" && output_path.is_none() {
        return Err(format!(
            "Single run ({}) sets outputMode: \"file-only\" but does not configure an output file. Set output to a path or use outputMode: \"inline\".",
            agent.name
        ));
    }

    // Spawn cap — one slot per child against the composite run id.
    let max_spawns = budget::resolve_max_spawns_per_run(
        ctx.config
            .max_subagent_spawns_per_run
            .as_ref()
            .and_then(Value::as_u64),
    );
    {
        let mut memory = crate::tool::FOREGROUND_RUN_MEMORY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = memory.spawns_by_run.entry(ctx.run_id.clone()).or_insert(0);
        *count += 1;
        if *count > max_spawns {
            return Err(format!(
                "Run fan-out budget exceeded: {max_spawns} subagent spawns per run."
            ));
        }
    }

    // Fanout authorization (#1587): the explicit tools allowlist naming
    // `subagent`, OR `allowNestedSubagents: true` while `excludeTools`
    // does not name it (child-tool-plan.ts:329-333 — the flag authorizes
    // nested fanout without replacing inherited tools/extensions).
    let fanout_authorized = agent_authorizes_nested_fanout(agent);
    let self_extension = crate::launch::binary::resolve_self_extension_path()
        .map(|p| p.to_string_lossy().to_string());
    if fanout_authorized && self_extension.is_none() {
        return Err(self_extension_missing_error());
    }

    let child_max_depth = budget::resolve_child_max_depth(
        budget::resolve_current_max_depth(
            ctx.config
                .max_subagent_depth
                .as_ref()
                .and_then(Value::as_u64),
        ),
        agent.max_subagent_depth,
    );

    // Supervisor channel (FR-P1-10): per-child channel dir env + the
    // intercomBridge tool/prompt application.
    let bridge_mode = ctx
        .config
        .intercom_bridge
        .as_ref()
        .and_then(|bridge| bridge.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("always")
        .to_string();
    let mut child_tools = agent.tools.clone();
    let mut bridge_prompt_source = system_prompt.clone();
    crate::p1::supervisor::apply_intercom_bridge(
        &bridge_mode,
        Some(context.as_str()),
        &mut child_tools,
        &mut bridge_prompt_source,
    );
    let supervisor_channel = if bridge_prompt_source != system_prompt || child_tools != agent.tools
    {
        let dir =
            crate::p1::supervisor::channel_dir(&ctx.run_id, &agent.name, spec.child_index as usize);
        crate::p1::supervisor::ensure_channel(&dir);
        Some(dir)
    } else {
        None
    };
    let system_prompt = bridge_prompt_source;
    let agent_tools = child_tools;

    // Reviewer diff baseline (#2333): `watchdog_diff` in the agent's tools
    // gates the capture (upstream `requiredTools.includes`), HEAD at launch.
    // #2426: when the capture fails (no Git HEAD), the child still registers
    // the tool in unavailable mode and reports the documented message.
    let diff_baseline = agent_tools
        .as_ref()
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|t| t == crate::p1::diff_tool::WATCHDOG_DIFF_TOOL_NAME)
        })
        .then(|| {
            crate::p1::diff_tool::DiffBaseline::capture(&effective_cwd)
                .map(|baseline| baseline.to_env_value())
                .unwrap_or_else(|| crate::p1::diff_tool::DIFF_BASELINE_UNAVAILABLE.to_string())
        });

    // Pre-spawn tool-face gate (R7.1.4.3 / #2034, TE18 FR-C): the declared
    // builtin allowlist must be covered by the host's tool set before the
    // child starts — rpi fails closed (ADR-0017 wording) where upstream
    // silently drops the missing names, so a child never starts with an
    // allowlist it cannot satisfy. Runs only when an allowlist is declared;
    // excluded names (post-`--exclude-tools`) are not requirements.
    if let Some(allowlist) = agent_tools.as_ref()
        && let Err(error) = crate::diagnostic::check_host_tool_face(
            allowlist,
            &agent.exclude_tools,
            ctx.host_builtin_tool_names
                .as_deref()
                .map_err(|e| e.as_str()),
            &agent.name,
        )
    {
        // A pre-spawn rejection never launched a process: give the
        // spawn-budget slot back so misconfigured agents cannot starve
        // valid siblings in the same composite run (review round 1,
        // observation 3).
        let mut memory = crate::tool::FOREGROUND_RUN_MEMORY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = memory.spawns_by_run.get_mut(&ctx.run_id) {
            *count = count.saturating_sub(1);
        }
        return Err(error);
    }

    // Fork task preamble (executor 4119-4122).
    let task_text = if context == ContextMode::Fork {
        session_fork::wrap_fork_task(&spec.task, None)
    } else {
        spec.task.clone()
    };

    // #2302: the resolved tool budget rides the child env for the child-side
    // tool_call enforcement.
    let tool_budget_env = effective_tool_budget
        .as_ref()
        .map(crate::p1::tool_budget::budget_to_env_value);

    // #55: capture bridge activity before `supervisor_channel` moves into
    // the input literal (the detach gate below only reads the flag).
    let bridge_active = supervisor_channel.is_some();
    // TE-D57 completion: the requested report a timeout's recovery summary
    // can observe, captured before the child starts.
    let requested_report = requested_report(
        output_mode,
        output_path.as_deref(),
        spec.output_schema.as_ref(),
    );
    let input = ForegroundRunInput {
        agent_name: agent.name.clone(),
        agent_system_prompt: system_prompt,
        agent_system_prompt_mode: agent.system_prompt_mode,
        agent_tools: agent_tools.clone(),
        agent_exclude_tools: agent.exclude_tools.clone(),
        mcp_direct_tools: agent.mcp_direct_tools.clone(),
        agent_extensions: agent.extensions.clone(),
        agent_subagent_only_extensions: agent.subagent_only_extensions.clone(),
        agent_allowed_agents: agent.allowed_agents.clone(),
        diff_baseline,
        tool_budget_env,
        output_schema: spec.output_schema.clone(),
        // #2570: children follow the parent session's project trust.
        project_trusted: ctx.project_trusted,
        agent_inherit_project_context: agent.inherit_project_context,
        agent_inherit_global_context: agent.inherit_global_context,
        launcher: launcher.as_ref().map(|(record, _)| record.clone()),
        launcher_argv: launcher.as_ref().map(|(_, argv)| argv.clone()),
        agent_inherit_skills: agent.inherit_skills,
        task: task_text,
        task_delivery: None,
        cwd: effective_cwd.clone(),
        session_dir,
        session_dir_is_derived: ctx.session_root_is_derived,
        session_file,
        // R110-S05: tracked-file snapshot before the child starts.
        mutation_snapshot: Some(crate::p1::mutation_evidence::snapshot_tracked_mutations(
            &effective_cwd,
        )),
        requested_report,
        model: candidates.first().cloned(),
        thinking,
        run_id: ctx.run_id.clone(),
        timeout_ms: timeout,
        child_index: spec.child_index,
        child_max_subagent_depth: child_max_depth,
        artifacts_dir: ctx.artifacts_dir.clone(),
        include_jsonl: ctx.config.include_jsonl(),
        include_transcript: true,
        parent_session_id: ctx.parent_session_id.clone(),
        self_extension,
        fanout_authorized,
        resolved_skill_names: (!resolved_skills.is_empty()).then(|| {
            resolved_skills
                .iter()
                .map(|skill| skill.name.clone())
                .collect()
        }),
        context_label: context.as_str().to_string(),
        steer_inbox: spec.steer_inbox.clone(),
        thinking_ceiling: thinking_ceiling.map(str::to_string),
        session_name: session_name.clone(),
        supervisor_channel,
        // #55: detach only when the intercom bridge is active for this
        // child (a channel exists — upstream `allowIntercomDetach` = the
        // bridge marker in the child prompt) AND the dispatch asked for it.
        intercom_detach: ctx.detach_ctx.clone().filter(|_| bridge_active),
        stream_sink: ctx.frame_sink.clone(),
        step_status: ctx.step_status.clone(),
        mutation_tools: agent.mutation_tools.clone(),
        control: ctx.control.clone(),
        control_sink: ctx.control_sink.clone(),
        abort_probe: ctx.abort_probe.clone(),
    };

    // #2270 (v0.70): same-launch model switching was removed upstream — the
    // launch resolves exactly one model (`input.model`, set from the single
    // candidate above); a provider failure fails the child and retrying
    // another model requires a later explicit launch.
    // V110-04 R110-S18: the foreground child announces its start; the
    // terminal phase follows the run below.
    let lifecycle_description =
        agent_run_description(&agent.name, Some(agent), spec.label.as_deref());
    emit_lifecycle(
        ctx.lifecycle_calls.as_ref(),
        "started",
        &ctx.run_id,
        &agent.name,
        &lifecycle_description,
    );
    let mut result = foreground::run_foreground(&input).await;
    emit_lifecycle(
        ctx.lifecycle_calls.as_ref(),
        lifecycle_phase(&result),
        &ctx.run_id,
        &agent.name,
        &lifecycle_description,
    );

    // R110-S07 (#3275, `removeEarlierWorkflowOutput` subagent-executor.ts
    // :3924-3932 @ f8248a7d): the declared output file belongs to this run
    // alone — an earlier report at the path is removed once the child has
    // started (never by a run refused before its spawn), and the file is
    // written only when the run completes (below). A removal failure is
    // reported like upstream as a warning on an otherwise successful run.
    let output_removal_warning = remove_earlier_output_file(output_path.as_deref());
    if result.exit_code == 0
        && let Some(warning) = output_removal_warning
        && result.error.is_none()
    {
        result.error = Some(warning);
    }

    // #2302: terminal tool-budget classification — the exact blocked message
    // (this budget's hard value + tool attribution) attaches the
    // ToolBudgetState; the toolResult that carried the reason is the
    // authoritative tool attribution, with the final output / error text as
    // fallbacks.
    let tool_budget_report: Option<Value> = effective_tool_budget.as_ref().and_then(|budget| {
        // The event stream maintains the projection (tool starts + blocked
        // toolResult). Keep a transcript fallback for truncated/oversized
        // event streams, and let a blocked message win over a projection that
        // missed it.
        let live = result.tool_budget.clone().unwrap_or_else(|| {
            crate::p1::tool_budget::tool_budget_state(budget, result.tool_count, None)
        });
        if result.tool_budget_blocked {
            return Some(live);
        }
        let from_transcript: Option<String> = result
            .messages
            .iter()
            .rev()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("toolResult"))
            .find_map(|message| {
                let text = message
                    .get("content")
                    .and_then(|content| content.as_array())
                    .and_then(|blocks| {
                        blocks
                            .iter()
                            .find_map(|block| block.get("text").and_then(Value::as_str))
                    })
                    .or_else(|| message.get("text").and_then(Value::as_str))?;
                crate::p1::tool_budget::classify_blocked_message(budget, text)
            });
        let tool = from_transcript
            .or_else(|| {
                crate::p1::tool_budget::classify_blocked_message(budget, &result.final_output)
            })
            .or_else(|| {
                crate::p1::tool_budget::classify_blocked_message(
                    budget,
                    result.error.as_deref().unwrap_or_default(),
                )
            })?;
        // A block detected before execution start still reads past-hard.
        let tool_count = result.tool_count.max(budget.hard + 1);
        Some(crate::p1::tool_budget::tool_budget_state(
            budget,
            tool_count,
            Some(tool.as_str()),
        ))
    });

    // Acceptance ledger (FR-P1-09): inferred level + parsed fenced report;
    // explicit gates run host-side and failing gates fail the run.
    {
        let (level, review_required) = crate::p1::acceptance::infer_level(
            &agent.name,
            agent.acceptance_role.as_deref(),
            &spec.task,
            false,
        );
        // #2653 (9bc8f2d1): recovered partial output never stands in for
        // acceptance evidence.
        let report = if result.output_partial {
            None
        } else {
            crate::p1::acceptance::parse_acceptance_report(&result.final_output)
        };
        if let Some(Err(message)) = &report {
            tracing::warn!(%message, "invalid acceptance report in child output");
        }
        // Evidence completeness for the inferred level
        // (`reportEvidenceStatus` shape): kinds the report omits are marked
        // missing (presence = the field exists and is non-empty).
        let mut evidence_status = serde_json::Map::new();
        let rank = crate::p1::acceptance::level_rank(&level).unwrap_or(0);
        for evidence_level_rank in [1u8, 2, 3] {
            if rank < evidence_level_rank {
                continue;
            }
            let evidence_level = match evidence_level_rank {
                1 => "attested",
                2 => "checked",
                _ => "verified",
            };
            for kind in crate::p1::acceptance::required_evidence_for_level(evidence_level) {
                let present = report.as_ref().map(|r| r.is_ok()).unwrap_or(false)
                    && report
                        .as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .and_then(|fields| fields.get(&kind.replace('-', "")))
                        .map(|value| {
                            value.as_array().is_some_and(|items| !items.is_empty())
                                || value.as_str().is_some_and(|s| !s.trim().is_empty())
                                || value.as_bool().unwrap_or(false)
                        })
                        .unwrap_or(false);
                evidence_status.insert(
                    kind.to_string(),
                    json!(if present { "satisfied" } else { "missing" }),
                );
            }
        }
        let mut ledger = json!({
            "level": level,
            "reviewRequired": review_required,
            "reportParsed": report.as_ref().map(|r| r.is_ok()).unwrap_or(false),
            "reportError": match report.as_ref() {
                Some(Err(message)) => Some(message.clone()),
                _ => None,
            },
            "evidenceStatus": evidence_status,
        });
        if let Some(gate) = &spec.gate {
            let explicit = true;
            // Memoized by workspace state (FR-P1-09 / acceptance.ts
            // runMemoizedVerifyCommand): same command + same tree = cached
            // verdict instead of a re-run.
            let (gate_passed, memoized) = crate::p1::acceptance::run_memoized_gate_command(
                gate,
                &effective_cwd,
                &ctx.run_id,
                ctx.artifacts_dir.as_deref(),
            );
            match gate_passed {
                Ok(true) => {
                    if memoized && let Some(object) = ledger.as_object_mut() {
                        object.insert("gateMemoized".to_string(), json!(true));
                    }
                }
                outcome => {
                    let message = match outcome {
                        Err(error) => format!("Acceptance gate error: {error}"),
                        _ => format!("Acceptance gate failed: {gate}"),
                    };
                    if explicit {
                        result.exit_code = result.exit_code.max(1);
                        result.error = Some(match result.error.take() {
                            Some(existing) => format!("{existing}; {message}"),
                            None => message,
                        });
                    }
                }
            }
        }
        // Ride the ledger for the details assembly (drained by tool.rs).
        GATE_LEDGER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((input.run_id.clone(), input.child_index), ledger.clone());
        // The acceptance ledger is part of the run record (design §3.5:
        // "_meta.json … P1 补 acceptance ledger") — merge it into the
        // per-child metadata file the foreground run just wrote.
        if let Some(artifacts_dir) = &ctx.artifacts_dir {
            let paths = crate::artifacts::get_artifact_paths(
                artifacts_dir,
                &input.run_id,
                &agent.name,
                Some(input.child_index),
            );
            if let Ok(raw) = std::fs::read_to_string(&paths.metadata_path)
                && let Ok(mut metadata) = serde_json::from_str::<Value>(&raw)
            {
                if let Some(target) = metadata.as_object_mut() {
                    target.insert("acceptance".to_string(), ledger);
                }
                // TE17 R7.1.7.1: child metadata is an auxiliary artifact
                // — an exhausted write logs instead of dropping silently.
                if let Err(error) =
                    crate::artifacts::write_metadata(&paths.metadata_path, &metadata)
                {
                    tracing::warn!(
                        path = %paths.metadata_path.display(),
                        error = %error,
                        "child metadata write failed after retrying"
                    );
                }
            }
        }
    }

    // Output file: write the full output to the declared path on success.
    // #2653: recovered partial output is never written to a bound output file.
    let mut saved_output_path = None;
    if let Some(output_path) = &output_path
        && result.exit_code == 0
        && !result.output_partial
        && !result.final_output.trim().is_empty()
        && crate::artifacts::write_artifact(output_path, &result.final_output).is_ok()
    {
        saved_output_path = Some(output_path.clone());
    }
    // #1305 `file-only`: the saved file is authoritative — the returned
    // content becomes the saved-output reference instead of the inline
    // text (`formatSavedOutputReference`, single-output.ts:160-172).
    if output_mode == "file-only"
        && let Some(saved) = &saved_output_path
    {
        let bytes = result.final_output.len();
        let lines = result.final_output.lines().count().max(1);
        let size = if bytes < 1024 {
            format!("{bytes} B")
        } else if bytes < 1024 * 1024 {
            format!("{:.1} KB", bytes as f64 / 1024.0)
        } else {
            format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
        };
        let reference = format!(
            "Output saved to: {} ({size}, {lines} {}). Read this file if needed.",
            saved.to_string_lossy(),
            if lines == 1 { "line" } else { "lines" }
        );
        result.final_output = reference;
    }

    Ok(ChildOutcome {
        agent_name: agent.name.clone(),
        context,
        result,
        saved_output_path,
        tool_budget: tool_budget_report,
        session_name,
        output_mode,
    })
}

/// TE18 FR-G (ADR-0026 decision 1, upstream #1137): every fork-unusable path
/// degrades to fresh with a structured reason — never `Err`.
#[cfg(test)]
mod te18_fork_tests {
    use super::*;

    fn ctx_with(parent: Option<ParentSession>, parent_file: Option<PathBuf>) -> RunCtx {
        RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: PathBuf::from("/tmp"),
            parent_session: parent,
            parent_session_file: parent_file,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "te18fork1".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: std::env::temp_dir(),
            session_root_is_derived: true,
            frame_sink: None,
            step_status: None,
            control: crate::runner::control::ResolvedControlConfig::default(),
            control_sink: None,
            abort_probe: None,
            approval: None,
            required_launcher: None,
            resume_launcher: None,
            async_recovery: false,
            detach_ctx: None,
            lifecycle_calls: None,
        }
    }

    /// S42 layout: derived roots mirror upstream `<parent stem>/forks/<run
    /// id>/`, and an explicit `sessionDir` is keyed by run id so two fork runs
    /// never share one `fork.jsonl`.
    #[test]
    fn fork_copies_live_under_the_parent_forks_dir() {
        let parent = PathBuf::from("/sessions/--proj--/2026-08-14_parent.jsonl");
        let mut ctx = ctx_with(None, Some(parent));
        ctx.session_root = PathBuf::from("/sessions/--proj--/2026-08-14_parent/run-a");
        ctx.session_root_is_derived = true;
        assert_eq!(
            fork_session_root(&ctx),
            PathBuf::from("/sessions/--proj--/2026-08-14_parent/forks/te18fork1")
        );
        assert_eq!(
            fork_session_file(&ctx, 0),
            PathBuf::from("/sessions/--proj--/2026-08-14_parent/forks/te18fork1/fork.jsonl")
        );
        assert_eq!(
            fork_session_file(&ctx, 2),
            PathBuf::from("/sessions/--proj--/2026-08-14_parent/forks/te18fork1/fork-2.jsonl")
        );

        // Explicit sessionDir: user-owned root, still keyed by run id.
        ctx.session_root = PathBuf::from("/work/child-sessions");
        ctx.session_root_is_derived = false;
        let first = fork_session_file(&ctx, 0);
        assert_eq!(
            first,
            PathBuf::from("/work/child-sessions/te18fork1/fork.jsonl")
        );
        ctx.run_id = "te18fork2".to_string();
        assert_ne!(first, fork_session_file(&ctx, 0));
    }

    fn prompt_agent(memory: Option<crate::agents::discover::MemoryConfig>) -> AgentConfig {
        AgentConfig {
            name: "scout".to_string(),
            local_name: "scout".to_string(),
            package_name: None,
            description: "d".to_string(),
            aliases: None,
            tools: None,
            exclude_tools: Vec::new(),
            mcp_direct_tools: Vec::new(),
            mutation_tools: Vec::new(),
            model: None,
            allowed_agents: None,
            thinking: crate::agents::discover::ThinkingSpec::Unset,
            system_prompt_mode: "replace",
            inherit_project_context: true,
            inherit_global_context: false,
            inherit_skills: false,
            launcher: None,
            default_context: None,
            default_async: None,
            default_timeout_ms: None,
            system_prompt: String::new(),
            source: crate::agents::discover::AgentSource::Project,
            file_path: PathBuf::from("/tmp/scout.md"),
            skills: Vec::new(),
            extensions: None,
            subagent_only_extensions: None,
            output: None,
            output_mode: None,
            advertise: None,
            allow_nested_subagents: None,
            model_provider: None,
            default_reads: Vec::new(),
            default_progress: false,
            max_subagent_depth: None,
            disabled: None,
            acceptance_role: None,
            memory,
            frontmatter_fields: Default::default(),
        }
    }

    fn project_fixture(name: &str, with_memory: bool) -> (PathBuf, AgentConfig) {
        let root =
            std::env::temp_dir().join(format!("rpi-sub-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let refinement = root
            .join(".rpi")
            .join("subagents")
            .join("refinements")
            .join("scout.md");
        std::fs::create_dir_all(refinement.parent().unwrap()).unwrap();
        std::fs::write(
            &refinement,
            "---\nagent: scout\nrevision: 1\n---\n\n```rpi-subagents-refinement-current\nPrefer small patches.\n```\n\n```rpi-subagents-refinement-snapshots-json\n[]\n```\n",
        )
        .unwrap();
        let memory = with_memory.then(|| {
            let dir = root
                .join(".rpi")
                .join("agent-memory")
                .join("notes")
                .join("scout");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("MEMORY.md"),
                "# Memory\n- remember the parser fix\n",
            )
            .unwrap();
            crate::agents::discover::MemoryConfig {
                scope: "project",
                path: "notes".to_string(),
            }
        });
        (root, prompt_agent(memory))
    }

    #[test]
    fn untrusted_project_contributes_no_refinement_or_project_memory() {
        let (root, agent) = project_fixture("untrusted", true);
        let mut ctx = ctx_with(None, None);
        ctx.project_trusted = Some(false);
        let overlays = project_prompt_overlays(&ctx, &agent, &root);
        assert!(
            overlays.is_empty(),
            "untrusted project must not inject project overlays: {overlays:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trusted_project_still_injects_refinement_and_project_memory() {
        let (root, agent) = project_fixture("trusted", true);
        let mut ctx = ctx_with(None, None);
        ctx.project_trusted = Some(true);
        let overlays = project_prompt_overlays(&ctx, &agent, &root);
        assert_eq!(overlays.len(), 2, "{overlays:?}");
        assert!(
            overlays[0].contains("remember the parser fix"),
            "memory first, then refinement: {overlays:?}"
        );
        assert!(
            overlays[1].contains("<rpi-subagents-refinement"),
            "{overlays:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn in_memory_parent_degrades_with_reason() {
        // V13-02 FR-A R2 case: parent has an id but no persisted file.
        let ctx = ctx_with(
            Some(ParentSession {
                file: None,
                id: "abc".to_string(),
            }),
            None,
        );
        match try_fork_session(&ctx, Path::new("/tmp/branch.jsonl"), Path::new("/tmp")) {
            ForkOutcome::Degraded(reason) => {
                assert!(
                    reason.contains("in-memory") && reason.contains("not yet persisted to disk"),
                    "{reason}"
                );
            }
            other => panic!("expected degradation, got {other:?}"),
        }
    }

    #[test]
    fn missing_parent_session_degrades_with_reason() {
        // No parent session at all: create_fork_session reports the missing
        // persisted parent; the outcome is still a degradation, never Err.
        let ctx = ctx_with(None, None);
        match try_fork_session(&ctx, Path::new("/tmp/branch.jsonl"), Path::new("/tmp")) {
            ForkOutcome::Degraded(reason) => {
                assert!(
                    reason.contains("requires a persisted parent session"),
                    "{reason}"
                );
            }
            other => panic!("expected degradation, got {other:?}"),
        }
    }

    #[test]
    fn create_fork_session_failure_degrades_with_reason() {
        // A persisted-looking parent whose file does not exist: the fork
        // builder errors, the launch degrades instead of failing.
        let missing = std::env::temp_dir().join("rpi-sub-te18-missing-parent.jsonl");
        let ctx = ctx_with(
            Some(ParentSession {
                file: Some(missing.clone()),
                id: "abc".to_string(),
            }),
            Some(missing),
        );
        match try_fork_session(&ctx, Path::new("/tmp/branch.jsonl"), Path::new("/tmp")) {
            ForkOutcome::Degraded(reason) => {
                assert!(
                    reason.contains("failed to create forked subagent session"),
                    "{reason}"
                );
            }
            other => panic!("expected degradation, got {other:?}"),
        }
    }

    #[test]
    fn persisted_parent_still_forks() {
        // Regression guard: a real persisted parent keeps forking (no
        // degradation) — write a minimal session file with a leaf.
        let dir = std::env::temp_dir().join(format!("rpi-sub-te18-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let parent = dir.join("parent.jsonl");
        std::fs::write(
            &parent,
            concat!(
                r#"{"type":"session","version":3,"id":"p1","timestamp":"2026-09-09T00:00:00.000Z","cwd":"/tmp"}"#,
                "\n",
                r#"{"type":"message","role":"user","content":[{"type":"text","text":"hi"}],"timestamp":"2026-09-09T00:00:01.000Z"}"#,
                "\n"
            ),
        )
        .unwrap();
        let ctx = ctx_with(
            Some(ParentSession {
                file: Some(parent.clone()),
                id: "p1".to_string(),
            }),
            Some(parent),
        );
        match try_fork_session(&ctx, &dir.join("branch.jsonl"), Path::new("/tmp")) {
            ForkOutcome::Forked(file) => assert!(file.ends_with("branch.jsonl")),
            other => panic!("expected a fork, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Review round 1, observation 3: a pre-spawn gate rejection must not consume
/// the composite run's spawn budget (the slot is returned before the Err).
#[cfg(test)]
mod te18_gate_budget_tests {
    use super::*;
    use crate::agents::discover::AgentSource;

    /// A minimal `AgentConfig` for the launch-name/description tests.
    fn test_agent_config(name: &str) -> AgentConfig {
        AgentConfig {
            name: name.to_string(),
            local_name: name.to_string(),
            package_name: None,
            description: "d".to_string(),
            aliases: None,
            tools: None,
            exclude_tools: Vec::new(),
            mcp_direct_tools: Vec::new(),
            mutation_tools: Vec::new(),
            model: None,
            allowed_agents: None,
            thinking: crate::agents::discover::ThinkingSpec::Unset,
            system_prompt_mode: "replace",
            inherit_project_context: true,
            inherit_global_context: false,
            inherit_skills: false,
            launcher: None,
            default_context: None,
            default_async: None,
            default_timeout_ms: None,
            system_prompt: String::new(),
            source: AgentSource::User,
            file_path: PathBuf::from("/tmp/agent.md"),
            skills: Vec::new(),
            extensions: None,
            subagent_only_extensions: None,
            output: None,
            output_mode: None,
            advertise: None,
            allow_nested_subagents: None,
            model_provider: None,
            default_reads: Vec::new(),
            default_progress: false,
            max_subagent_depth: None,
            disabled: None,
            acceptance_role: None,
            memory: None,
            frontmatter_fields: Default::default(),
        }
    }

    /// TE18 independent tracking item 1 (v0.1.4 M7): the fanout
    /// self-extension misconfiguration must be rejected at dispatch time —
    /// before the session spawn budget is reserved. With the resolved path
    /// injected (None = misconfigured install), a fanout-authorized agent
    /// yields the actionable config error; a plain agent passes the
    /// preflight untouched.
    #[test]
    fn preflight_self_extension_rejects_fanout_before_budget() {
        let fanout_agent = crate::agents::discover::agent_from_content(
            "---\nname: fanout\ndescription: d\ntools:\n  - subagent\n---\nbody",
            std::path::Path::new("/x/fanout.md"),
            AgentSource::User,
        )
        .expect("agent parses")
        .expect("agent present");
        let plain_agent = crate::agents::discover::agent_from_content(
            "---\nname: plain\ndescription: d\ntools:\n  - web_search\n---\nbody",
            std::path::Path::new("/x/plain.md"),
            AgentSource::User,
        )
        .expect("agent parses")
        .expect("agent present");
        let agents = vec![fanout_agent, plain_agent];

        assert!(agent_authorizes_nested_fanout(&agents[0]));
        assert!(!agent_authorizes_nested_fanout(&agents[1]));

        let names_all = vec!["plain".to_string(), "fanout".to_string()];
        let names_plain = vec!["plain".to_string()];
        let resolved = Some(std::path::Path::new("/opt/lib/librpi_ext_subagents.so"));

        // Missing path: the fanout agent is rejected with the actionable
        // config error; the plain agent passes untouched.
        let error = preflight_self_extension(&names_all, &agents, None)
            .expect("fanout misconfiguration rejected before budget");
        assert_eq!(error, self_extension_missing_error());
        assert!(preflight_self_extension(&names_plain, &agents, None).is_none());

        // Path resolved: nothing is rejected either way.
        assert!(preflight_self_extension(&names_all, &agents, resolved).is_none());
    }

    #[test]
    fn resumed_inherited_output_never_overwrites_the_original_report() {
        let dir = std::env::temp_dir().join(format!(
            "rpi-resume-output-{}-{}",
            std::process::id(),
            crate::runner::budget::random_run_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let original = dir.join("report.md");
        std::fs::write(&original, "original report").unwrap();

        let mut child = ChildSpec {
            agent_name: "worker".into(),
            task: "continue".into(),
            ..Default::default()
        };
        child.output = OutputOverride::Inherit;
        child.inherited_output = Some(original.clone());
        child.session_file = Some(dir.join("child.jsonl"));
        let resolved = resolved_output_path(&child, Some("/agent/default.md"), "abcdef12")
            .expect("inherited output");
        assert_eq!(resolved, dir.join("report.abcdef12.md"));
        assert_ne!(resolved, original);
        assert_eq!(
            std::fs::read_to_string(&original).unwrap(),
            "original report"
        );

        // A call-level output still wins over the inherited path.
        child.output = OutputOverride::Path(dir.join("explicit.md"));
        assert_eq!(
            resolved_output_path(&child, None, "abcdef12").unwrap(),
            dir.join("explicit.md")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_params_reads_the_internal_inherited_output_key() {
        let parsed = ChildSpec::from_params(
            json!({
                "agent": "worker",
                "task": "continue",
                "sessionFile": "/tmp/child.jsonl",
                "inheritedOutput": "/x/report.md",
            })
            .as_object()
            .unwrap(),
        );
        assert_eq!(parsed.output, OutputOverride::Inherit);
        assert_eq!(
            parsed.inherited_output,
            Some(std::path::PathBuf::from("/x/report.md"))
        );
        assert!(parsed.session_file.is_some());
    }

    #[test]
    fn resumed_output_is_suffixed_next_to_the_original_report() {
        assert_eq!(
            suffixed_output_path(std::path::Path::new("/x/report.md"), "abc12345"),
            std::path::PathBuf::from("/x/report.abc12345.md")
        );
        assert_eq!(
            suffixed_output_path(std::path::Path::new("/x/report"), "abc12345"),
            std::path::PathBuf::from("/x/report.abc12345.md")
        );
        assert_eq!(
            suffixed_output_path(std::path::Path::new("/x/report.txt"), "abc12345"),
            std::path::PathBuf::from("/x/report.abc12345.txt")
        );
    }

    #[test]
    fn gate_rejection_returns_the_spawn_budget_slot() {
        let runtime = crate::PluginRuntime::new().expect("plugin runtime");
        let ctx = RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: std::env::temp_dir(),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            // Empty host set: every declared builtin tool is missing.
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "te18budget".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: Some(30_000),
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: std::env::temp_dir(),
            session_root_is_derived: true,
            frame_sink: None,
            step_status: None,
            control: crate::runner::control::ResolvedControlConfig::default(),
            control_sink: None,
            abort_probe: None,
            approval: None,
            required_launcher: None,
            resume_launcher: None,
            async_recovery: false,
            detach_ctx: None,
            lifecycle_calls: None,
        };
        let agent = AgentConfig {
            tools: Some(vec!["web_search".to_string()]),
            file_path: PathBuf::from("/tmp/gater.md"),
            ..test_agent_config("gater")
        };
        let spec = ChildSpec {
            task: "needs web_search".to_string(),
            child_index: 0,
            ..Default::default()
        };
        let Err(error) = run_child(&spec, &agent, &ctx, &runtime) else {
            panic!("gate rejects the missing tool");
        };
        assert!(
            error.contains("requested unavailable child tools: web_search"),
            "{error}"
        );
        // The budget slot was returned — the counter is back to zero.
        let memory = crate::tool::FOREGROUND_RUN_MEMORY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            memory.spawns_by_run.get("te18budget"),
            Some(&0),
            "gate rejection must not consume the spawn budget"
        );
    }
    // ---- TE19: session name + output mode --------------------------------

    /// #1615 `deriveChildSessionName`: `agent: excerpt` (60-char excerpt,
    /// 80-char total); label preferred, empty inputs → None.
    #[test]
    fn child_session_name_shape() {
        // Upstream child-session-name.test.ts "combines agent and task excerpt".
        assert_eq!(
            derive_child_session_name("scout", "do the thing", None).as_deref(),
            Some("scout: do the thing")
        );
        assert_eq!(
            derive_child_session_name("scout", "", None).as_deref(),
            Some("scout")
        );
        assert_eq!(
            derive_child_session_name("", "task only", None).as_deref(),
            Some("task only")
        );
        assert_eq!(derive_child_session_name("", "", None), None);
        // Long task: excerpt capped at 60 chars.
        let long_task = "t".repeat(200);
        let name = derive_child_session_name("scout", &long_task, None).unwrap();
        assert!(name.chars().count() <= 80, "{}", name.chars().count());
        assert!(name.starts_with("scout: "), "{name}");
        // Total cap: a very long agent name alone still caps at 80.
        let name = derive_child_session_name(&"a".repeat(120), "", None).unwrap();
        assert!(name.chars().count() <= 80, "{}", name.chars().count());
    }

    /// V110-04 R110-S14/S17 (#3315/#3335): upstream child-session-name.test.ts
    /// "prefers a workflow label over the task" — the label is trimmed and
    /// wins over the task excerpt; `agentRunDescription` names the run by
    /// the label, else the agent description, else the agent name.
    #[test]
    fn child_session_name_and_run_description_prefer_the_label() {
        assert_eq!(
            derive_child_session_name("scout", "ignored task text", Some("find-callers"))
                .as_deref(),
            Some("scout: find-callers")
        );
        assert_eq!(
            derive_child_session_name(
                "echo",
                "Run the sanitizer suite",
                Some(" Validate sanitizer tests ")
            )
            .as_deref(),
            Some("echo: Validate sanitizer tests")
        );
        // A blank label falls back to the task excerpt.
        assert_eq!(
            derive_child_session_name("echo", "Run the suite", Some("  ")).as_deref(),
            Some("echo: Run the suite")
        );
        // `launchLabel`: trimmed non-empty string, non-string ignored.
        assert_eq!(
            launch_label(Some(&serde_json::json!("  Label "))).as_deref(),
            Some("Label")
        );
        assert_eq!(launch_label(Some(&serde_json::json!("   "))), None);
        assert_eq!(launch_label(Some(&serde_json::json!(5))), None);
        assert_eq!(launch_label(Some(&serde_json::Value::Null)), None);
        assert_eq!(launch_label(None), None);
        // Bounds mirror the schema (≤80 chars; absent is fine).
        assert!(label_bounds_error(None).is_ok());
        assert!(label_bounds_error(Some("x")).is_ok());
        assert!(label_bounds_error(Some(&"x".repeat(80))).is_ok());
        assert_eq!(
            label_bounds_error(Some(&"x".repeat(81))),
            Err("label must be a string of 1 to 80 characters.".to_string())
        );
        // `agentRunDescription`.
        let agent = discover::AgentConfig {
            description: "  Test agent  ".to_string(),
            ..test_agent_config("echo")
        };
        assert_eq!(
            agent_run_description("echo", Some(&agent), Some("Keep the fix going")),
            "Keep the fix going"
        );
        assert_eq!(
            agent_run_description("echo", Some(&agent), None),
            "Test agent"
        );
        let bare = discover::AgentConfig {
            description: "   ".to_string(),
            ..test_agent_config("echo")
        };
        assert_eq!(agent_run_description("echo", Some(&bare), None), "echo");
        assert_eq!(agent_run_description("echo", None, None), "echo");
        // The spec reads the top-level label; a non-string is ignored.
        let spec = ChildSpec::from_params(
            serde_json::json!({ "agent": "echo", "task": "t", "label": " Fix login redirect " })
                .as_object()
                .unwrap(),
        );
        assert_eq!(spec.label.as_deref(), Some("Fix login redirect"));
        let spec = ChildSpec::from_params(
            serde_json::json!({ "agent": "echo", "task": "t", "label": 7 })
                .as_object()
                .unwrap(),
        );
        assert_eq!(spec.label, None);
    }

    /// V110-04 R110-S07 (#3275): an earlier report at the declared output
    /// path is removed once the child has started; the file is written only
    /// when the run completes, so a failed run leaves no file behind.
    #[test]
    fn remove_earlier_output_file_reports_only_real_failures() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(remove_earlier_output_file(None), None);
        let missing = dir.join("missing.md");
        assert_eq!(remove_earlier_output_file(Some(&missing)), None);
        let present = dir.join("report.md");
        std::fs::write(&present, "earlier report").unwrap();
        assert_eq!(remove_earlier_output_file(Some(&present)), None);
        assert!(!present.exists());
        // A directory at the path cannot be removed as a file: the upstream
        // `Output file error` text is returned.
        let directory = dir.join("dir.md");
        std::fs::create_dir_all(&directory).unwrap();
        let warning = remove_earlier_output_file(Some(&directory)).unwrap();
        assert!(
            warning.starts_with(&format!("Output file error: {}\n", directory.display())),
            "{warning}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #1305: call-level outputMode parse (inline|file-only; anything else
    /// falls through to the agent's own setting downstream).
    /// TE-D57 completion (execution.ts:1650-1654): which requested report a
    /// timeout's recovery summary observes.
    #[test]
    fn requested_report_follows_the_output_mode_and_schema() {
        use crate::p1::mutation_evidence::RequestedReport;
        let scratch = crate::test_support::ScratchDir::new("te57-requested");
        let report = scratch.join("report.md");
        let schema = serde_json::json!({"type": "object"});
        let file_only = requested_report("file-only", Some(&report), Some(&schema));
        assert_eq!(
            file_only,
            Some(RequestedReport::OutputFile {
                path: report.clone(),
                before: Some(crate::p1::mutation_evidence::capture_single_output_snapshot(&report)),
            })
        );
        // `file-only` without a path is refused earlier; the schema decides.
        assert_eq!(
            requested_report("file-only", None, Some(&schema)),
            Some(RequestedReport::StructuredOutput)
        );
        assert_eq!(
            requested_report("inline", Some(&report), Some(&schema)),
            Some(RequestedReport::StructuredOutput)
        );
        assert_eq!(requested_report("inline", Some(&report), None), None);
    }

    #[test]
    fn output_mode_parse_from_params() {
        let mut object = serde_json::Map::new();
        object.insert("agent".into(), json!("scout"));
        object.insert("task".into(), json!("t"));
        object.insert("outputMode".into(), json!("file-only"));
        let spec = ChildSpec::from_params(&object);
        assert_eq!(spec.output_mode.as_deref(), Some("file-only"));
        object.insert("outputMode".into(), json!("inline"));
        let spec = ChildSpec::from_params(&object);
        assert_eq!(spec.output_mode.as_deref(), Some("inline"));
        object.insert("outputMode".into(), json!("boxed"));
        let spec = ChildSpec::from_params(&object);
        assert_eq!(spec.output_mode, None, "unknown values defer downstream");
    }

    /// #1303: `context: "profile"` parses as the profile marker (context
    /// cleared; the launch path resolves the agent's declared default).
    #[test]
    fn context_profile_parse_from_params() {
        let mut object = serde_json::Map::new();
        object.insert("agent".into(), json!("scout"));
        object.insert("task".into(), json!("t"));
        object.insert("context".into(), json!("profile"));
        let spec = ChildSpec::from_params(&object);
        assert!(spec.context.is_none());
        assert!(spec.context_profile);
    }
    /// W3 (#2324 pin): the child tool plan derives from the agent's own
    /// declaration — the parent session's runtime tool face never
    /// intersects it (the v0.66 hostAvailableBuiltins machinery was removed
    /// upstream at v0.70; rpi never ported it). The argv assembly reads the
    /// agent's declared allowlist only, whatever the parent runs with.
    #[test]
    fn child_tools_come_from_the_agent_declaration_not_the_parent_session() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let launch = crate::launch::args::build_rpi_args(&crate::launch::args::BuildArgsInput {
            base_args: vec!["--mode".into(), "json".into()],
            task: "t".into(),
            session_enabled: true,
            tools: Some(vec!["read".to_string(), "bash".to_string()]),
            ..Default::default()
        })
        .expect("args build");
        let tools_flag = launch
            .args
            .windows(2)
            .find(|pair| pair[0] == "--tools")
            .map(|pair| pair[1].clone())
            .expect("declared allowlist produces --tools");
        assert_eq!(tools_flag, "read,bash");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// W3 (#2043 pin): the intercom bridge applies AFTER system-prompt
    /// assembly (bridge guidance rides the assembled prompt; prompt
    /// filtering cannot strip bridge content).
    #[test]
    fn intercom_bridge_appends_after_prompt_assembly() {
        let mut child_tools = None;
        let mut prompt = "AGENT PROMPT BODY".to_string();
        crate::p1::supervisor::apply_intercom_bridge(
            "always",
            Some("fresh"),
            &mut child_tools,
            &mut prompt,
        );
        assert!(
            prompt.contains("AGENT PROMPT BODY"),
            "the assembled agent prompt survives the bridge: {prompt}"
        );
        assert_ne!(prompt, "AGENT PROMPT BODY", "bridge guidance is added");
    }
}

#[cfg(test)]
mod workflow_approval_tests {
    use super::*;
    use std::sync::Arc;

    fn ctx(seam: Option<crate::ApprovalSeam>) -> RunCtx {
        RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: PathBuf::from("/tmp"),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "approval-run".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: std::env::temp_dir(),
            session_root_is_derived: true,
            frame_sink: None,
            step_status: None,
            control: crate::runner::control::ResolvedControlConfig::default(),
            control_sink: None,
            abort_probe: None,
            approval: seam,
            required_launcher: None,
            resume_launcher: None,
            async_recovery: false,
            detach_ctx: None,
            lifecycle_calls: None,
        }
    }

    fn spec(task: &str) -> ChildSpec {
        ChildSpec {
            agent_name: "worker".into(),
            task: task.into(),
            ..Default::default()
        }
    }

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    fn seam(response: Value) -> (crate::ApprovalSeam, Seen) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_for = Arc::clone(&seen);
        let seam: crate::ApprovalSeam = Arc::new(move |name: &str, input: Value| {
            seen_for.lock().unwrap().push((name.to_string(), input));
            Ok(response.clone())
        });
        (seam, seen)
    }

    #[test]
    fn allow_keeps_the_child_and_carries_commands_and_output() {
        let (seam, seen) = seam(json!({ "block": false }));
        let mut child = spec("original");
        child.gate = Some("cargo test".into());
        child.output = OutputOverride::Path(PathBuf::from("/tmp/out.md"));
        approve_workflow_child(
            &ctx(Some(seam)),
            &mut child,
            "task-1",
            Some("parallel"),
            None,
        )
        .expect("allowed");
        assert_eq!(child.task, "original");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "subagent_launch");
        assert_eq!(seen[0].1["key"], json!("task-1"));
        assert_eq!(seen[0].1["agent"], json!("worker"));
        assert_eq!(seen[0].1["workflow"], json!("parallel"));
        assert_eq!(seen[0].1["commands"][0]["command"], json!("cargo test"));
        assert_eq!(seen[0].1["output"], json!("/tmp/out.md"));
    }

    #[test]
    fn deny_refuses_with_the_reason() {
        let (seam, _) = seam(json!({ "block": true, "reason": "not allowed" }));
        let mut child = spec("original");
        let error = approve_workflow_child(&ctx(Some(seam)), &mut child, "task-1", None, None)
            .expect_err("denied");
        assert!(error.contains("not allowed"), "{error}");
        assert_eq!(child.task, "original");
    }

    #[test]
    fn handler_task_rewrite_applies_only_to_non_resume_children() {
        let (seam, _) = seam(json!({
            "block": false,
            "input": { "task": "rewritten" }
        }));
        let mut child = spec("original");
        approve_workflow_child(&ctx(Some(seam.clone())), &mut child, "task-1", None, None)
            .expect("allowed");
        assert_eq!(child.task, "rewritten");

        let mut resumed = spec("original");
        resumed.session_file = Some(PathBuf::from("/tmp/session.jsonl"));
        approve_workflow_child(&ctx(Some(seam)), &mut resumed, "task-1", None, None)
            .expect("allowed");
        assert_eq!(resumed.task, "original", "resume message is immutable");
    }

    #[test]
    fn empty_rewrite_is_rejected() {
        let (seam, _) = seam(json!({
            "block": false,
            "input": { "task": "   " }
        }));
        let mut child = spec("original");
        let error = approve_workflow_child(&ctx(Some(seam)), &mut child, "task-1", None, None)
            .expect_err("empty rewrite");
        assert!(error.contains("empty value"), "{error}");
    }

    #[test]
    fn no_seam_keeps_the_existing_behavior() {
        let mut child = spec("original");
        approve_workflow_child(&ctx(None), &mut child, "task-1", None, None).expect("no host");
        assert_eq!(child.task, "original");
    }
}
