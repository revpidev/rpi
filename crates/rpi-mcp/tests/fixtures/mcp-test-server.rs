//! Test-only stdio MCP server used by `tests/stdio.rs` (counterpart of
//! `packages/mcp/test/fixtures/stdio-server.mjs` @ b4afdddf).
//!
//! Modes:
//! - default: LF-delimited JSON-RPC echo server; exits on stdin EOF.
//! - `--stubborn`: ignores SIGTERM and stdin EOF, spawns a grandchild (itself
//!   with `--grandchild`) that keeps running, so shutdown must reap the whole
//!   process group.
//! - `--parent`: spawns a grandchild and serves MCP normally.
//! - `--exiting-parent`: exits after spawning a SIGTERM-resistant grandchild.
//! - `--escaping-launcher`: hands stdout/stderr to a helper in another process
//!   group, then exits on stdin EOF (the helper keeps the pipes open).
//! - `--exiting-wrapper`: starts a helper with its own stdio, then exits.
//! - `--exiting-wrapper-holding-pipes`: starts a same-group helper that
//!   inherits stdout/stderr, then exits.
//! - `--grandchild` / `--stubborn-grandchild`: sleep forever.

use std::io::{BufRead, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|arg| arg == "--grandchild" || arg == "--stubborn-grandchild")
    {
        #[cfg(unix)]
        if args.iter().any(|arg| arg == "--stubborn-grandchild") {
            // SAFETY: the process is single-threaded at this point and the
            // handler only ignores SIGTERM (async-signal-safe).
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
            }
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
    let escaping_launcher = args.iter().any(|arg| arg == "--escaping-launcher");
    let exiting_wrapper = args.iter().any(|arg| arg == "--exiting-wrapper");
    let exiting_wrapper_holding_pipes = args
        .iter()
        .any(|arg| arg == "--exiting-wrapper-holding-pipes");
    if escaping_launcher || exiting_wrapper || exiting_wrapper_holding_pipes {
        let mut command = std::process::Command::new(std::env::current_exe().expect("current exe"));
        command.arg("--grandchild");
        if escaping_launcher {
            command.stdin(std::process::Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
        } else if exiting_wrapper_holding_pipes {
            command.stdin(std::process::Stdio::null());
        } else {
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
        #[allow(clippy::zombie_processes)]
        let child = command.spawn().expect("spawn helper");
        eprintln!("helper {}", child.id());
        if exiting_wrapper || exiting_wrapper_holding_pipes {
            std::thread::sleep(std::time::Duration::from_millis(50));
            return;
        }
        // Wait for stdin EOF, then exit while the helper holds the pipes.
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }
    let stubborn = args.iter().any(|arg| arg == "--stubborn");
    #[cfg(unix)]
    if stubborn {
        // SAFETY: the process is single-threaded at this point and the
        // handler only ignores SIGTERM (async-signal-safe).
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    let parent = args.iter().any(|arg| arg == "--parent");
    let exiting_parent = args.iter().any(|arg| arg == "--exiting-parent");
    if stubborn || parent || exiting_parent {
        // The grandchild must outlive this server; the transport's process
        // group kill reaps it on shutdown, so it is intentionally not waited.
        #[allow(clippy::zombie_processes)]
        let child = std::process::Command::new(std::env::current_exe().expect("current exe"))
            .arg(if exiting_parent {
                "--stubborn-grandchild"
            } else {
                "--grandchild"
            })
            .spawn()
            .expect("spawn grandchild");
        eprintln!("grandchild {}", child.id());
    }
    if exiting_parent {
        eprintln!("server {}", std::process::id());
        return;
    }
    eprintln!("stdio fixture ready");
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                if stubborn {
                    // Ignore stdin EOF: only a signal can stop this server.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
                return;
            }
            Ok(_) => {}
            Err(_) => return,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let method = message
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let Some(id) = message.get("id") else {
            // Notification.
            continue;
        };
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "stdio-fixture", "version": "1.0.0"},
            }),
            "tools/list" => serde_json::json!({
                "tools": [{"name": "echo", "inputSchema": {"type": "object"}}],
            }),
            "tools/call" => {
                let text = message
                    .get("params")
                    .and_then(|params| params.get("arguments"))
                    .and_then(|args| args.get("text"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                serde_json::json!({"content": [{"type": "text", "text": text}]})
            }
            _ => {
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("Method not found: {method}")},
                });
                println!("{response}");
                let _ = std::io::stdout().flush();
                continue;
            }
        };
        let response = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
        println!("{response}");
        let _ = std::io::stdout().flush();
    }
}
