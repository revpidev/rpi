//! `subagent` tool: parameter schema, validation, single foreground
//! delegation dispatch and result assembly (FR-P0-01).

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::HostContext;
use crate::agents::discover;
use crate::artifacts;
use crate::config::SettingsPair;
use crate::runner::budget;

/// Records of completed foreground runs for `{ action: "status" }`
/// (P0 memory; the async run registry is FR-P1-04).
#[derive(Debug, Clone)]
pub struct ForegroundRunRecord {
    pub run_id: String,
    /// Parent session that launched the run; `status` keeps the heading
    /// honest across session switches.
    pub session_id: Option<String>,
    pub agent: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Default)]
pub struct RunMemory {
    pub runs: Vec<ForegroundRunRecord>,
    /// P0 counting cap for `maxSubagentSpawnsPerRun` (single-run spawns;
    /// the cross-process claim ledger is FR-P1-04).
    pub spawns_by_run: std::collections::BTreeMap<String, u64>,
}

pub static FOREGROUND_RUN_MEMORY: Mutex<RunMemory> = Mutex::new(RunMemory {
    runs: Vec::new(),
    spawns_by_run: std::collections::BTreeMap::new(),
});

pub struct ToolOutcome {
    pub text: String,
    pub details: Value,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn text(text: String) -> Self {
        Self {
            text,
            details: json!({ "mode": "single", "results": [] }),
            is_error: false,
        }
    }

    pub fn error(text: String) -> Self {
        Self {
            text,
            details: json!({ "mode": "single", "results": [] }),
            is_error: true,
        }
    }

    /// Error outcome that keeps the requested composition mode in `details`
    /// (round-2 review note): upstream canonicalize errors answer
    /// `mode: "parallel"|"chain"`, so the error card renders as the
    /// composite the caller asked for instead of a single-subagent card.
    pub fn mode_error(mode: &str, text: String) -> Self {
        Self {
            text,
            details: json!({ "mode": mode, "results": [] }),
            is_error: true,
        }
    }

    pub fn to_tool_result(&self) -> Value {
        json!({
            "content": [{ "type": "text", "text": self.text }],
            "details": self.details,
            "isError": self.is_error,
        })
    }
}

/// Parameter schema (schemas.ts:257-378 P0 subset; all optional, no
/// additionalProperties restriction — upstream TypeBox behavior). The
/// management id surface (`id`/`runId`) follows pi-subagents v0.88.1
/// `schemas.ts:164-169` (identical in v0.90.0); the `action` description
/// wording is rpi-own (V110-03 FR-A, R5.1.1). V110-04 adds the v0.90.0
/// additive surfaces `label` (`schemas.ts:301`) and `globalConcurrencyLimit`
/// (`schemas.ts:227`) with the upstream wording (R110-S17/S19).
pub fn tool_parameters_schema() -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "agent": {
                "type": "string",
                "description": "Agent name or alias to delegate to (or the management target for action calls)."
            },
            "task": {
                "type": "string",
                "description": "Complete task text for the child subagent."
            },
            "action": {
                "type": "string",
                "minLength": 1,
                "description": "Management/control action: list, get, status, doctor, interrupt, stop, steer, resume, refine, refine.show, refine.rollback, grant-spawn-budget. status, interrupt, stop, steer, resume, refine and status view:transcript require id (the run id from the async receipt). Presence switches to management mode."
            },
            "context": {
                "type": "string",
                "enum": ["fresh", "fork", "profile"],
                "description": "Explicit context overrides every child: fresh (isolated session), fork (branch of the parent session), or profile (each child uses its agent's declared defaultContext instead of this call-level default)."
            },
            "async": {
                "type": "boolean",
                "description": "Run in the background (FR-P1-04): returns a receipt immediately; completion arrives as a session message. Default: true for tasks/steps, config.asyncByDefault for single runs; pass false for a foreground blocking run."
            },
            "timeoutMs": {
                "type": "integer",
                "description": "Run timeout in milliseconds; positive integer. Alias of maxRuntimeMs."
            },
            "maxRuntimeMs": {
                "type": "integer",
                "description": "Alias of timeoutMs; when both are given they must be equal."
            },
            "cwd": {
                "type": "string",
                "description": "Working directory for the child session."
            },
            "artifacts": {
                "type": "boolean",
                "description": "Write the artifact trail (input/output/transcript/meta); default true."
            },
            "sessionDir": {
                "type": "string",
                "description": "Root directory for child session files (default: derived from the parent session)."
            },
            "output": {
                "type": ["string", "boolean"],
                "description": "Output file the child result is saved to (string path); false disables."
            },
            "outputMode": {
                "type": "string",
                "enum": ["inline", "file-only"],
                "description": "Output mode (#1305): inline (default — result text returned) or file-only (result is written to the output file and the reply carries the saved-file reference; requires output)."
            },
            "model": {
                "type": "string",
                "description": "Per-run model override (provider/id); children without their own model inherit it."
            },
            "outputSchema": {
                "type": ["object", "boolean", "string"],
                "description": "S17: JSON Schema for the child's structured_output. The raw JSON value is validated before coercion; false disables."
            },
            "mission": {
                "type": ["object", "boolean"],
                "description": "S02: create an explicit durable mission for this run ({title|summary, objective?, labels?}); false disables. An explicit mission stays waiting until its runs have accepted evidence."
            },
            "missionId": {
                "type": "string",
                "description": "S02: attach this run to an existing mission; cannot be combined with mission."
            },
            "thinking": {
                "type": "string",
                "enum": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "description": "Per-run thinking level override; children without their own level inherit it."
            },
            "tasks": {
                "type": "array",
                "minItems": 1,
                "description": "Parallel composition (ADR-0018): each item {key, agent, task, label?, model?, thinking?, context?, cwd?, output?, worktree?, timeoutMs?, skill?} runs as one child; bounded by parallel.concurrency, failures are isolated, results aggregate in order."
            },
            "steps": {
                "type": "array",
                "minItems": 1,
                "description": "Chain composition (ADR-0018): sequential children; task templates may interpolate {task} (original), {previous} (prior step output), {outputs.<name>} (bound step output) and {chain_dir}; per-step output/reads/skill/progress overrides; a failed step stops the chain and returns completed steps."
            },
            "workflow": {
                "type": "string",
                "minLength": 1,
                "description": "Built-in named workflow (ADR-0038 decision 4). Supported: parallel. Must not be combined with agent, task, tasks or steps."
            },
            "args": {
                "type": "object",
                "description": "Named-workflow arguments. workflow \"parallel\" requires args.tasks: a non-empty array of {agent, task, cwd?, model?, label?} items."
            },
            "concurrency": {
                "type": "integer",
                "minimum": 1,
                "description": "Parallel concurrency cap for tasks; overrides parallel.concurrency (default 4)."
            },
            "gate": {
                "type": "string",
                "minLength": 1,
                "description": "Acceptance gate shorthand (FR-P1-09): the command runs host-side after the child; a failing gate fails the run. Equivalent to acceptance {level: verified, verify: [the command]}."
            },
            "turnBudget": {
                "type": "object",
                "description": "Turn budget {maxTurns, graceTurns=1} (FR-P1-09): injected into child instructions; children wrap up before the cap."
            },
            "toolBudget": {
                "type": "object",
                "description": "Tool budget {soft?, hard, block?} (FR-P1-09): soft warns, hard caps tool calls."
            },
            "usageBudget": {
                "type": "object",
                "description": "Usage budget {tokens?{soft,hard}, costUsd?{soft,hard}} (FR-P1-09): exhausted budgets skip further launches in composite runs."
            },
            "foregroundOnly": {
                "type": "boolean",
                "description": "Never force this run to background, even with forceTopLevelAsync."
            },
            "agentScope": {
                "type": "string",
                "enum": ["user", "project", "both"],
                "description": "Discovery scope for list/agent resolution; default both."
            },
            "view": {
                "type": "string",
                "enum": ["transcript"],
                "description": "With action status (#1963): inspect a run's child transcript on demand; requires id, accepts index and lines (default 80, max 1000)."
            },
            "index": {
                "type": "integer",
                "minimum": 0,
                "description": "Child index for status view:transcript, steer targetIndex alias, and async resume selection (required when the run has multiple children); requires id."
            },
            "lines": {
                "type": "integer",
                "minimum": 1,
                "maximum": 500,
                "description": "Line bound for status view:transcript (default 80); requires id."
            },
            "childId": {
                "type": "string",
                "minLength": 1,
                "description": "With action stop (#1603): stop one child of a multi-child run (`step:<index>` or the child's run id) instead of the whole run; requires id."
            },
            "drain": {
                "type": "boolean",
                "description": "With action stop (#3202): stop admitting new workflow children and let already-started children finish; the run ends stopped; requires id."
            },
            "workflowScript": {
                "type": "string",
                "minLength": 1,
                "description": "Reserved for compatibility with the upstream pi-subagents description. NOT SUPPORTED in rpi (see ADR-0016); use {agent, task} for direct delegation."
            },
            "worktree": {
                "type": "boolean",
                "description": "Managed worktree isolation (FR-P1-06): top-level default for tasks; each task may override with its own worktree flag."
            },
            "baseRef": {
                "type": "string",
                "description": "Git ref the managed worktrees branch from (default HEAD). Named refs only (for example refs/heads/main); full commit IDs and revision expressions are rejected before launch."
            },
            "capabilities": {
                "type": "boolean",
                "description": "With action list (#1717): compact capability lines plus structured details.agentCapabilities records (prompt-free agent selection)."
            }
        }
    });
    // V110-03 FR-A: the management id pair, declared right after `action`
    // like upstream `SubagentParamProperties` (schemas.ts:158-169 @ v0.88.1,
    // unchanged in v0.90.0). Built outside the `json!` macro (recursion
    // limit, same reason as `control`) and re-seated so the emitted order
    // follows the declaration order.
    {
        if let Some(properties) = schema["properties"].as_object_mut() {
            let mut ordered = serde_json::Map::new();
            for (key, value) in properties.iter_mut() {
                let is_action = key == "action";
                ordered.insert(key.clone(), value.take());
                if is_action {
                    ordered.insert(
                        "id".to_string(),
                        json!({
                            "type": "string",
                            "description": "Run id/prefix for status/control."
                        }),
                    );
                    ordered.insert(
                        "runId".to_string(),
                        json!({
                            "type": "string",
                            "description": "Target run ID; prefer id."
                        }),
                    );
                }
            }
            *properties = ordered;
        }
    }
    schema["properties"]["control"] = control_schema();
    // V110-04 R110-S19 (#3320): upstream `Type.Optional(Type.Integer({ minimum: 1 }))`
    // with no description (`schemas.ts:227` @ f8248a7d).
    schema["properties"]["globalConcurrencyLimit"] = json!({ "type": "integer", "minimum": 1 });
    schema["properties"]["search"] = json!({
        "type": "string",
        "description": "With action list (#3225): case-insensitive filter over name, description and aliases; at most 30 rows."
    });
    schema["properties"]["options"] = json!({
        "type": "object",
        "description": "Action options; `search` filters action list."
    });
    // V110-04 R110-S17 (#3324/#3335, v0.90.0): the launch label, appended
    // after `options` like upstream `ModelTopLevelProperties` (`schemas.ts:301`
    // @ f8248a7d) so the earlier fields keep their order.
    schema["properties"]["label"] = json!({
        "type": "string",
        "minLength": 1,
        "maxLength": 80,
        "description": "2-4 words on what it does; appears wherever the run is listed."
    });
    schema
}

