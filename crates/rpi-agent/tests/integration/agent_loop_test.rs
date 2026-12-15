//! Port of `external/pi/packages/agent/test/agent-loop.test.ts` @ 2efa728.
//!
//! The upstream `MockAssistantStream` pushes only a terminal `done` event (no
//! partials), so no `message_update` events appear in the asserted sequences;
//! `mock_stream_fn` below mirrors that exactly. The TS-only "default stream
//! function compatibility" case is intentionally not ported (Rust has no
//! ambient default stream fn; `StreamFn` is always injected).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use rpi_agent::AgentError;
use rpi_agent::agent_loop::{
    AgentContext, AgentEventStream, AgentLoopConfig, AgentLoopTurnUpdate, BeforeToolCallResult,
    ConvertToLlmFn, agent_loop, agent_loop_continue,
};
use rpi_agent::messages::{AgentMessage, CustomMessage, CustomRole, convert_to_llm};
use rpi_agent::stream_fn::StreamFn;
use rpi_agent::types::{
    AgentEvent, AgentTool, AgentToolResult, AgentToolUpdateCallback, ToolExecutionMode,
};
use rpi_ai::types::{
    ApiKind, AssistantContent, AssistantMessage, DoneReason, ErrorReason, InputModality, Message,
    Model, ModelCost, StopReason, StreamEvent, StreamOptions, TextContent, ToolResultContent,
    Usage, UserContent, UserMessage, UserRole,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn test_model() -> Model {
    Model {
        id: "mock".to_owned(),
        name: "mock".to_owned(),
        api: ApiKind::from("openai-responses"),
        provider: "openai".to_owned(),
        base_url: "https://example.invalid".to_owned(),
        reasoning: false,
        thinking_level_map: None,
        input: vec![InputModality::Text],
        input_limits: None,
        cost: ModelCost::default(),
        prompt_cache: None,
        context_window: 8192,
        max_tokens: 2048,
        headers: None,
        compat: None,
        sampling_params: None,
        sampling_params_by_thinking_level: None,
        rank: None,
        label: None,
    }
}

/// Upstream `identityConverter`: keep user/assistant/toolResult (here via the
/// coding-agent `convertToLlm` port, identical for base message kinds).
fn identity_converter() -> ConvertToLlmFn {
    Arc::new(|messages: Vec<AgentMessage>| Box::pin(async move { convert_to_llm(&messages) }))
}

fn test_config() -> AgentLoopConfig {
    AgentLoopConfig {
        model: test_model(),
        reasoning: None,
        thinking_budgets: None,
        stream_options: StreamOptions::default(),
        tool_execution: ToolExecutionMode::Parallel,
        convert_to_llm: identity_converter(),
        transform_context: None,
        get_api_key: None,
        finish_turn: None,
        prepare_request: None,
        prepare_next_turn: None,
        get_steering_messages: None,
        get_follow_up_messages: None,
        before_tool_call: None,
        after_tool_call: None,
        nested_call_summary: None,
    }
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage {
        role: UserRole::User,
        content: UserContent::Text(text.to_owned()),
        timestamp: 1,
    })
}

fn assistant_message(content: Vec<AssistantContent>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        role: rpi_ai::types::AssistantRole::Assistant,
        content,
        api: ApiKind::from("openai-responses"),
        provider: "openai".to_owned(),
        model: "mock".to_owned(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason,
        error_message: None,
        timestamp: 2,
        deferred: None,
        end_turn: None,
        raw_stop_reason: None,
        duration_ms: None,
    }
}

fn text_assistant(text: &str) -> AssistantMessage {
    assistant_message(
        vec![AssistantContent::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        StopReason::Stop,
    )
}

fn tool_call(id: &str, name: &str, arguments: Value) -> AssistantContent {
    AssistantContent::ToolCall(rpi_ai::types::ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.as_object().expect("arguments object").clone(),
        thought_signature: None,
        namespace: None,
        arguments_error: None,
    })
}

/// Recorded LLM call (the context/options the stream fn was invoked with).
struct RecordedCall {
    context: rpi_ai::types::TranscriptContext,
    options: StreamOptions,
}

struct MockScript {
    queue: VecDeque<AssistantMessage>,
    calls: Vec<RecordedCall>,
}

/// Upstream `MockAssistantStream`: each LLM call pops one scripted assistant
/// message and emits only the terminal `done`/`error` event for it.
fn mock_stream_fn(script: Vec<AssistantMessage>) -> (StreamFn, Arc<Mutex<MockScript>>) {
    let state = Arc::new(Mutex::new(MockScript {
        queue: script.into(),
        calls: Vec::new(),
    }));
    let fn_state = state.clone();
    let stream_fn: StreamFn = Arc::new(move |_model, context, options| {
        let message = {
            let mut state = fn_state.lock().unwrap();
            state.calls.push(RecordedCall { context, options });
            state.queue.pop_front().expect("mock script exhausted")
        };
        let event = match message.stop_reason {
            StopReason::Error => StreamEvent::Error {
                reason: ErrorReason::Error,
                error: message,
            },
            StopReason::Aborted => StreamEvent::Error {
                reason: ErrorReason::Aborted,
                error: message,
            },
            StopReason::Stop => StreamEvent::Done {
                reason: DoneReason::Stop,
                message,
            },
            StopReason::Length => StreamEvent::Done {
                reason: DoneReason::Length,
                message,
            },
            StopReason::ToolUse => StreamEvent::Done {
                reason: DoneReason::ToolUse,
                message,
            },
            StopReason::Pending | StopReason::Deferred => {
                panic!("scripted message needs a terminal stop reason")
            }
        };
        futures::stream::iter(vec![event]).boxed()
    });
    (stream_fn, state)
}

fn call_count(state: &Arc<Mutex<MockScript>>) -> usize {
    state.lock().unwrap().calls.len()
}

fn recorded_context(
    state: &Arc<Mutex<MockScript>>,
    index: usize,
) -> rpi_ai::types::TranscriptContext {
    state.lock().unwrap().calls[index].context.clone()
}

// ---------------------------------------------------------------------------
// Test tool
// ---------------------------------------------------------------------------

type ExecuteFn = Arc<
    dyn Fn(
            Value,
            Option<AgentToolUpdateCallback>,
        ) -> BoxFuture<'static, Result<AgentToolResult, AgentError>>
        + Send
        + Sync,
>;

struct TestTool {
    name: String,
    parameters: Value,
    mode: Option<ToolExecutionMode>,
    prepare: Option<Arc<dyn Fn(Value) -> Value + Send + Sync>>,
    execute_fn: ExecuteFn,
}

impl TestTool {
    fn new(name: &str, execute_fn: ExecuteFn) -> Self {
        Self {
            name: name.to_owned(),
            parameters: json!({
                "type": "object",
                "properties": { "value": { "type": "string" } },
                "required": ["value"],
            }),
            mode: None,
            prepare: None,
            execute_fn,
        }
    }

    fn with_mode(mut self, mode: ToolExecutionMode) -> Self {
        self.mode = Some(mode);
        self
    }

    fn with_prepare(mut self, prepare: impl Fn(Value) -> Value + Send + Sync + 'static) -> Self {
        self.prepare = Some(Arc::new(prepare));
        self
    }
}

#[async_trait]
impl AgentTool for TestTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn label(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "test tool"
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.mode
    }
    fn prepare_arguments(&self, args: Value) -> Value {
        match &self.prepare {
            Some(prepare) => prepare(args),
            None => args,
        }
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        on_update: Option<AgentToolUpdateCallback>,
    ) -> Result<AgentToolResult, AgentError> {
        (self.execute_fn)(params, on_update).await
    }
}

fn ok_result(text: String) -> Result<AgentToolResult, AgentError> {
    Ok(AgentToolResult {
        content: vec![ToolResultContent::Text(TextContent {
            text,
            text_signature: None,
        })],
        details: json!({}),
        ..Default::default()
    })
}

/// Echo tool recording the `value` argument of every execution.
fn echo_tool(executed: Arc<Mutex<Vec<Value>>>) -> TestTool {
    TestTool::new(
        "echo",
        Arc::new(move |params, _on_update| {
            let executed = executed.clone();
            Box::pin(async move {
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                executed.lock().unwrap().push(value.clone());
                ok_result(format!("echoed: {value}"))
            })
        }),
    )
}

// ---------------------------------------------------------------------------
// Event collection
// ---------------------------------------------------------------------------

async fn collect(stream: AgentEventStream) -> (Vec<AgentEvent>, Vec<AgentMessage>) {
    let result_handle = stream.clone();
    let events = stream.collect::<Vec<_>>().await;
    let messages = result_handle.result().await;
    (events, messages)
}

fn event_type(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "agent_start",
        AgentEvent::AgentEnd { .. } => "agent_end",
        AgentEvent::TurnStart => "turn_start",
        AgentEvent::TurnEnd { .. } => "turn_end",
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::MessageUpdate { .. } => "message_update",
        AgentEvent::MessageEnd { .. } => "message_end",
        AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
        AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
        AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
    }
}

fn event_types(events: &[AgentEvent]) -> Vec<&'static str> {
    events.iter().map(event_type).collect()
}

fn message_roles(messages: &[AgentMessage]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|m| match m {
            AgentMessage::User(_) => "user",
            AgentMessage::Assistant(_) => "assistant",
            AgentMessage::ToolResult(_) => "toolResult",
            AgentMessage::BashExecution(_) => "bashExecution",
            AgentMessage::Custom(_) => "custom",
            AgentMessage::BranchSummary(_) => "branchSummary",
            AgentMessage::CompactionSummary(_) => "compactionSummary",
            AgentMessage::System(_) => "system",
        })
        .collect()
}

