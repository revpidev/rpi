//! Completion-notification text and message renderers (TE09 FR-D).
//!
//! Port of pi-subagents `src/runs/background/notify.ts` (the wire shape of
//! `sendCompletion` :169-187 — `{customType:"subagent-notify", content,
//! display}`, details travel inside the content text, the renderer
//! re-parses) plus the three message renderers registered by
//! `src/extension/index.ts:481-539`: `subagent-notify` (:495-523),
//! `subagent_steering_notice` and `subagent_control_notice` (the constants
//! are underscore-named upstream, types via steering-notices.ts:4 /
//! control-notices.ts:5).
//!
//! The renderers return ComponentTree `column` nodes (v1 has no inline
//! spans, so each line is one styled text child — the icon/agent/status
//! title keeps upstream's icon and layout, per-line colors approximate the
//! inline ANSI mix).

use serde_json::{Value, json};

use crate::runner::display::{format_duration, shorten_path};

/// `CHILD_OUTPUT_PREVIEW_MAX_BYTES` (notify.ts:177 @ v0.83.0): child output
/// inlined into the parent context is capped; the full report stays on disk
/// (the `Saved output:` line points at it).
const MAX_RESULT_PREVIEW_BYTES: usize = 2_000;
const PREVIEW_TRUNCATION_MARKER: &str = "...[preview truncated]";

fn bounded_result_preview(value: &str) -> String {
    if value.len() <= MAX_RESULT_PREVIEW_BYTES {
        return value.to_string();
    }
    let mut end = MAX_RESULT_PREVIEW_BYTES.saturating_sub(PREVIEW_TRUNCATION_MARKER.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &value[..end], PREVIEW_TRUNCATION_MARKER)
}

/// `SubagentNotifyDetails` (notify.ts:20-30 @ v0.48; v0.66 :23-47) — the
/// parsed projection of one completion. `source` is always async in rpi
/// (no detached foreground face), so the foreground variant of `task_kind`
/// is unreachable but kept for parse parity. `run_id`/`output_path` are
/// the v0.7.2 completion-notice additions (R7.1.7.2, #1629/#1938): upstream
/// carries them as `childRuns[0].runId` and the child's saved-output
/// reference; older messages and third-party notices simply lack them
/// (both parse to `None`).
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentNotifyDetails {
    pub agent: String,
    pub status: &'static str,
    pub source: Option<&'static str>,
    pub task_info: Option<String>,
    pub result_preview: String,
    pub duration_ms: Option<u64>,
    pub run_id: Option<String>,
    pub output_path: Option<String>,
    pub handoff_path: Option<String>,
    /// `keptBranches` (V110-04 R110-S06, #3274; notify.ts:69-70 @ f8248a7d):
    /// branches worktree cleanup kept because their commits are on no other
    /// ref, rendered as the lines that follow the handoff line.
    pub kept_branches: Vec<(String, String)>,
    pub session_label: Option<String>,
    pub session_value: Option<String>,
}

/// `formatSessionLine` (notify.ts:88-91).
fn format_session_line(details: &SubagentNotifyDetails) -> Option<String> {
    match (&details.session_label, &details.session_value) {
        (Some(label), Some(value)) => Some(format!("{label}: {value}")),
        (None, Some(value)) => Some(value.clone()),
        _ => None,
    }
}

/// `formatChildRun` (notify.ts:252-256 @ v0.66) for the single-run
/// projection: `` `${label}=${runId}${status ? ` (${status})` : ""}` `` —
/// prefixed with the upstream `Child runs:` marker (notify.ts:306).
fn format_child_runs_line(details: &SubagentNotifyDetails) -> Option<String> {
    let run_id = details.run_id.as_deref()?;
    if run_id.trim().is_empty() {
        return None;
    }
    let base = format!("{}={}", details.agent, run_id);
    Some(if details.status.is_empty() {
        format!("Child runs: {base}")
    } else {
        format!("Child runs: {base} ({})", details.status)
    })
}