/// The schema registered for a given config (R110-S20, upstream
/// `createSubagentParamsSchema(disabled)`): every parameter owned by a
/// disabled feature group is dropped so the model never sees it; a request
/// that still names one is rejected by [`disabled_feature_use_error`].
pub fn tool_parameters_schema_with(
    surface: &crate::disabled_features::DisabledFeatureSurface,
) -> Value {
    let mut schema = tool_parameters_schema();
    if surface.is_empty() {
        return schema;
    }
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        properties.retain(|key, _| !surface.params.contains_key(key));
    }
    schema
}

/// R110-S20 (#3323): why a request uses a feature its config disabled, or
/// `None` when every requested field is enabled. Checks the top-level fields
/// and the per-call `options` bag (upstream rejects the latter by its
/// `options.<key>` path).
pub fn disabled_feature_use_error(
    config: &crate::config::ExtensionConfig,
    object: &serde_json::Map<String, Value>,
) -> Option<String> {
    let surface = config.disabled_feature_surface();
    if surface.is_empty() {
        return None;
    }
    surface.use_error(object).or_else(|| {
        object
            .get("options")
            .and_then(Value::as_object)
            .and_then(|options| crate::disabled_features::disabled_option_error(&surface, options))
    })
}

/// `control` per-call override schema (kept out of the large `json!` macro to
/// avoid the compiler recursion limit; byte-identical JSON shape).
fn control_schema() -> Value {
    serde_json::from_str(
        r#"{
            "type": "object",
            "description": "Per-run control/attention overrides (enabled, needsAttentionAfterMs, activeNoticeAfterMs/Turns/Tokens, failedToolAttemptsBeforeAttention, notifyOn, notifyChannels).",
            "additionalProperties": false,
            "properties": {
                "enabled": { "type": "boolean" },
                "needsAttentionAfterMs": { "type": "integer", "minimum": 1 },
                "activeNoticeAfterMs": { "type": "integer", "minimum": 1 },
                "activeNoticeAfterTurns": { "type": "integer", "minimum": 1 },
                "activeNoticeAfterTokens": { "type": "integer", "minimum": 1 },
                "failedToolAttemptsBeforeAttention": { "type": "integer", "minimum": 1 },
                "notifyOn": { "type": "array", "items": { "type": "string", "enum": ["active_long_running", "needs_attention"] } },
                "notifyChannels": { "type": "array", "items": { "type": "string", "enum": ["event", "async", "intercom"] } }
            }
        }"#,
    )
    .expect("control schema")
}

/// Foreground control notices: the host session gets the same
/// `subagent_control_notice` message and `subagent:control-event` bus event
/// as a background run. `notifyChannels` gates each sink; intercom is N/A.
fn foreground_control_sink(
    host: &dyn HostContext,
    config: &crate::runner::control::ResolvedControlConfig,
) -> Option<crate::runner::foreground::ControlEventSink> {
    use crate::runner::control::ControlNotificationChannel;
    let calls = host.async_calls()?;
    let config = config.clone();
    Some(std::sync::Arc::new(
        move |event: &crate::runner::control::ControlEvent| {
            // Upstream `handleSubagentControlNotice` suppresses foreground
            // `sendMessage` (the blocking tool call cannot show it in time);
            // foreground users see the live tool/stream/fleet state instead.
            // The event bus is still available for observers.
            if config
                .notify_channels
                .contains(&ControlNotificationChannel::Event)
            {
                let data = serde_json::to_value(event).unwrap_or(Value::Null);
                let _ = crate::host_call_static(
                    &calls,
                    "events.emit",
                    json!({ "channel": "subagent:control-event", "data": data }),
                );
            }
        },
    ))
}

/// Resolve the upstream named `parallel` workflow into the native `tasks`
/// input. Validation mirrors `resolveParallel` + `buildTasksScript`
/// (`workflow-resources.ts:164-173`, `structured-workflow-scripts.ts:99-120`
/// @ f8248a7d): only `args.tasks` is accepted, and each item is exactly
/// `{agent, task, cwd?, model?, label?}`. The translation does not touch the
/// native `tasks`/`steps` parsers; it only feeds the shared scheduler.
///
/// V110-04 R110-S19 (#3320, v0.90.0): a named workflow call accepts a
/// top-level `globalConcurrencyLimit` (positive integer; `1` runs the tasks
/// one at a time) which becomes this call's `concurrency` cap, and
/// `args.concurrency` is rejected with the upstream advice sentence pointing
/// at `globalConcurrencyLimit`.
fn normalize_workflow_request(object: &mut serde_json::Map<String, Value>) -> Result<(), String> {
    let Some(workflow_value) = object.get("workflow").cloned() else {
        if object.contains_key("args") {
            return Err("args is only valid together with workflow.".to_string());
        }
        return Ok(());
    };
    if object.get("action").is_some() {
        return Err("workflow cannot be combined with action.".to_string());
    }
    // R110-S24 structured equivalent: upstream `workflow: true` means "run
    // the inline ```js workflow block" (`schemas.ts:222-225` @ f8248a7d); rpi
    // has no JavaScript engine (ADR-0016), so the flag has nothing to run.
    if matches!(workflow_value, Value::Bool(true)) || workflow_value.as_str() == Some("true") {
        return Err(
            "workflow: true runs the inline ```js workflow block and is not supported in rpi (see ADR-0016); pass workflow: \"parallel\" with args.tasks."
                .to_string(),
        );
    }
    let workflow = workflow_value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "workflow must be a non-empty string.".to_string())?;
    if workflow != "parallel" {
        return Err(format!(
            "Unknown workflow '{workflow}'. Supported workflows: parallel."
        ));
    }
    if object.get("agent").is_some() || object.get("task").is_some() {
        return Err(
            "workflow cannot be combined with agent or task; pass args.tasks instead.".to_string(),
        );
    }
    if object.get("tasks").is_some() || object.get("steps").is_some() {
        return Err(
            "workflow cannot be combined with tasks or steps; use one composition mode."
                .to_string(),
        );
    }
    let args = object
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| "workflow 'parallel' requires args.tasks.".to_string())?;
    let unsupported: Vec<&str> = args
        .keys()
        .filter(|key| key.as_str() != "tasks")
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        // `concurrencyAdvice` (workflow-resources.ts:167 @ f8248a7d).
        let concurrency_advice = if unsupported.contains(&"concurrency") {
            " To cap how many run at once, pass globalConcurrencyLimit at the top level, alongside workflow and args."
        } else {
            ""
        };
        return Err(format!(
            "workflow 'parallel' args contain unsupported fields: {}. Pass args.tasks: [{{ agent, task }}, ...].{concurrency_advice}",
            unsupported.join(", ")
        ));
    }
    match object.get("globalConcurrencyLimit").cloned() {
        None => {}
        Some(Value::Number(number)) if number.as_u64().is_some_and(|n| n >= 1) => {
            object.insert("concurrency".to_string(), Value::from(number.as_u64()));
            object.remove("globalConcurrencyLimit");
        }
        Some(_) => return Err("globalConcurrencyLimit must be a positive integer.".to_string()),
    }
    let tasks = args
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
        .ok_or_else(|| {
            "workflow 'parallel' args.tasks must be a non-empty array of {agent, task} items."
                .to_string()
        })?;
    for (index, item) in tasks.iter().enumerate() {
        let item = item
            .as_object()
            .ok_or_else(|| format!("workflow 'parallel' args.tasks[{index}] must be an object."))?;
        let unsupported: Vec<&str> = item
            .keys()
            .filter(|key| !matches!(key.as_str(), "agent" | "task" | "cwd" | "model" | "label"))
            .map(String::as_str)
            .collect();
        if !unsupported.is_empty() {
            return Err(format!(
                "workflow 'parallel' args.tasks[{index}] accepts only agent, task, cwd, model, label; got {}.",
                unsupported.join(", ")
            ));
        }
        // R110-S17: a tasks[] label is 1..=80 characters (`schemas.ts:301`).
        if let Some(label) = item.get("label")
            && label.as_str().is_none_or(|text| {
                let count = text.chars().count();
                count == 0 || count > 80
            })
        {
            return Err(format!(
                "workflow 'parallel' args.tasks[{index}].label must be a string of 1 to 80 characters."
            ));
        }
        if item
            .get("agent")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(format!(
                "workflow 'parallel' args.tasks[{index}] is missing a non-empty agent."
            ));
        }
        if item
            .get("task")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(format!(
                "workflow 'parallel' args.tasks[{index}] is missing a non-empty task."
            ));
        }
        for field in ["cwd", "model"] {
            if let Some(value) = item.get(field)
                && value.as_str().is_none_or(|text| text.trim().is_empty())
            {
                return Err(format!(
                    "workflow 'parallel' args.tasks[{index}].{field} must be a non-empty string."
                ));
            }
        }
    }
    object.insert("tasks".to_string(), Value::Array(tasks.clone()));
    object.remove("workflow");
    object.remove("args");
    Ok(())
}

/// The whole tool entry point. Returns the AgentToolResult JSON.
/// `tool_call_id` is the in-flight dispatch id (ADR-0015): present → the
/// run installs a `toolUpdate` streaming seam; None (test seams) keeps the
/// run non-streaming.
pub fn execute_subagent_tool(
    params: &Value,
    host: &dyn HostContext,
    settings: &SettingsPair,
    config: &crate::config::ExtensionConfig,
    runtime: &crate::PluginRuntime,
    tool_call_id: Option<&str>,
) -> Value {
    let outcome =
        execute_subagent_tool_inner(params, host, settings, config, runtime, tool_call_id);
    outcome.to_tool_result()
}

