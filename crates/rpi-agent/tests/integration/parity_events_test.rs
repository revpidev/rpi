//! G3 parity: `fixtures/generated/<scenario>/events.jsonl` (recorded from
//! the upstream `createAgentSession` + faux provider) vs the event sequence
//! the `rpi-agent` `Agent` produces under the same script.
//!
//! Comparison granularity (see fixtures/README.md §2 and in-test comments):
//! - the whole `message_update` event class is excluded: the upstream faux
//!   slices deltas with `Math.random`, so delta boundaries/counts are not
//!   part of the contract; the rpi-side faux chunks deterministically.
//! - `queue_update` / `agent_settled` / `agent_end.willRetry` are excluded:
//!   they are coding-agent `AgentSession`-layer (T16) events that the
//!   `Agent` layer does not produce.
//! - the `usage` key is excluded: faux estimates usage from the full session
//!   context (system prompt + tool list, produced at the session/harness
//!   layer T07/T16), which the Agent layer cannot reproduce 1:1.
//! - the `details` key is excluded: the fixture read/bash calls ran the
//!   upstream real tools (T13), whose result-details shape is not part of
//!   the Agent-layer contract; the test tools only reproduce `content`.
//! - everything else (event-type order, message/toolResult payloads,
//!   stopReason, tool-call arguments, completion/source-order semantics) is
//!   line-order-sensitive JSONL-diffed after `rpi_test_support`
//!   normalization (timestamp/id stripping).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use rpi_agent::agent::AgentListener;
use rpi_agent::messages::AgentMessage;
use rpi_agent::types::{AgentEvent, AgentTool, AgentToolResult, AgentToolUpdateCallback};
use rpi_agent::{Agent, AgentOptions, InitialAgentState};
use rpi_ai::types::{StopReason, TextContent, ToolResultContent};
use rpi_test_support::diff::diff_jsonl;
use rpi_test_support::faux::{
    FauxAssistantOptions, FauxProvider, FauxProviderOptions, faux_assistant_message, faux_text,
    faux_tool_call,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(60);

fn fixtures_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/generated")
}

// ---------------------------------------------------------------------------
// Fixture / actual-line preparation
// ---------------------------------------------------------------------------

const DROPPED_EVENT_TYPES: &[&str] = &[
    "message_update",
    "queue_update",
    "agent_settled",
    // V16-03: the session layer's restorative-omission bookkeeping
    // (`_omitRecoveryAttempt` -> entry_appended) is not an Agent event.
    "entry_appended",
];
const STRIPPED_KEYS: &[&str] = &["usage", "willRetry", "details", "durationMs"];

fn strip_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !STRIPPED_KEYS.contains(&key.as_str()));
            for (_, val) in map.iter_mut() {
                strip_keys(val);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_keys(item);
            }
        }
        _ => {}
    }
}

/// Filter session-layer event types and strip non-Agent-layer keys, then
/// re-render as JSONL (one compact JSON object per line).
///
/// #9548: the fixtures carry the AgentSession layer's leading system
/// declaration (`message_start`/`message_end` for the prompt/tool state,
/// plus its entry in `agent_end.messages`); this test drives the bare
/// `Agent`, where that message is a session-layer prompt contribution that
/// never enters the initial state — drop it from both sides, exactly like
/// `crates/rpi/tests/parity_tools_test.rs` (the declaration's parity is
/// covered session-level by `parity_headless_test` / `parity_session_test`).
fn prepare_lines(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut value: Value = serde_json::from_str(line).expect("fixture/actual line is JSON");
        if let Some(event_type) = value.get("type").and_then(Value::as_str)
            && DROPPED_EVENT_TYPES.contains(&event_type)
        {
            continue;
        }
        if matches!(
            value.get("type").and_then(Value::as_str),
            Some("message_start" | "message_end")
        ) && value["message"]["role"] == serde_json::json!("system")
        {
            continue;
        }
        strip_keys(&mut value);
        if value.get("type").and_then(Value::as_str) == Some("agent_end")
            && let Some(messages) = value.get_mut("messages").and_then(Value::as_array_mut)
        {
            messages.retain(|message| message["role"] != serde_json::json!("system"));
        }
        out.push_str(&serde_json::to_string(&value).expect("render"));
        out.push('\n');
    }
    out
}