/// `message_start` markers in emission order: `tool:<id>` for tool results,
/// the text for string-content user messages (upstream test shape).
fn message_start_markers(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| {
            let AgentEvent::MessageStart { message } = event else {
                return None;
            };
            match message {
                AgentMessage::ToolResult(t) => Some(format!("tool:{}", t.tool_call_id)),
                AgentMessage::User(u) => match &u.content {
                    UserContent::Text(text) => Some(text.clone()),
                    UserContent::Blocks(_) => None,
                },
                _ => None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// agentLoop with AgentMessage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn emits_events_with_agent_message_types() {
    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, _state) = mock_stream_fn(vec![text_assistant("Hi there!")]);
    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert_eq!(messages.len(), 2);
    assert_eq!(message_roles(&messages), ["user", "assistant"]);
    assert_eq!(
        event_types(&events),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}

#[tokio::test]
async fn handles_custom_message_types_via_convert_to_llm() {
    let notification = AgentMessage::Custom(CustomMessage {
        role: CustomRole::Custom,
        custom_type: "notification".to_owned(),
        content: UserContent::Text("This is a notification".to_owned()),
        display: true,
        details: None,
        timestamp: 5,
    });
    let context = AgentContext {
        messages: vec![notification],
        tools: None,
    };

    // Upstream filters the custom role out inside convertToLlm.
    let converted: Arc<Mutex<Vec<Message>>> = Arc::new(Mutex::new(Vec::new()));
    let converted_clone = converted.clone();
    let mut config = test_config();
    config.convert_to_llm = Arc::new(move |messages: Vec<AgentMessage>| {
        let converted = converted_clone.clone();
        Box::pin(async move {
            let llm: Vec<Message> = messages
                .into_iter()
                .filter(|m| !matches!(m, AgentMessage::Custom(_)))
                .filter_map(|m| match m {
                    AgentMessage::User(u) => Some(Message::User(u)),
                    AgentMessage::Assistant(a) => Some(Message::Assistant(a)),
                    AgentMessage::ToolResult(t) => Some(Message::ToolResult(t)),
                    _ => None,
                })
                .collect();
            *converted.lock().unwrap() = llm.clone();
            llm
        })
    });

    let (stream_fn, _state) = mock_stream_fn(vec![text_assistant("Response")]);
    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    // Only the prompt user message survives conversion.
    let converted = converted.lock().unwrap();
    assert_eq!(converted.len(), 1);
    assert!(matches!(converted[0], Message::User(_)));
}

#[tokio::test]
async fn applies_transform_context_before_convert_to_llm() {
    let context = AgentContext {
        messages: vec![
            user_message("old message 1"),
            AgentMessage::Assistant(text_assistant("old response 1")),
            user_message("old message 2"),
            AgentMessage::Assistant(text_assistant("old response 2")),
        ],
        tools: None,
    };

    let transformed_len = Arc::new(Mutex::new(0usize));
    let converted_len = Arc::new(Mutex::new(0usize));
    let mut config = test_config();
    config.transform_context = Some({
        let transformed_len = transformed_len.clone();
        Arc::new(move |messages: Vec<AgentMessage>, _signal| {
            let transformed_len = transformed_len.clone();
            Box::pin(async move {
                // Prune: keep only the last 2 messages.
                let pruned: Vec<AgentMessage> = messages
                    .iter()
                    .skip(messages.len().saturating_sub(2))
                    .cloned()
                    .collect();
                *transformed_len.lock().unwrap() = pruned.len();
                pruned
            })
        })
    });
    config.convert_to_llm = {
        let converted_len = converted_len.clone();
        Arc::new(move |messages: Vec<AgentMessage>| {
            let converted_len = converted_len.clone();
            Box::pin(async move {
                *converted_len.lock().unwrap() = messages.len();
                convert_to_llm(&messages)
            })
        })
    };

    let (stream_fn, _state) = mock_stream_fn(vec![text_assistant("Response")]);
    let stream = agent_loop(
        vec![user_message("new message")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    // transformContext ran first (5 -> 2), convertToLlm saw the pruned list.
    assert_eq!(*transformed_len.lock().unwrap(), 2);
    assert_eq!(*converted_len.lock().unwrap(), 2);
}

#[tokio::test]
async fn handles_tool_calls_and_results() {
    let tool_usage = Usage {
        input: 1,
        output: 2,
        cache_read: 3,
        cache_write: 4,
        total_tokens: 10,
        cost: rpi_ai::types::UsageCost {
            total_from_provider: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    let patched_tool_usage = Usage {
        input: 5,
        output: 6,
        cache_read: 7,
        cache_write: 8,
        total_tokens: 26,
        cost: rpi_ai::types::UsageCost {
            total_from_provider: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };

    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = TestTool::new(
        "echo",
        Arc::new({
            let executed = executed.clone();
            let tool_usage = tool_usage.clone();
            move |params, _on_update| {
                let executed = executed.clone();
                let tool_usage = tool_usage.clone();
                Box::pin(async move {
                    let value = params.get("value").cloned().unwrap_or(Value::Null);
                    executed.lock().unwrap().push(value.clone());
                    Ok(AgentToolResult {
                        content: vec![ToolResultContent::Text(TextContent {
                            text: format!("echoed: {value}"),
                            text_signature: None,
                        })],
                        details: json!({ "value": value }),
                        usage: Some(tool_usage),
                        ..Default::default()
                    })
                })
            }
        }),
    );

    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let observed_usage: Arc<Mutex<Option<Usage>>> = Arc::new(Mutex::new(None));
    let mut config = test_config();
    config.after_tool_call = Some({
        let observed_usage = observed_usage.clone();
        let patched = patched_tool_usage.clone();
        Arc::new(move |hook_context, _signal| {
            let observed_usage = observed_usage.clone();
            let patched = patched.clone();
            Box::pin(async move {
                *observed_usage.lock().unwrap() = hook_context.result.usage.clone();
                Ok(Some(rpi_agent::agent_loop::AfterToolCallResult {
                    usage: Some(patched),
                    ..Default::default()
                }))
            })
        })
    });

    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert_eq!(*executed.lock().unwrap(), vec![json!("hello")]);

    let tool_start = events
        .iter()
        .find(|e| matches!(e, AgentEvent::ToolExecutionStart { .. }));
    assert!(tool_start.is_some());
    let tool_end = events.iter().find_map(|e| match e {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            is_error,
            ..
        } => Some((tool_call_id.clone(), *is_error)),
        _ => None,
    });
    assert_eq!(tool_end, Some(("tool-1".to_owned(), false)));

    // afterToolCall saw the raw execution usage; the patch reached the
    // persisted toolResult message.
    assert_eq!(*observed_usage.lock().unwrap(), Some(tool_usage));
    let tool_result = messages.iter().find_map(|m| match m {
        AgentMessage::ToolResult(t) => Some(t),
        _ => None,
    });
    assert_eq!(
        tool_result.and_then(|t| t.usage.clone()),
        Some(patched_tool_usage)
    );
}

#[tokio::test]
async fn partial_update_reaches_stream_before_execute_returns() {
    // Live-progress regression: upstream `onUpdate` emits synchronously
    // (agent-loop.ts:1301-1302), so a partial frame enters the event stream
    // WHILE the tool executes. Parking the sink future in the settle list
    // until `execute` returns batched every frame of a long tool call into
    // one post-execute avalanche — the UI never showed live progress. The
    // stream sink is a synchronous enqueue and must complete on the first
    // poll inside `on_update`.
    let tool_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let streaming_tool = TestTool::new(
        "streaming_tool",
        Arc::new({
            let tool_finished = tool_finished.clone();
            let release = release.clone();
            move |_params, on_update| {
                let tool_finished = tool_finished.clone();
                let release = release.clone();
                Box::pin(async move {
                    if let Some(on_update) = &on_update {
                        on_update(AgentToolResult {
                            content: vec![ToolResultContent::Text(TextContent {
                                text: "partial frame".to_owned(),
                                text_signature: None,
                            })],
                            details: json!({ "frame": 1 }),
                            ..Default::default()
                        });
                    }
                    // Hold execution open until the test observed the frame.
                    release.notified().await;
                    tool_finished.store(true, Ordering::SeqCst);
                    ok_result("done".to_owned())
                })
            }
        }),
    );

    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(streaming_tool)]),
    };
    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call(
                "tool-1",
                "streaming_tool",
                json!({ "value": "x" }),
            )],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let mut stream = agent_loop(
        vec![user_message("run the tool")],
        context,
        test_config(),
        None,
        stream_fn,
    );

    // The partial frame must arrive while execute is still parked on
    // `release` — if the emission were deferred to the settle list, this
    // timeout would expire without any ToolExecutionUpdate.
    let saw_update = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(event) = stream.next().await {
            if matches!(event, AgentEvent::ToolExecutionUpdate { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_update,
        "partial frame must reach the stream before execute returns"
    );
    assert!(
        !tool_finished.load(std::sync::atomic::Ordering::SeqCst),
        "the tool is still executing when the frame is observed"
    );

    // Let the run finish (drives the stream to completion).
    release.notify_one();
    let (_events, _messages) = collect(stream).await;
}

#[tokio::test]
async fn does_not_execute_tool_calls_from_length_truncated_message() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, state) = mock_stream_fn(vec![
        // Output hit the token limit mid tool call: the salvaged arguments
        // may be silently truncated, so nothing in this message may execute.
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hel" }))],
            StopReason::Length,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert!(executed.lock().unwrap().is_empty());

    let (is_error, result_text) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                is_error, result, ..
            } => {
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|content| content.first())
                    .and_then(|block| block.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Some((*is_error, text))
            }
            _ => None,
        })
        .expect("tool_execution_end emitted");
    assert!(is_error);
    assert!(result_text.contains("output token limit"));

    // The loop continues so the model can re-issue the tool call.
    assert_eq!(call_count(&state), 2);
    assert_eq!(message_roles(&messages).last().copied(), Some("assistant"));
}

#[tokio::test]
async fn executes_mutated_before_tool_call_args_without_revalidation() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.before_tool_call = Some(Arc::new(|_hook_context, _signal| {
        Box::pin(async move {
            // Upstream mutates the validated args object in place
            // (`args.value = 123`); the mutation must reach execute without
            // being revalidated against the string schema.
            Some(BeforeToolCallResult {
                args: Some(json!({ "value": 123 })),
                ..Default::default()
            })
        })
    }));

    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(*executed.lock().unwrap(), vec![json!(123)]);
}