fn execute_subagent_tool_inner(
    params: &Value,
    host: &dyn HostContext,
    settings: &SettingsPair,
    config: &crate::config::ExtensionConfig,
    runtime: &crate::PluginRuntime,
    tool_call_id: Option<&str>,
) -> ToolOutcome {
    let mut object = params.as_object().cloned().unwrap_or_default();

    // ADR-0016: workflowScript is a schema-level placeholder that must fail
    // loudly instead of letting the model assume JS execution.
    if let Some(script) = object.get("workflowScript")
        && script.as_str().is_some_and(|s| !s.trim().is_empty())
    {
        return ToolOutcome::error(
                "workflowScript is not supported in rpi (see ADR-0016): this build has no JavaScript engine. Use { agent, task } for direct single delegation; composite workflows arrive with P1.".to_string(),
            );
    }

    // R110-S24 structured equivalent (#3320): upstream `options.script`
    // carries a workflow script as a tool argument and may sit next to
    // `workflow: true` but not next to a named workflow or a script path
    // (`subagent-options.ts:36-43` @ f8248a7d). rpi has no JavaScript engine
    // (ADR-0016), so the conflict is still refused first and the script
    // itself is refused instead of being silently ignored.
    if let Some(script) = object
        .get("options")
        .and_then(|options| options.get("script"))
        && script.as_str().is_some_and(|s| !s.trim().is_empty())
    {
        let inline = matches!(object.get("workflow"), Some(Value::Bool(true)))
            || object.get("workflow").and_then(Value::as_str) == Some("true");
        if object.contains_key("workflow") && !inline {
            return ToolOutcome::error(
                "subagent: options.script replaces workflow; pass only one of them.".to_string(),
            );
        }
        return ToolOutcome::error(
            "options.script is not supported in rpi (see ADR-0016): this build has no JavaScript engine. Use { workflow: \"parallel\", args: { tasks } }.".to_string(),
        );
    }

    // R110-S20 (#3323): a request that uses a feature its config disabled is
    // refused before any action, process or file side effect; a resume whose
    // saved launch used one is refused the same way and stays resumable (the
    // trusted record is not touched).
    if let Some(error) = disabled_feature_use_error(config, &object) {
        return ToolOutcome::error(error);
    }

    if object.get("workflow").is_some() && object.get("action").is_some() {
        return ToolOutcome::error("workflow cannot be combined with action.".to_string());
    }

    if let Some(action) = object.get("action").and_then(Value::as_str)
        && !action.is_empty()
    {
        let deps = crate::actions::ActionDeps {
            host: Some(host),
            runtime: Some(runtime),
            params: Some(params.clone()),
        };
        return crate::actions::handle_management_action_with(
            action,
            object.get("agent").and_then(Value::as_str),
            &host.cwd(),
            settings,
            config,
            &deps,
        );
    }

    // FR-C / ADR-0038 decision 4: a named `parallel` workflow is data-driven;
    // it translates to the native tasks scheduler, which remains a separate
    // public entry point with its own schema and result semantics.
    if let Err(error) = normalize_workflow_request(&mut object) {
        return ToolOutcome::mode_error("parallel", error);
    }

    // Composite entries (FR-P1-01/02/03, ADR-0018): `tasks` (parallel) and
    // `steps` (chain) are mutually exclusive and do not combine with a
    // top-level single delegation.
    let has_tasks = object.get("tasks").is_some();
    let has_steps = object.get("steps").is_some();
    let has_single = object
        .get("agent")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    // The requested composition mode travels with every pre-dispatch error
    // so the card renders as the composite the caller asked for (round-2
    // review note).
    let requested_mode = if has_tasks {
        "parallel"
    } else if has_steps {
        "chain"
    } else {
        "single"
    };
    if (has_tasks as u8) + (has_steps as u8) + (has_single as u8) > 1 {
        return ToolOutcome::mode_error(
            requested_mode,
            "Use one of { tasks }, { steps }, or a single { agent, task } — they cannot be combined.".to_string(),
        );
    }

    // Async resolution (FR-P1-04): explicit param > composite default
    // (async) > config.asyncByDefault (default true). `forceTopLevelAsync`
    // forces depth-0 single runs unless `foregroundOnly` (top-level-async.ts).
    let mut wants_async = match object.get("async") {
        Some(Value::Bool(flag)) => *flag,
        _ if has_tasks || has_steps => true,
        _ => config.resolve_async_by_default(),
    };
    let foreground_only = object
        .get("foregroundOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let depth_check =
        budget::check_depth(config.max_subagent_depth.as_ref().and_then(Value::as_u64));
    if !wants_async
        && !foreground_only
        && depth_check.depth == 0
        && config.force_top_level_async == Some(true)
    {
        wants_async = true;
    }

    // Timeout aliases must agree before any execution path
    // (resolveForegroundTimeout, executor 2272-2289).
    if let Err(error) = check_timeout_aliases(&object) {
        return ToolOutcome::mode_error(requested_mode, error);
    }

    // R7.1.5.3 (#1934/#1937): baseRef is validated up front for every shape
    // (upstream scripted-workflow.ts:648), so an invalid ref fails closed
    // before any spawn or worktree creation.
    if let Some(value) = object.get("baseRef") {
        match value.as_str() {
            Some(reference) => {
                if let Err(error) = crate::p1::worktree::validate_base_ref(reference) {
                    return ToolOutcome::mode_error(requested_mode, error);
                }
            }
            None => {
                return ToolOutcome::mode_error(
                    requested_mode,
                    "baseRef must be a string Git ref.".to_string(),
                );
            }
        }
    }

    if !has_tasks && !has_steps && !has_single {
        return ToolOutcome::mode_error(
            requested_mode,
            "Provide { agent, task } for delegation, { tasks } or { steps } for composition (see ADR-0018), or { action } for management (list, get, status, doctor).".to_string(),
        );
    }

    // Depth guard (executor 5726-5741).
    let config_max_depth = config.max_subagent_depth.as_ref().and_then(Value::as_u64);
    let depth = budget::check_depth(config_max_depth);
    if depth.blocked {
        return ToolOutcome::mode_error(requested_mode, budget::depth_blocked_message(&depth));
    }

    let scope = object
        .get("agentScope")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "user" | "project" | "both"))
        .unwrap_or("both");

    // Shared per-call context (cwd, session root, artifacts, model registry).
    let mut ctx = match crate::p1::launch_child::RunCtx::from_host(host, &object, config.clone()) {
        Ok(ctx) => ctx,
        Err(error) => return ToolOutcome::mode_error(requested_mode, error),
    };
    // S28: reject a cyclic/too-deep outputSchema before any process action.
    if let Some(schema) = crate::structured_output::parse_call_schema(object.get("outputSchema"))
        && let Err(error) = crate::structured_output::validate_schema_shape(&schema)
    {
        return ToolOutcome::mode_error(requested_mode, error);
    }
    // #2805 / R18.4: an untrusted project must not silently fall back to a
    // same-named builtin when the caller explicitly asked for project scope.
    if scope == "project" && ctx.project_trusted == Some(false) {
        return ToolOutcome::mode_error(
            requested_mode,
            "Project scope requires a trusted project; retry in a trusted session or use agentScope \"user\" or \"both\".".to_string(),
        );
    }
    // TE09 FR-A: install the streaming seam under a real dispatch id. The
    // composite paths decide per shape below (single/chain stream, parallel
    // does not — upstream wraps only those).
    ctx.frame_sink = tool_call_id.and_then(|id| host.tool_update_sink(id));
    // Abort-channel probe for the same dispatch: foreground runs poll it
    // between child events and tear their child down on a user abort.
    // Async paths clear it (clone_ctx_for_async) — background runs outlive
    // the dispatch that spawned them and must not die with its turn.
    ctx.abort_probe = tool_call_id.and_then(|id| host.abort_probe(id));
    ctx.control_sink = foreground_control_sink(host, &ctx.control);
    // #55: the sync single delegation is the blocking face — arm the
    // intercom detach so a child's blocking `contact_supervisor` ask
    // detaches the run instead of deadlocking the dispatch (async paths
    // clear this in `clone_ctx_for_async`; composite sync paths do not
    // arm it).
    // R110-S18: every foreground child (single, tasks, steps) reports its
    // lifecycle phases on the host event bus.
    ctx.lifecycle_calls = host.async_calls();
    if let Some(calls) = host.async_calls() {
        ctx.detach_ctx = Some(crate::runner::foreground::IntercomDetachContext {
            calls,
            session_id: ctx.parent_session_id.clone().unwrap_or_default(),
        });
    }
    let agents = match ctx.discover(scope) {
        Ok(agents) => agents,
        Err(error) => return ToolOutcome::mode_error(requested_mode, error),
    };

    // S02: validate the explicit mission request before any process/file
    // side effect, then remember it for the dispatch receipt/result.
    match crate::missions::prepare_launch(&object, &ctx.base_cwd, ctx.parent_session_id.as_deref())
    {
        Ok(Some(launch)) => crate::missions::remember(&ctx.run_id, launch),
        Ok(None) => {}
        Err(error) => return ToolOutcome::mode_error(requested_mode, error),
    }

    if wants_async {
        return dispatch_async(&object, &agents, &ctx, host, runtime, has_tasks, has_steps);
    }
    if has_tasks {
        return dispatch_tasks(&object, &agents, &ctx, runtime);
    }
    if has_steps {
        return dispatch_steps(&object, &agents, &ctx, runtime);
    }

    let mut spec = crate::p1::launch_child::ChildSpec::from_params(&object);
    // V110-04 R110-S17: a direct launch label is a trimmed 1..=80-char string
    // (`schemas.ts:301`); a non-string is ignored (upstream `launchLabel`).
    if let Err(error) = crate::p1::launch_child::label_bounds_error(spec.label.as_deref()) {
        return ToolOutcome::mode_error(requested_mode, error);
    }
    // Top-level `gate` shorthand (FR-P1-09): verified acceptance for the run.
    if let Some(gate) = object
        .get("gate")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        if spec.gate.is_none() {
            spec.gate = Some(gate.to_string());
        }
        let _ = crate::p1::acceptance::normalize_gate(gate);
    }
    let agent = match discover::resolve_agent_name(&agents, &spec.agent_name) {
        Ok(Some(agent)) => agent.clone(),
        Ok(None) => {
            return ToolOutcome::error(discover::unknown_agent_error(&spec.agent_name, &agents));
        }
        Err(message) => return ToolOutcome::error(message),
    };

    // #3025: remember the running foreground child so a host exit leaves a
    // resumable record. The child's session filename is host-assigned; the
    // record carries the run root and discovers the file on restore.
    let child_cwd = spec.cwd.clone().unwrap_or_else(|| ctx.base_cwd.clone());
    let history_context =
        history_child_context(&ctx, spec.context, spec.context_profile, Some(&agent));
    let (history_dir, fork_file) =
        history_child_sessions(&ctx, 0, spec.session_file.is_some(), history_context);
    let history_meta = crate::runner::foreground_history::ForegroundRunMeta {
        run_id: &ctx.run_id,
        session_id: ctx.parent_session_id.as_deref(),
        cwd: &ctx.base_cwd,
        agent: &agent.name,
        model: spec.model.as_deref(),
        thinking: spec.thinking.as_deref(),
        child_cwd: &child_cwd,
        session_dir: history_dir.as_deref(),
        session_file: spec.session_file.as_deref().or(fork_file.as_deref()),
    };
    crate::runner::foreground_history::persist_running(&history_meta);
    let outcome = match crate::p1::launch_child::run_child(&spec, &agent, &ctx, runtime) {
        Ok(outcome) => outcome,
        Err(error) => {
            crate::runner::foreground_history::discard_running(&ctx.run_id);
            return ToolOutcome::error(error);
        }
    };
    let result = &outcome.result;

    // #55: an intercom-coordination detach is not a terminal outcome — the
    // child keeps running under the ASYNC_RUNS registration (status/wait/
    // stop see it) and the completion arrives as a session message. The
    // ask itself was already surfaced as a `triggerTurn` message at detach
    // time, so the receipt only points at it.
    if result.detached {
        // The detached continuation is an async run with its own status
        // document; drop the foreground running record so `resume` does not
        // resolve the same run twice.
        crate::runner::foreground_history::discard_running(&ctx.run_id);
        let details = assemble_single_details(&ctx, &spec, &agent, &outcome);
        crate::missions::attach_outcome(&ctx.run_id, &details);
        let reason = result.detach_reason.as_deref().unwrap_or("user request");
        let text = format!(
            "Detached for {reason} (run {}): the subagent asked for a supervisor decision and the run continues in the background. Answer the supervisor request (it arrived as a session message; `subagent_supervisor({{action:\"pending\"}})` re-lists it) — the completion arrives as a session message.",
            ctx.run_id
        );
        return ToolOutcome {
            text,
            details,
            is_error: false,
        };
    }

    let details = assemble_single_details(&ctx, &spec, &agent, &outcome);
    crate::missions::attach_outcome(&ctx.run_id, &details);
    crate::runner::foreground_history::persist_final(&history_meta, result);

    {
        let mut memory = FOREGROUND_RUN_MEMORY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        memory.runs.push(ForegroundRunRecord {
            run_id: ctx.run_id.clone(),
            session_id: ctx.parent_session_id.clone(),
            agent: outcome.agent_name.clone(),
            exit_code: result.exit_code,
            duration_ms: result.duration_ms,
            error: result.error.clone(),
        });
    }

    // Result text (executor 4333-4349).
    if result.exit_code != 0 {
        let text = format_failed_single_run_output(
            &result.error,
            &result.final_output,
            result.artifact_paths.as_ref(),
        );
        return ToolOutcome {
            text,
            details,
            is_error: true,
        };
    }
    let text = if result.final_output.trim().is_empty() {
        "(no output)".to_string()
    } else {
        result.final_output.clone()
    };
    ToolOutcome {
        text,
        details,
        is_error: false,
    }
}

