//! Integration tests for the bash tool and bash-executor.
//!
//! Ports of `test/tools.test.ts` bash tests (§15.1) and bash-executor tests.
//! These spawn real child processes (echo, sleep, printf) — no network.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rpi::tools::bash::{
    BashExecOptions, BashSpawnContext, BashToolOptions, create_bash_tool,
    create_local_bash_operations,
};
use rpi::tools::bash_executor::{BashExecutorOptions, execute_bash};
use rpi::tools::{SessionEnv, ToolContext};
use rpi_agent::types::AgentTool;
use tokio_util::sync::CancellationToken;

fn test_ctx() -> ToolContext {
    ToolContext {
        cwd: PathBuf::from("."),
        session_env: None,
        current_model: None,
    }
}

/// Helper: run a bash tool command and return the text output or error message.
async fn run_bash(
    tool: &Arc<dyn AgentTool>,
    command: &str,
    timeout: Option<f64>,
) -> Result<String, String> {
    match run_bash_result(tool, command, timeout).await {
        Ok((text, _is_error, _structured)) => Ok(text),
        Err(e) => Err(e),
    }
}

/// Helper: run a bash tool command and return the result even when the
/// command exited non-zero (which is now an error *result*, matching
/// bash.ts:386-407).
async fn run_bash_result(
    tool: &Arc<dyn AgentTool>,
    command: &str,
    timeout: Option<f64>,
) -> Result<(String, bool, Option<serde_json::Value>), String> {
    let mut params = serde_json::json!({ "command": command });
    if let Some(t) = timeout {
        params["timeout"] = serde_json::json!(t);
    }
    match tool
        .execute("test-call", params, CancellationToken::new(), None)
        .await
    {
        Ok(result) => {
            let text = result
                .content
                .iter()
                .map(|c| match c {
                    rpi_ai::types::ToolResultContent::Text(t) => t.text.clone(),
                    _ => String::new(),
                })
                .collect::<Vec<_>>()
                .join("");
            Ok((
                text,
                result.is_error == Some(true),
                result.structured_content,
            ))
        }
        Err(e) => Err(format!("{e}")),
    }
}

mod bash_tool_tests {
    use super::*;