#[tokio::test]
async fn prepares_tool_arguments_for_validation() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let mut tool = TestTool::new(
        "edit",
        Arc::new({
            let executed = executed.clone();
            move |params, _on_update| {
                let executed = executed.clone();
                Box::pin(async move {
                    let edits = params.get("edits").cloned().unwrap_or(Value::Null);
                    executed.lock().unwrap().push(edits.clone());
                    let count = edits.as_array().map_or(0, Vec::len);
                    Ok(AgentToolResult {
                        content: vec![ToolResultContent::Text(TextContent {
                            text: format!("edited {count}"),
                            text_signature: None,
                        })],
                        details: json!({ "count": count }),
                        ..Default::default()
                    })
                })
            }
        }),
    );
    tool.parameters = json!({
        "type": "object",
        "properties": {
            "edits": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "oldText": { "type": "string" },
                        "newText": { "type": "string" },
                    },
                    "required": ["oldText", "newText"],
                },
            },
        },
        "required": ["edits"],
    });
    // Shim: flat {oldText, newText} -> {edits: [...]}, before schema validation.
    let tool = tool.with_prepare(|args| {
        let Some(obj) = args.as_object() else {
            return args;
        };
        let (Some(old), Some(new)) = (obj.get("oldText"), obj.get("newText")) else {
            return args;
        };
        if !(old.is_string() && new.is_string()) {
            return args;
        }
        let mut edits = obj
            .get("edits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        edits.push(json!({ "oldText": old, "newText": new }));
        json!({ "edits": edits })
    });

    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call(
                "tool-1",
                "edit",
                json!({ "oldText": "before", "newText": "after" }),
            )],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("edit something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(
        *executed.lock().unwrap(),
        vec![json!([{ "oldText": "before", "newText": "after" }])]
    );
}

// ---------------------------------------------------------------------------
// Parallel / sequential execution semantics
// ---------------------------------------------------------------------------

/// Barrier tool pair shared by the parallel/sequential tests: the "first"
/// call waits on a gate; the "second" call records whether the first one had
/// already finished (`parallel_observed`).
struct GateState {
    first_resolved: AtomicBool,
    parallel_observed: AtomicBool,
}

fn gated_echo_tool(name: &str, gate: Arc<tokio::sync::Notify>, state: Arc<GateState>) -> TestTool {
    TestTool::new(
        name,
        Arc::new(move |params, _on_update| {
            let gate = gate.clone();
            let state = state.clone();
            Box::pin(async move {
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if value == "first" {
                    gate.notified().await;
                    state.first_resolved.store(true, Ordering::SeqCst);
                }
                if value == "second" && !state.first_resolved.load(Ordering::SeqCst) {
                    state.parallel_observed.store(true, Ordering::SeqCst);
                }
                ok_result(format!("echoed: {value}"))
            })
        }),
    )
}

fn two_call_script(tool_name: &str) -> Vec<AssistantMessage> {
    vec![
        assistant_message(
            vec![
                tool_call("tool-1", tool_name, json!({ "value": "first" })),
                tool_call("tool-2", tool_name, json!({ "value": "second" })),
            ],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]
}

fn tool_execution_end_ids(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect()
}

fn tool_result_message_end_ids(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::ToolResult(t),
            } => Some(t.tool_call_id.clone()),
            _ => None,
        })
        .collect()
}

fn turn_end_tool_result_ids(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .flat_map(|e| match e {
            AgentEvent::TurnEnd { tool_results, .. } => tool_results
                .iter()
                .map(|t| t.tool_call_id.clone())
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

#[tokio::test]
async fn emits_tool_execution_end_in_completion_order_results_in_source_order() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_state = Arc::new(GateState {
        first_resolved: AtomicBool::new(false),
        parallel_observed: AtomicBool::new(false),
    });
    let tool = gated_echo_tool("echo", gate.clone(), gate_state.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Parallel;

    let (stream_fn, _state) = mock_stream_fn(two_call_script("echo"));
    let stream = agent_loop(
        vec![user_message("echo both")],
        context,
        config,
        None,
        stream_fn,
    );
    // Release the first tool shortly after (upstream setTimeout(20)).
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_one();
    });

    let (events, _messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    assert!(gate_state.parallel_observed.load(Ordering::SeqCst));
    assert_eq!(tool_execution_end_ids(&events), ["tool-2", "tool-1"]);
    assert_eq!(tool_result_message_end_ids(&events), ["tool-1", "tool-2"]);
    assert_eq!(turn_end_tool_result_ids(&events), ["tool-1", "tool-2"]);
}

#[tokio::test]
async fn injects_queued_messages_after_all_tool_calls_complete() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let queued_delivered = Arc::new(AtomicBool::new(false));
    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Sequential;
    config.get_steering_messages = Some({
        let executed = executed.clone();
        let queued_delivered = queued_delivered.clone();
        Arc::new(move || {
            let executed = executed.clone();
            let queued_delivered = queued_delivered.clone();
            Box::pin(async move {
                // Deliver the steering message once tool execution started.
                if !executed.lock().unwrap().is_empty()
                    && !queued_delivered.swap(true, Ordering::SeqCst)
                {
                    return vec![user_message("interrupt")];
                }
                Vec::new()
            })
        })
    });

    let (stream_fn, state) = mock_stream_fn(two_call_script("echo"));
    let stream = agent_loop(
        vec![user_message("start")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    // Both tools executed before the steering message was injected.
    assert_eq!(
        *executed.lock().unwrap(),
        vec![json!("first"), json!("second")]
    );

    let tool_ends: Vec<bool> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ends, [false, false]);

    let markers = message_start_markers(&events);
    assert!(markers.contains(&"interrupt".to_owned()));
    let pos = |marker: &str| markers.iter().position(|m| m == marker).unwrap();
    assert!(pos("tool:tool-1") < pos("interrupt"));
    assert!(pos("tool:tool-2") < pos("interrupt"));

    // The injected message is in the context of the second LLM call.
    let second_context = recorded_context(&state, 1);
    let saw_interrupt = second_context.messages.iter().any(|m| match m {
        Message::User(u) => matches!(&u.content, UserContent::Text(t) if t == "interrupt"),
        _ => false,
    });
    assert!(saw_interrupt);
}

#[tokio::test]
async fn forces_sequential_when_tool_has_execution_mode_sequential() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_state = Arc::new(GateState {
        first_resolved: AtomicBool::new(false),
        parallel_observed: AtomicBool::new(false),
    });
    let tool = gated_echo_tool("slow", gate.clone(), gate_state.clone())
        .with_mode(ToolExecutionMode::Sequential);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    // Config is parallel (default), but the tool forces sequential.
    let (stream_fn, _state) = mock_stream_fn(two_call_script("slow"));
    let stream = agent_loop(
        vec![user_message("run both")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_one();
    });

    let (events, _messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    // Sequential: the second tool must not start before the first finishes.
    assert!(!gate_state.parallel_observed.load(Ordering::SeqCst));
    assert_eq!(tool_result_message_end_ids(&events), ["tool-1", "tool-2"]);
}

#[tokio::test]
async fn forces_sequential_when_one_of_multiple_tools_is_sequential() {
    let execution_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let slow_gate = Arc::new(tokio::sync::Notify::new());

    let slow_tool = TestTool::new(
        "slow",
        Arc::new({
            let execution_order = execution_order.clone();
            let slow_gate = slow_gate.clone();
            move |params, _on_update| {
                let execution_order = execution_order.clone();
                let slow_gate = slow_gate.clone();
                Box::pin(async move {
                    let value = params
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    execution_order
                        .lock()
                        .unwrap()
                        .push(format!("slow:{value}"));
                    if value == "a" {
                        slow_gate.notified().await;
                    }
                    ok_result(format!("slow: {value}"))
                })
            }
        }),
    )
    .with_mode(ToolExecutionMode::Sequential);
    let fast_tool = TestTool::new(
        "fast",
        Arc::new({
            let execution_order = execution_order.clone();
            move |params, _on_update| {
                let execution_order = execution_order.clone();
                Box::pin(async move {
                    let value = params
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    execution_order
                        .lock()
                        .unwrap()
                        .push(format!("fast:{value}"));
                    ok_result(format!("fast: {value}"))
                })
            }
        }),
    );

    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(slow_tool), Arc::new(fast_tool)]),
    };

    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![
                tool_call("tool-1", "slow", json!({ "value": "a" })),
                tool_call("tool-2", "fast", json!({ "value": "b" })),
            ],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    // Parallel by default, but the slow tool forces sequential.
    let stream = agent_loop(
        vec![user_message("run both")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        slow_gate.notify_one();
    });

    let (_events, _messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    // Fast tool must not run before the slow tool finishes.
    let order = execution_order.lock().unwrap();
    assert_eq!(order.first().map(String::as_str), Some("slow:a"));
    assert!(order.contains(&"fast:b".to_owned()));
}

#[tokio::test]
async fn allows_parallel_when_all_tools_have_execution_mode_parallel() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let gate_state = Arc::new(GateState {
        first_resolved: AtomicBool::new(false),
        parallel_observed: AtomicBool::new(false),
    });
    let tool = gated_echo_tool("echo", gate.clone(), gate_state.clone())
        .with_mode(ToolExecutionMode::Parallel);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, _state) = mock_stream_fn(two_call_script("echo"));
    let stream = agent_loop(
        vec![user_message("echo both")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.notify_one();
    });

    let (_events, _messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    assert!(gate_state.parallel_observed.load(Ordering::SeqCst));
}

