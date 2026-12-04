//! E2E with a fixed child script (design §5.3): the in-process plugin drives a
//! `rpi --mode json -p`-shaped child end to end — spawn contract (argv/env),
//! event parsing, artifacts, fork, depth blocking, timeout ladder and process
//! reclamation. One `#[test]` per binary: the plugin state is a OnceLock and
//! the scenarios share the process environment.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use abi_stable::std_types::RVec;
use rpi_ext_host::native::{PluginCookie, RpiHostCalls};
use serde_json::{Value, json};

struct FakeHost {
    cwd: PathBuf,
    model: Value,
    /// Host tool names served by `getAllTools` (TE18 FR-C pre-spawn gate):
    /// the builtin set plus the supervisor client the plugin registers in
    /// the parent session (`contact_supervisor`, the `intercom` alias).
    tools: Vec<String>,
    /// Authoritative `ctx.sessionFile` answer (V13-02): `Some` = served as
    /// `{"path", "id"}`, `None` = host call error (fallback path). Scenario
    /// 3 and the FR-D dual-instance scenario set it before forking.
    session_file: std::sync::Mutex<Option<Value>>,
    /// `ctx.isProjectTrusted` (#2570): the parent project-trust decision the
    /// launch contract forwards as `--no-approve` when untrusted.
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

/// TE09: host-call observation sinks — `toolUpdate` partial frames and
/// `sendMessage` custom messages, collected for the streaming/notify
/// assertions (static because the host trampoline is a plain extern "C" fn).
static TOOL_UPDATES: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
static SENT_MESSAGES: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
/// Full `sendMessage` call args (message + options) — the triggerTurn
/// assertion needs the options half the message-only sink drops.
static SENT_MESSAGE_CALLS: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());
/// TE11 FR-C: `ui.setWidget` call args — the fleet strip's push/remove
/// assertions (content `null` = removal).
static SET_WIDGET_CALLS: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

fn take_tool_updates() -> Vec<Value> {
    TOOL_UPDATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

fn take_sent_messages() -> Vec<Value> {
    SENT_MESSAGES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

fn take_sent_message_calls() -> Vec<Value> {
    SENT_MESSAGE_CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

fn take_set_widget_calls() -> Vec<Value> {
    SET_WIDGET_CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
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
        // V19-03 S13: the fake host has no permission handlers, so the
        // logical workflow-child launch is allowed unchanged.
        "approveToolCall" => json!({ "ok": { "block": false } }),
        "toolUpdate" => {
            TOOL_UPDATES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(parsed["args"].clone());
            json!({ "ok": true })
        }
        "sendMessage" => {
            SENT_MESSAGES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(parsed["args"]["message"].clone());
            SENT_MESSAGE_CALLS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(parsed["args"].clone());
            json!({ "ok": true })
        }
        "ui.setWidget" => {
            SET_WIDGET_CALLS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(parsed["args"].clone());
            json!({ "ok": true })
        }
        _ => json!({ "error": { "kind": "unknownMethod", "message": method } }),
    };
    RVec::from(serde_json::to_vec(&response).unwrap_or_default())
}

struct Sandbox {
    root: PathBuf,
    project: PathBuf,
    dump_root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("rpi-sub-e2e-{}-{nonce}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("proj");
        let agent_dir = root.join("agent");
        let dump_root = root.join("dumps");
        std::fs::create_dir_all(project.join(".rpi")).unwrap();
        std::fs::create_dir_all(&agent_dir).unwrap();
        // TE05: asyncByDefault defaults to true (upstream parity), which
        // would flip every P0 scenario to background mode — pin the P0
        // foreground semantics in the sandbox config; async gets its own
        // scenarios below.
        std::fs::create_dir_all(agent_dir.join("extensions").join("subagent")).unwrap();
        std::fs::write(
            agent_dir
                .join("extensions")
                .join("subagent")
                .join("config.json"),
            r#"{"asyncByDefault": false}"#,
        )
        .unwrap();
        // TE14: fallback-chain fixture agent (R7.1.2.3 replay guard). The
        // built-in agents declare no fallbackModels, so the guard needs a
        // user-scope agent to exercise a real second candidate.
        std::fs::create_dir_all(agent_dir.join("agents")).unwrap();
        std::fs::write(
            agent_dir.join("agents").join("fallbacker.md"),
            "---\nname: fallbacker\ndescription: TE14 fallback replay guard fixture\nmodel: faux/primary\ntools: read\n---\n\nYou are a fallback fixture agent. Reply briefly.\n",
        )
        .unwrap();
        // TE18 fixtures: excludeTools argv face (R7.1.4.2) and the pre-spawn
        // tool-face gate failure (R7.1.4.3 — web_search is not served by the
        // FakeHost's getAllTools).
        std::fs::write(
            agent_dir.join("agents").join("excluder.md"),
            "---\nname: excluder\ndescription: TE18 excludeTools fixture\ntools: read, bash\nexcludeTools: bash\n---\n\nYou narrow your own tool face.\n",
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("agents").join("gater.md"),
            "---\nname: gater\ndescription: TE18 tool-face gate fixture\ntools: read, web_search\n---\n\nYou need a tool the host does not serve.\n",
        )
        .unwrap();
        std::fs::create_dir_all(&dump_root).unwrap();
        rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent_dir);
        rpi_test_env::set_var("RPI_SUBAGENT_RPI_BINARY", fixed_child_binary());
        rpi_test_env::set_var(
            "RPI_SUBAGENT_EXTENSION_PATH",
            "/opt/rpi-ext/librpi_ext_subagents.so",
        );
        let _ = &agent_dir;
        Self {
            root,
            project,
            dump_root,
        }
    }

    fn dump(&self, name: &str) -> PathBuf {
        let dir = self.dump_root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        // (The TE19-era RPI_MODEL_EXCLUSIONS_PATH per-scenario isolation went
        // away with the #2270 fallback removal at v0.70 / TE39 W-R1 — there
        // is no exclusion store to isolate.)
        dir
    }
}

/// Locate the fixed-child helper binary (cargo exposes CARGO_BIN_EXE_* to
/// test processes at runtime; fall back to the default target layout).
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

fn wait_for_process_exit(pid: u32) -> bool {
    for _ in 0..100 {
        if !Path::new(&format!("/proc/{pid}")).exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    false
}

fn assert_no_rpi_subagent_children() -> bool {
    // Best-effort: any fixed-child process of THIS test process still alive?
    // Scoped to our own children (PPid == this pid): the workspace suite runs
    // the other e2e binaries concurrently and their fixed children are not
    // ours to reclaim (a system-wide scan produced a false positive under
    // the full parallel suite — V110-04 final gates).
    let me = std::process::id().to_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(cmdline) = std::fs::read_to_string(entry.path().join("cmdline")) else {
            continue;
        };
        if !cmdline.contains("rpi-subagents-fixed-child") {
            continue;
        }
        let parent_is_me = std::fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|stat| stat.rsplit_once(')').map(|(_, rest)| rest.to_string()))
            .and_then(|rest| {
                rest.split_whitespace()
                    .nth(1)
                    .and_then(|ppid| ppid.parse::<u32>().ok())
            })
            .is_some_and(|ppid| ppid.to_string() == me);
        if parent_is_me {
            return false;
        }
    }
    true
}

