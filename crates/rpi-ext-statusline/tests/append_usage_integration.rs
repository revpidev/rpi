//! V111-07 R3-E04 — `rpi-ext-statusline` automatically aggregates usage
//! written through `pi.appendUsage()`.
//!
//! The host integration test
//! `rpi::tests::extension_host_w3_test::w3_append_usage_writes_entry_emits_event_and_updates_stats`
//! proves that `pi.appendUsage({ kind: "subagent", ... })` writes a
//! `SessionEntry::Usage` entry and that `ctx.sessionStats()` includes it
//! (`usage_totals.rs` counts every `Usage` entry). This carrier-seam test
//! feeds those exact totals (`input=100, output=20, total=120, cost=0.03`)
//! through `ctx.sessionStats` and asserts that the statusline's
//! `total-tokens` and `session-cost` components render them, without any
//! `cache_warm` notice.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use abi_stable::std_types::RVec;
use rpi_ext_host::native::{PluginCookie, RpiHostCalls};
use serde_json::{Value, json};

static RECORDS: OnceLock<Mutex<Vec<(String, Value)>>> = OnceLock::new();
static CANNED: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();

fn records() -> Vec<(String, Value)> {
    RECORDS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn set_canned(method: &str, ok: Value) {
    CANNED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(method.to_owned(), ok);
}

extern "C" fn fake_host_call(_cookie: PluginCookie, request: RVec<u8>) -> RVec<u8> {
    let message: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
    let method = message
        .get("call")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let args = message.get("args").cloned().unwrap_or(Value::Null);
    RECORDS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push((method.clone(), args));
    match method.as_str() {
        "on" => {
            let id = RECORDS
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .len() as u64;
            return RVec::from(
                serde_json::to_vec(&json!({"ok": {"subscriptionId": id}})).unwrap_or_default(),
            );
        }
        "off" => return RVec::from(b"{\"ok\":null}".to_vec()),
        _ => {}
    }
    let ok = CANNED
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&method)
        .cloned()
        .unwrap_or(Value::Null);
    RVec::from(serde_json::to_vec(&json!({"ok": ok})).unwrap_or_else(|_| b"{\"ok\":null}".to_vec()))
}

fn install_fake_ctx() {
    set_canned("ctx.hasUI", json!(true));
    set_canned("ctx.cwd", json!("/tmp/project"));
    set_canned(
        "ctx.model",
        json!({"id": "test-model", "name": "Test Model", "contextWindow": 200_000}),
    );
    set_canned(
        "ctx.getContextUsage",
        json!({"tokens": 12_345, "contextWindow": 200_000, "percent": 6.2}),
    );
    set_canned("getThinkingLevel", json!("high"));
    set_canned("getSessionName", Value::Null);
    set_canned("getMode", json!("default"));
    set_canned("ctx.isIdle", json!(true));
    set_canned("ctx.sessionFile", json!({"path": null, "id": "s1"}));
    // The exact totals produced by the host-side appendUsage record
    // (`kind: "subagent"`, input 100, output 20, cost 0.03).
    set_canned(
        "ctx.sessionStats",
        json!({
            "sessionId": "s1",
            "startedAt": "2020-01-01T00:00:00Z",
            "entryCount": 2,
            "userMessages": 1,
            "assistantMessages": 1,
            "tokens": {"input": 100, "output": 20, "cacheRead": 0, "cacheWrite": 0},
            "cost": 0.03
        }),
    );
}

const COOKIE: PluginCookie = std::ptr::null();

fn send_event(event: &str, payload: Value) {
    let message = json!({"kind": "event", "event": event, "payload": payload});
    rpi_ext_statusline::dispatch(
        COOKIE,
        RVec::from(serde_json::to_vec(&message).expect("serialize event")),
    );
}

fn poll_until(
    description: &str,
    predicate: impl Fn(&[(String, Value)]) -> bool,
) -> Vec<(String, Value)> {
    let start = Instant::now();
    loop {
        let current = records();
        if predicate(&current) {
            return current;
        }
        assert!(
            start.elapsed() < Duration::from_secs(8),
            "timed out waiting for: {description}\nrecords: {current:#?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn status_texts(records: &[(String, Value)]) -> Vec<String> {
    records
        .iter()
        .filter(|(method, _)| method == "ui.setStatus")
        .filter_map(|(_, args)| {
            (args.get("key").and_then(Value::as_str) == Some("rpi-statusline"))
                .then(|| args.get("text").and_then(Value::as_str).map(str::to_owned))
                .flatten()
        })
        .collect()
}

#[test]
fn append_usage_totals_render_in_total_tokens_and_session_cost() {
    let agent = std::env::temp_dir().join(format!(
        "rpi-statusline-append-usage-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&agent).expect("mkdir");
    rpi_test_env::set_var("RPI_CODING_AGENT_DIR", &agent);
    std::fs::write(
        agent.join("settings.json"),
        serde_json::to_string_pretty(&json!({"statusLine": {
            "type": "items",
            "items": ["total-tokens", "session-cost"],
            "placement": "status",
            "useColors": false,
            "numberFormat": "exact"
        }}))
        .expect("serialize settings"),
    )
    .expect("write settings");

    install_fake_ctx();
    let receipt = rpi_ext_statusline::install_for_test(
        RpiHostCalls {
            call: fake_host_call,
        },
        COOKIE,
    );
    assert!(receipt.get("error").is_none(), "install: {receipt:#?}");

    // `agent_settled` (and `turn_end`) re-read `ctx.sessionStats`; the host
    // snapshot includes the `SessionEntry::Usage` row appended by
    // `pi.appendUsage()`.
    send_event(
        "agent_settled",
        json!({"type": "agent_settled", "aborted": false}),
    );
    let rendered = poll_until("appendUsage totals in the status line", |records| {
        status_texts(records)
            .last()
            .is_some_and(|text| text.contains("120") && text.contains("$0.03"))
    });
    let text = status_texts(&rendered).last().cloned().unwrap_or_default();
    assert!(text.contains("120"), "total-tokens missing: {text:?}");
    assert!(text.contains("$0.03"), "session-cost missing: {text:?}");

    // The custom usage kind is not `cache_warm`: no cache-warming notice or
    // transcript text may be emitted by the statusline.
    for (method, args) in &rendered {
        if method == "ui.setStatus" || method == "notify" {
            let serialized = serde_json::to_string(args).unwrap_or_default();
            assert!(
                !serialized.contains("cache_warm") && !serialized.contains("cache warming"),
                "unexpected cache_warm surface in {method}: {serialized}"
            );
        }
    }

    send_event("session_shutdown", json!({"type": "session_shutdown"}));
    std::thread::sleep(Duration::from_millis(100));
    std::fs::remove_dir_all(&agent).ok();
}