// ---------------------------------------------------------------------------
// Turn-level hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn uses_prepare_next_turn_snapshot_before_continuing() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let prepared = Arc::new(AtomicBool::new(false));
    let mut config = test_config();
    config.prepare_next_turn = Some({
        let prepared = prepared.clone();
        Arc::new(move |hook_context| {
            let prepared = prepared.clone();
            Box::pin(async move {
                if prepared.swap(true, Ordering::SeqCst) {
                    return None;
                }
                Some(AgentLoopTurnUpdate {
                    context: Some(AgentContext {
                        messages: hook_context.context.messages.clone(),
                        tools: hook_context.context.tools.clone(),
                    }),
                    messages: Some(vec![AgentMessage::System(rpi_ai::types::SystemMessage {
                        role: Default::default(),
                        content: rpi_ai::types::SystemContent::Text("second prompt".to_owned()),
                        sections: None,
                        tools_added: None,
                        tools_removed: None,
                        timestamp: 0,
                    })]),
                    model: None,
                    thinking_level: None,
                })
            })
        })
    });

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 2);
    // #9548: the prompt change rides a system message in the transcript.
    let second = recorded_context(&state, 1);
    let prompt = second
        .messages
        .iter()
        .filter_map(|message| match message {
            rpi_ai::types::Message::System(system) => Some(
                rpi_ai::utils::text::content_text_system(&system.content, "\n"),
            ),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(prompt, "second prompt");
}

// ---------------------------------------------------------------------------
// V14-01 FR-A/FR-B: prepareNextTurn timing (#6879) + parallel preflight
// abort (#8936) — upstream intents from agent-loop.ts @ 9841914.
// ---------------------------------------------------------------------------

/// FR-A R2: a terminal turn (`finish_turn` = true) never invokes
/// `prepare_next_turn` — compaction and other prepare-time side effects
/// vanish from stopped turns (56700d42e, #6879).
#[tokio::test]
async fn prepare_next_turn_skipped_on_stop_terminal_turn() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let prepare_calls = Arc::new(AtomicU64::new(0));
    let mut config = test_config();
    config.prepare_next_turn = Some({
        let prepare_calls = prepare_calls.clone();
        Arc::new(move |_hook_context| {
            let prepare_calls = prepare_calls.clone();
            Box::pin(async move {
                prepare_calls.fetch_add(1, Ordering::SeqCst);
                None
            })
        })
    });
    config.finish_turn = Some(Arc::new(|_hook_context| {
        Box::pin(async move { Some(rpi_agent::AgentTurnDecision::End) })
    }));

    let (stream_fn, state) = mock_stream_fn(vec![text_assistant("done")]);
    let stream = agent_loop(
        vec![user_message("hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 1);
    assert_eq!(prepare_calls.load(Ordering::SeqCst), 0);
}

/// FR-A R2: an aborted assistant turn never invokes `prepare_next_turn` —
/// the loop emits turn_end + agent_end and returns before any prepare.
#[tokio::test]
async fn prepare_next_turn_skipped_on_aborted_turn() {
    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };

    let prepare_calls = Arc::new(AtomicU64::new(0));
    let mut config = test_config();
    config.prepare_next_turn = Some({
        let prepare_calls = prepare_calls.clone();
        Arc::new(move |_hook_context| {
            let prepare_calls = prepare_calls.clone();
            Box::pin(async move {
                prepare_calls.fetch_add(1, Ordering::SeqCst);
                None
            })
        })
    });

    let (stream_fn, _state) = mock_stream_fn(
        vec![text_assistant("aborted mid-flight")]
            .into_iter()
            .map(|mut message| {
                message.stop_reason = StopReason::Aborted;
                message
            })
            .collect::<Vec<_>>(),
    );
    let stream = agent_loop(
        vec![user_message("hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    assert_eq!(prepare_calls.load(Ordering::SeqCst), 0);
    // turn_end + agent_end, no second turn_start (the prompt message's
    // start/end pair is the first one).
    assert_eq!(
        event_types(&events),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}

/// FR-A R1/R4: on a continuing turn, `prepare_next_turn` runs exactly once,
/// after `turn_end` and before `turn_start` (new sequence: turn_end →
/// prepare → turn_start).
#[tokio::test]
async fn prepare_next_turn_runs_between_turn_end_and_turn_start() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    // Shared sequence log: prepare hook and LLM calls record their order.
    let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
    let mut config = test_config();
    config.prepare_next_turn = Some({
        let log = log.clone();
        Arc::new(move |_hook_context| {
            let log = log.clone();
            Box::pin(async move {
                log.lock().unwrap().push("prepare");
                None
            })
        })
    });

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    // Wrap the scripted stream fn to record the LLM call order in the log.
    let inner = stream_fn.clone();
    let logged: StreamFn = {
        let log = log.clone();
        Arc::new(move |model, ctx, options| {
            log.lock().unwrap().push("llm");
            inner(model, ctx, options)
        })
    };
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        logged,
    );
    let (events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 2);
    assert_eq!(*log.lock().unwrap(), vec!["llm", "prepare", "llm"]);
    // turn_end precedes the next turn_start (prepare sits between them,
    // observable via the log above).
    let types = event_types(&events);
    let first_turn_end = types.iter().position(|t| *t == "turn_end").unwrap();
    let next_turn_start = types[first_turn_end + 1..]
        .iter()
        .position(|t| *t == "turn_start")
        .map(|offset| first_turn_end + 1 + offset)
        .unwrap();
    assert!(next_turn_start > first_turn_end);
}

/// FR-A R3: steering queued while prepare runs is picked up by the
/// post-prepare re-poll — but only when the earlier poll returned nothing
/// (one-at-a-time mode must not deliver two messages in one turn).
#[tokio::test]
async fn steering_queued_during_prepare_is_picked_up() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    // Queue drained by get_steering_messages; the prepare hook enqueues a
    // steering message while it "runs" (compaction-like long prepare).
    let steering_queue: Arc<Mutex<Vec<AgentMessage>>> = Arc::new(Mutex::new(Vec::new()));
    let mut config = test_config();
    config.prepare_next_turn = Some({
        let steering_queue = steering_queue.clone();
        Arc::new(move |_hook_context| {
            let steering_queue = steering_queue.clone();
            Box::pin(async move {
                steering_queue
                    .lock()
                    .unwrap()
                    .push(user_message("steered while preparing"));
                None
            })
        })
    });
    config.get_steering_messages = Some({
        let steering_queue = steering_queue.clone();
        Arc::new(move || {
            let steering_queue = steering_queue.clone();
            Box::pin(async move { steering_queue.lock().unwrap().drain(..).collect() })
        })
    });

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 2);
    // The steering message enqueued during prepare reached the second LLM
    // call (injected after prepare, before the assistant response).
    let markers = message_start_markers(&events);
    assert!(markers.contains(&"steered while preparing".to_owned()));
    let second_call_messages = recorded_context(&state, 1).messages.clone();
    assert!(second_call_messages.iter().any(|m| matches!(
        m,
        rpi_ai::Message::User(u)
            if matches!(&u.content, rpi_ai::types::UserContent::Text(t) if t.contains("steered"))
    )));
}

/// FR-B (#8936): a parallel batch whose later preflight aborts the run —
/// prepared tool tasks that have not entered `execute` synthesize
/// `"Operation aborted"` error results with full `tool_execution_end`
/// events, and nothing executes (upstream regression 8935).
#[tokio::test]
async fn parallel_preflight_abort_skips_prepared_tools() {
    let executions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let executions_for_tool = executions.clone();
    let tool = TestTool::new(
        "external_write",
        Arc::new(move |params, _on_update| {
            let executions = executions_for_tool.clone();
            Box::pin(async move {
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                executions.lock().unwrap().push(value.clone());
                ok_result(value)
            })
        }),
    );
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Parallel;
    config.before_tool_call = Some({
        Arc::new(|hook_context, signal: CancellationToken| {
            Box::pin(async move {
                // Abort the run during the SECOND tool's preflight, like the
                // upstream 8935 extension hook.
                let value = hook_context
                    .args
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if value == "second" {
                    signal.cancel();
                }
                None
            })
        })
    });

    let (stream_fn, _state) = mock_stream_fn(vec![
        assistant_message(
            vec![
                tool_call("tool-1", "external_write", json!({ "value": "first" })),
                tool_call("tool-2", "external_write", json!({ "value": "second" })),
            ],
            StopReason::ToolUse,
        ),
        // The aborted run's follow-up turn ends as an aborted assistant
        // response (the real stream fn surfaces the cancelled signal).
        {
            let mut aborted = text_assistant("aborted");
            aborted.stop_reason = StopReason::Aborted;
            aborted
        },
    ]);
    let signal = CancellationToken::new();
    let stream = agent_loop(
        vec![user_message("run both writes")],
        context,
        config,
        Some(signal),
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    // Neither tool executed: the abort landed between preflight and the
    // deferred execution pass.
    assert!(executions.lock().unwrap().is_empty());

    // Both tool calls walked the full event path with error results.
    let starts = tool_execution_end_ids(&events);
    assert_eq!(starts.len(), 2);
    let tool_result_texts: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::ToolResult(t),
            } => Some(
                t.content
                    .iter()
                    .filter_map(|c| match c {
                        ToolResultContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_result_texts,
        vec![
            "Operation aborted".to_owned(),
            "Operation aborted".to_owned()
        ]
    );
    let all_error = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionEnd { is_error, .. } => Some(*is_error),
            _ => None,
        })
        .all(|is_error| is_error);
    assert!(all_error);
}

/// #9986 (agent-loop.ts @ fb0fe823): pressing Esc during a batch leaves no
/// call without a result. The abort lands in the FIRST call's preflight; the
/// two calls that never started — one of them an unknown tool name, which
/// must not be answered "not found" — get `tool_execution_start` plus the
/// immediate `"Operation aborted"` result, `beforeToolCall` runs once, and
/// nothing executes. Sequential and parallel batches alike.
#[tokio::test]
async fn aborted_batch_answers_every_unstarted_call() {
    for mode in [ToolExecutionMode::Sequential, ToolExecutionMode::Parallel] {
        let executions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let executions_for_tool = executions.clone();
        let tool = TestTool::new(
            "external_write",
            Arc::new(move |params, _on_update| {
                let executions = executions_for_tool.clone();
                Box::pin(async move {
                    executions.lock().unwrap().push(params.to_string());
                    ok_result("done".to_owned())
                })
            }),
        );
        let context = AgentContext {
            messages: Vec::new(),
            tools: Some(vec![Arc::new(tool)]),
        };
        let hook_calls: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let hook_calls_for_hook = hook_calls.clone();
        let mut config = test_config();
        config.tool_execution = mode;
        config.before_tool_call =
            Some(Arc::new(move |_hook_context, signal: CancellationToken| {
                let hook_calls = hook_calls_for_hook.clone();
                Box::pin(async move {
                    *hook_calls.lock().unwrap() += 1;
                    signal.cancel();
                    None
                })
            }));
        let (stream_fn, _state) = mock_stream_fn(vec![
            assistant_message(
                vec![
                    tool_call("tool-1", "external_write", json!({ "value": "first" })),
                    tool_call("tool-2", "external_write", json!({ "value": "second" })),
                    tool_call("tool-3", "no_such_tool", json!({})),
                ],
                StopReason::ToolUse,
            ),
            {
                let mut aborted = text_assistant("aborted");
                aborted.stop_reason = StopReason::Aborted;
                aborted
            },
        ]);
        let signal = CancellationToken::new();
        let stream = agent_loop(
            vec![user_message("run the batch")],
            context,
            config,
            Some(signal),
            stream_fn,
        );
        let (events, messages) = collect(stream).await;

        assert!(executions.lock().unwrap().is_empty(), "{mode:?}");
        assert_eq!(
            *hook_calls.lock().unwrap(),
            1,
            "{mode:?}: the hook runs once"
        );
        let starts = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolExecutionStart { .. }))
            .count();
        assert_eq!(starts, 3, "{mode:?}: every call is announced");
        let ends = tool_execution_end_ids(&events);
        assert_eq!(ends.len(), 3, "{mode:?}: every call is ended");
        let tool_result_texts: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::MessageEnd {
                    message: AgentMessage::ToolResult(t),
                } => Some(
                    t.content
                        .iter()
                        .filter_map(|c| match c {
                            ToolResultContent::Text(text) => Some(text.text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(""),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_result_texts,
            vec![
                "Operation aborted".to_owned(),
                "Operation aborted".to_owned(),
                "Operation aborted".to_owned()
            ],
            "{mode:?}"
        );
        // The session holds a result for every tool call of the assistant
        // message: no dangling call for the next provider request.
        let tool_results = messages
            .iter()
            .filter(|m| matches!(m, AgentMessage::ToolResult(_)))
            .count();
        assert_eq!(tool_results, 3, "{mode:?}");
    }
}

#[tokio::test]
async fn stops_after_turn_when_finish_turn_returns_true() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let steering_polls = Arc::new(Mutex::new(0u32));
    let follow_up_polls = Arc::new(Mutex::new(0u32));
    let callback_tool_result_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let callback_context_roles: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let mut config = test_config();
    config.get_steering_messages = Some({
        let steering_polls = steering_polls.clone();
        Arc::new(move || {
            let steering_polls = steering_polls.clone();
            Box::pin(async move {
                *steering_polls.lock().unwrap() += 1;
                Vec::new()
            })
        })
    });
    config.get_follow_up_messages = Some({
        let follow_up_polls = follow_up_polls.clone();
        Arc::new(move || {
            let follow_up_polls = follow_up_polls.clone();
            Box::pin(async move {
                *follow_up_polls.lock().unwrap() += 1;
                vec![user_message("follow up should stay queued")]
            })
        })
    });
    config.finish_turn = Some({
        let callback_tool_result_ids = callback_tool_result_ids.clone();
        let callback_context_roles = callback_context_roles.clone();
        Arc::new(move |hook_context| {
            let callback_tool_result_ids = callback_tool_result_ids.clone();
            let callback_context_roles = callback_context_roles.clone();
            Box::pin(async move {
                assert!(matches!(hook_context.message, AssistantMessage { .. }));
                *callback_tool_result_ids.lock().unwrap() = hook_context
                    .tool_results
                    .iter()
                    .map(|t| t.tool_call_id.clone())
                    .collect();
                *callback_context_roles.lock().unwrap() =
                    message_roles(&hook_context.context.messages)
                        .iter()
                        .map(|r| (*r).to_owned())
                        .collect();
                Some(rpi_agent::AgentTurnDecision::End)
            })
        })
    });

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("should not run"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert_eq!(call_count(&state), 1);
    assert_eq!(*executed.lock().unwrap(), vec![json!("hello")]);
    assert_eq!(*steering_polls.lock().unwrap(), 1);
    assert_eq!(*follow_up_polls.lock().unwrap(), 0);
    assert_eq!(
        *callback_tool_result_ids.lock().unwrap(),
        vec!["tool-1".to_owned()]
    );
    assert_eq!(
        *callback_context_roles.lock().unwrap(),
        vec!["system", "user", "assistant", "toolResult"]
    );
    assert_eq!(
        message_roles(&messages),
        ["system", "user", "assistant", "toolResult"]
    );
    assert_eq!(
        event_types(&events),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "tool_execution_start",
            "tool_execution_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}

#[tokio::test]
async fn stops_after_tool_batch_when_every_tool_result_terminates() {
    let tool = TestTool::new(
        "echo",
        Arc::new(|params, _on_update| {
            Box::pin(async move {
                let value = params.get("value").cloned().unwrap_or(Value::Null);
                Ok(AgentToolResult {
                    content: vec![ToolResultContent::Text(TextContent {
                        text: format!("echoed: {value}"),
                        text_signature: None,
                    })],
                    details: json!({ "value": value }),
                    terminate: Some(true),
                    ..Default::default()
                })
            })
        }),
    );
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, state) = mock_stream_fn(vec![assistant_message(
        vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
        StopReason::ToolUse,
    )]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert_eq!(call_count(&state), 1);
    assert_eq!(
        message_roles(&messages),
        ["system", "user", "assistant", "toolResult"]
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::TurnEnd { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn continues_after_parallel_tool_calls_when_not_all_terminate() {
    let tool = TestTool::new(
        "echo",
        Arc::new(|params, _on_update| {
            Box::pin(async move {
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Ok(AgentToolResult {
                    content: vec![ToolResultContent::Text(TextContent {
                        text: format!("echoed: {value}"),
                        text_signature: None,
                    })],
                    details: json!({ "value": value }),
                    terminate: Some(value == "first"),
                    ..Default::default()
                })
            })
        }),
    );
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Parallel;
    let (stream_fn, state) = mock_stream_fn(two_call_script("echo"));
    let stream = agent_loop(
        vec![user_message("echo both")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, messages) = collect(stream).await;

    assert_eq!(call_count(&state), 2);
    assert_eq!(
        message_roles(&messages),
        [
            "system",
            "user",
            "assistant",
            "toolResult",
            "toolResult",
            "assistant"
        ]
    );
}

#[tokio::test]
async fn allows_after_tool_call_to_mark_batch_as_terminating() {
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.after_tool_call = Some(Arc::new(|_hook_context, _signal| {
        Box::pin(async move {
            Ok(Some(rpi_agent::agent_loop::AfterToolCallResult {
                terminate: Some(true),
                ..Default::default()
            }))
        })
    }));

    let (stream_fn, state) = mock_stream_fn(vec![assistant_message(
        vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
        StopReason::ToolUse,
    )]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 1);
}

// ---------------------------------------------------------------------------
// beforeToolCall terminate — upstream agent-loop.test.ts:1253, 1312
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stops_after_blocked_tool_call_when_before_tool_call_sets_terminate_true() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.before_tool_call = Some(Arc::new(|_hook_context, _signal| {
        Box::pin(async move {
            Some(BeforeToolCallResult {
                block: Some(true),
                reason: Some("Blocked by policy".to_owned()),
                terminate: Some(true),
                ..Default::default()
            })
        })
    }));

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("should not run"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, messages) = collect(stream).await;

    let tool_result = messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::ToolResult(t) => Some(t),
            _ => None,
        })
        .expect("a toolResult message exists");
    assert!(executed.lock().unwrap().is_empty());
    assert_eq!(call_count(&state), 1);
    assert!(tool_result.is_error);
    assert!(tool_result.content.iter().any(|c| match c {
        ToolResultContent::Text(t) => t.text == "Blocked by policy",
        _ => false,
    }));
}

#[tokio::test]
async fn continues_after_mixed_batch_with_one_terminating_blocked_call() {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Parallel;
    config.before_tool_call = Some(Arc::new(|hook_context, _signal| {
        let value = hook_context
            .args
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Box::pin(async move {
            if value == "first" {
                Some(BeforeToolCallResult {
                    block: Some(true),
                    reason: Some("Blocked first".to_owned()),
                    terminate: Some(true),
                    ..Default::default()
                })
            } else {
                None
            }
        })
    }));

    let (stream_fn, state) = mock_stream_fn(two_call_script("echo"));
    let stream = agent_loop(
        vec![user_message("echo both")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(executed.lock().unwrap().as_slice(), &["second".to_owned()]);
    assert_eq!(call_count(&state), 2);
}

// ---------------------------------------------------------------------------
// agentLoopContinue with AgentMessage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_loop_continue_throws_when_context_has_no_messages() {
    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, _state) = mock_stream_fn(vec![]);
    let result = agent_loop_continue(context, test_config(), None, stream_fn);
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("must fail validation"),
    };
    assert_eq!(error.to_string(), "Cannot continue: no messages in context");
}

#[tokio::test]
async fn agent_loop_continue_throws_when_last_message_is_assistant() {
    let context = AgentContext {
        messages: vec![
            user_message("Hello"),
            AgentMessage::Assistant(text_assistant("Hi")),
        ],
        tools: None,
    };
    let (stream_fn, _state) = mock_stream_fn(vec![]);
    let result = agent_loop_continue(context, test_config(), None, stream_fn);
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("must fail validation"),
    };
    assert_eq!(
        error.to_string(),
        "Cannot continue from message role: assistant"
    );
}

#[tokio::test]
async fn agent_loop_continue_from_existing_context_without_user_message_events() {
    let context = AgentContext {
        messages: vec![user_message("Hello")],
        tools: None,
    };
    let (stream_fn, _state) = mock_stream_fn(vec![text_assistant("Response")]);
    let stream =
        agent_loop_continue(context, test_config(), None, stream_fn).expect("validation passes");
    let (events, messages) = collect(stream).await;

    // Only the new assistant message is returned (not the existing user one).
    assert_eq!(messages.len(), 1);
    assert_eq!(message_roles(&messages), ["assistant"]);

    // No message events for the pre-existing user message.
    let message_end_roles: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd { message } => Some(message),
            _ => None,
        })
        .map(|m| match m {
            AgentMessage::Assistant(_) => "assistant",
            AgentMessage::User(_) => "user",
            _ => "other",
        })
        .collect();
    assert_eq!(message_end_roles, ["assistant"]);
}

#[tokio::test]
async fn agent_loop_continue_allows_custom_message_as_last_message() {
    let custom = AgentMessage::Custom(CustomMessage {
        role: CustomRole::Custom,
        custom_type: "hook".to_owned(),
        content: UserContent::Text("Hook content".to_owned()),
        display: true,
        details: None,
        timestamp: 5,
    });
    let context = AgentContext {
        messages: vec![custom],
        tools: None,
    };

    // The real convertToLlm maps custom messages to user messages.
    let (stream_fn, state) = mock_stream_fn(vec![text_assistant("Response to custom message")]);
    let stream =
        agent_loop_continue(context, test_config(), None, stream_fn).expect("validation passes");
    let (_events, messages) = collect(stream).await;

    assert_eq!(messages.len(), 1);
    assert_eq!(message_roles(&messages), ["assistant"]);
    let llm_context = recorded_context(&state, 0);
    assert!(
        llm_context
            .messages
            .iter()
            .any(|m| matches!(m, Message::User(u) if matches!(&u.content, UserContent::Blocks(_))))
    );
}

// ---------------------------------------------------------------------------
// API key resolution / abort inside tool preflight (requirements §4.3 anchors;
// agent-loop.ts:305-306 and agent-loop.ts:629-650/478-480)
// ---------------------------------------------------------------------------

fn recorded_api_key(state: &Arc<Mutex<MockScript>>, index: usize) -> Option<String> {
    state.lock().unwrap().calls[index].options.api_key.clone()
}

#[tokio::test]
async fn resolves_api_key_dynamically_before_each_llm_call() {
    // `getApiKey` is re-invoked before every LLM request and wins over the
    // static `config.apiKey` (agent-loop.ts:305-306).
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed);
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let key_calls = Arc::new(AtomicU64::new(0));
    let mut config = test_config();
    config.stream_options.api_key = Some("static-key".to_owned());
    config.get_api_key = Some({
        let key_calls = key_calls.clone();
        Arc::new(move |_provider: String| {
            let key_calls = key_calls.clone();
            Box::pin(async move {
                let n = key_calls.fetch_add(1, Ordering::SeqCst);
                Some(format!("key-{}", n + 1))
            })
        })
    });

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(call_count(&state), 2);
    assert_eq!(key_calls.load(Ordering::SeqCst), 2);
    assert_eq!(recorded_api_key(&state, 0).as_deref(), Some("key-1"));
    assert_eq!(recorded_api_key(&state, 1).as_deref(), Some("key-2"));

    // Fallback branch: hook returning `None` — or an empty string, which
    // upstream `||` treats as missing — falls back to the static config key.
    for hook_result in [None, Some(String::new())] {
        let mut config = test_config();
        config.stream_options.api_key = Some("static-key".to_owned());
        config.get_api_key = Some({
            let hook_result = hook_result.clone();
            Arc::new(move |_provider: String| {
                let hook_result = hook_result.clone();
                Box::pin(async move { hook_result })
            })
        });

        let (stream_fn, state) = mock_stream_fn(vec![text_assistant("done")]);
        let context = AgentContext {
            messages: Vec::new(),
            tools: None,
        };
        let stream = agent_loop(
            vec![user_message("hello")],
            context,
            config,
            None,
            stream_fn,
        );
        let (_events, _messages) = collect(stream).await;

        assert_eq!(call_count(&state), 1);
        assert_eq!(recorded_api_key(&state, 0).as_deref(), Some("static-key"));
    }
}

#[tokio::test]
async fn abort_in_before_tool_call_yields_operation_aborted_error_result() {
    // Preflight abort checks (agent-loop.ts:629-635, 644-650): an abort
    // observed inside `beforeToolCall` short-circuits to an immediate error
    // result with the verbatim text "Operation aborted"; the tool never
    // executes. In a sequential batch the remaining calls no longer break
    // out of the loop (#9986, agent-loop.ts @ fb0fe823): each is announced
    // and answered with the same immediate error result, so none is left
    // without a result in the session (G2 expected change, V110-02).
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Sequential;
    config.before_tool_call = Some(Arc::new(|_hook_context, signal: CancellationToken| {
        Box::pin(async move {
            // The hook receives the run's abort token; cancelling it here
            // simulates an abort observed mid-preflight.
            signal.cancel();
            None
        })
    }));

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![
                tool_call("tool-1", "echo", json!({ "value": "first" })),
                tool_call("tool-2", "echo", json!({ "value": "second" })),
            ],
            StopReason::ToolUse,
        ),
        // The loop's next LLM call answers with an aborted message so the run
        // terminates (upstream behavior once the signal is cancelled).
        assistant_message(Vec::new(), StopReason::Aborted),
    ]);
    let signal = CancellationToken::new();
    let stream = agent_loop(
        vec![user_message("echo both")],
        context,
        config,
        Some(signal),
        stream_fn,
    );
    let (events, messages) = tokio::time::timeout(Duration::from_secs(5), collect(stream))
        .await
        .expect("loop must not hang");

    // The tool never executed.
    assert!(executed.lock().unwrap().is_empty());

    // The first call short-circuited with the verbatim abort text...
    let (is_error, result_text) = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                is_error, result, ..
            } => {
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|content| content.first())
                    .and_then(|block| block.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Some((*is_error, text))
            }
            _ => None,
        })
        .expect("tool_execution_end emitted");
    assert!(is_error);
    assert_eq!(result_text, "Operation aborted");

    // ...and the second call, which never started, is announced and
    // answered with the same error instead of being skipped.
    let start_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(start_ids, ["tool-1", "tool-2"]);
    assert_eq!(turn_end_tool_result_ids(&events), ["tool-1", "tool-2"]);
    let tool_results: Vec<&rpi_ai::types::ToolResultMessage> = messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::ToolResult(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert!(tool_results.iter().all(|result| result.is_error));

    // The aborted second LLM response ended the run.
    assert_eq!(call_count(&state), 2);
    let AgentMessage::Assistant(last) = messages.last().expect("assistant tail") else {
        panic!("expected assistant tail");
    };
    assert_eq!(last.stop_reason, StopReason::Aborted);
}

