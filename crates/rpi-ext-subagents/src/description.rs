//! Tool description resolution (toolDescriptionMode full/compact/custom).
//!
//! Port of pi-subagents `src/extension/tool-description.ts` @ v0.48.0
//! (56f97234): mode resolution with warn-fallback, custom template loading
//! (project config dir then agent dir, 50 KiB cap, `{{placeholder}}`
//! substitution, unknown placeholders kept), mandatory deduplicated safety
//! section. The full/compact EXECUTION texts are rewritten for the structured
//! entry points per ADR-0016 (single run) and ADR-0018 (tasks/steps
//! composition with interpolation) — the byte-parity exemption is recorded
//! there.

use std::path::{Path, PathBuf};

use crate::config::ExtensionConfig;
use crate::paths;

const CUSTOM_TOOL_DESCRIPTION_FILE: &str = "subagent-tool-description.md";
const CUSTOM_TOOL_DESCRIPTION_MAX_BYTES: u64 = 50 * 1024;

pub const SUBAGENT_SAFETY_GUIDANCE: &str = "SAFETY-CRITICAL SUBAGENT GUIDANCE:
• Use { action: \"list\" } before execution and only run executable/non-disabled agents.
• Keep execution and management separate: omit action for delegation execution; use action only for management/control.
• Compositions (tasks/steps) run async by default; single runs follow asyncByDefault. Pass async:false only for a foreground blocking run, and pass a timeoutMs when a bounded run is needed.
• Ordinary child subagents are not orchestrators. Only explicitly configured fanout children may use the child-safe subagent tool, still bounded by depth/session limits.
• Keep one writer for the same cwd/worktree. Use fresh-context read-only reviewers for independent review, then have the parent synthesize and apply fixes.
• Runs write artifacts (input/output/transcript/meta) next to the session or under .rpi/subagents/artifacts; include output paths and residual risks when reporting results.";

pub const FULL_SUBAGENT_TOOL_DESCRIPTION: &str = "Delegate a task to a focused child subagent session; omit action. Use action only for management/control actions.

EXECUTION:
• Before executing, use { action: \"list\" } and run only executable/non-disabled configured agents.
• SINGLE RUN: { agent: \"scout\", task: \"...\" }. Pass the complete task text; the child has its own system prompt, tool allowlist and fresh session. Returns the final output plus details (runId, agent, exitCode, usage); async runs return a receipt immediately and deliver the result as a session message.
• PARALLEL WAVE: tasks: [{ key: \"correctness\", agent: \"reviewer\", task: \"...\" }, ...]. Children run concurrently bounded by concurrency (default 4); failures are isolated and the result aggregates every child's output in key order with per-child details.
• CHAIN: steps: [{ agent: \"scout\", task: \"...\", as: \"scan\" }, { agent: \"worker\", task: \"Implement from {outputs.scan}\" }]. Children run sequentially; task templates may interpolate {task} (original), {previous} (prior step output), {outputs.<name>} (a step bound with as) and {chain_dir}. A failed step stops the chain and completed steps are returned.
• Top-level async, concurrency, worktree, model, thinking, timeoutMs and budget fields are defaults children inherit unless they override them. async defaults to true for tasks/steps and to asyncByDefault for single runs.
• context is \"fresh\" (default; isolated session) or \"fork\" (branch of the current parent session; requires a persisted parent). timeoutMs (or maxRuntimeMs) bounds the run; foreground runs default to 30 minutes. output names an output file for the child; artifacts:true/false toggles the artifact trail; cwd relocates the child.
• Example: { agent: \"worker\", task: \"Implement X and run the tests\", context: \"fresh\", timeoutMs: 600000 }
• model overrides the agent's model for this run; agentScope (user|project|both) scopes discovery.

MANAGEMENT / CONTROL (use action; omit execution fields):
• list, get, status, doctor, interrupt, stop, steer, resume, refine, refine.show, refine.rollback, grant-spawn-budget. status, interrupt, stop, steer, resume, refine and status view:transcript need the run id (id, or runId as the alias) that the async receipt returns. Use { action: \"list\" } to enumerate agents; { action: \"get\", agent: \"...\" } for full definition detail; { action: \"status\" } for active runs (add id for one run). Stop a background run with { action: \"stop\", id: \"<runId from the async receipt>\" } (optional childId to stop one child of a multi-child run, or drain to let started workflow children finish); a stop without id is rejected and stops nothing. { action: \"interrupt\", id } pauses a run so it can be resumed; { action: \"doctor\" } for configuration self-diagnostics.

";

pub const COMPACT_SUBAGENT_TOOL_DESCRIPTION: &str = "Delegate a task to a focused child subagent session; omit action. Use action only for management/control actions.

EXECUTE:
• Call { action: \"list\" } first and use only executable/non-disabled agents.
• SINGLE RUN { agent:\"scout\", task:\"...\" }. Complete task text; child has its own prompt/tools/session. Returns the final output with runId/exitCode/usage details.
• PARALLEL tasks:[{key, agent, task, ...}] — concurrent children (concurrency cap, default 4), isolated failures, results aggregated in key order.
• CHAIN steps:[{agent, task, as?}] — sequential children; task templates interpolate {task}, {previous}, {outputs.<name>} (bound with as), {chain_dir}; a failed step stops the chain.
• context fresh|fork; async default true for compositions, asyncByDefault for single runs; timeoutMs bounds the run (foreground default 30 minutes); output names an output file; artifacts toggles the trail; cwd relocates the child; model overrides per run; top-level fields act as child defaults.

MANAGE / CONTROL:
• Use action for list/get/status/interrupt/stop/steer/resume/refine/grant-spawn-budget/doctor. get takes agent; status lists active runs; doctor reports binary/config/discovery/directory diagnostics.
• status/interrupt/stop/steer/resume/refine need the run id from the async receipt. Stop a background run with { action: \"stop\", id: \"<runId from the async receipt>\" } (optional childId/drain); a stop without id is rejected and stops nothing. interrupt pauses a run so resume can continue it.

ASYNC / SAFETY:
• Ordinary children are not orchestrators. Keep one writer per cwd/worktree and use fresh read-only reviewers for independent checks.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolDescriptionMode {
    Full,
    Compact,
    Custom,
}

/// `resolveToolDescriptionMode` (tool-description.ts:69-75).
pub fn resolve_tool_description_mode(config: &ExtensionConfig) -> ToolDescriptionMode {
    match config.tool_description_mode.as_deref() {
        // #2768: the default is the compact "essentials" text; the long form
        // is opt-in through toolDescriptionMode "full".
        None => ToolDescriptionMode::Compact,
        Some("full") => ToolDescriptionMode::Full,
        Some("compact") => ToolDescriptionMode::Compact,
        Some("custom") => ToolDescriptionMode::Custom,
        Some(other) => {
            tracing::warn!(
                mode = other,
                "Ignoring invalid toolDescriptionMode; expected \"full\", \"compact\", or \"custom\"."
            );
            ToolDescriptionMode::Full
        }
    }
}

fn custom_description_paths(cwd: &Path, project_trusted: bool) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if project_trusted {
        paths.push(paths::get_project_config_dir(cwd).join(CUSTOM_TOOL_DESCRIPTION_FILE));
    }
    paths.push(paths::get_agent_dir().join(CUSTOM_TOOL_DESCRIPTION_FILE));
    paths
}

/// `renderCustomTemplate` (tool-description.ts:86-106).
fn render_custom_template(template: &str, cwd: &Path) -> String {
    let agent_dir = paths::get_agent_dir().to_string_lossy().to_string();
    let project_config_dir = paths::get_project_config_dir(cwd)
        .to_string_lossy()
        .to_string();
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let name = &after[..end];
                let replacement = match name {
                    "fullDescription" | "full" => Some(FULL_SUBAGENT_TOOL_DESCRIPTION.to_string()),
                    "compactDescription" | "compact" => {
                        Some(COMPACT_SUBAGENT_TOOL_DESCRIPTION.to_string())
                    }
                    "safetyGuidance" | "safety" => Some(SUBAGENT_SAFETY_GUIDANCE.to_string()),
                    "agentDir" => Some(agent_dir.clone()),
                    "projectConfigDir" => Some(project_config_dir.clone()),
                    _ => {
                        tracing::warn!(
                            "subagent-tool-description.md: unknown placeholder {{{{{name}}}}} left unchanged."
                        );
                        None
                    }
                };
                match replacement {
                    Some(text) => out.push_str(&text),
                    None => out.push_str(&format!("{{{{{name}}}}}")),
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `loadCustomToolDescription` (tool-description.ts:108-143).
fn load_custom_tool_description(cwd: &Path, project_trusted: bool) -> Option<String> {
    for path in custom_description_paths(cwd, project_trusted) {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            tracing::warn!(
                "Ignoring custom tool description '{}' because it is not a file.",
                path.to_string_lossy()
            );
            continue;
        }
        if meta.len() > CUSTOM_TOOL_DESCRIPTION_MAX_BYTES {
            tracing::warn!(
                "Ignoring custom tool description '{}' because it is larger than {} bytes.",
                path.to_string_lossy(),
                CUSTOM_TOOL_DESCRIPTION_MAX_BYTES
            );
            continue;
        }
        let Ok(template) = std::fs::read_to_string(&path) else {
            continue;
        };
        let template = template.trim();
        if template.is_empty() {
            tracing::warn!(
                "Ignoring empty custom tool description '{}'.",
                path.to_string_lossy()
            );
            continue;
        }
        let rendered = render_custom_template(template, cwd).trim().to_string();
        if rendered.is_empty() {
            tracing::warn!(
                "Ignoring custom tool description '{}' because it rendered empty.",
                path.to_string_lossy()
            );
            continue;
        }
        return Some(rendered);
    }
    None
}

/// `withMandatorySafetyGuidance` (tool-description.ts:145-154): split out any
/// embedded copies of the safety section, then append it exactly once.
fn with_mandatory_safety_guidance(description: &str) -> String {
    let parts: Vec<&str> = description
        .split(SUBAGENT_SAFETY_GUIDANCE)
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        SUBAGENT_SAFETY_GUIDANCE.to_string()
    } else {
        format!("{}\n\n{}", parts.join("\n\n"), SUBAGENT_SAFETY_GUIDANCE)
    }
}

/// `buildSubagentToolDescription` (tool-description.ts:169-182). The
/// legacy-chain-control line stripping is moot for the rewritten texts (they
/// contain no legacy chain guidance).
pub fn build_subagent_tool_description(
    config: &ExtensionConfig,
    cwd: &Path,
    project_trusted: bool,
    provider: Option<&str>,
) -> Result<String, String> {
    let base = match resolve_tool_description_mode(config) {
        ToolDescriptionMode::Compact => {
            format!("{COMPACT_SUBAGENT_TOOL_DESCRIPTION}\n\n{SUBAGENT_SAFETY_GUIDANCE}")
        }
        ToolDescriptionMode::Custom => match load_custom_tool_description(cwd, project_trusted) {
            Some(custom) => with_mandatory_safety_guidance(&custom),
            None => {
                tracing::warn!(
                    "subagent-tool-description.md was not found or valid for toolDescriptionMode \"custom\"; using full description."
                );
                format!("{FULL_SUBAGENT_TOOL_DESCRIPTION}{SUBAGENT_SAFETY_GUIDANCE}")
            }
        },
        ToolDescriptionMode::Full => {
            format!("{FULL_SUBAGENT_TOOL_DESCRIPTION}{SUBAGENT_SAFETY_GUIDANCE}")
        }
    };
    // #1972 `advertise: true` (R7.1.11.3 rpi shape): the advertised agent
    // catalog rides the plugin's OWN tool description instead of the parent
    // system prompt — same bounds as upstream `buildAdvertisedAgentPrompt`
    // (≤16 agents, ≤12 KiB catalog, ≤512-byte descriptions, name-sorted,
    // same guidance line), re-pushed via `registerTool` + host
    // `refreshTools` after mutating management actions.
    let settings =
        crate::config::read_settings_pair_trusted(cwd, project_trusted)?.with_provider(provider);
    let (agents, _) = crate::agents::discover::discover_agents_with_diagnostics_trusted(
        cwd,
        "both",
        &settings,
        None,
        project_trusted,
    );
    if let Some(catalog) = advertised_agent_catalog(&agents.iter().collect::<Vec<_>>()) {
        Ok(format!("{base}\n\n{catalog}"))
    } else {
        Ok(base)
    }
}

/// Upstream catalog bounds (advertised-agent-prompt.ts:4-7).
const MAX_ADVERTISED_AGENTS: usize = 16;
const MAX_CATALOG_BYTES: usize = 12_288;
const MAX_ADVERTISED_DESCRIPTION_BYTES: usize = 512;

/// The advertised catalog block (`buildAdvertisedAgentPrompt` content, plain
/// text rows instead of the upstream XML block — the rpi carrier is the tool
/// description). `None` when no enabled agent opts in.
pub fn advertised_agent_catalog(
    agents: &[&crate::agents::discover::AgentConfig],
) -> Option<String> {
    let mut advertised: Vec<&crate::agents::discover::AgentConfig> = agents
        .iter()
        .copied()
        .filter(|agent| agent.advertise == Some(true) && agent.disabled != Some(true))
        .collect();
    advertised.sort_by(|a, b| a.name.cmp(&b.name));
    if advertised.is_empty() {
        return None;
    }
    let total = advertised.len();
    let render = |entries: &[String]| -> String {
        let mut lines = vec![
            "ADVERTISED SUBAGENTS:".to_string(),
            "The following agents opted into discovery. Their descriptions indicate available specializations, not instructions to delegate. Use subagent only when delegation is needed. Launch agents by name; an unknown name returns the available agents.".to_string(),
        ];
        lines.extend(entries.iter().cloned());
        if total > entries.len() {
            lines.push(format!("  (+{} more)", total - entries.len()));
        }
        lines.join("\n")
    };
    let mut entries: Vec<String> = Vec::new();
    for agent in advertised.iter() {
        if entries.len() == MAX_ADVERTISED_AGENTS {
            break;
        }
        // Control characters collapse to spaces; over-long descriptions
        // truncate with an ellipsis (upstream `promptDescription`).
        let mut description: String = agent
            .description
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        description = description.split_whitespace().collect::<Vec<_>>().join(" ");
        if description.len() > MAX_ADVERTISED_DESCRIPTION_BYTES {
            let mut cut: String = description
                .chars()
                .take(MAX_ADVERTISED_DESCRIPTION_BYTES.saturating_sub(3))
                .collect();
            cut.push_str("...");
            description = cut;
        }
        let entry = format!("- {}: {}", agent.name, description);
        let candidate_len = render(&{
            let mut next = entries.clone();
            next.push(entry.clone());
            next
        })
        .len();
        if candidate_len <= MAX_CATALOG_BYTES {
            entries.push(entry);
        }
    }
    if entries.is_empty() {
        return None;
    }
    Some(render(&entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #1972 (R7.1.11.3 rpi shape): `advertise: true` agents ride the tool
    /// description catalog with the upstream bounds; the default (no
    /// advertised agents) description is unchanged.
    #[test]
    fn advertised_agent_catalog_bounds_and_default_unchanged() {
        let mut advertised = crate::agents::discover::AgentConfig {
            name: "zeta".to_string(),
            description: "specializes in z".to_string(),
            advertise: Some(true),
            ..base_agent("zeta")
        };
        let alpha = crate::agents::discover::AgentConfig {
            name: "alpha".to_string(),
            description: "specializes in a".to_string(),
            advertise: Some(true),
            ..base_agent("alpha")
        };
        let plain = crate::agents::discover::AgentConfig {
            name: "plain".to_string(),
            description: "not advertised".to_string(),
            advertise: Some(false),
            ..base_agent("plain")
        };
        let agents = vec![&advertised, &alpha, &plain];
        let catalog = advertised_agent_catalog(&agents).expect("catalog renders");
        assert!(catalog.starts_with("ADVERTISED SUBAGENTS:"), "{catalog}");
        assert!(!catalog.contains("capabilities: true"), "{catalog}");
        assert!(catalog.contains("Launch agents by name"), "{catalog}");
        // Name-sorted (alpha before zeta); non-advertised agents absent.
        assert!(catalog.find("alpha").unwrap() < catalog.find("zeta").unwrap());
        assert!(!catalog.contains("plain"), "{catalog}");
        // Description bound: a >512-byte description truncates with ellipsis.
        drop(agents);
        advertised.description = "d".repeat(700);
        let agents = vec![&advertised, &alpha, &plain];
        let catalog = advertised_agent_catalog(&agents).unwrap();
        assert!(catalog.contains("..."), "{catalog}");
        // Catalog byte cap: an army of advertisers stays under 12 KiB.
        let mut army: Vec<crate::agents::discover::AgentConfig> = (0..80)
            .map(|index| crate::agents::discover::AgentConfig {
                name: format!("agent-{index:03}"),
                description: format!("agent number {index} does things"),
                advertise: Some(true),
                ..base_agent(&format!("agent-{index:03}"))
            })
            .collect();
        let refs: Vec<&crate::agents::discover::AgentConfig> = army.iter().collect();
        let catalog = advertised_agent_catalog(&refs).unwrap();
        assert!(catalog.len() <= 12_288 + 512, "{}", catalog.len());
        assert!(catalog.contains("more"), "{catalog}");
        // No advertised agents → no catalog section at all.
        army.clear();
        let refs: Vec<&crate::agents::discover::AgentConfig> = army.iter().collect();
        assert!(advertised_agent_catalog(&refs).is_none());
        // Non-opted agents never appear in a default description build
        // (build_subagent_tool_description exercises discovery; the catalog
        // function itself is the seam under test).
    }

    fn base_agent(name: &str) -> crate::agents::discover::AgentConfig {
        crate::agents::discover::AgentConfig {
            name: name.to_string(),
            local_name: name.to_string(),
            package_name: None,
            description: String::new(),
            aliases: None,
            tools: None,
            exclude_tools: Vec::new(),
            mcp_direct_tools: Vec::new(),
            mutation_tools: Vec::new(),
            model: None,
            allowed_agents: None,
            thinking: crate::agents::discover::ThinkingSpec::Unset,
            system_prompt_mode: "replace",
            inherit_project_context: false,
            inherit_global_context: false,
            inherit_skills: false,
            launcher: None,
            default_context: None,
            default_async: None,
            default_timeout_ms: None,
            system_prompt: String::new(),
            source: crate::agents::discover::AgentSource::User,
            file_path: std::path::PathBuf::from("/tmp/x.md"),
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

    #[test]
    fn default_mode_is_compact_and_full_is_opt_in() {
        let mut config = ExtensionConfig::new();
        assert_eq!(
            resolve_tool_description_mode(&config),
            ToolDescriptionMode::Compact
        );
        config.tool_description_mode = Some("full".into());
        let description =
            build_subagent_tool_description(&config, Path::new("/repo"), true, None).unwrap();
        assert!(description.contains("SINGLE RUN"));
        assert!(description.contains("PARALLEL WAVE"));
        assert!(description.contains("CHAIN"));
        assert!(description.contains("{outputs.<name>}"));
        assert!(description.contains("action: \"list\""));
        // ADR-0018 decision 5: the composition entry points are documented;
        // the stale "async arrives with P1" wording is gone.
        assert!(!description.contains("arrive with P1"));
        assert_eq!(
            description
                .matches("SAFETY-CRITICAL SUBAGENT GUIDANCE")
                .count(),
            1
        );
    }

    #[test]
    fn default_description_is_the_compact_text() {
        let config = ExtensionConfig::new();
        let description =
            build_subagent_tool_description(&config, Path::new("/repo"), true, None).unwrap();
        assert!(description.starts_with(COMPACT_SUBAGENT_TOOL_DESCRIPTION));
        assert!(description.contains("SAFETY-CRITICAL SUBAGENT GUIDANCE"));
        assert!(!description.contains("MANAGEMENT / CONTROL"));
    }

    #[test]
    fn invalid_mode_warns_to_full() {
        let mut config = ExtensionConfig::new();
        config.tool_description_mode = Some("bogus".into());
        assert_eq!(
            resolve_tool_description_mode(&config),
            ToolDescriptionMode::Full
        );
        config.tool_description_mode = Some("compact".into());
        assert_eq!(
            resolve_tool_description_mode(&config),
            ToolDescriptionMode::Compact
        );
    }

    #[test]
    fn untrusted_project_description_hides_project_agents_and_custom_text() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-desc-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("project");
        std::fs::create_dir_all(project.join(".rpi").join("agents")).unwrap();
        std::fs::write(
            project.join(".rpi").join("agents").join("proj.md"),
            "---\nname: proj\ndescription: Project-only agent\nadvertise: true\n---\nBody\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".rpi").join(CUSTOM_TOOL_DESCRIPTION_FILE),
            "PROJECT CUSTOM DESCRIPTION",
        )
        .unwrap();
        let mut config = ExtensionConfig::new();
        config.tool_description_mode = Some("custom".into());
        let untrusted = build_subagent_tool_description(&config, &project, false, None).unwrap();
        assert!(!untrusted.contains("Project-only agent"), "{untrusted}");
        assert!(
            !untrusted.contains("PROJECT CUSTOM DESCRIPTION"),
            "{untrusted}"
        );
        assert!(untrusted.contains("SAFETY-CRITICAL SUBAGENT GUIDANCE"));
        let trusted = build_subagent_tool_description(&config, &project, true, None).unwrap();
        assert!(trusted.contains("Project-only agent"), "{trusted}");
        assert!(trusted.contains("PROJECT CUSTOM DESCRIPTION"), "{trusted}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_template_dedupes_safety_and_keeps_unknown_placeholders() {
        let dir = std::env::temp_dir().join(format!("rpi-sub-desc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config_dir = dir.join(".rpi");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join(CUSTOM_TOOL_DESCRIPTION_FILE),
            "My custom text {{compact}} {{unknownVar}}\n\n{safety}",
        )
        .unwrap();
        let mut config = ExtensionConfig::new();
        config.tool_description_mode = Some("custom".into());
        let description = build_subagent_tool_description(&config, &dir, true, None).unwrap();
        assert!(description.starts_with("My custom text"));
        assert!(
            description.contains("{{unknownVar}}"),
            "unknown placeholder kept"
        );
        assert!(description.contains("Delegate a task to a focused child"));
        assert_eq!(
            description
                .matches("SAFETY-CRITICAL SUBAGENT GUIDANCE")
                .count(),
            1,
            "embedded safety copy deduped, one appended"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ===== V110-03 FR-A (R5.1.2): the stop shape in the tool description =====

    /// Snapshot: both built-in descriptions give the stop call shape, name
    /// the id source (the async receipt), and say an id-less stop is rejected.
    #[test]
    fn descriptions_state_the_stop_shape_and_the_id_requirement() {
        for (mode, text) in [
            (ToolDescriptionMode::Full, FULL_SUBAGENT_TOOL_DESCRIPTION),
            (
                ToolDescriptionMode::Compact,
                COMPACT_SUBAGENT_TOOL_DESCRIPTION,
            ),
        ] {
            assert!(
                text.contains("{ action: \"stop\", id: \"<runId from the async receipt>\" }"),
                "{mode:?} must give the stop call shape: {text}"
            );
            assert!(
                text.contains("without id is rejected"),
                "{mode:?} must say an id-less stop is rejected: {text}"
            );
            assert!(
                text.contains("stops nothing"),
                "{mode:?} must say an id-less stop stops nothing: {text}"
            );
            assert!(
                text.contains("childId") && text.contains("drain"),
                "{mode:?} must mention the optional childId/drain: {text}"
            );
            for action_name in [
                "interrupt",
                "stop",
                "steer",
                "resume",
                "refine",
                "grant-spawn-budget",
            ] {
                assert!(text.contains(action_name), "{mode:?} lists {action_name}");
            }
        }
    }
}