    #[tokio::test]
    async fn test_simple_echo() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let out = run_bash(&tool, "echo 'test output'", None).await;
        assert!(out.unwrap().contains("test output"));
    }

    #[tokio::test]
    async fn test_exit_1_error() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        // bash.ts:386-407: a non-zero exit is an error result with the
        // structured result attached (V16-07 FR-D R2).
        let (text, is_error, structured) = run_bash_result(&tool, "exit 1", None).await.unwrap();
        assert!(text.contains("Command exited with code 1"), "got: {text}");
        assert!(is_error);
        assert_eq!(structured.unwrap()["exit_code"], serde_json::json!(1));
    }

    #[test]
    fn structured_output_schema_is_declared() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let schema = tool.output_schema().expect("bash outputSchema");
        let required = schema["required"].as_array().expect("required");
        assert!(required.contains(&serde_json::json!("output")));
        assert!(required.contains(&serde_json::json!("truncated")));
        assert!(required.contains(&serde_json::json!("exit_code")));
        assert!(required.contains(&serde_json::json!("wall_time_seconds")));
    }

    #[tokio::test]
    async fn structured_output_reports_output_and_empty_string() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let (_, _, structured) = run_bash_result(&tool, "printf 'hello'", None)
            .await
            .unwrap();
        let structured = structured.expect("structured content");
        assert_eq!(structured["output"], serde_json::json!("hello"));
        assert_eq!(structured["truncated"], serde_json::json!(false));
        assert_eq!(structured["exit_code"], serde_json::json!(0));
        assert!(structured["wall_time_seconds"].as_f64().unwrap_or(-1.0) >= 0.0);

        let (_, _, structured) = run_bash_result(&tool, "true", None).await.unwrap();
        let structured = structured.expect("structured content");
        assert_eq!(structured["output"], serde_json::json!(""));
    }

    /// FR-D R2: >1 MiB keeps the first/last 512 KiB with an omission marker
    /// and a `full_output_path`.
    #[cfg(unix)]
    #[tokio::test]
    async fn structured_output_truncates_to_head_and_tail() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let (_, is_error, structured) = run_bash_result(&tool, "yes a | head -c 2000000", None)
            .await
            .unwrap();
        assert!(!is_error);
        let structured = structured.expect("structured content");
        assert_eq!(structured["truncated"], serde_json::json!(true));
        let output = structured["output"].as_str().expect("output");
        assert!(output.contains("bytes omitted"), "omission marker");
        assert!(
            output.len() <= 1024 * 1024 + 64,
            "head/tail budget: {}",
            output.len()
        );
        assert!(output.starts_with('a'), "keeps the head");
        assert!(structured["full_output_path"].is_string());
    }

    /// stdout and stderr are merged into a single output stream (bash.ts:124-125).
    #[tokio::test]
    async fn test_stdout_stderr_merged() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let out = run_bash(&tool, "echo out-line; echo err-line >&2", None)
            .await
            .unwrap();
        assert!(out.contains("out-line"), "missing stdout: {out}");
        assert!(out.contains("err-line"), "missing stderr: {out}");
    }

    /// Timeout validation (bash.ts:27-38): no default timeout; non-finite/<=0
    /// rejected; above 2^31-1 ms rejected with the exact maximum in the message.
    #[tokio::test]
    async fn test_invalid_timeout_validation() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let err = run_bash(&tool, "true", Some(-1.0)).await.unwrap_err();
        assert!(
            err.contains("Invalid timeout: must be a finite number of seconds"),
            "got: {err}"
        );
        let err = run_bash(&tool, "true", Some(2_147_484.0))
            .await
            .unwrap_err();
        assert!(
            err.contains("Invalid timeout: maximum is 2147483.647 seconds"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn test_timeout() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let err = run_bash(&tool, "sleep 5", Some(1.0)).await.unwrap_err();
        assert!(err.contains("timed out"), "got: {err}");
    }

    #[tokio::test]
    async fn test_cwd_does_not_exist() {
        let ctx = ToolContext {
            cwd: PathBuf::from("/nonexistent/path/xyz123"),
            session_env: None,
            current_model: None,
        };
        let tool = create_bash_tool(&ctx, BashToolOptions::default());
        let err = run_bash(&tool, "echo test", None).await.unwrap_err();
        assert!(
            err.contains("Working directory does not exist"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn test_spawn_error_bad_shell() {
        let tool = create_bash_tool(
            &test_ctx(),
            BashToolOptions {
                shell_path: Some("/nonexistent-shell-path-xyz123".into()),
                ..Default::default()
            },
        );
        let err = run_bash(&tool, "echo test", None).await.unwrap_err();
        assert!(err.contains("Custom shell path not found"), "got: {err}");
    }

    #[tokio::test]
    async fn test_command_prefix() {
        let tool = create_bash_tool(
            &test_ctx(),
            BashToolOptions {
                command_prefix: Some("echo PREFIX".into()),
                ..Default::default()
            },
        );
        let out = run_bash(&tool, "echo CMD", None).await.unwrap();
        assert!(out.contains("PREFIX"), "out: {out}");
        assert!(out.contains("CMD"), "out: {out}");
    }

    #[tokio::test]
    async fn test_no_prefix() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let out = run_bash(&tool, "echo hello", None).await.unwrap();
        assert!(out.contains("hello"));
    }

    #[tokio::test]
    async fn test_trailing_newline_not_extra_line() {
        // 4000 lines with trailing newline → totalLines should be 4000 not 4001.
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let params =
            serde_json::json!({ "command": "for i in $(seq 1 4000); do echo \"line $i\"; done" });
        let result = tool
            .execute("test", params, CancellationToken::new(), None)
            .await
            .unwrap();
        // Check details for totalLines.
        if let Some(truncation) = result.details.get("truncation") {
            let total = truncation["totalLines"].as_u64().unwrap();
            assert_eq!(total, 4000, "trailing newline should not add extra line");
        }
    }

    #[tokio::test]
    async fn test_cross_chunk_utf8() {
        // The streaming UTF-8 decoder must handle multi-byte chars that arrive
        // in separate chunks.
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let out = run_bash(&tool, "printf '\\xc3\\xa9'", None).await.unwrap();
        assert!(out.contains('\u{00E9}'), "out: {out}");
    }

    #[tokio::test]
    async fn test_line_truncation_writes_temp_file() {
        // Generate enough output to exceed line limit (2000 lines).
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let params =
            serde_json::json!({ "command": "for i in $(seq 1 5000); do echo \"line $i\"; done" });
        let result = tool
            .execute("test", params, CancellationToken::new(), None)
            .await
            .unwrap();
        assert!(
            result.details.get("truncation").is_some(),
            "should be truncated"
        );
        let full_path = result
            .details
            .get("fullOutputPath")
            .and_then(|v| v.as_str());
        assert!(full_path.is_some(), "should have full output path");
        if let Some(path) = full_path {
            assert!(
                std::path::Path::new(path).exists(),
                "temp file should exist"
            );
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn test_truncated_timeout_includes_full_output() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let command = "for i in $(seq 1 5000); do echo \"line $i\"; done; sleep 5";
        let err = run_bash(&tool, command, Some(1.0)).await.unwrap_err();
        assert!(err.contains("timed out"), "got: {err}");
        assert!(err.contains("Full output:"), "should include path: {err}");
        // Clean up temp file if present.
        if let Some(idx) = err.find("Full output: ") {
            let path_str = err[idx + "Full output: ".len()..].trim_end_matches(']');
            let _ = std::fs::remove_file(path_str.trim());
        }
    }

    #[tokio::test]
    async fn test_spawn_hook_called() {
        let hook_called = Arc::new(Mutex::new(false));
        let hook_called2 = Arc::clone(&hook_called);

        let tool = create_bash_tool(
            &test_ctx(),
            BashToolOptions {
                spawn_hook: Some(Arc::new(move |ctx: BashSpawnContext| {
                    *hook_called2.lock().unwrap() = true;
                    // Inject a marker env var so we can verify it in the child.
                    let mut env = ctx.env;
                    env.insert("RPI_TEST_HOOK".into(), "yes".into());
                    // Change the command to verify rewrite.
                    BashSpawnContext {
                        command: "echo hooked".into(),
                        cwd: ctx.cwd,
                        env,
                    }
                })),
                ..Default::default()
            },
        );

        let out = run_bash(&tool, "echo original", None).await.unwrap();
        assert!(*hook_called.lock().unwrap(), "spawn hook should be called");
        assert!(out.contains("hooked"), "hooked command output: {out}");
    }

    #[tokio::test]
    async fn test_spawn_hook_can_modify_env() {
        let tool = create_bash_tool(
            &test_ctx(),
            BashToolOptions {
                spawn_hook: Some(Arc::new(|ctx: BashSpawnContext| {
                    let mut env = ctx.env;
                    env.insert("MY_TEST_VAR".into(), "hello123".into());
                    BashSpawnContext {
                        command: "echo $MY_TEST_VAR".into(),
                        cwd: ctx.cwd,
                        env,
                    }
                })),
                ..Default::default()
            },
        );
        let out = run_bash(&tool, "echo noop", None).await.unwrap();
        assert!(out.contains("hello123"), "env var injected: {out}");
    }

    #[tokio::test]
    async fn test_rpi_session_env_injected() {
        let ctx = ToolContext {
            cwd: PathBuf::from("."),
            session_env: Some(std::sync::Arc::new(std::sync::RwLock::new(SessionEnv {
                session_id: "test-session-123".into(),
                session_file: Some(PathBuf::from("/tmp/test.jsonl")),
                provider: Some("test-provider".into()),
                model: Some("test-model".into()),
                reasoning_level: Some("high".into()),
            }))),
            current_model: None,
        };
        let tool = create_bash_tool(&ctx, BashToolOptions::default());
        let out = run_bash(&tool, "env", None).await.unwrap();
        assert!(
            out.contains("RPI_SESSION_ID=test-session-123"),
            "out: {out}"
        );
        assert!(
            out.contains("RPI_SESSION_FILE=/tmp/test.jsonl"),
            "out: {out}"
        );
        assert!(out.contains("RPI_PROVIDER=test-provider"), "out: {out}");
        assert!(out.contains("RPI_MODEL=test-model"), "out: {out}");
        assert!(out.contains("RPI_REASONING_LEVEL=high"), "out: {out}");
    }

    static BASH_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct EnvRestore(Vec<(&'static str, Option<String>)>);

    impl EnvRestore {
        fn capture(keys: &[&'static str]) -> Self {
            Self(keys.iter().map(|&k| (k, std::env::var(k).ok())).collect())
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(val) => rpi_test_env::set_var(k, val),
                    None => rpi_test_env::remove_var(k),
                }
            }
        }
    }

    #[tokio::test]
    async fn test_rpi_env_stripped_when_no_session() {
        let _env_lock = BASH_ENV_LOCK.lock().await;
        let _restore = EnvRestore::capture(&["RPI_SESSION_ID", "RPI_MODEL"]);
        // Set a RPI_ var in the process env — the tool should strip it.
        rpi_test_env::set_var("RPI_SESSION_ID", "should_be_stripped");
        rpi_test_env::set_var("RPI_MODEL", "should_be_stripped_too");

        let ctx = ToolContext {
            cwd: PathBuf::from("."),
            session_env: None,
            current_model: None,
        };
        let tool = create_bash_tool(&ctx, BashToolOptions::default());
        let out = run_bash(&tool, "env", None).await.unwrap();
        assert!(
            !out.contains("should_be_stripped"),
            "RPI_ vars should be stripped: {out}"
        );
    }

    #[tokio::test]
    async fn test_expose_session_env_false() {
        let ctx = ToolContext {
            cwd: PathBuf::from("."),
            session_env: Some(std::sync::Arc::new(std::sync::RwLock::new(SessionEnv {
                session_id: "secret-session".into(),
                session_file: None,
                provider: None,
                model: None,
                reasoning_level: None,
            }))),
            current_model: None,
        };
        let tool = create_bash_tool(
            &ctx,
            BashToolOptions {
                expose_session_environment: false,
                ..Default::default()
            },
        );
        let out = run_bash(&tool, "env", None).await.unwrap();
        assert!(
            !out.contains("secret-session"),
            "session env should not be exposed: {out}"
        );
    }

    #[tokio::test]
    async fn test_session_env_resolved_per_command_start() {
        let _env_lock = BASH_ENV_LOCK.lock().await;
        let _restore = EnvRestore::capture(&["RPI_BASH_PROBE_VAR", "RPI_MODEL"]);
        // Requirements §3.3: the spawn env is resolved at every command start
        // (bash.ts `resolveSpawnContext` per execute), not snapshotted at tool
        // creation — a changed process env is picked up by the next command,
        // and the session values are re-injected over any inherited `RPI_*`.
        let ctx = ToolContext {
            cwd: PathBuf::from("."),
            session_env: Some(std::sync::Arc::new(std::sync::RwLock::new(SessionEnv {
                session_id: "per-command".into(),
                session_file: None,
                provider: None,
                model: Some("model-a".into()),
                reasoning_level: None,
            }))),
            current_model: None,
        };
        let tool = create_bash_tool(&ctx, BashToolOptions::default());

        rpi_test_env::set_var("RPI_BASH_PROBE_VAR", "first");
        let out1 = run_bash(&tool, "echo $RPI_BASH_PROBE_VAR", None)
            .await
            .unwrap();
        assert!(out1.contains("first"), "out1: {out1}");

        rpi_test_env::set_var("RPI_BASH_PROBE_VAR", "second");
        rpi_test_env::set_var("RPI_MODEL", "inherited-wrong");
        let out2 = run_bash(&tool, "echo $RPI_BASH_PROBE_VAR $RPI_MODEL", None)
            .await
            .unwrap();
        assert!(
            out2.contains("second"),
            "env re-resolved at the second command start: {out2}"
        );
        assert!(
            out2.contains("model-a"),
            "session env re-injected per command, inherited RPI_MODEL stripped: {out2}"
        );

        // A model switch takes effect immediately for the next command: the
        // tool rebuilt with the fresh SessionEnv resolves RPI_MODEL anew.
        let switched = create_bash_tool(
            &ToolContext {
                session_env: Some(std::sync::Arc::new(std::sync::RwLock::new(SessionEnv {
                    model: Some("model-b".into()),
                    ..ctx.session_env.clone().unwrap().read().unwrap().clone()
                }))),
                ..ctx
            },
            BashToolOptions::default(),
        );
        let out3 = run_bash(&switched, "echo $RPI_MODEL", None).await.unwrap();
        assert!(
            out3.contains("model-b"),
            "model switch effective at the next command start: {out3}"
        );
    }

    #[tokio::test]
    async fn test_coalesce_chatty_output() {
        // 5000 lines of output, count onUpdate calls — should be < 25 due to
        // throttling.
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());

        let update_count = Arc::new(Mutex::new(0u32));
        let uc2 = Arc::clone(&update_count);

        let callback = Box::new(move |_result| {
            *uc2.lock().unwrap() += 1;
        });

        let params =
            serde_json::json!({ "command": "for i in $(seq 1 5000); do echo \"line $i\"; done" });
        let _ = tool
            .execute("test", params, CancellationToken::new(), Some(callback))
            .await;

        let count = *update_count.lock().unwrap();
        assert!(
            count < 25,
            "update count should be < 25 due to throttling, got {count}"
        );
    }

    #[tokio::test]
    async fn test_aborted_command() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let token = CancellationToken::new();
        let token2 = token.clone();

        // Cancel after a short delay.
        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
            token2.cancel();
        });

        let params = serde_json::json!({ "command": "sleep 30" });
        let result = tool.execute("test", params, token, None).await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("aborted"), "got: {err}");
    }

    #[tokio::test]
    async fn test_create_local_bash_operations_exposed() {
        // Verify the function is callable and returns a working backend.
        let ops = create_local_bash_operations(None);
        let collected: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = Arc::clone(&collected);
        let on_data = move |data: Vec<u8>| {
            c2.lock().unwrap().extend_from_slice(&data);
        };
        let result = ops
            .exec(
                "echo hello",
                std::path::Path::new("."),
                BashExecOptions {
                    signal: CancellationToken::new(),
                    timeout: None,
                    env: None,
                },
                &on_data,
            )
            .await
            .unwrap();
        assert_eq!(result, Some(0));
        let binding = collected.lock().unwrap();
        let output = String::from_utf8_lossy(&binding);
        assert!(output.contains("hello"));
    }

    /// #9577 (`a8b3dd199`, tools.test.ts): signal-killed shells map to the
    /// conventional `128 + signal` exit codes instead of `None` (which the
    /// tool previously reported as success).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_signal_killed_commands_map_to_128_plus_signal() {
        let ops = create_local_bash_operations(None);
        for (signal, exit_code) in [("KILL", 137), ("TERM", 143)] {
            let result = ops
                .exec(
                    &format!("kill -{signal} $$"),
                    std::path::Path::new("."),
                    BashExecOptions {
                        signal: CancellationToken::new(),
                        timeout: None,
                        env: None,
                    },
                    &|_data: Vec<u8>| {},
                )
                .await
                .unwrap();
            assert_eq!(result, Some(exit_code), "signal {signal}");
        }
    }

    /// #9577: signal-terminated commands fail with the partial output
    /// preserved (no more silent success).
    #[cfg(unix)]
    #[tokio::test]
    async fn test_signal_killed_commands_rejected_with_partial_output() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        for (signal, exit_code) in [("KILL", 137), ("TERM", 143)] {
            let (text, is_error, structured) = run_bash_result(
                &tool,
                &format!("printf 'before-kill\\n'; kill -{signal} $$"),
                None,
            )
            .await
            .unwrap();
            assert!(text.contains("before-kill"), "partial output lost: {text}");
            assert!(is_error);
            assert!(
                text.contains(&format!("Command exited with code {exit_code}")),
                "signal {signal}: {text}"
            );
            assert_eq!(
                structured.expect("structured")["exit_code"],
                serde_json::json!(exit_code),
                "signal {signal}"
            );
        }
    }

    /// #9577: a custom operations backend resolving to a null exit code
    /// fails the command ("terminated without an exit code") with the
    /// partial output preserved.
    struct NullExitOperations;

    #[async_trait::async_trait]
    impl rpi::tools::bash::BashOperations for NullExitOperations {
        async fn exec(
            &self,
            _command: &str,
            _cwd: &std::path::Path,
            _options: BashExecOptions,
            on_data: &(dyn Fn(Vec<u8>) + Send + Sync),
        ) -> Result<Option<i32>, rpi::tools::bash::BashExecError> {
            on_data(b"partial\n".to_vec());
            Ok(None)
        }
    }

    #[tokio::test]
    async fn test_null_exit_code_from_custom_operations_rejected() {
        let tool = create_bash_tool(
            &test_ctx(),
            BashToolOptions {
                operations: Some(Arc::new(NullExitOperations)),
                ..Default::default()
            },
        );
        let err = run_bash(&tool, "remote", None).await.unwrap_err();
        assert!(err.contains("partial"), "partial output lost: {err}");
        assert!(
            err.contains("Command terminated without an exit code"),
            "got: {err}"
        );
    }
}