// ---------------------------------------------------------------------------
// Tool preflight / hook failure anchors (requirements §4.3 items 4 and 6;
// agent-loop.ts:608-614, 636-641, 657-663, 743-746)
// ---------------------------------------------------------------------------

/// `(is_error, first content text)` of the first `tool_execution_end` event.
fn first_tool_execution_end_outcome(events: &[AgentEvent]) -> (bool, String) {
    events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolExecutionEnd {
                is_error, result, ..
            } => {
                let text = result
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|content| content.first())
                    .and_then(|block| block.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Some((*is_error, text))
            }
            _ => None,
        })
        .expect("tool_execution_end emitted")
}

#[tokio::test]
async fn before_tool_call_block_yields_error_result_without_executing() {
    // `block: true` prevents execution; the loop emits an error tool result
    // and continues (agent-loop.ts:636-641). Two variants: the default
    // blocked message and a custom reason.
    for (hook_result, expected_text) in [
        (
            BeforeToolCallResult {
                block: Some(true),
                ..Default::default()
            },
            "Tool execution was blocked".to_owned(),
        ),
        (
            BeforeToolCallResult {
                block: Some(true),
                reason: Some("nope: dangerous command".to_owned()),
                ..Default::default()
            },
            "nope: dangerous command".to_owned(),
        ),
    ] {
        let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let tool = echo_tool(executed.clone());
        let context = AgentContext {
            messages: Vec::new(),
            tools: Some(vec![Arc::new(tool)]),
        };

        let mut config = test_config();
        config.before_tool_call = Some({
            let hook_result = hook_result.clone();
            Arc::new(move |_hook_context, _signal| {
                let hook_result = hook_result.clone();
                Box::pin(async move { Some(hook_result) })
            })
        });

        let (stream_fn, state) = mock_stream_fn(vec![
            assistant_message(
                vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
                StopReason::ToolUse,
            ),
            text_assistant("done"),
        ]);
        let stream = agent_loop(
            vec![user_message("echo something")],
            context,
            config,
            None,
            stream_fn,
        );
        let (events, messages) = collect(stream).await;

        assert!(executed.lock().unwrap().is_empty());
        let (is_error, result_text) = first_tool_execution_end_outcome(&events);
        assert!(is_error);
        assert_eq!(result_text, expected_text);

        // The error result reached the transcript and the loop continued.
        let tool_result = messages.iter().find_map(|m| match m {
            AgentMessage::ToolResult(t) => Some(t),
            _ => None,
        });
        assert_eq!(tool_result.map(|t| t.is_error), Some(true));
        assert_eq!(call_count(&state), 2);
        assert_eq!(message_roles(&messages).last().copied(), Some("assistant"));
    }
}

