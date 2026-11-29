//! TE11 FR-A/FR-B: `subagent` tool renderers over the host render protocol
//! (`{"kind":"render","what":"toolCall"|"toolResult"}` dispatch,
//! host_call.rs) — ComponentTree v1 output, rpi-own design: information
//! parity with the pi experience, no byte/visual parity (TE11 取代 TE10).
//!
//! Input shapes (the plugin's own data faces, TE09):
//! - toolCall: `context.args` — the tool params (`agent`+`task` / `tasks` /
//!   `steps` / `action`).
//! - toolResult: `result` (`{content[], details, isError?}`) where `details`
//!   is either a terminal payload (`{mode, runId, results[], ...}`) or a
//!   TE09 streaming frame (`{mode, results[], progress[], controlEvents}` —
//!   `isPartial` distinguishes them).
//!
//! Spinner: the foreground ticker pushes one snapshot frame per second
//! (ACTIVITY_TICK_MS), so the frame source is the run's `durationMs` —
//! no protocol change to the TE09 details shape.
//!
//! Theme color names used (present in both bundled themes): `toolTitle`,
//! `accent`, `success`, `error`, `warning`, `muted`, `dim`, `toolOutput`.

use serde_json::{Value, json};

/// Braille spinner frames (same glyphs as the TE08 smart-fetch renderer).
pub const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// One spinner frame per pushed snapshot (1/s — the ticker period).
const SPINNER_FRAME_MS: u64 = 1000;

/// The spinner glyph for a run of `duration_ms` (advances with every pushed
/// frame because the duration grows monotonically).
pub fn spinner_frame(duration_ms: u64) -> &'static str {
    SPINNER_FRAMES[((duration_ms / SPINNER_FRAME_MS) % SPINNER_FRAMES.len() as u64) as usize]
}

/// The aborted marker (`foreground.rs` settles user-aborted runs with this
/// error text — render treats it as the ■ terminal family, not ✗).
const ABORTED_ERROR: &str = "Subagent run aborted by user.";

// ===== FR-A: the invocation title line =======================================

/// `renderSubagentToolCall`: title line for a `subagent` invocation, four
/// shapes — single delegation (`subagent · {agent}` + `[async]` suffix),
/// parallel (`subagent · N tasks`), chain (`subagent · chain · N steps`),
/// management action (`subagent · {action} {target?}`). A muted summary
/// line carries the delegated task text (single) or the item keys
/// (composite) when available.
pub fn render_subagent_tool_call(args: &Value) -> Value {
    let mut children = vec![json!({
        "type": "text",
        "props": {
            "text": call_title(args),
            "fg": "toolTitle",
            "bold": true,
            "truncate": true,
        },
    })];
    if let Some(summary) = call_summary(args) {
        children.push(json!({
            "type": "text",
            "props": { "text": summary, "fg": "muted", "truncate": true },
        }));
    }
    json!({ "type": "column", "props": {}, "children": children })
}

/// The title text of a call (upstream `renderCall` non-workflow branches;
/// exact wording is rpi-own).
pub fn call_title(args: &Value) -> String {
    let array_len = |key: &str| args.get(key).and_then(Value::as_array).map_or(0, Vec::len);
    if let Some(action) = args.get("action").and_then(Value::as_str) {
        let target = ["id", "runId", "target"]
            .iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .filter(|t| !t.is_empty());
        return match target {
            Some(target) => format!("subagent · {action} {target}"),
            None => format!("subagent · {action}"),
        };
    }
    if array_len("tasks") > 0 {
        return format!("subagent · {} tasks", array_len("tasks"));
    }
    if array_len("steps") > 0 || args.get("chainName").is_some() {
        let steps = if array_len("steps") > 0 {
            array_len("steps").to_string()
        } else {
            "?".to_string()
        };
        return format!("subagent · chain · {steps} steps");
    }
    let mut title = match args.get("agent").and_then(Value::as_str) {
        Some(agent) => format!("subagent · {agent}"),
        None => "subagent".to_string(),
    };
    // The explicit `async: true` marker (composite shapes are async by
    // construction and stay unmarked — the shape itself says it).
    if args.get("async").and_then(Value::as_bool) == Some(true) {
        title.push_str(" [async]");
    }
    title
}