/// `MAX_TIMER_DELAY_MS` (subagent-executor.ts:2948 @ b6bda32f / #2517): the
/// Node.js timer ceiling. Values above it overflow `setTimeout`, which clamps
/// the delay to ~1ms; rpi rejects them before launch for parity.
pub const MAX_TIMER_DELAY_MS: u64 = 2_147_483_647;

/// Timeout alias agreement (`resolveForegroundTimeout` alias rule + the #2517
/// timer-overflow ceiling).
fn check_timeout_aliases(object: &serde_json::Map<String, Value>) -> Result<(), String> {
    let positive = |value: Option<&Value>, name: &str| -> Result<Option<u64>, String> {
        match value {
            None => Ok(None),
            Some(Value::Number(n)) if n.is_u64() && n.as_u64().unwrap_or(0) > 0 => {
                let timeout = n.as_u64().unwrap_or(0);
                if timeout > MAX_TIMER_DELAY_MS {
                    return Err(format!(
                        "{name} must be a positive integer no larger than {MAX_TIMER_DELAY_MS}."
                    ));
                }
                Ok(Some(timeout))
            }
            _ => Err(format!("{name} must be a positive integer.")),
        }
    };
    let timeout = positive(object.get("timeoutMs"), "timeoutMs")?;
    let max_runtime = positive(object.get("maxRuntimeMs"), "maxRuntimeMs")?;
    if let (Some(timeout), Some(max_runtime)) = (timeout, max_runtime)
        && timeout != max_runtime
    {
        return Err(
                "timeoutMs and maxRuntimeMs are aliases; provide only one value or use the same value for both."
                    .to_string(),
            );
    }
    Ok(())
}

/// Aggregate child control events/states for composite details: any
/// `needs_attention` wins over `active_long_running` (subagent-runner.ts
/// aggregate rule).
fn aggregate_control(results: &[Value]) -> (Option<&'static str>, Vec<Value>) {
    let mut events = Vec::new();
    let mut needs = false;
    let mut long = false;
    for result in results {
        if let Some(list) = result.get("controlEvents").and_then(Value::as_array) {
            for event in list {
                match event.get("type").and_then(Value::as_str) {
                    Some("needs_attention") => needs = true,
                    Some("active_long_running") => long = true,
                    _ => {}
                }
                events.push(event.clone());
            }
        }
        let state = result
            .get("activityState")
            .and_then(Value::as_str)
            .or_else(|| {
                result
                    .get("results")
                    .and_then(Value::as_array)
                    .and_then(|results| results.first())
                    .and_then(|single| single.get("activityState"))
                    .and_then(Value::as_str)
            });
        if let Some(state) = state {
            match state {
                "needs_attention" => needs = true,
                "active_long_running" => long = true,
                _ => {}
            }
        }
    }
    let activity = if needs {
        Some("needs_attention")
    } else if long {
        Some("active_long_running")
    } else {
        None
    };
    // Each child already caps its own history at 64 events; a composite of
    // many children must not multiply that into an unbounded tool payload.
    let overflow = events.len().saturating_sub(64);
    if overflow > 0 {
        events.drain(..overflow);
    }
    (activity, events)
}

/// Single-run `details` assembly (types.ts:1014-1115 + compactForegroundResult).
fn assemble_single_details(
    ctx: &crate::p1::launch_child::RunCtx,
    spec: &crate::p1::launch_child::ChildSpec,
    agent: &discover::AgentConfig,
    outcome: &crate::p1::launch_child::ChildOutcome,
) -> Value {
    let run_id = &ctx.run_id;
    let result = &outcome.result;
    let mut single = json!({
        "index": 0,
        "agent": outcome.agent_name,
        "task": "[prompt redacted]",
        "context": outcome.context.as_str(),
        "exitCode": result.exit_code,
        "usage": result.usage,
        "timedOut": result.timed_out,
        "outputMode": outcome.output_mode,
    });
    if let Some(name) = &outcome.session_name {
        single["sessionName"] = json!(name);
    }
    if let Some(signal) = &result.process_signal {
        single["processSignal"] = json!(signal);
    }
    if let Some(model) = &result.model {
        single["model"] = json!(model);
    }
    if let Some(thinking) = &result.thinking {
        single["thinking"] = json!(thinking);
    }
    if let Some(error) = &result.error {
        single["error"] = json!(error);
    }
    // Acceptance ledger (FR-P1-09): inferred level + gate outcome.
    {
        let mut ledger_map = crate::p1::launch_child::GATE_LEDGER
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(ledger) = ledger_map.remove(&(ctx.run_id.clone(), 0)) {
            single["acceptance"] = ledger;
        }
    }
    if let Some(session_file) = &result.session_file {
        single["sessionFile"] = json!(session_file.to_string_lossy());
    }
    if let Some(paths) = &result.artifact_paths {
        single["artifactPaths"] = paths.to_json();
    }
    if let Some(truncation) = &result.truncation {
        single["truncation"] = truncation.clone();
    }
    if let Some(activity) = result.activity_state {
        single["activityState"] = json!(activity.as_str());
    }
    if let Some(last_activity) = result.last_activity_at {
        single["lastActivityAt"] = json!(last_activity);
    }
    single["finalOutput"] = json!(result.final_output);
    if let Some(saved) = &outcome.saved_output_path {
        single["savedOutputPath"] = json!(saved.to_string_lossy());
    }
    // #2302: the tool-budget terminal state attaches with the blocked flag
    // when the child reported a hard-block for this run's budget.
    if let Some(state) = &outcome.tool_budget {
        single["toolBudget"] = state.clone();
        single["toolBudgetBlocked"] = json!(state.get("outcome") == Some(&json!("hard-blocked")));
    }
    let mut details = json!({
        "mode": "single",
        "runId": run_id,
        "results": [single],
    });
    // Upstream only sets `result.controlEvents` when at least one event was
    // emitted (execution.ts:1674); the composite paths do the same.
    if !result.control_events.is_empty() {
        details["controlEvents"] = json!(result.control_events);
    }
    let timeout = spec
        .timeout_ms
        .or(ctx.top_timeout_ms)
        .or(agent.default_timeout_ms)
        .or_else(|| ctx.config.resolve_default_timeout_ms())
        .or(Some(
            crate::runner::foreground::DEFAULT_FOREGROUND_TIMEOUT_MS,
        ));
    if let Some(timeout) = timeout {
        details["timeoutMs"] = json!(timeout);
    }
    if let Some(dir) = &ctx.artifacts_dir
        && let Some(paths) = &result.artifact_paths
    {
        details["artifacts"] = json!({
            "dir": dir.to_string_lossy(),
            "files": [paths.to_json()],
        });
    }
    details["totalChildUsage"] = result.usage.clone();
    details["totalCost"] = json!(
        result
            .usage
            .get("cost")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    );
    details
}

/// Per-task worktree enablement (FR-P1-06): each task takes its own
/// `worktree` override over the top-level default; `None` when nothing ends
/// up enabled (no plan, no repo probe).
fn worktree_enabled_flags(
    entries: &[crate::p1::parallel::TaskEntry],
    top_worktree: bool,
) -> Option<Vec<bool>> {
    let enabled: Vec<bool> = entries
        .iter()
        .map(|entry| entry.worktree_override.unwrap_or(top_worktree))
        .collect();
    enabled.iter().any(|e| *e).then_some(enabled)
}

/// Build the worktree plan for a parallel batch when any task opts in
/// (top-level `worktree: true` or per-task `worktree: true`).
fn build_worktree_plan(
    entries: &[crate::p1::parallel::TaskEntry],
    object: &serde_json::Map<String, Value>,
    ctx: &crate::p1::launch_child::RunCtx,
) -> Result<Option<std::sync::Arc<crate::p1::parallel::WorktreePlan>>, String> {
    let top_worktree = object
        .get("worktree")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(enabled) = worktree_enabled_flags(entries, top_worktree) else {
        return Ok(None);
    };
    // R7.1.5.3: the validated baseRef decides the worktree base and the patch
    // base commit (default HEAD).
    let base_ref = object.get("baseRef").and_then(Value::as_str);
    let (toplevel, base_commit) =
        crate::p1::worktree::resolve_repo_base_with_ref(&ctx.base_cwd, base_ref)?;
    let base_dir = crate::p1::worktree::resolve_worktree_base_dir(&ctx.config, &toplevel)?;
    Ok(Some(std::sync::Arc::new(
        crate::p1::parallel::WorktreePlan {
            toplevel,
            base_commit,
            base_dir,
            enabled,
            config: ctx.config.clone(),
            diffs: std::sync::Mutex::new(Vec::new()),
            pending: std::sync::Mutex::new(Vec::new()),
        },
    )))
}

/// Output claims for a tasks batch (R7.1.6.3). Explicit overrides and
/// inherited **absolute** agent defaults participate; inherited **relative**
/// defaults are isolated upstream (`child-launch-plan.ts:129-146`) and would
/// be false positives here (TE16 §7.3-4, independent-review observation 2).
fn task_output_claims(
    entries: &[crate::p1::parallel::TaskEntry],
    agents: &[discover::AgentConfig],
) -> Vec<crate::p1::parallel::OutputClaim> {
    entries
        .iter()
        .filter_map(|entry| {
            let agent_output = discover::resolve_agent_name(agents, &entry.spec.agent_name)
                .ok()
                .flatten()
                .and_then(|agent| agent.output.as_deref());
            crate::p1::parallel::output_claim(
                format!(
                    "tasks[{}] ({})",
                    entry.spec.child_index, entry.spec.agent_name
                ),
                &entry.spec.output,
                agent_output,
            )
        })
        .collect()
}

/// Output claims for a chain (R7.1.6.3; same inherited-default rule as
/// [`task_output_claims`]).
fn step_output_claims(
    steps: &[crate::p1::chain::StepSpec],
    agents: &[discover::AgentConfig],
) -> Vec<crate::p1::parallel::OutputClaim> {
    steps
        .iter()
        .enumerate()
        .filter_map(|(index, step)| {
            let agent_output = discover::resolve_agent_name(agents, &step.agent_name)
                .ok()
                .flatten()
                .and_then(|agent| agent.output.as_deref());
            crate::p1::parallel::output_claim(
                format!("steps[{index}] ({})", step.agent_name),
                &step.output,
                agent_output,
            )
        })
        .collect()
}

/// `tasks` composition dispatch (FR-P1-01, ADR-0018).
/// Session directory of a child in a derived per-run root (the lookup used
/// after the child exits). An explicit/shared root is not recorded: the
/// newest `.jsonl` there could belong to another run.
fn derived_child_session_dir(
    ctx: &crate::p1::launch_child::RunCtx,
    child_index: u32,
    has_session_file: bool,
) -> Option<std::path::PathBuf> {
    if has_session_file || !ctx.session_root_is_derived {
        return None;
    }
    if ctx.session_root == ctx.base_cwd {
        Some(ctx.session_root.clone())
    } else {
        Some(ctx.session_root.join(format!("run-{child_index}")))
    }
}