/// `formatSingleCompletion` (notify.ts:93-107 @ v0.48; v0.66 :284-309 — the
/// rpi slice keeps the shared fields): the single-completion content text.
/// `taskKind` is "Background task" (async) or "Detached foreground task"
/// (:95). Line order follows v0.66: header → preview → saved-output →
/// handoff → correlation (`Child runs:`) → session, with the upstream
/// blank-line rule (the correlation block skips its blank line when a
/// handoff line already opened the metadata area, notify.ts:300).
pub fn format_single_completion(details: &SubagentNotifyDetails) -> String {
    let task_kind = if details.source == Some("foreground") {
        "Detached foreground task"
    } else {
        "Background task"
    };
    let mut lines: Vec<String> = vec![format!(
        "{task_kind} {}: **{}**{}",
        details.status,
        details.agent,
        details.task_info.clone().unwrap_or_default()
    )];
    lines.push(String::new());
    let preview = bounded_result_preview(details.result_preview.trim());
    lines.push(if preview.is_empty() {
        "(no output)".to_string()
    } else {
        preview
    });
    if details.output_path.is_some() {
        lines.push(String::new());
    }
    if let Some(output) = &details.output_path {
        lines.push(format!("Saved output: {output}"));
    }
    if details.handoff_path.is_some() {
        lines.push(String::new());
    }
    if let Some(handoff) = &details.handoff_path {
        // `formatParallelHandoffLines` (kept-branch-text.ts:18-20 @ f8248a7d):
        // the kept-branch lines follow the handoff line directly.
        lines.push(format!("Parallel handoff: {handoff}"));
        lines.extend(crate::p1::worktree::format_kept_branch_lines(
            &details.kept_branches,
        ));
    }
    let run_line = format_child_runs_line(details);
    if run_line.is_some() && details.output_path.is_none() && details.handoff_path.is_none() {
        lines.push(String::new());
    }
    if let Some(run_line) = run_line {
        lines.push(run_line);
    }
    if format_session_line(details).is_some() {
        lines.push(String::new());
    }
    if let Some(session) = format_session_line(details) {
        lines.push(session);
    }
    lines.join("\n")
}