/// The muted second line: the delegated task (single) or the item keys
/// (composite). `None` when the call carries nothing worth a summary.
fn call_summary(args: &Value) -> Option<String> {
    if let Some(task) = args.get("task").and_then(Value::as_str) {
        let task = task.trim();
        if !task.is_empty() {
            return Some(bounded(first_line(task), 100));
        }
    }
    let items = ["tasks", "steps"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_array))?;
    let keys: Vec<String> = items
        .iter()
        .filter_map(|item| {
            item.get("key")
                .or_else(|| item.get("agent"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    if keys.is_empty() {
        return None;
    }
    Some(bounded(&keys.join(", "), 100))
}

// ===== FR-B: the run card ====================================================

/// `renderSubagentToolResult`: the run card over the terminal or partial
/// details. Structure: status glyph + status line, stats line, per-child
/// lines (composite shapes), current-activity line (running), artifact
/// path line, and — expanded (Ctrl+O) — the recent-output tail window.
/// `call_args` is the invocation's `context.args` — the agent name source
/// when the details carry no per-run rows (management actions, async
/// receipts, partial frames before the first row lands).
pub fn render_subagent_tool_result(result: &Value, options: &Value, call_args: &Value) -> Value {
    let is_partial = options.get("isPartial").and_then(Value::as_bool) == Some(true);
    let expanded = options.get("expanded").and_then(Value::as_bool) == Some(true);
    let details = result.get("details").unwrap_or(&Value::Null);
    let mode = details
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("single");
    let fallback_agent = call_args
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("subagent");
    let results = details
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let progress = details
        .get("progress")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // A failed preflight carries no result rows but is not a success; the
    // card must not read "all steps done" (round-2 review note).
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);

    let mut lines: Vec<(String, &'static str)> = Vec::new();

    // Async receipt (FR-B "detached" family, found missing in the 2026-08-16
    // live-session check): the dispatch already returned — the run continues
    // in the background and this card never transitions again (completion
    // arrives as a session message). A spinner here would read "still in
    // this call" forever, which is exactly what the live session showed.
    if mode == "async" && !is_partial {
        let run_id = details.get("runId").and_then(Value::as_str).unwrap_or("");
        lines.push((
            format!("■ {fallback_agent} · background · {run_id}"),
            "warning",
        ));
        lines.push((
            "completion arrives as a session message; inspect with subagent({action:\"status\"})"
                .to_string(),
            "muted",
        ));
        if let Some(status_file) = details.get("statusFile").and_then(Value::as_str) {
            lines.push((format!("status: {status_file}"), "dim"));
        }
        return card_tree(lines);
    }

    match mode {
        "parallel" | "chain" => {
            // Composite head: one aggregate line, then per-child lines.
            let label = if mode == "parallel" {
                format!("{} tasks", results.len().max(1))
            } else {
                format!("chain · {} steps", results.len().max(1))
            };
            let (glyph, status, tone) = composite_status(&results, &progress, is_partial, is_error);
            lines.push((format!("{glyph} {label} · {status}"), tone));
            lines.push((composite_stats(&results, &progress), "muted"));
            for (index, child) in results.iter().enumerate() {
                let child_progress = progress.get(index);
                let child = child_view(child, child_progress, is_partial);
                lines.push((
                    format!("  {} {} · {}", child.glyph, child.agent, child.status_text),
                    child.tone,
                ));
                if let Some(stats) = &child.stats {
                    lines.push((format!("    {stats}"), "dim"));
                }
            }
        }
        _ => {
            // Single: everything merged onto the main lines. No rows yet →
            // the fallback view named after the delegated agent, not a bare
            // "subagent". V110-03 FR-B (R5.2.1): only a partial frame is
            // running; a settled row-less result (management action,
            // single-mode error/success via ToolOutcome::text/error, whose
            // details are always `{mode, results: []}`) projects its result
            // text — the 2026-11-29 live defect rendered a rejected `stop`
            // as `⠋ subagent · running` with the error nowhere in sight.
            let result_text = result_text(result);
            let child = results
                .first()
                .map(|entry| child_view(entry, progress.first(), is_partial))
                .unwrap_or_else(|| {
                    if is_partial {
                        ChildView::running(fallback_agent, 0)
                    } else if is_error {
                        ChildView::terminal_error(fallback_agent, &result_text)
                    } else {
                        ChildView::terminal_done(fallback_agent, &result_text)
                    }
                });
            lines.push((
                format!("{} {} · {}", child.glyph, child.agent, child.status_text),
                child.tone,
            ));
            if let Some(stats) = &child.stats {
                lines.push((stats.clone(), "muted"));
            }
            if let Some(activity) = &child.activity {
                lines.push((activity.clone(), "toolOutput"));
            }
        }
    }

    // Artifact path line (terminal frames; partial frames carry none).
    if !is_partial {
        for entry in &results {
            if let Some(path) = artifact_output_path(entry) {
                lines.push((format!("output: {path}"), "dim"));
                break;
            }
        }
    }

    // Expanded: the recent-output tail window (or, V110-03 FR-B R2, the
    // full result text of a row-less settled card).
    if expanded {
        let tail = if results.is_empty() && !is_partial {
            result_text(result).trim_end().to_string()
        } else {
            expanded_tail(result, &results, is_partial)
        };
        if !tail.is_empty() {
            lines.push((tail, "toolOutput"));
        }
    }

    card_tree(lines)
}

/// The tool result's text: `content[0].text` (upstream `content` is a
/// one-element text array for every `subagent` outcome).
fn result_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|parts| parts.first())
        .and_then(|part| part.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Wrap `(text, fg)` rows into the card's column tree (every row truncates).
/// Total-body guard (#2015, rpi mapping of the upstream transcript preview
/// bounds): the rendered card is capped at [`MAX_CARD_LINES`] rows and
/// [`MAX_CARD_BODY_CHARS`] payload characters — host-side `truncate` bounds
/// width, this bounds the body itself so a runaway transcript tail cannot
/// explode the tool result. Overflow elides the oldest rows past the head
/// two (aggregate + stats) with a `… +N lines` marker row.
const MAX_CARD_LINES: usize = 100;
const MAX_CARD_BODY_CHARS: usize = 16_384;

fn card_tree(lines: Vec<(String, &'static str)>) -> Value {
    let mut lines = lines;
    if lines.len() > MAX_CARD_LINES {
        // Keep the head rows (aggregate + stats) and the newest tail; the
        // middle elides under one `… +N lines` marker.
        let overflow = lines.len() - (MAX_CARD_LINES - 1);
        let mut head: Vec<(String, &'static str)> = lines.drain(..2).collect();
        let tail_len = MAX_CARD_LINES - 3;
        let tail_start = lines.len().saturating_sub(tail_len);
        let tail: Vec<(String, &'static str)> = lines.split_off(tail_start);
        head.push((format!("… +{overflow} lines"), "dim"));
        head.extend(tail);
        lines = head;
    }
    let mut budget = MAX_CARD_BODY_CHARS;
    let mut bounded_lines = Vec::with_capacity(lines.len());
    for (text, fg) in lines {
        let text = if text.chars().count() > budget {
            let mut cut: String = text.chars().take(budget.max(1).saturating_sub(1)).collect();
            cut.push('…');
            cut
        } else {
            text
        };
        budget = budget.saturating_sub(text.chars().count());
        bounded_lines.push((text, fg));
    }
    json!({
        "type": "column",
        "props": {},
        "children": bounded_lines
            .into_iter()
            .map(|(text, fg)| json!({
                "type": "text",
                "props": { "text": text, "fg": fg, "truncate": true },
            }))
            .collect::<Vec<_>>(),
    })
}

/// One child's projection onto card fields.
struct ChildView {
    glyph: String,
    agent: String,
    status_text: String,
    tone: &'static str,
    stats: Option<String>,
    /// `⎿ {currentTool} {args}` while running.
    activity: Option<String>,
}

impl ChildView {
    fn running(agent: &str, duration_ms: u64) -> Self {
        ChildView {
            glyph: spinner_frame(duration_ms).to_string(),
            agent: agent.to_string(),
            status_text: "running".to_string(),
            tone: "accent",
            stats: None,
            activity: None,
        }
    }

    /// V110-03 FR-B (R5.2.1): a settled row-less result (management action,
    /// single-mode error) projected as a terminal error — `✗ <agent> ·
    /// <first line of the text, 256-byte bound>` in the error tone.
    fn terminal_error(agent: &str, text: &str) -> Self {
        ChildView {
            glyph: "✗".to_string(),
            agent: agent.to_string(),
            status_text: truncate_utf8_bytes(first_line(text.trim()), 256),
            tone: "error",
            stats: None,
            activity: None,
        }
    }

    /// V110-03 FR-B (R5.2.1): a settled row-less success — `✓ <agent> ·
    /// <first line of the text>` in the success tone.
    fn terminal_done(agent: &str, text: &str) -> Self {
        ChildView {
            glyph: "✓".to_string(),
            agent: agent.to_string(),
            status_text: truncate_utf8_bytes(first_line(text.trim()), 256),
            tone: "success",
            stats: None,
            activity: None,
        }
    }
}

fn child_view(entry: &Value, progress: Option<&Value>, is_partial: bool) -> ChildView {
    let agent = entry
        .get("agent")
        .and_then(Value::as_str)
        .unwrap_or("subagent")
        .to_string();
    let duration_ms = progress
        .and_then(|p| p.get("durationMs"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    if is_partial || progress.is_some_and(|p| p.get("status") == Some(&json!("running"))) {
        // Streaming frame: always the running projection (the ticker and
        // per-event pushes drive the spinner + stats).
        let mut view = ChildView::running(&agent, duration_ms);
        view.stats = progress.map(progress_stats);
        view.activity = progress.and_then(current_activity);
        return view;
    }

    // Terminal: exitCode / error / final output decide the family.
    let exit_code = entry.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
    let error = entry.get("error").and_then(Value::as_str);
    let final_output = entry
        .get("finalOutput")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let stats = terminal_stats(entry);
    if let Some(error) = error {
        if error.contains("aborted by user") || error == ABORTED_ERROR {
            return ChildView {
                glyph: "■".to_string(),
                agent,
                status_text: "Aborted by user".to_string(),
                tone: "warning",
                stats,
                activity: None,
            };
        }
        return ChildView {
            glyph: "✗".to_string(),
            agent,
            status_text: format!("Error: {}", truncate_utf8_bytes(first_line(error), 256)),
            tone: "error",
            stats,
            activity: None,
        };
    }
    if exit_code != 0 {
        return ChildView {
            glyph: "✗".to_string(),
            agent,
            status_text: format!("exit {exit_code}"),
            tone: "error",
            stats,
            activity: None,
        };
    }
    let no_output = final_output.trim().is_empty()
        || entry.get("outputState").and_then(Value::as_str) == Some("absent");
    ChildView {
        glyph: "✓".to_string(),
        agent,
        status_text: if no_output {
            "Done (no text output)".to_string()
        } else {
            "Done".to_string()
        },
        tone: if no_output { "warning" } else { "success" },
        stats,
        activity: None,
    }
}

/// Aggregate (glyph, status, tone) for a composite call.
fn composite_status(
    results: &[Value],
    progress: &[Value],
    is_partial: bool,
    is_error: bool,
) -> (&'static str, String, &'static str) {
    if is_partial {
        let max_duration = progress
            .iter()
            .filter_map(|p| p.get("durationMs").and_then(Value::as_u64))
            .max()
            .unwrap_or(0);
        return (spinner_frame(max_duration), "running".to_string(), "accent");
    }
    if results.is_empty() && is_error {
        return ("✗", "not started".to_string(), "error");
    }
    let any_aborted = results.iter().any(|entry| {
        entry
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains("aborted by user"))
    });
    if any_aborted {
        return ("■", "aborted".to_string(), "warning");
    }
    let failed = results
        .iter()
        .filter(|entry| entry.get("exitCode").and_then(Value::as_i64) != Some(0))
        .count();
    if failed == 0 {
        ("✓", "all steps done".to_string(), "success")
    } else {
        (
            "✗",
            format!("{failed}/{} failed", results.len().max(1)),
            "error",
        )
    }
}

/// Totals across children: tools · tokens · in/out. The tools segment only
/// appears while streaming frames carry it (terminal composite details have
/// no toolCount aggregate).
fn composite_stats(results: &[Value], progress: &[Value]) -> String {
    let tools: u64 = progress
        .iter()
        .filter_map(|p| p.get("toolCount").and_then(Value::as_u64))
        .sum();
    let (input, output) = usage_totals(results, progress);
    if input + output == 0 && tools == 0 {
        return String::new();
    }
    if tools > 0 {
        format!(
            "{} tools · {} token · in:{} out:{}",
            tools,
            input + output,
            input,
            output
        )
    } else {
        format!("{} token · in:{} out:{}", input + output, input, output)
    }
}

/// Stats line from a streaming progress snapshot.
fn progress_stats(progress: &Value) -> String {
    let tools = progress
        .get("toolCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tokens = progress.get("tokens").and_then(Value::as_u64).unwrap_or(0);
    let input = progress
        .get("inputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = progress
        .get("outputTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let duration = progress
        .get("durationMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    format!(
        "{} tools · {} token · {} · in:{} out:{}",
        tools,
        tokens,
        format_duration(duration),
        input,
        output
    )
}

/// Stats line from a terminal child entry (usage lives on the entry).
fn terminal_stats(entry: &Value) -> Option<String> {
    let usage = entry.get("usage")?;
    let input = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
    let turns = usage.get("turns").and_then(Value::as_u64).unwrap_or(0);
    Some(format!(
        "{} turns · {} token · in:{} out:{}",
        turns,
        input + output,
        input,
        output
    ))
}

/// `⎿ {currentTool} {args}` from a progress snapshot (running only).
fn current_activity(progress: &Value) -> Option<String> {
    let tool = progress.get("currentTool").and_then(Value::as_str)?;
    let mut line = format!("⎿ {tool}");
    if let Some(args) = progress.get("currentToolArgs").and_then(Value::as_str) {
        let args = args.trim();
        if !args.is_empty() {
            line.push(' ');
            line.push_str(&args.chars().take(60).collect::<String>());
        }
    }
    Some(line)
}

/// `output:` path source: `artifactPaths.outputPath`, then `savedOutputPath`.
fn artifact_output_path(entry: &Value) -> Option<String> {
    let from_paths = entry
        .get("artifactPaths")
        .and_then(|paths| paths.get("outputPath"))
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    from_paths.or_else(|| {
        entry
            .get("savedOutputPath")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
    })
}

/// The expanded tail: recentOutput while running, the final output at
/// terminal (bounded to a few lines).
/// #2015 (rpi mapping): the running preview keeps the LAST
/// [`EXPANDED_TAIL_LINES`] lines (matching the terminal bound) — a single
/// bounded window instead of the whole in-memory 50-line recentOutput.
fn expanded_tail(result: &Value, results: &[Value], is_partial: bool) -> String {
    const EXPANDED_TAIL_LINES: usize = 8;
    fn tail_lines(text: &str) -> Vec<&str> {
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(EXPANDED_TAIL_LINES);
        lines[start..].to_vec()
    }
    if is_partial {
        let tail = results
            .first()
            .and_then(|entry| entry.get("progress"))
            .and_then(|p| p.get("recentOutput"))
            .or_else(|| results.first().and_then(|_| result.get("recentOutput")))
            .and_then(Value::as_str)
            .unwrap_or_default();
        // S26: one running child keeps its newlines (up to 8 lines); a
        // multi-child card stays single-line.
        let lines = tail_lines(tail.trim_end());
        return if results.len() > 1 {
            lines.join(" · ")
        } else {
            lines.join("\n")
        };
    }
    let output = results
        .first()
        .and_then(|entry| entry.get("finalOutput"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lines = tail_lines(output);
    if results.len() > 1 {
        lines.join(" · ")
    } else {
        lines.join("\n")
    }
}

fn usage_totals(results: &[Value], progress: &[Value]) -> (u64, u64) {
    let mut input = 0;
    let mut output = 0;
    for entry in results {
        if let Some(usage) = entry.get("usage") {
            input += usage.get("input").and_then(Value::as_u64).unwrap_or(0);
            output += usage.get("output").and_then(Value::as_u64).unwrap_or(0);
        }
    }
    for snapshot in progress {
        input += snapshot
            .get("inputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        output += snapshot
            .get("outputTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
    (input, output)
}

/// S06 (#3097): truncate at a UTF-8 character boundary, never above
/// `max_bytes`; an ellipsis is included in the budget.
pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let ellipsis = "…";
    let budget = max_bytes.saturating_sub(ellipsis.len());
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        if index + ch.len_utf8() > budget {
            break;
        }
        end = index + ch.len_utf8();
    }
    format!("{}{ellipsis}", &text[..end])
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

/// `formatDuration`-style one-decimal seconds (TE09 `formatDuration`
/// semantics, applied to milliseconds).
pub fn format_duration(duration_ms: u64) -> String {
    format!("{:.1}s", duration_ms as f64 / 1000.0)
}

// ===== bounded summary (payload bound, not width) =============================

/// First line only, capped to `max_chars` with an ellipsis (the render
/// width truncation happens host-side via `truncate`; this bounds the
/// payload itself).
fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        cut.push('…');
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ===== FR-A =====

    #[test]
    fn utf8_byte_truncation_keeps_character_boundaries() {
        let text = "aé中🙂b";
        let cut = truncate_utf8_bytes(text, 6);
        assert!(cut.len() <= 6, "{cut:?} has {} bytes", cut.len());
        assert!(text.starts_with(cut.trim_end_matches('…')));
        assert_eq!(truncate_utf8_bytes("short", 256), "short");
        assert!(truncate_utf8_bytes(&"x".repeat(300), 256).len() <= 256);
        // Exactly at the limit is untouched.
        let exactly = "x".repeat(256);
        assert_eq!(truncate_utf8_bytes(&exactly, 256), exactly);
        // A multibyte character straddling the byte budget is dropped whole.
        let boundary = format!("{}é", "x".repeat(255));
        let cut = truncate_utf8_bytes(&boundary, 256);
        assert!(cut.len() <= 256, "{cut:?} has {} bytes", cut.len());
        assert!(cut.ends_with('…'));
        assert!(cut.is_char_boundary(cut.len() - '…'.len_utf8()));
    }

    #[test]
    fn error_status_text_uses_the_same_256_byte_bound() {
        let exactly = "e".repeat(256);
        let view = child_view(
            &json!({"agent": "a", "status": "failed", "error": exactly}),
            None,
            false,
        );
        assert_eq!(view.status_text, format!("Error: {exactly}"));
        let over = format!("{}é", "e".repeat(255));
        let view = child_view(
            &json!({"agent": "a", "status": "failed", "error": over}),
            None,
            false,
        );
        let bounded = view.status_text.trim_start_matches("Error: ");
        assert!(bounded.len() <= 256, "{} bytes", bounded.len());
        assert!(bounded.ends_with('…'));
    }

    #[test]
    fn call_title_four_shapes() {
        assert_eq!(
            call_title(&json!({"agent": "researcher", "task": "x"})),
            "subagent · researcher"
        );
        assert_eq!(
            call_title(&json!({"agent": "researcher", "async": true})),
            "subagent · researcher [async]"
        );
        assert_eq!(
            call_title(&json!({"tasks": [{"agent": "a"}, {"agent": "b"}]})),
            "subagent · 2 tasks"
        );
        assert_eq!(
            call_title(&json!({"steps": [{}, {}, {}]})),
            "subagent · chain · 3 steps"
        );
        assert_eq!(
            call_title(&json!({"action": "stop", "id": "run-abc"})),
            "subagent · stop run-abc"
        );
    }

    #[test]
    fn call_summary_carries_task_first_line() {
        let args = json!({"agent": "researcher", "task": "study the parity checklist\nand report"});
        let tree = render_subagent_tool_call(&args);
        let children = tree["children"].as_array().unwrap();
        assert_eq!(children.len(), 2);
        assert_eq!(
            children[1]["props"]["text"].as_str().unwrap(),
            "study the parity checklist"
        );
    }

    #[test]
    fn call_title_line_is_single_bold_truncating_text() {
        let tree = render_subagent_tool_call(&json!({"agent": "scout"}));
        let title = &tree["children"][0];
        assert_eq!(title["type"], "text");
        assert_eq!(title["props"]["bold"], json!(true));
        assert_eq!(title["props"]["truncate"], json!(true));
        assert_eq!(title["props"]["fg"], "toolTitle");
    }

    // ===== TE19 (#2015 rpi mapping): body caps =====

    /// The card body is capped — overflow elides the middle under a
    /// `… +N lines` marker; per-line payloads truncate.
    #[test]
    fn card_tree_caps_total_body() {
        let lines: Vec<(String, &'static str)> = (0..150)
            .map(|index| (format!("line-{index}"), "muted"))
            .collect();
        let tree = card_tree(lines);
        let children = tree["children"].as_array().unwrap();
        assert!(children.len() <= 100, "{}", children.len());
        let texts: Vec<&str> = children
            .iter()
            .map(|child| child["props"]["text"].as_str().unwrap())
            .collect();
        assert!(texts.iter().any(|t| t.contains("lines")), "{texts:?}");
        // Head survives, the newest tail survives, the middle is gone.
        assert_eq!(texts[0], "line-0");
        assert_eq!(texts[2], "\u{2026} +51 lines");
        assert_eq!(texts[3], "line-53");
        assert!(texts.last().unwrap().contains("line-149"));
        // Single overlong lines cap at the payload bound, not the raw length.
        let long: Vec<(String, &'static str)> = vec![("x".repeat(20_000), "muted")];
        let tree = card_tree(long);
        let text = tree["children"][0]["props"]["text"].as_str().unwrap();
        assert!(text.chars().count() < 20_000, "{}", text.chars().count());
        assert!(text.ends_with('\u{2026}'));
    }

    /// The partial (running) expanded tail keeps the last 10 lines instead
    /// of the whole in-memory recentOutput window.
    #[test]
    fn expanded_partial_tail_is_line_bounded() {
        let mut entry = partial_details();
        let mut recent = String::new();
        for index in 0..40 {
            recent.push_str(&format!("out-{index}\n"));
        }
        entry["results"][0]["progress"]["recentOutput"] = json!(recent);
        let result = json!({ "details": entry });
        let tail = expanded_tail(
            &result,
            result["details"]["results"].as_array().unwrap(),
            true,
        );
        assert!(tail.contains("out-39"), "{tail}");
        assert!(!tail.contains("out-5\n"), "{tail}");
        assert!(tail.lines().count() <= 10, "{tail}");
    }

    // ===== FR-B: partial frames =====

    fn partial_details() -> Value {
        json!({
            "mode": "single",
            "results": [{
                "index": 0,
                "agent": "researcher",
                "exitCode": 0,
                "outputState": "absent",
                "usage": {"input": 10, "output": 5, "turns": 1},
                "progress": {
                    "status": "running",
                    "currentTool": "grep",
                    "currentToolArgs": "-rn te11 src",
                    "toolCount": 3,
                    "tokens": 15,
                    "inputTokens": 10,
                    "outputTokens": 5,
                    "durationMs": 12_500,
                }
            }],
            "progress": [{
                "status": "running",
                "currentTool": "grep",
                "currentToolArgs": "-rn te11 src",
                "toolCount": 3,
                "tokens": 15,
                "inputTokens": 10,
                "outputTokens": 5,
                "durationMs": 12_500,
            }],
        })
    }

    fn card_lines(tree: &Value) -> Vec<(String, String)> {
        tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| {
                (
                    node["props"]["text"].as_str().unwrap_or("").to_string(),
                    node["props"]["fg"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn partial_card_shows_spinner_stats_and_activity() {
        let tree = render_subagent_tool_result(
            &json!({"details": partial_details()}),
            &json!({"isPartial": true, "expanded": false}),
            &json!({"agent": "researcher"}),
        );
        let lines = card_lines(&tree);
        assert!(lines[0].0.contains("researcher · running"), "{lines:?}");
        assert!(SPINNER_FRAMES.contains(&lines[0].0.split(' ').next().unwrap()));
        assert_eq!(lines[0].1, "accent");
        assert!(
            lines
                .iter()
                .any(|(text, _)| text.starts_with("3 tools · 15 token · 12.5s")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(text, _)| text.starts_with("⎿ grep")),
            "{lines:?}"
        );
    }

    #[test]
    fn spinner_advances_with_duration() {
        assert_eq!(spinner_frame(0), SPINNER_FRAMES[0]);
        assert_eq!(spinner_frame(1000), SPINNER_FRAMES[1]);
        assert_eq!(spinner_frame(12_500), SPINNER_FRAMES[2]);
    }

    // ===== FR-B: terminal families =====

    #[test]
    fn async_receipt_renders_detached_not_running() {
        // The 2026-08-16 live-session defect: the receipt is the call's
        // FINAL render, so a spinner here reads "still running" forever.
        let receipt = json!({
            "mode": "async",
            "runId": "23ea5c12",
            "status": "running",
            "statusFile": "/tmp/rpi-subagents-uid-1000/async-subagent-runs/23ea5c12/status.json",
        });
        let tree = render_subagent_tool_result(
            &json!({"details": receipt}),
            &json!({}),
            &json!({"agent": "researcher", "async": true}),
        );
        let lines = card_lines(&tree);
        assert!(
            lines[0]
                .0
                .starts_with("■ researcher · background · 23ea5c12"),
            "{lines:?}"
        );
        assert_eq!(lines[0].1, "warning");
        assert!(
            lines
                .iter()
                .any(|(text, _)| text.contains("session message")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(text, _)| text.starts_with("status: ")),
            "{lines:?}"
        );
        // No spinner anywhere: the call itself has returned.
        assert!(
            !lines.iter().any(|(text, _)| text.contains("running")),
            "{lines:?}"
        );
    }

    #[test]
    fn fallback_running_view_uses_the_delegated_agent_name() {
        // Management action / pre-first-frame partial: no result rows, the
        // args' agent names the card.
        let tree = render_subagent_tool_result(
            &json!({"details": {"mode": "single", "results": []}}),
            &json!({"isPartial": true}),
            &json!({"agent": "scout"}),
        );
        let lines = card_lines(&tree);
        assert!(lines[0].0.contains("scout · running"), "{lines:?}");
    }

    #[test]
    fn terminal_success_card() {
        let details = json!({
            "mode": "single",
            "results": [{
                "agent": "researcher",
                "exitCode": 0,
                "finalOutput": "the report",
                "usage": {"input": 100, "output": 50, "turns": 4},
                "artifactPaths": {"outputPath": "/tmp/art/out.md"},
            }],
        });
        let tree =
            render_subagent_tool_result(&json!({"details": details}), &json!({}), &json!({}));
        let lines = card_lines(&tree);
        assert!(lines[0].0.starts_with("✓ researcher · Done"), "{lines:?}");
        assert_eq!(lines[0].1, "success");
        assert!(
            lines
                .iter()
                .any(|(text, _)| text == "output: /tmp/art/out.md")
        );
    }

    #[test]
    fn terminal_no_output_warns() {
        let details = json!({
            "mode": "single",
            "results": [{
                "agent": "worker",
                "exitCode": 0,
                "finalOutput": "",
                "usage": {"input": 1, "output": 0, "turns": 1},
            }],
        });
        let tree =
            render_subagent_tool_result(&json!({"details": details}), &json!({}), &json!({}));
        let lines = card_lines(&tree);
        assert!(lines[0].0.contains("Done (no text output)"), "{lines:?}");
        assert_eq!(lines[0].1, "warning");
    }

    #[test]
    fn terminal_error_and_aborted_families() {
        let error_details = |error: &str| {
            json!({
                "mode": "single",
                "results": [{
                    "agent": "oracle",
                    "exitCode": 1,
                    "error": error,
                    "usage": {"input": 0, "output": 0, "turns": 0},
                }],
            })
        };
        let tree = render_subagent_tool_result(
            &json!({"details": error_details("boom at step 2\ntrace")}),
            &json!({}),
            &json!({}),
        );
        let lines = card_lines(&tree);
        assert!(
            lines[0].0.starts_with("✗ oracle · Error: boom at step 2"),
            "{lines:?}"
        );
        assert_eq!(lines[0].1, "error");

        let tree = render_subagent_tool_result(
            &json!({"details": error_details("Subagent run aborted by user.")}),
            &json!({}),
            &json!({}),
        );
        let lines = card_lines(&tree);
        assert!(
            lines[0].0.starts_with("■ oracle · Aborted by user"),
            "{lines:?}"
        );
        assert_eq!(lines[0].1, "warning");
    }

    // ===== FR-B: composite =====

    #[test]
    fn parallel_card_lists_each_child() {
        let details = json!({
            "mode": "parallel",
            "results": [
                {"agent": "scout", "exitCode": 0, "finalOutput": "ok", "usage": {"input": 10, "output": 5, "turns": 2}},
                {"agent": "mapper", "exitCode": 0, "finalOutput": "map", "usage": {"input": 20, "output": 8, "turns": 3}},
            ],
        });
        let tree =
            render_subagent_tool_result(&json!({"details": details}), &json!({}), &json!({}));
        let lines = card_lines(&tree);
        assert!(
            lines[0].0.starts_with("✓ 2 tasks · all steps done"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(text, _)| text.contains("scout · Done")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(text, _)| text.contains("mapper · Done")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|(text, _)| text.starts_with("43 token")),
            "{lines:?}"
        );
    }

    #[test]
    fn failed_composite_preflight_renders_an_error_card() {
        // A dispatch preflight error carries no rows; the card must not
        // claim success (round-2 review note).
        let details = json!({"mode": "parallel", "results": []});
        let tree = render_subagent_tool_result(
            &json!({"details": details, "isError": true}),
            &json!({}),
            &json!({}),
        );
        let lines = card_lines(&tree);
        assert!(
            lines[0].0.starts_with("✗ 1 tasks · not started"),
            "{lines:?}"
        );
        assert!(
            !lines[0].0.contains("all steps done"),
            "an error card must not claim completion: {lines:?}"
        );
    }

    #[test]
    fn chain_partial_card_marks_running_children() {
        let details = json!({
            "mode": "chain",
            "results": [
                {"agent": "researcher", "exitCode": 0, "finalOutput": "done", "usage": {"input": 5, "output": 2, "turns": 1}},
                {"agent": "writer", "exitCode": 0, "outputState": "absent", "usage": {"input": 0, "output": 0, "turns": 0},
                 "progress": {"status": "running", "durationMs": 3000, "toolCount": 1, "tokens": 0, "inputTokens": 0, "outputTokens": 0}},
            ],
            "progress": [{}, {"status": "running", "durationMs": 3000, "toolCount": 1, "tokens": 0, "inputTokens": 0, "outputTokens": 0}],
        });
        let tree = render_subagent_tool_result(
            &json!({"details": details}),
            &json!({"isPartial": true}),
            &json!({}),
        );
        let lines = card_lines(&tree);
        assert!(lines[0].0.contains("chain · 2 steps"), "{lines:?}");
        // The in-flight child shows a spinner; the finished one shows ✓.
        assert!(
            lines
                .iter()
                .any(|(text, _)| text.contains("writer · running")),
            "{lines:?}"
        );
    }

    #[test]
    fn expanded_terminal_card_carries_output_tail() {
        let details = json!({
            "mode": "single",
            "results": [{
                "agent": "researcher",
                "exitCode": 0,
                "finalOutput": "l1\nl2\nl3",
                "usage": {"input": 1, "output": 1, "turns": 1},
            }],
        });
        let tree = render_subagent_tool_result(
            &json!({"details": details}),
            &json!({"expanded": true}),
            &json!({}),
        );
        let lines = card_lines(&tree);
        assert!(
            lines
                .iter()
                .any(|(text, fg)| text.contains("l3") && fg == "toolOutput"),
            "{lines:?}"
        );
    }

    // ===== V110-03 FR-B (R5.2): management / row-less terminal cards =====

    /// The 2026-11-29 live-session defect: a completed management action
    /// carries no result rows, and the card unconditionally fell back to the
    /// running projection — a rejected `stop` (no `id`) rendered as
    /// `⠋ subagent · running` with the error text nowhere in sight.
    #[test]
    fn row_less_terminal_error_card_is_visible_not_running() {
        let text = "action \"stop\" requires the background run id (use { id }).";
        let result = json!({
            "content": [{ "type": "text", "text": text }],
            "details": { "mode": "single", "results": [] },
            "isError": true,
        });
        let tree = render_subagent_tool_result(&result, &json!({}), &json!({ "action": "stop" }));
        let lines = card_lines(&tree);
        assert_eq!(
            lines[0],
            (format!("✗ subagent · {text}"), "error".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|(text, _)| text.contains("running")),
            "a terminal error must not render a spinner: {lines:?}"
        );
        // Expanded carries the full result text.
        let tree = render_subagent_tool_result(
            &result,
            &json!({ "expanded": true }),
            &json!({ "action": "stop" }),
        );
        let lines = card_lines(&tree);
        assert!(
            lines
                .iter()
                .any(|(line, fg)| line == text && fg == "toolOutput"),
            "{lines:?}"
        );
    }

    #[test]
    fn row_less_terminal_success_card_is_done_with_the_first_line() {
        let result = json!({
            "content": [{
                "type": "text",
                "text": "Background runs:\n- 11fb4870 mode=single state=stopped\n- 72ec93a4 mode=chain state=stopped",
            }],
            "details": { "mode": "management", "results": [] },
        });
        let tree = render_subagent_tool_result(&result, &json!({}), &json!({ "action": "status" }));
        let lines = card_lines(&tree);
        assert_eq!(
            lines[0],
            (
                "✓ subagent · Background runs:".to_string(),
                "success".to_string()
            ),
            "{lines:?}"
        );
        // Expanded shows every result line, not just the head.
        let tree = render_subagent_tool_result(
            &result,
            &json!({ "expanded": true }),
            &json!({ "action": "status" }),
        );
        let lines = card_lines(&tree);
        let expanded = lines
            .iter()
            .filter(|(_, fg)| fg == "toolOutput")
            .map(|(text, _)| text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            expanded.contains("- 11fb4870 mode=single state=stopped")
                && expanded.contains("- 72ec93a4 mode=chain state=stopped"),
            "{lines:?}"
        );
    }

    #[test]
    fn row_less_error_first_line_is_bounded_to_256_bytes() {
        let over = format!("{}é", "e".repeat(255));
        let result = json!({
            "content": [{ "type": "text", "text": format!("{over}\nsecond line") }],
            "details": { "mode": "single", "results": [] },
            "isError": true,
        });
        let tree = render_subagent_tool_result(&result, &json!({}), &json!({ "action": "stop" }));
        let lines = card_lines(&tree);
        let status = lines[0].0.trim_start_matches("✗ subagent · ");
        assert!(status.len() <= 256, "{} bytes: {status}", status.len());
        assert!(status.ends_with('…'), "{status}");
        assert!(!status.contains("second"), "first line only: {status}");
    }

    #[test]
    fn row_less_partial_frame_keeps_the_spinner() {
        // Only a partial frame may show running; the args' agent names it.
        let result = json!({
            "content": [],
            "details": { "mode": "single", "results": [] },
        });
        let tree = render_subagent_tool_result(
            &result,
            &json!({ "isPartial": true }),
            &json!({ "agent": "scout" }),
        );
        let lines = card_lines(&tree);
        assert!(lines[0].0.contains("scout · running"), "{lines:?}");
        assert_eq!(lines[0].1, "accent");
        assert!(SPINNER_FRAMES.contains(&lines[0].0.split(' ').next().unwrap()));
    }

    #[test]
    fn row_less_single_mode_error_card_is_visible() {
        // `mode:"single"` (ToolOutcome::error default details) shares the branch.
        let result = json!({
            "content": [{ "type": "text", "text": "No active background run matches 'nope'." }],
            "details": { "mode": "single", "results": [] },
            "isError": true,
        });
        let tree =
            render_subagent_tool_result(&result, &json!({}), &json!({ "action": "interrupt" }));
        let lines = card_lines(&tree);
        assert_eq!(
            lines[0],
            (
                "✗ subagent · No active background run matches 'nope'.".to_string(),
                "error".to_string()
            ),
            "{lines:?}"
        );
    }

    #[test]
    fn rows_still_win_over_the_row_less_projection() {
        // Composite and single cards with rows are unchanged by FR-B.
        let details = json!({
            "mode": "single",
            "results": [{ "agent": "researcher", "exitCode": 0, "finalOutput": "ok" }],
        });
        let tree =
            render_subagent_tool_result(&json!({"details": details}), &json!({}), &json!({}));
        let lines = card_lines(&tree);
        assert!(lines[0].0.starts_with("✓ researcher · Done"), "{lines:?}");
    }
}