/// Effective context policy for a child (mirrors `launch_child.rs`): explicit
/// step context > top-level > agent default; `context: "profile"` uses the
/// agent default directly.
fn history_child_context(
    ctx: &crate::p1::launch_child::RunCtx,
    spec_context: Option<discover::ContextMode>,
    context_profile: bool,
    agent: Option<&discover::AgentConfig>,
) -> discover::ContextMode {
    if context_profile {
        agent
            .and_then(|agent| agent.default_context)
            .unwrap_or(discover::ContextMode::Fresh)
    } else {
        spec_context
            .or(ctx.top_context)
            .or_else(|| agent.and_then(|agent| agent.default_context))
            .unwrap_or(discover::ContextMode::Fresh)
    }
}

/// `(session_dir, exact_session_file)` for a launch-time history record.
/// Fresh children get their per-child root; fork children additionally carry
/// the predictable branch file. If a fork degrades to fresh, the file is
/// absent and restore falls back to scanning the per-child root.
fn history_child_sessions(
    ctx: &crate::p1::launch_child::RunCtx,
    child_index: u32,
    has_session_file: bool,
    context: discover::ContextMode,
) -> (Option<std::path::PathBuf>, Option<std::path::PathBuf>) {
    if has_session_file {
        return (None, None);
    }
    let dir = derived_child_session_dir(ctx, child_index, false);
    let fork = (context == discover::ContextMode::Fork)
        .then(|| crate::p1::launch_child::fork_session_file(ctx, child_index));
    (dir, fork)
}

fn agent_thinking_level(agent: &discover::AgentConfig) -> Option<&str> {
    match &agent.thinking {
        discover::ThinkingSpec::Level(level) => Some(level.as_str()),
        _ => None,
    }
}

/// Launch-time foreground-history record for a composite batch. The fields
/// mirror the single-child record so `status`/`restore`/`resume` share one
/// reader (upstream `ForegroundResumeRun` admits `parallel`/`chain`).
fn persist_composite_running(
    ctx: &crate::p1::launch_child::RunCtx,
    mode: &str,
    children: &[crate::runner::foreground_history::ForegroundRunningChild<'_>],
) {
    crate::runner::foreground_history::persist_running_children(
        &ctx.run_id,
        ctx.parent_session_id.as_deref(),
        &ctx.base_cwd,
        mode,
        children,
    );
}

fn persist_composite_final(
    ctx: &crate::p1::launch_child::RunCtx,
    mode: &str,
    children: &[crate::runner::foreground_history::ForegroundFinalChild<'_>],
) {
    crate::runner::foreground_history::persist_final_children(
        &ctx.run_id,
        ctx.parent_session_id.as_deref(),
        &ctx.base_cwd,
        mode,
        children,
    );
}

fn dispatch_tasks(
    object: &serde_json::Map<String, Value>,
    agents: &[discover::AgentConfig],
    ctx: &crate::p1::launch_child::RunCtx,
    runtime: &crate::PluginRuntime,
) -> ToolOutcome {
    // Parallel batches never stream (upstream has no onUpdate wrapper on
    // the parallel composition — TE09 Out list); drop any dispatch sink.
    let mut ctx = ctx.clone();
    ctx.frame_sink = None;
    let ctx = &ctx;
    let max_tasks = ctx.config.parallel_max_tasks();
    let entries = match crate::p1::parallel::parse_tasks(
        object.get("tasks").unwrap_or(&Value::Null),
        max_tasks,
    ) {
        Ok(entries) => entries,
        Err(error) => return ToolOutcome::mode_error("parallel", error),
    };
    // Upstream canonicalizes every task agent before any execution
    // (`canonicalizeExecutionParams`): a typo in a later task must not let
    // the earlier tasks start (v0.1.6 review round 2, B1).
    if let Err(error) = crate::p1::parallel::validate_task_agents(&entries, agents) {
        return ToolOutcome::mode_error("parallel", error);
    }
    // R7.1.6.3: reject explicit output collisions before any spawn.
    if let Err(error) =
        crate::p1::parallel::validate_output_collisions(&task_output_claims(&entries, agents))
    {
        return ToolOutcome::mode_error("parallel", error);
    }
    let concurrency = ctx.config.parallel_concurrency(object.get("concurrency")) as usize;
    // Worktree isolation (FR-P1-06): top-level `worktree: true` defaults
    // every task in (per-task `worktree: false` opts out) and a per-task
    // `worktree: true` opts in on its own — `build_worktree_plan` returns
    // None when no task ends up enabled.
    let worktree_plan = match build_worktree_plan(&entries, object, ctx) {
        Ok(plan) => plan,
        Err(error) => return ToolOutcome::mode_error("parallel", error),
    };
    // TE51 review P1-7: composite foreground runs get the same history as a
    // single run (upstream `ForegroundResumeRun` admits mode parallel/chain).
    let history_agents: Vec<Option<&discover::AgentConfig>> = entries
        .iter()
        .map(|entry| {
            discover::resolve_agent_name(agents, &entry.spec.agent_name)
                .ok()
                .flatten()
        })
        .collect();
    let history_sessions: Vec<(Option<std::path::PathBuf>, Option<std::path::PathBuf>)> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let context = history_child_context(
                ctx,
                entry.spec.context,
                entry.spec.context_profile,
                history_agents[index],
            );
            history_child_sessions(
                ctx,
                entry.spec.child_index,
                entry.spec.session_file.is_some(),
                context,
            )
        })
        .collect();
    let running_children: Vec<crate::runner::foreground_history::ForegroundRunningChild<'_>> =
        entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let agent = history_agents[index];
                crate::runner::foreground_history::ForegroundRunningChild {
                    index: entry.spec.child_index as usize,
                    agent: agent
                        .map(|agent| agent.name.as_str())
                        .unwrap_or(entry.spec.agent_name.as_str()),
                    child_cwd: entry.spec.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                    model: entry
                        .spec
                        .model
                        .as_deref()
                        .or_else(|| agent.and_then(|agent| agent.model.as_deref())),
                    thinking: entry
                        .spec
                        .thinking
                        .as_deref()
                        .or_else(|| agent.and_then(agent_thinking_level)),
                    session_dir: history_sessions[index].0.as_deref(),
                    session_file: entry
                        .spec
                        .session_file
                        .as_deref()
                        .or(history_sessions[index].1.as_deref()),
                }
            })
            .collect();
    persist_composite_running(ctx, "parallel", &running_children);
    let outcomes = match crate::p1::parallel::run_parallel(
        &entries,
        agents,
        ctx,
        runtime,
        concurrency,
        worktree_plan.clone(),
    ) {
        Ok(outcomes) => outcomes,
        Err(error) => {
            crate::runner::foreground_history::discard_running(&ctx.run_id);
            return ToolOutcome::mode_error("parallel", error);
        }
    };
    let final_children: Vec<crate::runner::foreground_history::ForegroundFinalChild<'_>> = entries
        .iter()
        .zip(outcomes.iter())
        .enumerate()
        .map(
            |(index, (entry, outcome))| crate::runner::foreground_history::ForegroundFinalChild {
                index: entry.spec.child_index as usize,
                agent: outcome.agent.as_str(),
                child_cwd: entry.spec.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                model: outcome.result.model.as_deref(),
                thinking: outcome.result.thinking.as_deref(),
                session_dir: history_sessions[index].0.as_deref(),
                result: &outcome.result,
            },
        )
        .collect();
    persist_composite_final(ctx, "parallel", &final_children);
    // V110-04 R110-S06 (#3283): the result carries the handoff reference
    // (`formatParallelHandoffReference`, subagent-executor.ts:4197 @
    // f8248a7d) — after cleanup a patch is the only copy of the work and
    // nothing applies it to the parent's checkout.
    let handoff_suffix = worktree_plan
        .as_ref()
        .and_then(|plan| {
            crate::p1::parallel::finalize_worktree_handoff(plan, &ctx.run_id, &ctx.base_cwd)
        })
        .and_then(|manifest| crate::p1::worktree::read_handoff_reference(&manifest))
        .map(|reference| crate::p1::worktree::format_parallel_handoff_reference(&reference));
    record_runs(
        &outcomes
            .iter()
            .map(|o| (o.agent.clone(), o.exit_code, 0, o.error.clone()))
            .collect::<Vec<_>>(),
        &ctx.run_id,
        ctx.parent_session_id.as_deref(),
    );

    let any_failed = outcomes.iter().any(|o| o.exit_code != 0);
    let text = crate::p1::parallel::aggregate_parallel_outputs(&outcomes);
    let text = match handoff_suffix {
        Some(suffix) if !suffix.is_empty() => format!("{text}\n\n{suffix}"),
        _ => text,
    };
    let total_usage = sum_usage(&outcomes);
    let result_details: Vec<Value> = outcomes.iter().map(|o| o.details.clone()).collect();
    let (activity, control_events) = aggregate_control(&result_details);
    let mut details = json!({
        "mode": "parallel",
        "runId": ctx.run_id,
        "results": result_details,
        "totalChildUsage": total_usage.clone(),
        "totalCost": total_usage["cost"].as_f64().unwrap_or(0.0),
    });
    if let Some(activity) = activity {
        details["activityState"] = json!(activity);
    }
    if !control_events.is_empty() {
        details["controlEvents"] = json!(control_events);
    }
    crate::missions::attach_outcome(&ctx.run_id, &details);
    ToolOutcome {
        text,
        details,
        is_error: any_failed,
    }
}