#[tokio::test]
async fn tool_not_found_yields_error_result_without_executing() {
    // Unknown tool name -> immediate error result with the verbatim upstream
    // text (agent-loop.ts:608-614); the loop is not interrupted.
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "ghost", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert!(executed.lock().unwrap().is_empty());
    let (is_error, result_text) = first_tool_execution_end_outcome(&events);
    assert!(is_error);
    assert_eq!(result_text, "Tool ghost not found");

    let tool_result = messages.iter().find_map(|m| match m {
        AgentMessage::ToolResult(t) => Some(t),
        _ => None,
    });
    assert_eq!(tool_result.map(|t| t.is_error), Some(true));
    assert_eq!(call_count(&state), 2);
    assert_eq!(message_roles(&messages).last().copied(), Some("assistant"));
}

#[tokio::test]
async fn validation_failure_yields_error_result_without_executing() {
    // Arguments failing schema validation become an error tool result
    // carrying the validation message (agent-loop.ts:657-663 catch-all);
    // execute never runs and the loop continues.
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let (stream_fn, state) = mock_stream_fn(vec![
        // Missing the required `value` property: coercion cannot synthesize
        // it, so schema validation must fail.
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({}))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert!(executed.lock().unwrap().is_empty());
    let (is_error, result_text) = first_tool_execution_end_outcome(&events);
    assert!(is_error);
    assert!(
        result_text.starts_with("Validation failed for tool \"echo\":"),
        "unexpected validation error text: {result_text}"
    );

    let tool_result = messages.iter().find_map(|m| match m {
        AgentMessage::ToolResult(t) => Some(t),
        _ => None,
    });
    assert_eq!(tool_result.map(|t| t.is_error), Some(true));
    assert_eq!(call_count(&state), 2);
    assert_eq!(message_roles(&messages).last().copied(), Some("assistant"));
}

#[tokio::test]
async fn malformed_final_arguments_yield_error_result_without_executing() {
    // A provider whose authoritative final parse failed sets
    // `arguments_error`; validate_tool_arguments rejects it before the tool
    // runs, so a malformed preview can never execute.
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };
    let mut call = tool_call("tool-1", "echo", json!({}));
    if let AssistantContent::ToolCall(call) = &mut call {
        call.arguments_error = Some("expected value at line 1 column 1".to_owned());
    }

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(vec![call], StopReason::ToolUse),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        test_config(),
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert!(executed.lock().unwrap().is_empty());
    let (is_error, result_text) = first_tool_execution_end_outcome(&events);
    assert!(is_error);
    assert!(
        result_text.starts_with("Invalid arguments for tool \"echo\":"),
        "unexpected error text: {result_text}"
    );
    let tool_result = messages.iter().find_map(|m| match m {
        AgentMessage::ToolResult(t) => Some(t),
        _ => None,
    });
    assert_eq!(tool_result.map(|t| t.is_error), Some(true));
    assert_eq!(call_count(&state), 2);
}

