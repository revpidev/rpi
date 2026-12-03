//! TE11 FR-C: the fleet status widget — the persistent "who is running"
//! strip below the editor (`ui.setWidget`, Component form, rpi-own design;
//! upstream `tui/fleet-status.ts` is the information reference only).
//!
//! Architecture (task doc FR-C, 2026-08-16 revision):
//! - **Process-wide singleton refresh task** on the plugin runtime: spawned
//!   at the async-run 0→1 boundary (`dispatch_async` →
//!   [`ensure_refresh_loop`]); ticks every 500 ms, snapshots `ASYNC_RUNS`,
//!   compares the dirty-key, and re-pushes the widget only on change.
//!   Empty snapshot (no active run, no in-window terminal run) removes the
//!   widget and the task exits — the next 0→1 boundary respawns it.
//! - **Lingering terminal runs**: recently finished runs stay visible for
//!   the linger window (≤ `MAX_TERMINAL_ROWS`) — the window is tracked
//!   as "when this loop first saw the run terminal", not parsed from the
//!   status document's ISO timestamps.
//! - **Flicker safety** is the host's differential renderer; the dirty-key
//!   is a quiet-period cost optimization (during activity the duration
//!   fields change every tick and the key intentionally never matches).
//! - Rows are single-column concatenations with `truncate` (TE11 FR-E.2) —
//!   no width awareness, no resize subscription (TE11 Out). The bash command
//!   lines under an expanded row are the exception: they wrap to the render
//!   width like upstream (R110-S13, TE-D56 closed by V110-11).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::runner::background::{
    ASYNC_RUNS, AsyncRunHandle, STATE_PAUSED, STATE_QUEUED, STATE_RUNNING,
};
use crate::{AsyncHostCalls, PluginRuntime, config, host_call_static};

/// The widget key (upstream `FLEET_STATUS_WIDGET_KEY`; the host namespaces
/// it per-extension — TE11 FR-E.1).
pub const FLEET_WIDGET_KEY: &str = "subagent-fleet-status";

/// Refresh cadence (upstream `REFRESH_MS`).
const REFRESH_MS: u64 = 500;
/// How long a terminal run stays on the strip after this loop first sees
/// it terminal (task doc: ≤3 runs, 60 s). Resolution order: the atomic
/// test seam, then env (`RPI_SUBAGENT_FLEET_LINGER_MS`), then the default —
/// the atomics exist because env updates race the loop's worker thread.
static LINGER_MS_TEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

