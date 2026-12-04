//! V110-03 e2e: the subagent stop/interrupt fix against the fixed child
//! (`rpi --mode json -p`-shaped test binary). One `#[test]` per binary: the
//! plugin state is a OnceLock and the scenarios share the process
//! environment (same contract as `e2e_fixed_script.rs`).
//!
//! Covers R5.1–R5.4 end to end: the id-less `stop`/`interrupt` error names
//! the active runs and renders as a terminal error card (never a spinner);
//! `stop` answers with the real terminal snapshot (`state=stopped`) within
//! the cooperative-exit budget; `interrupt` aborts the running child
//! (TERM → 3 s → KILL ladder), settles the run as `paused` (never `stopped`)
//! and `resume` continues it; a chain/tasks batch launches no further child
//! after an interrupt; a foreground child detached for intercom coordination
//! is listed by `status` and stoppable by id.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use abi_stable::std_types::RVec;
use rpi_ext_host::native::{PluginCookie, RpiHostCalls};
use serde_json::{Value, json};

struct FakeHost {
    cwd: PathBuf,
    model: Value,
    tools: Vec<String>,
    /// Authoritative `ctx.sessionFile` answer; `None` = host call error
    /// (directory-heuristic fallback).
    session_file: Mutex<Option<Value>>,
    project_trusted: std::sync::atomic::AtomicBool,
}