mod bash_executor_tests {
    use super::*;

    #[tokio::test]
    async fn test_ansi_stripped() {
        let ops = create_local_bash_operations(None);
        let result = execute_bash(
            "printf '\\033[31mred\\033[0m'",
            std::path::Path::new("."),
            ops.as_ref(),
            BashExecutorOptions {
                on_chunk: None,
                signal: CancellationToken::new(),
            },
        )
        .await
        .unwrap();

        assert!(result.output.contains("red"), "out: {}", result.output);
        assert!(
            !result.output.contains("\x1b[31m"),
            "ANSI should be stripped: {:?}",
            result.output
        );
    }

    #[tokio::test]
    async fn test_carriage_return_removed() {
        let ops = create_local_bash_operations(None);
        let result = execute_bash(
            "printf 'hello\\r\\nworld'",
            std::path::Path::new("."),
            ops.as_ref(),
            BashExecutorOptions {
                on_chunk: None,
                signal: CancellationToken::new(),
            },
        )
        .await
        .unwrap();

        assert!(
            !result.output.contains('\r'),
            "\\r should be removed: {:?}",
            result.output
        );
        assert!(result.output.contains("hello"), "out: {}", result.output);
        assert!(result.output.contains("world"), "out: {}", result.output);
    }

    #[tokio::test]
    async fn test_large_output_writes_temp_file() {
        // Generate > 50KB of output.
        let ops = create_local_bash_operations(None);
        let result = execute_bash(
            "for i in $(seq 1 6000); do echo \"padding line $i with extra text to fill bytes\"; done",
            std::path::Path::new("."),
            ops.as_ref(),
            BashExecutorOptions {
                on_chunk: None,
                signal: CancellationToken::new(),
            },
        )
        .await
        .unwrap();

        assert!(result.truncated, "output should be truncated");
        assert!(
            result.full_output_path.is_some(),
            "temp file should be created"
        );
        if let Some(ref path) = result.full_output_path {
            assert!(path.exists(), "temp file should exist");
            let _ = std::fs::remove_file(path);
        }
    }