/// `steps` composition dispatch (FR-P1-02, ADR-0018).
fn dispatch_steps(
    object: &serde_json::Map<String, Value>,
    agents: &[discover::AgentConfig],
    ctx: &crate::p1::launch_child::RunCtx,
    runtime: &crate::PluginRuntime,
) -> ToolOutcome {
    let steps = match crate::p1::chain::parse_steps(object.get("steps").unwrap_or(&Value::Null)) {
        Ok(steps) => steps,
        Err(error) => return ToolOutcome::mode_error("chain", error),
    };
    // Upstream canonicalizes every step agent before any execution: a typo
    // in a later step must not run the earlier steps first (v0.1.6 review
    // round 2, B2).
    if let Err(error) = crate::p1::chain::validate_step_agents(&steps, agents) {
        return ToolOutcome::mode_error("chain", error);
    }
    // R7.1.6.3: reject explicit output collisions before any spawn.
    if let Err(error) =
        crate::p1::parallel::validate_output_collisions(&step_output_claims(&steps, agents))
    {
        return ToolOutcome::mode_error("chain", error);
    }
    let original_task = object
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // TE51 review P1-7: chain runs persist a composite foreground record too
    // (mode "chain"); every declared step starts in `running` so a host exit
    // leaves a restorable shape.
    let history_agents: Vec<Option<&discover::AgentConfig>> = steps
        .iter()
        .map(|step| {
            discover::resolve_agent_name(agents, &step.agent_name)
                .ok()
                .flatten()
        })
        .collect();
    let history_sessions: Vec<(Option<std::path::PathBuf>, Option<std::path::PathBuf>)> = steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let context = history_child_context(
                ctx,
                step.context,
                step.context_profile,
                history_agents[index],
            );
            history_child_sessions(ctx, index as u32, false, context)
        })
        .collect();
    let running_children: Vec<crate::runner::foreground_history::ForegroundRunningChild<'_>> =
        steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let agent = history_agents[index];
                crate::runner::foreground_history::ForegroundRunningChild {
                    index,
                    agent: agent
                        .map(|agent| agent.name.as_str())
                        .unwrap_or(step.agent_name.as_str()),
                    child_cwd: step.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                    model: step
                        .model
                        .as_deref()
                        .or_else(|| agent.and_then(|agent| agent.model.as_deref())),
                    thinking: step
                        .thinking
                        .as_deref()
                        .or_else(|| agent.and_then(agent_thinking_level)),
                    session_dir: history_sessions[index].0.as_deref(),
                    session_file: history_sessions[index].1.as_deref(),
                }
            })
            .collect();
    persist_composite_running(ctx, "chain", &running_children);
    let (completed, failed) =
        match crate::p1::chain::run_chain(&steps, agents, ctx, runtime, &original_task) {
            Ok(result) => result,
            Err(error) => {
                crate::runner::foreground_history::discard_running(&ctx.run_id);
                return ToolOutcome::mode_error("chain", error);
            }
        };
    // Persist every declared step, including steps that never launched
    // because a stop or the usage budget ended the chain. Otherwise the
    // final record silently drops those steps and status/resume cannot see
    // them.
    let mut outcome_by_index = std::collections::BTreeMap::new();
    for outcome in completed.iter().chain(failed.iter()) {
        outcome_by_index.insert(outcome.index, outcome);
    }
    let mut synthetic_results: Vec<crate::runner::foreground::ForegroundRunResult> = Vec::new();
    for (index, _) in steps.iter().enumerate() {
        if !outcome_by_index.contains_key(&index) {
            let message = "Run ended before this step started.";
            synthetic_results.push(crate::runner::foreground::ForegroundRunResult {
                exit_code: -1,
                error: Some(message.to_string()),
                final_output: message.to_string(),
                ..crate::runner::foreground::ForegroundRunResult::default()
            });
        }
    }
    let mut synthetic = synthetic_results.iter();
    let final_children: Vec<crate::runner::foreground_history::ForegroundFinalChild<'_>> = steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            if let Some(outcome) = outcome_by_index.get(&index) {
                return crate::runner::foreground_history::ForegroundFinalChild {
                    index,
                    agent: outcome.agent.as_str(),
                    child_cwd: step.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                    model: outcome.result.model.as_deref(),
                    thinking: outcome.result.thinking.as_deref(),
                    session_dir: history_sessions
                        .get(index)
                        .and_then(|session| session.0.as_deref()),
                    result: &outcome.result,
                };
            }
            let result = synthetic
                .next()
                .expect("one synthetic result per unrun step");
            crate::runner::foreground_history::ForegroundFinalChild {
                index,
                agent: step.agent_name.as_str(),
                child_cwd: step.cwd.as_deref().unwrap_or(&ctx.base_cwd),
                model: step
                    .model
                    .as_deref()
                    .or_else(|| history_agents[index].and_then(|agent| agent.model.as_deref())),
                thinking: step
                    .thinking
                    .as_deref()
                    .or_else(|| history_agents[index].and_then(agent_thinking_level)),
                session_dir: history_sessions
                    .get(index)
                    .and_then(|session| session.0.as_deref()),
                result,
            }
        })
        .collect();
    persist_composite_final(ctx, "chain", &final_children);
    record_runs(
        &completed
            .iter()
            .map(|s| (s.agent.clone(), s.exit_code, 0, s.error.clone()))
            .collect::<Vec<_>>(),
        &ctx.run_id,
        ctx.parent_session_id.as_deref(),
    );

    // Chain output: the last completed step's output (or the failure text).
    let (text, is_error) = match (&completed.last(), &failed) {
        (Some(last), None) => (last.output.clone(), false),
        (_, Some(failure)) => {
            let error = failure
                .error
                .clone()
                .unwrap_or_else(|| "Chain step failed".to_string());
            let mut lines = vec![format!(
                "Chain failed at step {} ({}): {error}",
                failure.index + 1,
                failure.agent
            )];
            for step in &completed {
                lines.push(format!(
                    "\n=== Step {} ({}) ===\n{}",
                    step.index + 1,
                    step.agent,
                    step.output
                ));
            }
            (lines.join("\n"), true)
        }
        (None, None) => ("(no output)".to_string(), false),
    };
    let mut results: Vec<Value> = completed.iter().map(|s| s.details.clone()).collect();
    if let Some(failure) = &failed {
        results.push(failure.details.clone());
    }
    let (activity, control_events) = aggregate_control(&results);
    let mut details = json!({
        "mode": "chain",
        "runId": ctx.run_id,
        "results": results,
        "chainStepCount": steps.len(),
    });
    if let Some(activity) = activity {
        details["activityState"] = json!(activity);
    }
    if !control_events.is_empty() {
        details["controlEvents"] = json!(control_events);
    }
    crate::missions::attach_outcome(&ctx.run_id, &details);
    ToolOutcome {
        text,
        details,
        is_error,
    }
}

/// Async (background) dispatch (FR-P1-04): budget preflight, run registration,
/// spawn the runner task, return the receipt immediately.
fn dispatch_async(
    object: &serde_json::Map<String, Value>,
    agents: &[discover::AgentConfig],
    ctx: &crate::p1::launch_child::RunCtx,
    host: &dyn HostContext,
    runtime: &crate::PluginRuntime,
    has_tasks: bool,
    has_steps: bool,
) -> ToolOutcome {
    let body = if has_tasks {
        let entries = match crate::p1::parallel::parse_tasks(
            object.get("tasks").unwrap_or(&Value::Null),
            ctx.config.parallel_max_tasks(),
        ) {
            Ok(entries) => entries,
            Err(error) => return ToolOutcome::mode_error("parallel", error),
        };
        // Upstream canonicalizes every task agent before the receipt is
        // returned (v0.1.6 review round 2, B1/B2): the async path must not
        // consume the spawn budget, create a run directory, or answer
        // "started" for a batch that cannot launch.
        if let Err(error) = crate::p1::parallel::validate_task_agents(&entries, agents) {
            return ToolOutcome::mode_error("parallel", error);
        }
        // R7.1.6.3: fail closed before the receipt is returned.
        if let Err(error) =
            crate::p1::parallel::validate_output_collisions(&task_output_claims(&entries, agents))
        {
            return ToolOutcome::mode_error("parallel", error);
        }
        let concurrency = ctx.config.parallel_concurrency(object.get("concurrency")) as usize;
        // Same worktree opt-in as the foreground path (FR-P1-06): top-level
        // or per-task `worktree: true`.
        let worktree_plan = match build_worktree_plan(&entries, object, ctx) {
            Ok(plan) => plan,
            Err(error) => return ToolOutcome::mode_error("parallel", error),
        };
        crate::runner::background::AsyncBody::Tasks {
            entries,
            concurrency,
            worktree_plan,
        }
    } else if has_steps {
        let steps = match crate::p1::chain::parse_steps(object.get("steps").unwrap_or(&Value::Null))
        {
            Ok(steps) => steps,
            Err(error) => return ToolOutcome::mode_error("chain", error),
        };
        // Upstream canonicalizes every step agent before the receipt is
        // returned (v0.1.6 review round 2, B1/B2).
        if let Err(error) = crate::p1::chain::validate_step_agents(&steps, agents) {
            return ToolOutcome::mode_error("chain", error);
        }
        // R7.1.6.3: fail closed before the receipt is returned.
        if let Err(error) =
            crate::p1::parallel::validate_output_collisions(&step_output_claims(&steps, agents))
        {
            return ToolOutcome::mode_error("chain", error);
        }
        let original_task = object
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        crate::runner::background::AsyncBody::Steps {
            steps,
            original_task,
        }
    } else {
        let spec = crate::p1::launch_child::ChildSpec::from_params(object);
        match discover::resolve_agent_name(agents, &spec.agent_name) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return ToolOutcome::error(discover::unknown_agent_error(&spec.agent_name, agents));
            }
            Err(message) => return ToolOutcome::error(message),
        }
        crate::runner::background::AsyncBody::Single {
            spec: Box::new(spec),
        }
    };

    let body_mode = match &body {
        crate::runner::background::AsyncBody::Single { .. } => "single",
        crate::runner::background::AsyncBody::Tasks { .. } => "parallel",
        crate::runner::background::AsyncBody::Steps { .. } => "chain",
    };
    let session_id = ctx.parent_session_id.clone();
    let planned = match &body {
        crate::runner::background::AsyncBody::Single { .. } => 1,
        crate::runner::background::AsyncBody::Tasks { entries, .. } => entries.len() as u64,
        crate::runner::background::AsyncBody::Steps { steps, .. } => steps.len() as u64,
    };

    // Fanout self-extension preflight (TE18 tracking item 1, v0.1.4 M7):
    // reject the misconfiguration BEFORE the session spawn budget is
    // reserved — the in-depth child-argv check stays as defense in depth
    // (same message, single source in `launch_child`).
    let body_agent_names: Vec<String> = match &body {
        crate::runner::background::AsyncBody::Single { spec } => vec![spec.agent_name.clone()],
        crate::runner::background::AsyncBody::Tasks { entries, .. } => entries
            .iter()
            .map(|entry| entry.spec.agent_name.clone())
            .collect(),
        crate::runner::background::AsyncBody::Steps { steps, .. } => {
            steps.iter().map(|step| step.agent_name.clone()).collect()
        }
    };
    if let Some(error) = crate::p1::launch_child::preflight_self_extension(
        &body_agent_names,
        agents,
        crate::launch::binary::resolve_self_extension_path().as_deref(),
    ) {
        return ToolOutcome::mode_error(body_mode, error);
    }

    // Budget preflight (ADR-0019 §4): session spawn ledger first (releases on
    // nothing — spawns are cumulative), then the active-async capacity slot.
    let spawn_ledger = crate::runner::background::SpawnBudgetLedger::open(
        session_id.as_deref().unwrap_or("no-session"),
    );
    if let Err(error) = spawn_ledger.reserve(planned, ctx.config.max_subagent_spawns_per_session())
    {
        return ToolOutcome::mode_error(body_mode, error);
    }
    let capacity = crate::runner::background::ActiveAsyncCapacity::open(
        session_id.as_deref().unwrap_or("no-session"),
    );
    let limit = ctx
        .config
        .max_active_async_runs_per_session()
        .unwrap_or(u64::MAX);
    let slot = match capacity.acquire(&ctx.run_id, limit) {
        Ok(slot) => slot,
        Err(error) => return ToolOutcome::mode_error(body_mode, error),
    };

    let handle = crate::runner::background::start_run(&ctx.run_id, session_id.as_deref(), &body);
    // TE11 FR-C: the fleet strip's 0→1 boundary — spawn the singleton
    // refresh loop right after the first run registers (no-op while one is
    // alive; it exits on the empty snapshot and respawns here).
    if let Some(calls) = host.async_calls() {
        crate::fleet::ensure_refresh_loop(runtime, calls, session_id.clone());
    }
    let notify = crate::runner::background::AsyncNotify {
        calls: host.async_calls(),
        session_id: session_id.clone(),
    };
    let drive_ctx = clone_ctx_for_async(ctx);
    let drive_handle = handle.clone();
    runtime.spawn(crate::runner::background::drive_run_and_release(
        drive_handle,
        drive_ctx,
        body,
        notify,
        session_id,
        slot,
    ));

    let receipt = crate::runner::background::receipt(&ctx.run_id, &handle.run_dir);
    crate::missions::attach_outcome(&ctx.run_id, &receipt);
    ToolOutcome {
        text: format!(
            "Background run {} started ({}); completion will arrive as a session message. Use subagent({{action:\"status\"}}) to inspect.",
            ctx.run_id,
            receipt["status"].as_str().unwrap_or("running")
        ),
        details: receipt,
        is_error: false,
    }
}