fn builtin_host_tools() -> Vec<String> {
    [
        "read",
        "bash",
        "edit",
        "write",
        "grep",
        "find",
        "ls",
        "subagent",
        "contact_supervisor",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

static SENT_MESSAGES: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn sent_messages() -> Vec<Value> {
    SENT_MESSAGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

// Safety: the trampoline only dereferences the cookie as `&FakeHost`.
extern "C" fn fake_host_call(host_ptr: PluginCookie, request: RVec<u8>) -> RVec<u8> {
    let host = unsafe { &*(host_ptr as *const FakeHost) };
    let parsed: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
    let method = parsed.get("call").and_then(Value::as_str).unwrap_or("");
    let response = match method {
        "registerTool" | "registerCommand" | "registerMessageRenderer" | "on" | "registerFlag" => {
            json!({ "ok": true })
        }
        "ctx.cwd" => json!({ "ok": host.cwd.to_string_lossy() }),
        "getAllTools" => {
            json!({ "ok": host.tools.iter().map(|name| json!({"name": name})).collect::<Vec<_>>() })
        }
        "ctx.sessionFile" => match host
            .session_file
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            Some(info) => json!({ "ok": info }),
            None => json!({ "error": { "message": "no authoritative session" } }),
        },
        "ctx.model" => json!({ "ok": host.model }),
        "ctx.isProjectTrusted" => json!({
            "ok": host
                .project_trusted
                .load(std::sync::atomic::Ordering::SeqCst)
        }),
        "approveToolCall" => json!({ "ok": { "block": false } }),
        "toolUpdate" => json!({ "ok": true }),
        "sendMessage" => {
            SENT_MESSAGES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(parsed["args"]["message"].clone());
            json!({ "ok": true })
        }
        "ui.setWidget" => json!({ "ok": true }),
        _ => json!({ "error": { "kind": "unknownMethod", "message": method } }),
    };
    RVec::from(serde_json::to_vec(&response).unwrap_or_default())
}

struct Sandbox {
    root: PathBuf,
    project: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let root =
            std::env::temp_dir().join(format!("rpi-sub-v1103-{}-{nonce}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("proj");
        let agent_dir = root.join("agent");
        std::fs::create_dir_all(project.join(".rpi")).unwrap();
        std::fs::create_dir_all(agent_dir.join("extensions").join("subagent")).unwrap();
        std::fs::write(
            agent_dir
                .join("extensions")
                .join("subagent")
                .join("config.json"),
            r#"{"asyncByDefault": false}"#,
        )
        .unwrap();
        rpi_test_env::remove_var("RPI_SUBAGENT_DEPTH");
        rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
        rpi_test_env::set_var("RPI_SUBAGENT_RPI_BINARY", fixed_child_binary());
        rpi_test_env::set_var(
            "RPI_SUBAGENT_EXTENSION_PATH",
            "/opt/rpi-ext/librpi_ext_subagents.so",
        );
        // TE51 P0-3: the fixed child writes its session file at startup, so
        // an interrupted run has a persisted child session to resume from.
        rpi_test_env::set_var("RPI_E2E_WRITE_SESSION", "1");
        let dump = root.join("dumps");
        std::fs::create_dir_all(&dump).unwrap();
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        Self { root, project }
    }
}

fn fixed_child_binary() -> String {
    if let Ok(path) = std::env::var("CARGO_BIN_EXE_rpi-subagents-fixed-child") {
        return path;
    }
    let target_dir = std::env::var("CARGO_TARGET_DIR")
        .unwrap_or_else(|_| format!("{}/../../target", env!("CARGO_MANIFEST_DIR")));
    format!("{target_dir}/debug/rpi-subagents-fixed-child")
}

fn execute(params: Value) -> Value {
    rpi_ext_subagents::execute_for_test(&params)
}

/// Live fixed-child pids spawned by THIS test process (direct children whose
/// cmdline names the fixed child; the real child would be `rpi --mode json
/// -p`). Scoped to our own children so a concurrently running test binary
/// cannot make the "no child left" assertions flake.
fn fixed_child_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return pids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...` — comm may contain spaces/parens.
        let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next() else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|f| f.parse::<u32>().ok()) else {
            continue;
        };
        if ppid != me || state.starts_with('Z') {
            continue;
        }
        let Ok(cmdline) = std::fs::read_to_string(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.contains("rpi-subagents-fixed-child") {
            pids.push(pid);
        }
    }
    pids
}

fn spawn_count(dump: &Path) -> usize {
    std::fs::read_to_string(dump.join("spawns.txt"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

fn wait_until(description: &str, budget: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            eprintln!("timeout waiting for {description}");
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn read_status(status_file: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(status_file).unwrap_or_default())
        .unwrap_or(Value::Null)
}

fn text_of(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

/// The host-side run card over the render protocol: `(text, fg)` rows.
fn card_lines(result: &Value, call_args: &Value, options: &Value) -> Vec<(String, String)> {
    let tree = rpi_ext_subagents::render_tool_for_test("toolResult", call_args, result, options);
    tree["children"]
        .as_array()
        .map(|children| {
            children
                .iter()
                .map(|node| {
                    (
                        node["props"]["text"].as_str().unwrap_or("").to_string(),
                        node["props"]["fg"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Start one background run whose child sleeps for `slow_ms`.
fn start_slow_run(sandbox: &Sandbox, name: &str, slow_ms: u32, body: Value) -> (String, String) {
    let dump = sandbox.root.join("dumps").join(name);
    let _ = std::fs::remove_dir_all(&dump);
    std::fs::create_dir_all(&dump).unwrap();
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "slow");
    rpi_test_env::set_var("RPI_E2E_SLOW_MS", slow_ms.to_string());
    rpi_test_env::remove_var("RPI_E2E_SLOW_INDICES");
    let mut params = body;
    params["async"] = json!(true);
    params["timeoutMs"] = json!(120_000);
    params["artifacts"] = json!(false);
    let result = execute(params);
    assert_eq!(result["isError"], Value::Bool(false), "receipt: {result}");
    let run_id = result["details"]["runId"].as_str().unwrap().to_string();
    let status_file = result["details"]["statusFile"]
        .as_str()
        .unwrap()
        .to_string();
    // Let the child spawn so the scenario hits a running child.
    assert!(
        wait_until("the child to spawn", Duration::from_secs(10), || {
            !fixed_child_pids().is_empty()
        }),
        "no child spawned for {run_id}"
    );
    (run_id, status_file)
}

#[test]
fn e2e_stop_and_interrupt_fix() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    let sandbox = Sandbox::new();
    let host = Arc::new(FakeHost {
        cwd: sandbox.project.clone(),
        model: json!({ "provider": "faux", "id": "faux-1" }),
        tools: builtin_host_tools(),
        session_file: Mutex::new(None),
        project_trusted: std::sync::atomic::AtomicBool::new(true),
    });
    let response = rpi_ext_subagents::install_for_test(
        RpiHostCalls {
            call: fake_host_call,
        },
        Arc::into_raw(host.clone()) as PluginCookie,
    );
    assert_eq!(response.get("ok"), Some(&Value::Bool(true)), "{response}");

    // ---- Scenario 1 (FR-A/FR-C): id-less stop, then a real stop ---------
    let (run_id, status_file) = start_slow_run(
        &sandbox,
        "stop-single",
        30_000,
        json!({ "agent": "scout", "task": "slow single run" }),
    );
    let anchor = "action \"stop\" requires the background run id (use { id }).";
    let idless = execute(json!({ "action": "stop" }));
    assert_eq!(idless["isError"], Value::Bool(true), "{idless}");
    let idless_text = text_of(&idless);
    assert!(idless_text.starts_with(anchor), "{idless_text}");
    assert!(
        idless_text.contains(&format!(
            "Active background runs in this session: {run_id}."
        )),
        "the id-less error must name the active run: {idless_text}"
    );
    // The card shows the terminal error — no spinner (the 2026-11-29 defect).
    let lines = card_lines(&idless, &json!({ "action": "stop" }), &json!({}));
    assert_eq!(
        lines[0],
        (format!("✗ subagent · {idless_text}"), "error".to_string()),
        "{lines:?}"
    );
    assert!(
        lines[0].0.starts_with(&format!("✗ subagent · {anchor}")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|(text, _)| text.contains("running")),
        "{lines:?}"
    );
    let expanded = card_lines(
        &idless,
        &json!({ "action": "stop" }),
        &json!({ "expanded": true }),
    );
    assert!(
        expanded
            .iter()
            .any(|(text, fg)| text == &idless_text && fg == "toolOutput"),
        "{expanded:?}"
    );
    // The id-less call signalled nothing: the child is still running.
    assert!(
        !read_status(&status_file)["state"].eq(&json!("stopped")),
        "{}",
        read_status(&status_file)
    );
    assert!(
        !fixed_child_pids().is_empty(),
        "the child must survive an id-less stop"
    );
    // The real stop answers with the terminal snapshot, not the
    // "Stop requested…" fallback (R5.3.1), within the cooperative budget.
    let started = Instant::now();
    let stop = execute(json!({ "action": "stop", "id": run_id }));
    let stop_elapsed = started.elapsed();
    assert_eq!(stop["isError"], Value::Bool(false), "{stop}");
    assert_eq!(
        text_of(&stop),
        format!("Background run {run_id} stopped: state=stopped"),
        "{}",
        text_of(&stop)
    );
    eprintln!("[scenario 1] stop returned after {stop_elapsed:?}");
    assert!(
        stop_elapsed < Duration::from_secs(1),
        "stop must return on the cooperative path within 1 s: {stop_elapsed:?}"
    );
    assert!(
        wait_until(
            "the stopped child to vanish",
            Duration::from_secs(3),
            || { fixed_child_pids().is_empty() }
        ),
        "children after stop: {:?}",
        fixed_child_pids()
    );
    let status = read_status(&status_file);
    assert_eq!(status["state"], json!("stopped"), "{status}");
    assert_eq!(status["steps"][0]["status"], json!("stopped"), "{status}");
    assert_eq!(status["stopped"], json!(true), "{status}");
    let lines = card_lines(
        &stop,
        &json!({ "action": "stop", "id": run_id }),
        &json!({}),
    );
    assert_eq!(
        lines[0],
        (
            format!("✓ subagent · Background run {run_id} stopped: state=stopped"),
            "success".to_string()
        ),
        "{lines:?}"
    );
    // A second stop on the terminal run is invalid_state (existing rule) and
    // renders as a terminal error too.
    let again = execute(json!({ "action": "stop", "id": run_id }));
    assert_eq!(again["isError"], Value::Bool(true), "{again}");
    assert!(
        text_of(&again).starts_with("invalid_state:"),
        "{}",
        text_of(&again)
    );
    let lines = card_lines(
        &again,
        &json!({ "action": "stop", "id": run_id }),
        &json!({}),
    );
    assert_eq!(lines[0].1, "error", "{lines:?}");
    assert!(
        lines[0].0.starts_with("✗ subagent · invalid_state:"),
        "{lines:?}"
    );

    // ---- Scenario 2 (FR-D): interrupt pauses the run; resume continues --
    let (run_id, status_file) = start_slow_run(
        &sandbox,
        "interrupt-single",
        30_000,
        json!({ "agent": "scout", "task": "slow run to interrupt" }),
    );
    // An id-less interrupt is rejected with the same hint and changes nothing.
    let idless = execute(json!({ "action": "interrupt" }));
    assert_eq!(idless["isError"], Value::Bool(true), "{idless}");
    assert!(
        text_of(&idless)
            .starts_with("action \"interrupt\" requires the background run id (use { id })."),
        "{}",
        text_of(&idless)
    );
    assert!(
        !fixed_child_pids().is_empty(),
        "id-less interrupt must not signal"
    );
    let started = Instant::now();
    let interrupt = execute(json!({ "action": "interrupt", "id": run_id }));
    let interrupt_elapsed = started.elapsed();
    assert_eq!(interrupt["isError"], Value::Bool(false), "{interrupt}");
    assert_eq!(
        text_of(&interrupt),
        format!("Background run {run_id} interrupted: state=paused"),
        "{}",
        text_of(&interrupt)
    );
    eprintln!("[scenario 2] interrupt returned after {interrupt_elapsed:?}");
    // Hard-settle bound: the ladder is TERM → 3 s → KILL.
    assert!(
        interrupt_elapsed < Duration::from_secs(4),
        "interrupt must settle within the 3 s hard deadline: {interrupt_elapsed:?}"
    );
    assert!(
        wait_until(
            "the interrupted child to vanish",
            Duration::from_secs(3),
            || { fixed_child_pids().is_empty() }
        ),
        "children after interrupt: {:?}",
        fixed_child_pids()
    );
    // The run task settles the document as paused.
    assert!(
        wait_until("the paused step to settle", Duration::from_secs(10), || {
            read_status(&status_file)["steps"][0]["status"] == json!("paused")
        }),
        "{}",
        serde_json::to_string_pretty(&read_status(&status_file)).unwrap()
    );
    let status = read_status(&status_file);
    assert_eq!(status["state"], json!("paused"), "{status}");
    assert_eq!(status["interrupted"], json!(true), "{status}");
    let step = &status["steps"][0];
    assert_eq!(step["status"], json!("paused"), "{status}");
    assert_eq!(step["terminal"], json!("paused"), "{status}");
    assert_eq!(step["interrupted"], json!(true), "{status}");
    assert_eq!(step["exitCode"], json!(0), "{status}");
    assert!(step.get("error").is_none(), "{status}");
    assert!(
        status.get("stopped").is_none(),
        "paused is not stopped: {status}"
    );
    assert!(step.get("stopped").is_none(), "{status}");
    assert!(status.get("stoppedReason").is_none(), "{status}");
    assert!(
        step["sessionFile"]
            .as_str()
            .is_some_and(|p| p.ends_with(".jsonl")),
        "{status}"
    );
    // status lists the paused run; the card for `status` is a terminal success.
    let listing = execute(json!({ "action": "status" }));
    assert_eq!(listing["isError"], Value::Bool(false), "{listing}");
    let listing_text = text_of(&listing);
    assert!(
        listing_text.contains(&format!("- {run_id} mode=single state=paused")),
        "{listing_text}"
    );
    let lines = card_lines(&listing, &json!({ "action": "status" }), &json!({}));
    assert_eq!(lines[0].1, "success", "{lines:?}");
    assert!(
        lines[0]
            .0
            .starts_with("✓ subagent · Foreground runs (this session):"),
        "{lines:?}"
    );
    let expanded = card_lines(
        &listing,
        &json!({ "action": "status" }),
        &json!({ "expanded": true }),
    );
    assert!(
        expanded.iter().any(|(text, fg)| text
            .contains(&format!("- {run_id} mode=single state=paused"))
            && fg == "toolOutput"),
        "{expanded:?}"
    );
    // A stop on the paused run is refused by the existing invalid_state rule
    // (stop only supports running runs; paused runs resume or stay).
    let stop_paused = execute(json!({ "action": "stop", "id": run_id }));
    assert_eq!(stop_paused["isError"], Value::Bool(true), "{stop_paused}");
    assert!(
        text_of(&stop_paused).contains("is paused; stop only supports running async runs"),
        "{}",
        text_of(&stop_paused)
    );
    // The completion notice for the pause reached the parent session (sent
    // by the run task once the child exit is settled; the status document
    // flips to `paused` at the interrupt moment, so wait for the notice).
    assert!(
        wait_until(
            "the paused completion notice",
            Duration::from_secs(10),
            || {
                sent_messages().iter().any(|m| {
                    m["customType"] == json!("subagent-notify")
                        && m["content"].as_str().unwrap_or("").contains(&run_id)
                })
            }
        ),
        "notices: {:?}",
        sent_messages()
            .iter()
            .map(|m| m["content"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>()
    );
    let paused_notice = sent_messages()
        .into_iter()
        .find(|m| {
            m["customType"] == json!("subagent-notify")
                && m["content"].as_str().unwrap_or("").contains(&run_id)
        })
        .unwrap_or(Value::Null);
    let notice_text = paused_notice["content"].as_str().unwrap_or("").to_string();
    eprintln!("[scenario 2] paused notify: {notice_text}");
    assert!(
        notice_text.contains("Interrupted. Waiting for explicit next action."),
        "{notice_text}"
    );
    // resume revives the paused run from its persisted child session.
    rpi_test_env::set_var("RPI_E2E_MODE", "ok");
    rpi_test_env::remove_var("RPI_E2E_SLOW_MS");
    let resumed = execute(json!({
        "action": "resume",
        "id": run_id,
        "task": "continue the interrupted run"
    }));
    assert_eq!(
        resumed["isError"],
        Value::Bool(false),
        "resume of the paused run must be accepted: {resumed}"
    );
    let resumed_id = resumed["details"]["runId"].as_str().unwrap().to_string();
    assert_ne!(resumed_id, run_id, "resume starts a new run id: {resumed}");
    let waited = rpi_ext_subagents::execute_tool_for_test(
        "subagent_wait",
        &json!({ "id": resumed_id, "timeoutMs": 60_000 }),
    );
    assert_eq!(waited["isError"], Value::Bool(false), "{waited}");
    assert_eq!(
        waited["details"]["runs"][0]["state"],
        json!("complete"),
        "{waited}"
    );
    // The paused run stays paused (resume never rewrites it).
    assert_eq!(read_status(&status_file)["state"], json!("paused"));

    // ---- Scenario 2b (FR-D): interrupt right after the receipt -----------
    // No spawn wait: the interrupt may land before the first spawn (the
    // runner pauses without launching) or just after it (the ladder kills
    // the child); either way the run settles paused with no child left.
    let dump = sandbox.root.join("dumps").join("interrupt-immediate");
    let _ = std::fs::remove_dir_all(&dump);
    std::fs::create_dir_all(&dump).unwrap();
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "slow");
    rpi_test_env::set_var("RPI_E2E_SLOW_MS", "30000");
    let receipt = execute(
        json!({ "agent": "scout", "task": "immediate interrupt", "async": true, "artifacts": false }),
    );
    assert_eq!(receipt["isError"], Value::Bool(false), "{receipt}");
    let run_id = receipt["details"]["runId"].as_str().unwrap().to_string();
    let status_file = receipt["details"]["statusFile"]
        .as_str()
        .unwrap()
        .to_string();
    let interrupt = execute(json!({ "action": "interrupt", "id": run_id }));
    assert_eq!(interrupt["isError"], Value::Bool(false), "{interrupt}");
    assert_eq!(
        text_of(&interrupt),
        format!("Background run {run_id} interrupted: state=paused"),
        "{}",
        text_of(&interrupt)
    );
    assert!(
        wait_until(
            "the immediately interrupted run to settle",
            Duration::from_secs(10),
            || {
                let status = read_status(&status_file);
                status["state"] == json!("paused")
                    && status["steps"][0]["status"] == json!("paused")
            }
        ),
        "{}",
        serde_json::to_string_pretty(&read_status(&status_file)).unwrap()
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        wait_until(
            "no child after the immediate interrupt",
            Duration::from_secs(3),
            || { fixed_child_pids().is_empty() }
        ),
        "{:?}",
        fixed_child_pids()
    );
    assert!(spawn_count(&dump) <= 1, "{:?}", spawn_count(&dump));

    // ---- Scenario 3 (FR-D, chain): no further child after an interrupt --
    let (run_id, status_file) = start_slow_run(
        &sandbox,
        "interrupt-chain",
        30_000,
        json!({
            "steps": [
                { "agent": "scout", "task": "first slow step" },
                { "agent": "worker", "task": "second step must not launch" }
            ]
        }),
    );
    let dump = sandbox.root.join("dumps").join("interrupt-chain");
    let interrupt = execute(json!({ "action": "interrupt", "id": run_id }));
    assert_eq!(interrupt["isError"], Value::Bool(false), "{interrupt}");
    assert!(
        wait_until(
            "the chain to settle paused",
            Duration::from_secs(10),
            || {
                let status = read_status(&status_file);
                status["state"] == json!("paused")
                    && status["steps"][0]["status"] == json!("paused")
                    && status["steps"][1]["status"] == json!("paused")
            }
        ),
        "{}",
        serde_json::to_string_pretty(&read_status(&status_file)).unwrap()
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        spawn_count(&dump),
        1,
        "the second chain child must not launch after the interrupt"
    );
    assert!(fixed_child_pids().is_empty(), "{:?}", fixed_child_pids());
    let status = read_status(&status_file);
    assert_eq!(status["interrupted"], json!(true), "{status}");
    assert_eq!(status["steps"][1]["interrupted"], json!(true), "{status}");
    assert!(status.get("stopped").is_none(), "{status}");

    // ---- Scenario 4 (FR-D, tasks): queued children stay unlaunched ------
    let (run_id, status_file) = start_slow_run(
        &sandbox,
        "interrupt-tasks",
        30_000,
        json!({
            "tasks": [
                { "key": "a", "agent": "scout", "task": "running child" },
                { "key": "b", "agent": "worker", "task": "queued child 1" },
                { "key": "c", "agent": "worker", "task": "queued child 2" }
            ],
            "concurrency": 1
        }),
    );
    let dump = sandbox.root.join("dumps").join("interrupt-tasks");
    let interrupt = execute(json!({ "action": "interrupt", "id": run_id }));
    assert_eq!(interrupt["isError"], Value::Bool(false), "{interrupt}");
    assert!(
        wait_until(
            "the batch to settle paused",
            Duration::from_secs(10),
            || {
                let status = read_status(&status_file);
                status["state"] == json!("paused")
                    && status["steps"].as_array().is_some_and(|steps| {
                        steps.iter().all(|step| step["status"] == json!("paused"))
                    })
            }
        ),
        "{}",
        serde_json::to_string_pretty(&read_status(&status_file)).unwrap()
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        spawn_count(&dump),
        1,
        "queued tasks must not launch after the interrupt"
    );
    assert!(fixed_child_pids().is_empty(), "{:?}", fixed_child_pids());

    // ---- Scenario 5 (FR-E): a detached foreground child is locatable ----
    // Same watcher as the #55 scenario: drop a blocking need_decision ask
    // into THIS run's new supervisor channel so the blocking foreground run
    // detaches (receipt) and continues in the background.
    rpi_test_env::set_var("RPI_E2E_MODE", "slow");
    rpi_test_env::set_var("RPI_E2E_SLOW_MS", "20000");
    let dump = sandbox.root.join("dumps").join("detach");
    let _ = std::fs::remove_dir_all(&dump);
    std::fs::create_dir_all(&dump).unwrap();
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    let root = rpi_ext_subagents::test_support::supervisor_channels_root();
    let existing: std::collections::HashSet<String> = std::fs::read_dir(&root)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|name| name.ends_with("-scout-0"))
                .collect()
        })
        .unwrap_or_default();
    let ask_writer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with("-scout-0") || existing.contains(&name) {
                    continue;
                }
                let requests = entry.path().join("requests");
                if !requests.is_dir() {
                    continue;
                }
                let _ = std::fs::write(
                    requests.join("req-v1103.json"),
                    json!({
                        "type": "subagent.supervisor.request",
                        "id": "req-v1103",
                        "createdAt": "2026-11-29T00:00:01.000Z",
                        "reason": "need_decision",
                        "message": "Subagent needs a decision\nRun: v1103\nAgent: scout\nChild index: 0\n\nShip or hold?",
                        "orchestratorSessionId": "",
                        "runId": "v1103",
                        "agent": "scout",
                        "childIndex": 0,
                    })
                    .to_string(),
                );
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    });
    let result = execute(json!({
        "agent": "scout",
        "task": "slow run that asks",
        "timeoutMs": 120_000,
        "artifacts": false
    }));
    assert!(ask_writer.join().unwrap(), "watcher found the channel");
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let receipt = text_of(&result);
    assert!(
        receipt.contains("Detached for intercom coordination"),
        "{receipt}"
    );
    let detached_run_id = receipt
        .split("run ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or("")
        .to_string();
    assert!(
        !detached_run_id.is_empty(),
        "run id in the receipt: {receipt}"
    );
    assert!(
        !fixed_child_pids().is_empty(),
        "the detached child keeps running"
    );
    // `status` lists the detached run as a background run.
    let listing = execute(json!({ "action": "status" }));
    let listing_text = text_of(&listing);
    assert!(
        listing_text.contains(&format!(
            "- {detached_run_id} mode=single state=running detached"
        )),
        "status must locate the detached child: {listing_text}"
    );
    // `stop` by id reaches the detached child and settles it stopped.
    let started = Instant::now();
    let stop = execute(json!({ "action": "stop", "id": detached_run_id }));
    let stop_elapsed = started.elapsed();
    assert_eq!(stop["isError"], Value::Bool(false), "{stop}");
    assert_eq!(
        text_of(&stop),
        format!("Background run {detached_run_id} stopped: state=stopped"),
        "{}",
        text_of(&stop)
    );
    eprintln!("[scenario 5] detached stop returned after {stop_elapsed:?}");
    assert!(
        wait_until(
            "the detached child to vanish",
            Duration::from_secs(3),
            || { fixed_child_pids().is_empty() }
        ),
        "children after detached stop: {:?}",
        fixed_child_pids()
    );

    // Final sweep: nothing left running.
    assert!(
        wait_until("a quiet process table", Duration::from_secs(5), || {
            fixed_child_pids().is_empty()
        }),
        "no residual children at end"
    );
    let _ = std::fs::remove_dir_all(&sandbox.root);
    // Resume runs inherit scout's `output: context.md`; the run-id suffix
    // lands them in the crate directory (same residue as e2e_fixed_script).
    if let Ok(entries) = std::fs::read_dir(env!("CARGO_MANIFEST_DIR")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("context.") && name.ends_with(".md") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}