/// `parseSubagentNotifyContent` (notify.ts:109-144 @ v0.48; v0.66
/// :311-382): re-derive the details from the content text. Returns None
/// when the first line does not match the completion header. The v0.66
/// additions parse back with the same tolerance: a `Child runs:` line
/// yields `run_id` (first entry, notify.ts:336-353) and a `Saved output:`
/// line yields `output_path`; older messages without them keep both None.
pub fn parse_subagent_notify_content(content: &str) -> Option<SubagentNotifyDetails> {
    let lines: Vec<&str> = content.split('\n').collect();
    let first = lines.first().copied().unwrap_or_default();

    // ^(Background task|Detached foreground task)
    //   (completed|failed|paused|stopped): \*\*(.+?)\*\*(?:\s+(\([^)]*\)))?$
    let foreground = first.strip_prefix("Detached foreground task ");
    let background = first.strip_prefix("Background task ");
    let (source, after_kind) = match (foreground, background) {
        (Some(rest), _) => (Some("foreground"), rest),
        (None, Some(rest)) => (None, rest),
        (None, None) => return None,
    };
    let (status_str, after_status) = after_kind.split_once(": ")?;
    let status: &'static str = match status_str {
        "completed" => "completed",
        "failed" => "failed",
        "paused" => "paused",
        "stopped" => "stopped",
        _ => return None,
    };
    let after_agent = after_status.strip_prefix("**")?;
    let agent_end = after_agent.find("**")?;
    let agent = after_agent[..agent_end].to_string();
    let tail = after_agent[agent_end + 2..].trim();
    let task_info = (!tail.is_empty()).then(|| tail.to_string());

    let body: Vec<&str> = lines.iter().skip(2).copied().collect();

    // Session line: last "Label: value" preceded by a blank line.
    let mut session_index: Option<usize> = None;
    if body.len() >= 2 {
        for i in (1..body.len()).rev() {
            if body[i - 1].trim().is_empty()
                && (body[i].starts_with("Session: ")
                    || body[i].starts_with("Session file: ")
                    || body[i].starts_with("Session share error: "))
            {
                session_index = Some(i);
                break;
            }
        }
    }
    let session_line = session_index.map(|i| body[i]);
    let handoff_index = body
        .iter()
        .position(|line| line.starts_with("Parallel handoff: "));
    let child_runs_index = body
        .iter()
        .position(|line| line.starts_with("Child runs: "));
    let saved_output_index = body
        .iter()
        .position(|line| line.starts_with("Saved output: "));

    // resultPreview: body up to the first metadata block (trailing blank
    // line before it dropped).
    let first_metadata = [
        session_index,
        handoff_index,
        child_runs_index,
        saved_output_index,
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(body.len());
    let result_end = if first_metadata > 0
        && body
            .get(first_metadata - 1)
            .is_some_and(|l| l.trim().is_empty())
    {
        first_metadata - 1
    } else {
        first_metadata
    };
    let result_preview = body[..result_end].join("\n").trim().to_string();
    let result_preview = if result_preview.is_empty() {
        "(no output)".to_string()
    } else {
        result_preview
    };

    let handoff_path = handoff_index.map(|i| {
        body[i]
            .strip_prefix("Parallel handoff: ")
            .unwrap_or_default()
            .trim()
            .to_string()
    });
    // `parseKeptBranchLines` (kept-branch-text.ts:22-30 @ f8248a7d): the
    // kept-branch lines sit right after the handoff line.
    let kept_branches = handoff_index
        .map(|i| crate::p1::worktree::parse_kept_branch_lines(&body[i + 1..]))
        .unwrap_or_default();
    // `Child runs: label=runId (status), …` → the single-run projection
    // takes the first entry's runId (upstream parses every entry,
    // notify.ts:336-353; a single-run notice only ever carries one).
    let run_id = child_runs_index.and_then(|i| {
        let entries = body[i].strip_prefix("Child runs: ")?;
        let first_entry = entries.split(", ").next()?;
        // `${label}=${runId}${status}` — strip the optional trailing status.
        let raw = match first_entry.find(" (") {
            Some(open) => &first_entry[..open],
            None => first_entry,
        };
        let run_id = match raw.split_once('=') {
            Some((_, run_id)) => run_id,
            None => raw,
        };
        let run_id = run_id.trim();
        (!run_id.is_empty()).then(|| run_id.to_string())
    });
    let output_path = saved_output_index.map(|i| {
        body[i]
            .strip_prefix("Saved output: ")
            .unwrap_or_default()
            .trim()
            .to_string()
    });
    let (session_label, session_value) = match session_line {
        Some(line) => match line.find(':') {
            Some(separator) => (
                Some(line[..separator].to_lowercase()),
                Some(line[separator + 1..].trim().to_string()),
            ),
            None => (None, Some(line.to_string())),
        },
        None => (None, None),
    };

    Some(SubagentNotifyDetails {
        agent,
        status,
        source,
        task_info,
        result_preview,
        duration_ms: None,
        run_id,
        output_path,
        handoff_path,
        kept_branches,
        session_label,
        session_value,
    })
}