#[tokio::test]
async fn after_tool_call_hook_error_degrades_to_error_result() {
    // Upstream wraps `afterToolCall` in try/catch: a failing hook replaces
    // the whole outcome with an error result carrying the error text
    // (agent-loop.ts:743-746). The tool itself executed fine; the loop
    // continues.
    let executed: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tool = echo_tool(executed.clone());
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(tool)]),
    };

    let mut config = test_config();
    config.after_tool_call = Some(Arc::new(|_hook_context, _signal| {
        Box::pin(async move { Err(AgentError::Message("after hook exploded".to_owned())) })
    }));

    let (stream_fn, state) = mock_stream_fn(vec![
        assistant_message(
            vec![tool_call("tool-1", "echo", json!({ "value": "hello" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ]);
    let stream = agent_loop(
        vec![user_message("echo something")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    // The tool executed; the hook failure replaced its result.
    assert_eq!(*executed.lock().unwrap(), vec![json!("hello")]);
    let (is_error, result_text) = first_tool_execution_end_outcome(&events);
    assert!(is_error);
    assert_eq!(result_text, "after hook exploded");

    let tool_result = messages
        .iter()
        .find_map(|m| match m {
            AgentMessage::ToolResult(t) => Some(t),
            _ => None,
        })
        .expect("tool result message");
    assert!(tool_result.is_error);
    let ToolResultContent::Text(content) = &tool_result.content[0] else {
        panic!("expected text content");
    };
    assert_eq!(content.text, "after hook exploded");
    assert_eq!(call_count(&state), 2);
    assert_eq!(message_roles(&messages).last().copied(), Some("assistant"));
}

// ---------------------------------------------------------------------------
// P1-4: a panicking parallel tool task must still pair its start with an
// end event — start is emitted before spawn, the task dies before its own
// end emit, so the fill loop must emit the replacement end (still before
// the tool-result message).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parallel_task_panic_still_emits_tool_execution_end_for_missing_slot() {
    let ok_tool = TestTool::new(
        "echo",
        Arc::new(|params, _on_update| {
            Box::pin(async move {
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Ok(AgentToolResult {
                    content: vec![ToolResultContent::Text(TextContent {
                        text: format!("echoed: {value}"),
                        text_signature: None,
                    })],
                    details: json!({ "value": value }),
                    terminate: None,
                    ..Default::default()
                })
            })
        }),
    );
    let boom_tool = TestTool::new(
        "boom",
        Arc::new(|_params, _on_update| {
            Box::pin(async move {
                panic!("intentional parallel task panic (P1-4 regression)");
            })
        }),
    );
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(ok_tool), Arc::new(boom_tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Parallel;
    let script = vec![
        assistant_message(
            vec![
                tool_call("tool-1", "echo", json!({ "value": "first" })),
                tool_call("tool-2", "boom", json!({ "value": "second" })),
            ],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ];
    let (stream_fn, state) = mock_stream_fn(script);
    let stream = agent_loop(
        vec![user_message("run both")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    // Both starts must be paired with ends — the panicked task's end comes
    // from the JoinError fill loop ("Tool task failed"), not the task body.
    let start_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    let end_ids = tool_execution_end_ids(&events);
    assert_eq!(start_ids.len(), 2, "both tools started");
    assert!(
        end_ids.iter().any(|id| id == "tool-1") && end_ids.iter().any(|id| id == "tool-2"),
        "every start paired with an end: starts={start_ids:?} ends={end_ids:?}"
    );
    // The panicked slot's end is an error result emitted before the turn ends.
    let boom_end = events.iter().find_map(|e| match e {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            is_error,
            ..
        } if tool_call_id == "tool-2" => Some(*is_error),
        _ => None,
    });
    assert_eq!(boom_end, Some(true), "panicked slot ends as error");
    // The loop still converges to the next assistant turn.
    assert_eq!(call_count(&state), 2);
}

// ---------------------------------------------------------------------------
// rc.12 review (P2): the same containment for SEQUENTIAL batches — a
// panicking tool must produce an error tool-result pair, not kill the run
// task (pre-fix: the panic skipped `run_agent_prompt` cleanup and every
// later prompt was rejected with "Agent is already processing").
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sequential_task_panic_is_contained_as_error_tool_result() {
    let boom_tool = TestTool::new(
        "boom",
        Arc::new(|_params, _on_update| {
            Box::pin(async move {
                panic!("intentional sequential task panic (rc.12 regression)");
            })
        }),
    );
    let context = AgentContext {
        messages: Vec::new(),
        tools: Some(vec![Arc::new(boom_tool)]),
    };

    let mut config = test_config();
    config.tool_execution = ToolExecutionMode::Sequential;
    let script = vec![
        assistant_message(
            vec![tool_call("tool-1", "boom", json!({ "value": "x" }))],
            StopReason::ToolUse,
        ),
        text_assistant("done"),
    ];
    let (stream_fn, state) = mock_stream_fn(script);
    let stream = agent_loop(
        vec![user_message("run it")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    // start/end pair with an error result, and the loop converges.
    let start_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(start_ids, vec!["tool-1".to_owned()]);
    let boom_end = events.iter().find_map(|e| match e {
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            is_error,
            ..
        } if tool_call_id == "tool-1" => Some(*is_error),
        _ => None,
    });
    assert_eq!(
        boom_end,
        Some(true),
        "panicked sequential tool ends as error: {events:?}"
    );
    assert_eq!(call_count(&state), 2, "loop converged to the next turn");
}

// ---------------------------------------------------------------------------
// #9055 (b2602be77 "optimize EventStream queue") — AgentEventStream mirror.
//
// Upstream replaced the O(n) `Array.shift()` queue with a two-stack FifoQueue.
// The rpi `AgentEventStream` (agent_loop.rs) is mpsc-channel-backed (O(1)
// dequeue), so the quadratic blowup cannot occur; these tests port the
// upstream regression semantics (buffered drain order, post-terminal push,
// end-wakes-waiters) plus the linearity assertion on the drain path.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn event_stream_drains_buffered_events_in_order_9055() {
    let stream = AgentEventStream::new();
    stream.push(AgentEvent::AgentStart);
    stream.push(AgentEvent::TurnStart);
    stream.push(AgentEvent::AgentEnd { messages: vec![] });
    // AgentEnd flips `done`: later pushes are dropped.
    stream.push(AgentEvent::TurnStart);
    stream.end(vec![]);

    let result = stream.clone().result().await;
    assert!(result.is_empty());

    let types = stream
        .clone()
        .map(|e| event_type(&e))
        .collect::<Vec<_>>()
        .await;
    assert_eq!(types, vec!["agent_start", "turn_start", "agent_end"]);
}

#[tokio::test]
async fn event_stream_end_wakes_waiting_consumers_9055() {
    let stream = AgentEventStream::new();

    let mut first = stream.clone();
    let mut second = stream.clone();
    let producer = stream.clone();

    let mut f1 = Box::pin(first.next());
    let mut f2 = Box::pin(second.next());
    assert!(futures::poll!(&mut f1).is_pending());
    assert!(futures::poll!(&mut f2).is_pending());

    producer.end(vec![]);
    assert!(f1.await.is_none());
    assert!(f2.await.is_none());
}

/// Linearity assertion: draining 10⁴ vs 10⁵ buffered events stays in the
/// linear regime (O(1) dequeues → ratio ≈ 10×; a shift-style O(n) dequeue
/// would approach 100×). Generous bounds only fail on quadratic blowups.
#[tokio::test]
async fn event_stream_buffered_drain_is_linear_9055() {
    async fn drain_round(n: u32) -> (u32, std::time::Duration) {
        let start = std::time::Instant::now();
        let stream = AgentEventStream::new();
        for _ in 0..n {
            stream.push(AgentEvent::AgentStart);
        }
        stream.end(vec![]);
        let mut iter = stream.clone();
        let mut drained = 0u32;
        while iter.next().await.is_some() {
            drained += 1;
        }
        (drained, start.elapsed())
    }

    let (small_count, small) = drain_round(10_000).await;
    let (large_count, large) = drain_round(100_000).await;
    assert_eq!((small_count, large_count), (10_000, 100_000));
    assert!(
        large.as_secs() < 5,
        "100k drain took {large:?} (quadratic?)"
    );
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-9);
    assert!(
        ratio < 50.0,
        "drain time ratio 100k/10k = {ratio:.1}x (linear ≈ 10x, quadratic ≈ 100x)"
    );
}

// ---------------------------------------------------------------------------
// V15-13 FR-L3 (rpi#53): per-delta clone elimination
// ---------------------------------------------------------------------------

/// Long-stream simulation: 64 thinking deltas queued before consumption share
/// one live handle from the stream fn through the loop into every event. Delta
/// construction only appends text and clones the handle; the authoritative
/// terminal message is still materialized exactly once.
#[tokio::test]
async fn v1513_streaming_deltas_share_one_live_handle_end_to_end() {
    use rpi_agent::agent_loop::{AgentEventSink, run_agent_loop};
    use rpi_ai::types::SharedAssistantMessage;

    const DELTAS: usize = 64;
    const DELTA: &str = "段落的思考内容，逐步累积。";

    let shared = SharedAssistantMessage::new(pending_assistant(""));
    let final_text = DELTA.repeat(DELTAS);
    let final_message = {
        let mut message = pending_assistant(&final_text);
        message.stop_reason = StopReason::Stop;
        message
    };

    let stream_fn: StreamFn = {
        let shared = shared.clone();
        let final_message = final_message.clone();
        Arc::new(move |_model, _context, _options| {
            let shared = shared.clone();
            let final_message = final_message.clone();
            let mut events = VecDeque::new();
            events.push_back(StreamEvent::Start {
                partial: shared.clone(),
            });
            for _ in 0..DELTAS {
                shared.with_mut(|partial| {
                    let AssistantContent::Text(text) = &mut partial.content[0] else {
                        unreachable!("text fixture")
                    };
                    text.text.push_str(DELTA);
                });
                events.push_back(StreamEvent::TextDelta {
                    content_index: 0,
                    delta: DELTA.to_owned(),
                    partial: shared.clone(),
                });
            }
            events.push_back(StreamEvent::Done {
                reason: DoneReason::Stop,
                message: final_message,
            });
            futures::stream::iter(events).boxed()
        })
    };

    let collected: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_target = collected.clone();
    let emit: AgentEventSink = Arc::new(move |event| {
        let target = sink_target.clone();
        Box::pin(async move {
            target.lock().unwrap().push(event);
        })
    });

    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let messages = run_agent_loop(
        vec![user_message("长思考请求")],
        context,
        test_config(),
        emit,
        None,
        stream_fn,
    )
    .await;

    let events = collected.lock().unwrap().clone();
    let updates: Vec<&AgentEvent> = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::MessageUpdate { .. }))
        .collect();
    assert_eq!(updates.len(), DELTAS, "one MessageUpdate per delta");
    for (index, event) in updates.iter().enumerate() {
        let AgentEvent::MessageUpdate {
            message,
            assistant_message_event,
        } = event
        else {
            unreachable!("filtered above")
        };
        assert!(
            message.ptr_eq(&shared),
            "delta {index}: event must retain the shared live handle"
        );
        let StreamEvent::TextDelta { partial, .. } = assistant_message_event.as_ref() else {
            panic!("delta {index}: expected a TextDelta assistant_message_event");
        };
        assert!(partial.ptr_eq(&shared));
        assert!(partial.ptr_eq(message));
    }
    // Backlog semantics: every buffered partial observes the latest content.
    shared.with(|partial| match &partial.content[0] {
        AssistantContent::Text(text) => assert_eq!(text.text, final_text),
        other => panic!("expected text content, got {other:?}"),
    });

    // The final message list: user prompt + the final assistant message once.
    assert_eq!(messages.len(), 2, "final: {:?}", message_kinds(&messages));
    match &messages[1] {
        AgentMessage::Assistant(assistant) => {
            assert_eq!(assistant.stop_reason, StopReason::Stop);
            match &assistant.content[0] {
                AssistantContent::Text(content) => assert_eq!(content.text, final_text),
                other => panic!("expected text content, got {other:?}"),
            }
        }
        other => panic!("expected assistant tail, got {other:?}"),
    }
}

fn pending_assistant(text: &str) -> AssistantMessage {
    assistant_message(
        vec![AssistantContent::Text(TextContent {
            text: text.to_owned(),
            text_signature: None,
        })],
        StopReason::Pending,
    )
}

fn message_kinds(messages: &[AgentMessage]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|message| match message {
            AgentMessage::System(_) => "system",
            AgentMessage::User(_) => "user",
            AgentMessage::Assistant(_) => "assistant",
            AgentMessage::ToolResult(_) => "tool_result",
            AgentMessage::BashExecution(_) => "bash_execution",
            AgentMessage::Custom(_) => "custom",
            _ => "other",
        })
        .collect()
}

/// V16-03 FR-D R5 (`prepareRequest`, agent-loop.ts:218-235 @ b4afdddf):
/// the hook runs immediately before every conversational provider request,
/// including the first, and its replacement context reaches the request.
/// It does not poll queues (steering is polled by the loop's own gates).
#[tokio::test]
async fn prepare_request_runs_for_every_request_and_replaces_context() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, state) = mock_stream_fn(vec![text_assistant("one"), text_assistant("two")]);
    let mut config = test_config();
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_for_hook = hook_calls.clone();
    config.prepare_request = Some(Arc::new(
        move |request: rpi_agent::PrepareRequestContext| {
            let hook_calls = hook_calls_for_hook.clone();
            Box::pin(async move {
                hook_calls.fetch_add(1, Ordering::SeqCst);
                let mut messages = request.context.messages;
                messages.push(user_message("hook injected"));
                Some(rpi_agent::AgentRequestUpdate {
                    context: Some(AgentContext {
                        messages,
                        tools: request.context.tools,
                    }),
                    ..Default::default()
                })
            })
        },
    ));

    // One steering message after the first turn forces a second request.
    let steering_polls = Arc::new(AtomicUsize::new(0));
    let steering_polls_for_hook = steering_polls.clone();
    config.get_steering_messages = Some(Arc::new(move || {
        let polls = steering_polls_for_hook.clone();
        Box::pin(async move {
            if polls.fetch_add(1, Ordering::SeqCst) == 1 {
                vec![user_message("steer")]
            } else {
                Vec::new()
            }
        })
    }));

    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(hook_calls.load(Ordering::SeqCst), 2, "one call per request");
    let calls = state.lock().expect("state");
    assert_eq!(calls.calls.len(), 2, "two provider requests");
    let render = |call: &RecordedCall| {
        call.context
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::User(user) => match &user.content {
                    UserContent::Text(text) => Some(text.clone()),
                    UserContent::Blocks(_) => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(
        render(&calls.calls[0])
            .iter()
            .any(|text| text == "hook injected"),
        "first request carries the hook context"
    );
    assert!(
        render(&calls.calls[1])
            .iter()
            .any(|text| text == "hook injected"),
        "second request carries the hook context"
    );
    assert!(
        render(&calls.calls[1]).iter().any(|text| text == "steer"),
        "steering still delivers through the normal gate"
    );
}

/// V16-03 FR-D R1 (`finishTurn` continuation, agent-loop.ts:255-275 @
/// b4afdddf): `{action: "continue"}` ensures one next provider request;
/// since no tool result/steering/follow-up scheduling satisfies it, the loop
/// runs one context-only turn.
#[tokio::test]
async fn finish_turn_continue_runs_one_context_only_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, state) = mock_stream_fn(vec![text_assistant("one"), text_assistant("two")]);
    let mut config = test_config();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_hook = calls.clone();
    config.finish_turn = Some(Arc::new(move |_turn: rpi_agent::AgentTurnContext| {
        let calls = calls_for_hook.clone();
        Box::pin(async move {
            // Continue once, then preserve normal scheduling.
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Some(rpi_agent::AgentTurnDecision::Continue)
            } else {
                None
            }
        })
    }));

    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, messages) = collect(stream).await;

    assert_eq!(calls.load(Ordering::SeqCst), 2, "hook ran once per turn");
    assert_eq!(state.lock().expect("state").calls.len(), 2);
    assert_eq!(message_roles(&messages), ["user", "assistant", "assistant"]);
    let turn_ends = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::TurnEnd { .. }))
        .count();
    assert_eq!(turn_ends, 2, "context-only continuation still ends a turn");
}