fn terminal_linger_ms() -> u64 {
    const DEFAULT: u64 = 60_000;
    let forced = LINGER_MS_TEST.load(Ordering::SeqCst);
    if forced != u64::MAX {
        return forced;
    }
    std::env::var("RPI_SUBAGENT_FLEET_LINGER_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT)
}

/// Test seam: force the linger window (`0` = expire terminal rows
/// immediately; `u64::MAX` restores env/default resolution).
#[doc(hidden)]
pub fn set_linger_for_test(ms: u64) {
    LINGER_MS_TEST.store(ms, Ordering::SeqCst);
}

const MAX_TERMINAL_ROWS: usize = 4;
/// Expanded tree row cap (upstream `MAX_AGENT_ROWS`).
const MAX_TREE_ROWS: usize = 6;

/// Singleton guard: true while a refresh task is alive (the loop clears it
/// on exit so the next 0→1 boundary can respawn).
static FLEET_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

/// S24: the session the singleton loop renders for. `session_start` rebinds
/// it after take/leave so the strip follows the active session without
/// waiting for a new run to respawn the loop.
static CURRENT_SESSION: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn bind_session(session_id: Option<String>) {
    *CURRENT_SESSION.lock().unwrap_or_else(|e| e.into_inner()) =
        session_id.filter(|id| !id.is_empty());
}

fn current_session() -> Option<String> {
    CURRENT_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// One run's strip row.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FleetRow {
    pub run_id: String,
    /// single/parallel/chain (the status document's `mode`).
    pub mode: String,
    /// Child count behind this run (steps length, floor 1) — the collapsed
    /// summary counts AGENTS across runs, not runs (2026-08-16 live-session
    /// fix: a tasks[] run with two researchers reads "2 agents").
    pub agents: usize,
    /// Display label: the single agent, or `N × agents` for composites.
    pub agent_label: String,
    pub state: String,
    pub duration_ms: u64,
    /// The live child activity (`⎿ grep …`) while running, if any.
    pub current_tool: Option<String>,
    /// Long-running guard activity (`needs_attention`/`active_long_running`).
    pub activity_state: Option<String>,
    /// S36: latest `contact_supervisor(progress_update)` text and age.
    pub progress: Option<String>,
    pub progress_age_ms: Option<u64>,
    /// V110-04 R110-S13 (#3308): the whole multi-line `bash` command of the
    /// row's current/last tool call (one entry per line) and whether the
    /// saved copy was cut at the cap — expanded view only.
    pub command_lines: Option<Vec<String>>,
    pub command_truncated: bool,
    /// V110-04 R110-S11 (#3316/#3333): nested runs a background child of
    /// this run launched on its own (`{runId, agent, state, label?}`), filed
    /// under the root run — expanded view only.
    pub nested_children: Option<Vec<Value>>,
}

/// Nested-child rows one expanded run shows (upstream `nestedFleetRows(…, 3..4)`
/// caps the indented rows; rpi keeps a few more under a 6-row tree).
const MAX_NESTED_ROWS: usize = 4;

/// Everything one push renders from.
#[derive(Clone, Debug, Default)]
pub struct FleetSnapshot {
    pub active: Vec<FleetRow>,
    /// Recently-terminal rows still inside the linger window.
    pub lingering: Vec<FleetRow>,
    /// Configured `maxActiveAsyncRunsPerSession` (`None` = unlimited).
    pub limit: Option<u64>,
    /// S16: terminal rows observed inside the linger window (including the
    /// newest rows kept in `lingering`).
    pub earlier_done: usize,
}

impl FleetSnapshot {
    pub fn is_empty(&self) -> bool {
        self.active.is_empty() && self.lingering.is_empty()
    }

    /// Aggregate row count for the summary line.
    pub fn run_count(&self) -> usize {
        self.active.len() + self.lingering.len()
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Capture the current fleet state from `ASYNC_RUNS`. `linger` is the
/// loop-owned map of run id → (when this loop first saw it terminal, the
/// run's duration frozen at that moment); it is updated in place
/// (transitions recorded, expired ids dropped) so the window is measured
/// from observation, not from ISO timestamp parsing. Freezing the terminal
/// duration keeps the quiet period quiet: the row text — and with it the
/// dirty-key — stops changing once every run has settled.
pub fn capture_fleet(
    now_ms: u64,
    linger: &mut HashMap<String, (u64, u64)>,
    current_session: Option<&str>,
) -> FleetSnapshot {
    let linger_ms = terminal_linger_ms();
    let runs: Vec<Arc<AsyncRunHandle>> = {
        let registry = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        registry.values().cloned().collect()
    };
    let mut active: Vec<(u64, String, FleetRow)> = Vec::new();
    let mut terminal: Vec<(u64, FleetRow)> = Vec::new();
    let mut seen_ids: Vec<String> = Vec::new();
    for handle in runs {
        let status = handle
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        // V19-03 S24: the fleet strip is session-scoped; a forked/reopened
        // session must not see another session's runs.
        if !crate::runner::background::status_owned_by(&status, current_session) {
            continue;
        }
        let state = status
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let mut row = fleet_row(&handle.run_id, &status, handle.started_ms, now_ms);
        // R110-S11: nested children a background child launched ride the
        // root row (`nestedChildren`, upstream `NestedRunSummary`).
        let nested = crate::runner::background::nested_children_for(&handle.run_id);
        if !nested.is_empty() {
            row.agents += nested
                .iter()
                .filter(|child| {
                    matches!(
                        child["state"].as_str(),
                        Some(STATE_RUNNING) | Some(STATE_QUEUED)
                    )
                })
                .count();
            row.nested_children = Some(nested);
        }
        seen_ids.push(handle.run_id.clone());
        match state.as_str() {
            STATE_QUEUED | STATE_RUNNING => {
                // #1923/#1924: active rows keep start-time order (the run id
                // is the deterministic tie-breaker for same-millisecond
                // starts) — fleet-status.ts:480
                // `.sort((l, r) => l.startedAt - r.startedAt ||
                // l.key.localeCompare(r.key))`.
                active.push((handle.started_ms, handle.run_id.clone(), row));
            }
            _ => {
                let entry = linger
                    .entry(handle.run_id.clone())
                    .or_insert((now_ms, row.duration_ms));
                if now_ms.saturating_sub(entry.0) <= linger_ms {
                    row.duration_ms = entry.1;
                    terminal.push((entry.0, row));
                }
            }
        }
    }
    // Drop linger entries only for runs that left the registry (pruned).
    // Expiry is a visibility condition above, NOT a map-removal: removing
    // expired entries here would let the next tick re-insert them as
    // "first sight" and oscillate visible/invisible forever (with multiple
    // runs interleaving phases, the empty snapshot — and the widget
    // removal — would never be reached).
    linger.retain(|run_id, _| seen_ids.contains(run_id));
    // Newest terminal runs first, capped.
    terminal.sort_by_key(|&(seen, _)| std::cmp::Reverse(seen));
    let earlier_done = terminal.len();
    let lingering: Vec<FleetRow> = terminal
        .into_iter()
        .take(MAX_TERMINAL_ROWS)
        .map(|(_, row)| row)
        .collect();
    active.sort_by(|(left_started, left_id, _), (right_started, right_id, _)| {
        left_started
            .cmp(right_started)
            .then_with(|| left_id.cmp(right_id))
    });
    FleetSnapshot {
        active: active.into_iter().map(|(_, _, row)| row).collect(),
        lingering,
        limit: config::load_config().max_active_async_runs_per_session(),
        earlier_done,
    }
}

/// Project one run's status document onto a strip row.
fn fleet_row(run_id: &str, status: &Value, started_ms: u64, now_ms: u64) -> FleetRow {
    let mode = status
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("single")
        .to_string();
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let steps = status
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let agents: Vec<String> = steps
        .iter()
        .filter_map(|step| step.get("agent").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let agents_count = steps.len().max(1);
    // V110-04 R110-S14/S17 (`displayLabel`, fleet-status.ts:498 @ f8248a7d):
    // a labeled single-child run reads `label (agent)`.
    let agent_label = match agents.as_slice() {
        [] => "subagent".to_string(),
        [agent] => steps
            .first()
            .and_then(|step| step.get("label"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(|label| format!("{label} ({agent})"))
            .unwrap_or_else(|| agent.clone()),
        many => format!("{} agents", many.len()),
    };
    // The live child activity: the first running step's currentTool.
    let current_tool = steps.iter().find_map(|step| {
        let step_state = step.get("status").and_then(Value::as_str)?;
        if step_state != "running" && step_state != STATE_RUNNING {
            return None;
        }
        step.get("currentTool")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let activity_state = status
        .get("activityState")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            steps.iter().find_map(|step| {
                step.get("activityState")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });
    let progress = steps
        .iter()
        .enumerate()
        .filter_map(|(index, step)| {
            let agent = step.get("agent").and_then(Value::as_str)?;
            let channel = crate::p1::supervisor::channel_dir(run_id, agent, index);
            crate::p1::supervisor::latest_progress(&channel)
        })
        .max_by_key(|progress| progress.received_at_monotonic);
    let (progress, progress_age_ms) = match progress {
        Some(progress) => (
            Some(progress.text),
            Some(
                crate::p1::supervisor::monotonic_millis()
                    .saturating_sub(progress.received_at_monotonic),
            ),
        ),
        None => (None, None),
    };
    // R110-S13: the running child's — else the last finished step's — bash
    // command, kept on the step after completion.
    let command_step = steps
        .iter()
        .find(|step| {
            step["status"].as_str() == Some(STATE_RUNNING)
                && step.get("currentToolCommand").is_some()
        })
        .or_else(|| {
            steps
                .iter()
                .rev()
                .find(|step| step.get("currentToolCommand").is_some())
        });
    let command_lines = command_step
        .and_then(|step| step.get("currentToolCommand"))
        .and_then(Value::as_array)
        .map(|lines| {
            lines
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .filter(|lines: &Vec<String>| !lines.is_empty());
    let command_truncated = command_step
        .and_then(|step| step.get("currentToolCommandTruncated"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    FleetRow {
        run_id: run_id.to_string(),
        mode,
        agents: agents_count,
        agent_label,
        state,
        duration_ms: now_ms.saturating_sub(started_ms),
        current_tool,
        activity_state,
        progress,
        progress_age_ms,
        command_lines,
        command_truncated,
        nested_children: None,
    }
}

/// The dirty-key: every displayed field serialized (durations included —
/// during activity the key never matches, by design; the quiet period is
/// where it saves the re-push).
pub fn dirty_key(snapshot: &FleetSnapshot) -> String {
    serde_json::to_string(&(
        &snapshot.active,
        &snapshot.lingering,
        snapshot.limit,
        snapshot.earlier_done,
    ))
    .unwrap_or_default()
}

/// `Async runs {used}/{limit}` (unlimited renders as `∞`).
fn capacity_text(snapshot: &FleetSnapshot) -> String {
    let used = snapshot.active.len();
    match snapshot.limit {
        Some(limit) => format!("Async runs {used}/{limit}"),
        None => format!("Async runs {used}/∞"),
    }
}

/// State glyph + tone for a row.
fn row_glyph(state: &str, duration_ms: u64) -> (String, &'static str) {
    match state {
        STATE_QUEUED => ("·".to_string(), "muted"),
        STATE_RUNNING => (
            crate::render::spinner_frame(duration_ms).to_string(),
            "accent",
        ),
        STATE_PAUSED => ("■".to_string(), "warning"),
        "complete" => ("✓".to_string(), "success"),
        "failed" | "rejected" => ("✗".to_string(), "error"),
        // stopped + user-aborted family (the abort path settles as stopped).
        _ => ("■".to_string(), "warning"),
    }
}

/// The widget ComponentTree. Collapsed: one summary line. Expanded: up to
/// `MAX_TREE_ROWS` per-run lines (active first, then lingering) plus the
/// capacity footer. Rows truncate (single-column concatenation, stats at
/// line end — no width awareness by design); the bash command lines under a
/// row wrap to the render width instead (upstream `renderExpandedTool`,
/// fleet-transcript.ts:46-56: `wrapTextWithAnsi(width - 4)` per command line).
pub fn fleet_tree(snapshot: &FleetSnapshot, expanded: bool) -> Value {
    if !expanded {
        // Collapsed: `{N} agents · {longest active duration} · Async runs
        // {used}/{limit}` — the strip's whole state in one line.
        let longest = snapshot
            .active
            .iter()
            .map(|row| row.duration_ms)
            .max()
            .unwrap_or(0);
        // Count AGENTS (children across runs), not runs — a tasks[] run
        // with two researchers reads "2 agents" (2026-08-16 live-session
        // fix: the collapsed line used run_count and read "1 agents").
        let agent_count: usize = snapshot
            .active
            .iter()
            .chain(snapshot.lingering.iter())
            .map(|row| row.agents)
            .sum::<usize>()
            .max(snapshot.run_count());
        let needs_attention = snapshot
            .active
            .iter()
            .filter(|row| row.activity_state.as_deref() == Some("needs_attention"))
            .count();
        let line = if snapshot.active.is_empty() {
            format!("{} agents · {}", agent_count, capacity_text(snapshot))
        } else if needs_attention > 0 {
            format!(
                "{} agents · {} needing attention · {} running",
                agent_count,
                needs_attention,
                capacity_text(snapshot)
            )
        } else {
            format!(
                "{} agents · {} · {} running",
                agent_count,
                crate::render::format_duration(longest),
                capacity_text(snapshot)
            )
        };
        let line = if snapshot.earlier_done > 0 {
            format!("{line} · … {} earlier done", snapshot.earlier_done)
        } else {
            line
        };
        return json!({
            "type": "column",
            "props": {},
            "children": [json!({
                "type": "text",
                "props": { "text": line, "fg": "muted", "truncate": true },
            })],
        });
    }
    let mut children: Vec<Value> = vec![json!({
        "type": "text",
        "props": {
            "text": format!(
                "{} agents · {} active · {} done · {}",
                snapshot
                    .active
                    .iter()
                    .chain(snapshot.lingering.iter())
                    .map(|row| row.agents)
                    .sum::<usize>()
                    .max(snapshot.run_count()),
                snapshot.active.len(),
                snapshot.earlier_done,
                capacity_text(snapshot),
            ),
            "fg": "muted",
            "truncate": true,
        },
    })];
    let rows: Vec<&FleetRow> = snapshot
        .active
        .iter()
        .chain(snapshot.lingering.iter())
        .take(MAX_TREE_ROWS)
        .collect();
    for row in &rows {
        let (glyph, mut fg) = row_glyph(&row.state, row.duration_ms);
        let mut text = format!(
            "{glyph} {} · {} · {}",
            row.agent_label,
            row.state,
            crate::render::format_duration(row.duration_ms)
        );
        if let Some(activity) = &row.activity_state {
            match activity.as_str() {
                "needs_attention" => {
                    fg = "error";
                    text.push_str(" · needs attention");
                }
                "active_long_running" => {
                    fg = "warning";
                    text.push_str(" · active long-running");
                }
                _ => {}
            }
        }
        if let Some(tool) = &row.current_tool {
            text.push_str(&format!(" · ⎿ {tool}"));
        }
        if let Some(progress) = &row.progress {
            let age = row
                .progress_age_ms
                .map(crate::render::format_duration)
                .unwrap_or_default();
            text.push_str(&format!(" · {progress} ({age})"));
        }
        children.push(json!({
            "type": "text",
            "props": { "text": text, "fg": fg, "truncate": true },
        }));
        // R110-S11 (`nestedFleetRows`, fleet-status.ts:316 @ f8248a7d): the
        // nested children follow the row, indented.
        if let Some(nested) = &row.nested_children {
            for child in nested.iter().take(MAX_NESTED_ROWS) {
                let agent = child["agent"].as_str().unwrap_or("");
                let name = child["label"]
                    .as_str()
                    .filter(|label| !label.is_empty())
                    .map(|label| format!("{label} ({agent})"))
                    .unwrap_or_else(|| agent.to_string());
                children.push(json!({
                    "type": "text",
                    "props": {
                        "text": format!(
                            "  └ {} · {} · {}",
                            name,
                            child["state"].as_str().unwrap_or("unknown"),
                            child["runId"].as_str().unwrap_or("")
                        ),
                        "fg": "dim",
                        "truncate": true,
                    },
                }));
            }
        }
        // R110-S13 (`renderExpandedTool`, fleet-transcript.ts:46-56 @
        // f8248a7d): the bash call's whole command, every line under the
        // row (`$ ` on the first), while it runs and after it finishes; an
        // oversized command shows what was saved and says it was truncated.
        // Each line wraps to the render width (TE-D56): no `truncate` prop,
        // so the host's default word-wrap applies as upstream's
        // `wrapTextWithAnsi` does.
        if let Some(lines) = &row.command_lines {
            for (index, line) in lines
                .iter()
                .take(crate::runner::events::TOOL_PREVIEW_LINES)
                .enumerate()
            {
                let prefix = if index == 0 { "$ " } else { "  " };
                children.push(json!({
                    "type": "text",
                    "props": {
                        "text": format!("  {prefix}{line}"),
                        "fg": "dim",
                    },
                }));
            }
            let hidden = lines
                .len()
                .saturating_sub(crate::runner::events::TOOL_PREVIEW_LINES);
            if row.command_truncated || hidden > 0 {
                let note = if row.command_truncated {
                    "  … arguments truncated; showing what was saved".to_string()
                } else {
                    format!("  … {hidden} more command lines")
                };
                children.push(json!({
                    "type": "text",
                    "props": { "text": note, "fg": "dim", "truncate": true },
                }));
            }
        }
    }
    if snapshot.run_count() > rows.len() {
        children.push(json!({
            "type": "text",
            "props": {
                "text": format!("+{} more", snapshot.run_count() - rows.len()),
                "fg": "dim",
                "truncate": true,
            },
        }));
    }
    children.push(json!({
        "type": "text",
        "props": { "text": capacity_text(snapshot), "fg": "dim", "truncate": true },
    }));
    json!({ "type": "column", "props": {}, "children": children })
}

/// Spawn the singleton refresh task if none is alive (the async-run 0→1
/// boundary; `dispatch_async` calls this right after `start_run`).
/// Spawn the singleton refresh task if none is alive (the async-run 0→1
/// boundary; `dispatch_async` calls this right after `start_run`).
/// `session_id` scopes the #55 supervisor-ask delivery: only asks owned by
/// this orchestrator session are surfaced (upstream `requestMatchesOwner`).
pub fn ensure_refresh_loop(
    runtime: &PluginRuntime,
    calls: AsyncHostCalls,
    session_id: Option<String>,
) {
    bind_session(session_id.clone());
    if FLEET_LOOP_RUNNING.swap(true, Ordering::SeqCst) {
        return; // already ticking; the bound session is updated above
    }
    runtime.spawn(async move {
        fleet_refresh_loop(calls, session_id).await;
    });
}

async fn fleet_refresh_loop(calls: AsyncHostCalls, _initial_session: Option<String>) {
    let mut linger: HashMap<String, (u64, u64)> = HashMap::new();
    let mut last_key = String::new();
    let mut mounted = false;
    let mut delivered_asks: std::collections::HashSet<String> = std::collections::HashSet::new();
    let fleet_enabled = config::load_config().fleet_enabled();
    let fleet_expanded = config::load_config().fleet_expanded();
    loop {
        tokio::time::sleep(Duration::from_millis(REFRESH_MS)).await;
        let session_id = current_session();
        let now = now_millis();
        // #55 supervisor-ask delivery (upstream `poll()` — the wake face the
        // port originally dropped): every tick, surface session-owned
        // blocking asks the parent has not seen yet as a `triggerTurn`
        // message. Runs BEFORE the empty-snapshot break — the fleet strip
        // and the ask scan share the same transport-demand window (asks
        // exist only while children run, and children register here).
        deliver_supervisor_asks(
            &calls,
            session_id.as_deref().unwrap_or(""),
            &mut delivered_asks,
        );
        let snapshot = capture_fleet(now, &mut linger, session_id.as_deref());
        if snapshot.is_empty() {
            if mounted {
                let _ = set_widget(&calls, Value::Null);
            }
            break;
        }
        if !fleet_enabled {
            // Disabled at (re)start: remove any mounted widget and idle on.
            if mounted {
                let _ = set_widget(&calls, Value::Null);
                mounted = false;
            }
            continue;
        }
        let key = dirty_key(&snapshot);
        if key != last_key {
            let tree = fleet_tree(&snapshot, fleet_expanded);
            if set_widget(&calls, tree).is_none() {
                let _ = set_widget(&calls, Value::Null);
            }
            last_key = key;
            mounted = true;
        }
    }
    FLEET_LOOP_RUNNING.store(false, Ordering::SeqCst);
}

/// #55 (issue #55 / upstream native-supervisor-channel.ts `poll()`
/// L706-757, the reply-expecting branch): one new session-owned blocking
/// ask → one `sendMessage` with `triggerTurn: true`. Dedup keeps the 500 ms
/// tick from re-sending; a request stays redeliverable until the parent
/// replies (the reply removes the request file) or the child times out —
/// on a host error the id is NOT marked delivered, so the next tick
/// retries (upstream: a sendMessage failure must not lose the ask — the
/// pending map keeps it and `subagent_supervisor({action:"pending"})`
/// still lists it).
pub fn deliver_supervisor_asks(
    calls: &AsyncHostCalls,
    session_id: &str,
    delivered: &mut std::collections::HashSet<String>,
) {
    if session_id.is_empty() {
        return;
    }
    for ask in crate::p1::supervisor::blocking_requests_for_session(session_id) {
        let Some(request_id) = ask["id"].as_str() else {
            continue;
        };
        if delivered.contains(request_id) {
            continue;
        }
        let message = json!({
            "customType": "subagent_supervisor_request",
            "content": crate::p1::supervisor::request_visible_text(&ask),
            "display": true,
            "details": {
                "id": request_id,
                "requestId": request_id,
                "reason": ask["reason"].clone(),
                "expectsReply": true,
                "runId": ask["runId"].clone(),
                "agent": ask["agent"].clone(),
                "childIndex": ask["childIndex"].clone(),
                "replyHint": crate::p1::supervisor::reply_hint(request_id),
            },
        });
        let response = host_call_static(
            calls,
            "sendMessage",
            json!({ "message": message, "options": { "triggerTurn": true } }),
        );
        if response.get("error").is_some() {
            tracing::warn!(
                request = request_id,
                "supervisor ask delivery rejected; retrying next tick"
            );
            continue;
        }
        delivered.insert(request_id.to_string());
    }
}

/// `ui.setWidget` push (Component form) or removal (`Value::Null`).
/// Returns `Some(())` on acceptance, `None` on an error envelope (the
/// caller treats a dead host as "remove and stop").
fn set_widget(calls: &AsyncHostCalls, content: Value) -> Option<()> {
    let response = host_call_static(
        calls,
        "ui.setWidget",
        json!({
            "key": FLEET_WIDGET_KEY,
            "content": content,
            "placement": "belowEditor",
        }),
    );
    if response.get("error").is_some() {
        tracing::warn!("fleet: ui.setWidget rejected; removing the widget");
        return None;
    }
    Some(())
}

use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;

    /// The linger seam and `ASYNC_RUNS` are process-global; fleet tests
    /// pin both and register scratch handles, so they serialize against
    /// each other AND the registry's wait tests (shared
    /// `REGISTRY_TEST_MUTEX`: a fleet scratch handle must not join another
    /// test's wait set, and vice versa).
    use crate::runner::background::tests::REGISTRY_TEST_MUTEX as TEST_LOCK;

    fn row(run_id: &str, agent: &str, state: &str, duration_ms: u64) -> FleetRow {
        FleetRow {
            run_id: run_id.to_string(),
            mode: "single".to_string(),
            agents: 1,
            agent_label: agent.to_string(),
            state: state.to_string(),
            duration_ms,
            current_tool: None,
            activity_state: None,
            progress: None,
            progress_age_ms: None,
            command_lines: None,
            command_truncated: false,
            nested_children: None,
        }
    }

    /// S36: the row shows the most recent child progress text (by monotonic
    /// receive time) and its age, and clearing the run removes it.
    #[test]
    fn fleet_row_uses_the_latest_progress_and_age() {
        let run_id = format!("fleet-progress-{}", crate::runner::budget::random_run_id());
        let first = crate::p1::supervisor::channel_dir(&run_id, "scout", 0);
        let second = crate::p1::supervisor::channel_dir(&run_id, "worker", 1);
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
        crate::p1::supervisor::write_progress(&first, &run_id, "step zero");
        std::thread::sleep(std::time::Duration::from_millis(2));
        crate::p1::supervisor::write_progress(&second, &run_id, "step one");
        let status = json!({
            "mode": "parallel",
            "state": "running",
            "steps": [
                { "agent": "scout", "status": "running" },
                { "agent": "worker", "status": "running" },
            ],
        });
        let projected = fleet_row(&run_id, &status, 0, 10_000);
        assert_eq!(projected.progress.as_deref(), Some("step one"));
        assert!(
            projected.progress_age_ms.is_some(),
            "a live progress record carries its monotonic age"
        );

        crate::p1::supervisor::clear_progress_for_run(&run_id);
        let projected = fleet_row(&run_id, &status, 0, 10_000);
        assert!(projected.progress.is_none());
        assert!(projected.progress_age_ms.is_none());
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    #[test]
    fn collapsed_line_counts_runs_and_capacity() {
        let snapshot = FleetSnapshot {
            active: vec![row("a", "researcher", STATE_RUNNING, 5_000)],
            lingering: vec![row("b", "scout", "complete", 90_000)],
            limit: Some(4),
            earlier_done: 1,
        };
        let tree = fleet_tree(&snapshot, false);
        let text = tree["children"][0]["props"]["text"].as_str().unwrap();
        assert!(text.contains("2 agents"), "{text}");
        assert!(text.contains("Async runs 1/4"), "{text}");
    }

    /// V110-04 R110-S14/S17 (`displayLabel`, fleet-status.ts:498 @ f8248a7d):
    /// a labeled single-child run's strip row reads `label (agent)`.
    #[test]
    fn fleet_row_uses_the_label_for_a_single_child_run() {
        let row = fleet_row(
            "run-1",
            &json!({
                "mode": "single",
                "state": "running",
                "steps": [{"agent": "echo", "status": "running", "label": "Validate sanitizer tests"}]
            }),
            0,
            0,
        );
        assert_eq!(row.agent_label, "Validate sanitizer tests (echo)");
        let row = fleet_row(
            "run-1",
            &json!({
                "mode": "single",
                "state": "running",
                "steps": [{"agent": "echo", "status": "running", "label": "   "}]
            }),
            0,
            0,
        );
        assert_eq!(row.agent_label, "echo");
    }

    /// V110-04 R110-S11 (#3316): the expanded view lists a run's nested
    /// children as indented rows (`└ label (agent) · state · runId`), and
    /// the root row counts the live nested children as agents.
    #[test]
    fn expanded_tree_lists_nested_children_under_the_root_row() {
        let mut root = row("root-1", "echo", STATE_RUNNING, 1_000);
        root.agents = 2;
        root.nested_children = Some(vec![
            json!({"runId": "nested-1", "agent": "echo", "state": "running",
                   "parentRunId": "root-1", "label": "Map the tests", "mode": "single"}),
            json!({"runId": "nested-2", "agent": "worker", "state": "complete",
                   "parentRunId": "root-1", "mode": "single"}),
        ]);
        let tree = fleet_tree(
            &FleetSnapshot {
                active: vec![root],
                lingering: vec![],
                limit: None,
                earlier_done: 0,
            },
            true,
        );
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["props"]["text"].as_str().unwrap())
            .collect();
        assert!(
            texts.contains(&"  └ Map the tests (echo) · running · nested-1"),
            "{texts:?}"
        );
        assert!(
            texts.contains(&"  └ worker · complete · nested-2"),
            "{texts:?}"
        );
    }

    /// V110-04 R110-S13 (#3308; upstream fleet-transcript.test.ts "shows a
    /// running bash tool's full multiline command when tools are expanded"):
    /// the expanded view shows the whole command under the row (`$ ` on the
    /// first line) while the child runs and after it finished; the collapsed
    /// view never does; an oversized command shows what was saved and says
    /// it was truncated.
    #[test]
    fn expanded_tree_shows_the_whole_bash_command() {
        let command = "python3 - <<'PY'\nfrom pathlib import Path\nimport json\nprint(json.dumps({'cwd': '.'}))\nPY";
        let mut status = json!({
            "mode": "single",
            "state": "running",
            "steps": [{ "agent": "echo", "status": "running", "currentTool": "bash",
                        "currentToolCommand": command.split('\n').collect::<Vec<_>>(),
                        "currentToolArgs": "python3 - <<'PY' from pathlib import Path import json..."}]
        });
        let running = fleet_row("run-1", &status, 0, 1_000);
        let lines: Vec<String> = command.split('\n').map(str::to_string).collect();
        assert_eq!(running.command_lines.as_deref(), Some(lines.as_slice()));
        assert!(!running.command_truncated);
        let tree = fleet_tree(
            &FleetSnapshot {
                active: vec![running],
                lingering: vec![],
                limit: None,
                earlier_done: 0,
            },
            true,
        );
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["props"]["text"].as_str().unwrap())
            .collect();
        assert!(
            texts.contains(&"  $ python3 - <<'PY'")
                && texts.contains(&"    from pathlib import Path")
                && texts.contains(&"    import json")
                && texts.contains(&"    PY"),
            "{texts:?}"
        );
        // TE-D56: a command line wraps to the render width like upstream's
        // `wrapTextWithAnsi(width - 4)` — its node carries no `truncate`
        // (the host's default is word-wrap); the row line above it still
        // truncates.
        for node in tree["children"].as_array().unwrap() {
            let text = node["props"]["text"].as_str().unwrap();
            let is_command_line = text.starts_with("  $ ") || text.starts_with("    ");
            assert_eq!(
                node["props"].get("truncate").is_none(),
                is_command_line,
                "command lines wrap, row lines truncate: {text:?}"
            );
        }
        // Collapsed: the one-line summary only.
        let collapsed = fleet_tree(
            &FleetSnapshot {
                active: vec![fleet_row("run-1", &status, 0, 1_000)],
                lingering: vec![],
                limit: None,
                earlier_done: 0,
            },
            false,
        );
        assert_eq!(collapsed["children"].as_array().unwrap().len(), 1);
        // After the child finished the command stays on the step (it is not
        // a live field) and still renders under the lingering row.
        status["steps"][0]["status"] = json!("complete");
        let object = status["steps"][0].as_object_mut().unwrap();
        for key in ["currentTool", "currentToolArgs"] {
            object.remove(key);
        }
        let done = fleet_row("run-1", &status, 0, 1_000);
        assert_eq!(done.command_lines.as_ref().map(Vec::len), Some(5));
        assert!(done.current_tool.is_none());
        // Oversized command: saved lines plus the truncation note.
        let mut oversized = json!({
            "mode": "single",
            "state": "running",
            "steps": [{ "agent": "echo", "status": "running",
                        "currentToolCommand": (0..12).map(|i| format!("line {i}")).collect::<Vec<_>>(),
                        "currentToolCommandTruncated": true}]
        });
        let big = fleet_row("run-1", &oversized, 0, 1_000);
        assert!(big.command_truncated);
        let tree = fleet_tree(
            &FleetSnapshot {
                active: vec![big],
                lingering: vec![],
                limit: None,
                earlier_done: 0,
            },
            true,
        );
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["props"]["text"].as_str().unwrap())
            .collect();
        assert!(
            texts.contains(&"  … arguments truncated; showing what was saved"),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("line 7")), "{texts:?}");
        // A long but complete command counts the hidden lines instead.
        oversized["steps"][0]["currentToolCommandTruncated"] = json!(false);
        let long = fleet_row("run-1", &oversized, 0, 1_000);
        let tree = fleet_tree(
            &FleetSnapshot {
                active: vec![long],
                lingering: vec![],
                limit: None,
                earlier_done: 0,
            },
            true,
        );
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["props"]["text"].as_str().unwrap())
            .collect();
        assert!(texts.contains(&"  … 5 more command lines"), "{texts:?}");
    }

    #[test]
    fn expanded_tree_lists_rows_and_footer() {
        let snapshot = FleetSnapshot {
            active: vec![
                row("a", "researcher", STATE_RUNNING, 12_500),
                row("b", "mapper", STATE_QUEUED, 0),
            ],
            lingering: vec![row("c", "scout", "complete", 40_000)],
            limit: None,
            earlier_done: 1,
        };
        let tree = fleet_tree(&snapshot, true);
        let texts: Vec<&str> = tree["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["props"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts.len(), 5, "{texts:?}"); // summary + 3 rows + footer
        assert!(
            texts[1].contains("researcher · running · 12.5s"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.ends_with("Async runs 2/∞")),
            "{texts:?}"
        );
        // Every row truncates (single line at any width).
        for child in tree["children"].as_array().unwrap() {
            assert_eq!(child["props"]["truncate"], json!(true));
        }
    }

    #[test]
    fn expanded_tree_caps_at_six_rows_with_overflow_note() {
        let active: Vec<FleetRow> = (0..8)
            .map(|i| row(&format!("r{i}"), "worker", STATE_RUNNING, 1_000))
            .collect();
        let snapshot = FleetSnapshot {
            active,
            lingering: vec![],
            limit: None,
            earlier_done: 0,
        };
        let tree = fleet_tree(&snapshot, true);
        let children = tree["children"].as_array().unwrap();
        assert_eq!(children.len(), 1 + 6 + 1 + 1); // summary + cap + "+N more" + footer
        assert!(
            children[7]["props"]["text"]
                .as_str()
                .unwrap()
                .contains("+2 more")
        );
    }

    #[test]
    fn dirty_key_tracks_durations() {
        let base = FleetSnapshot {
            active: vec![row("a", "researcher", STATE_RUNNING, 5_000)],
            lingering: vec![],
            limit: None,
            earlier_done: 0,
        };
        let mut advanced = base.clone();
        advanced.active[0].duration_ms = 5_500;
        assert_ne!(dirty_key(&base), dirty_key(&advanced));
        assert_eq!(dirty_key(&base), dirty_key(&base.clone()));
    }

    #[test]
    fn capture_partitions_active_and_lingering() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Registry-based; uses the test-native reset seam (ASYNC_RUNS is
        // process-global, tests serialize through it). Pin the window
        // explicitly — the atomics are process-global too, and parallel
        // tests may otherwise leave a 0 window in place.
        set_linger_for_test(60_000);
        let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        runs.clear();
        drop(runs);
        let status_running = json!({
            "mode": "single",
            "state": STATE_RUNNING,
            "steps": [{"agent": "researcher", "status": "running", "currentTool": "grep"}],
        });
        let handle_running = spawn_test_handle("fleet-t1", status_running, 10_000);
        let status_done = json!({
            "mode": "parallel",
            "state": "complete",
            "steps": [
                {"agent": "scout", "status": "complete"},
                {"agent": "mapper", "status": "complete"},
            ],
        });
        let handle_done = spawn_test_handle("fleet-t2", status_done, 200_000);
        let mut linger = HashMap::new();
        let snapshot = capture_fleet(300_000, &mut linger, None);
        assert_eq!(snapshot.active.len(), 1);
        assert_eq!(snapshot.active[0].agent_label, "researcher");
        assert_eq!(snapshot.active[0].current_tool.as_deref(), Some("grep"));
        assert_eq!(snapshot.active[0].duration_ms, 290_000);
        assert_eq!(snapshot.lingering.len(), 1);
        assert_eq!(snapshot.lingering[0].agent_label, "2 agents");
        // Terminal durations freeze at first sight: the row text (and the
        // dirty-key) stays constant across ticks.
        assert_eq!(snapshot.lingering[0].duration_ms, 100_000); // 300k - 200k
        let snapshot = capture_fleet(300_500, &mut linger, None);
        assert_eq!(snapshot.lingering[0].duration_ms, 100_000);
        // Linger window: past first sight + the window the terminal row
        // drops (forced window via the test seam for determinism).
        set_linger_for_test(1_000);
        let mut linger = HashMap::new();
        let _ = capture_fleet(300_000, &mut linger, None); // first sight at t=300s
        let snapshot = capture_fleet(300_000 + 1_000 + 1, &mut linger, None);
        set_linger_for_test(u64::MAX);
        assert!(
            snapshot.lingering.is_empty(),
            "expired terminal row dropped"
        );
        assert!(
            snapshot.lingering.is_empty(),
            "expired terminal row dropped"
        );
        // Cleanup.
        let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        runs.remove(&handle_running.run_id);
        runs.remove(&handle_done.run_id);
    }

    fn spawn_test_handle(run_id: &str, status: Value, started_ms: u64) -> Arc<AsyncRunHandle> {
        use std::sync::RwLock;
        let handle = Arc::new(AsyncRunHandle {
            run_id: run_id.to_string(),
            status: Arc::new(RwLock::new(status)),
            control: Arc::new(crate::runner::background::AsyncControl::default()),
            run_dir: std::path::PathBuf::from("/tmp/fleet-test"),
            started_ms,
            status_write_degraded: std::sync::atomic::AtomicBool::new(false),
            pending_status_write_failure: std::sync::Mutex::new(None),
        });
        ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run_id.to_string(), handle.clone());
        handle
    }

    /// #1923/#1924: active rows keep start-time order (run id breaks
    /// same-millisecond ties); lingering rows stay newest-seen-first.
    #[test]
    fn active_rows_sorted_by_start_time_with_id_tiebreak() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_linger_for_test(60_000);
        {
            let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            runs.clear();
        }
        let running = |run_id: &str, started_ms: u64| {
            spawn_test_handle(
                run_id,
                json!({
                    "mode": "single",
                    "state": STATE_RUNNING,
                    "steps": [{"agent": "worker", "status": "running"}],
                }),
                started_ms,
            )
        };
        // Deliberately out-of-registry-order starts; b/c share a start ms.
        let late = running("fleet-sort-late", 30_000);
        let tie_b = running("fleet-sort-tie-b", 10_000);
        let tie_a = running("fleet-sort-tie-a", 10_000);
        let early = running("fleet-sort-early", 5_000);
        let terminal = spawn_test_handle(
            "fleet-sort-terminal",
            json!({"mode": "single", "state": "complete", "steps": []}),
            1_000,
        );
        let mut linger = HashMap::new();
        let snapshot = capture_fleet(40_000, &mut linger, None);
        let ids: Vec<&str> = snapshot
            .active
            .iter()
            .map(|row| row.run_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "fleet-sort-early",
                "fleet-sort-tie-a",
                "fleet-sort-tie-b",
                "fleet-sort-late"
            ],
            "active rows in (started_ms, run_id) order: {ids:?}"
        );
        assert_eq!(snapshot.lingering.len(), 1);
        assert_eq!(snapshot.lingering[0].run_id, "fleet-sort-terminal");
        // Repeat calls are stable (no registry-iteration reshuffle).
        let again = capture_fleet(40_500, &mut linger, None);
        let ids_again: Vec<&str> = again.active.iter().map(|row| row.run_id.as_str()).collect();
        assert_eq!(ids, ids_again);
        drop(late);
        drop(tie_b);
        drop(tie_a);
        drop(early);
        drop(terminal);
        {
            let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            runs.clear();
        }
        set_linger_for_test(u64::MAX);
    }

    /// End-to-end probe of the refresh loop itself: a stub host channel
    /// records `ui.setWidget` calls; a running run pushes the strip, its
    /// terminal transition (linger 0) removes it and exits the loop.
    fn sweep_fleet_ask_channels() {
        let root = crate::p1::supervisor::channels_root();
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("runf-worker-0-fleetask-") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    /// #55: the refresh loop's ask-delivery seam sends exactly one
    /// `triggerTurn` message per new session-owned blocking ask and
    /// dedupes across ticks; a foreign-session ask never surfaces.
    #[test]
    fn ask_delivery_sends_once_and_dedupes() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::Mutex;
        static SENT: Mutex<Vec<Value>> = Mutex::new(Vec::new());
        extern "C" fn stub_call(
            _cookie: rpi_ext_host::native::PluginCookie,
            request: abi_stable::std_types::RVec<u8>,
        ) -> abi_stable::std_types::RVec<u8> {
            let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
            if parsed["call"] == json!("sendMessage") {
                SENT.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(parsed["args"].clone());
            }
            abi_stable::std_types::RVec::from(
                serde_json::to_vec(&json!({"ok": true})).unwrap_or_default(),
            )
        }

        let suffix = std::process::id();
        sweep_fleet_ask_channels();
        let channel =
            crate::p1::supervisor::channels_root().join(format!("runf-worker-0-fleetask-{suffix}"));
        let _ = std::fs::remove_dir_all(&channel);
        crate::p1::supervisor::ensure_channel(&channel);
        let request = json!({
            "type": "subagent.supervisor.request",
            "id": "req-fleet",
            "createdAt": "2026-09-29T00:00:01.000Z",
            "reason": "need_decision",
            "message": "Subagent needs a decision\nRun: runf\nAgent: worker\nChild index: 0\n\nShip or hold?",
            "orchestratorSessionId": "session-fleet",
            "runId": "runf",
            "agent": "worker",
            "childIndex": 0,
        });
        std::fs::write(
            channel.join("requests").join("req-fleet.json"),
            request.to_string(),
        )
        .unwrap();

        let calls = crate::AsyncHostCalls {
            call: stub_call,
            cookie: 0,
        };
        let mut delivered = std::collections::HashSet::new();
        deliver_supervisor_asks(&calls, "session-fleet", &mut delivered);
        deliver_supervisor_asks(&calls, "session-fleet", &mut delivered);
        deliver_supervisor_asks(&calls, "session-other", &mut delivered);

        let sent = SENT.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(sent.len(), 1, "one message despite repeated ticks");
        let args = &sent[0];
        assert_eq!(args["options"]["triggerTurn"], json!(true));
        let message = &args["message"];
        assert_eq!(message["customType"], json!("subagent_supervisor_request"));
        assert_eq!(message["display"], json!(true));
        let content = message["content"].as_str().unwrap();
        assert!(content.contains("Subagent needs a decision"));
        assert!(content.contains(
            "Reply with: subagent_supervisor({ action: \"reply\", replyTo: \"req-fleet\""
        ));
        assert_eq!(message["details"]["requestId"], json!("req-fleet"));
        assert_eq!(message["details"]["runId"], json!("runf"));
        let _ = std::fs::remove_dir_all(&channel);
    }

    #[test]
    fn refresh_loop_pushes_then_removes_on_empty() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use std::sync::Mutex;
        static CALLS: Mutex<Vec<Value>> = Mutex::new(Vec::new());
        extern "C" fn stub_call(
            _cookie: rpi_ext_host::native::PluginCookie,
            request: abi_stable::std_types::RVec<u8>,
        ) -> abi_stable::std_types::RVec<u8> {
            let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
            if parsed["call"] == json!("ui.setWidget") {
                CALLS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(parsed["args"].clone());
            }
            abi_stable::std_types::RVec::from(
                serde_json::to_vec(&json!({"ok": true})).unwrap_or_default(),
            )
        }

        {
            let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            runs.clear();
        }
        set_linger_for_test(0);
        let runtime = crate::PluginRuntime::new().expect("plugin runtime");
        let calls = crate::AsyncHostCalls {
            call: stub_call,
            cookie: 0,
        };
        let running_status = json!({
            "mode": "single",
            "state": STATE_RUNNING,
            "steps": [{"agent": "researcher", "status": "running"}],
        });
        let handle = spawn_test_handle("fleet-loop-t1", running_status, now_millis());
        ensure_refresh_loop(&runtime, calls, None);

        // Within a few ticks the strip pushes with content.
        let mut pushed = false;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(200));
            let calls_seen = CALLS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if calls_seen.iter().any(|call| !call["content"].is_null()) {
                pushed = true;
                break;
            }
        }
        assert!(pushed, "strip pushed while the run was active");

        // Terminal transition (linger 0): the strip removes itself.
        {
            let mut status = handle.status.write().unwrap_or_else(|e| e.into_inner());
            status["state"] = json!("complete");
        }
        let mut removed = false;
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(200));
            let calls_seen = CALLS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if calls_seen
                .iter()
                .any(|call| call["content"].is_null() && call["key"] == json!(FLEET_WIDGET_KEY))
            {
                removed = true;
                break;
            }
        }
        assert!(
            removed,
            "strip removed on the empty snapshot; calls: {:?}",
            CALLS.lock().unwrap_or_else(|e| e.into_inner())
        );
        set_linger_for_test(u64::MAX);
        {
            let mut runs = ASYNC_RUNS.lock().unwrap_or_else(|e| e.into_inner());
            runs.clear();
        }
    }
}