    #[tokio::test]
    async fn test_abort_returns_cancelled() {
        let ops = create_local_bash_operations(None);
        let token = CancellationToken::new();
        let token2 = token.clone();

        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
            token2.cancel();
        });

        let result = execute_bash(
            "sleep 30",
            std::path::Path::new("."),
            ops.as_ref(),
            BashExecutorOptions {
                on_chunk: None,
                signal: token,
            },
        )
        .await
        .unwrap();

        assert!(result.cancelled, "should be cancelled");
        assert!(result.exit_code.is_none(), "exit code should be None");
    }

    #[tokio::test]
    async fn test_simple_command() {
        let ops = create_local_bash_operations(None);
        let result = execute_bash(
            "echo test123",
            std::path::Path::new("."),
            ops.as_ref(),
            BashExecutorOptions {
                on_chunk: None,
                signal: CancellationToken::new(),
            },
        )
        .await
        .unwrap();

        assert!(result.output.contains("test123"));
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.cancelled);
        assert!(!result.truncated);
    }

    /// #10504 (27c7b6ff4): a fake shell emitting fixed chunks; the streamed
    /// deltas are recorded for the chunk assertions.
    struct ChunkOperations {
        chunks: Vec<Vec<u8>>,
    }

    #[async_trait::async_trait]
    impl rpi::tools::bash::BashOperations for ChunkOperations {
        async fn exec(
            &self,
            _command: &str,
            _cwd: &std::path::Path,
            _options: BashExecOptions,
            on_data: &(dyn Fn(Vec<u8>) + Send + Sync),
        ) -> Result<Option<i32>, rpi::tools::bash::BashExecError> {
            for chunk in &self.chunks {
                on_data(chunk.clone());
            }
            Ok(Some(0))
        }
    }

    /// Runs the fake shell with the given chunks and returns
    /// `(output, streamed_deltas)`.
    async fn run_chunks(chunks: Vec<Vec<u8>>) -> (String, String) {
        let streamed = Arc::new(Mutex::new(Vec::new()));
        let streamed_for_cb = streamed.clone();
        let ops = ChunkOperations { chunks };
        let result = execute_bash(
            "custom",
            std::path::Path::new("."),
            &ops,
            BashExecutorOptions {
                on_chunk: Some(Box::new(move |delta| {
                    streamed_for_cb
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(delta.to_owned());
                })),
                signal: CancellationToken::new(),
            },
        )
        .await
        .unwrap();
        let joined = streamed.lock().unwrap_or_else(|e| e.into_inner()).join("");
        (result.output, joined)
    }

    #[tokio::test]
    async fn test_split_color_reset_inside_params() {
        let (output, streamed) = run_chunks(vec![
            b"\x1b[31mERROR: file.py:1\x1b[0".to_vec(),
            b"m\n".to_vec(),
        ])
        .await;
        assert_eq!(output, "ERROR: file.py:1\n");
        assert_eq!(streamed, "ERROR: file.py:1\n");
    }

    #[tokio::test]
    async fn test_split_color_code_right_after_esc() {
        let (output, streamed) =
            run_chunks(vec![b"before\x1b".to_vec(), b"[32mafter\n".to_vec()]).await;
        assert_eq!(output, "beforeafter\n");
        assert_eq!(streamed, "beforeafter\n");
    }

    #[tokio::test]
    async fn test_split_osc_before_terminator() {
        let (output, _streamed) = run_chunks(vec![
            b"a\x1b]0;window ".to_vec(),
            b"title\x1b".to_vec(),
            b"\\b\n".to_vec(),
        ])
        .await;
        assert_eq!(output, "ab\n");
    }

    #[tokio::test]
    async fn test_flush_incomplete_multibyte_character() {
        // The first byte of `é` (U+00E9) without its continuation.
        let (output, streamed) = run_chunks(vec![b"ok".to_vec(), vec![0xC3]]).await;
        assert_eq!(output, "ok\u{FFFD}");
        assert_eq!(streamed, "ok\u{FFFD}");
    }

    #[tokio::test]
    async fn test_long_unterminated_sequence_is_not_held_back() {
        let long = "x".repeat(300);
        let chunk = format!("\x1b]{long}").into_bytes();
        let (output, streamed) = run_chunks(vec![chunk]).await;
        // The introducer sits farther back than the pending window, so the
        // text streams as-is; sanitize drops the ESC.
        assert_eq!(streamed, format!("]{long}"));
        assert_eq!(output, format!("]{long}"));
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_after_shell_exit_preserves_exit_code() {
        let tool = create_bash_tool(&test_ctx(), BashToolOptions::default());
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run_bash(
                &tool,
                "while true; do echo tick; sleep 0.02; done & sleep 0.05; exit 3",
                Some(0.1),
            ),
        )
        .await
        .expect("bash execution did not finish")
        .expect_err("output stream timed out");
        assert!(error.contains("The shell exited with code 3"), "{error}");
        assert!(error.contains("background processes"), "{error}");
        assert!(
            error.contains("Command timed out after 0.1 seconds"),
            "{error}"
        );
    }
}

mod process_group_tests {
    use super::*;

    #[tokio::test]
    async fn test_no_zombie_after_cancel() {
        // Cancel a sleep command and verify the process group is cleaned up.
        let ops = create_local_bash_operations(None);
        let token = CancellationToken::new();
        let token2 = token.clone();

        tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
            token2.cancel();
        });

        let _ = ops
            .exec(
                "sleep 31416",
                std::path::Path::new("."),
                BashExecOptions {
                    signal: token,
                    timeout: None,
                    env: None,
                },
                &|_data: Vec<u8>| {},
            )
            .await;

        // Check that no "sleep 31416" processes remain. The bracket pattern
        // `[s]leep 30` avoids matching this probe's own `sh -c` command line,
        // which literally contains the search string. Poll up to ~5s —
        // under full parallel test load, signal propagation and process
        // reap can outrun a fixed sleep window (this flaked the gate).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg("pgrep -f '[s]leep 31416' || true")
                .output()
                .unwrap();
            let remaining = String::from_utf8_lossy(&output.stdout);
            if remaining.lines().filter(|l| !l.is_empty()).count() == 0 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no sleep 31416 processes should remain, found: {remaining}"
            );
        }
    }
}