/// V16-03 FR-D R1: `{action: "end"}` ends the run without polling steering
/// or follow-up queues (agent-loop.ts:259-263).
#[tokio::test]
async fn finish_turn_end_exits_before_polling_queues() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, state) = mock_stream_fn(vec![text_assistant("one")]);
    let mut config = test_config();
    config.finish_turn = Some(Arc::new(|_turn: rpi_agent::AgentTurnContext| {
        Box::pin(async move { Some(rpi_agent::AgentTurnDecision::End) })
    }));
    let steering_polls = Arc::new(AtomicUsize::new(0));
    let steering_polls_for_hook = steering_polls.clone();
    config.get_steering_messages = Some(Arc::new(move || {
        let polls = steering_polls_for_hook.clone();
        Box::pin(async move {
            polls.fetch_add(1, Ordering::SeqCst);
            vec![user_message("must not be consumed")]
        })
    }));

    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (_events, _messages) = collect(stream).await;

    assert_eq!(
        steering_polls.load(Ordering::SeqCst),
        1,
        "only the loop-entry poll runs; end does not poll again"
    );
    assert_eq!(state.lock().expect("state").calls.len(), 1);
}

/// V16-03 FR-D R1: error/aborted responses still invoke `finishTurn` but
/// ignore its decision (agent-loop.ts:245-252 @ b4afdddf).
#[tokio::test]
async fn finish_turn_runs_on_error_but_decision_is_ignored() {
    let context = AgentContext {
        messages: Vec::new(),
        tools: None,
    };
    let (stream_fn, state) = mock_stream_fn(vec![assistant_message(vec![], StopReason::Error)]);
    let mut config = test_config();
    let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hook_calls_for_hook = hook_calls.clone();
    config.finish_turn = Some(Arc::new(move |_turn: rpi_agent::AgentTurnContext| {
        let calls = hook_calls_for_hook.clone();
        Box::pin(async move {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Ignored for terminal responses: the run must still exit.
            Some(rpi_agent::AgentTurnDecision::Continue)
        })
    }));

    let stream = agent_loop(
        vec![user_message("Hello")],
        context,
        config,
        None,
        stream_fn,
    );
    let (events, _messages) = collect(stream).await;

    assert_eq!(
        hook_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "finishTurn observes the failed turn"
    );
    assert_eq!(
        state.lock().expect("state").calls.len(),
        1,
        "no retry request"
    );
    assert_eq!(
        event_types(&events),
        [
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end",
        ]
    );
}