/// `RunCtx` clone for the driver task. The streaming seam and the abort
/// probe are dispatch-owned (they die with the toolExecute call); the async
/// run never frames and must not die with the dispatching turn.
fn clone_ctx_for_async(ctx: &crate::p1::launch_child::RunCtx) -> crate::p1::launch_child::RunCtx {
    let mut clone = ctx.clone();
    clone.frame_sink = None;
    clone.abort_probe = None;
    // R110-S18: background children announce through `subagent:async-started`.
    clone.lifecycle_calls = None;
    // #55: async children never detach on asks — their parent is idle
    // between turns and wakes through the fleet-loop ask delivery.
    clone.detach_ctx = None;
    // V19-03 S11: background child launches persist the trusted record.
    clone.async_recovery = true;
    clone
}

fn record_runs(
    records: &[(String, i32, u64, Option<String>)],
    run_id: &str,
    session_id: Option<&str>,
) {
    let mut memory = FOREGROUND_RUN_MEMORY
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for (agent, exit_code, duration_ms, error) in records {
        memory.runs.push(ForegroundRunRecord {
            run_id: run_id.to_string(),
            session_id: session_id.map(str::to_string),
            agent: agent.clone(),
            exit_code: *exit_code,
            duration_ms: *duration_ms,
            error: error.clone(),
        });
    }
}