fn compare_with_fixture(scenario: &str, events: &[AgentEvent]) {
    let fixture_path = fixtures_dir().join(scenario).join("events.jsonl");
    let expected_raw = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", fixture_path.display()));
    let expected = prepare_lines(&expected_raw);

    let mut actual_raw = String::new();
    for event in events {
        actual_raw.push_str(&serde_json::to_string(event).expect("serialize AgentEvent"));
        actual_raw.push('\n');
    }
    let actual = prepare_lines(&actual_raw);

    diff_jsonl(&expected, &actual)
        .unwrap_or_else(|f| panic!("parity diff for scenario `{scenario}`:\n{f}"));
}

// ---------------------------------------------------------------------------
// Agent driver helpers
// ---------------------------------------------------------------------------

fn collecting_listener() -> (AgentListener, Arc<Mutex<Vec<AgentEvent>>>) {
    let events: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let listener_events = events.clone();
    let listener: AgentListener = Arc::new(move |event, _signal| {
        let listener_events = listener_events.clone();
        Box::pin(async move {
            listener_events.lock().unwrap().push(event);
        })
    });
    (listener, events)
}

fn agent_for(provider: &Arc<FauxProvider>, tools: Vec<Arc<dyn AgentTool>>) -> Agent {
    let mut options = AgentOptions::new(provider.stream_fn());
    options.initial_state = InitialAgentState {
        model: provider.get_model(None),
        tools: Some(tools),
        ..Default::default()
    };
    Agent::new(options)
}

fn subscribe(agent: &Agent) -> Arc<Mutex<Vec<AgentEvent>>> {
    let (listener, events) = collecting_listener();
    let _unsubscribe = agent.subscribe(listener);
    // Leak the unsubscribe closure: the listener must outlive the whole test.
    std::mem::forget(_unsubscribe);
    events
}

/// Poll the collected events until one at index >= `from` satisfies `pred`.
async fn wait_for_event(
    events: &Arc<Mutex<Vec<AgentEvent>>>,
    from: usize,
    pred: impl Fn(&AgentEvent) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            {
                let events = events.lock().unwrap();
                if events.iter().skip(from).any(&pred) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for expected event");
}

fn user_blocks_message(text: &str) -> AgentMessage {
    AgentMessage::User(rpi_ai::types::UserMessage {
        role: rpi_ai::types::UserRole::User,
        content: rpi_ai::types::UserContent::Blocks(vec![rpi_ai::types::UserContentBlock::Text(
            TextContent {
                text: text.to_owned(),
                text_signature: None,
            },
        )]),
        timestamp: 1,
    })
}

// ---------------------------------------------------------------------------
// Scenario tools (fixture `tool-calls`): content-compatible read/bash stand-ins
// ---------------------------------------------------------------------------

type FixtureExecuteFn = Arc<
    dyn Fn(
            Option<AgentToolUpdateCallback>,
        ) -> BoxFuture<'static, Result<AgentToolResult, rpi_agent::AgentError>>
        + Send
        + Sync,
>;

struct FixtureTool {
    name: String,
    parameters: Value,
    execute_fn: FixtureExecuteFn,
}

#[async_trait]
impl AgentTool for FixtureTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn label(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "fixture tool"
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: Value,
        _signal: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, rpi_agent::AgentError> {
        (self.execute_fn)(on_update).await
    }
}

fn text_tool_result(text: &str) -> Result<AgentToolResult, rpi_agent::AgentError> {
    Ok(AgentToolResult {
        content: vec![ToolResultContent::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        // `null` details: omitted from the toolResult message (upstream
        // `undefined`); stripped from tool_execution_* events anyway.
        details: Value::Null,
        ..Default::default()
    })
}

/// `read`: slower than `bash` so completion order (bash, read) matches the
/// fixture while source order (read, bash) is preserved in the artifacts.
fn fixture_read_tool() -> FixtureTool {
    FixtureTool {
        name: "read".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
        }),
        execute_fn: Arc::new(|_on_update| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let mut result = text_tool_result("fixture note content\n")?;
                // v1.0.4 (`021eae60a`): the read tool declares an output
                // schema and returns the text or an image block as
                // `structuredContent` (see the V17-02 note in fixtures/README.md).
                result.structured_content =
                    Some(Value::String("fixture note content\n".to_owned()));
                Ok(result)
            })
        }),
    }
}

