//! In-process tool surface integration: management actions, schema shape,
//! ADR-0016/async rejections — against a fake host (`install_for_test`,
//! one install per binary because of the OnceLock plugin state; the
//! `integration_wiring` pattern).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use abi_stable::std_types::RVec;
use rpi_ext_host::native::{PluginCookie, RpiHostCalls};
use serde_json::{Value, json};

/// Fake host state: answers the host calls the plugin makes.
struct FakeHost {
    cwd: PathBuf,
    model: Value,
    tools: Vec<String>,
    /// `events.emit` payloads (`{channel, data}`) in emission order.
    events: Mutex<Vec<Value>>,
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
        "events.emit" => {
            if let Some(args) = parsed.get("args") {
                host.events
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(args.clone());
            }
            json!({ "ok": true })
        }
        "ctx.cwd" => json!({ "ok": host.cwd.to_string_lossy() }),
        "ctx.model" => json!({ "ok": host.model }),
        "getAllTools" => {
            json!({ "ok": host.tools.iter().map(|name| json!({"name": name})).collect::<Vec<_>>() })
        }
        _ => json!({ "error": { "kind": "unknownMethod", "message": method } }),
    };
    RVec::from(serde_json::to_vec(&response).unwrap_or_default())
}

fn sandbox() -> PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "rpi-sub-integration-{}-{nonce}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("proj/.rpi")).unwrap();
    dir
}

fn install(host: Arc<FakeHost>) {
    // Keep the host alive for the process lifetime (the `integration_wiring`
    // mem::forget pattern).
    let response = rpi_ext_subagents::install_for_test(
        RpiHostCalls {
            call: fake_host_call,
        },
        Arc::into_raw(host) as PluginCookie,
    );
    assert_eq!(response.get("ok"), Some(&Value::Bool(true)), "{response}");
}

fn execute(params: Value) -> Value {
    rpi_ext_subagents::execute_for_test(&params)
}