fn sum_usage(outcomes: &[crate::p1::parallel::ParallelTaskOutcome]) -> Value {
    // Aggregate over the per-child usage blocks, keeping the single-run
    // usage shape (upstream totalChildUsage): token counters and cost sum;
    // a missing block contributes nothing.
    let mut input = 0u64;
    let mut output = 0u64;
    let mut cache_read = 0u64;
    let mut cache_write = 0u64;
    let mut cost = 0.0f64;
    for outcome in outcomes {
        let usage = outcome.details["usage"].clone();
        input += usage["input"].as_u64().unwrap_or(0);
        output += usage["output"].as_u64().unwrap_or(0);
        cache_read += usage["cacheRead"].as_u64().unwrap_or(0);
        cache_write += usage["cacheWrite"].as_u64().unwrap_or(0);
        cost += usage["cost"].as_f64().unwrap_or(0.0);
    }
    json!({
        "input": input,
        "output": output,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "cost": cost,
    })
}
/// `formatFailedSingleRunOutput` (executor 1846-1857).
fn format_failed_single_run_output(
    error: &Option<String>,
    output: &str,
    artifact_paths: Option<&artifacts::ArtifactPaths>,
) -> String {
    let error = error.clone().unwrap_or_else(|| "Failed".to_string());
    let output = output.trim();
    let mut lines = vec![error.clone()];
    if !output.is_empty() && output != error.trim() {
        lines.push(String::new());
        lines.push("Output:".to_string());
        lines.push(output.to_string());
    }
    if let Some(paths) = artifact_paths
        && paths.output_path.exists()
    {
        lines.push(String::new());
        lines.push(format!(
            "Output artifact: {}",
            paths.output_path.to_string_lossy()
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_the_builtin_parallel_workflow() {
        let mut object = serde_json::json!({
            "workflow": "parallel",
            "args": {"tasks": [
                {"agent": "scout", "task": "a", "cwd": "/tmp", "model": "p/m"},
                {"agent": "worker", "task": "b"}
            ]}
        })
        .as_object()
        .unwrap()
        .clone();
        normalize_workflow_request(&mut object).expect("valid parallel workflow");
        assert!(object.get("workflow").is_none());
        assert!(object.get("args").is_none());
        let tasks = object["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0]["cwd"], "/tmp");
        assert_eq!(tasks[1]["agent"], "worker");
    }

    #[test]
    fn rejects_invalid_builtin_parallel_workflow_shapes() {
        for (value, needle) in [
            (
                serde_json::json!({"workflow": "review"}),
                "Unknown workflow",
            ),
            (
                serde_json::json!({"workflow": "parallel", "args": {"other": []}}),
                "unsupported fields",
            ),
            (
                serde_json::json!({"workflow": "parallel", "args": {"tasks": []}}),
                "non-empty array",
            ),
            (
                serde_json::json!({"workflow": "parallel", "args": {"tasks": [{"agent": "scout", "task": "x", "thinking": "high"}]}}),
                "accepts only agent, task, cwd, model",
            ),
            (
                serde_json::json!({"workflow": "parallel", "agent": "scout", "args": {"tasks": [{"agent": "scout", "task": "x"}]}}),
                "cannot be combined with agent",
            ),
            (
                serde_json::json!({"workflow": "parallel", "tasks": [{"agent": "scout", "task": "x"}], "args": {"tasks": [{"agent": "scout", "task": "x"}]}}),
                "cannot be combined with tasks",
            ),
            (
                serde_json::json!({"workflow": "parallel", "steps": [{"agent": "scout", "task": "x"}], "args": {"tasks": [{"agent": "scout", "task": "x"}]}}),
                "cannot be combined with tasks",
            ),
            (
                serde_json::json!({"workflow": "parallel", "action": "list", "args": {"tasks": [{"agent": "scout", "task": "x"}]}}),
                "cannot be combined with action",
            ),
            (serde_json::json!({"workflow": 7}), "non-empty string"),
            (
                serde_json::json!({"workflow": "parallel", "args": {"tasks": [{"task": "x"}]}}),
                "missing a non-empty agent",
            ),
            (
                serde_json::json!({"workflow": "parallel", "args": {"tasks": [{"agent": "scout"}]}}),
                "missing a non-empty task",
            ),
            (
                serde_json::json!({"args": {"tasks": [{"agent": "scout", "task": "x"}]}}),
                "only valid together with workflow",
            ),
        ] {
            let mut object = value.as_object().unwrap().clone();
            let error = normalize_workflow_request(&mut object).expect_err("rejected");
            assert!(error.contains(needle), "{error}");
        }
    }

    /// V110-04 R110-S19 (#3320, v0.90.0): a named `parallel` call takes a
    /// top-level `globalConcurrencyLimit` (positive integer; `1` runs the
    /// tasks one at a time) that becomes this call's `concurrency` cap, and
    /// `args.concurrency` is rejected with the upstream `concurrencyAdvice`
    /// sentence (`workflow-resources.ts:167` @ f8248a7d).
    #[test]
    fn accepts_global_concurrency_limit_and_points_args_concurrency_at_it() {
        let mut object = serde_json::json!({
            "workflow": "parallel", "globalConcurrencyLimit": 1,
            "args": { "tasks": [{ "agent": "scout", "task": "x", "label": "Check parser" }] }
        })
        .as_object()
        .unwrap()
        .clone();
        normalize_workflow_request(&mut object).expect("accepted");
        assert_eq!(object["concurrency"], serde_json::json!(1));
        assert!(object.get("globalConcurrencyLimit").is_none());
        // tasks[] keeps the label for the launcher (R110-S17).
        assert_eq!(
            object["tasks"][0]["label"],
            serde_json::json!("Check parser")
        );

        let mut object = serde_json::json!({
            "workflow": "parallel", "globalConcurrencyLimit": 3,
            "args": { "tasks": [{ "agent": "scout", "task": "x" }] }
        })
        .as_object()
        .unwrap()
        .clone();
        normalize_workflow_request(&mut object).expect("accepted");
        assert_eq!(object["concurrency"], serde_json::json!(3));

        for (bad, needle) in [
            (serde_json::json!(0), "positive integer"),
            (serde_json::json!(-1), "positive integer"),
            (serde_json::json!(1.5), "positive integer"),
            (serde_json::json!("2"), "positive integer"),
            (serde_json::json!(true), "positive integer"),
        ] {
            let mut object = serde_json::json!({
                "workflow": "parallel", "globalConcurrencyLimit": bad,
                "args": { "tasks": [{ "agent": "scout", "task": "x" }] }
            })
            .as_object()
            .unwrap()
            .clone();
            let error = normalize_workflow_request(&mut object).expect_err("rejected");
            assert!(error.contains(needle), "{error}");
            assert!(
                object.get("concurrency").is_none(),
                "no cap written on error"
            );
        }
        // The stringified integer reaches the resolver as a number (scalars
        // convert declared integer properties first, FR-J R3).
        let params = crate::scalars::normalize_subagent_params(&serde_json::json!({
            "workflow": "parallel", "globalConcurrencyLimit": "2",
            "args": { "tasks": [{ "agent": "scout", "task": "x" }] }
        }));
        let mut object = params.as_object().unwrap().clone();
        normalize_workflow_request(&mut object).expect("accepted");
        assert_eq!(object["concurrency"], serde_json::json!(2));

        let mut object = serde_json::json!({
            "workflow": "parallel", "args": { "tasks": [{ "agent": "scout", "task": "x" }], "concurrency": 2 }
        })
        .as_object()
        .unwrap()
        .clone();
        let error = normalize_workflow_request(&mut object).expect_err("rejected");
        assert!(
            error.ends_with(
                "Pass args.tasks: [{ agent, task }, ...]. To cap how many run at once, pass globalConcurrencyLimit at the top level, alongside workflow and args."
            ),
            "{error}"
        );
        // Without `args.concurrency` the advice sentence is absent.
        let mut object = serde_json::json!({ "workflow": "parallel", "args": { "other": 1 } })
            .as_object()
            .unwrap()
            .clone();
        let error = normalize_workflow_request(&mut object).expect_err("rejected");
        assert!(!error.contains("globalConcurrencyLimit"), "{error}");

        // R110-S17: tasks[] label bounds mirror `schemas.ts:301`.
        for bad in [
            serde_json::json!(""),
            serde_json::json!("x".repeat(81)),
            serde_json::json!(7),
        ] {
            let mut object = serde_json::json!({
                "workflow": "parallel",
                "args": { "tasks": [{ "agent": "scout", "task": "x", "label": bad }] }
            })
            .as_object()
            .unwrap()
            .clone();
            let error = normalize_workflow_request(&mut object).expect_err("rejected");
            assert!(
                error.contains(".label must be a string of 1 to 80 characters"),
                "{error}"
            );
        }
    }

    /// V110-04 R110-S20 (#3323): the registered schema drops the parameters a
    /// disabled feature group owns and a request naming one is refused with
    /// the upstream wording before any side effect.
    #[test]
    fn schema_and_gate_follow_disabled_features() {
        let full = tool_parameters_schema();
        let full_props = full["properties"].as_object().expect("properties");
        for key in [
            "share",
            "gate",
            "usageBudget",
            "control",
            "workflow",
            "args",
        ] {
            // `share` is an upstream-only parameter (no Gist sharing in rpi).
            if key == "share" {
                assert!(full_props.get(key).is_none());
                continue;
            }
            assert!(full_props.contains_key(key), "{key}");
        }
        let config = crate::config::ExtensionConfig {
            disabled_features: vec!["gates".to_string(), "usage-budgets".to_string()],
            ..crate::config::ExtensionConfig::new()
        };
        let filtered = tool_parameters_schema_with(&config.disabled_feature_surface());
        let props = filtered["properties"].as_object().expect("properties");
        assert!(props.get("gate").is_none());
        assert!(props.get("usageBudget").is_none());
        assert!(props.contains_key("toolBudget"));
        assert!(props.contains_key("agent"));
        // An empty surface keeps the full schema.
        let empty = crate::config::ExtensionConfig::new();
        assert_eq!(
            tool_parameters_schema_with(&empty.disabled_feature_surface()),
            full
        );
        let gate = |value: serde_json::Value| {
            disabled_feature_use_error(&config, value.as_object().expect("object"))
        };
        assert_eq!(
            gate(serde_json::json!({"agent": "scout", "task": "t", "gate": "npm test"})),
            Some(
                "subagent option 'gate' is disabled by config disabledFeatures \"gates\"."
                    .to_string()
            )
        );
        assert_eq!(
            gate(serde_json::json!({"agent": "scout", "task": "t", "options": {"usageBudget": {"tokens": 10}}})),
            Some("subagent option 'options.usageBudget' is disabled by config disabledFeatures \"usage-budgets\".".to_string())
        );
        assert_eq!(
            gate(serde_json::json!({"agent": "scout", "task": "t", "model": "m"})),
            None
        );
        assert_eq!(
            gate(serde_json::json!({"agent": "scout", "task": "t", "gate": null})),
            None
        );
        // An action owned by a disabled group.
        let config = crate::config::ExtensionConfig {
            disabled_features: vec!["spawn-budget-grants".to_string()],
            ..crate::config::ExtensionConfig::new()
        };
        assert_eq!(
            disabled_feature_use_error(
                &config,
                serde_json::json!({"action": "grant-spawn-budget", "additional": 1})
                    .as_object()
                    .unwrap()
            ),
            Some("subagent action 'grant-spawn-budget' is disabled by config disabledFeatures \"spawn-budget-grants\".".to_string())
        );
        // Without the setting nothing is refused.
        assert_eq!(
            disabled_feature_use_error(
                &crate::config::ExtensionConfig::new(),
                serde_json::json!({"agent": "scout", "task": "t", "gate": "npm test"})
                    .as_object()
                    .unwrap()
            ),
            None
        );
    }

    /// V110-04 R110-S24: `workflow: true` (inline ```js block) and the string
    /// "true" name the structured alternative instead of the generic
    /// non-empty-string error.
    #[test]
    fn workflow_true_names_the_structured_alternative() {
        for value in [serde_json::json!(true), serde_json::json!("true")] {
            let mut object = serde_json::json!({ "workflow": value })
                .as_object()
                .unwrap()
                .clone();
            let error = normalize_workflow_request(&mut object).expect_err("rejected");
            assert!(
                error.starts_with("workflow: true runs the inline ```js workflow block")
                    && error.contains("ADR-0016"),
                "{error}"
            );
        }
    }

    /// TE38 W1 (#2081/#2325 shared semantics): `build_worktree_plan` — the
    /// dispatch-time admission seam — rejects a dirty source tree with the
    /// upstream-verbatim message *before* any plan, budget, or run state
    /// exists; a clean tree resolves the plan.
    #[test]
    fn build_worktree_plan_admission_preflight() {
        let dir = std::env::temp_dir().join(format!(
            "rpi-sub-wt-plan-{}-{}",
            std::process::id(),
            crate::artifacts::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@t"],
            vec!["config", "user.name", "t"],
        ] {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("git");
        }
        std::fs::write(repo.join("base.txt"), "base").unwrap();
        std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(&repo)
            .output()
            .expect("git");
        std::process::Command::new("git")
            .args(["commit", "-q", "-m", "base"])
            .current_dir(&repo)
            .output()
            .expect("git");
        let ctx = crate::p1::launch_child::RunCtx {
            approval: None,
            required_launcher: None,
            resume_launcher: None,
            async_recovery: false,
            detach_ctx: None,
            lifecycle_calls: None,
            settings: Default::default(),
            config: Default::default(),
            base_cwd: repo.clone(),
            parent_session: None,
            parent_session_file: None,
            parent_session_id: None,
            parent_model: None,
            project_trusted: None,
            registry: Vec::new(),
            host_builtin_tool_names: Ok(Vec::new()),
            run_id: "te38plan1".to_string(),
            top_model: None,
            top_thinking: None,
            top_context: None,
            top_timeout_ms: None,
            top_turn_budget: None,
            top_tool_budget: None,
            usage_budget: None,
            artifacts_dir: None,
            session_root: dir.join("sessions"),
            session_root_is_derived: true,
            frame_sink: None,
            step_status: None,
            control: crate::runner::control::ResolvedControlConfig::default(),
            control_sink: None,
            abort_probe: None,
        };
        let entries = vec![crate::p1::parallel::TaskEntry {
            key: "a".to_string(),
            spec: crate::p1::launch_child::ChildSpec::from_params(
                serde_json::json!({ "agent": "scout", "task": "t" })
                    .as_object()
                    .unwrap(),
            ),
            worktree_override: None,
        }];
        let object = json!({ "worktree": true });
        let object = object.as_object().unwrap();
        // Clean tree: the plan resolves.
        assert!(build_worktree_plan(&entries, object, &ctx).is_ok());
        // Dirty tree: rejected with the verbatim message before any state
        // (V110-04 R110-S06 / #3276: the checkout and its changes are named).
        std::fs::write(repo.join("untracked.txt"), "dirty").unwrap();
        let error = build_worktree_plan(&entries, object, &ctx)
            .err()
            .expect("dirty tree must reject the admission");
        assert!(
            error.starts_with(&format!(
                "worktree isolation requires a clean git working tree: {}",
                repo.display()
            )) && error.contains("\n  ?? untracked.txt\nCommit or stash them first."),
            "{error}"
        );
        // No worktree opt-in: no probe at all (the plan is None without git).
        std::fs::write(repo.join("untracked2.txt"), "dirty").unwrap();
        let plain = json!({});
        assert!(
            build_worktree_plan(&entries, plain.as_object().unwrap(), &ctx)
                .unwrap()
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeout_alias_rules() {
        let parse = |raw: &str| {
            let value: Value = serde_json::from_str(raw).unwrap();
            check_timeout_aliases(value.as_object().unwrap())
        };
        assert!(parse(r#"{"timeoutMs":100,"maxRuntimeMs":100}"#).is_ok());
        assert!(parse(r#"{"timeoutMs":100}"#).is_ok());
        assert!(parse(r#"{"maxRuntimeMs":100}"#).is_ok());
        let err = parse(r#"{"timeoutMs":100,"maxRuntimeMs":200}"#).unwrap_err();
        assert!(err.contains("aliases"));
        assert_eq!(
            parse(r#"{"timeoutMs":0}"#).unwrap_err(),
            "timeoutMs must be a positive integer."
        );
        // #2517: values above the Node timer ceiling are rejected by name.
        assert_eq!(
            parse(r#"{"timeoutMs":2147483648}"#).unwrap_err(),
            "timeoutMs must be a positive integer no larger than 2147483647."
        );
        assert_eq!(
            parse(r#"{"maxRuntimeMs":2147483648}"#).unwrap_err(),
            "maxRuntimeMs must be a positive integer no larger than 2147483647."
        );
        // The exact ceiling still passes.
        assert!(parse(r#"{"timeoutMs":2147483647}"#).is_ok());
    }

    #[test]
    fn worktree_flags_per_task_opt_in() {
        let entries = |raw: &str| {
            crate::p1::parallel::parse_tasks(&serde_json::from_str::<Value>(raw).unwrap(), 32)
                .unwrap()
        };
        // No top-level flag, no per-task flags → no plan.
        assert_eq!(
            worktree_enabled_flags(
                &entries(r#"[{"agent":"worker","task":"a"},{"agent":"worker","task":"b"}]"#),
                false
            ),
            None
        );
        // Top-level true defaults every task in; per-task false opts out.
        assert_eq!(
            worktree_enabled_flags(
                &entries(
                    r#"[{"agent":"worker","task":"a"},{"agent":"worker","task":"b","worktree":false}]"#
                ),
                true
            ),
            Some(vec![true, false])
        );
        // Per-task true opts in on its own (FR-P1-06 child-level switch).
        assert_eq!(
            worktree_enabled_flags(
                &entries(
                    r#"[{"agent":"worker","task":"a"},{"agent":"worker","task":"b","worktree":true}]"#
                ),
                false
            ),
            Some(vec![false, true])
        );
    }

    #[test]
    fn aggregate_control_reads_flat_child_details_and_prefers_attention() {
        let results = vec![
            json!({
                "index": 0,
                "activityState": "active_long_running",
                "controlEvents": [{ "type": "active_long_running" }],
            }),
            json!({
                "index": 1,
                "activityState": "needs_attention",
                "controlEvents": [{ "type": "needs_attention" }],
            }),
        ];
        let (activity, events) = aggregate_control(&results);
        assert_eq!(activity, Some("needs_attention"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["type"], json!("needs_attention"));
    }

    #[test]
    fn aggregate_control_caps_the_concatenated_history() {
        let events: Vec<Value> = (0..100)
            .map(|index| json!({ "type": "active_long_running", "ts": index }))
            .collect();
        let results = vec![json!({ "index": 0, "controlEvents": events })];
        let (activity, events) = aggregate_control(&results);
        assert_eq!(activity, Some("active_long_running"));
        assert_eq!(events.len(), 64);
        assert_eq!(events.first().unwrap()["ts"], json!(36));
        assert_eq!(events.last().unwrap()["ts"], json!(99));
    }

    // ===== V110-03 FR-A (R5.1.1): management id surface in the schema =====

    /// Snapshot: the schema declares `id`/`runId` with the upstream wording
    /// (pi-subagents v0.88.1/v0.90.0 `schemas.ts:164-169`) and the `action`
    /// description enumerates every action, naming the ones that need `id`.
    #[test]
    fn schema_declares_id_and_run_id_with_the_upstream_wording() {
        let schema = tool_parameters_schema();
        let props = schema["properties"].as_object().expect("properties");
        assert_eq!(
            props["id"],
            json!({"type": "string", "description": "Run id/prefix for status/control."})
        );
        assert_eq!(
            props["runId"],
            json!({"type": "string", "description": "Target run ID; prefer id."})
        );
        let action = props["action"]["description"].as_str().unwrap();
        for action_name in [
            "list",
            "get",
            "status",
            "doctor",
            "interrupt",
            "stop",
            "steer",
            "resume",
            "refine",
            "refine.show",
            "refine.rollback",
            "grant-spawn-budget",
        ] {
            assert!(action.contains(action_name), "{action_name}: {action}");
        }
        for needing_id in [
            "status",
            "interrupt",
            "stop",
            "steer",
            "resume",
            "refine",
            "status view:transcript",
        ] {
            assert!(action.contains(needing_id), "{needing_id}: {action}");
        }
        assert!(
            action.contains("require id"),
            "the action description must say which actions require id: {action}"
        );
        // Every id-scoped helper property says so with one consistent phrase.
        for key in ["view", "index", "lines", "childId", "drain"] {
            let description = props[key]["description"].as_str().unwrap();
            assert!(
                description.contains("requires id"),
                "{key} description must state `requires id`: {description}"
            );
        }
        // No `additionalProperties` restriction (upstream TypeBox behavior).
        assert!(schema.get("additionalProperties").is_none());
    }
}
