//! Chain (sequential) runs (FR-P1-02 / FR-P1-03): `steps: [...]` executes
//! children in order, feeding each step the previous step's output via
//! `{previous}`/`{task}`/`{outputs.<name>}` interpolation, with step-level
//! output/reads/skill overrides, a per-run scratch directory, and
//! stop-on-failure returning completed steps.
//!
//! Port of pi-subagents `src/runs/foreground/chain-execution.ts` (sequential
//! step loop + interpolation L1322-1333), `src/shared/settings.ts`
//! (`resolveStepBehavior` L272-299, `buildChainInstructions` L377-425,
//! `resolveChainPath` L351) and `src/runs/shared/chain-outputs.ts`
//! (`{outputs.name}` bindings).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::PluginRuntime;
use crate::agents::discover::{self, AgentConfig, ContextMode};
use crate::p1::launch_child::{self, ChildSpec, OutputOverride, RunCtx};

/// `CHAIN_DIR_MAX_AGE_MS` (settings.ts:11): 24h scratch retention.
pub const CHAIN_DIR_MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;

const INITIAL_PROGRESS_CONTENT: &str = "# Chain Progress\n\n## Status\n\n- Started\n";

#[derive(Debug, Clone)]
pub struct StepSpec {
    pub agent_name: String,
    /// Raw task template; `{task}`/`{previous}`/`{outputs.x}` interpolated at
    /// execution. Empty → default template (`{task}` first, `{previous}` rest).
    pub task_template: String,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub context: Option<ContextMode>,
    /// #1303 `context: "profile"` — see [`ChildSpec::context_profile`].
    pub context_profile: bool,
    pub output: OutputOverride,
    /// #1305 per-step `outputMode` (inline | file-only).
    pub output_mode: Option<String>,
    pub reads: Option<Vec<String>>,
    pub skills: Option<Vec<String>>,
    pub progress: bool,
    /// Named output binding (`as:`) for `{outputs.<name>}` references.
    pub binding: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Per-step `cwd` override (ADR-0018 steps schema).
    pub cwd: Option<PathBuf>,
    /// Per-step `gate` command (ADR-0018 steps schema): runs after the step,
    /// failure fails the step.
    pub gate: Option<String>,
}

/// Parse and validate the `steps` array.
pub fn parse_steps(steps: &Value) -> Result<Vec<StepSpec>, String> {
    let Some(items) = steps.as_array() else {
        return Err("steps must be an array of step objects.".to_string());
    };
    if items.is_empty() {
        return Err("steps must contain at least one step.".to_string());
    }
    let mut specs = Vec::new();
    let mut bindings = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(format!("steps[{index}] must be an object."));
        };
        let agent_name = object
            .get("agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("steps[{index}] is missing a non-empty agent."))?;
        let binding = object
            .get("as")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string);
        if let Some(binding) = &binding
            && !bindings.insert(binding.clone())
        {
            return Err(format!(
                "Duplicate output binding '{binding}' in steps; each `as` name must be unique."
            ));
        }
        // V19-03 S31 (upstream #3207): reject unknown step fields instead of
        // silently dropping them, with the outer-call pointer for call-level
        // options.
        const STEP_FIELDS: [&str; 15] = [
            "agent",
            "task",
            "model",
            "thinking",
            "context",
            "output",
            "outputMode",
            "reads",
            "skill",
            "skills",
            "progress",
            "as",
            "timeoutMs",
            "cwd",
            "gate",
        ];
        for field in object.keys() {
            if STEP_FIELDS.contains(&field.as_str()) {
                continue;
            }
            return Err(match field.as_str() {
                "worktree" => format!(
                    "steps[{index}].worktree is not supported inside a chain step; set worktree on the outer call. No child was launched."
                ),
                "output" => format!(
                    "steps[{index}].output is not supported inside a chain step; set output on the outer call to write one file per child. No child was launched."
                ),
                other => format!(
                    "steps[{index}].{other} is not supported inside a chain step (supported: {}). No child was launched.",
                    STEP_FIELDS.join(", ")
                ),
            });
        }
        let output = match object.get("output") {
            Some(Value::Bool(false)) => OutputOverride::Disabled,
            Some(Value::String(path)) if !path.trim().is_empty() => {
                OutputOverride::Path(crate::paths::expand_tilde_and_resolve(path))
            }
            _ => OutputOverride::Inherit,
        };
        let reads = match object.get("reads") {
            Some(Value::String(raw)) => Some(
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>(),
            ),
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            ),
            _ => None,
        };
        let skills = match object.get("skill") {
            Some(Value::String(raw)) => Some(
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>(),
            ),
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            ),
            _ => None,
        };
        specs.push(StepSpec {
            agent_name: agent_name.to_string(),
            task_template: object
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
            output,
            output_mode: match object.get("outputMode").and_then(Value::as_str) {
                Some("inline") | Some("file-only") => object
                    .get("outputMode")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            },
            reads,
            skills,
            progress: object
                .get("progress")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            binding,
            timeout_ms: match object.get("timeoutMs") {
                Some(Value::Number(n)) if n.is_u64() && n.as_u64().unwrap_or(0) > 0 => n.as_u64(),
                _ => None,
            },
            cwd: object
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(crate::paths::expand_tilde_and_resolve),
            gate: object
                .get("gate")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string),
        });
    }
    Ok(specs)
}