/// `SubagentNotifyDetails` from a `message.details` payload (the injected
/// form; upstream `buildCompletionDetails` output shape).
fn details_from_message(message: &Value) -> Option<SubagentNotifyDetails> {
    let details = message.get("details")?;
    if !details.is_object() {
        return None;
    }
    Some(SubagentNotifyDetails {
        agent: details
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        status: match details.get("status").and_then(Value::as_str) {
            Some("completed") => "completed",
            Some("paused") => "paused",
            Some("stopped") => "stopped",
            _ => "failed",
        },
        source: None,
        task_info: details
            .get("taskInfo")
            .and_then(Value::as_str)
            .map(str::to_string),
        result_preview: details
            .get("resultPreview")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        duration_ms: details.get("durationMs").and_then(Value::as_u64),
        run_id: details
            .get("runId")
            .and_then(Value::as_str)
            .map(str::to_string),
        output_path: details
            .get("outputPath")
            .and_then(Value::as_str)
            .map(str::to_string),
        handoff_path: details
            .get("handoffPath")
            .and_then(Value::as_str)
            .map(str::to_string),
        // `readKeptBranches` (kept-branch-text.ts:6-9 @ f8248a7d): only
        // entries with a string branch and tip count.
        kept_branches: details
            .get("keptBranches")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        Some((
                            entry.get("branch")?.as_str()?.to_string(),
                            entry.get("tip")?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        session_label: details
            .get("sessionLabel")
            .and_then(Value::as_str)
            .map(str::to_string),
        session_value: details
            .get("sessionValue")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// The `subagent-notify` renderer (extension/index.ts:495-523): icon by
/// status (✓ success / ■ warning / ✗ error), bold agent, dim status and
/// taskInfo/duration parts, `⎿`-indented preview (first line collapsed,
/// all lines expanded), Ctrl+O hint when collapsed, muted session line.
pub fn render_subagent_notify(message: &Value, options: &Value) -> Value {
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // `message.details ?? parse(content)` (extension/index.ts:499-500): a
    // details-carrying message renders with full fields (durationMs), the
    // text-only wire shape re-parses (no duration upstream either).
    let details = match details_from_message(message) {
        Some(details) => Some(details),
        None => parse_subagent_notify_content(content),
    };
    let Some(details) = details else {
        // Upstream falls back to the raw content text (Text(content)).
        return json!({ "type": "text", "props": { "text": content } });
    };
    let expanded = options.get("expanded").and_then(Value::as_bool) == Some(true);

    let icon = match details.status {
        "completed" => "✓",
        "paused" => "■",
        _ => "✗",
    };
    let icon_color = match details.status {
        "completed" => "success",
        "paused" => "warning",
        _ => "error",
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(task_info) = &details.task_info {
        parts.push(task_info.clone());
    }
    if let Some(duration) = details.duration_ms {
        parts.push(format_duration(duration));
    }
    let title = if parts.is_empty() {
        format!("{icon} {} {}", details.agent, details.status)
    } else {
        format!(
            "{icon} {} {} · {}",
            details.agent,
            details.status,
            parts.join(" · ")
        )
    };

    let mut children = vec![json!({
        "type": "text",
        "props": { "text": title, "fg": icon_color, "bold": true },
    })];

    let trimmed_preview = details.result_preview.trim();
    let preview_lines: Vec<&str> = if expanded {
        trimmed_preview
            .split('\n')
            .filter(|line| !line.trim().is_empty())
            .collect()
    } else {
        vec![trimmed_preview.split('\n').next().unwrap_or("")]
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .collect()
    };
    let preview_lines = if preview_lines.is_empty() {
        vec!["(no output)"]
    } else {
        preview_lines
    };
    let mut preview_text = String::new();
    for line in &preview_lines {
        if !preview_text.is_empty() {
            preview_text.push('\n');
        }
        preview_text.push_str(&format!("  ⎿  {line}"));
    }
    children.push(json!({
        "type": "text",
        "props": { "text": preview_text, "dim": true },
    }));

    if !expanded && trimmed_preview.contains('\n') {
        children.push(json!({
            "type": "text",
            "props": { "text": "  Ctrl+O full notification", "dim": true },
        }));
    }
    // v0.66 muted correlation lines (extension/index.ts:690-694 @ 0fc0eebb
    // — `workflow:`/`children:`): rpi surfaces the single run id the same
    // way, unconditionally in BOTH collapse states (it is the actionable
    // `status {id}` handle), plus the saved output path when present.
    if let Some(run_id) = &details.run_id {
        children.push(json!({
            "type": "text",
            "props": { "text": format!("  run: {run_id}"), "fg": "muted" },
        }));
    }
    if let Some(output) = &details.output_path {
        children.push(json!({
            "type": "text",
            "props": { "text": format!("  output: {}", shorten_path(output)), "fg": "muted" },
        }));
    }
    if let (Some(_), Some(value)) = (&details.session_label, &details.session_value) {
        children.push(json!({
            "type": "text",
            "props": {
                "text": format!("  {}: {}", details.session_label.clone().unwrap_or_default(), shorten_path(value)),
                "fg": "muted",
            },
        }));
    }
    json!({ "type": "column", "props": {}, "children": children })
}

/// The steering-notice renderer (extension/index.ts:525-529): a single
/// warning/error line from the notice text (`formatSteeringNotice` upstream;
/// rpi has no injector yet, the renderer honors any injected message).
pub fn render_subagent_steering(message: &Value) -> Value {
    let has_details = message.get("details").is_some_and(|d| !d.is_null());
    let content = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !has_details {
        return Value::Null;
    }
    let state = message
        .get("details")
        .and_then(|d| d.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let color = if state == "recovered" {
        "warning"
    } else {
        "error"
    };
    json!({
        "type": "text",
        "props": { "text": content, "fg": color },
    })
}

/// The control-notice renderer (extension/index.ts:531-539): the control
/// notice text, single line (upstream wraps it in the bordered
/// SubagentControlNoticeComponent — approximated as plain text per the TE09
/// scope note).
pub fn render_subagent_control(message: &Value) -> Value {
    let details = message.get("details");
    let has_event = details
        .and_then(|d| d.get("event"))
        .is_some_and(|e| !e.is_null());
    if !has_event {
        return Value::Null;
    }
    let content = message.get("content").and_then(Value::as_str);
    let text = match content {
        Some(content) => content.to_string(),
        None => {
            let event = details.and_then(|d| d.get("event")).unwrap_or(&Value::Null);
            format!(
                "⚠ Subagent {}: {}",
                event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("event")
                    .replace('_', " "),
                event
                    .get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )
        }
    };
    json!({
        "type": "text",
        "props": { "text": text, "fg": "warning" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details(agent: &str, status: &'static str, preview: &str) -> SubagentNotifyDetails {
        SubagentNotifyDetails {
            agent: agent.to_string(),
            status,
            source: None,
            task_info: None,
            result_preview: preview.to_string(),
            duration_ms: Some(185_000),
            run_id: None,
            output_path: None,
            handoff_path: None,
            kept_branches: Vec::new(),
            session_label: Some("Session file".to_string()),
            session_value: Some("/home/user/sessions/abc.jsonl".to_string()),
        }
    }

    #[test]
    fn single_completion_text_shape() {
        let text = format_single_completion(&details("scout", "completed", "all mapped"));
        assert_eq!(
            text,
            "Background task completed: **scout**\n\nall mapped\n\nSession file: /home/user/sessions/abc.jsonl"
        );
        // Empty preview → (no output); handoff rides before the session line.
        let mut d = details("scout", "failed", "  ");
        d.handoff_path = Some("/tmp/handoff.md".to_string());
        d.session_label = None;
        d.session_value = None;
        assert_eq!(
            format_single_completion(&d),
            "Background task failed: **scout**\n\n(no output)\n\nParallel handoff: /tmp/handoff.md"
        );
    }

    #[test]
    fn long_previews_are_capped_and_point_at_the_saved_report() {
        let long = "x".repeat(20_000);
        let mut d = details("worker", "completed", &long);
        d.output_path = Some("/tmp/report.md".to_string());
        let text = format_single_completion(&d);
        assert!(text.contains(PREVIEW_TRUNCATION_MARKER), "truncated");
        assert!(text.contains("Saved output: /tmp/report.md"), "{text}");
        assert!(text.len() < 2_200, "bounded preview, got {}", text.len());
        let parsed = parse_subagent_notify_content(&text).unwrap();
        assert_eq!(parsed.output_path.as_deref(), Some("/tmp/report.md"));
    }

    #[test]
    fn parse_round_trips_the_content_text() {
        let d = details("scout", "completed", "line one\nline two");
        let text = format_single_completion(&d);
        let parsed = parse_subagent_notify_content(&text).unwrap();
        assert_eq!(parsed.agent, "scout");
        assert_eq!(parsed.status, "completed");
        assert_eq!(parsed.result_preview, "line one\nline two");
        assert_eq!(parsed.session_label.as_deref(), Some("session file"));
        assert_eq!(
            parsed.session_value.as_deref(),
            Some("/home/user/sessions/abc.jsonl")
        );
        // Non-notify content → None.
        assert!(parse_subagent_notify_content("random text").is_none());
    }

    #[test]
    fn renderer_tree_shapes() {
        let d = details("scout", "completed", "line one\nline two");
        let message = json!({
            "customType": "subagent-notify",
            "content": format_single_completion(&d),
        });
        // Parsed wire shape carries no durationMs (upstream parse drops
        // it too); a details-carrying message renders with it.
        let collapsed = render_subagent_notify(&message, &json!({ "expanded": false }));
        let children = collapsed["children"].as_array().unwrap();
        assert_eq!(children[0]["props"]["text"], json!("✓ scout completed"));
        let with_details = render_subagent_notify(
            &json!({
                "content": "x",
                "details": {
                    "agent": "scout",
                    "status": "completed",
                    "resultPreview": "line one\nline two",
                    "durationMs": 185_000,
                }
            }),
            &json!({ "expanded": false }),
        );
        assert_eq!(
            with_details["children"][0]["props"]["text"],
            json!("✓ scout completed · 3m5s")
        );
        assert_eq!(children[0]["props"]["fg"], json!("success"));
        // Collapsed: first preview line + the expand hint.
        assert_eq!(children[1]["props"]["text"], json!("  ⎿  line one"));
        assert_eq!(
            children[2]["props"]["text"],
            json!("  Ctrl+O full notification")
        );
        let expanded = render_subagent_notify(&message, &json!({ "expanded": true }));
        let children = expanded["children"].as_array().unwrap();
        assert_eq!(
            children[1]["props"]["text"],
            json!("  ⎿  line one\n  ⎿  line two")
        );
        assert_eq!(children.len(), 3); // title, preview, session — no hint
    }

    #[test]
    fn renderer_status_icons() {
        for (status, icon, color) in [
            ("completed", "✓", "success"),
            ("paused", "■", "warning"),
            ("failed", "✗", "error"),
        ] {
            let d = details("a", status, "x");
            let message = json!({ "content": format_single_completion(&d) });
            let tree = render_subagent_notify(&message, &json!({ "expanded": true }));
            let text = tree["children"][0]["props"]["text"].as_str().unwrap();
            assert!(text.starts_with(icon), "{status}: {text}");
            assert_eq!(tree["children"][0]["props"]["fg"], json!(color));
        }
    }

    #[test]
    fn steering_and_control_renderers() {
        assert_eq!(
            render_subagent_steering(&json!({ "content": "notice" })),
            Value::Null
        );
        let tree = render_subagent_steering(&json!({
            "content": "steering failed",
            "details": { "state": "failed" },
        }));
        assert_eq!(tree["props"]["fg"], json!("error"));
        let tree = render_subagent_steering(&json!({
            "content": "recovered",
            "details": { "state": "recovered" },
        }));
        assert_eq!(tree["props"]["fg"], json!("warning"));
        assert_eq!(
            render_subagent_control(&json!({ "content": "x" })),
            Value::Null
        );
        let tree = render_subagent_control(&json!({
            "content": "control notice",
            "details": { "event": { "type": "needs_attention", "agent": "scout" } },
        }));
        assert_eq!(tree["props"]["text"], json!("control notice"));
    }

    // ---- TE17 (R7.1.7.2): runId + saved output path in the notice ----

    #[test]
    fn completion_text_carries_run_id_and_saved_output() {
        // The v0.66 single-run slice: saved output and handoff open the
        // metadata area, the `Child runs:` line follows the upstream
        // blank-line rule (no blank after a handoff line, notify.ts:300).
        let mut d = details("scout", "completed", "all mapped");
        d.run_id = Some("run-123".to_string());
        d.output_path = Some("/tmp/artifacts/run-123_scout_output.md".to_string());
        d.handoff_path = Some("/tmp/handoff.md".to_string());
        let text = format_single_completion(&d);
        let expected = [
            "Background task completed: **scout**",
            "",
            "all mapped",
            "",
            "Saved output: /tmp/artifacts/run-123_scout_output.md",
            "",
            "Parallel handoff: /tmp/handoff.md",
            "Child runs: scout=run-123 (completed)",
            "",
            "Session file: /home/user/sessions/abc.jsonl",
        ]
        .join("\n");
        assert_eq!(
            text, expected,
            "line order + blank-line rule match upstream v0.66"
        );
        // Round trip: parse re-derives every new field.
        let parsed = parse_subagent_notify_content(&text).unwrap();
        assert_eq!(parsed.run_id.as_deref(), Some("run-123"));
        assert_eq!(
            parsed.output_path.as_deref(),
            Some("/tmp/artifacts/run-123_scout_output.md")
        );
        assert_eq!(parsed.handoff_path.as_deref(), Some("/tmp/handoff.md"));
        assert_eq!(parsed.result_preview, "all mapped");
    }

    #[test]
    fn completion_text_run_id_without_handoff_gets_blank_line() {
        // Correlation-first notices (no handoff, no saved output) prepend
        // the blank line themselves (upstream: `correlationLines.length &&
        // !details.handoffPath ? "" : undefined`).
        let mut d = details("worker", "failed", "boom");
        d.run_id = Some("run-9".to_string());
        d.session_label = None;
        d.session_value = None;
        let text = format_single_completion(&d);
        assert_eq!(
            text,
            "Background task failed: **worker**\n\nboom\n\nChild runs: worker=run-9 (failed)"
        );
        assert_eq!(
            parse_subagent_notify_content(&text).unwrap().run_id,
            Some("run-9".to_string())
        );
    }

    #[test]
    fn legacy_notice_without_new_keys_still_parses() {
        // A v0.48-shaped notice (the pre-TE17 rpi output): parse yields
        // None for both new fields and never errors.
        let d = details("scout", "completed", "line one");
        let text = format_single_completion(&d);
        assert!(!text.contains("Child runs:"));
        assert!(!text.contains("Saved output:"));
        let parsed = parse_subagent_notify_content(&text).unwrap();
        assert_eq!(parsed.run_id, None);
        assert_eq!(parsed.output_path, None);
        // Third-party text with a Child runs line but no header → None.
        assert!(parse_subagent_notify_content("Child runs: a=b").is_none());
    }

    #[test]
    fn renderer_shows_run_id_in_both_collapse_states() {
        let mut d = details("scout", "completed", "line one\nline two");
        d.run_id = Some("run-123".to_string());
        d.output_path =
            Some("/home/user/.rpi/subagents/artifacts/run-123_scout_output.md".to_string());
        let message = json!({
            "customType": "subagent-notify",
            "content": format_single_completion(&d),
        });
        for expanded in [false, true] {
            let tree = render_subagent_notify(&message, &json!({ "expanded": expanded }));
            let texts: Vec<&str> = tree["children"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| child["props"]["text"].as_str().unwrap_or_default())
                .collect();
            assert!(
                texts.contains(&"  run: run-123"),
                "run id visible when expanded={expanded}: {texts:?}"
            );
            assert!(
                texts.iter().any(|text| text.starts_with("  output: ")),
                "saved output visible when expanded={expanded}: {texts:?}"
            );
        }
        // An injected-details message renders them too (details-carrying
        // wire shape).
        let tree = render_subagent_notify(
            &json!({
                "content": "x",
                "details": {
                    "agent": "scout",
                    "status": "completed",
                    "resultPreview": "p",
                    "runId": "run-77",
                    "outputPath": "/tmp/o.md",
                }
            }),
            &json!({ "expanded": false }),
        );
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|child| child["props"]["text"].as_str().unwrap_or_default())
            .collect();
        assert!(texts.contains(&"  run: run-77"));
    }

    #[test]
    fn multi_entry_child_runs_line_parses_first_run() {
        // Upstream notices from real workflows may carry several entries;
        // the single-run projection takes the first runId.
        let text = "Background task completed: **workflow**\n\nok\n\nChild runs: a=run-1 (completed), b=run-2 (failed)\n\nSession file: /s.jsonl";
        let parsed = parse_subagent_notify_content(text).unwrap();
        assert_eq!(parsed.run_id.as_deref(), Some("run-1"));
        assert_eq!(parsed.result_preview, "ok");
        assert_eq!(parsed.session_value.as_deref(), Some("/s.jsonl"));
    }
}