#[test]
fn e2e_fixed_child_full_pipeline() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    // Hermetic against an ambient parent-session env (the suite itself may
    // run inside a subagent): the launcher derives the child depth from
    // `RPI_SUBAGENT_DEPTH`, so an inherited value would make the env dump
    // below assert depth 2. Single-test binary — the process env is
    // contained.
    rpi_test_env::remove_var("RPI_SUBAGENT_DEPTH");
    let sandbox = Sandbox::new();
    let host = Arc::new(FakeHost {
        cwd: sandbox.project.clone(),
        model: json!({ "provider": "faux", "id": "faux-1" }),
        tools: builtin_host_tools(),
        session_file: std::sync::Mutex::new(None),
        project_trusted: std::sync::atomic::AtomicBool::new(true),
    });
    let response = rpi_ext_subagents::install_for_test(
        RpiHostCalls {
            call: fake_host_call,
        },
        Arc::into_raw(host.clone()) as PluginCookie,
    );
    assert_eq!(response.get("ok"), Some(&Value::Bool(true)), "{response}");

    // ---- Scenario 1: plain foreground run (scout) ----------------------
    let dump = sandbox.dump("ok");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "ok");
    let result =
        execute(json!({ "agent": "scout", "task": "map the codebase", "timeoutMs": 30000 }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, "Fixed child result: analysis complete");
    let run_id = result["details"]["runId"].as_str().unwrap().to_string();
    assert_eq!(run_id.len(), 8, "{run_id}");
    let single = &result["details"]["results"][0];
    assert_eq!(single["agent"], "scout");
    assert_eq!(single["exitCode"], 0);
    assert_eq!(single["task"], "[prompt redacted]");
    assert_eq!(single["context"], "fresh");
    assert_eq!(single["usage"]["input"], 100);
    assert_eq!(single["usage"]["cost"], 0.42);
    assert_eq!(single["model"], "faux/fixed-1");
    assert_eq!(result["details"]["timeoutMs"], 30000);

    // argv dump: launch contract for a fresh scout run.
    let argv = std::fs::read_to_string(dump.join("argv.txt")).unwrap();
    let argv_lines: Vec<&str> = argv.lines().skip(1).collect(); // argv[0] is the program
    let find_flag = |flag: &str| argv_lines.iter().position(|a| *a == flag);
    assert_eq!(argv_lines[0], "--mode");
    assert_eq!(argv_lines[1], "json");
    assert_eq!(argv_lines[2], "-p");
    let session_dir_pos = find_flag("--session-dir").expect("fresh uses --session-dir");
    assert!(argv_lines[session_dir_pos + 1].ends_with("/run-0"));
    // scout: thinking low, model inherited from the session (faux/1).
    let model_pos = find_flag("--model").expect("model inherited");
    assert_eq!(argv_lines[model_pos + 1], "faux/faux-1:low");
    // tools allowlist is the scout frontmatter list, single comma flag;
    // TE05: intercomBridge (default always) keeps contact_supervisor
    // (FR-P1-10 applyIntercomBridgeToAgent); upstream v0.83 removed the
    // stale generic `intercom` entry from the builtin assets.
    let tools_pos = find_flag("--tools").expect("scout declares tools");
    assert_eq!(
        argv_lines[tools_pos + 1],
        "read,grep,find,ls,bash,write,contact_supervisor"
    );
    // context files inherited (no --no-context-files), skills not (--no-skills).
    assert!(find_flag("--no-context-files").is_none());
    assert!(find_flag("--no-skills").is_some());
    // system prompt temp file with the active_agent tag + boundary block.
    assert!(
        find_flag("--system-prompt").is_some(),
        "replace mode uses --system-prompt"
    );
    // The temp file is cleaned up after the run; the child snapshots it.
    let prompt = std::fs::read_to_string(dump.join("prompt.md")).unwrap();
    assert!(prompt.starts_with("<active_agent name=\"scout\"/>\n\n"));
    assert!(prompt.contains("You are a child subagent, not the parent orchestrator."));
    assert!(
        prompt.contains("You are a scouting subagent running inside"),
        "{prompt}"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_to_string(dump.join("prompt.mode"))
            .unwrap()
            .trim(),
        "600"
    );
    // self extension injected; no --no-extensions (scout declares none).
    let extension_positions: Vec<usize> = argv_lines
        .iter()
        .enumerate()
        .filter(|(_, a)| **a == "--extension")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(extension_positions.len(), 1);
    assert_eq!(
        argv_lines[extension_positions[0] + 1],
        "/opt/rpi-ext/librpi_ext_subagents.so"
    );
    assert!(find_flag("--no-extensions").is_none());
    // task text rides argv under the 8000-char limit.
    assert!(
        argv_lines
            .last()
            .unwrap()
            .starts_with("Task: map the codebase")
    );

    // env dump: the child-side contract.
    let env_text = std::fs::read_to_string(dump.join("env.txt")).unwrap();
    for expected in [
        "RPI_SUBAGENT_CHILD=1",
        "RPI_SUBAGENT_FANOUT_CHILD=0",
        "RPI_SUBAGENT_DEPTH=1",
        "RPI_SUBAGENT_MAX_DEPTH=2",
        "RPI_SUBAGENT_INHERIT_PROJECT_CONTEXT=1",
        "RPI_SUBAGENT_INHERIT_SKILLS=0",
        "RPI_SUBAGENT_CHILD_AGENT=scout",
        "RPI_SUBAGENT_CHILD_INDEX=0",
        "MCP_DIRECT_TOOLS=__none__",
    ] {
        assert!(
            env_text.contains(expected),
            "missing {expected} in:\n{env_text}"
        );
    }
    assert!(env_text.contains(&format!("RPI_SUBAGENT_RUN_ID={run_id}")));
    // TE05: intercomBridge (default always) keeps contact_supervisor in the
    // required list (FR-P1-10); v0.83 removed the stale `intercom` entry.
    assert!(env_text.contains("RPI_SUBAGENT_REQUIRED_TOOLS=[\"read\",\"grep\",\"find\",\"ls\",\"bash\",\"write\",\"contact_supervisor\"]"));

    // artifacts trail (project mode).
    let artifacts_dir = sandbox.project.join(".rpi/subagents/artifacts");
    let base = artifacts_dir.join(format!("{run_id}_scout_0"));
    assert!(
        base.parent()
            .unwrap()
            .join(format!("{run_id}_scout_0_input.md"))
            .exists()
    );
    let output_content = std::fs::read_to_string(
        base.parent()
            .unwrap()
            .join(format!("{run_id}_scout_0_output.md")),
    )
    .unwrap();
    assert_eq!(output_content, "Fixed child result: analysis complete");
    assert!(
        base.parent()
            .unwrap()
            .join(format!("{run_id}_scout_0_transcript.jsonl"))
            .exists()
    );
    // FR-P0-09 fifth artifact: the raw child event stream, on by default
    // (`artifactConfig.includeJsonl !== false`, execution.ts:1517-1519).
    assert!(
        base.parent()
            .unwrap()
            .join(format!("{run_id}_scout_0.jsonl"))
            .exists()
    );
    let meta: Value = serde_json::from_str(
        &std::fs::read_to_string(
            base.parent()
                .unwrap()
                .join(format!("{run_id}_scout_0_meta.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(meta["runId"], run_id.as_str());
    assert_eq!(meta["agent"], "scout");
    assert_eq!(meta["task"], "[prompt redacted]");
    assert_eq!(meta["exitCode"], 0);
    assert_eq!(meta["usage"]["input"], 100);
    assert_eq!(meta["usage"]["cost"], 0.42);
    assert_eq!(meta["model"], "faux/fixed-1");

    // ---- Scenario 1a (TE51 FR-J R2): terminal agent_end without settle ---
    // The child's last event is a non-retrying `agent_end` after a clean
    // final reply and it exits without `agent_settled`; the foreground call
    // must still return that reply instead of hanging.
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-agent-end");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "end on agent_end" }));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "terminal agent_end must settle promptly"
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(result["content"][0]["text"], json!("terminal end reply"));

    // TE51 review P0-2: a child that stays alive after its final answer is
    // SIGTERMed by the terminal-drain ladder. The forced drain after a clean
    // terminal must classify as exit 0 / no signal, with the reply intact.
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-end-stay");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "stay after final reply" }));
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "the drain grace must have elapsed before the child was terminated"
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["content"][0]["text"],
        json!("reply after terminal stay")
    );
    assert_eq!(
        result["details"]["results"][0]["exitCode"],
        json!(0),
        "a forced drain after final success is exit 0: {result}"
    );
    assert!(
        result["details"]["results"][0]["processSignal"].is_null(),
        "the drain signal must not surface as the child's outcome: {result}"
    );

    // A compaction that starts after that terminal event and finishes before
    // exit must not drop or delay the reply.
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-agent-end-compaction");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "compact after final reply" }));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "post-final compaction must settle promptly"
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["content"][0]["text"],
        json!("reply before compaction")
    );

    // A compaction that runs longer than the 1s drain grace must keep the
    // child alive: the runner waits for compaction_end instead of aborting it.
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-agent-end-slow-compaction");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "slow compaction" }));
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(1400),
        "the slow-compaction child must be allowed to finish"
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["content"][0]["text"],
        json!("reply before slow compaction")
    );
    assert!(
        result["details"]["results"][0]["processSignal"].is_null(),
        "compaction must not be terminated: {result}"
    );

    // A retrying compaction cancels the terminal drain; the later final reply
    // must survive instead of being SIGTERMed during the retry gap.
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-agent-end-compaction-retry");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "compaction retry" }));
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(1400),
        "the retry child must be allowed to finish"
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(result["content"][0]["text"], json!("after retry"));
    assert!(
        result["details"]["results"][0]["processSignal"].is_null(),
        "a compaction retry must not be terminated: {result}"
    );

    // Same shape in the background: the run still reaches a terminal state
    // with the reply (no "exited before writing a result").
    rpi_test_env::set_var("RPI_E2E_MODE", "terminal-agent-end");
    let receipt = execute(json!({
        "agent": "scout", "task": "background terminal end", "async": true
    }));
    assert_eq!(receipt["isError"], Value::Bool(false), "{receipt}");
    // The wait returns instead of blocking forever on a child that never
    // reports `agent_settled`.
    let wait = rpi_ext_subagents::execute_tool_for_test(
        "subagent_wait",
        &json!({ "all": true, "timeoutMs": 30000 }),
    );
    assert_eq!(wait["isError"], Value::Bool(false), "{wait}");

    // ---- Scenario 1b: Git routing env is stripped, trust flows to argv ---
    // #2440: GIT_DIR/GIT_WORK_TREE/GIT_CONFIG_KEY_0 set in the parent must
    // not reach the child (the fixed-child dump now includes GIT_*).
    rpi_test_env::set_var("GIT_DIR", "/tmp/parent-git-dir");
    rpi_test_env::set_var("GIT_WORK_TREE", "/tmp/parent-work-tree");
    rpi_test_env::set_var("GIT_CONFIG_KEY_0", "core.hooksPath");
    let dump = sandbox.dump("git-env");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "ok");
    let result = execute(json!({ "agent": "scout", "task": "git env probe", "timeoutMs": 30000 }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let env_text = std::fs::read_to_string(dump.join("env.txt")).unwrap();
    for leaked in ["GIT_DIR=", "GIT_WORK_TREE=", "GIT_CONFIG_KEY_0="] {
        assert!(
            !env_text.contains(leaked),
            "{leaked} leaked into the child:\n{env_text}"
        );
    }
    rpi_test_env::remove_var("GIT_DIR");
    rpi_test_env::remove_var("GIT_WORK_TREE");
    rpi_test_env::remove_var("GIT_CONFIG_KEY_0");

    // #2570: an untrusted parent project passes --no-approve to the child;
    // a trusted parent does not.
    host.project_trusted
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let dump = sandbox.dump("untrusted");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    let result = execute(json!({ "agent": "scout", "task": "trust probe", "timeoutMs": 30000 }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let argv = std::fs::read_to_string(dump.join("argv.txt")).unwrap();
    assert!(
        argv.lines().any(|line| line == "--no-approve"),
        "an untrusted parent must pass --no-approve:\n{argv}"
    );
    host.project_trusted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let dump = sandbox.dump("trusted");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    let result = execute(json!({ "agent": "scout", "task": "trust probe", "timeoutMs": 30000 }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let argv = std::fs::read_to_string(dump.join("argv.txt")).unwrap();
    assert!(
        argv.lines().all(|line| line != "--no-approve"),
        "a trusted parent must not pass --no-approve:\n{argv}"
    );

    // ---- Scenario 2: fork unavailable degrades to fresh (ADR-0026) ------
    // G2 (TE18 FR-G): previously fail-fast asserting "Forked subagent
    // context requires a persisted parent session." — ADR-0026 (upstream
    // #1137) degraded every fork-unusable path to fresh with a warning;
    // explicit `context: "fork"` included (user decision 2026-09-08).
    let result = execute(
        json!({ "agent": "worker", "task": "t", "context": "fork", "timeoutMs": 5000, "artifacts": false }),
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let single = &result["details"]["results"][0];
    assert_eq!(
        single["context"], "fresh",
        "context reflects the degraded mode"
    );
    assert_eq!(single["exitCode"], 0);

    // ---- Scenario 2b: fresh run records its host-assigned session -------
    // TE51 review P0-3: a fresh child gets its session file from the child
    // host under the derived per-run root. The final record must carry it so
    // `status`/`resume` work for a completed run, not only for interrupted
    // ones restored through sessionDir.
    let sessions = sandbox.root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let parent_session = sessions.join("20260814_parent-abc12345.jsonl");
    std::fs::write(
        &parent_session,
        r#"{"type":"session","version":3,"id":"abc12345","timestamp":"2026-08-14T00:00:00.000Z"}"#,
    )
    .unwrap();
    *host.session_file.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
        "path": parent_session.to_string_lossy(),
        "id": "abc12345",
    }));
    rpi_test_env::set_var("RPI_E2E_WRITE_SESSION", "1");
    rpi_test_env::set_var("RPI_E2E_MODE", "ok");
    let result = execute(json!({
        "agent": "scout",
        "task": "fresh run with a session",
        "timeoutMs": 30000,
        "artifacts": false
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let run_id = result["details"]["runId"]
        .as_str()
        .expect("run id")
        .to_string();
    let session_file = result["details"]["results"][0]["sessionFile"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        session_file.ends_with(".jsonl"),
        "fresh run must report its child session file: {result}"
    );
    assert!(
        Path::new(&session_file).is_file(),
        "reported session file must exist: {session_file}"
    );
    // `status` reads the persisted final record, not the in-memory list.
    let status = execute(json!({ "action": "status" }));
    let status_text = status["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        status_text.contains(&run_id) && status_text.contains("resume"),
        "completed foreground run must be resumable from status:\n{status_text}"
    );
    let resumed = execute(json!({
        "action": "resume",
        "id": run_id,
        "task": "continue the fresh run"
    }));
    assert_eq!(
        resumed["isError"],
        Value::Bool(false),
        "resume of a completed fresh run must use its persisted session: {resumed}"
    );
    let _ = rpi_ext_subagents::execute_tool_for_test(
        "subagent_wait",
        &json!({ "all": true, "timeoutMs": 30000 }),
    );

    // TE51 review P1-7: a composite foreground run persists every child and
    // resume requires an explicit index (upstream `resolveForegroundResumeTarget`).
    let tasks = execute(json!({
        "tasks": [
            { "agent": "scout", "task": "batch child 0" },
            { "agent": "worker", "task": "batch child 1" }
        ],
        "async": false,
        "timeoutMs": 30000,
        "artifacts": false
    }));
    assert_eq!(tasks["isError"], Value::Bool(false), "{tasks}");
    let batch_run_id = tasks["details"]["runId"]
        .as_str()
        .expect("batch run id")
        .to_string();
    for index in 0..2 {
        let file = tasks["details"]["results"][index]["sessionFile"]
            .as_str()
            .unwrap_or_default();
        assert!(
            file.ends_with(".jsonl") && Path::new(file).is_file(),
            "composite child {index} must report its session file: {tasks}"
        );
    }
    let no_index = execute(json!({
        "action": "resume",
        "id": batch_run_id,
        "task": "continue without an index"
    }));
    assert_eq!(no_index["isError"], Value::Bool(true), "{no_index}");
    assert!(
        no_index["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("has 2 children. Provide index to choose one."),
        "{no_index}"
    );
    let indexed = execute(json!({
        "action": "resume",
        "id": batch_run_id,
        "index": 1,
        "task": "continue the second child"
    }));
    assert_eq!(indexed["isError"], Value::Bool(false), "{indexed}");
    let _ = rpi_ext_subagents::execute_tool_for_test(
        "subagent_wait",
        &json!({ "all": true, "timeoutMs": 30000 }),
    );

    rpi_test_env::remove_var("RPI_E2E_WRITE_SESSION");
    *host.session_file.lock().unwrap_or_else(|e| e.into_inner()) = None;

    // ---- Scenario 3: fork from a persisted parent session --------------
    let sessions = sandbox.root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let parent_session = sessions.join("20260814_parent-abc12345.jsonl");
    let real_project = sandbox.project.canonicalize().unwrap();
    std::fs::write(
        &parent_session,
        format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"abc12345","timestamp":"2026-08-14T00:00:00.000Z","cwd":"{}"}}"#, "\n",
                r#"{{"type":"message","id":"id000001","timestamp":"2026-08-14T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"plan please"}}]}}}}"#, "\n",
                r#"{{"type":"message","id":"id000002","timestamp":"2026-08-14T00:00:02.000Z","message":{{"role":"assistant","provider":"anthropic","content":[{{"type":"thinking","thinking":"h","signature":"sig"}},{{"type":"text","text":"the plan"}}]}}}}"#, "\n",
                r#"{{"type":"message","id":"id000003","timestamp":"2026-08-14T00:00:03.000Z","message":{{"role":"toolResult","toolName":"subagent","content":[]}}}}"#, "\n",
                r#"{{"type":"message","id":"id000004","timestamp":"2026-08-14T00:00:04.000Z","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"t1","name":"subagent","arguments":{{}}}},{{"type":"text","text":"delegating"}}]}}}}"#, "\n"
            ),
            real_project.to_string_lossy()
        ),
    )
    .unwrap();
    // Point the plugin at the sessions dir via project settings, and serve
    // the authoritative `ctx.sessionFile` (V13-02): scenario 3 exercises the
    // FR-A main path — fork from the authoritative parent, not the dir
    // heuristic (the fabricated stem below is not host-shape anyway).
    std::fs::write(
        sandbox.project.join(".rpi/settings.json"),
        json!({ "sessionDir": sessions.to_string_lossy() }).to_string(),
    )
    .unwrap();
    *host.session_file.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
        "path": parent_session.to_string_lossy(),
        "id": "abc12345",
    }));

    let dump = sandbox.dump("fork");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    let result = execute(json!({
        "agent": "delegate",
        "task": "continue from the fork",
        "context": "fork",
        "timeoutMs": 30000,
        "artifacts": false,
        "sessionDir": sessions.join("forkruns").to_string_lossy(),
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    // Branch file created and filtered: no subagent toolResult, no toolCall
    // block, signed thinking stripped (#2031 at v0.70: the requested thinking
    // level is kept — no thinking-off entry is appended).
    let fork_root = sessions.join("forkruns");
    let branch = find_latest_jsonl(&fork_root).expect("branch file exists");
    let branch_text = std::fs::read_to_string(&branch).unwrap();
    assert!(
        !branch_text.contains("toolName\":\"subagent"),
        "{branch_text}"
    );
    assert!(
        !branch_text.contains("\"name\":\"subagent\""),
        "{branch_text}"
    );
    assert!(!branch_text.contains("signature"), "{branch_text}");
    assert!(!branch_text.contains("thinking_level_change"));
    let header: Value = serde_json::from_str(branch_text.lines().next().unwrap()).unwrap();
    assert_eq!(
        header["cwd"].as_str(),
        Some(real_project.to_string_lossy().as_ref())
    );
    // Child got the branch file via --session and the wrapped task.
    let argv = std::fs::read_to_string(dump.join("argv.txt")).unwrap();
    assert!(argv.contains("--session"));
    assert!(argv.lines().any(|l| l == branch.to_string_lossy()));
    assert!(
        argv.contains("Task: You are a delegated subagent running from a fork"),
        "fork preamble wraps the task:\n{argv}"
    );

    // ---- Scenario 3b (V13-02 FR-D): dual-instance authoritative parent -----
    // Two rpi instances share one session dir (double-open same cwd):
    // instance A's file is mtime-NEWEST and carries its own marker, while the
    // authoritative ctx.sessionFile names instance B. The fork must branch
    // from B (the authoritative value), not from A's mtime-leading file;
    // and once the fork artifact lands fresh, a second fork must STILL use B
    // (never lock onto fork.jsonl — audit hit surface 2).
    let dual_dir = sandbox.root.join("dual");
    std::fs::create_dir_all(&dual_dir).unwrap();
    let make_stem = |ts: &str, id: &str| format!("{ts}_{id}");
    // A: mtime-newest, B: older but authoritative.
    let file_a = dual_dir.join(format!(
        "{}.jsonl",
        make_stem(
            "2026-08-19T23-00-00-000",
            "11111111-1111-7111-8111-111111111111"
        )
    ));
    let file_b = dual_dir.join(format!(
        "{}.jsonl",
        make_stem(
            "2026-08-19T10-00-00-000",
            "22222222-2222-7222-8222-222222222222"
        )
    ));
    let write_session = |path: &std::path::Path, marker: &str, cwd: &str| {
        std::fs::write(
            path,
            format!(
                concat!(
                    r#"{{"type":"session","version":3,"id":"{}","timestamp":"2026-08-19T00:00:00.000Z","cwd":"{}"}}"# , "\n",
                    r#"{{"type":"message","id":"id000001","timestamp":"2026-08-19T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"{}"}}]}}}}"# , "\n"
                ),
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .rsplit_once('_')
                    .map(|(_, tail)| tail)
                    .unwrap_or("?"),
                cwd,
                marker
            ),
        )
        .unwrap();
        // Pin A's mtime strictly newest at write time (CI sandboxes round
        // mtime to whole seconds, so sleeps do not separate writes).
        if path == file_a.as_path() {
            let file = std::fs::File::open(path).unwrap();
            file.set_modified(std::time::SystemTime::now()).unwrap();
        }
    };
    write_session(&file_b, "marker-B", &real_project.to_string_lossy());
    write_session(&file_a, "marker-A", &real_project.to_string_lossy());
    // B gets a clearly older mtime (60s back), keeping A the newest.
    let fb = std::fs::File::open(&file_b).unwrap();
    fb.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
        .unwrap();
    // Authoritative = instance B while A holds the newest mtime.
    assert!(
        file_a
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .zip(file_b.metadata().and_then(|m| m.modified()).ok())
            .is_some_and(|(a, b)| a > b),
        "precondition: A must be mtime-newer than B"
    );
    *host.session_file.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
        "path": file_b.to_string_lossy(),
        "id": "22222222-2222-7222-8222-222222222222",
    }));
    std::fs::write(
        sandbox.project.join(".rpi/settings.json"),
        json!({ "sessionDir": dual_dir.to_string_lossy() }).to_string(),
    )
    .unwrap();
    let dual_dump = sandbox.dump("dual");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dual_dump);
    let dual_runs = dual_dir.join("runs");
    let result = execute(json!({
        "agent": "delegate",
        "task": "dual fork",
        "context": "fork",
        "timeoutMs": 30000,
        "artifacts": false,
        "sessionDir": dual_runs.to_string_lossy(),
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let branch1 = find_latest_jsonl(&dual_runs).expect("fork branch #1");
    let branch1_text = std::fs::read_to_string(&branch1).unwrap();
    assert!(
        branch1_text.contains("marker-B"),
        "fork must branch from the authoritative instance B, not mtime-newest A:\n{branch1_text}"
    );
    assert!(!branch1_text.contains("marker-A"), "{branch1_text}");
    // The fresh branch file (fork-N.jsonl, mtime newest) must not hijack the
    // NEXT fork — the authoritative value still rules (audit hit surface 2).
    let result = execute(json!({
        "agent": "delegate",
        "task": "dual fork again",
        "context": "fork",
        "timeoutMs": 30000,
        "artifacts": false,
        "sessionDir": dual_runs.to_string_lossy(),
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let branch2 = find_latest_jsonl(&dual_runs).expect("fork branch #2");
    let branch2_text = std::fs::read_to_string(&branch2).unwrap();
    assert!(
        branch2_text.contains("marker-B"),
        "second fork still from instance B, not fork artifact:\n{branch2_text}"
    );

    // ---- Scenario 3c (V13-03 FR-A): identical-event frame throttling -----
    // The fixed child re-emits 50 byte-identical tool-result events before
    // the terminal message. The event path must coalesce them (one push for
    // the first + the drain/terminal frame), NOT one toolUpdate per event
    // (audit #3: per-event sync FFI).
    let thrash_dump = sandbox.dump("thrash");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &thrash_dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "thrash");
    let _ = take_tool_updates(); // baseline: drain frames from earlier scenarios
    let result = execute(json!({
        "agent": "scout",
        "task": "thrash",
        "timeoutMs": 30000,
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let pushed = take_tool_updates().len();
    assert!(
        pushed <= 4,
        "50 identical events must not push one toolUpdate per event: {pushed}"
    );
    assert!(pushed >= 1, "initial/drain frame still pushed: {pushed}");

    // ---- Scenario 4: depth block ---------------------------------------
    rpi_test_env::set_var("RPI_SUBAGENT_DEPTH", "2");
    let result = execute(json!({ "agent": "scout", "task": "go deeper", "timeoutMs": 5000 }));
    assert_eq!(result["isError"], Value::Bool(true));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Nested subagent call blocked (depth=2, max=2)"),
        "{text}"
    );
    // No child spawned: no new dump dir contents.
    let dump = sandbox.dump("blocked");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    let result = execute(json!({ "agent": "scout", "task": "still blocked", "timeoutMs": 5000 }));
    assert!(result["isError"] == Value::Bool(true));
    assert!(!dump.join("pid.txt").exists(), "no child process spawned");
    rpi_test_env::remove_var("RPI_SUBAGENT_DEPTH");

    // ---- Scenario 5: timeout ladder + process reclamation --------------
    // The child emits a NON-terminal assistant message (toolCall present) and
    // hangs: only the timeout ladder (SIGINT → SIGTERM → SIGKILL) reclaims it.
    let dump = sandbox.dump("timeout");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "partial_toolcall_then_hang");
    let started = std::time::Instant::now();
    let result = execute(json!({ "agent": "scout", "task": "hang around", "timeoutMs": 1500 }));
    let elapsed = started.elapsed();
    assert_eq!(result["isError"], Value::Bool(true), "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Subagent timed out after 1500ms."), "{text}");
    assert!(text.contains("Partial output before timeout:"), "{text}");
    assert!(text.contains("partial output before hanging"), "{text}");
    assert!(
        elapsed.as_secs() < 20,
        "timeout ladder finished promptly: {elapsed:?}"
    );
    let pid: u32 = std::fs::read_to_string(dump.join("pid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_for_process_exit(pid),
        "child {pid} reclaimed after timeout ladder"
    );
    assert!(assert_no_rpi_subagent_children(), "no residual children");

    // ---- Scenario 5b: terminal drain reclaims a stuck child ------------
    // The child reaches a clean terminal stop but keeps running; the drain
    // ladder SIGTERMs it after the 1s grace (execution.ts:571-623). Upstream
    // classifies that forced drain as a successful run
    // (`forcedDrainAfterFinalSuccess`, execution.ts:1375-1383): exit 0, no
    // process signal, final reply preserved.
    let dump = sandbox.dump("drain");
    rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
    rpi_test_env::set_var("RPI_E2E_MODE", "partial_then_hang");
    let started = std::time::Instant::now();
    let result = execute(json!({
        "agent": "scout",
        "task": "terminal but stuck",
        "timeoutMs": 60000,
        "artifacts": false
    }));
    let elapsed = started.elapsed();
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["details"]["results"][0]["exitCode"],
        json!(0),
        "a forced drain after a clean terminal is exit 0: {result}"
    );
    assert!(
        result["details"]["results"][0]["processSignal"].is_null(),
        "the drain signal is not the child outcome: {result}"
    );
    assert!(
        elapsed.as_secs() < 20,
        "drain ladder finished promptly: {elapsed:?}"
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("partial output before hanging")
    );
    let pid: u32 = std::fs::read_to_string(dump.join("pid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        wait_for_process_exit(pid),
        "child {pid} reclaimed after drain ladder"
    );

    // ---- Scenario 6: child failure propagates ---------------------------
    rpi_test_env::set_var("RPI_E2E_MODE", "fail");
    let result = execute(json!({
        "agent": "scout",
        "task": "explode",
        "timeoutMs": 30000,
        "artifacts": false
    }));
    assert_eq!(result["isError"], Value::Bool(true), "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("model exploded"), "{text}");
    assert_eq!(result["details"]["results"][0]["exitCode"], 3);

    // ---- Scenario 7: raw non-JSON output on nonzero exit ---------------
    // V110-04 R110-S07 (#3275): scout declares `output: context.md` (relative
    // to the cwd = this crate). A stale report at the declared path is removed
    // once the child starts and a failed run writes nothing, so the file must
    // be gone after the failure — never the earlier report.
    let scout_output = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("context.md");
    std::fs::write(&scout_output, "stale report from an earlier run").unwrap();
    rpi_test_env::set_var("RPI_E2E_MODE", "rawjunk");
    let result = execute(json!({
        "agent": "scout",
        "task": "junk",
        "timeoutMs": 30000,
        "artifacts": false
    }));
    assert_eq!(result["isError"], Value::Bool(true), "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("this is not json at all")
    );
    assert!(
        !scout_output.exists(),
        "a failed run leaves no output file behind (stale report removed at start): {}",
        std::fs::read_to_string(&scout_output).unwrap_or_default()
    );

    // ---- Scenario 8: willRetry then settled ----------------------------
    // R110-S07, the other half: a completed run writes the declared file.
    std::fs::write(&scout_output, "stale report from an earlier run").unwrap();
    rpi_test_env::set_var("RPI_E2E_MODE", "willretry");
    let result = execute(json!({
        "agent": "scout",
        "task": "retry once",
        "timeoutMs": 30000,
        "artifacts": false
    }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["content"][0]["text"].as_str().unwrap(),
        "after retry"
    );
    assert_eq!(
        std::fs::read_to_string(&scout_output).unwrap_or_default(),
        "after retry",
        "a completed run replaces the stale report with its own output"
    );

    // ---- Scenario 8b (TE14, re-based at v0.70 #2270): provider failure
    // fails the child after one spawn — same-launch model switching removed
    // upstream; retrying another model requires a later explicit launch.
    {
        // Tool activity happened before the retryable failure: the guard must
        // keep the run to ONE child (no whole-task replay on the same cwd).
        let dump = sandbox.dump("fallback-guard-tools");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "fallback-fail-tools");
        let result = execute(json!({
            "agent": "fallbacker",
            "task": "fail after tools",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("rate limit exceeded"), "{text}");
        let spawns = spawn_log(&dump);
        assert_eq!(
            spawns.len(),
            1,
            "tool activity must block replay: {spawns:?}"
        );
        assert!(spawns[0].contains("faux/primary"), "{spawns:?}");
    }
    {
        // No tool activity: same-launch switching is gone (v0.70 #2270) —
        // the run fails after exactly one spawn, no retry note.
        let dump = sandbox.dump("fallback-chain-no-tools");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "fallback-fail-no-tools");
        let result = execute(json!({
            "agent": "fallbacker",
            "task": "fail without tools",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let spawns = spawn_log(&dump);
        assert_eq!(
            spawns.len(),
            1,
            "no same-launch replay at v0.70: {spawns:?}"
        );
        assert!(spawns[0].contains("faux/primary"), "{spawns:?}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("Retrying with"), "{text}");
    }
    {
        // Context overflow is terminal: no fallback candidate is consumed and
        // the attempt note explains why (R7.1.2.2).
        let dump = sandbox.dump("fallback-overflow");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "fallback-fail-overflow");
        let result = execute(json!({
            "agent": "fallbacker",
            "task": "overflow",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let spawns = spawn_log(&dump);
        assert_eq!(
            spawns.len(),
            1,
            "overflow must not consume a candidate: {spawns:?}"
        );
        let text = result["content"][0]["text"].as_str().unwrap();
        // The child error text surfaces (no parent chain note at v0.70).
        assert!(text.contains("context_length_exceeded"), "{text}");
        assert!(!text.contains("[fallback]"), "{text}");
    }
    // ---- Scenario 8c (TE14): background shares the same guard (A2) ------
    {
        let dump = sandbox.dump("fallback-async-tools");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "fallback-fail-tools");
        let result = execute(json!({
            "agent": "fallbacker",
            "task": "async fail after tools",
            "async": true,
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 30000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        let spawns = spawn_log(&dump);
        assert_eq!(
            spawns.len(),
            1,
            "background path blocks replay too: {spawns:?}"
        );
    }
    {
        let dump = sandbox.dump("fallback-async-no-tools");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "fallback-fail-no-tools");
        let result = execute(json!({
            "agent": "fallbacker",
            "task": "async fail without tools",
            "async": true,
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 30000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        let spawns = spawn_log(&dump);
        assert_eq!(
            spawns.len(),
            1,
            "background path: no same-launch replay at v0.70: {spawns:?}"
        );
        assert!(spawns[0].contains("faux/primary"), "{spawns:?}");
    }

    // ---- Scenario 9 (TE05): parallel tasks composition (FR-P1-01) ----
    {
        let dump = sandbox.dump("parallel");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "tasks": [
                { "key": "alpha", "agent": "scout", "task": "scan A" },
                { "key": "beta", "agent": "reviewer", "task": "review B" },
                { "key": "gamma", "agent": "scout", "task": "scan C" }
            ],
            "concurrency": 2,
            "async": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        assert_eq!(result["details"]["mode"], "parallel");
        let results = result["details"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        // Submission order preserved with per-key entries.
        assert_eq!(results[0]["key"], "alpha");
        assert_eq!(results[2]["key"], "gamma");
        assert_eq!(results[1]["agent"], "reviewer");
        // Aggregate sections in output text.
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("=== Parallel Task 1 (scout) ==="), "{text}");
        assert!(text.contains("=== Parallel Task 2 (reviewer) ==="));
        // Per-child artifacts with index suffixes + child_index env.
        let artifacts_dir = sandbox.project.join(".rpi/subagents/artifacts");
        let run_id = result["details"]["runId"].as_str().unwrap();
        for (index, agent) in [(0u32, "scout"), (1, "reviewer"), (2, "scout")] {
            assert!(
                artifacts_dir
                    .join(format!("{run_id}_{agent}_{index}_output.md"))
                    .exists(),
                "indexed artifact {index} for {agent}"
            );
            let env_text =
                std::fs::read_to_string(dump.join(format!("child-{index}")).join("env.txt"))
                    .unwrap_or_default();
            assert!(
                env_text.contains(&format!("RPI_SUBAGENT_CHILD_INDEX={index}")),
                "child {index} env carries its index: {env_text}"
            );
        }
    }

    // ---- Scenario 9b (FR-C): built-in parallel workflow (ADR-0038/4) ----
    {
        let dump = sandbox.dump("workflow-parallel");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "workflow": "parallel",
            "args": {
                "tasks": [
                    { "agent": "scout", "task": "workflow A" },
                    { "agent": "reviewer", "task": "workflow B" }
                ]
            },
            "async": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        assert_eq!(result["details"]["mode"], "parallel");
        let results = result["details"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["agent"], "scout");
        assert_eq!(results[1]["agent"], "reviewer");
        // The native tasks entry point still works independently.
        let native = execute(json!({
            "tasks": [{ "agent": "scout", "task": "native" }],
            "async": false
        }));
        assert_eq!(native["details"]["mode"], "parallel");
        // Invalid named-workflow shapes fail before any child starts.
        let invalid = execute(json!({
            "workflow": "parallel",
            "args": { "tasks": [{ "agent": "scout", "task": "x", "thinking": "high" }] },
            "async": false
        }));
        assert_eq!(invalid["isError"], Value::Bool(true), "{invalid}");
        assert!(
            invalid["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("accepts only agent, task, cwd, model"),
            "{invalid}"
        );
    }

    // ---- Scenario 10 (TE05): chain steps composition (FR-P1-02) --------
    {
        let dump = sandbox.dump("chain");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "steps": [
                { "agent": "scout", "task": "gather {task}" },
                { "agent": "reviewer", "task": "review this:\n{previous}" }
            ],
            "task": "the plan",
            "async": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        assert_eq!(result["details"]["mode"], "chain");
        assert_eq!(result["details"]["chainStepCount"], 2);
        // Final text is the last completed step's output.
        assert_eq!(
            result["content"][0]["text"].as_str().unwrap(),
            "Fixed child result: analysis complete"
        );
        // Step 2's prompt received step 1's output via {previous} and the
        // original task via {task} on step 1 (prompt dump files).
        // The interpolated task rides argv (Task: ...), not the system prompt.
        let step0_argv =
            std::fs::read_to_string(dump.join("child-0").join("argv.txt")).unwrap_or_default();
        assert!(step0_argv.contains("gather the plan"), "{step0_argv}");
        let step1_argv =
            std::fs::read_to_string(dump.join("child-1").join("argv.txt")).unwrap_or_default();
        assert!(
            step1_argv.contains("review this:"),
            "step 2 template reached the child: {step1_argv}"
        );
        // {previous} interpolated to step 1's fixed-child output — the task
        // text is multiline in argv, so match both fragments.
        assert!(
            step1_argv.contains("Fixed child result: analysis complete"),
            "step 2 received step 1 output: {step1_argv}"
        );
        // Chain scratch dir materialized under .rpi/subagents/chain-runs.
        let chain_root = sandbox.project.join(".rpi/subagents/chain-runs");
        assert!(chain_root.exists(), "chain-runs root exists");

        // ---- Scenario 10b (TE09 FR-B): chain-mode streaming frames ------
        {
            let dump = sandbox.dump("chain-stream");
            rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
            rpi_test_env::set_var("RPI_E2E_MODE", "ok");
            take_tool_updates();
            let result = execute(json!({
                "steps": [
                    { "agent": "scout", "task": "first {task}" },
                    { "agent": "reviewer", "task": "second {previous}" }
                ],
                "task": "the plan",
                "async": false
            }));
            assert_eq!(result["isError"], Value::Bool(false), "{result}");
            let frames = take_tool_updates();
            assert!(!frames.is_empty(), "chain frames reached the host");
            let first = &frames[0]["update"]["details"];
            assert_eq!(first["mode"], json!("chain"));
            assert_eq!(first["totalSteps"], json!(2));
            assert_eq!(first["currentStepIndex"], json!(0));
            assert_eq!(first["chainAgents"], json!(["scout", "reviewer"]));
            assert_eq!(first["outputs"], json!({}));
            assert_eq!(first["results"].as_array().unwrap().len(), 1);
            assert_eq!(first["progress"].as_array().unwrap().len(), 1);
            // Step 2 frames accumulate step 1's terminal result + progress.
            let second_step_first = frames
                .iter()
                .find(|frame| frame["update"]["details"]["currentStepIndex"] == json!(1))
                .expect("step-2 frames arrived");
            let details = &second_step_first["update"]["details"];
            assert_eq!(details["results"].as_array().unwrap().len(), 2);
            assert_eq!(details["progress"].as_array().unwrap().len(), 2);
            assert_eq!(details["progress"][0]["status"], json!("completed"));
            assert_eq!(details["progress"][0]["agent"], json!("scout"));
        }
    }

    // ---- Scenario 11 (TE05): background run lifecycle (FR-P1-04) ------
    {
        let dump = sandbox.dump("async");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "agent": "scout",
            "task": "async work",
            "async": true,
            "timeoutMs": 30000
        }));
        // Receipt returns immediately; not an error.
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Background run"), "{text}");
        let status_file = result["details"]["statusFile"]
            .as_str()
            .unwrap()
            .to_string();
        // The driver finishes quickly (fixed child); wait for the terminal
        // status (subagent_wait core loop). Regression guard: finish used to
        // unregister the run, so the wait only ever ended by burning this
        // 30s timeout — assert the terminal observation, not just the
        // non-error receipt.
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 30000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        assert_eq!(wait["details"]["waited"], json!(1), "{wait}");
        assert!(
            wait["details"]["timedOut"].is_null(),
            "wait must observe the terminal transition, not time out: {wait}"
        );
        assert!(
            wait["details"]["runs"][0]["state"] == json!("complete"),
            "{wait}"
        );
        let status_text = std::fs::read_to_string(&status_file).unwrap_or_default();
        assert!(
            status_text.contains("\"complete\""),
            "status.json reached complete: {status_text}"
        );
        // events.jsonl carries the lifecycle. KI-03 (V110-04): `run.finished`
        // is appended before the terminal status document lands, so this
        // read right after the terminal status (the former race) finds it.
        let events_file = status_file.replace("status.json", "events.jsonl");
        let events = std::fs::read_to_string(&events_file).unwrap_or_default();
        assert!(events.contains("run.started"), "{events}");
        assert!(
            events.contains("run.finished"),
            "run.finished must precede the terminal status write (KI-03): {events}"
        );
    }

    // ---- Scenario 12b (rpi#29): tasks steps go live mid-batch ----
    {
        let dump = sandbox.dump("step-live");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "slow");
        rpi_test_env::set_var("RPI_E2E_SLOW_MS", "2000");
        // Children 0/2 sleep 2s; child 1 (fast) finishes immediately.
        rpi_test_env::set_var("RPI_E2E_SLOW_INDICES", "0,2");
        let result = execute(json!({
            "tasks": [
                { "key": "slow-a", "agent": "scout", "task": "slow A" },
                { "key": "fast", "agent": "scout", "task": "fast B" },
                { "key": "slow-b", "agent": "scout", "task": "slow C" }
            ],
            "concurrency": 3,
            "async": true
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        // Settle any trailing frames from earlier scenarios, then drain the
        // baseline so the frames below are this scenario's own.
        std::thread::sleep(std::time::Duration::from_millis(120));
        take_tool_updates();
        // The wait pushes an async_wait_update snapshot every 250ms tick.
        // Phase 1: while the batch runs, steps must show `running` (pre-fix
        // every step hung on `queued` for the whole batch). Phase 2: the
        // fast child reaches `complete` while the slow ones are still
        // `running` (pre-fix terminal states were only written after the
        // ENTIRE batch finished).
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 15000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        let frames = take_tool_updates();
        let texts: Vec<&str> = frames
            .iter()
            .filter_map(|frame| {
                frame["update"]["content"]
                    .as_array()
                    .and_then(|content| content.first())
                    .and_then(|part| part["text"].as_str())
            })
            .collect();
        assert!(
            texts.iter().any(|text| text.contains("scout | running")),
            "steps must show running mid-batch (rpi#29); frames: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| {
                text.contains("scout | complete") && text.contains("scout | running")
            }),
            "a child must reach complete while the batch still runs (rpi#29); frames: {texts:?}"
        );
        assert_eq!(
            wait["details"]["runs"][0]["state"],
            json!("complete"),
            "{wait}"
        );
    }

    // ---- Scenario 12c (rpi#30): globalConcurrencyLimit caps the batch ----
    {
        let dump = sandbox.dump("global-cap");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "slow");
        rpi_test_env::set_var("RPI_E2E_SLOW_MS", "1500");
        rpi_test_env::remove_var("RPI_E2E_SLOW_INDICES");
        // Cap the run-wide child concurrency at 2 while the per-batch
        // concurrency is 4 — without the global semaphore all four children
        // would run at once (pre-fix: dead code, no enforcement point).
        let agent_dir = std::path::PathBuf::from(
            std::env::var("RPI_CODING_AGENT_DIR").expect("sandbox sets the agent dir"),
        );
        let config_path = agent_dir
            .join("extensions")
            .join("subagent")
            .join("config.json");
        std::fs::write(
            &config_path,
            r#"{"asyncByDefault": false, "globalConcurrencyLimit": 2}"#,
        )
        .unwrap();
        let result = execute(json!({
            "tasks": [
                { "key": "a", "agent": "scout", "task": "capped 1" },
                { "key": "b", "agent": "scout", "task": "capped 2" },
                { "key": "c", "agent": "scout", "task": "capped 3" },
                { "key": "d", "agent": "scout", "task": "capped 4" }
            ],
            "concurrency": 4,
            "async": true
        }));
        // Restore the sandbox config for later scenarios.
        std::fs::write(&config_path, r#"{"asyncByDefault": false}"#).unwrap();
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        std::thread::sleep(std::time::Duration::from_millis(120));
        take_tool_updates();
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 30000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        let frames = take_tool_updates();
        let running_counts: Vec<usize> = frames
            .iter()
            .filter_map(|frame| {
                frame["update"]["content"]
                    .as_array()
                    .and_then(|content| content.first())
                    .and_then(|part| part["text"].as_str())
            })
            .map(|text| text.matches("scout | running").count())
            .collect();
        assert!(
            running_counts.iter().all(|count| *count <= 2),
            "global cap of 2 breached (rpi#30); per-frame running counts: {running_counts:?}"
        );
        assert_eq!(
            running_counts.iter().copied().max(),
            Some(2),
            "two children must run concurrently under the cap (not over-restricted): {running_counts:?}"
        );
        assert_eq!(
            wait["details"]["runs"][0]["state"],
            json!("complete"),
            "{wait}"
        );
    }

    // ---- Scenario 12d (TE16): stop marks tasks sub-steps stopped ------
    {
        let dump = sandbox.dump("stop-terminal");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "slow");
        rpi_test_env::set_var("RPI_E2E_SLOW_MS", "5000");
        rpi_test_env::remove_var("RPI_E2E_SLOW_INDICES");
        let result = execute(json!({
            "tasks": [
                { "key": "a", "agent": "scout", "task": "stopped A" },
                { "key": "b", "agent": "scout", "task": "stopped B" }
            ],
            "concurrency": 2,
            "async": true
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let run_id = result["details"]["runId"].as_str().unwrap().to_string();
        let status_file = result["details"]["statusFile"]
            .as_str()
            .unwrap()
            .to_string();
        // Let both children spawn before stopping so the scenario kills
        // running children rather than an unstarted batch.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let stop = execute(json!({ "action": "stop", "id": run_id }));
        assert_eq!(stop["isError"], Value::Bool(false), "{stop}");
        // The run and every sub-step settle as stopped — never failed
        // (R7.1.6.1 D-R4).
        let status: Value =
            serde_json::from_str(&std::fs::read_to_string(&status_file).unwrap()).unwrap();
        assert_eq!(status["state"], json!("stopped"), "{status}");
        let steps = status["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2, "{status}");
        for step in steps {
            assert_eq!(step["status"], json!("stopped"), "{status}");
            assert_eq!(step["terminal"], json!("stopped"), "{status}");
            assert_ne!(step["status"], json!("failed"), "{status}");
        }
    }

    // ---- Scenario 12e (TE16): explicit output collisions fail closed ----
    {
        let dump = sandbox.dump("output-collision");
        let _ = std::fs::remove_dir_all(&dump);
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let shared = sandbox.project.join("shared-report.md");
        let result = execute(json!({
            "tasks": [
                { "key": "a", "agent": "scout", "task": "collide A", "output": shared },
                { "key": "b", "agent": "worker", "task": "collide B", "output": shared }
            ],
            "concurrency": 2,
            "async": true
        }));
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("tasks[0] (scout)"), "{text}");
        assert!(text.contains("tasks[1] (worker)"), "{text}");
        assert!(text.contains("Use distinct output paths."), "{text}");
        // Fail-closed: no receipt and no child process (no dump artifacts).
        assert!(result["details"].get("runId").is_none(), "{result}");
        assert!(
            !dump.join("argv.txt").exists(),
            "no child may spawn on an output collision"
        );
    }

    // ---- Scenario 12f (TE16): invalid baseRef fails closed ----
    {
        let dump = sandbox.dump("base-ref-invalid");
        let _ = std::fs::remove_dir_all(&dump);
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        for bad in [json!("HEAD~1"), json!("-b"), json!("a b"), json!(42)] {
            let result = execute(json!({
                "tasks": [{ "key": "a", "agent": "scout", "task": "base ref", "worktree": true }],
                "baseRef": bad,
                "async": true
            }));
            assert_eq!(result["isError"], Value::Bool(true), "{bad}: {result}");
            let text = result["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains("baseRef") || text.contains("HEAD~1"),
                "{bad}: {text}"
            );
        }
        assert!(
            !dump.join("argv.txt").exists(),
            "no child may spawn on an invalid baseRef"
        );
    }

    // ---- Scenario 13 (TE09): foreground streaming snapshots (FR-A) ----
    {
        let dump = sandbox.dump("streaming");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "tools");
        // The wait tool's on_update pushes are fire-and-forget tokio tasks
        // (2026-08-16 wait-hang fix): earlier wait scenarios' trailing frames
        // can land a tick late and would steal frames[0]. Settle them out of
        // the streaming window before the baseline drain so frames[0] is
        // genuinely this dispatch's own initial frame.
        std::thread::sleep(std::time::Duration::from_millis(120));
        take_tool_updates();
        let result = execute(json!({
            "agent": "scout",
            "task": "streaming run",
            "async": false,
            "timeoutMs": 30000
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let frames = take_tool_updates();
        assert!(!frames.is_empty(), "streaming frames reached the host");
        let first = &frames[0];
        // toolUpdate envelope: toolCallId + the partial AgentToolResult.
        // The initial frame (execution.ts:1009 fireUpdate right after the
        // handler attaches) fires BEFORE any event: no tool, no output —
        // the first frame must not wait for the first 1s activity tick.
        assert_eq!(first["toolCallId"], json!("test"));
        assert_eq!(
            first["update"]["content"][0]["text"],
            json!("(running...)"),
            "initial frame precedes every event"
        );
        let details = &first["update"]["details"];
        assert_eq!(details["mode"], json!("single"));
        assert_eq!(details["controlEvents"], json!([]));
        let progress = &details["progress"][0];
        assert_eq!(progress["agent"], json!("scout"));
        assert_eq!(progress["status"], json!("running"));
        assert_eq!(progress["currentTool"], Value::Null);
        assert_eq!(progress["toolCount"], json!(0));
        assert_eq!(details["results"][0].get("messages"), None);
        // The second frame is the first progress-bearing event
        // (tool_execution_start): the read tool lights up.
        let second = &frames[1];
        let progress = &second["update"]["details"]["progress"][0];
        assert_eq!(progress["currentTool"], json!("read"));
        assert_eq!(progress["currentToolArgs"], json!("/tmp/e2e.rs"));
        assert_eq!(progress["currentPath"], json!("/tmp/e2e.rs"));
        assert_eq!(progress["toolCount"], json!(1));
        assert_eq!(
            second["update"]["details"]["results"][0].get("messages"),
            None
        );
        // After tool_execution_end + the final message: recentTools carries
        // the finished call, the frame text is the final output, and the
        // streamed result embeds the bounded toolCalls summary.
        let last = frames.last().unwrap();
        assert_eq!(
            last["update"]["content"][0]["text"],
            json!("Analyzed the file")
        );
        let details = &last["update"]["details"];
        let progress = &details["progress"][0];
        assert_eq!(
            progress["recentTools"][0]["tool"],
            json!("read"),
            "tool_execution_end moved the call into recentTools"
        );
        assert_eq!(progress["currentTool"], Value::Null);
        assert_eq!(progress["turnCount"], json!(1));
        assert_eq!(
            progress["recentOutput"],
            json!(["file contents here", "Analyzed the file"])
        );
        assert_eq!(
            details["results"][0]["toolCalls"][0]["text"],
            json!("read /tmp/e2e.rs")
        );
    }

    // ---- Scenario 14 (TE09): notify 归位 + renderer (FR-D) --------------
    {
        let dump = sandbox.dump("notify");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        take_sent_messages();
        take_sent_message_calls();
        let result = execute(json!({
            "agent": "scout",
            "task": "notify run",
            "async": true,
            "timeoutMs": 30000
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 30000 }),
        );
        assert_eq!(wait["isError"], Value::Bool(false), "{wait}");
        assert_eq!(wait["details"]["waited"], json!(1), "{wait}");
        assert!(
            wait["details"]["timedOut"].is_null(),
            "wait must observe the terminal transition, not time out: {wait}"
        );
        // Load-tolerant completion poll (pre-existing flake under full-
        // workspace parallel load, reproduced on a clean tree 2026-09-20 —
        // V15-03 §7.7): `subagent_wait` can observe the terminal status
        // transition before the runner's sendMessage host call lands in the
        // message registry; same fix class as the login-harness sequencing
        // note in model_runtime.rs (sequence/budget instead of a single
        // immediate read).
        let mut notify_legacy_type_seen = false;
        let notify = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let messages = take_sent_messages();
                notify_legacy_type_seen |= messages
                    .iter()
                    .any(|m| m["customType"] == json!("subagent-async-complete"));
                if let Some(found) = messages
                    .iter()
                    .find(|m| m["customType"] == json!("subagent-notify"))
                    .cloned()
                {
                    break found;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "completion notification never arrived as subagent-notify"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        // Wire shape (notify.ts sendCompletion): no details field on the
        // message; the renderer re-parses the content text. `display` is
        // false for completed background runs (only non-completed or
        // foreground sources force it true upstream).
        assert!(notify.get("details").is_none());
        assert_eq!(notify["display"], json!(false));
        // Upstream sendCompletion always passes an options object with
        // `triggerTurn: true` (notify.ts:178-182: `result.triggerTurn !==
        // false`, true by default) — the completion wakes the parent
        // session to process the result instead of silently appending.
        let call = take_sent_message_calls()
            .into_iter()
            .find(|call| call["message"]["customType"] == json!("subagent-notify"))
            .expect("subagent-notify sendMessage call recorded");
        assert_eq!(call["options"]["triggerTurn"], json!(true));
        let content = notify["content"].as_str().unwrap();
        assert!(
            content.starts_with("Background task completed: **scout**"),
            "{content}"
        );
        assert!(content.contains("Fixed child result: analysis complete"));
        // TE17 (R7.1.7.2): the notice carries the run id (`Child runs:`
        // line, upstream notify.ts:252-256/306 @ v0.66) and — because this
        // scenario's agent declares an output path — the saved output
        // artifact path too (`Saved output:` line, additive, value-gated).
        let run_id = content
            .lines()
            .find_map(|line| line.strip_prefix("Child runs: scout="))
            .map(|rest| {
                rest.split([' ', '('])
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .unwrap_or_default();
        assert!(!run_id.is_empty(), "run id rides the notice: {content}");
        assert!(
            content.contains(&format!("Child runs: scout={run_id}")),
            "run id rides the notice: {content}"
        );
        let saved_line = content
            .lines()
            .find_map(|line| line.strip_prefix("Saved output: "))
            .unwrap_or_default();
        assert!(
            saved_line.ends_with(&format!("{run_id}_scout_0_output.md")),
            "saved output artifact path rides the notice: {content}"
        );

        // The registered renderer maps the message onto a ComponentTree
        // (host render dispatch).
        let tree = rpi_ext_subagents::render_message_for_test(
            "subagent-notify",
            &notify,
            &json!({ "expanded": false }),
        );
        let children = tree["children"].as_array().unwrap();
        assert!(
            children[0]["props"]["text"]
                .as_str()
                .unwrap()
                .starts_with("✓ scout completed")
        );
        assert_eq!(children[0]["props"]["fg"], json!("success"));
        assert!(
            children[1]["props"]["text"]
                .as_str()
                .unwrap()
                .starts_with("  ⎿  Fixed child result")
        );
        // TE17: the muted run-id correlation line is visible in the
        // collapsed state (upstream extension/index.ts:690-694 pattern).
        let run_line = children
            .iter()
            .find(|child| {
                child["props"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("  run: "))
            })
            .expect("run id line rendered in the collapsed notice");
        assert_eq!(run_line["props"]["fg"], json!("muted"));
        // The old self-made type is gone (the poll drained the registry;
        // the legacy type would have surfaced in any of those batches).
        assert!(!notify_legacy_type_seen, "legacy type no longer injected");
    }

    // ---- Scenario 12 (TE05): budget rejection paths (FR-P1-04/09) -----
    {
        let dump = sandbox.dump("budget");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        // Drain the session spawn ledger to its cap via the sandbox config
        // (maxSubagentSpawnsPerSession: 1): the ledger is keyed by session id
        // hash — a unique agent dir per scenario isolates prior counts. Use
        // the direct ledger API instead for determinism.
        let session_id = format!("e2e-budget-{}", std::process::id());
        let ledger = rpi_ext_subagents::test_support::SpawnBudgetLedgerProbe::open(&session_id);
        ledger.reset_for_test();
        ledger.reserve_for_test(1, Some(1)).unwrap();
        let _result = execute(json!({
            "agent": "scout",
            "task": "over budget",
            "async": true,
            "sessionDir": sandbox.root.join("budget-sessions").to_string_lossy().to_string(),
        }));
        // The spawn ledger in dispatch keys off the parent session file; with
        // no parent session the ledger is "no-session" — assert the direct
        // rejection path instead through a second reserve.
        assert!(ledger.reserve_for_test(1, Some(1)).is_err(), "cap enforced");
        // The run above still spawned a real background child (no parent
        // session → the in-dispatch ledger check passes). Wait it out so the
        // final no-residual-children sweep is not racing its exit — before
        // the wait-unregister fix this was masked by scenarios 11/14 burning
        // their full 30s timeouts.
        let wait = rpi_ext_subagents::execute_tool_for_test(
            "subagent_wait",
            &json!({ "all": true, "timeoutMs": 10000 }),
        );
        // A child that finished before the wait started leaves no active run;
        // that drain outcome is as good as a successful wait (the point is to
        // stop racing the residual-child sweep).
        let drained = wait["isError"] == Value::Bool(false)
            || wait["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("No active async runs");
        assert!(drained, "{wait}");
    }

    // ---- Scenario 15 (TE11): render dispatch + fleet widget lifecycle ----
    {
        let dump = sandbox.dump("te11");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        // Shrink the fleet linger window so the empty-state removal is
        // observable without a 60 s wait (atomic seam — env updates race
        // the loop's worker thread).
        rpi_ext_subagents::fleet::set_linger_for_test(0);
        take_set_widget_calls();

        // FR-A: the call title renders through the tool render dispatch
        // (four shapes).
        let call = rpi_ext_subagents::render_tool_for_test(
            "toolCall",
            &json!({"agent": "researcher", "task": "map the module graph", "async": true}),
            &Value::Null,
            &Value::Null,
        );
        let title = call["children"][0]["props"]["text"].as_str().unwrap();
        assert!(title.starts_with("subagent · researcher"), "{title}");
        assert!(title.ends_with("[async]"), "{title}");
        assert_eq!(call["children"][0]["props"]["bold"], json!(true));
        assert!(
            call["children"][1]["props"]["text"]
                .as_str()
                .unwrap()
                .starts_with("map the module graph"),
            "{call}"
        );
        for shape in [
            json!({"tasks": [{}, {}, {}]}),
            json!({"steps": [{}, {}]}),
            json!({"action": "status"}),
        ] {
            let call = rpi_ext_subagents::render_tool_for_test(
                "toolCall",
                &shape,
                &Value::Null,
                &Value::Null,
            );
            let title = call["children"][0]["props"]["text"].as_str().unwrap();
            assert!(
                title.starts_with("subagent · ") && title != "subagent · ",
                "shape renders a title: {title}"
            );
        }

        // FR-B: a real foreground result renders the terminal card.
        let result = execute(json!({
            "agent": "scout",
            "task": "te11 card",
            "async": false,
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let card = rpi_ext_subagents::render_tool_for_test(
            "toolResult",
            &Value::Null,
            &result,
            &json!({"expanded": false}),
        );
        let head = card["children"][0]["props"]["text"].as_str().unwrap();
        assert!(head.starts_with("✓ scout · Done"), "{head}");
        assert_eq!(card["children"][0]["props"]["fg"], json!("success"));
        assert!(
            card["children"]
                .as_array()
                .unwrap()
                .iter()
                .any(|line| line["props"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("output: ")),
            "artifact path line present: {card}"
        );

        // FR-C: the fleet strip appears for a background run and removes
        // itself on the empty snapshot (linger window 0 above).
        let result = execute(json!({
            "agent": "scout",
            "task": "te11 fleet",
            "async": true,
            "timeoutMs": 30000
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        // First tick lands within ~one refresh period.
        let mut pushes = Vec::new();
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            pushes = take_set_widget_calls();
            if pushes.iter().any(|call| !call["content"].is_null()) {
                break;
            }
        }
        let push = pushes
            .iter()
            .find(|call| !call["content"].is_null())
            .expect("fleet widget pushed with content");
        assert_eq!(push["key"], json!("subagent-fleet-status"), "{push}");
        assert_eq!(push["placement"], json!("belowEditor"), "{push}");
        assert!(
            push["content"]["children"].is_array(),
            "Component form: {push}"
        );

        // With the fixed-child run quickly terminal and linger 0, the loop
        // removes the widget and exits within a couple of ticks (no
        // subagent_wait here — by the time we poll the widget the run is
        // already terminal and wait would have nothing active to wait on).
        let mut removal = None;
        let mut all_calls = Vec::new();
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let calls = take_set_widget_calls();
            all_calls.extend(calls.iter().cloned());
            if let Some(call) = calls.iter().rev().find(|call| {
                call["content"].is_null() && call["key"] == json!("subagent-fleet-status")
            }) {
                removal = Some(call.clone());
                break;
            }
        }
        assert!(
            removal.is_some(),
            "fleet widget removed on the empty snapshot; calls seen: {all_calls:?}"
        );
        rpi_ext_subagents::fleet::set_linger_for_test(u64::MAX);
    }

    // ---- TE18 Scenario: excludeTools argv + global-context env (FR-B/FR-H) --
    {
        let dump = sandbox.dump("exclude-tools");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "agent": "excluder",
            "task": "narrow tools",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let argv_lines: Vec<String> = std::fs::read_to_string(dump.join("argv.txt"))
            .expect("argv dump")
            .lines()
            .map(str::to_string)
            .collect();
        let find_flag = |flag: &str| argv_lines.iter().position(|arg| arg == flag);
        // #1776: deny rides its own flag after the allow branch; the allow
        // list is the post-exclude effective set (bash removed).
        let tools_pos = find_flag("--tools").expect("excluder declares tools");
        // Post-exclude effective list (bash removed) + the bridge-appended
        // contact_supervisor (FR-P1-10 default always — same append as the
        // scout argv assertion above; coordination names stay in the
        // allowlist, they are just never strict requirements).
        assert_eq!(argv_lines[tools_pos + 1], "read,contact_supervisor");
        let exclude_pos = find_flag("--exclude-tools").expect("excludeTools flag");
        assert_eq!(argv_lines[exclude_pos + 1], "bash");
        assert!(
            exclude_pos > tools_pos,
            "deny-after-allow ordering: {argv_lines:?}"
        );
        // ADR-0026 decision 3: children opt out of the global context file.
        let env_text = std::fs::read_to_string(dump.join("env.txt")).expect("env dump");
        assert!(
            env_text
                .lines()
                .any(|line| line == "RPI_NO_GLOBAL_CONTEXT=1"),
            "child env carries the global-context opt-out: {env_text}"
        );
    }

    // ---- TE18 Scenario: pre-spawn tool-face gate fails closed (FR-C) -----
    {
        let dump = sandbox.dump("gate-fail");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
        let result = execute(json!({
            "agent": "gater",
            "task": "needs web_search",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        // ADR-0017 wording (same source as the child-side diagnostic), with
        // the missing name — the child never started.
        assert!(
            text.contains("Agent 'gater' requested unavailable child tools: web_search."),
            "{text}"
        );
        assert!(text.contains("strict allowlist"), "{text}");
        assert!(
            !dump.join("argv.txt").exists(),
            "the gate must refuse before spawn: no child dump"
        );
    }

    // ---- #55 Scenario: intercom coordination detach on a supervisor ask
    // ---- (issue #55: the blocking foreground run must detach, surface
    // ---- the ask as a triggerTurn message, and deliver the completion
    // ---- from the background continuation) ----------------------------
    {
        let dump = sandbox.dump("detach");
        rpi_test_env::set_var("RPI_E2E_DUMP_DIR", &dump);
        rpi_test_env::set_var("RPI_E2E_MODE", "slow");
        rpi_test_env::set_var("RPI_E2E_SLOW_MS", "4000");
        SENT_MESSAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        SENT_MESSAGE_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();

        // Watcher: snapshot the existing scout channels, then wait for THIS
        // run's NEW channel and drop a blocking need_decision ask into its
        // requests inbox (mtime heuristics misfire when an earlier scenario's
        // channel is still fresh — identity, not freshness).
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
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while std::time::Instant::now() < deadline {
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
                        requests.join("req-e2e.json"),
                        json!({
                            "type": "subagent.supervisor.request",
                            "id": "req-e2e",
                            "createdAt": "2026-09-29T00:00:01.000Z",
                            "reason": "need_decision",
                            "message": "Subagent needs a decision\nRun: e2e\nAgent: scout\nChild index: 0\n\nShip or hold?",
                            "orchestratorSessionId": "",
                            "runId": "e2e",
                            "agent": "scout",
                            "childIndex": 0,
                        })
                        .to_string(),
                    );
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            false
        });

        let started = std::time::Instant::now();
        let result = execute(json!({
            "agent": "scout",
            "task": "slow run that asks",
            "timeoutMs": 30000,
            "artifacts": false
        }));
        let elapsed = started.elapsed();
        assert!(ask_writer.join().unwrap(), "watcher found the channel");
        // Detached receipt — the dispatch returned BEFORE the 4s slow child
        // finished (the wait loop's ask poll broke it out).
        assert_eq!(result["isError"], Value::Bool(false), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Detached for intercom coordination"),
            "{text}"
        );
        assert!(
            elapsed.as_secs() < 4,
            "dispatch returned before the child finished: {elapsed:?}"
        );

        // The ask surfaced as a triggerTurn session message with the reply
        // hint naming the request id.
        let calls_seen = SENT_MESSAGE_CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let ask_call = calls_seen
            .iter()
            .find(|args| args["message"]["customType"] == json!("subagent_supervisor_request"))
            .expect("the ask surfaced as a session message");
        assert_eq!(ask_call["options"]["triggerTurn"], json!(true));
        let content = ask_call["message"]["content"].as_str().unwrap();
        assert!(content.contains("Ship or hold?"), "{content}");
        assert!(
            content.contains(
                "Reply with: subagent_supervisor({ action: \"reply\", replyTo: \"req-e2e\""
            ),
            "{content}"
        );

        // The detached continuation drives the child to completion: the
        // subagent-notify session message lands after the 4s slow window.
        let notify_deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let messages = SENT_MESSAGES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if messages
                .iter()
                .any(|m| m["customType"] == json!("subagent-notify"))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < notify_deadline,
                "completion notify arrived from the detached continuation"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        rpi_test_env::remove_var("RPI_E2E_SLOW_MS");
        rpi_test_env::set_var("RPI_E2E_MODE", "ok");
    }

    // Final sweep: nothing left running.
    assert!(
        assert_no_rpi_subagent_children(),
        "no residual children at end"
    );
    // Resume runs inherit scout's `output: context.md`; the run-id suffix
    // lands them in the crate directory. Remove the test residue.
    if let Ok(entries) = std::fs::read_dir(env!("CARGO_MANIFEST_DIR")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("context.") && name.ends_with(".md") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir_all(&sandbox.root);
}

/// TE14: one line per child invocation (`<mode> <model>`) appended by the
/// fixed child — proves "zero second spawn" for the replay guard (task §6 A1).
fn spawn_log(dump: &Path) -> Vec<String> {
    std::fs::read_to_string(dump.join("spawns.txt"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn find_latest_jsonl(dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize, best: &mut Option<(std::time::SystemTime, PathBuf)>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                walk(&path, depth + 1, best);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(modified) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
                continue;
            };
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                *best = Some((modified, path));
            }
        }
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    walk(dir, 0, &mut best);
    best.map(|(_, path)| path)
}