#[test]
fn tool_surface_integration() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    let dir = sandbox();
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", dir.join("agent"));
    rpi_test_env::set_var("RPI_SUBAGENT_RPI_BINARY", "/nonexistent-rpi");
    // TE05: pin the foreground default (asyncByDefault defaults to true with
    // FR-P1-04); the async path has its own assertions above.
    std::fs::create_dir_all(dir.join("agent").join("extensions").join("subagent")).unwrap();
    std::fs::write(
        dir.join("agent")
            .join("extensions")
            .join("subagent")
            .join("config.json"),
        r#"{"asyncByDefault": false}"#,
    )
    .unwrap();
    let host = Arc::new(FakeHost {
        cwd: dir.join("proj"),
        model: json!({"provider": "faux", "id": "faux-1"}),
        tools: vec![
            "read".into(),
            "bash".into(),
            "edit".into(),
            "write".into(),
            "grep".into(),
            "find".into(),
            "ls".into(),
            "subagent".into(),
        ],
        events: Mutex::new(Vec::new()),
    });
    install(host.clone());
    let emitted = |channel: &str| -> Vec<Value> {
        host.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|args| args.get("channel").and_then(Value::as_str) == Some(channel))
            .filter_map(|args| args.get("data").cloned())
            .collect()
    };

    // TE15 (R7.1.3.1 / A-R4): a fatal user definition is isolated and
    // surfaced by list/doctor instead of hiding the rest of the catalog.
    let user_agents = dir.join("agent").join("agents");
    std::fs::create_dir_all(&user_agents).unwrap();
    std::fs::write(
        user_agents.join("broken-invalid-async.md"),
        "---\nname: broken-async\ndescription: d\nasync: maybe\n---\nb\n",
    )
    .unwrap();

    // list: six builtins under an isolated agent dir.
    let result = execute(json!({ "action": "list" }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let text = result["content"][0]["text"].as_str().unwrap();
    for name in [
        "delegate",
        "oracle",
        "researcher",
        "reviewer",
        "scout",
        "worker",
    ] {
        assert!(text.contains(&format!("- {name} (builtin")), "{text}");
    }
    assert!(text.contains("aliases: advisor"));
    assert!(text.contains("Invalid agent definitions:"), "{text}");
    assert!(
        text.contains(
            "broken-invalid-async.md (user): Agent 'broken-async' has invalid async frontmatter; expected true or false."
        ),
        "{text}"
    );

    // get with alias resolution.
    let result = execute(json!({ "action": "get", "agent": "advisor" }));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Agent: oracle (builtin)"), "{text}");

    // get on unknown agent.
    let result = execute(json!({ "action": "get", "agent": "nope" }));
    assert_eq!(result["isError"], Value::Bool(true));
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Unknown agent: nope")
    );

    // doctor sections.
    let result = execute(json!({ "action": "doctor" }));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Runtime:"));
    assert!(text.contains("Discovery:"));
    assert!(text.contains("- invalid agent "), "{text}");
    assert!(text.contains("Depth / budget:"));

    // workflowScript placeholder fails loudly (ADR-0016).
    let result = execute(json!({ "workflowScript": "return runs.run('x', {})" }));
    assert_eq!(result["isError"], Value::Bool(true));
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ADR-0016")
    );

    // V110-04 R110-S24 (#3320, structured equivalent): `options.script` is
    // refused instead of silently ignored; next to a named workflow the
    // upstream conflict message is kept verbatim; `workflow: true` names the
    // structured alternative (no JavaScript engine, ADR-0016).
    let result = execute(
        json!({ "workflow": "parallel", "args": { "tasks": [{ "agent": "scout", "task": "x" }] }, "options": { "script": "return 1;" } }),
    );
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(
        text,
        "subagent: options.script replaces workflow; pass only one of them."
    );
    for params in [
        json!({ "agent": "scout", "task": "x", "options": { "script": "return 1;" } }),
        json!({ "workflow": true, "async": true, "options": { "script": "return 1;" } }),
    ] {
        let result = execute(params);
        assert_eq!(result["isError"], Value::Bool(true), "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("options.script is not supported in rpi (see ADR-0016)")
                && text.contains("workflow: \"parallel\""),
            "{text}"
        );
    }
    let result = execute(json!({ "workflow": true, "async": true }));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("workflow: true runs the inline ```js workflow block")
            && text.contains("workflow: \"parallel\" with args.tasks"),
        "{text}"
    );

    // V110-04 R110-S02 (#3285): exact "null" / workflow "false" placeholders
    // are omitted fields, so a management call still resolves.
    let result = execute(
        json!({ "action": "list", "id": "null", "workflow": "false", "options": { "search": "null" } }),
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");

    // async:true starts a background run (FR-P1-04): immediate receipt,
    // not an error; the run itself fails fast on the missing binary but the
    // receipt already returned.
    let result = execute(json!({ "agent": "scout", "task": "t", "async": true }));
    assert_eq!(result["isError"], Value::Bool(false));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Background run") && text.contains("started"),
        "{text}"
    );
    assert!(result["details"]["statusFile"].is_string());

    // status before any run.
    let result = execute(json!({ "action": "status" }));
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Foreground runs (this session):")
    );

    // Single delegation with a missing binary fails fast with a clear error.
    let result = execute(json!({ "agent": "scout", "task": "look around", "timeoutMs": 2000 }));
    assert_eq!(result["isError"], Value::Bool(true));
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Failed to spawn subagent process"), "{text}");
    // details carry the run identity even for spawn failures.
    assert_eq!(result["details"]["mode"], "single");
    assert_eq!(result["details"]["timeoutMs"], json!(2000));

    // V110-04 R110-S18 (#3318): the foreground child reported its lifecycle
    // on the host event bus — `started`, then the terminal phase for the same
    // run id — with the rpi payload shape plus the upstream field aliases,
    // and never the task prompt (upstream single-execution.part-1.test.ts
    // "emits task:subagent:lifecycle for a foreground run that completes and
    // for one that fails").
    let run_id = result["details"]["runId"].as_str().unwrap().to_string();
    let lifecycle = emitted("task:subagent:lifecycle");
    assert_eq!(lifecycle.len(), 2, "{lifecycle:?}");
    assert_eq!(lifecycle[0]["type"], "task:subagent:lifecycle");
    assert_eq!(lifecycle[0]["phase"], "started");
    assert_eq!(lifecycle[0]["status"], "started");
    assert_eq!(lifecycle[0]["mode"], "foreground");
    assert_eq!(lifecycle[0]["runId"], run_id.as_str());
    assert_eq!(lifecycle[0]["id"], run_id.as_str());
    assert_eq!(lifecycle[0]["agent"], "scout");
    assert!(lifecycle[0].get("success").is_none(), "{lifecycle:?}");
    assert_eq!(lifecycle[1]["phase"], "failed");
    assert_eq!(lifecycle[1]["status"], "failed");
    assert_eq!(lifecycle[1]["runId"], run_id.as_str());
    assert_eq!(lifecycle[1]["success"], Value::Bool(false));
    for event in &lifecycle {
        let serialized = event.to_string();
        assert!(!serialized.contains("look around"), "{serialized}");
        assert!(!serialized.contains("Secret"), "{serialized}");
    }
    // V110-04 R110-S17 (#3324/#3335): a launch label is the description and
    // names the child session (`agent: label`).
    let result = execute(
        json!({ "agent": "scout", "task": "look around again", "label": "Fix login redirect" }),
    );
    assert_eq!(result["isError"], Value::Bool(true));
    let run_id = result["details"]["runId"].as_str().unwrap().to_string();
    let lifecycle = emitted("task:subagent:lifecycle");
    let phases: Vec<&str> = lifecycle
        .iter()
        .filter(|event| event["runId"] == run_id.as_str())
        .map(|event| event["phase"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(phases, ["started", "failed"]);
    for event in lifecycle
        .iter()
        .filter(|event| event["runId"] == run_id.as_str())
    {
        assert_eq!(event["description"], "Fix login redirect", "{event}");
        assert!(!event.to_string().contains("look around again"), "{event}");
    }
    // V110-04 R110-S17: a labeled async launch announces itself on
    // `subagent:async-started` with the label as `description` (upstream
    // "names a labeled direct async launch in its async-started event").
    let result = execute(
        json!({ "agent": "scout", "task": "async look", "label": "Check parser", "async": true }),
    );
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    let async_id = result["details"]["runId"].as_str().unwrap().to_string();
    let mut started = Vec::new();
    for _ in 0..100 {
        started = emitted("subagent:async-started")
            .into_iter()
            .filter(|event| event["id"] == async_id.as_str())
            .collect();
        if !started.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["runId"], async_id.as_str());
    assert_eq!(started[0]["mode"], "single");
    assert_eq!(started[0]["agent"], "scout");
    assert_eq!(started[0]["description"], "Check parser");
    assert!(started[0].get("workflowKey").is_none(), "{started:?}");
    assert!(
        !started[0].to_string().contains("async look"),
        "{started:?}"
    );
    // The status step carries the label (`formatStepLine` renders it as
    // `label (agent)` — pinned by the background/fleet unit tests).
    let status_file = result["details"]["statusFile"].as_str().unwrap();
    let status: Value =
        serde_json::from_str(&std::fs::read_to_string(status_file).unwrap()).unwrap();
    assert_eq!(status["steps"][0]["label"], "Check parser");

    // Round-2 review B1/B2: every task/step agent resolves before any
    // dispatch-side side effect, in both the foreground and the async
    // paths — a misspelled later name is an immediate tool error with no
    // receipt and no chain directory.
    let chain_root = dir.join("proj/.rpi/subagents/chain-runs");
    let chain_dirs_before = std::fs::read_dir(&chain_root)
        .map(|entries| entries.count())
        .unwrap_or(0);
    for params in [
        json!({
            "tasks": [
                {"agent": "scout", "task": "t"},
                {"agent": "nonexistent", "task": "t"}
            ]
        }),
        json!({
            "tasks": [
                {"agent": "scout", "task": "t"},
                {"agent": "nonexistent", "task": "t"}
            ],
            "async": true
        }),
        json!({
            "steps": [
                {"agent": "scout", "task": "t"},
                {"agent": "nonexistent", "task": "t"}
            ]
        }),
        json!({
            "steps": [
                {"agent": "scout", "task": "t"},
                {"agent": "nonexistent", "task": "t"}
            ],
            "async": true
        }),
    ] {
        let result = execute(params.clone());
        assert_eq!(result["isError"], Value::Bool(true), "{params}: {result}");
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Unknown agent 'nonexistent'"),
            "{params}: {result}"
        );
        assert!(
            result["details"]["statusFile"].is_null(),
            "{params}: a failed preflight must not return a run receipt: {result}"
        );
        // The error keeps the requested composition mode so the card renders
        // as the composite the caller asked for (round-2 review note).
        let expected_mode = if params.get("tasks").is_some() {
            "parallel"
        } else {
            "chain"
        };
        assert_eq!(
            result["details"]["mode"], expected_mode,
            "{params}: {result}"
        );
    }
    let chain_dirs_after = std::fs::read_dir(&chain_root)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        chain_dirs_before, chain_dirs_after,
        "a failed step preflight must not create a chain directory"
    );

    // subagent_wait nonBlocking: the receipt must carry `details` — the
    // host deserializes every tool result into AgentToolResult, where a
    // missing details used to fail the whole execution with
    // "missing field `details`".
    let result =
        rpi_ext_subagents::execute_tool_for_test("subagent_wait", &json!({ "nonBlocking": true }));
    assert_eq!(result["isError"], Value::Bool(false), "{result}");
    assert_eq!(
        result["details"]["mode"], "management",
        "nonBlocking receipt carries management details: {result}"
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("without blocking")
    );

    // TE38 W0 (admission ordering, #2326/#2101 semantics + W1's #2081
    // preflight): a worktree dispatch against a dirty git tree is rejected
    // BEFORE any run state — no receipt (`statusFile`), no run started.
    // The rejection ordering (parse → collisions → worktree preflight →
    // budget → capacity → start_run) is the structural guarantee; this
    // pins the observable contract.
    let proj = dir.join("proj");
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@t"],
        vec!["config", "user.name", "t"],
    ] {
        let output = std::process::Command::new("git")
            .args(&args)
            .current_dir(&proj)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
    std::fs::write(proj.join("base.txt"), "base").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-q", "-m", "base"]] {
        let output = std::process::Command::new("git")
            .args(&args)
            .current_dir(&proj)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }
    std::fs::write(proj.join("untracked.txt"), "dirty").unwrap();
    let result = execute(json!({
        "tasks": [{ "agent": "scout", "task": "t" }],
        "worktree": true,
        "async": true
    }));
    assert_eq!(result["isError"], Value::Bool(true), "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("clean git working tree"),
        "{result}"
    );
    assert!(
        result["details"]["statusFile"].is_null(),
        "rejected admission must not return a run receipt: {result}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ADR-0021: the orchestration skill ships localized bodies (no workflowScript
// teaching). The layout marker must upgrade a pre-marker v1 byte-exact install
// in place, and must leave a same-marker directory (user-customized) alone.
// Uses the directory-parameterized installer: the agent-dir env var is
// process-global, so routing through it would race concurrent tests.
#[test]
fn orchestration_skill_marker_gates_upgrade_and_reinstall() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    let dir = sandbox();
    let agent_dir = dir.join("agent");
    // Legacy pre-v3 install under `skills/pi-subagents`: upstream v1 body
    // mentioning workflowScript, no marker. The install must move the skill
    // to `skills/rpi-subagents` and remove the provably-ours legacy copy.
    let legacy_dir = agent_dir.join("skills").join("pi-subagents");
    std::fs::create_dir_all(legacy_dir.join("references")).unwrap();
    std::fs::write(
        legacy_dir.join("SKILL.md"),
        "---\nname: pi-subagents\n---\n\nUse `workflowScript` for all execution.\n",
    )
    .unwrap();

    rpi_ext_subagents::test_support::install_orchestration_skill_at(&agent_dir);

    let skill_dir = agent_dir.join("skills").join("rpi-subagents");
    std::fs::create_dir_all(skill_dir.join("references")).unwrap();
    std::fs::write(skill_dir.join("references").join("retired.md"), "old").unwrap();
    std::fs::write(skill_dir.join(".rpi-layout-version"), "3").unwrap();
    rpi_ext_subagents::test_support::install_orchestration_skill_at(&agent_dir);
    assert!(
        !skill_dir.join("references").join("retired.md").exists(),
        "retired references are pruned on upgrade"
    );
    let upgraded = std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
    assert!(!upgraded.contains("workflowScript"), "{upgraded}");
    assert!(upgraded.contains("tasks"), "{upgraded}");
    for name in ["orchestration.md", "prompting-and-roles.md"] {
        let body = std::fs::read_to_string(skill_dir.join("references").join(name)).unwrap();
        assert!(
            !body.contains("workflowScript"),
            "{name} still teaches workflowScript"
        );
    }
    assert_eq!(
        std::fs::read_to_string(skill_dir.join(".rpi-layout-version")).unwrap(),
        "4"
    );
    assert!(
        !legacy_dir.exists(),
        "legacy ours-directory must be removed"
    );

    // User customization at the current layout version must survive a
    // reinstall.
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: rpi-subagents\n---\n\nCustomized locally.\n",
    )
    .unwrap();
    rpi_ext_subagents::test_support::install_orchestration_skill_at(&agent_dir);
    assert_eq!(
        std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        "---\nname: rpi-subagents\n---\n\nCustomized locally.\n"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// A user-customized legacy `skills/pi-subagents` directory (no marker, no
// upstream v1 workflowScript signature) is left untouched by the rename
// cleanup: only provably-ours installs are removed.
#[test]
fn orchestration_skill_legacy_user_copy_is_preserved() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    let dir = sandbox();
    let agent_dir = dir.join("agent");
    let legacy_dir = agent_dir.join("skills").join("pi-subagents");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(
        legacy_dir.join("SKILL.md"),
        "---\nname: pi-subagents\n---\n\nMy own local tweaks.\n",
    )
    .unwrap();

    rpi_ext_subagents::test_support::install_orchestration_skill_at(&agent_dir);

    assert_eq!(
        std::fs::read_to_string(legacy_dir.join("SKILL.md")).unwrap(),
        "---\nname: pi-subagents\n---\n\nMy own local tweaks.\n"
    );
    assert!(
        agent_dir
            .join("skills/rpi-subagents")
            .join("SKILL.md")
            .is_file()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
