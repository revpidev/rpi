//! V110-03 FR-D R4 (R5.4.2) contract: a real `rpi --mode json -p` child is
//! aborted cooperatively by one SIGTERM to its process group — the plugin's
//! `signal_pid` first ladder step — emitting `agent_settled{aborted:true}` and
//! exiting 143 within the hard-settle budget, with no orphan in the group.
//! This is why `interrupt` chose SIGTERM over SIGINT (ADR-0052 decision 8,
//! [VARIANT]): the print-mode child installs a SIGTERM/SIGHUP handler that
//! calls `request_abort()`; SIGINT has no handler and would kill the child
//! without the clean `aborted` event.
//!
//! No plugin install (pure process contract), so this binary does not share
//! the OnceLock constraint. Skips when the `rpi` debug binary is missing
//! (`cargo build --workspace` first — the gate order does), like
//! `e2e_real_rpi.rs`.

// Unix-only contract: SIGTERM to a process group and `/proc` inspection
// have no Windows equivalent (the windows-tests workflow compiles every
// target on windows-latest).
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Cooperative-exit budget for the main path (R5.3.2: the real child's
/// cooperative exit returns within 1 s; the pre-task measurement was 0.5 s). The
/// plugin's own hard-settle deadline is 3 s; the measured value is printed.
const SIGTERM_EXIT_BUDGET: Duration = Duration::from_millis(1500);

fn target_dir() -> PathBuf {
    std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("target")
        })
}

fn rpi_binary() -> Option<PathBuf> {
    let binary = target_dir().join("debug").join("rpi");
    binary.is_file().then_some(binary)
}

fn write_chunk(stream: &mut TcpStream, payload: &str) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n{payload}\r\n", payload.len())?;
    stream.flush()
}

