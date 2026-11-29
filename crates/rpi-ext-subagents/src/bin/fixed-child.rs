//! Test-only fixed child process for the subagents e2e suite.
//!
//! Stands in for `rpi --mode json -p`: dumps argv + RPI_SUBAGENT_* env to
//! `$RPI_E2E_DUMP_DIR`, then emits the event stream selected by
//! `$RPI_E2E_MODE` and exits. Not part of the distributed plugin — a `bin`
//! target so integration tests get `CARGO_BIN_EXE_rpi-subagents-fixed-child`.

use std::io::Write;

/// TE51 P0-3 session emulation: `fixed-session.jsonl` under the child's
/// `--session-dir` (the real child's host assigns the filename).
fn write_session_file() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--session-dir")
        && let Some(dir) = args.get(index + 1)
    {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(
            std::path::Path::new(dir).join("fixed-session.jsonl"),
            "{\"type\":\"session\",\"version\":3,\"id\":\"fixed\"}\n",
        );
    }
}

fn main() {
    let mode = std::env::var("RPI_E2E_MODE").unwrap_or_else(|_| "ok".to_string());
    // TE51 P0-3: emulate the real child's host-assigned session file under
    // `--session-dir` so the plugin's post-run discovery/resume path can be
    // exercised end to end. Written at startup like the real child (which
    // creates the file before its first turn), so a child that is stopped or
    // interrupted mid-flight still leaves a session to resume from (V110-03).
    if std::env::var("RPI_E2E_WRITE_SESSION").is_ok() {
        write_session_file();
    }
    // rpi#29/rpi#30 e2e: "slow" stays running long enough to be observed
    // mid-flight (duration via RPI_E2E_SLOW_MS, default 1200ms), then emits
    // the plain ok transcript. RPI_E2E_SLOW_INDICES (comma list of child
    // indexes, e.g. "0,2") narrows the sleep to specific children so a
    // batch can mix fast and slow members; unset = every child sleeps. The
    // sleep runs AFTER the startup dump below so a child that is stopped or
    // interrupted mid-flight is still accountable (spawns/pid/argv) — the
    // real child is observable from its first moment too (V110-03).
    let requested_mode = mode;
    let slow_sleep_ms: Option<u64> = if requested_mode == "slow" {
        let index = std::env::var("RPI_SUBAGENT_CHILD_INDEX")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok());
        let selected = std::env::var("RPI_E2E_SLOW_INDICES").ok().map(|raw| {
            raw.split(',')
                .filter_map(|part| part.trim().parse::<u64>().ok())
                .collect::<Vec<_>>()
        });
        let sleeps = match (index, &selected) {
            (Some(index), Some(list)) => list.contains(&index),
            _ => true,
        };
        sleeps.then(|| {
            std::env::var("RPI_E2E_SLOW_MS")
                .ok()
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .unwrap_or(1200)
        })
    } else {
        None
    };
    // Every "slow" child (sleeping or not) emits the plain ok transcript.
    let mode = if requested_mode == "slow" {
        "ok".to_string()
    } else {
        requested_mode
    };
    if let Ok(dump_dir) = std::env::var("RPI_E2E_DUMP_DIR") {
        // TE05: parallel children dump into `child-<index>/` alongside the
        // flat files (flat keeps the P0 single-run assertions stable;
        // index 0 also lands in child-0/ for composite scenarios).
        let child_index = std::env::var("RPI_SUBAGENT_CHILD_INDEX").ok();
        let indexed_dir = child_index
            .as_deref()
            .map(|index| std::path::PathBuf::from(&dump_dir).join(format!("child-{index}")));
        if let Some(indexed) = &indexed_dir {
            let _ = std::fs::create_dir_all(indexed);
        }
        let _ = std::fs::create_dir_all(&dump_dir);
        let args: Vec<String> = std::env::args().collect();
        // TE14: append-only spawn log (one line per child invocation) so the
        // fallback replay guard asserts "zero second spawn" instead of
        // trusting the guard's return value (R7.1.2.3 / task §6 A1).
        let model = args
            .windows(2)
            .find(|window| window[0] == "--model")
            .map(|window| window[1].clone())
            .unwrap_or_default();
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::Path::new(&dump_dir).join("spawns.txt"))
        {
            let _ = writeln!(log, "{mode} {model}");
        }
        let _ = std::fs::write(
            std::path::Path::new(&dump_dir).join("argv.txt"),
            args.join("\n"),
        );
        if let Some(indexed) = &indexed_dir {
            let _ = std::fs::write(indexed.join("argv.txt"), args.join("\n"));
        }
        let mut env_pairs: Vec<(String, String)> = std::env::vars()
            .filter(|(key, _)| {
                key.starts_with("RPI_")
                    || key.starts_with("MCP")
                    || key.starts_with("GIT_")
                    || key == "PATH"
            })
            .collect();
        env_pairs.sort();
        let env_text = env_pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(std::path::Path::new(&dump_dir).join("env.txt"), &env_text);
        if let Some(indexed) = &indexed_dir {
            let _ = std::fs::write(indexed.join("env.txt"), &env_text);
        }
        let _ = std::fs::write(
            std::path::Path::new(&dump_dir).join("pid.txt"),
            std::process::id().to_string(),
        );
        // Snapshot the system-prompt temp file before the parent cleans it up.
        let mut iter = args.iter().skip(1);
        while let Some(arg) = iter.next() {
            if (arg == "--system-prompt" || arg == "--append-system-prompt")
                && let Some(path) = iter.next()
                && let Ok(content) = std::fs::read_to_string(path)
            {
                let _ = std::fs::write(std::path::Path::new(&dump_dir).join("prompt.md"), &content);
                if let Some(indexed) = &indexed_dir {
                    let _ = std::fs::write(indexed.join("prompt.md"), &content);
                }
                #[cfg(unix)]
                if let Ok(meta) = std::fs::metadata(path) {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::write(
                        std::path::Path::new(&dump_dir).join("prompt.mode"),
                        format!("{:o}", meta.permissions().mode() & 0o777),
                    );
                }
            }
        }
    }

    if let Some(ms) = slow_sleep_ms {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }

    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let emit = |out: &mut std::io::BufWriter<std::io::StdoutLock<'_>>, line: &str| {
        let _ = writeln!(out, "{line}");
    };
    match mode.as_str() {
        "ok" => {
            emit(
                &mut out,
                r#"{"type":"session","version":3,"id":"fixed","timestamp":"2026-08-14T00:00:00.000Z","cwd":"/tmp"}"#,
            );
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Fixed child result: analysis complete"}],"usage":{"input":100,"output":20,"cacheRead":5,"cacheWrite":3,"cost":{"total":0.42}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_settled"}"#);
        }
        // TE51 FR-J R2 (#3051/#3075): the child ends on a terminal
        // `agent_end` after a clean final reply and never reports
        // `agent_settled` — the runner must still return the reply.
        "terminal-agent-end" => {
            emit(
                &mut out,
                r#"{"type":"session","version":3,"id":"fixed","timestamp":"2026-08-14T00:00:00.000Z","cwd":"/tmp"}"#,
            );
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"terminal end reply"}],"usage":{"input":10,"output":4,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_end","willRetry":false}"#);
        }
        // TE51 review P0-2: the child delivers its final answer and then
        // stays alive past the 1s terminal-drain grace. The runner SIGTERMs
        // it; a forced drain after a clean terminal is a successful run
        // (exit 0, no process signal) and must keep the reply.
        "terminal-end-stay" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply after terminal stay"}],"usage":{"input":10,"output":4,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_end","willRetry":false}"#);
            // The runner only sees the terminal events once they are flushed.
            let _ = out.flush();
            std::thread::sleep(std::time::Duration::from_millis(2000));
            emit(&mut out, r#"{"type":"agent_settled"}"#);
        }
        // TE51 FR-J R2: a compaction starts after that terminal `agent_end`
        // and finishes before the process exits — the reply must survive it.
        "terminal-agent-end-compaction" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply before compaction"}],"usage":{"input":10,"output":4,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_end","willRetry":false}"#);
            emit(&mut out, r#"{"type":"compaction_start","reason":"auto"}"#);
            emit(
                &mut out,
                r#"{"type":"compaction_end","reason":"auto","willRetry":false}"#,
            );
        }
        // TE51 FR-J R2: a compaction starts after that terminal `agent_end`
        // and takes longer than the 1s drain grace — the runner must wait for
        // `compaction_end` instead of aborting the child.
        "terminal-agent-end-slow-compaction" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"reply before slow compaction"}],"usage":{"input":10,"output":4,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_end","willRetry":false}"#);
            emit(&mut out, r#"{"type":"compaction_start","reason":"auto"}"#);
            std::thread::sleep(std::time::Duration::from_millis(1500));
            emit(
                &mut out,
                r#"{"type":"compaction_end","reason":"auto","willRetry":false}"#,
            );
        }
        // A compaction retry cancels the terminal drain; the child keeps
        // working and settles later instead of being killed during the gap.
        "terminal-agent-end-compaction-retry" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"before retry"}],"usage":{"input":10,"output":4,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_end","willRetry":false}"#);
            emit(&mut out, r#"{"type":"compaction_start","reason":"auto"}"#);
            emit(
                &mut out,
                r#"{"type":"compaction_end","reason":"auto","willRetry":true}"#,
            );
            emit(&mut out, r#"{"type":"agent_start"}"#);
            std::thread::sleep(std::time::Duration::from_millis(1500));
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"after retry"}],"usage":{"input":20,"output":6,"cost":{"total":0.02}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
        }
        // TE09: a run with real tool activity — tool_execution_start/end
        // pairs, a tool result and the final assistant message, so the
        // streaming snapshots carry currentTool/recentTools/toolCalls.
        "tools" => {
            emit(
                &mut out,
                r#"{"type":"tool_execution_start","toolName":"read","args":{"path":"/tmp/e2e.rs"}}"#,
            );
            emit(
                &mut out,
                r#"{"type":"tool_execution_end","toolName":"read"}"#,
            );
            emit(
                &mut out,
                r#"{"type":"tool_result_end","message":{"role":"toolResult","content":[{"type":"text","text":"file contents here"}]}}"#,
            );
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"t1","name":"read","arguments":{"path":"/tmp/e2e.rs"}},{"type":"text","text":"Analyzed the file"}],"usage":{"input":50,"output":10,"cost":{"total":0.1}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_settled"}"#);
        }
        // V13-03 FR-A: high-frequency IDENTICAL tool-result events (same
        // activity signature) followed by a single terminal message — the
        // event path must not push one toolUpdate per event.
        "thrash" => {
            for _ in 0..50 {
                emit(
                    &mut out,
                    r#"{"type":"tool_result_end","message":{"role":"toolResult","content":[{"type":"text","text":"same payload"}]}}"#,
                );
            }
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"thrash done"}],"usage":{"input":10,"output":5,"cost":{"total":0.01}},"model":"faux/fixed-1","stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_settled"}"#);
        }
        "willretry" => {
            emit(&mut out, r#"{"type":"agent_end","willRetry":true}"#);
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"after retry"}],"stopReason":"stop"}}"#,
            );
            emit(&mut out, r#"{"type":"agent_settled"}"#);
        }
        "fail" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"partial"}],"stopReason":"error","errorMessage":"model exploded"}}"#,
            );
            let _ = out.flush();
            std::process::exit(3);
        }
        // TE14 fallback replay-guard fixtures (R7.1.2.3): a retryable provider
        // failure with real tool activity must NOT trigger a second child;
        // without tool activity the fallback chain still advances; a context
        // overflow is terminal and must not consume a candidate (R7.1.2.2).
        "fallback-fail-tools" => {
            emit(
                &mut out,
                r#"{"type":"tool_execution_start","toolName":"read","args":{"path":"/tmp/e2e.rs"}}"#,
            );
            emit(
                &mut out,
                r#"{"type":"tool_execution_end","toolName":"read"}"#,
            );
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"rate limit exceeded"}}"#,
            );
            let _ = out.flush();
            std::process::exit(1);
        }
        "fallback-fail-no-tools" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"rate limit exceeded"}}"#,
            );
            let _ = out.flush();
            std::process::exit(1);
        }
        "fallback-fail-overflow" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"context_length_exceeded"}}"#,
            );
            let _ = out.flush();
            std::process::exit(1);
        }
        "rawjunk" => {
            emit(&mut out, "this is not json at all");
            let _ = out.flush();
            std::process::exit(7);
        }
        "partial_then_hang" => {
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"partial output before hanging"}],"stopReason":"stop"}}"#,
            );
            let _ = out.flush();
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
        "partial_toolcall_then_hang" => {
            // Not a terminal event (toolCall in content): only the timeout
            // ladder can reclaim this child.
            emit(
                &mut out,
                r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall","id":"t1","name":"read","arguments":{}},{"type":"text","text":"partial output before hanging"}],"stopReason":"stop"}}"#,
            );
            let _ = out.flush();
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
        "hang" => {
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
        other => {
            eprintln!("fixed-child: unknown mode {other}");
            std::process::exit(64);
        }
    }
    let _ = out.flush();
}