/// `bash`: emits the two partial-result updates the upstream bash tool
/// produces (initial empty content, then the captured output).
fn fixture_bash_tool() -> FixtureTool {
    FixtureTool {
        name: "bash".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"],
        }),
        execute_fn: Arc::new(|on_update| {
            Box::pin(async move {
                if let Some(on_update) = &on_update {
                    on_update(AgentToolResult {
                        content: Vec::new(),
                        details: Value::Null,
                        ..Default::default()
                    });
                    on_update(AgentToolResult {
                        content: vec![ToolResultContent::Text(TextContent {
                            text: "fixture-bash-output\n".to_owned(),
                            text_signature: None,
                        })],
                        details: json!({}),
                        ..Default::default()
                    });
                }
                // Upstream v1.0.0 bash returns the structured result too; the
                // shared fixture records it (V16-07 structured results).
                let mut result = text_tool_result("fixture-bash-output\n").expect("result");
                result.structured_content = Some(json!({
                    "output": "fixture-bash-output\n",
                    "truncated": false,
                    "exit_code": 0,
                    "wall_time_seconds": 0.0,
                }));
                Ok(result)
            })
        }),
    }
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parity_single_turn() {
    async fn scenario() {
        let provider = FauxProvider::new(FauxProviderOptions::default());
        provider.set_responses(vec![
            faux_assistant_message(
                "Hello from the faux provider!",
                FauxAssistantOptions::default(),
            )
            .into(),
        ]);
        let agent = agent_for(&provider, Vec::new());
        let events = subscribe(&agent);

        agent.prompt("Say hello.").await.expect("prompt resolves");
        compare_with_fixture("single-turn", &events.lock().unwrap());
    }
    tokio::time::timeout(TEST_TIMEOUT, scenario())
        .await
        .expect("must not hang");
}

#[tokio::test]
async fn parity_tool_calls() {
    async fn scenario() {
        let provider = FauxProvider::new(FauxProviderOptions::default());
        provider.set_responses(vec![
            faux_assistant_message(
                vec![
                    faux_text("Let me read the note and run a command."),
                    faux_tool_call(
                        "read",
                        json!({ "path": "note.txt" }).as_object().unwrap().clone(),
                        Some("fixture-tool-call-1".to_owned()),
                    ),
                    faux_tool_call(
                        "bash",
                        json!({ "command": "echo fixture-bash-output" })
                            .as_object()
                            .unwrap()
                            .clone(),
                        Some("fixture-tool-call-2".to_owned()),
                    ),
                ],
                FauxAssistantOptions {
                    stop_reason: Some(StopReason::ToolUse),
                    ..Default::default()
                },
            )
            .into(),
            faux_assistant_message(
                "I read the note and ran the command.",
                FauxAssistantOptions::default(),
            )
            .into(),
        ]);
        let tools: Vec<Arc<dyn AgentTool>> =
            vec![Arc::new(fixture_read_tool()), Arc::new(fixture_bash_tool())];
        let agent = agent_for(&provider, tools);
        let events = subscribe(&agent);

        agent
            .prompt("Read note.txt and run the echo command.")
            .await
            .expect("prompt resolves");
        compare_with_fixture("tool-calls", &events.lock().unwrap());
    }
    tokio::time::timeout(TEST_TIMEOUT, scenario())
        .await
        .expect("must not hang");
}