/// Stub OpenAI-completions server streaming one text delta every
/// `delta_ms` for a long time (chunked SSE), one thread per connection.
fn spawn_streaming_stub(delta_ms: u64) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub server");
    let address = listener.local_addr().expect("local addr").to_string();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut stream = stream;
                let _ = stream.set_nodelay(true);
                // Drain the request (headers + content-length body).
                let mut buffer = [0u8; 8192];
                let mut read = 0usize;
                let mut body_read = false;
                while !body_read {
                    match stream.read(&mut buffer[read..]) {
                        Ok(0) => break,
                        Ok(n) => {
                            read += n;
                            let text = String::from_utf8_lossy(&buffer[..read]);
                            if let Some(header_end) = text.find("\r\n\r\n") {
                                let content_length = text
                                    .lines()
                                    .filter_map(|line| {
                                        let (name, value) = line.split_once(':')?;
                                        name.trim()
                                            .eq_ignore_ascii_case("content-length")
                                            .then(|| value.trim().parse::<usize>().ok())
                                            .flatten()
                                    })
                                    .next()
                                    .unwrap_or(0);
                                body_read = read >= header_end + 4 + content_length;
                            }
                            if read >= buffer.len() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                               Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                if stream.write_all(headers.as_bytes()).is_err() {
                    return;
                }
                if write_chunk(
                    &mut stream,
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
                )
                .is_err()
                {
                    return;
                }
                for index in 0..2000 {
                    std::thread::sleep(Duration::from_millis(delta_ms));
                    if write_chunk(
                        &mut stream,
                        &format!(
                            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"tok{index} \"}}}}]}}\n\n"
                        ),
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    (address, handle)
}

fn write_models_json(agent_dir: &Path, base_url: &str) {
    std::fs::create_dir_all(agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("models.json"),
        json!({
            "providers": {
                "stubpar": {
                    "baseUrl": base_url,
                    "api": "openai-completions",
                    "apiKey": "STUBPAR_API_KEY",
                    "models": [
                        {
                            "id": "stub-1",
                            "name": "Stub Parity 1",
                            "contextWindow": 128000,
                            "maxTokens": 4096,
                            "reasoning": false,
                            "input": ["text"]
                        }
                    ]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// Live (non-zombie) processes whose process group is `pgid`.
fn live_process_group_members(pgid: u32) -> Vec<u32> {
    let mut members = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return members;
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
        // `pid (comm) state ppid pgrp ...` — comm may contain spaces/parens.
        let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next() else {
            continue;
        };
        let Some(_) = fields.next() else {
            continue;
        };
        let Some(pgrp) = fields.next().and_then(|f| f.parse::<u32>().ok()) else {
            continue;
        };
        if pgrp == pgid && !state.starts_with('Z') {
            members.push(pid);
        }
    }
    members
}

#[test]
fn real_rpi_child_aborts_cooperatively_on_sigterm() {
    let _env_guard = crate::ScopedEnv::blocking_acquire();
    let Some(rpi) = rpi_binary() else {
        eprintln!("skipping: rpi binary missing (cargo build --workspace first)");
        return;
    };
    let (address, _server) = spawn_streaming_stub(100);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let sandbox =
        std::env::temp_dir().join(format!("rpi-sub-sigterm-{}-{nonce}", std::process::id()));
    let _ = std::fs::remove_dir_all(&sandbox);
    let project = sandbox.join("proj");
    let agent_dir = sandbox.join("agent");
    std::fs::create_dir_all(project.join(".rpi")).unwrap();
    write_models_json(&agent_dir, &format!("http://{address}/v1"));

    let mut command = std::process::Command::new(&rpi);
    command
        .args([
            "--mode",
            "json",
            "-p",
            "--model",
            "stubpar/stub-1",
            "--no-extensions",
            "--no-context-files",
            "Say the plan verdict",
        ])
        .current_dir(&project)
        .env("RPI_CODING_AGENT_DIR", &agent_dir)
        .env("STUBPAR_API_KEY", "stub-key")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Own process group, exactly like the plugin's `process_group(0)`.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().expect("spawn rpi");
    let pid = child.id();
    let mut stdout = child.stdout.take().expect("piped stdout");
    let stdout_lines: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
    {
        let lines = stdout_lines.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(&mut stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                lines.lock().unwrap_or_else(|e| e.into_inner()).push(line);
            }
        });
    }
    // Let the stream run: the child is alive and has received deltas.
    std::thread::sleep(Duration::from_millis(3000));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "child must still be streaming before SIGTERM"
    );
    let events_before = stdout_lines.lock().unwrap_or_else(|e| e.into_inner()).len();
    assert!(events_before > 5, "events so far: {events_before}");

    // Plugin ladder step 1: one SIGTERM to the process group.
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
        assert_eq!(
            rc,
            0,
            "kill(pg SIGTERM) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let signalled_at = Instant::now();
    let mut exited = None;
    while signalled_at.elapsed() < Duration::from_secs(3) {
        if let Some(status) = child.try_wait().expect("try_wait") {
            exited = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let elapsed = signalled_at.elapsed();
    let status = exited.unwrap_or_else(|| {
        let _ = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        child.wait().expect("wait after SIGKILL")
    });
    eprintln!("[sigterm] child exited after {elapsed:?} with {status}");
    assert!(
        exited.is_some(),
        "child did not exit within 3 s of SIGTERM (ladder would SIGKILL)"
    );
    assert!(
        elapsed <= SIGTERM_EXIT_BUDGET,
        "cooperative exit must be fast (budget {SIGTERM_EXIT_BUDGET:?}): {elapsed:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert!(
            status.signal().is_none(),
            "the child must exit through its handler, not die by signal: {status}"
        );
    }
    assert_eq!(status.code(), Some(143), "exit code: {status}");

    // The stdout protocol: message_end → agent_end → agent_settled{aborted:true}.
    std::thread::sleep(Duration::from_millis(200));
    let lines = stdout_lines
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let types: Vec<String> = lines
        .iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|event| event["type"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        types.contains(&"message_end".to_string()),
        "types: {types:?}\nlast line: {}",
        lines.last().cloned().unwrap_or_default()
    );
    assert!(
        types.ends_with(&["agent_end".to_string(), "agent_settled".to_string()]),
        "the stream must close with agent_end → agent_settled: {types:?}"
    );
    let settled: Value = lines
        .last()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or(Value::Null);
    assert_eq!(settled["type"], json!("agent_settled"), "{settled}");
    assert_eq!(settled["aborted"], json!(true), "{settled}");

    // No orphan stays in the child's process group.
    let orphans = live_process_group_members(pid);
    assert!(
        orphans.is_empty(),
        "process group {pid} still has live members: {orphans:?}"
    );

    let _ = std::fs::remove_dir_all(&sandbox);
}