/// `getProjectChainRunsDir` (artifacts.ts:142): `<cwd>/.rpi/subagents/chain-runs`.
pub fn project_chain_runs_dir(cwd: &Path) -> PathBuf {
    crate::paths::get_project_config_dir(cwd)
        .join("subagents")
        .join("chain-runs")
}

/// `createChainDir` (settings.ts:188): scratch root by artifact preference —
/// project scope under `.rpi/subagents/chain-runs/<runId>`, temp scope under
/// the plugin temp root.
pub fn create_chain_dir(ctx: &RunCtx) -> PathBuf {
    let root = match ctx.config.artifact_dir_preference() {
        "temp" => crate::paths::temp_root_dir().join("chain-runs"),
        _ => project_chain_runs_dir(&ctx.base_cwd),
    };
    let dir = root.join(&ctx.run_id);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// `cleanupOldChainDirs` (settings.ts:197-215): drop chain dirs older than
/// 24h from the given root.
pub fn cleanup_old_chain_dirs(root: &Path, max_age_ms: u64) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let now = crate::artifacts::now_millis();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if now.saturating_sub(modified) > max_age_ms {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// `resolveChainPath` (settings.ts:351): `~` expansion, absolute passthrough,
/// relative against the chain dir.
pub fn resolve_chain_path(file_path: &str, chain_dir: &Path) -> PathBuf {
    // `resolveChainPath` (settings.ts:241-244): expand `~`, then relative
    // paths join the chain directory — NOT the process cwd. Resolving
    // relative to cwd made `reads: ["context.md"]` depend on whatever file
    // happened to exist in the invocation directory.
    let expanded = crate::paths::normalize_path(file_path);
    if expanded.is_absolute() {
        expanded
    } else {
        chain_dir.join(expanded)
    }
}

/// `resolveExistingReadInstructionPaths` (settings.ts:347): only reads that
/// exist survive into the instruction.
fn existing_read_paths(reads: &[String], chain_dir: &Path) -> Vec<PathBuf> {
    reads
        .iter()
        .map(|r| resolve_chain_path(r, chain_dir))
        .filter(|p| p.exists())
        .collect()
}

/// `{outputs.name}` references (`OUTPUT_REF_PATTERN`, chain-outputs.ts:5).
fn resolve_output_references(template: &str, outputs: &BTreeMap<String, String>) -> String {
    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{outputs.") {
        result.push_str(&rest[..start]);
        let after = &rest[start + "{outputs.".len()..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                match outputs.get(name) {
                    Some(value) => result.push_str(value),
                    None => result.push_str(&rest[start..start + "{outputs.".len() + end + 1]),
                }
                rest = &after[end + 1..];
            }
            None => {
                result.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    result.push_str(rest);
    result
}

/// Interpolation order (chain-execution.ts L1322-1333 + L339-353):
/// `{outputs.x}` first, then `{task}`, then `{previous}`, then `{chain_dir}`.
pub fn interpolate_task(
    template: &str,
    default_template: &str,
    original_task: &str,
    previous_output: Option<&str>,
    outputs: &BTreeMap<String, String>,
    chain_dir: &Path,
) -> String {
    let effective = if template.trim().is_empty() {
        default_template
    } else {
        template
    };
    let referenced = resolve_output_references(effective, outputs);
    let previous = previous_output.unwrap_or("");
    referenced
        .replace("{task}", original_task)
        .replace("{previous}", previous)
        .replace("{chain_dir}", &chain_dir.to_string_lossy())
}

/// `buildChainInstructions` (settings.ts:377-425): read/output prefix lines
/// and progress/previous-output suffix.
pub fn build_chain_instructions(
    reads: &[String],
    output_path: Option<&Path>,
    progress: bool,
    is_first_progress_agent: bool,
    previous_summary: Option<&str>,
    chain_dir: &Path,
) -> (String, String) {
    let mut prefix_parts: Vec<String> = Vec::new();
    let mut suffix_parts: Vec<String> = Vec::new();
    let files = existing_read_paths(reads, chain_dir);
    if !files.is_empty() {
        let joined = files
            .iter()
            .map(|f| f.to_string_lossy().to_string())
            .collect::<Vec<String>>()
            .join(", ");
        prefix_parts.push(format!("[Read from: {joined}]"));
    }
    if let Some(output) = output_path {
        prefix_parts.push(format!("[Write to: {}]", output.to_string_lossy()));
    }
    if progress {
        let progress_path = chain_dir.join("progress.md");
        if is_first_progress_agent {
            suffix_parts.push(format!(
                "Create and maintain progress at: {}",
                progress_path.to_string_lossy()
            ));
        } else {
            suffix_parts.push(format!(
                "Update progress at: {}",
                progress_path.to_string_lossy()
            ));
        }
    }
    if let Some(summary) = previous_summary {
        let trimmed = summary.trim();
        if !trimmed.is_empty() {
            suffix_parts.push(format!("Previous step output:\n{trimmed}"));
        }
    }
    let prefix = if prefix_parts.is_empty() {
        String::new()
    } else {
        format!("{}\n\n", prefix_parts.join("\n"))
    };
    let suffix = if suffix_parts.is_empty() {
        String::new()
    } else {
        format!("\n\n---\n{}", suffix_parts.join("\n"))
    };
    (prefix, suffix)
}

/// One executed step's result.
#[derive(Debug, Clone)]
pub struct StepOutcome {
    pub index: usize,
    pub agent: String,
    pub output: String,
    pub exit_code: i32,
    pub error: Option<String>,
    /// Terminal fields projected into the async step document
    /// (R7.1.6.1/.2): effective thinking, timeout flag, and the process
    /// signal that ended the child (additive to the v0.1.3 shape).
    pub thinking: Option<String>,
    pub timed_out: bool,
    pub process_signal: Option<String>,
    pub details: Value,
    /// The raw child result (foreground-history/resume projection).
    pub result: crate::runner::foreground::ForegroundRunResult,
}

/// Run the chain sequentially (chain-execution.ts executeChain sequential
/// loop, P1 structured subset): stop on first failure, return every completed
/// step plus the failure.
pub fn run_chain(
    steps: &[StepSpec],
    agents: &[AgentConfig],
    ctx: &RunCtx,
    runtime: &PluginRuntime,
    original_task: &str,
) -> Result<(Vec<StepOutcome>, Option<StepOutcome>), String> {
    runtime.block_on(run_chain_async(steps, agents, ctx, original_task))
}

/// Chain-mode streaming projection (TE09 FR-B, chain-execution.ts:448-479):
/// the completed steps' terminal details + progress snapshots that every
/// in-flight step frame re-wraps into `{mode:"chain", ...}`.
#[derive(Default)]
struct ChainStreamProjection {
    results: Vec<Value>,
    progress: Vec<Value>,
}

/// Terminal per-step progress (`compactCompletedProgress` shape over the
/// finished child): the AgentProgress field set with the final status.
fn terminal_step_progress(
    index: usize,
    agent: &str,
    result: &crate::runner::foreground::ForegroundRunResult,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("index".to_string(), json!(index as u32));
    map.insert("agent".to_string(), json!(agent));
    map.insert(
        "status".to_string(),
        json!(if result.exit_code == 0 {
            "completed"
        } else {
            "failed"
        }),
    );
    map.insert("task".to_string(), json!("[prompt redacted]"));
    map.insert("recentTools".to_string(), json!([]));
    map.insert("recentOutput".to_string(), json!([]));
    map.insert("toolCount".to_string(), json!(result.tool_count));
    map.insert("turnCount".to_string(), json!(result.turns));
    let input_tokens = result
        .usage
        .get("input")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = result
        .usage
        .get("output")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    map.insert("tokens".to_string(), json!(input_tokens + output_tokens));
    if let Some(model) = &result.model {
        map.insert("model".to_string(), json!(model));
    }
    map.insert("inputTokens".to_string(), json!(input_tokens));
    map.insert("outputTokens".to_string(), json!(output_tokens));
    map.insert("durationMs".to_string(), json!(result.duration_ms));
    Value::Object(map)
}

/// #2507 (TE45): resolve every step's literal agent name before any child
/// launches. The structural chain surface has no runtime-computed agent
/// names, so every name is checkable up front; a misspelled later step fails
/// the chain before the earlier steps run.
fn resolve_step_agents<'a>(
    steps: &[StepSpec],
    agents: &'a [AgentConfig],
) -> Result<Vec<&'a AgentConfig>, String> {
    steps
        .iter()
        .map(|step| {
            discover::resolve_agent_name(agents, &step.agent_name)?
                .ok_or_else(|| discover::unknown_agent_error(&step.agent_name, agents))
        })
        .collect()
}

/// Reject unknown step agents before any dispatch-side side effect
/// (v0.1.6 review round 2, B1/B2): the dispatch paths call this before
/// budget reservation and run-directory creation, and `run_chain_async`
/// runs its own resolution first so a direct call cannot create the chain
/// directory for a chain that cannot start.
pub fn validate_step_agents(steps: &[StepSpec], agents: &[AgentConfig]) -> Result<(), String> {
    resolve_step_agents(steps, agents).map(|_| ())
}

/// Per-step lifecycle events for async chain runs. `Started` fires
/// immediately before the child launches (pending → running, upstream
/// subagent-runner.ts:4540-4550); `Finished` fires as soon as that step
/// settles so its terminal fields land while the rest of the chain runs
/// (upstream writes each step terminal inside the loop, :4704-4712).
#[derive(Debug, Clone)]
pub enum ChainStepEvent {
    Started {
        index: usize,
    },
    Finished {
        outcome: Box<StepOutcome>,
    },
    /// The child never produced an outcome (spawn/dispatch failure); the
    /// started step must still leave `running`.
    Failed {
        index: usize,
        error: String,
    },
    /// V110-03 FR-D: the step did not launch because an interrupt paused the
    /// run at the previous step; the async sink records it as `paused`.
    Paused {
        index: usize,
    },
    /// A stop request arrived before this step started; queued steps settle
    /// without launching a child.
    Stopped {
        index: usize,
    },
}

/// Sink receiving the per-step chain lifecycle events.
pub type ChainStepSink = Arc<dyn Fn(ChainStepEvent) + Send + Sync>;

/// Synthesize the terminal outcome for a step that never launched because
/// the run-wide usage budget was exhausted. Kept in the same shape as a
/// normal failed `StepOutcome` so history/status/resume see a terminal step.
fn budget_exhausted_outcome(index: usize, agent: &str, message: &str) -> StepOutcome {
    terminal_without_launch(index, agent, 1, message)
}

/// Synthesize a stopped/failed step outcome for a step that never launched.
fn terminal_without_launch(
    index: usize,
    agent: &str,
    exit_code: i32,
    message: &str,
) -> StepOutcome {
    StepOutcome {
        result: crate::runner::foreground::ForegroundRunResult {
            exit_code,
            error: Some(message.to_string()),
            final_output: message.to_string(),
            ..crate::runner::foreground::ForegroundRunResult::default()
        },
        index,
        agent: agent.to_string(),
        output: message.to_string(),
        exit_code,
        error: Some(message.to_string()),
        thinking: None,
        timed_out: false,
        process_signal: None,
        details: json!({
            "index": index,
            "agent": agent,
            "task": "[prompt redacted]",
            "exitCode": exit_code,
            "error": message,
            "finalOutput": message,
        }),
    }
}

/// V110-03 FR-D: the paused projection of a chain step that must not launch
/// because an interrupt paused the run at the previous step (upstream
/// `pausedStepResult`, subagent-runner.ts:2524-2532 @ v0.90.0: exit 0,
/// `interrupted: true`, no error).
fn paused_without_launch(index: usize, agent: &str) -> StepOutcome {
    let message = "Paused after interrupt. Waiting for explicit next action.";
    StepOutcome {
        result: crate::runner::foreground::ForegroundRunResult {
            exit_code: 0,
            error: None,
            final_output: message.to_string(),
            ..crate::runner::foreground::ForegroundRunResult::default()
        },
        index,
        agent: agent.to_string(),
        output: message.to_string(),
        exit_code: 0,
        error: None,
        thinking: None,
        timed_out: false,
        process_signal: None,
        details: json!({
            "index": index,
            "agent": agent,
            "task": "[prompt redacted]",
            "exitCode": 0,
            "interrupted": true,
            "finalOutput": message,
        }),
    }
}

/// Async core (see [`run_chain`]) — direct call from runtime tasks.
pub async fn run_chain_async(
    steps: &[StepSpec],
    agents: &[AgentConfig],
    ctx: &RunCtx,
    original_task: &str,
) -> Result<(Vec<StepOutcome>, Option<StepOutcome>), String> {
    // Foreground runs carry a user-abort probe; it must stop the chain
    // between steps just like the async control handle does.
    let control_probe: Option<crate::p1::parallel::RunControlProbe> =
        ctx.abort_probe.clone().map(|probe| {
            std::sync::Arc::new(move || crate::p1::parallel::RunControlFlags {
                stop_requested: probe(),
                interrupt_requested: false,
                drain_requested: false,
            }) as crate::p1::parallel::RunControlProbe
        });
    run_chain_async_with_step_sink(
        steps,
        agents,
        ctx,
        original_task,
        None,
        control_probe.as_ref(),
    )
    .await
}

/// [`run_chain_async`] with per-step lifecycle notifications.
pub async fn run_chain_async_with_step_sink(
    steps: &[StepSpec],
    agents: &[AgentConfig],
    ctx: &RunCtx,
    original_task: &str,
    on_step: Option<ChainStepSink>,
    control_probe: Option<&crate::p1::parallel::RunControlProbe>,
) -> Result<(Vec<StepOutcome>, Option<StepOutcome>), String> {
    // #2507 (TE45) + v0.1.6 review round 2 (B2): resolve every step's
    // literal agent name before the chain directory (and its progress file)
    // is created — a misspelled name must have no side effects at all.
    let resolved_step_agents = resolve_step_agents(steps, agents)?;
    let chain_dir = create_chain_dir(ctx);
    let progress_requested = steps.iter().any(|s| s.progress);
    if progress_requested {
        // `writeInitialProgressFile` (settings.ts:371).
        let _ = std::fs::create_dir_all(&chain_dir);
        let _ = std::fs::write(chain_dir.join("progress.md"), INITIAL_PROGRESS_CONTENT);
    }
    let usage_budget = ctx.usage_budget.clone();
    let mut accumulated_cost = 0.0f64;
    let outputs: std::sync::Arc<std::sync::Mutex<BTreeMap<String, String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(BTreeMap::new()));
    let projection = std::sync::Arc::new(std::sync::Mutex::new(ChainStreamProjection::default()));
    // chainAgents (types.ts:1052): the declared step agent list.
    let chain_agents: Vec<String> = steps.iter().map(|step| step.agent_name.clone()).collect();
    let total_steps = steps.len();
    let mut completed: Vec<StepOutcome> = Vec::new();
    let mut previous_output: Option<String> = None;
    let mut first_progress_seen = false;
    for (index, step) in steps.iter().enumerate() {
        // S29 (#3202): a drain settles every remaining step as stopped and
        // lets the already-started chain finish its current child.
        if control_probe.is_some_and(|probe| probe().drain_requested) {
            let message = "Workflow draining; child not started.";
            if let Some(on_step) = &on_step {
                for (remaining, _) in steps.iter().enumerate().skip(index) {
                    on_step(ChainStepEvent::Stopped { index: remaining });
                }
            }
            return Ok((
                completed,
                Some(terminal_without_launch(
                    index,
                    &steps[index].agent_name,
                    -1,
                    message,
                )),
            ));
        }
        // A stop request settles the current and every remaining step as
        // stopped without launching another child (upstream checks
        // `stopped` before each sequential step, subagent-runner.ts:4451).
        if control_probe.is_some_and(|probe| probe().stop_requested) {
            let message = "Stopped before completion.";
            if let Some(on_step) = &on_step {
                for (remaining, _) in steps.iter().enumerate().skip(index) {
                    on_step(ChainStepEvent::Stopped { index: remaining });
                }
            }
            // Report the unlaunched step so the foreground path cannot treat
            // an aborted chain as success; the async path additionally sees
            // `handle.control.stop_requested` and finishes as stopped.
            return Ok((
                completed,
                Some(terminal_without_launch(
                    index,
                    &steps[index].agent_name,
                    -1,
                    message,
                )),
            ));
        }
        // V110-03 FR-D: an interrupt pauses the chain at the settled step — no
        // further child launches (upstream `if (interrupted) return
        // pausedStepResult(...)`, subagent-runner.ts:4190 @ v0.90.0). The step
        // (and every remaining one) projects as paused; the async path's
        // `finish_failed` sees `interrupt_requested` and pauses the run.
        if control_probe.is_some_and(|probe| probe().interrupt_requested) {
            if let Some(on_step) = &on_step {
                for remaining in index..steps.len() {
                    on_step(ChainStepEvent::Paused { index: remaining });
                }
            }
            return Ok((
                completed,
                Some(paused_without_launch(index, &steps[index].agent_name)),
            ));
        }
        let agent = resolved_step_agents[index];
        let default_template = if index == 0 { "{task}" } else { "{previous}" };
        let outputs_snapshot = outputs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let task = interpolate_task(
            &step.task_template,
            default_template,
            original_task,
            previous_output.as_deref(),
            &outputs_snapshot,
            &chain_dir,
        );
        // Step-level behavior resolution (resolveStepBehavior L272-299):
        // step override > agent frontmatter > false.
        let output_override = match &step.output {
            OutputOverride::Path(path) => {
                Some(resolve_chain_path(&path.to_string_lossy(), &chain_dir))
            }
            OutputOverride::Disabled => None,
            OutputOverride::Inherit => agent
                .output
                .as_deref()
                .map(|raw| resolve_chain_path(raw, &chain_dir)),
        };
        let reads: Vec<String> = step
            .reads
            .clone()
            .unwrap_or_else(|| agent.default_reads.clone());
        let skills = step.skills.clone().unwrap_or_else(|| agent.skills.clone());
        let progress = step.progress || agent.default_progress;
        let is_first_progress = progress && !first_progress_seen;
        if progress {
            first_progress_seen = true;
        }
        let (prefix, suffix) = build_chain_instructions(
            &reads,
            output_override.as_deref(),
            progress,
            is_first_progress,
            previous_output.as_deref(),
            &chain_dir,
        );
        let full_task = format!("{prefix}{task}{suffix}");
        let mut spec = ChildSpec {
            agent_name: agent.name.clone(),
            task: full_task,
            // The structured chain has no label field (R110-S17: only direct
            // launches and `args.tasks[]` items carry one).
            label: None,
            model: step.model.clone(),
            thinking: step.thinking.clone(),
            context: step.context,
            context_profile: step.context_profile,
            cwd: step.cwd.clone(),
            inherited_output: None,
            output: match output_override {
                Some(path) => OutputOverride::Path(path),
                None => OutputOverride::Disabled,
            },
            output_mode: step.output_mode.clone(),
            timeout_ms: step.timeout_ms,
            child_index: index as u32,
            skills: Some(skills),
            gate: step.gate.clone(),
            turn_budget: None,
            tool_budget: None,
            output_schema: None,
            session_file: None,
            steer_inbox: None,
            skill_fallback_cwd: Some(ctx.base_cwd.clone()),
            skill_primary_cwd: Some(chain_dir.clone()),
        };
        // Usage-budget gate (FR-P1-09, usage-budget.ts): exhausted budgets
        // skip the launch instead of running over.
        if !crate::p1::acceptance::usage_budget_allows_launch(
            usage_budget.as_ref(),
            accumulated_cost,
        )? {
            // Upstream marks the run failed/partial at budget exhaustion;
            // silently breaking here used to report a complete run with
            // pending steps. Settle this step and every remaining step with
            // the budget diagnostic.
            let message = "Usage budget exhausted.".to_string();
            if let Some(on_step) = &on_step {
                for (remaining, remaining_step) in steps.iter().enumerate().skip(index) {
                    on_step(ChainStepEvent::Finished {
                        outcome: Box::new(budget_exhausted_outcome(
                            remaining,
                            &remaining_step.agent_name,
                            &message,
                        )),
                    });
                }
            }
            return Ok((
                completed,
                Some(budget_exhausted_outcome(index, &step.agent_name, &message)),
            ));
        }
        // V19-03 S13/S46: approval after interpolation (the handler sees the
        // final `{previous}` text) and before the child starts.
        if let Err(reason) = crate::p1::launch_child::approve_workflow_child(
            ctx,
            &mut spec,
            &format!("step-{index}"),
            Some("chain"),
            Some(agent),
        ) {
            if let Some(on_step) = &on_step {
                on_step(ChainStepEvent::Finished {
                    outcome: Box::new(budget_exhausted_outcome(index, &step.agent_name, &reason)),
                });
            }
            return Ok((
                completed,
                Some(budget_exhausted_outcome(index, &step.agent_name, &reason)),
            ));
        }
        if let Some(on_step) = &on_step {
            on_step(ChainStepEvent::Started { index });
        }
        // TE09 FR-B (chain-execution.ts:448-479): under a dispatch sink every
        // step's streaming frame is re-wrapped as a chain-mode snapshot —
        // accumulated terminal results/progress + the live step frame,
        // chainAgents/totalSteps/currentStepIndex/outputs riding along.
        let mut step_ctx = ctx.clone();
        if let Some(sink) = ctx.frame_sink.clone() {
            let projection = projection.clone();
            let outputs = outputs.clone();
            let chain_agents = chain_agents.clone();
            step_ctx.frame_sink = Some(Arc::new(move |text: &str, details: &Value| {
                let (mut results, mut progress) = {
                    let projection = projection.lock().unwrap_or_else(|e| e.into_inner());
                    (projection.results.clone(), projection.progress.clone())
                };
                results.extend(details["results"].as_array().cloned().unwrap_or_default());
                progress.extend(details["progress"].as_array().cloned().unwrap_or_default());
                let outputs_json: Value = {
                    let outputs = outputs.lock().unwrap_or_else(|e| e.into_inner());
                    outputs
                        .iter()
                        .map(|(key, value)| (key.clone(), json!(value)))
                        .collect()
                };
                let chain_details = json!({
                    "mode": "chain",
                    "results": results,
                    "progress": progress,
                    "controlEvents": details["controlEvents"].clone(),
                    "chainAgents": chain_agents,
                    "totalSteps": total_steps,
                    "currentStepIndex": index,
                    "outputs": outputs_json,
                });
                sink(text, &chain_details);
            }));
        }
        let outcome = match launch_child::run_child_async(&spec, agent, &step_ctx).await {
            Ok(outcome) => outcome,
            Err(error) => {
                if let Some(on_step) = &on_step {
                    on_step(ChainStepEvent::Failed {
                        index,
                        error: error.clone(),
                    });
                }
                return Err(error);
            }
        };
        accumulated_cost += outcome
            .result
            .usage
            .get("cost")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let details = step_details(index, &outcome);
        let step_outcome = StepOutcome {
            result: outcome.result.clone(),
            index,
            agent: outcome.agent_name.clone(),
            output: outcome.result.final_output.clone(),
            exit_code: outcome.result.exit_code,
            error: outcome.result.error.clone(),
            thinking: outcome.result.thinking.clone(),
            timed_out: outcome.result.timed_out,
            process_signal: outcome.result.process_signal.clone(),
            details,
        };
        if let Some(on_step) = &on_step {
            on_step(ChainStepEvent::Finished {
                outcome: Box::new(step_outcome.clone()),
            });
        }
        // Terminal projection into the chain accumulator (FR-B): the next
        // step's frames carry this step's final details + progress.
        {
            let mut projection = projection.lock().unwrap_or_else(|e| e.into_inner());
            projection.results.push(step_outcome.details.clone());
            projection.progress.push(terminal_step_progress(
                index,
                &outcome.agent_name,
                &outcome.result,
            ));
        }
        if outcome.result.exit_code != 0 {
            return Ok((completed, Some(step_outcome)));
        }
        if let Some(binding) = &step.binding {
            outputs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(binding.clone(), outcome.result.final_output.clone());
        }
        previous_output = Some(outcome.result.final_output);
        completed.push(step_outcome);
    }
    Ok((completed, None))
}

/// One chain step's result details. The flat `activityState`/`lastActivityAt`/
/// `controlEvents` fields let the synchronous `steps` result aggregate the
/// guard state (TE51 §7.9) exactly like a child `single` detail.
fn step_details(index: usize, outcome: &launch_child::ChildOutcome) -> Value {
    let mut details = json!({
        "index": index,
        "agent": outcome.agent_name,
        "task": "[prompt redacted]",
        "context": outcome.context.as_str(),
        "exitCode": outcome.result.exit_code,
        "usage": outcome.result.usage,
        "timedOut": outcome.result.timed_out,
    });
    if let Some(error) = &outcome.result.error {
        details["error"] = json!(error);
    }
    // #2653 (9bc8f2d1): unfinished streamed text recovered on timeout or
    // a child error is labeled and marked partial.
    if outcome.result.output_partial {
        details["outputPartial"] = json!(true);
    }
    if let Some(signal) = &outcome.result.process_signal {
        details["processSignal"] = json!(signal);
    }
    if let Some(thinking) = &outcome.result.thinking {
        details["thinking"] = json!(thinking);
    }
    if let Some(paths) = &outcome.result.artifact_paths {
        details["artifactPaths"] = paths.to_json();
    }
    if let Some(activity) = outcome.result.activity_state {
        details["activityState"] = json!(activity.as_str());
    }
    if let Some(last_activity) = outcome.result.last_activity_at {
        details["lastActivityAt"] = json!(last_activity);
    }
    if !outcome.result.control_events.is_empty() {
        details["controlEvents"] = json!(outcome.result.control_events);
    }
    details["finalOutput"] = json!(outcome.result.final_output);
    if let Some(saved) = &outcome.saved_output_path {
        details["savedOutputPath"] = json!(saved.to_string_lossy());
    }
    details
}

/// Build a settled child outcome for the detail-shape test.
#[cfg(test)]
fn test_outcome(
    result: crate::runner::foreground::ForegroundRunResult,
) -> launch_child::ChildOutcome {
    launch_child::ChildOutcome {
        agent_name: "worker".to_string(),
        context: crate::agents::discover::ContextMode::Fresh,
        result,
        saved_output_path: None,
        tool_budget: None,
        session_name: None,
        output_mode: "inline",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_rejects_unknown_fields_with_context() {
        let error = parse_steps(&serde_json::json!([{
            "agent": "scout",
            "task": "t",
            "mystery": true
        }]))
        .expect_err("unknown field");
        assert!(error.contains("steps[0].mystery"), "{error}");
        assert!(error.contains("No child was launched"), "{error}");
    }

    #[test]
    fn steps_accept_per_child_cwd_and_model() {
        let steps = serde_json::json!([{
            "agent": "scout",
            "task": "t",
            "cwd": "/tmp/per-step",
            "model": "provider/model"
        }]);
        let specs = parse_steps(&steps).unwrap();
        assert_eq!(
            specs[0].cwd.as_deref(),
            Some(std::path::Path::new("/tmp/per-step"))
        );
        assert_eq!(specs[0].model.as_deref(), Some("provider/model"));
    }

    #[test]
    fn output_references_resolve() {
        let mut outputs = BTreeMap::new();
        outputs.insert("scan".to_string(), "the scan".to_string());
        let text =
            resolve_output_references("Combine {outputs.scan} and {outputs.missing}", &outputs);
        assert_eq!(text, "Combine the scan and {outputs.missing}");
        // Unclosed reference passes through untouched.
        let text = resolve_output_references("tail {outputs.scan", &outputs);
        assert_eq!(text, "tail {outputs.scan");
    }

    #[test]
    fn interpolation_order_and_defaults() {
        let mut outputs = BTreeMap::new();
        outputs.insert("ctx".to_string(), "CONTEXT".to_string());
        let chain_dir = PathBuf::from("/tmp/chain");
        // Empty template → default ({task} first step, {previous} later).
        let text = interpolate_task("", "{task}", "ORIGINAL", None, &outputs, &chain_dir);
        assert_eq!(text, "ORIGINAL");
        let text = interpolate_task(
            "",
            "{previous}",
            "ORIGINAL",
            Some("PREV"),
            &outputs,
            &chain_dir,
        );
        assert_eq!(text, "PREV");
        // Full stack: outputs → task → previous → chain_dir.
        let text = interpolate_task(
            "{outputs.ctx} | {task} | {previous} | {chain_dir}",
            "{task}",
            "T",
            Some("P"),
            &outputs,
            &chain_dir,
        );
        assert_eq!(text, "CONTEXT | T | P | /tmp/chain");
    }

    #[test]
    fn chain_instructions_prefix_and_suffix() {
        let chain_dir = PathBuf::from("/tmp/chain-x");
        std::fs::create_dir_all(&chain_dir).unwrap();
        std::fs::write(chain_dir.join("context.md"), "x").unwrap();
        let (prefix, suffix) = build_chain_instructions(
            &["context.md".to_string(), "absent.md".to_string()],
            Some(&chain_dir.join("plan.md")),
            true,
            true,
            Some(" prev "),
            &chain_dir,
        );
        assert!(prefix.starts_with("[Read from: "));
        assert!(
            prefix.contains(&chain_dir.join("context.md").to_string_lossy().to_string()),
            "relative reads resolve under the chain dir: {prefix}"
        );
        assert!(!prefix.contains("absent.md"));
        assert!(prefix.contains("[Write to: /tmp/chain-x/plan.md]"));
        assert!(prefix.ends_with("\n\n"));
        assert!(suffix.starts_with("\n\n---\n"));
        assert!(suffix.contains("Create and maintain progress at:"));
        assert!(suffix.contains("Previous step output:\nprev"));
        let _ = std::fs::remove_dir_all(&chain_dir);
    }

    #[test]
    fn step_parsing_and_binding_validation() {
        let steps = json!([
            {"agent": "scout"},
            {"agent": "worker", "as": "plan", "reads": "a.md, b.md", "skill": "s1,s2"},
            {"agent": "worker", "as": "plan"}
        ]);
        assert!(parse_steps(&steps).is_err());
        let steps = json!([
            {"agent": "scout"},
            {"agent": "worker", "as": "plan", "reads": "a.md, b.md", "skill": "s1,s2"}
        ]);
        let parsed = parse_steps(&steps).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].binding.as_deref(), Some("plan"));
        assert_eq!(parsed[1].reads.as_deref().map(|v| v.len()), Some(2));
        assert_eq!(parsed[1].skills.as_deref().map(|v| v.len()), Some(2));
        assert!(parse_steps(&json!([])).is_err());
        assert!(parse_steps(&json!([{"task": "no agent"}])).is_err());
    }

    #[test]
    fn chain_step_agents_resolve_before_any_child_launch() {
        // #2507: a misspelled later step fails the whole chain up front.
        let agents = crate::agents::builtin::load_builtin_agents(None);
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "workr", "task": "ship"}
        ]))
        .unwrap();
        let error = resolve_step_agents(&steps, &agents).unwrap_err();
        assert!(
            error.starts_with("Unknown agent 'workr'. Did you mean 'worker'?"),
            "{error}"
        );
        assert!(error.contains("Available agents:"), "{error}");
        assert_eq!(
            validate_step_agents(&steps, &agents).unwrap_err(),
            error,
            "the dispatch-side preflight sees the same miss"
        );
        // A valid chain preflights clean; aliases still pass.
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "advisor", "task": "review"}
        ]))
        .unwrap();
        assert!(validate_step_agents(&steps, &agents).is_ok());
        // Valid chains resolve in order; aliases map to canonical names.
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "advisor", "task": "review"}
        ]))
        .unwrap();
        let resolved = resolve_step_agents(&steps, &agents).unwrap();
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].name, "scout");
        assert_eq!(resolved[1].name, "oracle");
    }

    /// B2: `run_chain_async` resolves every step agent before it creates
    /// the chain directory, so a misspelled later step has no side effects
    /// (the old order left `.rpi/subagents/chain-runs/<run_id>` behind).
    #[test]
    fn unknown_later_step_creates_no_chain_dir() {
        let agents = crate::agents::builtin::load_builtin_agents(None);
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "workr", "task": "ship"}
        ]))
        .unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "rpi-chain-preflight-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let ctx = RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: base.clone(),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "preflight1".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: base.join("sessions"),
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
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let error = runtime
            .block_on(run_chain_async(&steps, &agents, &ctx, "task"))
            .expect_err("unknown agent must fail the chain");
        assert!(
            error.starts_with("Unknown agent 'workr'. Did you mean 'worker'?"),
            "{error}"
        );
        let chain_dir = project_chain_runs_dir(&base).join(&ctx.run_id);
        assert!(
            !chain_dir.exists(),
            "failed preflight left {}",
            chain_dir.display()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stop_probe_prevents_the_next_chain_step_without_spawning() {
        let agents = crate::agents::builtin::load_builtin_agents(None);
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "worker", "task": "ship"}
        ]))
        .unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let base =
            std::env::temp_dir().join(format!("rpi-chain-stop-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let ctx = RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: base.clone(),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "stop1".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: base.join("sessions"),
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
        let probe: crate::p1::parallel::RunControlProbe =
            std::sync::Arc::new(|| crate::p1::parallel::RunControlFlags {
                stop_requested: true,
                interrupt_requested: false,
                drain_requested: false,
            });
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (completed, failed) = runtime
            .block_on(run_chain_async_with_step_sink(
                &steps,
                &agents,
                &ctx,
                "task",
                None,
                Some(&probe),
            ))
            .expect("stop is a normal terminal outcome");
        assert!(completed.is_empty());
        let failed = failed.expect("unlaunched step is reported");
        assert_eq!(failed.exit_code, -1);
        assert_eq!(failed.error.as_deref(), Some("Stopped before completion."));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn usage_budget_exhaustion_reports_a_failed_chain_without_spawning() {
        let agents = crate::agents::builtin::load_builtin_agents(None);
        let steps = parse_steps(&json!([
            {"agent": "scout", "task": "scan"},
            {"agent": "worker", "task": "ship"}
        ]))
        .unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let base =
            std::env::temp_dir().join(format!("rpi-chain-budget-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let ctx = RunCtx {
            settings: Default::default(),
            config: Default::default(),
            base_cwd: base.clone(),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "budget1".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: Some(json!({"costUsd": {"hard": 0.0}})),
            artifacts_dir: None,
            session_root: base.join("sessions"),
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
        let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
        let (completed, failed) = runtime
            .block_on(run_chain_async_with_step_sink(
                &steps, &agents, &ctx, "task", None, None,
            ))
            .expect("budget exhaustion is a terminal outcome");
        assert!(completed.is_empty());
        let failed = failed.expect("budget-exhausted step is reported");
        assert_eq!(failed.exit_code, 1);
        assert_eq!(failed.error.as_deref(), Some("Usage budget exhausted."));
        assert!(
            !base.join("sessions").exists(),
            "no child may spawn after budget exhaustion"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn step_details_carry_the_guard_control_state() {
        let mut result = crate::runner::foreground::ForegroundRunResult {
            exit_code: 0,
            final_output: "done".to_string(),
            activity_state: Some(crate::runner::control::ActivityState::NeedsAttention),
            last_activity_at: Some(42),
            ..crate::runner::foreground::ForegroundRunResult::default()
        };
        result.control_events = vec![crate::runner::control::ControlEvent {
            event_type: crate::runner::control::ControlEventType::NeedsAttention,
            from: None,
            to: crate::runner::control::ActivityState::NeedsAttention,
            ts: 42,
            agent: "worker".to_string(),
            index: Some(1),
            run_id: "run-1".to_string(),
            message: "worker needs attention".to_string(),
            reason: Some("idle".to_string()),
            turns: None,
            tokens: None,
            tool_count: None,
            current_tool: None,
            tool_call_id: None,
            current_tool_duration_ms: None,
            current_path: None,
            elapsed_ms: None,
            recent_failure_summary: None,
            task_preview: None,
        }];
        let details = step_details(1, &test_outcome(result));
        assert_eq!(details["index"], json!(1));
        assert_eq!(details["agent"], json!("worker"));
        assert_eq!(details["activityState"], json!("needs_attention"));
        assert_eq!(details["lastActivityAt"], json!(42));
        assert_eq!(
            details["controlEvents"][0]["type"],
            json!("needs_attention")
        );

        let clean = step_details(
            0,
            &test_outcome(crate::runner::foreground::ForegroundRunResult {
                exit_code: 0,
                final_output: "ok".to_string(),
                ..crate::runner::foreground::ForegroundRunResult::default()
            }),
        );
        for key in ["activityState", "lastActivityAt", "controlEvents"] {
            assert!(clean.get(key).is_none(), "{key} leaked into {clean}");
        }
    }
}