#[tokio::test]
async fn parity_abort() {
    async fn scenario() {
        let provider = FauxProvider::new(FauxProviderOptions::default());
        provider.set_responses(vec![
            faux_assistant_message(
                "A long answer that the user will abort before it finishes streaming. ".repeat(8),
                FauxAssistantOptions::default(),
            )
            .into(),
        ]);
        let gate = Arc::new(tokio::sync::Notify::new());
        provider.hold_after_content_start(gate);
        let agent = Arc::new(agent_for(&provider, Vec::new()));
        let events = subscribe(&agent);

        let prompt_agent = agent.clone();
        let prompt_handle =
            tokio::spawn(async move { prompt_agent.prompt("Give me a long answer.").await });
        wait_for_event(&events, 0, |e| {
            matches!(e, AgentEvent::MessageUpdate { .. })
        })
        .await;
        agent.abort();
        prompt_handle
            .await
            .expect("prompt task")
            .expect("prompt resolves");

        compare_with_fixture("abort", &events.lock().unwrap());
    }
    tokio::time::timeout(TEST_TIMEOUT, scenario())
        .await
        .expect("must not hang");
}

#[tokio::test]
async fn parity_length_truncation() {
    async fn scenario() {
        let provider = FauxProvider::new(FauxProviderOptions::default());
        provider.set_responses(vec![
            faux_assistant_message(
                "Truncated answer that hit the max token limit",
                FauxAssistantOptions {
                    stop_reason: Some(StopReason::Length),
                    ..Default::default()
                },
            )
            .into(),
        ]);
        let agent = agent_for(&provider, Vec::new());
        let events = subscribe(&agent);

        agent
            .prompt("Answer until you run out of tokens.")
            .await
            .expect("prompt resolves");
        compare_with_fixture("length-truncation", &events.lock().unwrap());
    }
    tokio::time::timeout(TEST_TIMEOUT, scenario())
        .await
        .expect("must not hang");
}

/// steering-followup: the fixture contains `queue_update` (AgentSession layer)
/// events; after filtering, the Agent-layer event sequence and payloads still match
/// at normalized content level.
#[tokio::test]
async fn parity_steering_followup() {
    async fn scenario() {
        let provider = FauxProvider::new(FauxProviderOptions::default());
        provider.set_responses(vec![
            faux_assistant_message(
                "This is a long first answer that keeps streaming so a steering message can interrupt it mid-turn. "
                    .repeat(8),
                FauxAssistantOptions::default(),
            )
            .into(),
            faux_assistant_message(
                "Answer after the steering interruption.",
                FauxAssistantOptions::default(),
            )
            .into(),
            faux_assistant_message(
                "Second answer, also long enough that a follow-up message can be queued while it streams. "
                    .repeat(8),
                FauxAssistantOptions::default(),
            )
            .into(),
            faux_assistant_message(
                "Final answer after steering and follow-up.",
                FauxAssistantOptions::default(),
            )
            .into(),
        ]);
        let agent = Arc::new(agent_for(&provider, Vec::new()));
        let events = subscribe(&agent);

        // Run 1: steer mid-stream.
        let gate1 = Arc::new(tokio::sync::Notify::new());
        provider.hold_after_content_start(gate1.clone());
        let prompt_agent = agent.clone();
        let first =
            tokio::spawn(async move { prompt_agent.prompt("Start the first answer.").await });
        wait_for_event(&events, 0, |e| {
            matches!(e, AgentEvent::MessageUpdate { .. })
        })
        .await;
        agent.steer(user_blocks_message("Change of plans: answer briefly."));
        gate1.notify_one();
        first.await.expect("prompt task").expect("prompt resolves");

        // Run 2: follow-up mid-stream.
        let gate2 = Arc::new(tokio::sync::Notify::new());
        provider.hold_after_content_start(gate2.clone());
        let marker = events.lock().unwrap().len();
        let prompt_agent = agent.clone();
        let second =
            tokio::spawn(async move { prompt_agent.prompt("Now the second answer.").await });
        wait_for_event(&events, marker, |e| {
            matches!(e, AgentEvent::MessageUpdate { .. })
        })
        .await;
        agent.follow_up(user_blocks_message("And one more thing."));
        gate2.notify_one();
        second.await.expect("prompt task").expect("prompt resolves");

        compare_with_fixture("steering-followup", &events.lock().unwrap());
    }
    tokio::time::timeout(TEST_TIMEOUT, scenario())
        .await
        .expect("must not hang");
}
