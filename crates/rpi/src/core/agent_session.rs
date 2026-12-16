//! `AgentSession` — core abstraction for agent lifecycle and session
//! management, shared by all run modes (print / json / rpc / interactive).
//!
//! Port of `packages/coding-agent/src/core/agent-session.ts` @ pi 0.82.1
//! (2efa728), updated to 4181f66 (v0.84.1+) for v0.11 T23 (prompt-during-
//! compaction rejection 8eda4f5b2, length-stop recovery 32850ef7c,
//! disconnect/reconnect removal e56893f4c, bash hint softening 4e64de695).
//!
//! Structural notes (behavior preserved):
//! - Upstream mutates plain class fields from the single-threaded event loop.
//!   Here the session is shared between the prompt task (agent-event
//!   listener persistence, auto-compaction) and mode command tasks
//!   (steer/abort/get_state/bash), so mutable state lives behind mutexes.
//!   Method semantics and event ordering are unchanged.
//! - Extension calls go through the [`ExtensionRunner`] seam
//!   (`core/extensions.rs`); the no-op default reproduces "zero extensions
//!   loaded" until the T15 host lands.
//! - The model is `Option`-like via the rpi-agent `"unknown"` placeholder
//!   (T05 structural decision): [`model_or_none`] maps it to `None`.
//! - `exportToHtml` is synchronous (pure CPU + file IO) and never emits
//!   `renderedTools` — rpi has no JS tool renderers (export_html.rs header).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use base64::Engine;
use futures::future::BoxFuture;
use rpi_agent::compaction::branch_summarization::{
    CollectEntriesResult, GenerateBranchSummaryOptions, collect_entries_for_branch_summary,
    generate_branch_summary,
};
use rpi_agent::compaction::{CompactionResult, SummarizationArgs, estimate_context_tokens};
use rpi_agent::messages::{AgentMessage, BashExecutionMessage, CustomMessage, CustomRole};
use rpi_agent::nested_tool_calls::{
    NestedCallRunner, NestedToolCallHost, NestedToolCallOptions, NestedToolExecutionEvent,
};
use rpi_agent::session::SessionEntry;
use rpi_agent::types::{AgentEvent, AgentTool, QueueMode, ThinkingLevel};
use rpi_agent::{Agent, AgentError};
use rpi_agent::{
    AgentContext, AgentLoopTurnUpdate, AgentRequestUpdate, AgentTurnContext, AgentTurnDecision,
    PrepareNextTurnContext, PrepareRequestContext,
};
use rpi_ai::models::{clamp_thinking_level, get_supported_thinking_levels, models_are_equal};
use rpi_ai::models_json::OrderedMap;
use rpi_ai::types::{
    AssistantMessage, ImageContent, Model, StopReason, StreamEvent, TextContent, Usage,
    UserContent, UserContentBlock, UserMessage, UserRole,
};
use rpi_ai::utils::overflow::is_context_overflow;
use rpi_ai::utils::retry::{RetryPolicy, is_retryable_assistant_error};
use rpi_ai::utils::text::content_text_user;
use rpi_ext_host::types as ext;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::core::auth_guidance::{
    format_no_api_key_found_message, format_no_model_selected_message,
};
use crate::core::compaction_runner::{
    CompactionEvent, CompactionRunner, PendingSessionCompact, PendingSessionCompactFailed,
};
use crate::core::extensions::{
    BeforeAgentStartTrigger, ExtensionErrorInfo, ExtensionMode, ExtensionRunner,
    ExtensionRunnerRef, InputEventResult, InputSource, SessionStartEvent, SessionStartReason,
    StreamingBehavior, read_runner,
};
use crate::core::model_resolver::ScopedModel;
use crate::core::model_runtime::ModelRuntime;
use crate::core::permission_mode::PermissionMode;
use crate::core::prompt_templates::expand_prompt_template;
use crate::core::resource_loader::DefaultResourceLoader;
use crate::core::session_manager::{NewSessionOptions, SessionManager, StoredEntry};
use crate::core::settings_manager::{RetryConfig, SettingsManager};
use crate::core::skills::strip_frontmatter;
use crate::core::system_prompt::{BuildSystemPromptOptions, build_system_prompt};
use crate::core::usage_totals::{UsageTotals, add_stored_entry_usage, create_usage_totals};
use crate::error::RpiError;
use crate::tools::bash_executor::{BashExecutorOptions, BashResult, execute_bash};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The rpi-agent placeholder model represents upstream `undefined`
/// (agent.ts `DEFAULT_MODEL`; auth-guidance.ts uses the same `"unknown"`
/// sentinel for display).
pub fn model_or_none(model: &Model) -> Option<Model> {
    if model.provider == "unknown" && model.id == "unknown" {
        None
    } else {
        Some(model.clone())
    }
}

/// `&Model` → the per-model settings key ref for
/// [`SettingsManager::get_compaction_settings`] (settings-manager.ts:858 @
/// 46bde88a1, #8133).
fn compaction_model_ref(model: &Model) -> crate::core::settings_manager::CompactionModelRef<'_> {
    crate::core::settings_manager::CompactionModelRef {
        provider: &model.provider,
        id: &model.id,
    }
}

// ============================================================================
// AgentSessionEvent (agent-session.ts:139-181)
// ============================================================================

/// `agent_end` with the session-computed `willRetry` flag
/// (agent-session.ts:142-145).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename = "agent_end", rename_all = "camelCase")]
pub struct AgentEndEvent {
    pub messages: Vec<AgentMessage>,
    pub will_retry: bool,
}

/// Session-only events (everything in the `AgentSessionEvent` union that is
/// not an `AgentEvent`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionEvent {
    /// `{type: "agent_settled", aborted}` (agent-session.ts:203 @
    /// b4afdddf, #10607): `aborted` distinguishes a cancelled run from a
    /// finished one.
    AgentSettled {
        aborted: bool,
    },
    QueueUpdate {
        steering: Vec<String>,
        follow_up: Vec<String>,
    },
    EntryAppended {
        entry: Box<SessionEntry>,
    },
    SessionInfoChanged {
        name: Option<String>,
    },
    ThinkingLevelChanged {
        level: ThinkingLevel,
    },
    AutoRetryStart {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    AutoRetryEnd {
        success: bool,
        attempt: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_error: Option<String>,
    },
    BashExecutionUpdate {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        delta: String,
    },
    ExtensionError {
        extension_path: String,
        event: String,
        error: String,
    },
}

/// `AgentSessionEvent` (agent-session.ts:139-181) — serialization is the
/// JSON-mode/RPC wire shape.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum AgentSessionEvent {
    /// `agent_end` with `willRetry` (replaces the plain agent variant).
    AgentEnd(Box<AgentEndEvent>),
    /// All other `AgentEvent` variants, serialized exactly as upstream.
    Agent(Box<AgentEvent>),
    /// The compaction slice (`CompactionEvent` serde is already exact).
    Compaction(Box<CompactionEvent>),
    Session(SessionEvent),
}

/// Listener function for agent session events (sync, like upstream `_emit`).
pub type AgentSessionEventListener = Arc<dyn Fn(AgentSessionEvent) + Send + Sync>;

// ============================================================================
// Types
// ============================================================================

/// `AgentSessionConfig` (agent-session.ts:196-226), T10 subset.
pub struct AgentSessionConfig {
    pub agent: Arc<Agent>,
    pub session_manager: Arc<Mutex<SessionManager>>,
    pub cwd: String,
    /// Models to cycle through with Ctrl+P (from `--models`).
    pub scoped_models: Vec<ScopedModel>,
    pub resource_loader: Arc<Mutex<DefaultResourceLoader>>,
    /// SDK custom tools registered outside extensions.
    pub custom_tools: Vec<Arc<dyn AgentTool>>,
    pub model_runtime: Arc<ModelRuntime>,
    /// Initial active built-in tool names. Default: [read, bash, edit, write].
    pub initial_active_tool_names: Option<Vec<String>>,
    /// Whether the initial tools come from the `defaultTools` setting. When
    /// true, reload activates tools newly added to the setting; tools
    /// removed from it stay active (agent-session.ts:264-268, V16-13
    /// FR-C R3).
    pub uses_default_tools: bool,
    /// `defaultToolModifiers` (agent-session.ts:266-278 @ 04b97ef00): the
    /// `+name`/`-name` entries of a `--tools` list, re-applied to the
    /// `defaultTools` setting on reload.
    pub default_tool_modifiers: Vec<String>,
    /// Optional allowlist of tool names or patterns (`*` matches any
    /// characters). A non-empty list without `mcp__` entries also keeps MCP
    /// tools registered for codemode and tool_search; only `tool_search` can
    /// declare them (agent-session.ts:266-278 @ 04b97ef00).
    pub allowed_tool_names: Option<Vec<String>>,
    /// Optional denylist of tool names or patterns.
    pub excluded_tool_names: Option<Vec<String>>,
    /// Runner slot shared with the Agent's stream hooks.
    pub extension_runner_ref: ExtensionRunnerRef,
    pub session_start_event: SessionStartEvent,
    /// Keeps the prompt cache entry of the last session request warm
    /// (#9668; agent-session.ts:223 `cacheWarmer`).
    pub cache_warmer: Option<Arc<crate::core::cache_warming::CacheWarmer>>,
    /// Shared HTTP idle-timeout slot (`configureHttpDispatcher`,
    /// http-dispatcher.ts:81) read by the session's stream function. `None`
    /// seeds the slot with rpi's settings default
    /// ([`crate::core::settings_manager::DEFAULT_HTTP_IDLE_TIMEOUT_MS`],
    /// disabled per rpi#54 / D-103) so direct `AgentSession::new`
    /// constructions keep the process default.
    pub http_dispatcher: Option<Arc<crate::core::http_dispatcher::HttpDispatcher>>,
}

/// `ExtensionBindings` (agent-session.ts:228-235), T10 subset.
#[derive(Default)]
pub struct ExtensionBindings {
    pub mode: Option<ExtensionMode>,
    pub on_error: Option<crate::core::extensions::ExtensionErrorListener>,
    /// `shutdownHandler` (agent-session.ts:2235-2238 area): mode-specific
    /// graceful shutdown behind extension `ctx.shutdown()`
    /// (docs/extensions.md:1018-1034). `None` = no-op (print modes).
    pub shutdown: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

/// `PromptOptions` (agent-session.ts:238-249).
#[derive(Default)]
pub struct PromptOptions {
    /// Whether to expand file-based prompt templates (default: true).
    pub expand_prompt_templates: Option<bool>,
    pub images: Option<Vec<ImageContent>>,
    /// Required when streaming: queue as "steer" (interrupt) or "followUp".
    pub streaming_behavior: Option<StreamingBehavior>,
    /// Source of input for extension input event handlers.
    pub source: Option<InputSource>,
    /// RPC preflight observer: called once with the prompt's disposition
    /// (`preflightResult`, agent-session.ts:306-308 @ e473b5cd8): `handled`
    /// (extension command or input handler consumed it), `queued` (streamed
    /// steer/follow-up), or `started` (a run was launched). Errors never
    /// call it (the RPC layer emits the error response instead).
    pub preflight_result: Option<Box<dyn FnOnce(PromptDisposition) + Send>>,
}

/// `QueuedInputDisposition` (agent-session.ts:294): `handled` (an input
/// handler consumed the message) or `queued`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedInputDisposition {
    Handled,
    Queued,
}

/// `PromptDisposition` (agent-session.ts:295): `started`, plus the queued
/// input dispositions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptDisposition {
    Handled,
    Queued,
    Started,
}

/// Outcome of the `prompt` preflight: whether a run starts, and what the
/// preflight observer reports before it does.
pub(crate) enum PromptOutcome {
    Handled,
    Queued,
    Started(Vec<AgentMessage>),
}

/// `ModelCycleResult` (agent-session.ts:252-257).
#[derive(Debug, Clone)]
pub struct ModelCycleResult {
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub is_scoped: bool,
}

/// `ModelMutationOptions` (agent-session.ts:254-258 @ 2ff8ba622): options
/// for model/thinking mutations. `persist` writes the new value to global
/// defaults (the Ctrl+S `save_default` path); the default is session-only
/// — in-session selections never rewrite settings (2ff8ba622, #8356).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelMutationOptions {
    pub persist: bool,
}

/// `SessionStats` (agent-session.ts:260-277).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    /// Upstream `sessionFile: this.sessionFile` — `undefined` is dropped by
    /// `JSON.stringify`, so the key is omitted for in-memory sessions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    pub session_id: String,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_calls: u64,
    pub tool_results: u64,
    pub total_messages: u64,
    pub tokens: SessionTokenStats,
    pub cost: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionTokenStats {
    pub input: u64,
    pub output: u64,
    #[serde(rename = "cacheRead")]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite")]
    pub cache_write: u64,
    pub total: u64,
}

/// `ContextUsage` (extensions/types.ts).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    /// `null` when unknown (no post-compaction assistant usage yet).
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
}

/// `navigateTree` result (agent-session.ts:2897).
#[derive(Debug, Default)]
pub struct NavigateTreeResult {
    pub editor_text: Option<String>,
    pub cancelled: bool,
    pub aborted: bool,
    pub summary_entry_id: Option<String>,
}

/// `navigateTree` options (agent-session.ts:2896).
#[derive(Debug, Default)]
pub struct NavigateTreeOptions {
    pub summarize: bool,
    pub custom_instructions: Option<String>,
    pub replace_instructions: bool,
    pub label: Option<String>,
}

/// Where the leaf moves when the tree is navigated to an entry
/// (`TreeNavigationTarget`, agent-session.ts:392-398 @ 23b38e60).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeNavigationTarget {
    /// New leaf, or `None` for the root.
    pub new_leaf_id: Option<String>,
    /// Text of a selected user or custom message, put back in the editor.
    pub editor_text: Option<String>,
}

/// `resolveTreeNavigationTarget` (agent-session.ts:402-412 @ 23b38e60): a
/// user or custom message moves the leaf to its parent and returns its text
/// for the editor; any other entry becomes the leaf.
pub fn resolve_tree_navigation_target(entry: &SessionEntry) -> TreeNavigationTarget {
    match entry {
        SessionEntry::Message(message_entry)
            if matches!(message_entry.message, AgentMessage::User(_)) =>
        {
            let text = match &message_entry.message {
                AgentMessage::User(user) => content_text_user(&user.content, ""),
                _ => String::new(),
            };
            TreeNavigationTarget {
                new_leaf_id: message_entry.parent_id.clone(),
                editor_text: Some(text),
            }
        }
        SessionEntry::CustomMessage(custom) => TreeNavigationTarget {
            new_leaf_id: custom.parent_id.clone(),
            editor_text: Some(content_text_user(&custom.content, "")),
        },
        _ => TreeNavigationTarget {
            new_leaf_id: Some(entry.id().to_owned()),
            editor_text: None,
        },
    }
}

/// Parsed skill block from a user message (agent-session.ts:116-121).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkillBlock {
    pub name: String,
    pub location: String,
    pub content: String,
    pub user_message: Option<String>,
}

/// `parseSkillBlock` (agent-session.ts:127-136).
pub fn parse_skill_block(text: &str) -> Option<ParsedSkillBlock> {
    // ^<skill name="([^"]+)" location="([^"]+)">\n([\s\S]*?)\n</skill>(?:\n\n([\s\S]+))?$
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(" location=\"")?;
    let (location, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(">\n")?;
    let (content, rest) = rest.split_once("\n</skill>")?;
    let user_message = match rest {
        "" => None,
        _ => {
            let message = rest.strip_prefix("\n\n")?;
            let trimmed = message.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
    };
    Some(ParsedSkillBlock {
        name: name.to_owned(),
        location: location.to_owned(),
        content: content.to_owned(),
        user_message,
    })
}

/// All built-in tool names (rpi ships 7; upstream also has `powershell`,
/// #8512 — not adopted in rpi, V14-13 FR-G). Consumed by
/// `build_builtin_tools` and the `defaultTools` setting filter in
/// `sdk::create_agent_session`.
pub(crate) const ALL_BUILTIN_TOOL_NAMES: [&str; 7] =
    ["read", "bash", "edit", "write", "grep", "find", "ls"];

/// Standard thinking levels (agent-session.ts:297).
const THINKING_LEVELS: [ThinkingLevel; 5] = [
    ThinkingLevel::Off,
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
];

/// Built-in tool prompt snippets/guidelines (upstream ToolDefinition fields:
/// tools/read.ts:213-214, bash.ts:328-331, edit.ts:297-304, write.ts:191-192,
/// grep.ts:132, find.ts:118, ls.ts:104). The bash guideline follows the
/// `RPI_` env rename (ADR-0001).
fn builtin_tool_snippet(name: &str) -> Option<&'static str> {
    Some(match name {
        "read" => crate::tools::READ_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "bash" => crate::tools::BASH_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "edit" => crate::tools::EDIT_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "write" => crate::tools::WRITE_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "grep" => crate::tools::GREP_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "find" => crate::tools::FIND_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        "ls" => crate::tools::LS_TOOL_SYSTEM_PROMPT_CONTRIBUTION.snippet,
        _ => return None,
    })
}

fn builtin_tool_guidelines(name: &str) -> &'static [&'static str] {
    match name {
        "read" => crate::tools::READ_TOOL_SYSTEM_PROMPT_CONTRIBUTION.guidelines,
        "bash" => crate::tools::BASH_TOOL_SYSTEM_PROMPT_CONTRIBUTION.guidelines,
        "edit" => crate::tools::EDIT_TOOL_SYSTEM_PROMPT_CONTRIBUTION.guidelines,
        "write" => crate::tools::WRITE_TOOL_SYSTEM_PROMPT_CONTRIBUTION.guidelines,
        _ => &[],
    }
}

// ============================================================================
// AgentSession
// ============================================================================

/// `_deferredSettledActions` entries (agent-session.ts:418 @ b4afdddf):
/// work requested from `agent_settled` handlers, run after every settled
/// handler finished.
type DeferredSettledAction = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

struct AgentSessionInner {
    agent: Arc<Agent>,
    session_manager: Arc<Mutex<SessionManager>>,
    resource_loader: Arc<Mutex<DefaultResourceLoader>>,
    model_runtime: Arc<ModelRuntime>,
    extension_runner_ref: ExtensionRunnerRef,
    cwd: String,
    session_start_event: SessionStartEvent,
    /// `_cacheWarmer` (#9668, c596d09d9; agent-session.ts:380).
    cache_warmer: Option<Arc<crate::core::cache_warming::CacheWarmer>>,

    compaction: tokio::sync::Mutex<CompactionRunner>,
    /// Shared manual-compaction abort handle: works while the runner mutex is
    /// held by an in-flight compaction (`_compactionAbortController`
    /// upstream, agent-session.ts:327). The prompt rejection reads only this
    /// cell (agent-session.ts:1133).
    compaction_abort: crate::core::compaction_runner::AbortTokenCell,
    /// Shared auto-compaction abort handle (`_autoCompactionAbortController`
    /// upstream, agent-session.ts:328): cancelled by `abort_compaction` but
    /// never consulted by the prompt rejection.
    auto_compaction_abort: crate::core::compaction_runner::AbortTokenCell,
    /// `_branchSummaryAbortController` (agent-session.ts:339): set while a
    /// branch summary generation runs (`navigate_tree` summarize path);
    /// `abort_branch_summary` cancels it, `is_compacting` consults it
    /// (#8920 / FR-F R2).
    branch_summary_abort: crate::core::compaction_runner::AbortTokenCell,
    navigation_generation: AtomicU64,

    listeners: Mutex<Vec<(u64, AgentSessionEventListener)>>,
    next_listener_id: AtomicU64,
    unsubscribe_agent: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    is_agent_run_active: AtomicBool,
    /// `_agentRunAbortRequested` (agent-session.ts @ de2de549b, #9340/#9777):
    /// set when `abort()` lands while a run is active; gates retry/compaction
    /// continuation decisions in `handle_post_agent_run` and stale-retry
    /// cleanup (`finish_cancelled_retry`).
    agent_run_abort_requested: AtomicBool,
    idle_notify: Notify,

    steering_messages: Mutex<Vec<String>>,
    follow_up_messages: Mutex<Vec<String>>,
    queued_message_generations: Mutex<HashSet<i64>>,
    last_queued_timestamp: AtomicI64,
    image_resize_queue: tokio::sync::Mutex<()>,
    pending_next_turn_messages: Mutex<Vec<AgentMessage>>,
    /// `_pendingCustomMessages` (agent-session.ts:331): custom messages sent
    /// with `triggerTurn: false` while streaming, appended once the current
    /// turn's tool results are in state and session (240eb29c4, #8537).
    pending_custom_messages: Mutex<Vec<AgentMessage>>,
    last_assistant_message: Mutex<Option<AssistantMessage>>,
    /// `_failedResponse` (agent-session.ts:401 @ b4afdddf): the failed
    /// response handed to the next request preparation as the route
    /// `failed` payload (`retry` reason). Set by the auto-retry and overflow
    /// recovery paths; consumed/cleared by `prepareRequest` and the agent
    /// run boundaries.
    failed_response: Mutex<Option<AssistantMessage>>,

    /// `_turnIndex` (agent-session.ts:344): reset to 0 on `agent_start`,
    /// incremented after each `turn_end` extension emit. Carried by the
    /// `turn_start` / `turn_end` extension event payloads (HR-B,
    /// rpi-statusline 03-realtime-token-count §1.3).
    turn_index: AtomicU32,

    /// `_boundaryDispatchedMessages` (agent-session.ts:413 @ b4afdddf):
    /// assistant messages whose `turn_end` boundary already ran inside
    /// `finishTurn`; the event-time fallback skips them.
    boundary_dispatched_messages: Mutex<Vec<AssistantMessage>>,
    /// `_lastActivityOutcome` (agent-session.ts:418): the outcome carried by
    /// `turn_end` / `agent_before_settle` boundary payloads.
    last_activity_outcome: Mutex<ext::AgentActivityOutcome>,
    /// `_isBeforeSettle` / `_abortDuringBeforeSettle` (agent-session.ts:415-416).
    is_before_settle: AtomicBool,
    abort_during_before_settle: AtomicBool,
    /// `_isEmittingAgentSettled` / `_deferredSettledActions`
    /// (agent-session.ts:417-418): runs requested from `agent_settled`
    /// handlers wait until every settled handler finished.
    is_emitting_agent_settled: AtomicBool,
    deferred_settled_actions: Mutex<Vec<DeferredSettledAction>>,

    retry_attempt: Mutex<u32>,
    retry_abort: Mutex<Option<CancellationToken>>,

    bash_tokens: Mutex<Vec<(u64, CancellationToken)>>,
    pending_bash_messages: Mutex<Vec<BashExecutionMessage>>,

    scoped_models: Mutex<Vec<ScopedModel>>,
    /// Prompt options after before_agent_start mutations for the active
    /// run (#9548, agent-session.ts:390); `None` outside a run.
    run_system_prompt_options: Mutex<Option<BuildSystemPromptOptions>>,
    base_system_prompt_options: Mutex<BuildSystemPromptOptions>,
    tool_registry: Mutex<OrderedMap<Arc<dyn AgentTool>>>,
    /// Active names recorded by the transcript but not registered yet
    /// (for example MCP tools of servers still connecting). Activated when
    /// they register (agent-session.ts `_pendingToolNames`).
    pending_tool_names: Mutex<HashSet<String>>,
    /// `trackedDetachedChildPids` (shell.ts:230 @ fb0fe823, #11889): the
    /// shells this session's bash tool / `!` commands spawned and have not
    /// seen exit; [`Self::kill_tracked_shell_children`] runs on the mode's
    /// exit path so no command outlives the session.
    shell_tracker: crate::tools::bash::ShellTracker,
    /// Names the branch explicitly removed: a late registration must not
    /// re-activate them on `defaultActive` (bd3c9b823).
    suppressed_tool_names: Mutex<HashSet<String>>,
    /// `_restoredToolNames` (agent-session.ts:482 @ fb0fe823, #11996): the
    /// restored or reloaded loadout that `pending_tool_names` belongs to —
    /// a later loadout that deactivates one of THESE drops the pending
    /// tools; one that only deactivates tools outside it (an extension's
    /// own loader tool hidden at `session_start`) keeps them.
    restored_tool_names: Mutex<HashSet<String>>,
    /// `ToolDefinitionEntry` registry (agent-session.ts:2460 `_toolDefinitions`).
    tool_definitions: Mutex<OrderedMap<ToolDefinitionEntry>>,
    /// `_hiddenDeclarations` (agent-session.ts:452-453 @ b4afdddf): declared
    /// tools whose declarations requests leave out, from `prepareLoadout`
    /// hooks. They stay active and callable, and the transcript still
    /// declares them, so the active set survives `/tree` and resume.
    hidden_declarations: Mutex<HashSet<String>>,
    /// V16-14 (TE43 dependency): session-scoped tool exposure overrides,
    /// re-applied after every registry rebuild so `setToolExposures`
    /// survives register/unregister/reload. Cleared with the session.
    tool_exposure_overrides: Mutex<HashMap<String, ext::ToolExposure>>,
    /// `_nestedToolCalls` (agent-session.ts:450-451 @ b4afdddf): created on
    /// the first `ctx.executeTool()` call (V16-06 FR-E).
    nested_tool_calls: Mutex<Option<Arc<NestedCallRunner>>>,
    /// `_customTools` (agent-session.ts:345) — SDK-provided tools.
    custom_tools: Vec<Arc<dyn AgentTool>>,
    session_env_cell: Arc<std::sync::RwLock<crate::tools::SessionEnv>>,
    /// `_usesDefaultTools` (agent-session.ts:432, V16-13 FR-C R3).
    uses_default_tools: bool,
    /// `_defaultToolModifiers` (agent-session.ts:433 @ 04b97ef00).
    default_tool_modifiers: Vec<String>,
    /// `_allowedTools` (agent-session.ts:436-441 @ 04b97ef00): matches the
    /// `--tools` entries — tool names or patterns.
    allowed_tool_names: Option<crate::core::tool_names::ToolNameMatcher>,
    /// `_allowlistFiltersMcp` (agent-session.ts:441-445 @ 04b97ef00):
    /// whether the allowlist filters MCP tools — it is empty (`--no-tools`)
    /// or names an MCP tool (`mcp__*`). Otherwise it keeps MCP tools
    /// registered for codemode and tool search.
    allowlist_filters_mcp: bool,
    /// `_excludedTools` (agent-session.ts:447 @ 04b97ef00).
    excluded_tool_names: Option<crate::core::tool_names::ToolNameMatcher>,
    extension_mode: Mutex<ExtensionMode>,
    /// V16-05 FR-B: session-scoped permission mode (`Default`/`Plan`) —
    /// the single authority behind the `app.mode.cycle` keybinding, the
    /// `getMode`/`setMode` host calls, and the built-in footer badge.
    /// Session-scoped: `/new` / `/resume` / `/fork` / `/clone` / `/import`
    /// create a fresh session that starts `Default`.
    permission_mode: Mutex<PermissionMode>,
    /// V16-05 FR-A: session-scoped usage-provider registry, created lazily
    /// on first use. `/reload` (same session) keeps registrations and the
    /// cache; a new session starts fresh.
    usage_registry: OnceLock<Arc<crate::core::usage_providers::UsageProviderRegistry>>,
    /// `_extensionErrorListener` / `_extensionErrorUnsubscriber`
    /// (agent-session.ts:2307-2314).
    extension_error_listener: Mutex<Option<crate::core::extensions::ExtensionErrorListener>>,
    /// Mode-provided shutdown handler (`ExtensionBindings::shutdown`, T15 W5).
    extension_shutdown_handler: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>>,
    extension_error_unsubscriber: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Shared HTTP idle-timeout slot (`configureHttpDispatcher`,
    /// http-dispatcher.ts:81): the session's stream function reads it per
    /// request, the settings chain reconfigures it.
    http_dispatcher: Arc<crate::core::http_dispatcher::HttpDispatcher>,
}

/// `routedModel` (agent-session.ts:1422-1427 @ b4afdddf): the physical
/// model (and requested thinking level) of the latest successful response,
/// returned only while the current selection is a virtual model.
#[derive(Debug, Clone)]
pub struct RoutedModel {
    pub model: Model,
    pub thinking_level: Option<ThinkingLevel>,
}

/// `AgentSession` (agent-session.ts:303-3327). Cheap to clone (Arc inner);
/// all clones share the same session state.
pub struct AgentSession {
    inner: Arc<AgentSessionInner>,
}

/// Weak handle to a session. The host actions hold this to break the
/// session → runner-ref → host → actions → session Arc cycle (T15 W3).
#[derive(Clone)]
pub struct WeakAgentSession {
    inner: std::sync::Weak<AgentSessionInner>,
}

impl WeakAgentSession {
    pub fn upgrade(&self) -> Option<AgentSession> {
        self.inner.upgrade().map(|inner| AgentSession { inner })
    }
}

/// `_refreshToolRegistry` options (agent-session.ts:2550-2553).
#[derive(Debug, Clone, Default)]
pub struct RefreshToolRegistryOptions {
    /// Replacement active set; `None` keeps the current one.
    pub active_tool_names: Option<Vec<String>>,
    /// Activate every extension/SDK tool (initial build + reload).
    pub include_all_extension_tools: bool,
}

/// Tool definition metadata entry (`ToolDefinitionEntry`,
/// agent-session.ts:2458-2503) — drives `getAllTools` and the system
/// prompt's snippet/guideline sections. The V16-06 orchestration fields
/// mirror the `ToolDefinition` additions (exposure / namespace /
/// annotations / outputSchema / defaultActive / prepareLoadout).
#[derive(Clone)]
pub struct ToolDefinitionEntry {
    pub description: String,
    pub parameters: serde_json::Value,
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
    pub source_info: crate::core::skills::SourceInfo,
    pub exposure: ext::ToolExposure,
    pub namespace: Option<ext::ToolNamespace>,
    pub annotations: Option<ext::ToolAnnotations>,
    pub output_schema: Option<serde_json::Value>,
    pub default_active: Option<bool>,
    pub prepare_loadout: Option<ext::PrepareLoadoutFn>,
    pub reaches_tools: Option<ext::ReachesToolsFn>,
}

impl std::fmt::Debug for ToolDefinitionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolDefinitionEntry")
            .field("description", &self.description)
            .field("exposure", &self.exposure)
            .field("source_info", &self.source_info)
            .finish_non_exhaustive()
    }
}

/// Session-side [`NestedToolCallHost`] (V16-06 FR-E): resolves callable
/// tools, runs nested calls through the agent pipeline with parent-aware
/// hooks, and emits `tool_execution_*` events to extensions and session
/// listeners.
struct SessionNestedHost {
    session: WeakAgentSession,
}

fn nested_error_result(message: &str) -> rpi_agent::types::AgentToolResult {
    rpi_agent::types::AgentToolResult {
        content: vec![rpi_ai::types::ToolResultContent::Text(
            rpi_ai::types::TextContent {
                text: message.to_owned(),
                text_signature: None,
            },
        )],
        details: serde_json::json!({}),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl NestedToolCallHost for SessionNestedHost {
    fn get_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        self.session
            .upgrade()
            .map(|session| session.callable_tools())
            .unwrap_or_default()
    }

    fn is_sequential(&self) -> bool {
        self.session.upgrade().is_some_and(|session| {
            session.inner.agent.tool_execution == rpi_agent::types::ToolExecutionMode::Sequential
        })
    }

    async fn run_tool_call(
        &self,
        tool_call: rpi_agent::types::AgentToolCall,
        parent_tool_call_id: String,
        signal: Option<CancellationToken>,
        on_update: rpi_agent::types::AgentToolUpdateCallback,
    ) -> Result<rpi_agent::agent_loop::AgentToolCallOutcome, AgentError> {
        let Some(session) = self.session.upgrade() else {
            return Ok(rpi_agent::agent_loop::AgentToolCallOutcome {
                tool_call,
                result: nested_error_result("No session issued this call"),
                is_error: true,
                duration_ms: None,
            });
        };
        let Some(assistant_message) = session.find_last_assistant_message() else {
            return Ok(rpi_agent::agent_loop::AgentToolCallOutcome {
                tool_call,
                result: nested_error_result("No assistant message issued this call"),
                is_error: true,
                duration_ms: None,
            });
        };
        let state = session.inner.agent.state();
        let context = rpi_agent::agent_loop::AgentContext {
            messages: state.messages.clone(),
            tools: Some(state.tools.clone()),
        };
        let runner_ref = session.inner.extension_runner_ref.clone();
        let before_tool_call = crate::core::extensions::extension_before_tool_call_hook_with_parent(
            runner_ref.clone(),
            Some(parent_tool_call_id.clone()),
        );
        let after_tool_call = crate::core::extensions::extension_after_tool_call_hook_with_parent(
            runner_ref,
            Some(parent_tool_call_id),
        );
        Ok(rpi_agent::agent_loop::run_tool_call(
            tool_call,
            rpi_agent::agent_loop::RunToolCallOptions {
                tools: session.callable_tools(),
                assistant_message,
                context,
                before_tool_call: Some(before_tool_call),
                after_tool_call: Some(after_tool_call),
                signal,
                on_update: Some(on_update),
            },
        )
        .await)
    }

    async fn emit(&self, event: NestedToolExecutionEvent) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        // `await this._extensionRunner.emit(event); this._emit(event)`
        // (agent-session.ts:729-732 @ b4afdddf).
        let (event_name, payload, agent_event) = match event {
            NestedToolExecutionEvent::Start {
                tool_call_id,
                tool_name,
                args,
                parent_tool_call_id,
            } => (
                "tool_execution_start",
                serde_json::json!({
                    "type": "tool_execution_start",
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "args": args,
                    "parentToolCallId": parent_tool_call_id,
                }),
                AgentEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                    parent_tool_call_id: Some(parent_tool_call_id),
                },
            ),
            NestedToolExecutionEvent::Update {
                tool_call_id,
                tool_name,
                args,
                partial_result,
                parent_tool_call_id,
            } => {
                let partial = serde_json::to_value(&partial_result).unwrap_or(Value::Null);
                (
                    "tool_execution_update",
                    serde_json::json!({
                        "type": "tool_execution_update",
                        "toolCallId": tool_call_id,
                        "toolName": tool_name,
                        "args": args,
                        "partialResult": partial,
                        "parentToolCallId": parent_tool_call_id,
                    }),
                    AgentEvent::ToolExecutionUpdate {
                        tool_call_id,
                        tool_name,
                        args,
                        partial_result: partial,
                        parent_tool_call_id: Some(parent_tool_call_id),
                    },
                )
            }
            NestedToolExecutionEvent::End {
                tool_call_id,
                tool_name,
                result,
                is_error,
                duration_ms,
                parent_tool_call_id,
            } => {
                let result = serde_json::to_value(&result).unwrap_or(Value::Null);
                let mut payload = serde_json::json!({
                    "type": "tool_execution_end",
                    "toolCallId": tool_call_id,
                    "toolName": tool_name,
                    "result": result,
                    "isError": is_error,
                    "parentToolCallId": parent_tool_call_id,
                });
                // `...(outcome.durationMs === undefined ? {} : {durationMs})`
                // (nested-tool-calls.ts:246): absent, never null.
                if let Some(duration_ms) = duration_ms {
                    payload["durationMs"] = serde_json::json!(duration_ms);
                }
                (
                    "tool_execution_end",
                    payload,
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        is_error,
                        duration_ms,
                        parent_tool_call_id: Some(parent_tool_call_id),
                    },
                )
            }
        };
        session.runner().emit_event(event_name, payload).await;
        session.emit(AgentSessionEvent::Agent(Box::new(agent_event)));
    }
}

/// A declared tool whose model-facing description a `prepareLoadout` hook
/// replaced (`{...tool, description}` upstream, agent-session.ts:1566-1569).
/// Everything else delegates to the wrapped tool, including execution.
struct DescriptionOverrideTool {
    inner: Arc<dyn AgentTool>,
    description: String,
}

#[async_trait::async_trait]
impl AgentTool for DescriptionOverrideTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn label(&self) -> &str {
        self.inner.label()
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &Value {
        self.inner.parameters()
    }

    fn constrained_sampling(&self) -> Option<rpi_ai::types::ConstrainedSampling> {
        self.inner.constrained_sampling()
    }

    fn execution_mode(&self) -> Option<rpi_agent::types::ToolExecutionMode> {
        self.inner.execution_mode()
    }

    fn replay(&self) -> Option<rpi_agent::types::ReplayPolicy> {
        self.inner.replay()
    }

    fn prepare_arguments(&self, args: Value) -> Value {
        self.inner.prepare_arguments(args)
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        on_update: Option<rpi_agent::types::AgentToolUpdateCallback>,
    ) -> Result<rpi_agent::types::AgentToolResult, AgentError> {
        self.inner
            .execute(tool_call_id, params, signal, on_update)
            .await
    }
}

/// Releases a claimed run-start if the setup future is cancelled before it
/// hands the run to the agent loop (for example a shutdown select dropping
/// `begin_prompt` between the claim and `Started`).
struct RunStartClaim<'a> {
    session: &'a AgentSession,
    armed: bool,
}

impl Drop for RunStartClaim<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.session.reset_run_start();
        }
    }
}

/// Atomic run-start claim (the busy transition): exactly one concurrent
/// caller can turn an idle session into a starting run.
fn try_claim_run(active: &AtomicBool) -> bool {
    active
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

impl AgentSession {
    /// `constructor` (agent-session.ts:375-401).
    #[allow(clippy::too_many_arguments)]
    pub fn new(config: AgentSessionConfig) -> Self {
        let model = model_or_none(&config.agent.state().model);
        let (compaction_settings, retry, thinking_level, stream_fn) = {
            let loader = lock(&config.resource_loader);
            let settings = loader.settings_manager();
            let retry_config = settings.get_retry_settings();
            // `getCompactionSettings(model)` (agent-session.ts:540 @
            // 46bde88a1): the constructor resolves per-model token budgets
            // (#8133); the other upstream read points map to
            // `sync_compaction_model` (see there).
            (
                settings.get_compaction_settings(model.as_ref().map(compaction_model_ref)),
                retry_config_to_policy(retry_config),
                config.agent.state().thinking_level,
                config.agent.stream_function.clone(),
            )
        };
        let mut compaction = CompactionRunner::new(
            config.agent.clone(),
            config.session_manager.clone(),
            model,
            rpi_agent::compaction::CompactionSettings {
                enabled: compaction_settings.enabled,
                reserve_tokens: compaction_settings.reserve_tokens,
                keep_recent_tokens: compaction_settings.keep_recent_tokens,
            },
            retry,
            stream_fn,
            thinking_level,
            Arc::new(|_event| {}),
        );
        // T15 W2: `session_before_compact` / `session_compact` ride the
        // shared runner slot (read per emit, swap-safe).
        compaction.set_extension_runner(config.extension_runner_ref.clone());
        let compaction_abort = compaction.abort_token_cell();
        let auto_compaction_abort = compaction.auto_abort_token_cell();

        let inner = Arc::new(AgentSessionInner {
            agent: config.agent,
            session_manager: config.session_manager,
            resource_loader: config.resource_loader,
            model_runtime: config.model_runtime,
            extension_runner_ref: config.extension_runner_ref,
            cwd: config.cwd,
            session_start_event: config.session_start_event,
            cache_warmer: config.cache_warmer.clone(),
            compaction: tokio::sync::Mutex::new(compaction),
            compaction_abort,
            auto_compaction_abort,
            branch_summary_abort: crate::core::compaction_runner::AbortTokenCell::default(),
            navigation_generation: AtomicU64::new(0),
            listeners: Mutex::new(Vec::new()),
            next_listener_id: AtomicU64::new(0),
            unsubscribe_agent: Mutex::new(None),
            is_agent_run_active: AtomicBool::new(false),
            agent_run_abort_requested: AtomicBool::new(false),
            idle_notify: Notify::new(),
            steering_messages: Mutex::new(Vec::new()),
            follow_up_messages: Mutex::new(Vec::new()),
            queued_message_generations: Mutex::new(HashSet::new()),
            last_queued_timestamp: AtomicI64::new(0),
            image_resize_queue: tokio::sync::Mutex::new(()),
            pending_next_turn_messages: Mutex::new(Vec::new()),
            pending_custom_messages: Mutex::new(Vec::new()),
            last_assistant_message: Mutex::new(None),
            failed_response: Mutex::new(None),
            turn_index: AtomicU32::new(0),
            boundary_dispatched_messages: Mutex::new(Vec::new()),
            last_activity_outcome: Mutex::new(ext::AgentActivityOutcome::Completed),
            is_before_settle: AtomicBool::new(false),
            abort_during_before_settle: AtomicBool::new(false),
            is_emitting_agent_settled: AtomicBool::new(false),
            deferred_settled_actions: Mutex::new(Vec::new()),
            retry_attempt: Mutex::new(0),
            retry_abort: Mutex::new(None),
            bash_tokens: Mutex::new(Vec::new()),
            pending_bash_messages: Mutex::new(Vec::new()),
            scoped_models: Mutex::new(config.scoped_models),
            run_system_prompt_options: Mutex::new(None),
            base_system_prompt_options: Mutex::new(BuildSystemPromptOptions {
                custom_prompt: None,
                force_system_prompt: None,
                selected_tools: None,
                hidden_tools: None,
                tool_snippets: None,
                tool_guidelines: None,
                prompt_guidelines: Vec::new(),
                append_system_prompt: None,
                sections: None,
                model: None,
                cwd: PathBuf::new(),
                context_files: Vec::new(),
                skills_xml: None,
                doc_paths: None,
            }),
            tool_registry: Mutex::new(OrderedMap::default()),
            pending_tool_names: Mutex::new(HashSet::new()),
            shell_tracker: crate::tools::bash::ShellTracker::default(),
            suppressed_tool_names: Mutex::new(HashSet::new()),
            restored_tool_names: Mutex::new(HashSet::new()),
            tool_definitions: Mutex::new(OrderedMap::default()),
            hidden_declarations: Mutex::new(HashSet::new()),
            tool_exposure_overrides: Mutex::new(HashMap::new()),
            nested_tool_calls: Mutex::new(None),
            custom_tools: config.custom_tools.clone(),
            session_env_cell: Arc::new(std::sync::RwLock::new(crate::tools::SessionEnv {
                session_id: String::new(),
                session_file: None,
                provider: None,
                model: None,
                reasoning_level: None,
            })),
            uses_default_tools: config.uses_default_tools,
            default_tool_modifiers: config.default_tool_modifiers.clone(),
            allowlist_filters_mcp: config.allowed_tool_names.as_ref().is_some_and(|names| {
                names.is_empty() || names.iter().any(|entry| entry.starts_with("mcp__"))
            }),
            allowed_tool_names: config
                .allowed_tool_names
                .map(|names| crate::core::tool_names::ToolNameMatcher::new(&names)),
            excluded_tool_names: config
                .excluded_tool_names
                .map(|names| crate::core::tool_names::ToolNameMatcher::new(&names)),
            extension_mode: Mutex::new(ExtensionMode::Print),
            permission_mode: Mutex::new(PermissionMode::Default),
            usage_registry: OnceLock::new(),
            extension_error_listener: Mutex::new(None),
            extension_shutdown_handler: Mutex::new(None),
            extension_error_unsubscriber: Mutex::new(None),
            http_dispatcher: config.http_dispatcher.unwrap_or_else(|| {
                Arc::new(crate::core::http_dispatcher::HttpDispatcher::new(
                    crate::core::settings_manager::DEFAULT_HTTP_IDLE_TIMEOUT_MS,
                ))
            }),
        });

        // Subscribe to agent events for internal handling (persistence,
        // auto-compaction, retry logic) (agent-session.ts:393).
        let session = AgentSession { inner };
        // `_cacheWarmer.onWarmed` (agent-session.ts:403): re-emit each
        // persisted cache-warming usage entry as `entry_appended` so the
        // transcript notice renders (#9668).
        if let Some(cache_warmer) = session.inner.cache_warmer.clone() {
            let weak = Arc::downgrade(&session.inner);
            cache_warmer.set_on_warmed(Some(Arc::new(move |entry| {
                if let Some(inner) = weak.upgrade() {
                    AgentSession { inner }.emit(AgentSessionEvent::Session(
                        SessionEvent::EntryAppended {
                            entry: Box::new(SessionEntry::Usage(entry.clone())),
                        },
                    ));
                }
            })));
        }
        let weak = Arc::downgrade(&session.inner);
        let unsubscribe = session
            .inner
            .agent
            .subscribe(Arc::new(move |event, _signal| {
                let weak = weak.clone();
                Box::pin(async move {
                    if let Some(inner) = weak.upgrade() {
                        AgentSession { inner }.handle_agent_event(event).await;
                    }
                })
            }));
        *lock(&session.inner.unsubscribe_agent) = Some(unsubscribe);

        // Re-emit compaction events as session events (agent-session.ts's
        // `_emit` for the compaction slice). The sink is set here because it
        // must reference the shared inner state.
        {
            let weak = Arc::downgrade(&session.inner);
            if let Ok(mut runner) = session.inner.compaction.try_lock() {
                runner.set_emit_sink(Arc::new(move |event| {
                    if let Some(inner) = weak.upgrade() {
                        AgentSession { inner }.emit(AgentSessionEvent::Compaction(Box::new(event)));
                    }
                }));
            }
        }
        // V16-03 FR-A R5: the compaction runner persists restorative context
        // omissions for discarded recovery attempts
        // (`_omitRecoveryAttempt`, agent-session.ts:1208-1222 @ b4afdddf).
        {
            let weak = Arc::downgrade(&session.inner);
            if let Ok(mut runner) = session.inner.compaction.try_lock() {
                runner.set_omit_recovery(Arc::new(move |message: &AssistantMessage| {
                    if let Some(inner) = weak.upgrade() {
                        AgentSession { inner }.omit_recovery_attempt(message);
                    }
                }));
            }
        }
        // V16-12 FR-B R7: an overflow-recovery retry keeps the failed
        // response for the retry request's route payload
        // (`if (retry) this._failedResponse = assistantMessage`,
        // agent-session.ts:2998).
        {
            let weak = Arc::downgrade(&session.inner);
            if let Ok(mut runner) = session.inner.compaction.try_lock() {
                runner.set_mark_failed_response(Arc::new(move |message: &AssistantMessage| {
                    if let Some(inner) = weak.upgrade() {
                        *lock(&inner.failed_response) = Some(message.clone());
                    }
                }));
            }
        }
        // V16-12 FR-B R6: summary requests route first under a virtual
        // selection (`_getSummarizationRequestAuth`, agent-session.ts:549-568).
        {
            let weak = Arc::downgrade(&session.inner);
            if let Ok(mut runner) = session.inner.compaction.try_lock() {
                runner.set_summarization_model_resolver(Arc::new(move || {
                    let weak = weak.clone();
                    Box::pin(async move {
                        let Some(inner) = weak.upgrade() else {
                            return Ok((None, ThinkingLevel::Off));
                        };
                        AgentSession { inner }
                            .summarization_model()
                            .await
                            .map_err(|error| error.to_string())
                    })
                }));
            }
        }

        // `_installAgentNextTurnRefresh()` (agent-session.ts:397, 563-580):
        // wrap the (optional) previous prepare chain with the threshold
        // compaction + state refresh (V14-01 FR-D).
        session.install_agent_next_turn_refresh();
        // `_installAgentRequestProjection()` (agent-session.ts:398,
        // 760-786 @ b4afdddf): a SessionManager projection becomes the
        // provider-context authority before every conversational request.
        session.install_agent_request_projection();
        session.install_queued_message_normalization();
        // `_installAgentBoundaryHooks()` (agent-session.ts:398, 858-868):
        // `turn_end` boundary dispatch runs inside `finishTurn`.
        session.install_agent_boundary_hooks();
        // `_installHiddenDeclarationsProjection()` (agent-session.ts:490,
        // 1720-1738 @ b4afdddf): `prepareLoadout` hidden declarations are
        // removed from the declarations every request carries.
        session.install_hidden_declarations_projection();
        // `_nestedToolCalls` lookup (agent-session.ts:1074-1086 @
        // b4afdddf): finished model-issued calls take their bounded
        // nested-call record onto the result message (V16-06 FR-E).
        session.install_nested_call_summary();
        // `_installAgentForcedPromptProjection()` (agent-session.ts:417 @
        // #9548).
        session.install_agent_forced_prompt_projection();
        // Upstream constructor order (agent-session.ts:415-423): installs →
        // `_buildRuntime` → restore. `usesDefaultTools` decides the restore
        // (6f2f164ab): a resumed session replaces the setting-derived set
        // with the loadout its transcript records, with `--tools +name`/
        // `-name` modifiers applied.
        session.build_tool_runtime(config.initial_active_tool_names);
        if config.uses_default_tools {
            session.restore_tools_from_transcript(&config.default_tool_modifiers);
        }
        session
    }

    /// `_installAgentNextTurnRefresh` (agent-session.ts:563-580 @ 9841914):
    /// the loop-facing `prepareNextTurnWithContext` chains, in order:
    ///
    /// 1. `_compactBeforeNextAssistantResponse(turn.context)` — pure-estimate
    ///    threshold compaction before the next assistant request (#8782);
    /// 2. the previously installed prepare chain (signal-only hooks are
    ///    adapted like upstream :537-540), receiving the possibly-compacted
    ///    context;
    /// 3. refresh the snapshot from live session state — system prompt
    ///    override ?? base prompt, agent tools/model/thinking level.
    ///
    /// The loop only invokes this between turns it will actually run (FR-A),
    /// so "terminal turns skip compaction" needs no extra gate here.
    fn install_agent_next_turn_refresh(&self) {
        let weak = Arc::downgrade(&self.inner);
        let agent = self.inner.agent.clone();
        let previous_with_context = agent.prepare_next_turn_with_context();
        let previous_signal_only = agent.prepare_next_turn_signal_only();
        agent.set_prepare_next_turn_with_context(Some(Arc::new(
            move |turn: PrepareNextTurnContext, signal: CancellationToken| {
                let weak = weak.clone();
                let previous_with_context = previous_with_context.clone();
                let previous_signal_only = previous_signal_only.clone();
                Box::pin(async move {
                    let inner = weak.upgrade()?;
                    let session = AgentSession { inner };

                    // 1. Threshold compaction (agent-session.ts:542-558). A
                    // virtual selection is checked in prepareRequest,
                    // against the model the request is routed to
                    // (`_compactBeforeNextAssistantResponse` returns early
                    // for virtual models).
                    let selected_is_virtual = session
                        .model()
                        .is_some_and(|model| crate::core::virtual_models::is_virtual_model(&model));
                    let messages = if selected_is_virtual {
                        turn.context.messages.clone()
                    } else {
                        // Settings resolve before the runner lock
                        // (`getCompactionSettings(model)` inside
                        // `_compactBeforeNextAssistantResponse`,
                        // agent-session.ts:563).
                        session.sync_compaction_model().await;
                        let mut runner = session.inner.compaction.lock().await;
                        let messages = runner
                            .compact_before_next_assistant_response(&turn.context.messages)
                            .await;
                        let pending = runner.take_pending_session_compact();
                        let failed = runner.take_pending_session_compact_failed();
                        drop(runner);
                        session.emit_pending_session_compact(pending).await;
                        session.emit_pending_session_compact_failed(failed).await;
                        messages
                    };
                    let mut context = AgentContext {
                        messages,
                        ..turn.context.clone()
                    };

                    // 2. Previous prepare chain over the compacted context.
                    let previous_snapshot = if let Some(previous) = previous_with_context.as_ref() {
                        previous(
                            PrepareNextTurnContext {
                                context: context.clone(),
                                ..turn.clone()
                            },
                            signal.clone(),
                        )
                        .await
                    } else if let Some(signal_only) = previous_signal_only.as_ref() {
                        signal_only(signal.clone()).await
                    } else {
                        None
                    };
                    let mut prepared_messages: Vec<AgentMessage> = Vec::new();
                    if let Some(update) = previous_snapshot {
                        if let Some(next_context) = update.context {
                            context = next_context;
                        }
                        prepared_messages = update.messages.unwrap_or_default();
                    }

                    // 3. Refresh prompt/tool loadout from live state
                    //    (agent-session.ts:591-613 @ #9548).
                    let run_options = lock(&session.inner.run_system_prompt_options)
                        .clone()
                        .unwrap_or_else(|| lock(&session.inner.base_system_prompt_options).clone());
                    let mut options = run_options.clone();
                    options.selected_tools = Some(session.get_active_tool_names());
                    // toolSnippets / toolGuidelines merge base+run key-wise
                    // with the run winning (agent-session.ts:587-588); the
                    // rpi builder reads both maps per selected tool.
                    let mut merged_snippets = lock(&session.inner.base_system_prompt_options)
                        .tool_snippets
                        .clone()
                        .unwrap_or_default();
                    if let Some(run_snippets) = &run_options.tool_snippets {
                        for (name, snippet) in run_snippets {
                            merged_snippets.insert(name.clone(), snippet.clone());
                        }
                    }
                    options.tool_snippets = Some(merged_snippets);
                    let mut merged_guidelines = lock(&session.inner.base_system_prompt_options)
                        .tool_guidelines
                        .clone()
                        .unwrap_or_default();
                    if let Some(run_guidelines) = &run_options.tool_guidelines {
                        for (name, guidelines) in run_guidelines {
                            merged_guidelines.insert(name.clone(), guidelines.clone());
                        }
                    }
                    options.tool_guidelines = Some(merged_guidelines);
                    let update_message = session
                        .prepare_prompt_and_tool_loadout(&mut options, Some(&context.messages));
                    // Keep session.systemPrompt and ctx.getSystemPrompt() in
                    // step with what the provider sees.
                    *lock(&session.inner.run_system_prompt_options) = Some(options);
                    if let Some(update) = update_message {
                        prepared_messages.push(AgentMessage::System(update));
                    }

                    let state = session.inner.agent.state();
                    Some(AgentLoopTurnUpdate {
                        context: Some(AgentContext {
                            tools: Some(state.tools.clone()),
                            messages: context.messages,
                        }),
                        messages: Some(prepared_messages),
                        model: Some(state.model),
                        thinking_level: Some(state.thinking_level),
                    })
                })
            },
        )));
    }

    fn runner(&self) -> Arc<dyn ExtensionRunner> {
        read_runner(&self.inner.extension_runner_ref)
    }

    /// `_installAgentRequestProjection` (agent-session.ts:760-853 @
    /// b4afdddf; virtual-model routing slice deferred to V16-12): installs
    /// the canonical session projection as the provider context for every
    /// conversational request. Direct `agent.state.messages` assignments are
    /// superseded here (R3.1.2); recovery goes through the session append
    /// APIs + [`Self::refresh_context`].
    /// `_consumeFailedResponse` slice of `prepareRequest`
    /// (agent-session.ts:762-763 @ b4afdddf): the auto-retry/overflow path
    /// stores the failed response; request preparation takes and clears it.
    fn take_failed_response(&self) -> Option<AssistantMessage> {
        lock(&self.inner.failed_response).take()
    }

    /// `userTurn` / route `reason` (agent-session.ts:777-787): `retry` when a
    /// failed response is pending, `user` when a user message follows the
    /// latest assistant message, `continuation` otherwise.
    fn route_reason(
        &self,
        context_messages: &[AgentMessage],
        has_failed: bool,
    ) -> crate::core::virtual_models::ModelRouteReason {
        use crate::core::virtual_models::ModelRouteReason;
        if has_failed {
            return ModelRouteReason::Retry;
        }
        let after_last_assistant = context_messages
            .iter()
            .rposition(|message| matches!(message, AgentMessage::Assistant(_)))
            .map(|index| index + 1)
            .unwrap_or(0);
        let user_turn = context_messages[after_last_assistant..]
            .iter()
            .any(|message| matches!(message, AgentMessage::User(_)));
        if user_turn {
            ModelRouteReason::User
        } else {
            ModelRouteReason::Continuation
        }
    }

    /// `getVirtualModelState(branch, provider, id)` over the live branch
    /// (agent-session.ts:788).
    fn virtual_model_state(&self, provider: &str, model_id: &str) -> Option<Value> {
        let branch = lock(&self.inner.session_manager).get_branch(None);
        let typed: Vec<SessionEntry> = branch
            .iter()
            .filter_map(|entry| entry.known().cloned())
            .collect();
        crate::core::virtual_models::get_virtual_model_state(&typed, provider, model_id)
    }

    /// `_exceedsCompactionThreshold` (agent-session.ts:739-746): the
    /// projected token estimate against `model`'s window. Per-model budgets
    /// resolve against the selected model like upstream
    /// (`getCompactionSettings(this.model)`).
    fn exceeds_compaction_threshold(&self, model: &Model) -> bool {
        if model.context_window == 0 {
            return false;
        }
        let session_manager = lock(&self.inner.session_manager);
        let branch = session_manager.get_branch(None);
        let typed: Vec<SessionEntry> = branch
            .iter()
            .filter_map(|entry| entry.known().cloned())
            .collect();
        drop(session_manager);
        let projection = rpi_agent::session::build_session_projection(&typed);
        let tokens =
            rpi_agent::compaction::estimate_projected_context_tokens(&projection, &typed).tokens;
        let settings = lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .get_compaction_settings(self.model().as_ref().map(compaction_model_ref));
        rpi_agent::compaction::should_compact(
            tokens,
            u64::from(model.context_window),
            &rpi_agent::compaction::CompactionSettings {
                enabled: settings.enabled,
                reserve_tokens: settings.reserve_tokens,
                keep_recent_tokens: settings.keep_recent_tokens,
            },
        )
    }

    /// `_runAutoCompaction("threshold", false)` against the routed model
    /// (agent-session.ts:804-812): the routed model's window drives the
    /// summary request and its limits.
    async fn compact_for_routed_model(&self, model: &Model) {
        self.sync_compaction_model().await;
        let mut runner = self.inner.compaction.lock().await;
        runner.set_model(Some(model.clone()));
        let _ = runner.run_threshold_compaction().await;
    }

    /// `_getSummarizationRequestAuth` route slice (agent-session.ts:549-568):
    /// under a virtual selection, route the summary request first (reason
    /// `direct`; router state ignored) so the summary sizes its input and
    /// output from the model it gets. Returns the selection unchanged for a
    /// physical model.
    async fn summarization_model(&self) -> Result<(Option<Model>, ThinkingLevel), RpiError> {
        let Some(model) = self.model() else {
            return Ok((None, self.thinking_level()));
        };
        if !crate::core::virtual_models::is_virtual_model(&model) {
            return Ok((Some(model), self.thinking_level()));
        }
        let messages = rpi_agent::messages::convert_to_llm(&self.messages());
        let route = self
            .inner
            .model_runtime
            .resolve_model(
                &model,
                &messages,
                crate::core::model_runtime::ResolveVirtualModelOptions {
                    reason: Some(crate::core::virtual_models::ModelRouteReason::Direct),
                    thinking_level: Some(self.thinking_level()),
                    ..Default::default()
                },
            )
            .await
            .map_err(RpiError::Session)?;
        Ok((Some(route.model), route.thinking_level))
    }

    /// `_recordSelection` (agent-session.ts:594-603 @ b4afdddf): record the
    /// selection on the current branch when the branch implies another one,
    /// so a resume restores it. Tree navigation can leave the latest
    /// `model_change` on another branch; responses cannot record a virtual
    /// selection because they name physical models. Physical selections are
    /// not recorded per prompt — `prepareRequest` redirects them.
    fn record_selection(&self) {
        let Some(model) = self.model() else {
            return;
        };
        let branch = lock(&self.inner.session_manager).get_branch(None);
        let typed: Vec<SessionEntry> = branch
            .iter()
            .filter_map(|entry| entry.known().cloned())
            .collect();
        let runtime = self.inner.model_runtime.clone();
        let recorded = crate::core::virtual_models::get_branch_selection(&typed, |provider, id| {
            runtime.get_model(provider, id)
        });
        if let Some((recorded_provider, recorded_model_id)) = recorded
            && (recorded_provider != model.provider || recorded_model_id != model.id)
        {
            let recorded_model = self
                .inner
                .model_runtime
                .get_model(&recorded_provider, &recorded_model_id);
            let current_virtual = crate::core::virtual_models::is_virtual_model(&model);
            let recorded_virtual = recorded_model
                .as_ref()
                .is_some_and(crate::core::virtual_models::is_virtual_model);
            if (current_virtual || recorded_virtual)
                && let Err(error) = lock(&self.inner.session_manager)
                    .append_model_change(&model.provider, &model.id)
            {
                tracing::warn!("session append failed: {error}");
            }
        }

        let recorded_level = branch.iter().rev().find_map(|entry| match entry.known() {
            Some(SessionEntry::ThinkingLevelChange(change)) => {
                crate::cli::args::parse_thinking_level(&change.thinking_level)
            }
            _ => None,
        });
        let Some(recorded_level) = recorded_level else {
            return;
        };
        let available = self.get_available_thinking_levels();
        let effective = if available.contains(&recorded_level) {
            recorded_level
        } else {
            clamp_thinking_level(&model, recorded_level)
        };
        if effective != self.thinking_level()
            && let Err(error) = lock(&self.inner.session_manager)
                .append_thinking_level_change(thinking_level_str(self.thinking_level()))
        {
            tracing::warn!("session append failed: {error}");
        }
    }

    fn install_agent_request_projection(&self) {
        let weak = Arc::downgrade(&self.inner);
        let agent = self.inner.agent.clone();
        let previous_prepare_request = agent.prepare_request();
        agent.set_prepare_request(Some(Arc::new(
            move |_request: PrepareRequestContext, signal: CancellationToken| {
                let weak = weak.clone();
                let previous = previous_prepare_request.clone();
                Box::pin(async move {
                    let inner = weak.upgrade()?;
                    let session = AgentSession { inner };

                    // `const failed = this._failedResponse; this._failedResponse = undefined;`
                    // (agent-session.ts:762-763 @ b4afdddf).
                    let failed = session.take_failed_response();

                    // `prepare()` (agent-session.ts:764-776): canonical
                    // projection, then the previously installed chain.
                    async fn prepare(
                        session: &AgentSession,
                        previous: &Option<rpi_agent::PrepareRequestAgentFn>,
                        signal: CancellationToken,
                    ) -> (
                        Option<AgentRequestUpdate>,
                        AgentContext,
                        crate::core::session_manager::SessionProjection,
                    ) {
                        let projection =
                            lock(&session.inner.session_manager).build_session_projection();
                        let state = session.inner.agent.state();
                        let canonical_context = AgentContext {
                            messages: projection.messages.clone(),
                            tools: Some(state.tools.clone()),
                        };
                        let previous_update = match previous.as_ref() {
                            Some(previous) => {
                                previous(
                                    PrepareRequestContext {
                                        context: canonical_context.clone(),
                                        model: state.model.clone(),
                                        thinking_level: state.thinking_level,
                                    },
                                    signal,
                                )
                                .await
                            }
                            None => None,
                        };
                        let context = previous_update
                            .as_ref()
                            .and_then(|update| update.context.clone())
                            .unwrap_or(canonical_context);
                        (previous_update, context, projection)
                    }

                    let (mut previous_update, mut context, projection) =
                        prepare(&session, &previous, signal.clone()).await;
                    let model = previous_update
                        .as_ref()
                        .and_then(|update| update.model.clone())
                        .unwrap_or_else(|| session.inner.agent.state().model.clone());
                    let thinking_level = previous_update
                        .as_ref()
                        .and_then(|update| update.thinking_level)
                        .unwrap_or(session.inner.agent.state().thinking_level);
                    if !crate::core::virtual_models::is_virtual_model(&model) {
                        return Some(AgentRequestUpdate {
                            context: Some(context),
                            model: Some(model),
                            thinking_level: Some(thinking_level),
                        });
                    }

                    // The selection stays in agent state; only this request
                    // uses the routed model (agent-session.ts:778-786). Only
                    // messages the user wrote start a turn; extension
                    // messages can follow them.
                    let reason = session.route_reason(&context.messages, failed.is_some());
                    let state = session.virtual_model_state(&model.provider, &model.id);
                    let llm_messages = rpi_agent::messages::convert_to_llm(&context.messages);
                    // Clear any stale hand-off before routing this request.
                    session
                        .inner
                        .model_runtime
                        .clear_virtual_route_failure(&session.session_id());
                    let route = match session
                        .inner
                        .model_runtime
                        .resolve_model(
                            &model,
                            &llm_messages,
                            crate::core::model_runtime::ResolveVirtualModelOptions {
                                reason: Some(reason),
                                thinking_level: Some(thinking_level),
                                failed: failed.as_ref(),
                                failed_thinking_level: failed
                                    .as_ref()
                                    .and_then(|message| message.thinking_level),
                                state: state.clone(),
                                signal: Some(signal.clone()),
                            },
                        )
                        .await
                    {
                        Ok(route) => route,
                        Err(error) => {
                            // Upstream rejects the prepareRequest promise and
                            // `handleRunFailure` synthesizes the error
                            // response; the rpi hook has no error channel, so
                            // the session's stream function is handed the
                            // failure and answers it without calling the
                            // router again.
                            session.inner.model_runtime.record_virtual_route_failure(
                                &session.session_id(),
                                &model.provider,
                                &model.id,
                                &error,
                            );
                            return Some(AgentRequestUpdate {
                                context: Some(context),
                                model: Some(model),
                                thinking_level: Some(thinking_level),
                            });
                        }
                    };
                    // `route.state !== undefined && route.state !== state`
                    // (agent-session.ts:795-801): the state entry is written
                    // before the request and does not change the projection.
                    if let Some(new_state) = route.state.clone()
                        && state.as_ref() != Some(&new_state)
                    {
                        let data = crate::core::virtual_models::VirtualModelStateData {
                            provider: model.provider.clone(),
                            model_id: model.id.clone(),
                            state: new_state,
                        };
                        match serde_json::to_value(data) {
                            Ok(data) => session.append_entry(
                                crate::core::virtual_models::VIRTUAL_MODEL_STATE_ENTRY,
                                Some(data),
                            ),
                            Err(error) => {
                                tracing::warn!("virtual model state encode failed: {error}")
                            }
                        }
                    }
                    // The route stands: the router already decided this
                    // request. A routed threshold compaction re-prepares the
                    // context but keeps the routed model
                    // (agent-session.ts:804-812).
                    if session.exceeds_compaction_threshold(&route.model) {
                        session.compact_for_routed_model(&route.model).await;
                        let (re_prepared, re_context, _) =
                            prepare(&session, &previous, signal.clone()).await;
                        previous_update = re_prepared;
                        context = re_context;
                    }
                    let _ = projection;
                    let _ = previous_update;
                    Some(AgentRequestUpdate {
                        context: Some(context),
                        model: Some(route.model),
                        thinking_level: Some(route.thinking_level),
                    })
                })
            },
        )));
    }

    /// `refreshContext` (agent-session.ts:1391-1393 @ b4afdddf): rebuild the
    /// finalized agent transcript from the canonical session projection.
    pub fn refresh_context(&self) {
        let projection = lock(&self.inner.session_manager).build_session_projection();
        self.inner.agent.set_messages(projection.messages);
    }

    /// `_findPersistedMessageEntryId` (agent-session.ts:1189-1207 @
    /// b4afdddf): value-equality scan over the branch, then the
    /// projected-index fallback.
    fn find_persisted_message_entry_id(&self, message: &AgentMessage) -> Option<String> {
        let session = lock(&self.inner.session_manager);
        for entry in session.get_branch(None).iter().rev() {
            if let Some(SessionEntry::Message(entry)) = entry.known()
                && &entry.message == message
            {
                return Some(entry.id.clone());
            }
        }
        let state_messages = self.inner.agent.state().messages;
        let message_index = state_messages
            .iter()
            .position(|candidate| candidate == message)?;
        let projection = session.build_session_projection();
        let mut projected_index = 0usize;
        for entry in &projection.entries {
            for _ in 0..entry.messages.len() {
                if projected_index == message_index {
                    return Some(entry.source_entry.id().to_owned());
                }
                projected_index += 1;
            }
        }
        None
    }

    /// `_omitRecoveryAttempt` (agent-session.ts:1208-1222 @ b4afdddf):
    /// durably omit a discarded retry/recovery attempt (and the immediate
    /// tool results of its turn) from the model projection while keeping the
    /// raw transcript intact. Fail-soft: append failures are logged and do
    /// not block recovery.
    fn omit_recovery_attempt(&self, message: &AssistantMessage) {
        let assistant = AgentMessage::Assistant(message.clone());
        let assistant_entry_id = self.find_persisted_message_entry_id(&assistant);
        let mut targets: Vec<String> = Vec::new();
        if let Some(entry_id) = &assistant_entry_id {
            targets.push(entry_id.clone());
            // Immediate tool results of the same turn follow the assistant
            // entry on the branch until the next non-tool-result message
            // entry (metadata entries in between are skipped).
            let session = lock(&self.inner.session_manager);
            let branch = session.get_branch(None);
            if let Some(index) = branch.iter().position(|entry| entry.id() == entry_id) {
                for entry in &branch[index + 1..] {
                    if let Some(SessionEntry::Message(message)) = entry.known() {
                        if matches!(message.message, AgentMessage::ToolResult(_)) {
                            targets.push(entry.id().to_owned());
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        for target_id in targets {
            let edit_id = lock(&self.inner.session_manager).append_context_edit(&target_id, None);
            match edit_id {
                Ok(edit_id) => {
                    let entry = lock(&self.inner.session_manager)
                        .get_entry(&edit_id)
                        .and_then(|stored| stored.known().cloned());
                    if let Some(entry) = entry {
                        self.emit(AgentSessionEvent::Session(SessionEvent::EntryAppended {
                            entry: Box::new(entry),
                        }));
                    }
                }
                Err(error) => tracing::warn!("recovery omission append failed: {error}"),
            }
        }
        self.refresh_context();
    }

    // ==================================================================
    // Boundary cluster (agent-session.ts:858-1016 @ b4afdddf)
    // ==================================================================

    /// `_installAgentBoundaryHooks` (agent-session.ts:852-862):
    /// `turn_end` boundary dispatch happens inside `finishTurn`, before the
    /// loop emits its internal `turn_end` event.
    fn install_agent_boundary_hooks(&self) {
        let weak = Arc::downgrade(&self.inner);
        let agent = self.inner.agent.clone();
        let previous = agent.finish_turn();
        agent.set_finish_turn(Some(Arc::new(
            move |turn: AgentTurnContext, signal: CancellationToken| {
                let weak = weak.clone();
                let previous = previous.clone();
                Box::pin(async move {
                    let inner = weak.upgrade()?;
                    let session = AgentSession { inner };
                    lock(&session.inner.boundary_dispatched_messages).push(turn.message.clone());
                    let extension_continue = session
                        .dispatch_turn_end_boundary(&turn.message, &turn.tool_results)
                        .await;
                    let previous_decision = match previous.as_ref() {
                        Some(previous) => previous(turn, signal).await,
                        None => None,
                    };
                    if previous_decision == Some(AgentTurnDecision::End) {
                        return Some(AgentTurnDecision::End);
                    }
                    if extension_continue || previous_decision == Some(AgentTurnDecision::Continue)
                    {
                        return Some(AgentTurnDecision::Continue);
                    }
                    None
                })
            },
        )));
    }

    /// `_dispatchTurnEndBoundary` (agent-session.ts:834-850): records the
    /// activity outcome, resolves the persisted entry ids, and runs the
    /// `{entries, continue}` boundary chain.
    async fn dispatch_turn_end_boundary(
        &self,
        message: &AssistantMessage,
        tool_results: &[rpi_ai::types::ToolResultMessage],
    ) -> bool {
        *lock(&self.inner.last_activity_outcome) = match message.stop_reason {
            StopReason::Aborted => ext::AgentActivityOutcome::Aborted,
            StopReason::Error => ext::AgentActivityOutcome::Error,
            _ => ext::AgentActivityOutcome::Completed,
        };
        let runner = self.runner();
        if !runner.has_handlers("turn_end") {
            return false;
        }
        let assistant_message = AgentMessage::Assistant(message.clone());
        let Some(message_entry_id) = self.find_persisted_message_entry_id(&assistant_message)
        else {
            runner.emit_error(ExtensionErrorInfo {
                extension_path: "<boundary>".to_owned(),
                event: "turn_end".to_owned(),
                error: "turn_end could not resolve the persisted assistant entry ID".to_owned(),
            });
            return false;
        };
        let tool_result_entry_ids: Vec<String> = tool_results
            .iter()
            .filter_map(|result| {
                self.find_persisted_message_entry_id(&AgentMessage::ToolResult(result.clone()))
            })
            .collect();
        let mut base_event = serde_json::to_value(ext::TurnEndEvent {
            turn_index: self.inner.turn_index.load(Ordering::SeqCst),
            message: assistant_message,
            tool_results: tool_results.to_vec(),
            message_entry_id,
            tool_result_entry_ids,
            outcome: *lock(&self.inner.last_activity_outcome),
        })
        .unwrap_or(Value::Null);
        // Upstream base events carry their `type` tag; the typed struct has
        // none, so stamp it like the generic emit path does.
        if let Value::Object(map) = &mut base_event {
            map.insert("type".to_owned(), Value::String("turn_end".to_owned()));
        }

        let weak = Arc::downgrade(&self.inner);
        let build_context: crate::core::extensions::BoundaryContextBuilder =
            Arc::new(move |drafts: Vec<Value>| {
                let weak = weak.clone();
                Box::pin(async move {
                    let inner = weak.upgrade().ok_or_else(|| "session dropped".to_owned())?;
                    AgentSession { inner }
                        .build_boundary_context(drafts, "turn_end")
                        .await
                })
            });
        let Some(boundary) = runner
            .emit_boundary("turn_end", base_event, build_context)
            .await
        else {
            return false;
        };
        self.commit_boundary_drafts(boundary.entries);
        let can_continue = self
            .build_boundary_context(Vec::new(), "turn_end")
            .await
            .ok()
            .and_then(|context| context.get("canContinue").and_then(Value::as_bool))
            .unwrap_or(false);
        if boundary.continue_ && !can_continue {
            self.report_invalid_boundary_continuation("turn_end");
            return false;
        }
        boundary.continue_
    }

    /// `_runBeforeSettleBoundary` (agent-session.ts:1846-1869 @ b4afdddf).
    async fn run_before_settle_boundary(&self) -> bool {
        let runner = self.runner();
        if !runner.has_handlers("agent_before_settle") {
            return self.inner.agent.has_queued_messages();
        }
        self.inner.is_before_settle.store(true, Ordering::SeqCst);
        self.inner
            .abort_during_before_settle
            .store(false, Ordering::SeqCst);
        let base_event = serde_json::json!({
            "type": "agent_before_settle",
            "outcome": *lock(&self.inner.last_activity_outcome),
        });
        let weak = Arc::downgrade(&self.inner);
        let build_context: crate::core::extensions::BoundaryContextBuilder =
            Arc::new(move |drafts: Vec<Value>| {
                let weak = weak.clone();
                Box::pin(async move {
                    let inner = weak.upgrade().ok_or_else(|| "session dropped".to_owned())?;
                    AgentSession { inner }
                        .build_boundary_context(drafts, "agent_before_settle")
                        .await
                })
            });
        let result = runner
            .emit_boundary("agent_before_settle", base_event, build_context)
            .await;
        self.inner.is_before_settle.store(false, Ordering::SeqCst);
        let Some(result) = result else {
            return false;
        };
        self.commit_boundary_drafts(result.entries);
        self.flush_pending_custom_messages();
        if self.inner.abort_during_before_settle.load(Ordering::SeqCst) {
            return false;
        }
        let should_continue = result.continue_ || self.inner.agent.has_queued_messages();
        if should_continue {
            let can_continue = self
                .build_boundary_context(Vec::new(), "agent_before_settle")
                .await
                .ok()
                .and_then(|context| context.get("canContinue").and_then(Value::as_bool))
                .unwrap_or(false);
            if !can_continue {
                if result.continue_ {
                    self.report_invalid_boundary_continuation("agent_before_settle");
                }
                return false;
            }
        }
        should_continue
    }

    /// `_buildBoundaryContext` (agent-session.ts:963-991): builds the
    /// preview context from a temporary session manager with the drafts
    /// applied, plus the pending queue/custom messages and the
    /// runnable-continuation predicate.
    async fn build_boundary_context(
        &self,
        drafts: Vec<Value>,
        boundary: &str,
    ) -> Result<Value, String> {
        let (header, branch_entries) = {
            let session = lock(&self.inner.session_manager);
            (session.get_header().cloned(), session.get_branch(None))
        };
        let mut preview_entries: Vec<rpi_agent::session::FileEntry> = Vec::new();
        if let Some(header) = header {
            preview_entries.push(rpi_agent::session::FileEntry::Session(header));
        }
        for entry in branch_entries {
            if let Some(typed) = entry.known()
                && let Ok(value) = serde_json::to_value(typed)
                && let Ok(file_entry) = serde_json::from_value(value)
            {
                preview_entries.push(file_entry);
            }
        }
        let mut manager = SessionManager::in_memory_with_entries(
            Some(std::path::Path::new(&self.inner.cwd)),
            NewSessionOptions::default(),
            Some(preview_entries),
        )
        .map_err(|error| error.to_string())?;
        self.apply_boundary_drafts(&mut manager, &drafts)
            .map_err(|error| error.to_string())?;
        let projection = manager.build_session_projection();
        let pending_messages = self.get_pending_boundary_messages();
        let llm_messages = (self.inner.agent.convert_to_llm)(projection.messages.clone()).await;
        let final_role = llm_messages.last().map(rpi_ai::types::Message::role);
        let has_non_system_context = llm_messages
            .iter()
            .any(|message| message.role() != rpi_ai::types::Role::System);
        let context_can_continue =
            has_non_system_context && final_role != Some(rpi_ai::types::Role::Assistant);
        let pending_custom_context = !lock(&self.inner.pending_custom_messages).is_empty();
        let has_queued = self.inner.agent.has_queued_messages();
        let can_continue = context_can_continue
            || pending_custom_context
            || if boundary == "turn_end" {
                has_queued
            } else {
                final_role == Some(rpi_ai::types::Role::Assistant) && has_queued
            };
        let context_entries: Vec<Value> = projection
            .entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "sourceEntry": entry.source_entry.raw_value(),
                    "messages": entry.messages,
                })
            })
            .collect();
        Ok(serde_json::json!({
            "contextEntries": context_entries,
            "contextMessages": projection.messages,
            "llmMessages": llm_messages,
            "pendingMessages": pending_messages,
            "canContinue": can_continue,
        }))
    }

    /// `_getPendingBoundaryMessages` (agent-session.ts:960-962).
    fn get_pending_boundary_messages(&self) -> Vec<AgentMessage> {
        let mut pending = self.inner.agent.peek_queued_messages();
        pending.extend(lock(&self.inner.pending_custom_messages).iter().cloned());
        pending
    }

    /// `_applyBoundaryDrafts` (agent-session.ts:907-953): applies drafts to a
    /// session manager. Compaction drafts compute `tokensBefore` from the
    /// projected context at that point.
    fn apply_boundary_drafts(
        &self,
        manager: &mut SessionManager,
        drafts: &[Value],
    ) -> Result<Vec<SessionEntry>, RpiError> {
        let mut appended = Vec::new();
        for draft in drafts {
            let draft: ext::SessionBoundaryDraft = serde_json::from_value(draft.clone())
                .map_err(|error| RpiError::Session(format!("Invalid boundary draft: {error}")))?;
            let entry_id = match draft {
                ext::SessionBoundaryDraft::Custom { custom_type, data } => {
                    manager.append_custom_entry(&custom_type, data)?
                }
                ext::SessionBoundaryDraft::CustomMessage {
                    custom_type,
                    content,
                    display,
                    details,
                } => {
                    let content: rpi_ai::types::UserContent = serde_json::from_value(content)
                        .map_err(|error| {
                            RpiError::Session(format!("Invalid custom message content: {error}"))
                        })?;
                    manager.append_custom_message_entry(&custom_type, content, display, details)?
                }
                ext::SessionBoundaryDraft::ContextEdit {
                    target_id,
                    replacement,
                } => {
                    let replacement = match replacement {
                        None | Some(Value::Null) => None,
                        Some(value) => Some(
                            serde_json::from_value::<rpi_agent::session::ContextEditReplacement>(
                                value,
                            )
                            .map_err(|error| {
                                RpiError::Session(format!(
                                    "Invalid context edit replacement: {error}"
                                ))
                            })?,
                        ),
                    };
                    manager.append_context_edit(&target_id, replacement)?
                }
                ext::SessionBoundaryDraft::Compaction {
                    summary,
                    first_kept_entry_id,
                    details,
                    usage,
                } => {
                    let branch: Vec<SessionEntry> = manager
                        .get_branch(None)
                        .into_iter()
                        .filter_map(|entry| entry.known().cloned())
                        .collect();
                    let projection = rpi_agent::session::build_session_projection(&branch);
                    let tokens_before = rpi_agent::compaction::estimate_projected_context_tokens(
                        &projection,
                        &branch,
                    )
                    .tokens;
                    manager.append_compaction(
                        &summary,
                        first_kept_entry_id.as_deref(),
                        tokens_before,
                        details,
                        Some(true),
                        usage,
                    )?
                }
            };
            if let Some(entry) = manager
                .get_entry(&entry_id)
                .and_then(|entry| entry.known().cloned())
            {
                appended.push(entry);
            }
        }
        Ok(appended)
    }

    /// `_commitBoundaryDrafts` (agent-session.ts:993-998): persist the
    /// accepted drafts on the real session, refresh the finalized context,
    /// and announce each appended entry.
    fn commit_boundary_drafts(&self, drafts: Vec<Value>) {
        if drafts.is_empty() {
            return;
        }
        let appended = {
            let mut manager = lock(&self.inner.session_manager);
            self.apply_boundary_drafts(&mut manager, &drafts)
        };
        match appended {
            Ok(appended) => {
                self.refresh_context();
                for entry in appended {
                    self.emit(AgentSessionEvent::Session(SessionEvent::EntryAppended {
                        entry: Box::new(entry),
                    }));
                }
            }
            Err(error) => {
                tracing::warn!("boundary draft commit failed: {error}");
            }
        }
    }

    /// `_reportInvalidBoundaryContinuation` (agent-session.ts:1000-1006).
    fn report_invalid_boundary_continuation(&self, event: &str) {
        self.runner().emit_error(ExtensionErrorInfo {
            extension_path: "<boundary>".to_owned(),
            event: event.to_owned(),
            error: format!("{event} requested continuation without runnable model context"),
        });
    }

    /// Weak handle for the host-action bridge (T15 W3).
    pub fn downgrade(&self) -> WeakAgentSession {
        WeakAgentSession {
            inner: Arc::downgrade(&self.inner),
        }
    }

    // ==================================================================
    // Event subscription
    // ==================================================================

    fn emit(&self, event: AgentSessionEvent) {
        let listeners = lock(&self.inner.listeners);
        for (_, listener) in listeners.iter() {
            listener(event.clone());
        }
    }

    fn emit_queue_update(&self) {
        let steering = lock(&self.inner.steering_messages).clone();
        let follow_up = lock(&self.inner.follow_up_messages).clone();
        self.emit(AgentSessionEvent::Session(SessionEvent::QueueUpdate {
            steering,
            follow_up,
        }));
    }

    fn resolve_idle_wait_if_idle(&self) {
        if !self.inner.is_agent_run_active.load(Ordering::SeqCst) {
            self.inner.idle_notify.notify_waiters();
        }
    }

    async fn emit_agent_settled(&self) {
        self.inner
            .is_agent_run_active
            .store(false, Ordering::SeqCst);
        // `this._cacheWarmer?.onAgentSettled()` (agent-session.ts:663,
        // #9668): streaming mode stops warming; idle mode switches phase.
        if let Some(cache_warmer) = &self.inner.cache_warmer {
            cache_warmer.on_agent_settled();
        }
        // `_isEmittingAgentSettled = true` before the dispatch
        // (agent-session.ts:1053 @ b4afdddf); `finally` clears it. Work
        // requested from settled handlers is queued and drained after every
        // handler finished.
        self.inner
            .is_emitting_agent_settled
            .store(true, Ordering::SeqCst);
        // `const aborted = this._agentRunAbortRequested` read once at
        // emission time (agent-session.ts:1083 @ b4afdddf): extension
        // handlers and session listeners must observe the same value even
        // if a handler requests a new run while settling.
        let aborted = self.inner.agent_run_abort_requested.load(Ordering::SeqCst);
        self.runner()
            .emit_event(
                "agent_settled",
                serde_json::json!({"type": "agent_settled", "aborted": aborted}),
            )
            .await;
        self.emit(AgentSessionEvent::Session(SessionEvent::AgentSettled {
            aborted,
        }));
        self.inner
            .is_emitting_agent_settled
            .store(false, Ordering::SeqCst);
        // `_deferredSettledActions` (agent-session.ts:1052-1068 @ b4afdddf):
        // runs requested from settled handlers execute after every handler
        // finished, then the idle wait resolves.
        let deferred: Vec<_> = std::mem::take(&mut *lock(&self.inner.deferred_settled_actions));
        if deferred.is_empty() {
            self.resolve_idle_wait_if_idle();
            return;
        }
        for action in deferred {
            action().await;
        }
        self.resolve_idle_wait_if_idle();
    }

    /// `_handleAgentEvent` (agent-session.ts:1074-1086).
    async fn handle_agent_event(&self, mut event: AgentEvent) {
        // An abort requested while the run was starting (e.g. during
        // before_agent_start) stops it when the loop starts
        // (agent-session.ts:1104-1107 @ b4afdddf). `agent_start` is awaited
        // before the first request.
        if matches!(event, AgentEvent::AgentStart)
            && self.inner.agent_run_abort_requested.load(Ordering::SeqCst)
        {
            self.inner.agent.abort();
        }
        // `_nestedToolCalls.clear()` on `agent_end` (agent-session.ts:1085).
        if matches!(event, AgentEvent::AgentEnd { .. }) {
            self.clear_nested_tool_calls();
        }
        // When a user message starts, remove it from the pending queues
        // BEFORE emitting (agent-session.ts:598-616).
        if let AgentEvent::MessageStart {
            message: AgentMessage::User(user),
        } = &mut event
        {
            self.inner.compaction.lock().await.reset_overflow_recovery();
            let message_text = content_text_user(&user.content, "");
            let is_queued_delivery =
                lock(&self.inner.queued_message_generations).remove(&user.timestamp);
            let mut steering = lock(&self.inner.steering_messages);
            let steering_index = if is_queued_delivery && !steering.is_empty() {
                Some(0)
            } else {
                steering.iter().position(|m| *m == message_text)
            };
            if let Some(index) = steering_index {
                steering.remove(index);
                drop(steering);
                self.emit_queue_update();
            } else {
                drop(steering);
                let mut follow_up = lock(&self.inner.follow_up_messages);
                let index = if is_queued_delivery && !follow_up.is_empty() {
                    Some(0)
                } else {
                    follow_up.iter().position(|m| *m == message_text)
                };
                if let Some(index) = index {
                    follow_up.remove(index);
                    drop(follow_up);
                    self.emit_queue_update();
                }
            }
        }

        // Emit to extensions first (agent-session.ts:619) — no-op seam.
        //
        // ORDER CONTRACT (ADR-0049 decision 8 / V19-07 R5.2.8): the assistant
        // `message_end` extension handlers are AWAITED here, BEFORE the
        // session persistence below appends the message. rpi-statusline
        // reads the counts-only `ctx.sessionStats({countsOnly:true})`
        // watermark inside that handler, so the value it sees must not yet
        // include the message it is about to account for. Keep persistence
        // after this point; `extension_host_agent_event_payload_test::
        // message_end_handlers_run_before_the_message_is_persisted` guards
        // the order.
        let replaced = self.emit_extension_event(&event).await;
        let event = match replaced {
            Some(message) => AgentEvent::MessageEnd { message },
            None => event,
        };

        // Notify all listeners (agent-session.ts:622).
        match &event {
            AgentEvent::AgentEnd { messages } => {
                let will_retry = self.will_retry_after_agent_end(messages);
                self.emit(AgentSessionEvent::AgentEnd(Box::new(AgentEndEvent {
                    messages: messages.clone(),
                    will_retry,
                })));
            }
            other => self.emit(AgentSessionEvent::Agent(Box::new(other.clone()))),
        }

        // Session persistence (agent-session.ts:624-665).
        if let AgentEvent::MessageEnd { message } = &event {
            match message {
                AgentMessage::Custom(custom) => {
                    let result = lock(&self.inner.session_manager).append_custom_message_entry(
                        &custom.custom_type,
                        custom.content.clone(),
                        custom.display,
                        custom.details.clone(),
                    );
                    if let Err(error) = result {
                        tracing::warn!("session append failed: {error}");
                    }
                }
                AgentMessage::User(_)
                | AgentMessage::Assistant(_)
                | AgentMessage::ToolResult(_)
                | AgentMessage::System(_) => {
                    // #9548: system messages (prompt/tool patches) persist
                    // through the same message-entry path.
                    let result = lock(&self.inner.session_manager).append_message(message.clone());
                    if let Err(error) = result {
                        tracing::warn!("session append failed: {error}");
                    }
                }
                _ => {}
            }

            self.sync_session_env();
            if let AgentMessage::Assistant(assistant) = message {
                *lock(&self.inner.last_assistant_message) = Some(assistant.clone());
                // A length stop must not reset the overflow recovery budget:
                // the truncated response may itself trigger recovery
                // (agent-session.ts:653-654 @ 32850ef7c).
                if assistant.stop_reason != StopReason::Error
                    && assistant.stop_reason != StopReason::Length
                {
                    self.inner.compaction.lock().await.reset_overflow_recovery();
                }
                // Reset the retry counter on a successful assistant response
                // (agent-session.ts:654-663).
                if assistant.stop_reason != StopReason::Error && self.retry_attempt() > 0 {
                    let attempt = self.retry_attempt();
                    self.emit(AgentSessionEvent::Session(SessionEvent::AutoRetryEnd {
                        success: true,
                        attempt,
                        final_error: None,
                    }));
                    self.set_retry_attempt(0);
                }
            }
        }

        // A turn ends after its assistant message and every tool result has
        // been appended, so this is the first point in the run where a
        // context-only custom message can be inserted without landing
        // between a tool call and its result. Flushing after the extension
        // and listener dispatch above also picks up messages that turn_end
        // handlers queued (agent-session.ts:714-721, 240eb29c4).
        if matches!(event, AgentEvent::TurnEnd { .. }) {
            self.flush_pending_custom_messages();
        }
    }

    /// `_willRetryAfterAgentEnd` (agent-session.ts:668-681 @ de2de549b: an
    /// abort request suppresses the will-retry signal, #9340).
    fn will_retry_after_agent_end(&self, messages: &[AgentMessage]) -> bool {
        if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
            return false;
        }
        let settings = lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .get_retry_settings();
        if !settings.enabled || u64::from(self.retry_attempt()) >= settings.max_retries {
            return false;
        }
        for message in messages.iter().rev() {
            if let AgentMessage::Assistant(assistant) = message {
                return self.is_retryable_error(assistant);
            }
        }
        false
    }

    /// `_findLastAssistantMessage` (agent-session.ts:684-693).
    fn find_last_assistant_message(&self) -> Option<AssistantMessage> {
        self.inner
            .agent
            .state()
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                AgentMessage::Assistant(assistant) => Some(assistant.clone()),
                _ => None,
            })
    }

    /// `_emitExtensionEvent` (agent-session.ts:712-793) — same call
    /// sites as upstream. Agent-event payloads are forwarded verbatim in
    /// the upstream shapes (`agent_end` carries `messages`,
    /// `message_update` carries `message` + `assistantMessageEvent`, …;
    /// HR-A, rpi-statusline 03-realtime-token-count §1.3) using the
    /// event payload model family in `rpi-ext-host` `types.rs`. Returns
    /// the (possibly extension-replaced) `message_end` message for the
    /// persistence path.
    ///
    /// `has_handlers` short-circuits BEFORE any payload is built or
    /// serialized (HR-C): a session with no extension subscribed pays
    /// nothing on the streaming hot path.
    async fn emit_extension_event(&self, event: &AgentEvent) -> Option<AgentMessage> {
        let runner = self.runner();
        match event {
            AgentEvent::AgentStart => {
                // agent-session.ts:727: `_turnIndex = 0` (HR-B).
                self.inner.turn_index.store(0, Ordering::SeqCst);
                runner.emit("agent_start").await
            }
            AgentEvent::AgentEnd { messages } => {
                if runner.has_handlers("agent_end") {
                    let payload = serde_json::to_value(ext::AgentEndEvent {
                        messages: messages.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("agent_end", payload).await;
                }
            }
            AgentEvent::TurnStart => {
                if runner.has_handlers("turn_start") {
                    let payload = serde_json::to_value(ext::TurnStartEvent {
                        turn_index: self.inner.turn_index.load(Ordering::SeqCst),
                        timestamp: rpi_ai::models::now_millis(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("turn_start", payload).await;
                }
            }
            AgentEvent::TurnEnd {
                message,
                tool_results,
            } => {
                let turn_index = self.inner.turn_index.load(Ordering::SeqCst);
                // The boundary normally already ran inside `finishTurn`
                // (`_boundaryDispatchedMessages`); the event-time fallback
                // covers messages that bypassed the hook
                // (agent-session.ts:1267-1271 @ b4afdddf).
                if let AgentMessage::Assistant(assistant) = message {
                    let already_dispatched = {
                        let mut dispatched = lock(&self.inner.boundary_dispatched_messages);
                        dispatched
                            .iter()
                            .position(|candidate| candidate == assistant)
                            .map(|index| dispatched.remove(index))
                            .is_some()
                    };
                    if !already_dispatched {
                        self.dispatch_turn_end_boundary(assistant, tool_results)
                            .await;
                    }
                }
                // agent-session.ts:1266: `_turnIndex++` after the dispatch (HR-B).
                self.inner
                    .turn_index
                    .store(turn_index + 1, Ordering::SeqCst);
            }
            AgentEvent::MessageStart { message } => {
                if runner.has_handlers("message_start") {
                    let payload = serde_json::to_value(ext::MessageEvent {
                        message: message.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("message_start", payload).await;
                }
            }
            AgentEvent::MessageUpdate {
                message,
                assistant_message_event,
            } => {
                // rpi#78 A1: the delta-only event costs O(delta). It is built
                // from the typed event (never from the cumulative snapshot), so
                // a subscriber that only needs `assistantMessageEvent.delta` +
                // `usage` — the statusline — never pays the O(message) ext-ABI
                // materialization. Only paid for when actually subscribed.
                if runner.has_handlers(ext::EVENT_MESSAGE_UPDATE_DELTA) {
                    match crate::modes::json_event::message_update_payload(
                        message,
                        assistant_message_event,
                    ) {
                        Ok(payload) => {
                            runner
                                .emit_event(ext::EVENT_MESSAGE_UPDATE_DELTA, payload)
                                .await;
                        }
                        Err(error) => {
                            tracing::warn!("message_update_delta conversion failed: {error}");
                        }
                    }
                }
                if runner.has_handlers(ext::EVENT_MESSAGE_UPDATE) {
                    // Materialize one coherent snapshot for both cumulative
                    // fields. The event gets an independent handle so serializing
                    // it cannot observe a later producer mutation.
                    let snapshot = message.snapshot();
                    let mut cumulative_event = assistant_message_event.as_ref().clone();
                    match &mut cumulative_event {
                        StreamEvent::Start { partial }
                        | StreamEvent::TextStart { partial, .. }
                        | StreamEvent::TextDelta { partial, .. }
                        | StreamEvent::TextEnd { partial, .. }
                        | StreamEvent::ThinkingStart { partial, .. }
                        | StreamEvent::ThinkingDelta { partial, .. }
                        | StreamEvent::ThinkingEnd { partial, .. }
                        | StreamEvent::ToolCallStart { partial, .. }
                        | StreamEvent::ToolCallDelta { partial, .. }
                        | StreamEvent::ToolCallEnd { partial, .. } => {
                            *partial = rpi_ai::types::SharedAssistantMessage::new(snapshot.clone());
                        }
                        StreamEvent::Done { .. } | StreamEvent::Error { .. } => {}
                    }
                    let payload = serde_json::to_value(ext::MessageUpdateEvent {
                        message: AgentMessage::Assistant(snapshot),
                        assistant_message_event: serde_json::to_value(&cumulative_event)
                            .unwrap_or(serde_json::Value::Null),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event(ext::EVENT_MESSAGE_UPDATE, payload).await;
                }
            }
            AgentEvent::MessageEnd { message } => {
                // rpi#78 A1/1.3: deliver any payload a `throttleMs` subscriber
                // is still holding before the authoritative end event, so a
                // coalescing consumer never sees a stale final view.
                runner.flush_throttled(ext::EVENT_MESSAGE_UPDATE).await;
                if let Some(replacement) = runner.emit_message_end(message).await {
                    // Extension-replaced messages re-enter state before
                    // persistence (agent-session.ts:752-765).
                    let mut messages = self.inner.agent.state().messages;
                    if let Some(slot) = messages.iter_mut().rev().find(|m| *m == message) {
                        *slot = replacement.clone();
                        self.inner.agent.set_messages(messages);
                    }
                    return Some(replacement);
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
                parent_tool_call_id,
            } => {
                if runner.has_handlers("tool_execution_start") {
                    let payload = serde_json::to_value(ext::ToolExecutionStartEvent {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        args: args.clone(),
                        parent_tool_call_id: parent_tool_call_id.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("tool_execution_start", payload).await;
                }
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result,
                parent_tool_call_id,
            } => {
                if runner.has_handlers("tool_execution_update") {
                    let payload = serde_json::to_value(ext::ToolExecutionUpdateEvent {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        args: args.clone(),
                        partial_result: partial_result.clone(),
                        parent_tool_call_id: parent_tool_call_id.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("tool_execution_update", payload).await;
                }
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
                duration_ms,
                parent_tool_call_id,
            } => {
                if runner.has_handlers("tool_execution_end") {
                    let payload = serde_json::to_value(ext::ToolExecutionEndEvent {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        result: result.clone(),
                        is_error: *is_error,
                        duration_ms: *duration_ms,
                        parent_tool_call_id: parent_tool_call_id.clone(),
                    })
                    .unwrap_or_else(|_| serde_json::json!({}));
                    runner.emit_event("tool_execution_end", payload).await;
                }
            }
        }
        None
    }

    /// `subscribe` (agent-session.ts:800-810).
    pub fn subscribe(&self, listener: AgentSessionEventListener) -> Box<dyn FnOnce() + Send> {
        let id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.listeners).push((id, listener));
        let inner = self.inner.clone();
        Box::new(move || {
            lock(&inner.listeners).retain(|(listener_id, _)| *listener_id != id);
        })
    }

    /// `dispose` (agent-session.ts:837-854).
    pub fn dispose(&self) {
        // `this._cacheWarmer.onWarmed = undefined; this._cacheWarmer.cancel()`
        // (agent-session.ts:933-934, #9668).
        if let Some(cache_warmer) = &self.inner.cache_warmer {
            cache_warmer.set_on_warmed(None);
            cache_warmer.cancel();
        }
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        self.abort_bash();
        self.inner.agent.abort();
        // Unsubscribe before the aborted run's tail events (aborted
        // `message_end`, retry/compaction triggers) can still reach this
        // session's persistence (agent-session.ts:851 `_disconnectFromAgent`).
        self.disconnect_from_agent();
        // Detach the extension error listener (T15 W3): it lives in the
        // host's runner core, and RPC-mode listeners capture the stdout
        // sender — leaving it subscribed cycles session ↔ host ↔ output and
        // the process never reaches exit.
        if let Some(unsubscribe) = lock(&self.inner.extension_error_unsubscriber).take() {
            unsubscribe();
        }
        lock(&self.inner.extension_error_listener).take();
        // Drop the UI bridge for the same reason (T15 W4: the RPC bridge
        // holds the stdout sender; the interactive bridge holds the UI).
        if let Some(host) = crate::core::extension_host_adapter::host_of_runner(&self.runner()) {
            host.clear_ui();
        }
        self.runner().invalidate(
            "This extension ctx is stale after session replacement or reload. Do not use a captured rpi or command ctx after ctx.newSession(), ctx.fork(), ctx.switchSession(), or ctx.reload(). For newSession, fork, and switchSession, move post-replacement work into withSession and use the ctx passed to withSession. For reload, do not use the old ctx after await ctx.reload().",
        );
        lock(&self.inner.listeners).clear();
        if let Err(error) =
            rpi_ai::session_resources::cleanup_session_resources(Some(&self.session_id()))
        {
            tracing::warn!(error = %error, "Failed to clean up session resources");
        }
    }

    // ==================================================================
    // Read-only state access
    // ==================================================================

    pub fn agent(&self) -> &Arc<Agent> {
        &self.inner.agent
    }

    pub fn session_manager(&self) -> Arc<Mutex<SessionManager>> {
        self.inner.session_manager.clone()
    }

    /// Settings access (upstream `session.settingsManager`): the settings
    /// manager is owned by the resource loader (T09 ownership model).
    pub fn settings_manager<R>(&self, f: impl FnOnce(&mut SettingsManager) -> R) -> R {
        let mut loader = lock(&self.inner.resource_loader);
        f(loader.settings_manager_mut())
    }

    pub fn resource_loader(&self) -> Arc<Mutex<DefaultResourceLoader>> {
        self.inner.resource_loader.clone()
    }

    pub fn model_runtime(&self) -> &Arc<ModelRuntime> {
        &self.inner.model_runtime
    }

    pub fn cwd(&self) -> &str {
        &self.inner.cwd
    }

    /// `get model` (agent-session.ts:866-868).
    pub fn model(&self) -> Option<Model> {
        // V110-07: read the model without the `Agent::state` snapshot, which
        // deep-copies the whole transcript; the footer reads this on every
        // frame for its cache key (O(history) per frame otherwise).
        model_or_none(&self.inner.agent.model())
    }

    /// `get routedModel` (agent-session.ts:1422-1427): the physical model and
    /// thinking level of the latest successful response, when the selection
    /// is virtual. Failed, aborted, and failed-routing responses are skipped;
    /// the lookup only succeeds for a registered physical chat model.
    pub fn routed_model(&self) -> Option<RoutedModel> {
        let model = self.model()?;
        if !crate::core::virtual_models::is_virtual_model(&model) {
            return None;
        }
        let state_messages = self.inner.agent.state().messages;
        let latest = crate::core::virtual_models::find_latest_agent_response(&state_messages)?;
        let physical = self
            .inner
            .model_runtime
            .get_physical_model(&latest.provider, &latest.model)?;
        Some(RoutedModel {
            model: physical,
            thinking_level: latest.thinking_level,
        })
    }

    /// `get thinkingLevel` (agent-session.ts:871-873).
    pub fn thinking_level(&self) -> ThinkingLevel {
        self.inner.agent.state().thinking_level
    }

    /// `get isStreaming` (agent-session.ts:876-878).
    pub fn is_streaming(&self) -> bool {
        self.inner.is_agent_run_active.load(Ordering::SeqCst)
    }

    /// `get isIdle` (agent-session.ts:881-883 @ 9841914, bea67d90d/#8920):
    /// no active agent run AND no compaction/branch-summary in flight —
    /// `waitForIdle` therefore also covers an in-flight manual compaction.
    pub fn is_idle(&self) -> bool {
        !self.is_streaming() && !self.is_compacting()
    }

    /// Whether the current (or last) run was requested to abort
    /// (`_agentRunAbortRequested`, agent-session.ts:1078): read at
    /// `agent_settled` emission time by the interactive program-status
    /// reporter (V17-05). The ABI payload field `agent_settled.aborted` is
    /// opened in V17-06.
    pub fn is_abort_requested(&self) -> bool {
        self.inner.agent_run_abort_requested.load(Ordering::SeqCst)
    }

    /// `get systemPrompt` (agent-session.ts:980-983 @ #9548): the current
    /// effective system prompt, including changes not yet sent to the model
    /// (`run` options when set, else base).
    pub fn system_prompt(&self) -> String {
        let run = lock(&self.inner.run_system_prompt_options).clone();
        let base = lock(&self.inner.base_system_prompt_options).clone();
        let mut options = run.unwrap_or(base);
        // The model may have changed since the options were built; the
        // `<model>` section always names the model the next request goes to.
        options.model = self.prompt_model();
        build_system_prompt(&options)
    }

    /// `_promptModel` (agent-session.ts:1589-1592 @ 23b38e60): the model
    /// section's identity, always the model the next request goes to.
    fn prompt_model(&self) -> Option<crate::core::system_prompt::SystemPromptModel> {
        let model = self.model()?;
        Some(crate::core::system_prompt::SystemPromptModel {
            id: model.id,
            name: model.name,
            provider: model.provider,
        })
    }

    /// `get retryAttempt` (agent-session.ts:891-893).
    pub fn retry_attempt(&self) -> u32 {
        *lock(&self.inner.retry_attempt)
    }

    fn set_retry_attempt(&self, attempt: u32) {
        *lock(&self.inner.retry_attempt) = attempt;
    }

    /// `getActiveToolNames` (agent-session.ts:899-901).
    pub fn get_active_tool_names(&self) -> Vec<String> {
        self.inner
            .agent
            .state()
            .tools
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    /// `get isCompacting` (agent-session.ts:944-950) — true while a manual
    /// or auto compaction/summary holds the runner.
    /// `get isCompacting` (agent-session.ts:989-995 @ 9841914): compaction
    /// (manual or auto, via the runner mutex) or branch summarization in
    /// flight.
    pub fn is_compacting(&self) -> bool {
        self.inner.compaction.try_lock().is_err()
            || lock(&self.inner.branch_summary_abort).is_some()
    }

    /// `get messages` (agent-session.ts:953-955).
    pub fn messages(&self) -> Vec<AgentMessage> {
        self.inner.agent.state().messages
    }

    /// `state.messages.length > 0` (interactive-mode.ts:993) without cloning
    /// the history.
    pub fn has_messages(&self) -> bool {
        !self.inner.agent.state().messages.is_empty()
    }

    pub fn steering_mode(&self) -> QueueMode {
        self.inner.agent.steering_mode()
    }

    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner.agent.follow_up_mode()
    }

    pub fn session_file(&self) -> Option<PathBuf> {
        lock(&self.inner.session_manager)
            .get_session_file()
            .map(|p| p.to_path_buf())
    }

    pub fn session_id(&self) -> String {
        lock(&self.inner.session_manager)
            .get_session_id()
            .to_owned()
    }

    pub fn session_name(&self) -> Option<String> {
        lock(&self.inner.session_manager).get_session_name()
    }

    pub fn scoped_models(&self) -> Vec<ScopedModel> {
        lock(&self.inner.scoped_models).clone()
    }

    /// `setScopedModels` (agent-session.ts:988-990).
    pub fn set_scoped_models(&self, scoped_models: Vec<ScopedModel>) {
        *lock(&self.inner.scoped_models) = scoped_models;
    }

    /// `get promptTemplates` (agent-session.ts:993-995).
    pub fn prompt_templates(&self) -> Vec<crate::core::prompt_templates::PromptTemplate> {
        lock(&self.inner.resource_loader)
            .resources()
            .prompts
            .clone()
    }

    // ==================================================================
    // Tool registry & system prompt
    // ==================================================================

    /// `_isAllowedTool` (agent-session.ts:1517-1526 @ 04b97ef00): whether
    /// `--tools` and `--exclude-tools` keep the tool registered. MCP tools
    /// stay registered unless the allowlist filters them (see
    /// `allowlist_filters_mcp`).
    fn is_allowed_tool(&self, name: &str) -> bool {
        if self
            .inner
            .excluded_tool_names
            .as_ref()
            .is_some_and(|excluded| excluded.matches(name))
        {
            return false;
        }
        if self
            .inner
            .allowed_tool_names
            .as_ref()
            .is_none_or(|allowed| allowed.matches(name))
        {
            return true;
        }
        !self.inner.allowlist_filters_mcp && crate::core::tool_names::is_mcp_tool_name(name)
    }

    /// `_isActivatable` (agent-session.ts:1533-1545 @ 04b97ef00): whether
    /// the tool may be active, which declares it to the model. MCP tools the
    /// allowlist keeps without matching them are only for codemode and
    /// tool search: they may be declared only when `tool_search` can load
    /// them (non-`direct` exposure and `tool_search` registered). This also
    /// applies to tools restored from the transcript or set by extensions.
    /// Takes the already-locked definition/registry guards to stay
    /// re-entrant with `apply_tool_loadout`.
    fn is_activatable(
        definitions: &OrderedMap<ToolDefinitionEntry>,
        registry: &OrderedMap<Arc<dyn AgentTool>>,
        allowed: Option<&crate::core::tool_names::ToolNameMatcher>,
        name: &str,
    ) -> bool {
        if allowed.is_none_or(|allowed| allowed.matches(name))
            || !crate::core::tool_names::is_mcp_tool_name(name)
        {
            return true;
        }
        let exposure = definitions
            .get(name)
            .map(|entry| entry.exposure)
            .unwrap_or(ext::ToolExposure::Direct);
        exposure != ext::ToolExposure::Direct && registry.contains_key("tool_search")
    }

    /// `_buildRuntime` tool half (agent-session.ts:2547-2599 →
    /// `_refreshToolRegistry` with the initial active set and
    /// `includeAllExtensionTools: true`, agent-session.ts:394-400).
    fn build_tool_runtime(&self, initial_active_tool_names: Option<Vec<String>>) {
        let default_active: Vec<String> = match initial_active_tool_names {
            Some(names) => names,
            None => ["read", "bash", "edit", "write"]
                .map(str::to_owned)
                .to_vec(),
        };
        self.refresh_tool_registry(RefreshToolRegistryOptions {
            active_tool_names: Some(default_active),
            include_all_extension_tools: true,
        });
    }
    /// `_normalizePromptSnippet` (agent-session.ts:997-1004).
    fn normalize_prompt_snippet(text: Option<&str>) -> Option<String> {
        let text = text?;
        let mut one_line = String::with_capacity(text.len());
        let mut pending_space = false;
        for ch in text.chars() {
            if ch.is_whitespace() {
                pending_space = true;
            } else {
                if pending_space && !one_line.is_empty() {
                    one_line.push(' ');
                }
                one_line.push(ch);
                pending_space = false;
            }
        }
        let trimmed = one_line.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    /// `_normalizePromptGuidelines` (agent-session.ts:1006-1017).
    fn normalize_prompt_guidelines(guidelines: Option<&[String]>) -> Vec<String> {
        let mut unique: Vec<String> = Vec::new();
        for guideline in guidelines.unwrap_or(&[]) {
            let normalized = guideline.trim();
            if !normalized.is_empty() && !unique.iter().any(|g| g == normalized) {
                unique.push(normalized.to_owned());
            }
        }
        unique
    }

    fn synthetic_tool_source_info(path: &str, source: &str) -> crate::core::skills::SourceInfo {
        crate::core::skills::SourceInfo {
            path: PathBuf::from(path),
            source: source.to_owned(),
            scope: crate::core::skills::SourceScope::Temporary,
            origin: crate::core::skills::SourceOrigin::TopLevel,
            base_dir: None,
            changelog_path: None,
        }
    }

    /// Build fresh built-in tool executables with settings-derived options
    /// (agent-session.ts:2552-2564).
    fn build_builtin_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let ctx = crate::tools::ToolContext {
            cwd: PathBuf::from(&self.inner.cwd),
            session_env: Some(self.inner.session_env_cell.clone()),
            // V16-04 FR-H: the read tool resolves the per-model image resize
            // profile (`ctx?.model` upstream) through this live accessor; the
            // agent state is the single model authority.
            current_model: {
                let agent = self.inner.agent.clone();
                Some(Arc::new(move || model_or_none(&agent.state().model))
                    as Arc<dyn Fn() -> Option<Model> + Send + Sync>)
            },
        };
        let tool_options = {
            let loader = lock(&self.inner.resource_loader);
            let settings = loader.settings_manager();
            crate::tools::BuiltinToolOptions {
                auto_resize_images: Some(settings.get_image_auto_resize()),
                shell_command_prefix: settings.get_shell_command_prefix(),
                shell_path: settings.get_shell_path(),
                shell_tracker: Some(self.inner.shell_tracker.clone()),
            }
        };
        crate::tools::create_builtin_tools(
            &ctx,
            &ALL_BUILTIN_TOOL_NAMES.map(str::to_owned),
            &tool_options,
        )
    }

    /// `_refreshToolRegistry` (agent-session.ts:2454-2545): full rebuild of
    /// the executable registry + definition metadata (built-in → extension →
    /// SDK custom, later `Map.set` wins per name), then the active-set
    /// computation and system-prompt rebuild.
    fn refresh_tool_registry(&self, options: RefreshToolRegistryOptions) {
        self.sync_session_env();
        // Tools that were already activated on registration. A tool whose
        // exposure changes to `direct`/`model-only` (for example from
        // `hidden`) is activated like a new tool (agent-session.ts:3449-3452).
        let previous_activated_on_registration: HashSet<String> = {
            let definitions = lock(&self.inner.tool_definitions);
            definitions
                .keys()
                .filter(|name| Self::is_activated_on_registration(&definitions, name))
                .cloned()
                .collect()
        };
        let previous_active_tool_names = self.get_active_tool_names();

        let mut definitions: OrderedMap<ToolDefinitionEntry> = OrderedMap::default();
        let mut registry: OrderedMap<Arc<dyn AgentTool>> = OrderedMap::default();

        for tool in self.build_builtin_tools() {
            if !self.is_allowed_tool(tool.name()) {
                continue;
            }
            let name = tool.name().to_owned();
            definitions.insert(
                name.clone(),
                ToolDefinitionEntry {
                    description: tool.description().to_owned(),
                    parameters: tool.parameters().clone(),
                    prompt_snippet: Self::normalize_prompt_snippet(builtin_tool_snippet(&name)),
                    prompt_guidelines: Self::normalize_prompt_guidelines(Some(
                        &builtin_tool_guidelines(&name)
                            .iter()
                            .map(|g| (*g).to_owned())
                            .collect::<Vec<_>>(),
                    )),
                    source_info: Self::synthetic_tool_source_info(
                        &format!("<builtin:{name}>"),
                        "builtin",
                    ),
                    exposure: ext::ToolExposure::Direct,
                    namespace: None,
                    annotations: None,
                    output_schema: tool.output_schema().cloned(),
                    default_active: None,
                    prepare_loadout: None,
                    reaches_tools: None,
                },
            );
            registry.insert(name, tool);
        }
        // Extension tools (override built-ins by name, agent-session.ts:2514-2517).
        let extension_entries = self.runner().extension_tool_entries();
        let wrapped_extension_names: Vec<String> = extension_entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        for entry in extension_entries {
            if !self.is_allowed_tool(&entry.name) {
                continue;
            }
            definitions.insert(
                entry.name.clone(),
                ToolDefinitionEntry {
                    description: entry.description,
                    parameters: entry.parameters,
                    prompt_snippet: Self::normalize_prompt_snippet(entry.prompt_snippet.as_deref()),
                    prompt_guidelines: Self::normalize_prompt_guidelines(
                        entry.prompt_guidelines.as_deref(),
                    ),
                    source_info: entry.source_info,
                    exposure: entry.exposure,
                    namespace: entry.namespace,
                    annotations: entry.annotations,
                    output_schema: entry.output_schema,
                    default_active: entry.default_active,
                    prepare_loadout: entry.prepare_loadout,
                    reaches_tools: entry.reaches_tools,
                },
            );
            registry.insert(entry.name.clone(), entry.tool);
        }
        // SDK custom tools (agent-session.ts:2465-2468).
        for tool in &self.inner.custom_tools {
            if !self.is_allowed_tool(tool.name()) {
                continue;
            }
            let tool = tool.clone();
            let name = tool.name().to_owned();
            definitions.insert(
                name.clone(),
                ToolDefinitionEntry {
                    description: tool.description().to_owned(),
                    parameters: tool.parameters().clone(),
                    prompt_snippet: None,
                    prompt_guidelines: Vec::new(),
                    source_info: Self::synthetic_tool_source_info(&format!("<sdk:{name}>"), "sdk"),
                    exposure: ext::ToolExposure::Direct,
                    namespace: None,
                    annotations: None,
                    output_schema: tool.output_schema().cloned(),
                    default_active: None,
                    prepare_loadout: None,
                    reaches_tools: None,
                },
            );
            registry.insert(name, tool);
        }

        // V16-14: session-scoped exposure overrides win over the registered
        // definitions and are re-applied on every rebuild (setToolExposures).
        {
            let overrides = lock(&self.inner.tool_exposure_overrides);
            for (name, exposure) in overrides.iter() {
                if let Some(entry) = definitions.get(name) {
                    let mut entry = entry.clone();
                    entry.exposure = *exposure;
                    definitions.insert(name.clone(), entry);
                }
            }
        }

        let registry_names: Vec<String> = registry.keys().cloned().collect();
        *lock(&self.inner.tool_definitions) = definitions;
        *lock(&self.inner.tool_registry) = registry;

        // Active-set computation (agent-session.ts:3519-3546). Names may be
        // non-declarable when explicitly activated (a `codemode` tool named
        // in `--tools`/`defaultTools` is declared to the model); `hidden` is
        // always filtered by `_applyToolLoadout`.
        let definitions_snapshot = lock(&self.inner.tool_definitions).clone();
        let mut next_active: Vec<String> = options
            .active_tool_names
            .clone()
            .unwrap_or(previous_active_tool_names)
            .into_iter()
            .filter(|name| self.is_allowed_tool(name))
            .collect();
        if let Some(allowed) = self.inner.allowed_tool_names.as_ref() {
            // Naming or matching a tool activates it even when it is not
            // active by default. MCP tools kept registered without being
            // named stay inactive (agent-session.ts:3556-3563).
            for name in &registry_names {
                if allowed.matches(name) && Self::is_declarable(&definitions_snapshot, name) {
                    next_active.push(name.clone());
                }
            }
        } else if options.include_all_extension_tools {
            // `wrappedExtensionTools` = extension + SDK custom tools
            // (built-ins are never auto-activated here).
            for name in &wrapped_extension_names {
                if Self::is_activated_on_registration(&definitions_snapshot, name) {
                    next_active.push(name.clone());
                }
            }
            // SDK custom tools are always `direct` and active by default.
            for tool in &self.inner.custom_tools {
                let name = tool.name();
                if self.is_allowed_tool(name) && !wrapped_extension_names.iter().any(|n| n == name)
                {
                    next_active.push(name.to_owned());
                }
            }
        } else if options.active_tool_names.is_none() {
            // Pending tools that are registered now become active
            // (agent-session.ts:3534-3539), except names the branch
            // explicitly removed (bd3c9b823).
            let pending = lock(&self.inner.pending_tool_names).clone();
            let suppressed = lock(&self.inner.suppressed_tool_names).clone();
            for name in &registry_names {
                if suppressed.contains(name) {
                    continue;
                }
                if pending.contains(name)
                    || (!previous_activated_on_registration.contains(name)
                        && Self::is_activated_on_registration(&definitions_snapshot, name))
                {
                    next_active.push(name.clone());
                }
            }
            // A pending name that finally registered no longer needs the
            // pending slot.
            lock(&self.inner.pending_tool_names).retain(|name| !registry_names.contains(name));
        }
        // Upstream `[...new Set(names)]`: dedup keeping first-occurrence
        // order (agent-session.ts:2544) — no sorting.
        let mut seen: HashSet<String> = HashSet::new();
        next_active.retain(|name| seen.insert(name.clone()));
        self.apply_active_tool_names(next_active);
    }

    /// `_isDeclarable` (agent-session.ts:3548-3551): whether activating the
    /// tool declares it to the model.
    fn is_declarable(definitions: &OrderedMap<ToolDefinitionEntry>, name: &str) -> bool {
        matches!(
            definitions.get(name).map(|entry| entry.exposure),
            Some(ext::ToolExposure::Direct | ext::ToolExposure::ModelOnly)
        )
    }

    /// `_isActivatedOnRegistration` (agent-session.ts:3554-3557): whether
    /// registering the tool activates it, which declares it to the model.
    fn is_activated_on_registration(
        definitions: &OrderedMap<ToolDefinitionEntry>,
        name: &str,
    ) -> bool {
        Self::is_declarable(definitions, name)
            && !matches!(
                definitions.get(name).and_then(|entry| entry.default_active),
                Some(false)
            )
    }

    /// `_getCallableTools` (agent-session.ts:1515-1524 @ b4afdddf): the
    /// active `direct` tools plus every registered `codemode`/`deferred`
    /// tool. `hidden` and `model-only` tools are not callable through
    /// `ctx.executeTool()`.
    fn callable_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let active: HashSet<String> = self.get_active_tool_names().into_iter().collect();
        let definitions = lock(&self.inner.tool_definitions);
        let registry = lock(&self.inner.tool_registry);
        registry
            .keys()
            .filter(|name| {
                let exposure = definitions
                    .get(name)
                    .map(|entry| entry.exposure)
                    .unwrap_or(ext::ToolExposure::Direct);
                matches!(
                    exposure,
                    ext::ToolExposure::Codemode | ext::ToolExposure::Deferred
                ) || (exposure == ext::ToolExposure::Direct && active.contains(*name))
            })
            .filter_map(|name| registry.get(name).cloned())
            .collect()
    }

    /// `getCallableToolNames` (agent-session.ts:1458-1460).
    pub fn get_callable_tool_names(&self) -> Vec<String> {
        self.callable_tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect()
    }

    /// Install the nested-call summary lookup on the shared agent
    /// (`_handleAgentEvent`'s `takeRecord`, agent-session.ts:1074-1086 @
    /// b4afdddf; V16-06 FR-E). The loop calls it for each finished
    /// model-issued tool call.
    fn install_nested_call_summary(&self) {
        let weak = Arc::downgrade(&self.inner);
        self.inner
            .agent
            .set_nested_call_summary(Some(Arc::new(move |tool_call_id: &str| {
                let inner = weak.upgrade()?;
                let runner = lock(&inner.nested_tool_calls).clone();
                let runner = runner?;
                runner.take_record(tool_call_id)
            })));
    }

    /// The session's nested-call runner, created on first use
    /// (`_executeNestedToolCall`'s lazy `_nestedToolCalls`, agent-session.ts:708-735).
    pub fn nested_call_runner(&self) -> Arc<NestedCallRunner> {
        let mut slot = lock(&self.inner.nested_tool_calls);
        if let Some(runner) = slot.as_ref() {
            return runner.clone();
        }
        let runner = Arc::new(NestedCallRunner::new(Arc::new(SessionNestedHost {
            session: self.downgrade(),
        })));
        *slot = Some(runner.clone());
        runner
    }

    /// `_executeNestedToolCall` (agent-session.ts:702-735 @ b4afdddf): run
    /// a call a tool made through `ctx.executeTool()` against the callable
    /// tools, through the same pipeline and hooks as model-issued calls.
    pub async fn execute_nested_tool_call(
        &self,
        parent_tool_call_id: &str,
        name: &str,
        args: Value,
        options: NestedToolCallOptions,
    ) -> Result<rpi_agent::agent_loop::AgentToolCallOutcome, rpi_agent::AgentError> {
        let runner = self.nested_call_runner();
        runner
            .execute(parent_tool_call_id, name, args, options)
            .await
    }

    /// Clear the nested-call scopes at `agent_end` (`_nestedToolCalls.clear()`,
    /// agent-session.ts:1085).
    fn clear_nested_tool_calls(&self) {
        let runner = lock(&self.inner.nested_tool_calls).clone();
        if let Some(runner) = runner {
            runner.clear();
        }
    }

    /// Refresh the shared `RPI_*` session env cell (requirements §3.3: bash
    /// resolves the tools' env per command spawn; model switches take effect immediately).
    fn sync_session_env(&self) {
        let model = self.model();
        let mut cell = self
            .inner
            .session_env_cell
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cell.session_id = self.session_id();
        cell.session_file = self.session_file();
        cell.provider = model.as_ref().map(|m| m.provider.clone());
        cell.model = model.as_ref().map(|m| m.id.clone());
        cell.reasoning_level = Some(thinking_level_str(self.thinking_level()).to_owned());
    }

    /// `refreshTools` action target (`_refreshToolRegistry()` no-options
    /// call, agent-session.ts:2395): re-reads the extension runner's
    /// registered tools, so `registerTool` at runtime takes effect.
    pub fn refresh_extension_tools(&self) {
        self.refresh_tool_registry(RefreshToolRegistryOptions::default());
    }

    /// `setToolExposures` (V16-14, rpi-own additive): apply session-scoped
    /// exposure overrides for the named tools; unknown names are ignored.
    /// The override layer re-applies after every registry rebuild, so it
    /// survives register/unregister/reload. Returns the applied names in
    /// input order (deduplicated). One registry rebuild per non-empty call.
    pub fn set_tool_exposures(&self, exposures: &[(String, ext::ToolExposure)]) -> Vec<String> {
        let applied: Vec<String> = {
            let definitions = lock(&self.inner.tool_definitions);
            let mut overrides = lock(&self.inner.tool_exposure_overrides);
            let mut applied: Vec<String> = Vec::new();
            for (name, exposure) in exposures {
                if !definitions.contains_key(name) {
                    continue;
                }
                overrides.insert(name.clone(), *exposure);
                if !applied.contains(name) {
                    applied.push(name.clone());
                }
            }
            applied
        };
        if !applied.is_empty() {
            self.refresh_tool_registry(RefreshToolRegistryOptions::default());
        }
        applied
    }

    /// `clearToolExposures` (V16-14, rpi-own additive): drop the exposure
    /// overrides for the named tools and rebuild once so each tool returns
    /// to its registered (natural) exposure. Returns the cleared names in
    /// input order (deduplicated); unknown/non-overridden names are ignored.
    pub fn clear_tool_exposures(&self, names: &[String]) -> Vec<String> {
        let cleared: Vec<String> = {
            let mut overrides = lock(&self.inner.tool_exposure_overrides);
            let mut cleared: Vec<String> = Vec::new();
            for name in names {
                if overrides.remove(name).is_some() && !cleared.contains(name) {
                    cleared.push(name.clone());
                }
            }
            cleared
        };
        if !cleared.is_empty() {
            self.refresh_tool_registry(RefreshToolRegistryOptions::default());
        }
        cleared
    }

    /// `getAllTools` (agent-session.ts:1465-1476; `ToolInfo` =
    /// core/extensions/types.ts:2067) — `ToolInfo[]` JSON.
    pub fn get_all_tools(&self) -> Vec<serde_json::Value> {
        let definitions = lock(&self.inner.tool_definitions);
        definitions
            .keys()
            .filter_map(|name| {
                definitions
                    .get(name)
                    .map(|entry| Self::tool_info_json(name, entry))
            })
            .collect()
    }

    /// `getToolDefinition` (agent-session.ts:1478 @ b4afdddf): the
    /// `ToolInfo` JSON for one registered tool, or `None`.
    pub fn get_tool_definition(&self, name: &str) -> Option<serde_json::Value> {
        let definitions = lock(&self.inner.tool_definitions);
        definitions
            .get(name)
            .map(|entry| Self::tool_info_json(name, entry))
    }

    /// `ToolInfo` shape (agent-session.ts:1465-1476 @ b4afdddf; `ToolInfo` =
    /// core/extensions/types.ts:2067): name,
    /// description, parameters, promptGuidelines, exposure, namespace,
    /// annotations, sourceInfo.
    fn tool_info_json(name: &str, entry: &ToolDefinitionEntry) -> serde_json::Value {
        let mut info = serde_json::json!({
            "name": name,
            "description": entry.description,
            "parameters": entry.parameters,
            "outputSchema": entry.output_schema,
            "promptGuidelines": if entry.prompt_guidelines.is_empty() {
                None
            } else {
                Some(entry.prompt_guidelines.clone())
            },
            "exposure": entry.exposure,
            "namespace": entry.namespace,
            "annotations": entry.annotations,
            "sourceInfo": entry.source_info,
        });
        // Upstream `ToolInfo` carries the `reachesTools` callback. The JSON
        // boundary cannot carry a callback, so expose presence as a boolean;
        // callers use `HostActions::tool_reaches` with the actual input for
        // the word list.
        if entry.reaches_tools.is_some()
            && let Some(object) = info.as_object_mut()
        {
            object.insert("reachesTools".to_owned(), serde_json::Value::Bool(true));
        }
        info
    }

    /// `getCommands` (agent-session.ts:2332-2355): extension commands (with
    /// `:N` invocation names) → prompt templates → skills.
    pub fn get_commands_info(&self) -> Vec<serde_json::Value> {
        let mut commands: Vec<serde_json::Value> = Vec::new();
        for command in self.runner().registered_commands() {
            commands.push(serde_json::json!({
                "name": command.invocation_name,
                "description": command.description,
                "source": "extension",
                "sourceInfo": command.source_info,
            }));
        }
        let (agent_dir, skills) = {
            let loader = lock(&self.inner.resource_loader);
            (
                loader.agent_dir().to_path_buf(),
                loader.resources().skills.clone(),
            )
        };
        let cwd = PathBuf::from(&self.inner.cwd);
        for template in self.prompt_templates() {
            commands.push(serde_json::json!({
                "name": template.name,
                "description": template.description,
                "source": "prompt",
                "sourceInfo": crate::modes::rpc::prompt_template_source_info(&template, &agent_dir, &cwd),
            }));
        }
        for skill in skills {
            commands.push(serde_json::json!({
                "name": format!("skill:{}", skill.name),
                "description": skill.description,
                "source": "skill",
                "sourceInfo": skill.source_info,
            }));
        }
        commands
    }

    /// Evaluate a tool's `reachesTools(input)` declaration (native
    /// extensions; built-ins declare it too). `None` when the tool is
    /// unknown or has no declaration.
    pub fn tool_reaches(&self, name: &str, input: Value) -> Option<Value> {
        let definitions = lock(&self.inner.tool_definitions);
        definitions
            .get(name)
            .and_then(|entry| entry.reaches_tools.as_ref())
            .map(|reaches| reaches(&input))
    }

    /// The restored/reloaded tool names that are not registered yet (MCP
    /// tools of servers still connecting); they become active when they
    /// register. Read-only diagnostics companion of
    /// [`Self::set_active_tools_by_name`]'s bookkeeping.
    #[doc(hidden)]
    pub fn pending_tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = lock(&self.inner.pending_tool_names)
            .iter()
            .cloned()
            .collect();
        names.sort();
        names
    }

    /// `setActiveToolsByName` (agent-session.ts:1488-1496 @ b4afdddf).
    /// A user/API call replaces the restored loadout, so any pending/suppressed
    /// state from the transcript restore no longer applies.
    pub fn set_active_tools_by_name(&self, tool_names: Vec<String>) {
        // Upstream keeps restored pending names when the new loadout only
        // adds tools, and also when it only deactivates tools outside the
        // restored loadout (#11996, agent-session.ts:1612-1617 @ fb0fe823):
        // an extension that registers a loader tool and hides it at
        // `session_start` (pi-web-access, pi-subagents in `toolActivation:
        // "auto"`) must not drop the MCP tools `tool_search` loaded before
        // a resume or `/reload`. Deactivating a tool OF the restored
        // loadout replaces it and clears the pending tools. Explicitly
        // activating a previously suppressed name lifts that suppression.
        let previous = self.get_active_tool_names();
        let mut restored = lock(&self.inner.restored_tool_names);
        let replaces_restored = previous
            .iter()
            .any(|name| !tool_names.contains(name) && restored.contains(name));
        restored.clear();
        drop(restored);
        if replaces_restored {
            lock(&self.inner.pending_tool_names).clear();
        }
        lock(&self.inner.suppressed_tool_names).retain(|name| !tool_names.contains(name));
        self.apply_active_tool_names(tool_names);
    }

    /// Apply one active set without touching the restore bookkeeping (the
    /// internal refresh path and the restore itself use this).
    fn apply_active_tool_names(&self, tool_names: Vec<String>) {
        let tools = self.apply_tool_loadout(tool_names);
        let valid_names: Vec<String> = tools.iter().map(|tool| tool.name().to_owned()).collect();
        self.inner.agent.set_tools(tools);

        // #9548: rebuilding only refreshes the base options — the live
        // prompt rides the transcript's system messages.
        self.rebuild_system_prompt(&valid_names);
    }

    /// `_applyToolLoadout` (agent-session.ts:1528-1569 @ b4afdddf): the
    /// active tools are the registered, non-hidden ones; active tools with a
    /// `prepareLoadout` hook can replace declared descriptions and hide
    /// declarations from requests (the hidden projection lives on the agent
    /// transform chain).
    fn apply_tool_loadout(&self, tool_names: Vec<String>) -> Vec<Arc<dyn AgentTool>> {
        let requested: HashSet<String> = tool_names.iter().cloned().collect();
        let mut ordered_names = self
            .get_active_tool_names()
            .into_iter()
            .filter(|name| requested.contains(name))
            .collect::<Vec<_>>();
        let mut seen: HashSet<String> = ordered_names.iter().cloned().collect();
        ordered_names.extend(
            tool_names
                .into_iter()
                .filter(|name| seen.insert(name.clone())),
        );
        let (tools, loadout, hooks) = {
            let definitions = lock(&self.inner.tool_definitions);
            let registry = lock(&self.inner.tool_registry);
            let mut tools: Vec<Arc<dyn AgentTool>> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for name in ordered_names {
                if !seen.insert(name.clone()) {
                    continue;
                }
                let Some(entry) = definitions.get(&name) else {
                    continue;
                };
                // `hidden` tools are unreachable even when named.
                if entry.exposure == ext::ToolExposure::Hidden {
                    continue;
                }
                // `_isActivatable` (agent-session.ts:1533-1545): MCP tools
                // the allowlist keeps without matching them may be declared
                // only when tool_search can load them.
                if !Self::is_activatable(
                    &definitions,
                    &registry,
                    self.inner.allowed_tool_names.as_ref(),
                    &name,
                ) {
                    continue;
                }
                if let Some(tool) = registry.get(&name) {
                    tools.push(tool.clone());
                }
            }

            let entry_of = |name: &str| -> Option<ext::ToolLoadoutEntry> {
                let description = definitions
                    .get(name)
                    .map(|entry| entry.description.clone())
                    .or_else(|| registry.get(name).map(|tool| tool.description().to_owned()))?;
                let parameters = definitions
                    .get(name)
                    .map(|entry| entry.parameters.clone())
                    .or_else(|| registry.get(name).map(|tool| tool.parameters().clone()))?;
                Some(ext::ToolLoadoutEntry {
                    name: name.to_owned(),
                    description,
                    parameters,
                    output_schema: definitions
                        .get(name)
                        .and_then(|entry| entry.output_schema.clone()),
                })
            };

            let declared: Vec<ext::ToolLoadoutEntry> = tools
                .iter()
                .filter_map(|tool| entry_of(tool.name()))
                .collect();
            let active: HashSet<String> = tools.iter().map(|tool| tool.name().to_owned()).collect();
            let exposure_of = |name: &str| {
                definitions
                    .get(name)
                    .map(|entry| entry.exposure)
                    .unwrap_or(ext::ToolExposure::Direct)
            };
            let callable: Vec<ext::ToolLoadoutEntry> = registry
                .keys()
                .filter(|name| {
                    let exposure = exposure_of(name);
                    matches!(
                        exposure,
                        ext::ToolExposure::Codemode | ext::ToolExposure::Deferred
                    ) || (exposure == ext::ToolExposure::Direct && active.contains(*name))
                })
                .filter_map(|name| entry_of(name))
                .collect();
            let registered: Vec<ext::ToolLoadoutEntry> =
                registry.keys().filter_map(|name| entry_of(name)).collect();
            let mut exposures = HashMap::new();
            let mut namespaces = HashMap::new();
            let mut prompt_guidelines = HashMap::new();
            for (name, entry) in definitions.iter() {
                exposures.insert(name.clone(), entry.exposure);
                if let Some(namespace) = &entry.namespace {
                    namespaces.insert(name.clone(), namespace.clone());
                }
                // `getPromptGuidelines` (#10343): codemode presents the
                // guidelines of the tools it declares so they survive the
                // hidden-declaration filter.
                if !entry.prompt_guidelines.is_empty() {
                    prompt_guidelines.insert(name.clone(), entry.prompt_guidelines.clone());
                }
            }
            let mut hooks: Vec<(String, String, ext::PrepareLoadoutFn)> = Vec::new();
            for tool in &tools {
                if let Some(entry) = definitions.get(tool.name())
                    && let Some(apply) = &entry.prepare_loadout
                {
                    hooks.push((
                        tool.name().to_owned(),
                        entry.source_info.path.to_string_lossy().into_owned(),
                        apply.clone(),
                    ));
                }
            }
            (
                tools,
                ext::ToolLoadout {
                    declared,
                    callable,
                    registered,
                    exposures,
                    namespaces,
                    prompt_guidelines,
                },
                hooks,
            )
        };

        let mut descriptions: HashMap<String, String> = HashMap::new();
        let mut hidden: HashSet<String> = HashSet::new();
        for (name, path, apply) in hooks {
            match apply(&loadout) {
                Ok(Some(changes)) => {
                    if let Some(replacements) = changes.descriptions {
                        descriptions.extend(replacements);
                    }
                    if let Some(names) = changes.hidden_declarations {
                        hidden.extend(names);
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    // `emitError({extensionPath, event: "prepare_loadout",
                    // error})` (agent-session.ts:1556-1564): the failing hook
                    // is skipped, later hooks still run.
                    tracing::warn!("prepareLoadout hook for tool {name} failed: {error}");
                    self.runner()
                        .emit_error(crate::core::extensions::ExtensionErrorInfo {
                            extension_path: path,
                            event: "prepare_loadout".to_owned(),
                            error,
                        });
                }
            }
        }
        *lock(&self.inner.hidden_declarations) = hidden;

        tools
            .into_iter()
            .map(|tool| match descriptions.get(tool.name()) {
                Some(description) if description != tool.description() => {
                    Arc::new(DescriptionOverrideTool {
                        inner: tool,
                        description: description.clone(),
                    }) as Arc<dyn AgentTool>
                }
                _ => tool,
            })
            .collect()
    }

    /// `_rebuildSystemPrompt` (agent-session.ts:1113-1137 @ #9548): rebuild
    /// the **base** prompt options from the resource loader + tool registry.
    /// Returns the built prompt text (rendered exactly as the transcript's
    /// system message replays it) for callers that display it.
    fn rebuild_system_prompt(&self, tool_names: &[String]) -> String {
        let hidden = lock(&self.inner.hidden_declarations).clone();
        let (valid, tool_snippets, tool_guidelines) = {
            let definitions = lock(&self.inner.tool_definitions);
            let valid: Vec<String> = tool_names
                .iter()
                .filter(|name| definitions.get(name).is_some())
                .cloned()
                .collect();
            // Snippets/guidelines ride the (possibly extension-overridden)
            // definitions — overrides do NOT inherit the built-in text
            // (agent-session.ts:2489-2503). Both maps cover EVERY registered
            // definition (agent-session.ts:1116 iterates the full registry,
            // :1135 takes the entire guideline map): a handler that injects
            // a registered-but-inactive tool into `selectedTools` must still
            // get its `<tools>` line / `<rules>` bullets rendered from the
            // base options. `selectedTools` stays filtered to the valid set;
            // `build_rules` re-derives lines for the CURRENT selected set on
            // every build (#9548 `toolGuidelines`). Hidden declarations are
            // filtered by the builder through `hiddenTools`, not here
            // (agent-session.ts:1658 @ b4afdddf).
            let mut tool_snippets: HashMap<String, String> = HashMap::new();
            let mut tool_guidelines: HashMap<String, Vec<String>> = HashMap::new();
            for (name, entry) in definitions.iter() {
                if let Some(snippet) = &entry.prompt_snippet {
                    tool_snippets.insert(name.clone(), snippet.clone());
                }
                if !entry.prompt_guidelines.is_empty() {
                    tool_guidelines.insert(name.clone(), entry.prompt_guidelines.clone());
                }
            }
            (valid, tool_snippets, tool_guidelines)
        };

        let loader = lock(&self.inner.resource_loader);
        let resources = loader.resources();
        let custom_prompt = resources.system_prompt.clone();
        let append_system_prompt = if resources.append_system_prompt.is_empty() {
            None
        } else {
            Some(resources.append_system_prompt.join("\n\n"))
        };
        let skills = resources.skills.clone();
        let context_files = resources.context_files.clone();
        // system-prompt.ts:46 + agent-session.ts call site: the first
        // DECLARED of ["read","bash"] picks the instruction line
        // (1d6dbf9e3, #8552). A reader that is hidden by `prepareLoadout` is
        // still reachable through another tool, so skills stay and the hint
        // names no tool (#10343).
        let skill_file_read_tool = crate::core::skills::skill_file_read_tool(&valid, &hidden);
        let skills_xml = skill_file_read_tool.and_then(|tool| {
            let xml = crate::core::skills::format_skills_for_prompt(&skills, tool);
            if xml.is_empty() { None } else { Some(xml) }
        });
        drop(loader);

        let options = BuildSystemPromptOptions {
            custom_prompt,
            force_system_prompt: None,
            selected_tools: Some(valid.clone()),
            hidden_tools: Some(hidden.iter().cloned().collect()),
            tool_snippets: Some(tool_snippets),
            tool_guidelines: Some(tool_guidelines),
            prompt_guidelines: Vec::new(),
            append_system_prompt,
            sections: None,
            model: self.prompt_model(),
            cwd: PathBuf::from(&self.inner.cwd),
            context_files,
            skills_xml,
            doc_paths: None,
        };
        let prompt = build_system_prompt(&options);
        *lock(&self.inner.base_system_prompt_options) = options;
        prompt
    }

    /// `_preparePromptAndToolLoadout` (agent-session.ts:1145-1165 @ #9548):
    /// apply a prompt and tool loadout for the next request. Sets the
    /// executable tools and returns a system message patching the prompt
    /// sections the model currently has (replayed from `messages`), or
    /// `None` when the prompt is unchanged. Tool changes are declared by
    /// the agent loop before the request.
    ///
    /// A forced prompt does not affect the transcript: the structured
    /// sections are still diffed and persisted, and the forced text is
    /// projected onto the request by
    /// [`Self::install_agent_forced_prompt_projection`].
    fn prepare_prompt_and_tool_loadout(
        &self,
        options: &mut BuildSystemPromptOptions,
        messages: Option<&[AgentMessage]>,
    ) -> Option<rpi_ai::types::SystemMessage> {
        // `options.selectedTools = this._applyToolLoadout(options.selectedTools)
        // .map(t => t.name)` (agent-session.ts:1693 @ b4afdddf): the
        // prompt's selected tools are executable through the loadout hooks
        // (description replacements + hidden declarations), and the agent
        // tools are set from the same declared list.
        let tools = self.apply_tool_loadout(options.selected_tools.clone().unwrap_or_default());
        let valid_tool_names: Vec<String> =
            tools.iter().map(|tool| tool.name().to_owned()).collect();
        self.inner.agent.set_tools(tools);
        options.selected_tools = Some(valid_tool_names);
        // `options.toolSnippets = Object.fromEntries(Object.entries(...)
        // .filter(([name]) => !this._hiddenDeclarations.has(name)))`
        // (agent-session.ts:1694-1697 @ b4afdddf) became
        // `options.hiddenTools = [...this._hiddenDeclarations]` in v1.1.0
        // (#10343): the builder filters the tool list and rules itself.
        let hidden = lock(&self.inner.hidden_declarations).clone();
        options.hidden_tools = Some(hidden.into_iter().collect());
        // The model may have changed since the options were built (`setModel`,
        // `cycleModel`, extensions): refresh the `<model>` section so the
        // incremental patch reflects the switch (agent-session.ts:1888 @
        // 23b38e60).
        options.model = self.prompt_model();

        let replay_messages: Vec<rpi_ai::types::Message> = messages
            .unwrap_or(&self.inner.agent.state().messages)
            .iter()
            .filter_map(|message| match message {
                AgentMessage::System(system) => {
                    Some(rpi_ai::types::Message::System(system.clone()))
                }
                _ => None,
            })
            .collect();
        let current = rpi_ai::utils::transcript::get_current_system_message(&replay_messages);
        let previous_sections: crate::core::system_prompt::SystemPromptSections = current
            .as_ref()
            .map(|current| {
                current
                    .iter_sections()
                    .filter_map(|(name, value)| {
                        value.map(|value| (name.to_owned(), value.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let desired = crate::core::system_prompt::build_system_prompt_sections(options);
        crate::core::system_prompt::diff_system_prompt_sections(&previous_sections, &desired).map(
            |sections| rpi_ai::types::SystemMessage {
                role: Default::default(),
                content: Default::default(),
                sections: Some(sections),
                tools_added: None,
                tools_removed: None,
                timestamp: now_millis(),
            },
        )
    }

    /// `_installHiddenDeclarationsProjection` (agent-session.ts:1720-1738 @
    /// b4afdddf): remove the declarations that `prepareLoadout` hooks hide
    /// from every request. The whole transcript is filtered with the
    /// current set, so the projected declarations stay consistent across
    /// requests and only change when the loadout does. Chained after the
    /// previous transform (the extension `context` emit) and before the
    /// forced-prompt projection.
    fn install_hidden_declarations_projection(&self) {
        let weak = Arc::downgrade(&self.inner);
        let agent = self.inner.agent.clone();
        let previous = agent.transform_context();
        agent.set_transform_context(Some(Arc::new(
            move |messages: Vec<AgentMessage>, signal: CancellationToken| {
                let weak = weak.clone();
                let previous = previous.clone();
                Box::pin(async move {
                    let transformed = match previous {
                        Some(previous) => previous(messages, signal).await,
                        None => messages,
                    };
                    let Some(inner) = weak.upgrade() else {
                        return transformed;
                    };
                    let hidden = lock(&inner.hidden_declarations).clone();
                    if hidden.is_empty() {
                        return transformed;
                    }
                    transformed
                        .into_iter()
                        .map(|message| match message {
                            AgentMessage::System(mut system) => {
                                if system.tools_added.is_none() && system.tools_removed.is_none() {
                                    return AgentMessage::System(system);
                                }
                                if let Some(added) = &system.tools_added {
                                    let filtered: Vec<rpi_ai::types::Tool> = added
                                        .iter()
                                        .filter(|tool| !hidden.contains(&tool.name))
                                        .cloned()
                                        .collect();
                                    system.tools_added = (!filtered.is_empty()).then_some(filtered);
                                }
                                if let Some(removed) = &system.tools_removed {
                                    let filtered: Vec<rpi_ai::types::ToolReference> = removed
                                        .iter()
                                        .filter(|tool| !hidden.contains(&tool.name))
                                        .cloned()
                                        .collect();
                                    system.tools_removed =
                                        (!filtered.is_empty()).then_some(filtered);
                                }
                                AgentMessage::System(system)
                            }
                            other => other,
                        })
                        .collect()
                })
            },
        )));
    }

    /// `_installAgentForcedPromptProjection` (agent-session.ts:1175-1192 @
    /// #9548): send a forced prompt as the provider's leading system prompt
    /// without recording it. A `before_agent_start` handler that returns
    /// `systemPrompt` needs that exact text at the head of the request; a
    /// mid-conversation system message would leave the original prompt in
    /// place. The forced text is a rendering of the current prompt, so the
    /// transcript keeps its structured sections and the request is
    /// projected instead: the system messages collapse into one head
    /// holding the forced text and the current tools. Runs after the
    /// `context` extension handlers.
    fn install_agent_forced_prompt_projection(&self) {
        let weak = Arc::downgrade(&self.inner);
        let agent = self.inner.agent.clone();
        let previous = agent.transform_context();
        agent.set_transform_context(Some(Arc::new(
            move |messages: Vec<AgentMessage>, signal: CancellationToken| {
                let weak = weak.clone();
                let previous = previous.clone();
                Box::pin(async move {
                    let transformed = match previous {
                        Some(previous) => previous(messages, signal).await,
                        None => messages,
                    };
                    let Some(inner) = weak.upgrade() else {
                        return transformed;
                    };
                    let session = AgentSession { inner };
                    let forced = lock(&session.inner.run_system_prompt_options)
                        .as_ref()
                        .and_then(|options| options.force_system_prompt.clone());
                    let Some(forced) = forced else {
                        return transformed;
                    };
                    let llm_messages: Vec<rpi_ai::types::Message> = transformed
                        .iter()
                        .filter_map(|message| match message {
                            AgentMessage::System(system) => {
                                Some(rpi_ai::types::Message::System(system.clone()))
                            }
                            _ => None,
                        })
                        .collect();
                    let current =
                        rpi_ai::utils::transcript::get_current_system_message(&llm_messages);
                    let head = rpi_ai::types::SystemMessage {
                        role: Default::default(),
                        content: rpi_ai::types::SystemContent::Text(forced),
                        sections: None,
                        tools_added: current
                            .as_ref()
                            .and_then(|current| current.tools_added.clone()),
                        tools_removed: None,
                        timestamp: current.as_ref().map_or_else(now_millis, |c| c.timestamp),
                    };
                    let mut result = Vec::with_capacity(transformed.len() + 1);
                    result.push(AgentMessage::System(head));
                    result.extend(
                        transformed
                            .into_iter()
                            .filter(|message| !matches!(message, AgentMessage::System(_))),
                    );
                    result
                })
            },
        )));
    }

    /// `_restoreToolsFromTranscript` (agent-session.ts:1817-1848 @
    /// b4afdddf + bd3c9b823): restore the loadout the branch records, add
    /// extension tools registered after it recorded (unless
    /// `defaultActive:false`), apply `+name`/`-name` modifiers, and keep
    /// recorded tools that have not registered yet pending. Tools the branch
    /// ever removed stay suppressed across later refreshes.
    fn restore_tools_from_transcript(&self, modifiers: &[String]) {
        lock(&self.inner.restored_tool_names).clear();
        let manager = self.inner.session_manager.clone();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let branch = manager.get_branch(None);
        drop(manager);
        // All system messages on the branch, including those before a
        // compaction: compaction snapshots are derived from them.
        let system_messages: Vec<rpi_ai::types::Message> = branch
            .iter()
            .filter_map(|entry| match entry.known() {
                Some(SessionEntry::Message(message_entry)) => match &message_entry.message {
                    AgentMessage::System(system) => {
                        Some(rpi_ai::types::Message::System(system.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if system_messages.is_empty() {
            return;
        }
        let mut mentioned: HashSet<String> = HashSet::new();
        for message in &system_messages {
            let rpi_ai::types::Message::System(system) = message else {
                continue;
            };
            for tool in system.tools_added.iter().flatten() {
                mentioned.insert(tool.name.clone());
            }
            for tool in system.tools_removed.iter().flatten() {
                mentioned.insert(tool.name.clone());
            }
        }
        let recorded: Vec<String> = rpi_ai::utils::transcript::get_current_tools(&system_messages)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        // Extension tools the branch never mentioned were registered after
        // it recorded its loadout: activate them like new registrations.
        // Built-ins follow `defaultTools` instead.
        let new_tools: Vec<String> = {
            let definitions = lock(&self.inner.tool_definitions);
            let registry = lock(&self.inner.tool_registry);
            registry
                .keys()
                .filter(|name| {
                    !mentioned.contains(*name)
                        && !recorded.contains(*name)
                        && definitions.get(name).is_some_and(|entry| {
                            entry.source_info.source != "builtin"
                                && Self::is_activated_on_registration(&definitions, name)
                        })
                })
                .cloned()
                .collect()
        };
        let mut base = recorded.clone();
        base.extend(new_tools);
        let names = crate::core::tool_names::apply_tool_modifiers(&base, modifiers);
        let allowed: Vec<String> = names
            .iter()
            .filter(|name| self.is_allowed_tool(name))
            .cloned()
            .collect();
        // Explicitly removed names (mentioned but absent from the final
        // loadout) must not be re-activated by a late registration.
        let suppressed: HashSet<String> = mentioned
            .iter()
            .filter(|name| !allowed.contains(*name))
            .cloned()
            .collect();
        *lock(&self.inner.suppressed_tool_names) = suppressed;
        // Recorded names that are not registered yet (e.g. MCP servers still
        // connecting) become active when they register.
        let pending: HashSet<String> = {
            let registry = lock(&self.inner.tool_registry);
            allowed
                .iter()
                .filter(|name| !registry.contains_key(name))
                .cloned()
                .collect()
        };
        *lock(&self.inner.pending_tool_names) = pending;
        // `_restoredToolNames`: the recorded loadout after the modifiers —
        // the names a later deactivation is judged against (#11996).
        let restored: HashSet<String> =
            crate::core::tool_names::apply_tool_modifiers(&recorded, modifiers)
                .into_iter()
                .collect();
        *lock(&self.inner.restored_tool_names) = restored;
        self.apply_active_tool_names(allowed);
    }

    // ==================================================================
    // Prompting
    // ==================================================================

    /// `_runAgentPrompt` (agent-session.ts:1061-1073 @ de2de549b: resets
    /// `_agentRunAbortRequested` at entry and finalizes cancelled retries in
    /// the `finally` block).
    /// Boxed entry point for the recursive prompt loop: the concrete
    /// `BoxFuture` type gives the compiler a `Send` obligation to check
    /// against, which an `async fn` calling itself cannot provide.
    pub(crate) fn run_agent_prompt(
        &self,
        messages: Vec<AgentMessage>,
    ) -> BoxFuture<'static, Result<(), RpiError>> {
        let session = AgentSession {
            inner: self.inner.clone(),
        };
        Box::pin(async move { session.run_agent_prompt_inner(messages).await })
    }

    async fn run_agent_prompt_inner(&self, messages: Vec<AgentMessage>) -> Result<(), RpiError> {
        // Requests made from `agent_settled` handlers wait until every
        // settled handler finished (agent-session.ts:1922 / :2268 @
        // b4afdddf; rpi adapts the two upstream deferral points to the
        // single run entry point).
        if self.inner.is_emitting_agent_settled.load(Ordering::SeqCst) {
            let weak = Arc::downgrade(&self.inner);
            lock(&self.inner.deferred_settled_actions).push(Box::new(move || {
                Box::pin(async move {
                    if let Some(inner) = weak.upgrade() {
                        let session = AgentSession { inner };
                        // The boxed entry point breaks the async-Send
                        // inference cycle while keeping the future Send.
                        if let Err(error) = session.run_agent_prompt(messages).await {
                            tracing::warn!("deferred prompt failed: {error}");
                        }
                    }
                }) as BoxFuture<'static, ()>
            }));
            return Ok(());
        }
        // Busy/abort state was armed by `try_mark_run_starting` before
        // preparation; do not clear an abort requested during setup.
        // `this._failedResponse = undefined; this._recordSelection();`
        // (agent-session.ts:1778-1779 @ b4afdddf).
        *lock(&self.inner.failed_response) = None;
        self.record_selection();
        let result = async {
            self.inner
                .agent
                .prompt(messages)
                .await
                .map_err(agent_error_to_rpi)?;
            while !self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
                if self.handle_post_agent_run().await {
                    if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    self.inner
                        .agent
                        .continue_run()
                        .await
                        .map_err(agent_error_to_rpi)?;
                    continue;
                }
                // `_runBeforeSettleBoundary` (agent-session.ts:1820-1843):
                // extension-provided entries may guarantee one more run.
                if self.inner.agent_run_abort_requested.load(Ordering::SeqCst)
                    || !self.run_before_settle_boundary().await
                {
                    break;
                }
                if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
                    break;
                }
                self.inner
                    .agent
                    .continue_run()
                    .await
                    .map_err(agent_error_to_rpi)?;
            }
            Ok(())
        }
        .await;
        // finally (agent-session.ts:1068-1072).
        if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
            self.finish_cancelled_retry();
        }
        // #9548 (agent-session.ts:1233): the run's prompt options (including
        // any forced prompt) end with the run. `this._failedResponse =
        // undefined;` (agent-session.ts:1798) clears a retry record that
        // never reached a retry request.
        *lock(&self.inner.run_system_prompt_options) = None;
        *lock(&self.inner.failed_response) = None;
        self.flush_pending_bash_messages();
        self.flush_pending_custom_messages();
        self.emit_agent_settled().await;
        result
    }

    /// `_finishCancelledRetry` (agent-session.ts @ de2de549b, #9777): clears
    /// stale retry state after an abort so the UI observes the final
    /// `auto_retry_end` instead of a hanging attempt counter.
    fn finish_cancelled_retry(&self) {
        let attempt = self.retry_attempt();
        if attempt == 0 {
            return;
        }
        self.set_retry_attempt(0);
        self.emit(AgentSessionEvent::Session(SessionEvent::AutoRetryEnd {
            success: false,
            attempt,
            final_error: Some("Retry cancelled".to_owned()),
        }));
    }

    /// `_handlePostAgentRun` (agent-session.ts:1075-1103 @ de2de549b: every
    /// continuation decision is gated on `_agentRunAbortRequested`; the
    /// post-retry gate below matches agent-session.ts:1239-1241 — an abort
    /// that cancelled the backoff inside `_prepareRetry` must stop the
    /// continuation BEFORE `_checkCompaction`, or a billable summarization /
    /// compaction entry can still run after the user aborted).
    async fn handle_post_agent_run(&self) -> bool {
        let msg = lock(&self.inner.last_assistant_message).take();
        if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
            self.finish_cancelled_retry();
            return false;
        }
        let Some(msg) = msg else {
            return false;
        };

        if self.is_retryable_error(&msg) && self.prepare_retry(&msg).await {
            // `this._failedResponse = message;` (agent-session.ts:1819): the
            // retry request's preparation reads it for the `failed` route
            // payload.
            *lock(&self.inner.failed_response) = Some(msg.clone());
            // A retry was scheduled, but an abort landed meanwhile: clean up
            // the stale attempt state and stop the continuation loop.
            if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
                self.finish_cancelled_retry();
            }
            return !self.inner.agent_run_abort_requested.load(Ordering::SeqCst);
        }

        // Second gate (agent-session.ts:1239-1241): `_prepareRetry` returns
        // false when an abort cancelled its backoff sleep, and the top gate
        // above was evaluated before that. Without this check the fall-through
        // reaches `_checkCompaction` and can start a post-abort compaction.
        if self.inner.agent_run_abort_requested.load(Ordering::SeqCst) {
            self.finish_cancelled_retry();
            return false;
        }

        if msg.stop_reason == StopReason::Error && self.retry_attempt() > 0 {
            let attempt = self.retry_attempt();
            self.emit(AgentSessionEvent::Session(SessionEvent::AutoRetryEnd {
                success: false,
                attempt,
                final_error: msg.error_message.clone(),
            }));
            self.set_retry_attempt(0);
        }

        if self.check_compaction(&msg, true).await {
            return !self.inner.agent_run_abort_requested.load(Ordering::SeqCst);
        }

        // Messages queued by agent_end handlers need a continuation.
        !self.inner.agent_run_abort_requested.load(Ordering::SeqCst)
            && self.inner.agent.has_queued_messages()
    }

    fn install_queued_message_normalization(&self) {
        let weak = Arc::downgrade(&self.inner);
        self.inner
            .agent
            .set_prepare_queued_messages(Some(Arc::new(move |messages| {
                let weak = weak.clone();
                Box::pin(async move {
                    let Some(inner) = weak.upgrade() else {
                        return messages;
                    };
                    let session = AgentSession { inner };
                    let mut normalized = Vec::with_capacity(messages.len());
                    for mut message in messages {
                        if let AgentMessage::User(user) = &mut message {
                            let is_queued_image = lock(&session.inner.queued_message_generations)
                                .contains(&user.timestamp);
                            if is_queued_image {
                                session.normalize_queued_message_images(user).await;
                            }
                        }
                        normalized.push(message);
                    }
                    normalized
                })
            })));
    }

    /// `_normalizePromptImages` (agent-session.ts:1890-1911 @ f5c946480):
    /// run prompt images through the shared `process_image` seam with the
    /// current model's resize profile before they enter the request and
    /// history. Cache-safe: resampling happens before base64 encoding, and a
    /// missing profile keeps the historical global defaults (zero-regression
    /// red line, #9631).
    async fn normalize_prompt_images(
        &self,
        images: Option<Vec<ImageContent>>,
    ) -> (Vec<ImageContent>, Vec<String>) {
        let _queue = self.inner.image_resize_queue.lock().await;
        let Some(images) = images else {
            return (Vec::new(), Vec::new());
        };
        let auto_resize = {
            let loader = lock(&self.inner.resource_loader);
            loader.settings_manager().get_image_auto_resize()
        };
        let resize_options = self
            .routed_model()
            .map(|routed| routed.model)
            .or_else(|| self.model())
            .as_ref()
            .and_then(crate::tools::image_process::resolved_image_resize_options);
        let mut normalized_images = Vec::new();
        let mut hints = Vec::new();
        for image in images {
            // `Buffer.from(data, "base64")` is lenient; an undecodable
            // payload falls through to the conversion-failure hint.
            let bytes = match base64::engine::general_purpose::STANDARD.decode(&image.data) {
                Ok(bytes) => bytes,
                Err(_) => {
                    hints.push(
                        "[Image omitted: could not be converted to a supported inline image format.]"
                            .to_owned(),
                    );
                    continue;
                }
            };
            let processed = crate::tools::image_process::process_image(
                &bytes,
                &image.mime_type,
                crate::tools::image_process::ProcessImageOptions {
                    auto_resize_images: Some(auto_resize),
                    resize_options,
                },
            );
            match processed {
                Ok(processed) => {
                    normalized_images.push(ImageContent {
                        data: processed.data,
                        mime_type: processed.mime_type,
                    });
                    hints.extend(processed.hints);
                }
                Err(error) => hints.push(error.message),
            }
        }
        (normalized_images, hints)
    }

    async fn normalize_queued_message_images(&self, message: &mut UserMessage) {
        let UserContent::Blocks(blocks) = &mut message.content else {
            return;
        };
        let Some(UserContentBlock::Text(mut first)) = blocks.first().cloned() else {
            return;
        };
        let images = blocks
            .iter()
            .filter_map(|block| match block {
                UserContentBlock::Image(image) => Some(image.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let (normalized, hints) = self.normalize_prompt_images(Some(images)).await;
        if !hints.is_empty() {
            first.text = format!("{}\n\n{}", first.text, hints.join("\n"));
        }
        let mut content = vec![UserContentBlock::Text(first.clone())];
        content.extend(
            blocks
                .iter()
                .filter(|block| !matches!(block, UserContentBlock::Image(_)))
                .skip(1)
                .cloned(),
        );
        content.extend(normalized.into_iter().map(UserContentBlock::Image));
        *blocks = content;
    }

    /// Try to mark a run as starting (`_startRun` entry, agent-session.ts:
    /// 1823-1855 @ b4afdddf): busy before before_agent_start runs, with the
    /// previous run's abort request cleared. The compare-exchange is the
    /// single claim point, so two concurrent prompts cannot both observe an
    /// idle session and start a second run. A request during setup persists
    /// until the agent loop starts (see the `agent_start` abort check).
    ///
    /// Returns `false` when another run already owns the busy state; the
    /// caller must queue or reject according to its streaming behavior.
    pub(crate) fn try_mark_run_starting(&self) -> bool {
        if !try_claim_run(&self.inner.is_agent_run_active) {
            return false;
        }
        self.inner
            .agent_run_abort_requested
            .store(false, Ordering::SeqCst);
        self.inner.idle_notify.notify_waiters();
        true
    }

    /// Roll back [`Self::try_mark_run_starting`] when preparation fails:
    /// clear the busy state, release held messages and wake idle waiters
    /// (agent-session.ts:1827-1831).
    fn reset_run_start(&self) {
        self.inner
            .is_agent_run_active
            .store(false, Ordering::SeqCst);
        self.flush_pending_bash_messages();
        self.flush_pending_custom_messages();
        self.resolve_idle_wait_if_idle();
    }

    /// Prepare a run and return its starting messages (`_prepareRun`,
    /// agent-session.ts:1879-1934 @ b4afdddf): compaction first, then
    /// before_agent_start (user or custom trigger), the prompt option/tool
    /// loadout union, followed by the starting message, pending nextTurn
    /// messages and handler-injected custom messages, with the system patch
    /// first when the prompt changed.
    async fn prepare_run_messages(
        &self,
        trigger: &BeforeAgentStartTrigger,
    ) -> Result<Vec<AgentMessage>, RpiError> {
        // Check if we need to compact before sending (catches aborted
        // responses). The starting message is sent below, so do not call
        // agent.continue() here.
        if let Some(last_assistant) = self.find_last_assistant_message() {
            self.check_compaction(&last_assistant, false).await;
        }

        // before_agent_start extension event (agent-session.ts:1891-1934
        // @ b4afdddf). Handlers may edit `systemPromptOptions` (collections
        // mutable) or return `systemPrompt` — the runner chains the latter
        // as `forceSystemPrompt` on the options and threads the mutated
        // options back in the combined result.
        // Baseline for the edit check: upstream's normalized options always
        // carry a selectedTools array (absent → default four,
        // system-prompt.ts:58) — mirror that when the base is unset.
        let selected_tools_before = lock(&self.inner.base_system_prompt_options)
            .selected_tools
            .clone()
            .unwrap_or_else(|| {
                ["read", "bash", "edit", "write"]
                    .map(str::to_owned)
                    .to_vec()
            });
        let mut base_options = lock(&self.inner.base_system_prompt_options).clone();
        // `_currentBaseSystemPromptOptions` (agent-session.ts:1599-1602 @
        // 23b38e60): name the model the next request goes to so
        // `before_agent_start` and `getSystemPromptOptions()` follow a model
        // switch instead of showing the model of the last rebuild.
        base_options.model = self.prompt_model();
        {
            lock(&self.inner.base_system_prompt_options).model = base_options.model.clone();
        }
        let result = self
            .runner()
            .emit_before_agent_start(trigger, &base_options)
            .await;
        let (mut options, result_messages) = match result {
            Some(combined) => (combined.system_prompt_options, combined.messages),
            None => (base_options, Vec::new()),
        };
        // Handlers may edit `event.systemPromptOptions.selectedTools` or
        // call `setActiveTools()`, which updates the live loadout instead.
        // An explicit edit wins; otherwise the live loadout is
        // authoritative, so a `setActiveTools()` call is not undone here
        // (agent-session.ts:1407-1413). A missing key (`None`) is NOT an
        // edit — the rpi replacement-style ABI lets a handler return a
        // partial options object, and `normalizeBuildSystemPromptOptions`
        // upstream (system-prompt.ts:58) can never produce "absent";
        // treating it as unedited keeps the current loadout instead of
        // clearing every tool.
        let handler_edited_tools = options.selected_tools.as_ref().is_some_and(|tools| {
            tools.len() != selected_tools_before.len()
                || tools
                    .iter()
                    .zip(selected_tools_before.iter())
                    .any(|(name, before)| name != before)
        });
        if !handler_edited_tools {
            options.selected_tools = Some(self.get_active_tool_names());
        }

        let mut messages: Vec<AgentMessage> = Vec::new();
        match trigger {
            BeforeAgentStartTrigger::User { prompt, images } => {
                // Build the message batch (agent-session.ts:2028-2044
                // @ f5c946480): after the hook so extension-driven model
                // selection determines the resize profile used for the
                // request and history (#9631).
                let (normalized_images, image_hints) =
                    self.normalize_prompt_images(images.clone()).await;
                let user_text = if image_hints.is_empty() {
                    prompt.clone()
                } else {
                    format!("{prompt}\n\n{}", image_hints.join("\n"))
                };
                let mut user_content: Vec<UserContentBlock> =
                    vec![UserContentBlock::Text(TextContent {
                        text: user_text,
                        text_signature: None,
                    })];
                user_content.extend(normalized_images.into_iter().map(UserContentBlock::Image));
                messages.push(AgentMessage::User(UserMessage {
                    role: UserRole::User,
                    content: UserContent::Blocks(user_content),
                    timestamp: now_millis(),
                }));
            }
            BeforeAgentStartTrigger::Custom { message } => {
                messages.push((**message).clone());
            }
        }

        // Pending "nextTurn" asides.
        messages.extend(lock(&self.inner.pending_next_turn_messages).drain(..));

        for msg in result_messages {
            messages.push(AgentMessage::Custom(CustomMessage {
                role: CustomRole::Custom,
                custom_type: msg.custom_type,
                content: msg.content.unwrap_or_default(),
                display: msg.display,
                details: msg.details,
                timestamp: now_millis(),
            }));
        }
        // #9548: diff the desired sections against what the model currently
        // has (replayed from the transcript) — the patch rides a system
        // message placed before the user turn; tool changes are declared by
        // the agent loop before the request.
        let update_message = self.prepare_prompt_and_tool_loadout(&mut options, None);
        *lock(&self.inner.run_system_prompt_options) = Some(options);
        if let Some(update) = update_message {
            messages.insert(0, AgentMessage::System(update));
        }
        Ok(messages)
    }

    /// Queue a user prompt that arrived while another run owns the busy
    /// state (agent-session.ts:1158-1172): steer/followUp when the caller
    /// supplied `streamingBehavior`, otherwise the actionable error the UI
    /// and RPC layers show.
    async fn queue_streaming_prompt(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        behavior: Option<StreamingBehavior>,
    ) -> Result<PromptOutcome, RpiError> {
        let Some(behavior) = behavior else {
            return Err(RpiError::Session(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
                    .to_owned(),
            ));
        };
        match behavior {
            StreamingBehavior::FollowUp => self.queue_follow_up(text, images).await,
            StreamingBehavior::Steer => self.queue_steer(text, images).await,
        }
        Ok(PromptOutcome::Queued)
    }

    /// Preflight half of `prompt` (agent-session.ts:1114-1265): everything up
    /// to and including the message batch. The caller decides when to await
    /// [`Self::run_agent_prompt`], which lets the compaction flush queue the
    /// remaining messages into the run that is about to start.
    pub(crate) async fn begin_prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> Result<PromptOutcome, RpiError> {
        let expand_prompt_templates = options.expand_prompt_templates.unwrap_or(true);
        let mut preflight_result = options.preflight_result;
        let images = options.images;

        let result: Result<PromptOutcome, RpiError> = async {
            // Extension commands first (agent-session.ts:1121-1129) — no-op
            // runner never has commands.
            if expand_prompt_templates
                && text.starts_with('/')
                && self.try_execute_extension_command(text).await
            {
                return Ok(PromptOutcome::Handled);
            }

            // Reject prompts while manual compaction is in progress
            // (agent-session.ts:1133-1137 @ 8eda4f5b2). Upstream checks only
            // `_compactionAbortController` here; auto compaction rides the
            // separate `auto_compaction_abort` cell (agent-session.ts:328) and
            // must not reject prompts.
            if !self
                .inner
                .compaction_abort
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
            {
                return Err(RpiError::Session(
                    "Cannot submit a prompt while compaction is in progress. Wait for compaction to finish and retry."
                        .to_owned(),
                ));
            }

            // Input event for extension interception (agent-session.ts:1132-1149
            // @ faa9863cb — #8718: the shared `_runInputHandlers` helper).
            let Some((current_text, current_images)) = self
                .run_input_handlers(
                    text,
                    images,
                    options.source.unwrap_or(InputSource::Interactive),
                    if self.is_streaming() {
                        options.streaming_behavior
                    } else {
                        None
                    },
                )
                .await?
            else {
                return Ok(PromptOutcome::Handled);
            };
            let images = current_images;

            // Skill commands and prompt templates (agent-session.ts:1151-1156).
            let mut expanded_text = current_text;
            if expand_prompt_templates {
                expanded_text = self.expand_skill_command(&expanded_text);
                expanded_text = expand_prompt_template(&expanded_text, &self.prompt_templates());
            }

            // Queue while streaming (agent-session.ts:1158-1172).
            if self.is_streaming() {
                return self
                    .queue_streaming_prompt(
                        &expanded_text,
                        images,
                        options.streaming_behavior,
                    )
                    .await;
            }

            // Claim the run before the auth/model awaits below. Two
            // concurrent prompts must not both observe an idle session and
            // start a second run; the compare-exchange makes the claim
            // atomic, and a loser queues or rejects exactly like a prompt
            // that arrived while streaming (agent-session.ts:1823-1855).
            if !self.try_mark_run_starting() {
                return self
                    .queue_streaming_prompt(
                        &expanded_text,
                        images,
                        options.streaming_behavior,
                    )
                    .await;
            }
            // Cancellation-safe claim: if this setup future is dropped before
            // `Started` (e.g. shutdown wins the caller's select), the guard
            // releases the busy state instead of wedging the session.
            let mut claim = RunStartClaim {
                session: self,
                armed: true,
            };

            // From this point the run owns the busy state; every error must
            // release it through `reset_run_start`.
            let prepared: Result<Vec<AgentMessage>, RpiError> = async {
                // Validate model (agent-session.ts:1177-1195).
                let Some(model) = self.model() else {
                    return Err(RpiError::Session(format_no_model_selected_message()));
                };
                let has_configured_auth = self
                    .inner
                    .model_runtime
                    .has_configured_auth(&model.provider)
                    || self
                        .inner
                        .model_runtime
                        .check_auth(&model.provider)
                        .await
                        .map_err(|error| RpiError::Session(error.message))?
                        .is_some();
                if !has_configured_auth {
                    if self.inner.model_runtime.is_using_oauth(&model.provider) {
                        return Err(RpiError::Session(format!(
                            "Authentication failed for \"{}\". Credentials may have expired or network is unavailable. Run '/login {}' to re-authenticate.",
                            model.provider, model.provider
                        )));
                    }
                    return Err(RpiError::Session(format_no_api_key_found_message(
                        &model.provider,
                    )));
                }

                // The session counts as busy from the start of setup
                // (agent-session.ts:1823-1855 @ b4afdddf): messages sent
                // while before_agent_start handlers run join this run
                // instead of starting a second one, and an abort requested
                // meanwhile stops it once the run exists.
                let trigger = BeforeAgentStartTrigger::User {
                    prompt: expanded_text.clone(),
                    images: images.clone(),
                };
                self.prepare_run_messages(&trigger).await
            }
            .await;
            let messages = match prepared {
                Ok(messages) => messages,
                Err(error) => {
                    // `_startRun` error path: leave the starting state,
                    // release held messages and wake idle waiters.
                    claim.armed = false;
                    self.reset_run_start();
                    return Err(error);
                }
            };
            // Upstream clears restored-but-unregistered names after
            // preparation succeeds (`_pendingToolNames.clear()`,
            // agent-session.ts:1895-1897); a failed preparation keeps them.
            lock(&self.inner.pending_tool_names).clear();
            // Held while the run was starting: they go before its starting
            // messages, as they would have while idle.
            self.flush_pending_bash_messages();
            self.flush_pending_custom_messages();
            claim.armed = false;
            Ok(PromptOutcome::Started(messages))
        }
        .await;

        match result {
            Ok(outcome) => {
                let disposition = match &outcome {
                    PromptOutcome::Handled => PromptDisposition::Handled,
                    PromptOutcome::Queued => PromptDisposition::Queued,
                    PromptOutcome::Started(_) => PromptDisposition::Started,
                };
                if let Some(preflight) = preflight_result.take() {
                    preflight(disposition);
                }
                Ok(outcome)
            }
            // Errors never call the preflight observer (upstream throws
            // before `preflightResult`; the RPC layer emits the error
            // response instead).
            Err(error) => Err(error),
        }
    }

    /// `prompt` (agent-session.ts:1114-1265): preflight followed by the agent
    /// run. Callers that need to inject messages into the run itself use
    /// [`Self::begin_prompt`] + [`Self::run_agent_prompt`].
    pub async fn prompt(&self, text: &str, options: PromptOptions) -> Result<(), RpiError> {
        match self.begin_prompt(text, options).await? {
            PromptOutcome::Handled | PromptOutcome::Queued => Ok(()),
            PromptOutcome::Started(messages) => self.run_agent_prompt(messages).await,
        }
    }

    /// `_tryExecuteExtensionCommand` (agent-session.ts:1267-1294): parse
    /// name + args, dispatch to the runner; handler errors are reported via
    /// `emit_error` inside the runner adapter.
    async fn try_execute_extension_command(&self, text: &str) -> bool {
        let space_index = text.find(' ');
        let (command_name, args) = match space_index {
            Some(index) => (&text[1..index], &text[index + 1..]),
            None => (&text[1..], ""),
        };
        self.runner()
            .execute_extension_command(command_name, args)
            .await
    }

    /// `_expandSkillCommand` (agent-session.ts:1301-1325).
    fn expand_skill_command(&self, text: &str) -> String {
        let Some(rest) = text.strip_prefix("/skill:") else {
            return text.to_owned();
        };
        let space_index = rest.find(' ');
        let (skill_name, args) = match space_index {
            Some(index) => (&rest[..index], rest[index + 1..].trim()),
            None => (rest, ""),
        };

        let skills = lock(&self.inner.resource_loader).resources().skills.clone();
        let Some(skill) = skills.iter().find(|s| s.name == skill_name) else {
            return text.to_owned();
        };

        match std::fs::read_to_string(&skill.file_path) {
            Ok(content) => {
                let body = strip_frontmatter(&content).trim().to_owned();
                let skill_block = format!(
                    "<skill name=\"{}\" location=\"{}\">\nReferences are relative to {}.\n\n{body}\n</skill>",
                    skill.name,
                    skill.file_path.display(),
                    skill.base_dir.display()
                );
                if args.is_empty() {
                    skill_block
                } else {
                    format!("{skill_block}\n\n{args}")
                }
            }
            Err(error) => {
                self.runner()
                    .emit_error(crate::core::extensions::ExtensionErrorInfo {
                        extension_path: skill.file_path.to_string_lossy().into_owned(),
                        event: "skill_expansion".to_owned(),
                        error: error.to_string(),
                    });
                text.to_owned()
            }
        }
    }

    /// `_runInputHandlers` (agent-session.ts:1150-1169 @ faa9863cb —
    /// #8718): run the `input` extension handlers over one message.
    /// `Ok(None)` = handled (drop the message); `Ok(Some((text, images)))`
    /// = the (possibly transformed) input to deliver. With no handlers the
    /// input passes through unchanged (the `hasHandlers` short-circuit
    /// upstream keeps).
    async fn run_input_handlers(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        source: InputSource,
        streaming_behavior: Option<StreamingBehavior>,
    ) -> Result<Option<(String, Option<Vec<ImageContent>>)>, RpiError> {
        if !self.runner().has_handlers("input") {
            return Ok(Some((text.to_owned(), images)));
        }
        match self
            .runner()
            .emit_input(text, images.as_deref(), source, streaming_behavior)
            .await
        {
            // `handled` → the extension consumed the input; no queueing.
            InputEventResult::Handled => Ok(None),
            InputEventResult::Transform {
                text,
                images: new_images,
            } => {
                // `result.images ?? currentImages` (runner contract) — an
                // absent transform payload keeps the caller's images,
                // including staying absent.
                Ok(Some((text, new_images.or(images))))
            }
            InputEventResult::Continue => Ok(Some((text.to_owned(), images))),
        }
    }

    /// `_queueUserInput` (agent-session.ts:1392-1412 @ faa9863cb — #8718):
    /// the shared steer/followUp path — extension-command rejection, input
    /// handlers (preserving the caller's `source`), skill/template
    /// expansion, then the queue. A `handled` input is dropped silently and
    /// reports `handled` (agent-session.ts:2125-2143 @ e473b5cd8).
    async fn queue_user_input(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        behavior: StreamingBehavior,
        source: InputSource,
    ) -> Result<QueuedInputDisposition, RpiError> {
        if text.starts_with('/') {
            self.throw_if_extension_command(text)?;
        }

        let Some((text, images)) = self
            .run_input_handlers(
                text,
                images,
                source,
                if self.is_streaming() {
                    Some(behavior)
                } else {
                    None
                },
            )
            .await?
        else {
            return Ok(QueuedInputDisposition::Handled);
        };

        let mut expanded_text = self.expand_skill_command(&text);
        expanded_text = expand_prompt_template(&expanded_text, &self.prompt_templates());

        match behavior {
            StreamingBehavior::Steer => self.queue_steer(&expanded_text, images).await,
            StreamingBehavior::FollowUp => self.queue_follow_up(&expanded_text, images).await,
        }
        Ok(QueuedInputDisposition::Queued)
    }

    /// `steer` (agent-session.ts:1335-1346 @ faa9863cb: gains `options
    /// .source`; Rust spells the parameter directly). `source` defaults to
    /// interactive at the call sites, mirroring the upstream default.
    pub async fn steer(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        source: InputSource,
    ) -> Result<QueuedInputDisposition, RpiError> {
        self.queue_user_input(text, images, StreamingBehavior::Steer, source)
            .await
    }

    /// `followUp` (agent-session.ts:1355-1366 @ faa9863cb).
    pub async fn follow_up(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        source: InputSource,
    ) -> Result<QueuedInputDisposition, RpiError> {
        self.queue_user_input(text, images, StreamingBehavior::FollowUp, source)
            .await
    }

    fn queued_user_message(&self, text: &str, images: Option<Vec<ImageContent>>) -> AgentMessage {
        let has_images = images.as_ref().is_some_and(|images| !images.is_empty());
        let mut message = user_message(text, images);
        let timestamp = self
            .inner
            .last_queued_timestamp
            .fetch_max(now_millis(), Ordering::SeqCst)
            + 1;
        if let AgentMessage::User(user) = &mut message {
            user.timestamp = timestamp;
        }
        if has_images {
            lock(&self.inner.queued_message_generations).insert(timestamp);
        }
        message
    }

    /// `_queueSteer` (agent-session.ts:1371-1383).
    async fn queue_steer(&self, text: &str, images: Option<Vec<ImageContent>>) {
        lock(&self.inner.steering_messages).push(text.to_owned());
        self.emit_queue_update();
        let message = self.queued_user_message(text, images);
        self.inner.agent.steer(message);
    }

    /// `_queueFollowUp` (agent-session.ts:1388-1400).
    async fn queue_follow_up(&self, text: &str, images: Option<Vec<ImageContent>>) {
        lock(&self.inner.follow_up_messages).push(text.to_owned());
        self.emit_queue_update();
        let message = self.queued_user_message(text, images);
        self.inner.agent.follow_up(message);
    }

    /// `_throwIfExtensionCommand` (agent-session.ts:1405-1415).
    fn throw_if_extension_command(&self, text: &str) -> Result<(), RpiError> {
        let space_index = text.find(' ');
        let command_name = match space_index {
            Some(index) => &text[1..index],
            None => &text[1..],
        };
        if self.runner().get_command(command_name).is_some() {
            return Err(RpiError::Session(format!(
                "Extension command \"/{command_name}\" cannot be queued. Use prompt() or execute the command when not streaming."
            )));
        }
        Ok(())
    }

    /// `sendCustomMessage` (agent-session.ts:1484-1510 @ 9841914):
    /// - `deliverAs: "nextTurn"` → pending-next-turn queue;
    /// - streaming + `trigger_turn != Some(false)` → steer / followUp
    ///   (undefined defaults to steering-eligible, 47b5119d0);
    /// - not streaming + `trigger_turn == Some(true)` → new turn;
    /// - streaming + `trigger_turn == Some(false)` → pending queue, appended
    ///   after the turn's tool results (240eb29c4, #8537);
    /// - otherwise → append to state/session + message events.
    ///
    /// `trigger_turn` is `Option<bool>` because upstream treats `undefined`
    /// differently per branch: `!== false` (steer) vs truthy (run turn).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_custom_message(
        &self,
        custom_type: &str,
        content: Option<UserContent>,
        display: bool,
        details: Option<serde_json::Value>,
        trigger_turn: Option<bool>,
        deliver_as: Option<CustomDeliverAs>,
    ) -> Result<(), RpiError> {
        let message = AgentMessage::Custom(CustomMessage {
            role: CustomRole::Custom,
            custom_type: custom_type.to_owned(),
            content: content.clone().unwrap_or_default(),
            display,
            details: details.clone(),
            timestamp: now_millis(),
        });
        if deliver_as == Some(CustomDeliverAs::NextTurn) {
            lock(&self.inner.pending_next_turn_messages).push(message);
        } else if self.is_streaming() && trigger_turn != Some(false) {
            match deliver_as {
                Some(CustomDeliverAs::FollowUp) => self.inner.agent.follow_up(message),
                _ => self.inner.agent.steer(message),
            }
        } else if trigger_turn == Some(true) {
            if self.inner.is_emitting_agent_settled.load(Ordering::SeqCst) {
                // Defer until every settled handler finished
                // (agent-session.ts:2335-2343 @ b4afdddf). Re-evaluate the
                // state at that point by starting the prepared custom run.
                let session = AgentSession {
                    inner: self.inner.clone(),
                };
                lock(&self.inner.deferred_settled_actions).push(Box::new(move || {
                    Box::pin(async move {
                        if let Err(error) = session.start_custom_run(message, deliver_as).await {
                            tracing::warn!("deferred custom run failed: {error}");
                        }
                    }) as BoxFuture<'static, ()>
                }));
                return Ok(());
            }
            self.start_custom_run(message, deliver_as).await?;
        } else if self.is_streaming() {
            // Appending now would put the message between an assistant tool
            // call and its result, which providers that validate message
            // order reject on replay. Defer to the end of the turn. Nothing
            // is emitted yet: message events must not describe messages the
            // session tree does not contain (agent-session.ts:1505-1510).
            lock(&self.inner.pending_custom_messages).push(message);
        } else {
            self.append_custom_message(message);
        }
        Ok(())
    }

    /// Start a run from an idle `sendMessage(..., { triggerTurn: true })`
    /// custom message (`_startRun({messageType:"custom"})` @ b4afdddf): the
    /// session is busy from the start of setup, before_agent_start receives
    /// the custom trigger, and the usual pending/nextTurn/system-patch
    /// plumbing builds the starting batch.
    async fn start_custom_run(
        &self,
        message: AgentMessage,
        deliver_as: Option<CustomDeliverAs>,
    ) -> Result<(), RpiError> {
        if !self.try_mark_run_starting() {
            // Another prompt claimed the run between the caller's idle check
            // and here. Join it exactly like a message sent while streaming
            // instead of starting a second agent run.
            match deliver_as {
                Some(CustomDeliverAs::FollowUp) => self.inner.agent.follow_up(message),
                _ => self.inner.agent.steer(message),
            }
            return Ok(());
        }
        let mut claim = RunStartClaim {
            session: self,
            armed: true,
        };
        let trigger = BeforeAgentStartTrigger::Custom {
            message: Box::new(message),
        };
        let messages = match self.prepare_run_messages(&trigger).await {
            Ok(messages) => messages,
            Err(error) => {
                claim.armed = false;
                self.reset_run_start();
                return Err(error);
            }
        };
        lock(&self.inner.pending_tool_names).clear();
        self.flush_pending_bash_messages();
        self.flush_pending_custom_messages();
        // The agent loop's own finally now owns the busy state.
        claim.armed = false;
        self.run_agent_prompt(messages).await
    }

    /// `_appendCustomMessage` (agent-session.ts:1512-1525): state append +
    /// session entry + `message_start`/`message_end` events.
    fn append_custom_message(&self, message: AgentMessage) {
        let AgentMessage::Custom(custom) = &message else {
            return;
        };
        let mut messages = self.inner.agent.state().messages;
        messages.push(message.clone());
        self.inner.agent.set_messages(messages);
        let result = lock(&self.inner.session_manager).append_custom_message_entry(
            &custom.custom_type,
            custom.content.clone(),
            custom.display,
            custom.details.clone(),
        );
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
        self.emit(AgentSessionEvent::Agent(Box::new(
            AgentEvent::MessageStart {
                message: message.clone(),
            },
        )));
        self.emit(AgentSessionEvent::Agent(Box::new(AgentEvent::MessageEnd {
            message,
        })));
    }

    /// `_flushPendingCustomMessages` (agent-session.ts:1527-1541): append
    /// custom messages queued while the agent was running, in order.
    /// Called at `turn_end` (after the extension and listener dispatch), in
    /// the `_runAgentPrompt` finally, and before a new prompt — the first
    /// points where the queue is guaranteed to no longer sit between a
    /// tool call and its result.
    fn flush_pending_custom_messages(&self) {
        let pending = std::mem::take(&mut *lock(&self.inner.pending_custom_messages));
        for message in pending {
            self.append_custom_message(message);
        }
    }

    /// `sendUserMessage` (agent-session.ts:1472-1503 + :1548-1575 @ 9841914,
    /// b987ead35/V14-11 FR-D): `expand_prompt_templates` defaults to false
    /// (`?? false` upstream).
    pub async fn send_user_message(
        &self,
        text: &str,
        images: Option<Vec<ImageContent>>,
        deliver_as: Option<StreamingBehavior>,
        expand_prompt_templates: Option<bool>,
    ) -> Result<(), RpiError> {
        self.prompt(
            text,
            PromptOptions {
                expand_prompt_templates: Some(expand_prompt_templates.unwrap_or(false)),
                streaming_behavior: deliver_as,
                images,
                source: Some(InputSource::Extension),
                ..Default::default()
            },
        )
        .await
    }

    /// `appendEntry` host action body (agent-session.ts:2375-2382):
    /// persist a custom entry, then emit `entry_appended` with it.
    pub fn append_entry(&self, custom_type: &str, data: Option<serde_json::Value>) {
        let entry_id = {
            let result = lock(&self.inner.session_manager).append_custom_entry(custom_type, data);
            match result {
                Ok(entry_id) => entry_id,
                Err(error) => {
                    tracing::warn!("session append failed: {error}");
                    return;
                }
            }
        };
        let entry = lock(&self.inner.session_manager)
            .get_entry(&entry_id)
            .and_then(|stored| stored.known().cloned());
        if let Some(entry) = entry {
            self.emit(AgentSessionEvent::Session(SessionEvent::EntryAppended {
                entry: Box::new(entry),
            }));
        }
    }

    /// `appendUsage` (agent-session.ts:3656-3659 @ 23b38e60): append
    /// model-attributed usage to the session and emit `entry_appended`.
    pub fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: Usage,
        note: Option<&str>,
    ) {
        let entry = {
            let result =
                lock(&self.inner.session_manager).append_usage(kind, provider, model, usage, note);
            match result {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!("session append failed: {error}");
                    return;
                }
            }
        };
        self.emit(AgentSessionEvent::Session(SessionEvent::EntryAppended {
            entry: Box::new(SessionEntry::Usage(entry)),
        }));
    }

    /// `clearQueue` (agent-session.ts:1510-1518).
    pub fn clear_queue(&self) -> (Vec<String>, Vec<String>) {
        let steering = std::mem::take(&mut *lock(&self.inner.steering_messages));
        let follow_up = std::mem::take(&mut *lock(&self.inner.follow_up_messages));
        self.inner.agent.clear_all_queues();
        self.emit_queue_update();
        (steering, follow_up)
    }

    /// `get pendingMessageCount` (agent-session.ts:1521-1523).
    pub fn pending_message_count(&self) -> usize {
        lock(&self.inner.steering_messages).len() + lock(&self.inner.follow_up_messages).len()
    }

    pub fn get_steering_messages(&self) -> Vec<String> {
        lock(&self.inner.steering_messages).clone()
    }

    pub fn get_follow_up_messages(&self) -> Vec<String> {
        lock(&self.inner.follow_up_messages).clone()
    }

    /// Sync prefix of `abort` (agent-session.ts:1616-1623 @ 9841914,
    /// bea67d90d/#8920, de2de549b/#9340): sets `_agentRunAbortRequested`
    /// when a run is active, cancels retry/compaction/branch-summary and
    /// aborts the agent — everything before the `waitForIdle` await. Sync so
    /// event listeners can request an abort that lands before the next
    /// `_handlePostAgentRun` decision.
    pub fn request_abort(&self) {
        if self.inner.is_agent_run_active.load(Ordering::SeqCst) {
            self.inner
                .agent_run_abort_requested
                .store(true, Ordering::SeqCst);
        }
        // `if (this._isBeforeSettle) this._abortDuringBeforeSettle = true`
        // (agent-session.ts:2394 @ b4afdddf).
        if self.inner.is_before_settle.load(Ordering::SeqCst) {
            self.inner
                .abort_during_before_settle
                .store(true, Ordering::SeqCst);
        }
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        self.inner.agent.abort();
    }

    /// `abort` (agent-session.ts:1616-1623): request_abort → waitForIdle.
    pub async fn abort(&self) {
        self.request_abort();
        self.wait_for_idle().await;
    }

    /// `waitForIdle` (agent-session.ts:1548-1553).
    pub async fn wait_for_idle(&self) {
        loop {
            let notified = self.inner.idle_notify.notified();
            tokio::pin!(notified);
            // Register the waiter *before* checking the condition:
            // `notify_waiters` stores no permit, so a notification landing
            // between the check and the await would otherwise be lost.
            notified.as_mut().enable();
            if self.is_idle() {
                return;
            }
            notified.await;
        }
    }

    // ==================================================================
    // Model management
    // ==================================================================

    /// Emit `model_select` when the model actually changed. `previous`
    /// MUST be captured BEFORE the switch (`self.model()` reads the live
    /// state, so reading it here would always equal `next` and the event
    /// would never fire — the bug this signature fixes).
    async fn emit_model_select(&self, previous: Option<Model>, next: &Model, source: &str) {
        if models_are_equal(previous.as_ref(), Some(next)) {
            return;
        }
        let _ = source;
        self.runner().emit("model_select").await;
    }

    /// `setModel` (agent-session.ts:1658-1677 @ 2ff8ba622): session-only by
    /// default — persists to global defaults only when
    /// `options.persist` (the Ctrl+S `save_default` path).
    pub async fn set_model(&self, model: Model) -> Result<(), RpiError> {
        self.set_model_with_options(model, ModelMutationOptions::default())
            .await
    }

    /// `setModel(model, options)` — the persist-gated implementation.
    pub async fn set_model_with_options(
        &self,
        model: Model,
        options: ModelMutationOptions,
    ) -> Result<(), RpiError> {
        if self
            .inner
            .model_runtime
            .check_auth(&model.provider)
            .await
            .map_err(|error| RpiError::Session(error.message))?
            .is_none()
        {
            return Err(RpiError::Session(format!(
                "No API key for {}/{}",
                model.provider, model.id
            )));
        }

        let thinking_level = self.thinking_level_for_model_switch(Some(&model), None);
        let previous_model = self.model();
        self.inner.agent.set_model(model.clone());
        self.sync_compaction_model().await;
        self.sync_session_env();
        let result =
            lock(&self.inner.session_manager).append_model_change(&model.provider, &model.id);
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
        if options.persist {
            lock(&self.inner.resource_loader)
                .settings_manager_mut()
                .set_default_model_and_provider(&model.provider, &model.id);
            self.add_persisted_default_to_non_empty_scope(&model);
        }

        // Apply thinking level for the new model: per-model overrides take
        // priority over the global default. Model persistence does not
        // implicitly rewrite the global thinking default (2ff8ba622).
        self.set_thinking_level(thinking_level);
        self.emit_model_select(previous_model, &model, "set").await;
        Ok(())
    }

    /// `_addPersistedDefaultToNonEmptyScope` (agent-session.ts:1679-1694 @
    /// 8fa7eebd2): persisting a default while a model scope is active adds
    /// the model to the scope and to `enabledModels` so it stays cyclable.
    fn add_persisted_default_to_non_empty_scope(&self, model: &Model) {
        {
            let scoped = lock(&self.inner.scoped_models);
            if scoped.is_empty() {
                return;
            }
            if scoped
                .iter()
                .any(|scoped| models_are_equal(Some(&scoped.model), Some(model)))
            {
                return;
            }
        }
        lock(&self.inner.scoped_models).push(ScopedModel {
            model: model.clone(),
            thinking_level: None,
        });

        let enabled: Option<Vec<String>> = lock(&self.inner.resource_loader)
            .settings_manager()
            .get_enabled_models();
        let Some(enabled) = enabled.filter(|patterns| !patterns.is_empty()) else {
            return;
        };
        let model_reference = format!("{}/{}", model.provider, model.id);
        if enabled
            .iter()
            .any(|pattern| pattern.to_lowercase() == model_reference.to_lowercase())
        {
            return;
        }
        let mut updated = enabled;
        updated.push(model_reference);
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .set_enabled_models(Some(updated));
    }

    /// Sync the runner's model + resolved settings before a compaction
    /// trigger. Async lock (not `try_lock`): under contention a silent no-op
    /// would leave a stale per-model budget for the trigger the caller is
    /// about to run. The runner's limits model follows `_limitsModel()`
    /// (agent-session.ts:612): the physical model that produced the latest
    /// response under a virtual selection.
    async fn sync_compaction_model(&self) {
        let selected = self.model();
        let limits_model = self
            .routed_model()
            .map(|routed| routed.model)
            .or_else(|| selected.clone());
        let (compaction, retry) = {
            let mut loader = lock(&self.inner.resource_loader);
            let settings = loader.settings_manager_mut();
            // Per-model token budgets resolve here (agent-session.ts:540 /
            // :1974-1975 / :2155 / :2271-2274 @ 46bde88a1 — the constructor
            // covers the first; `compact` / `check_compaction` sync before
            // every trigger, covering the rest). #8133.
            (
                settings.get_compaction_settings(selected.as_ref().map(compaction_model_ref)),
                retry_config_to_policy(settings.get_retry_settings()),
            )
        };
        let thinking_level = self.thinking_level();
        let mut runner = self.inner.compaction.lock().await;
        runner.set_model(limits_model);
        runner.set_settings(rpi_agent::compaction::CompactionSettings {
            enabled: compaction.enabled,
            reserve_tokens: compaction.reserve_tokens,
            keep_recent_tokens: compaction.keep_recent_tokens,
        });
        runner.set_retry(retry);
        runner.set_thinking_level(thinking_level);
    }

    /// `cycleModel` (agent-session.ts:1700-1712 @ 2ff8ba622): session-only by
    /// default; persist via [`ModelMutationOptions::persist`].
    pub async fn cycle_model(
        &self,
        direction: CycleDirection,
    ) -> Result<Option<ModelCycleResult>, RpiError> {
        self.cycle_model_with_options(direction, ModelMutationOptions::default())
            .await
    }

    /// `cycleModel(direction, options)` — the persist-gated implementation.
    pub async fn cycle_model_with_options(
        &self,
        direction: CycleDirection,
        options: ModelMutationOptions,
    ) -> Result<Option<ModelCycleResult>, RpiError> {
        if !lock(&self.inner.scoped_models).is_empty() {
            return self.cycle_scoped_model(direction, options).await;
        }
        self.cycle_available_model(direction, options).await
    }

    async fn cycle_scoped_model(
        &self,
        direction: CycleDirection,
        options: ModelMutationOptions,
    ) -> Result<Option<ModelCycleResult>, RpiError> {
        let scoped = lock(&self.inner.scoped_models).clone();
        let mut authenticated = Vec::new();
        for scoped_model in scoped {
            if self
                .inner
                .model_runtime
                .check_auth(&scoped_model.model.provider)
                .await
                .map_err(|error| RpiError::Session(error.message))?
                .is_some()
            {
                authenticated.push(scoped_model);
            }
        }
        if authenticated.len() <= 1 {
            return Ok(None);
        }

        let current_model = self.model();
        let current_index = authenticated
            .iter()
            .position(|sm| models_are_equal(Some(&sm.model), current_model.as_ref()))
            .unwrap_or(0);
        let len = authenticated.len();
        let next_index = match direction {
            CycleDirection::Forward => (current_index + 1) % len,
            CycleDirection::Backward => (current_index + len - 1) % len,
        };
        let next = authenticated[next_index].clone();
        let thinking_level =
            self.thinking_level_for_model_switch(Some(&next.model), next.thinking_level);
        let previous_model = self.model();

        self.inner.agent.set_model(next.model.clone());
        self.sync_compaction_model().await;
        self.sync_session_env();
        let result = lock(&self.inner.session_manager)
            .append_model_change(&next.model.provider, &next.model.id);
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
        if options.persist {
            lock(&self.inner.resource_loader)
                .settings_manager_mut()
                .set_default_model_and_provider(&next.model.provider, &next.model.id);
            self.add_persisted_default_to_non_empty_scope(&next.model);
        }
        // Apply thinking level for the new model; model persistence does
        // not implicitly rewrite the global thinking default (2ff8ba622).
        self.set_thinking_level(thinking_level);
        self.emit_model_select(previous_model, &next.model, "cycle")
            .await;

        Ok(Some(ModelCycleResult {
            model: next.model,
            thinking_level: self.thinking_level(),
            is_scoped: true,
        }))
    }

    async fn cycle_available_model(
        &self,
        direction: CycleDirection,
        options: ModelMutationOptions,
    ) -> Result<Option<ModelCycleResult>, RpiError> {
        let available = self
            .inner
            .model_runtime
            .get_available(None)
            .await
            .map_err(|error| RpiError::Session(error.message))?;
        if available.len() <= 1 {
            return Ok(None);
        }

        let current_model = self.model();
        let current_index = available
            .iter()
            .position(|m| models_are_equal(Some(m), current_model.as_ref()))
            .unwrap_or(0);
        let len = available.len();
        let next_index = match direction {
            CycleDirection::Forward => (current_index + 1) % len,
            CycleDirection::Backward => (current_index + len - 1) % len,
        };
        let next_model = available[next_index].clone();
        let thinking_level = self.thinking_level_for_model_switch(Some(&next_model), None);
        let previous_model = self.model();

        self.inner.agent.set_model(next_model.clone());
        self.sync_compaction_model().await;
        self.sync_session_env();
        let result = lock(&self.inner.session_manager)
            .append_model_change(&next_model.provider, &next_model.id);
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
        if options.persist {
            lock(&self.inner.resource_loader)
                .settings_manager_mut()
                .set_default_model_and_provider(&next_model.provider, &next_model.id);
            self.add_persisted_default_to_non_empty_scope(&next_model);
        }
        self.set_thinking_level(thinking_level);
        self.emit_model_select(previous_model, &next_model, "cycle")
            .await;

        Ok(Some(ModelCycleResult {
            model: next_model,
            thinking_level: self.thinking_level(),
            is_scoped: false,
        }))
    }

    // ==================================================================
    // Thinking level management
    // ==================================================================

    /// `setThinkingLevel` (agent-session.ts:1793-1818 @ 2ff8ba622):
    /// session-only by default — persists the REQUESTED level to global
    /// defaults only when `options.persist` (Ctrl+S).
    pub fn set_thinking_level(&self, level: ThinkingLevel) {
        self.set_thinking_level_with_options(level, ModelMutationOptions::default());
    }

    /// `setThinkingLevel(level, options)` — the persist-gated implementation.
    pub fn set_thinking_level_with_options(
        &self,
        level: ThinkingLevel,
        options: ModelMutationOptions,
    ) {
        let available_levels = self.get_available_thinking_levels();
        let effective = if available_levels.contains(&level) {
            level
        } else {
            match self.model() {
                Some(model) => clamp_thinking_level(&model, level),
                None => ThinkingLevel::Off,
            }
        };

        let previous_level = self.inner.agent.state().thinking_level;
        let is_changing = effective != previous_level;
        self.inner.agent.set_thinking_level(effective);
        self.sync_session_env();

        if options.persist {
            lock(&self.inner.resource_loader)
                .settings_manager_mut()
                .set_default_thinking_level(level);
        }

        if is_changing {
            let level_str = thinking_level_str(effective);
            let result = lock(&self.inner.session_manager).append_thinking_level_change(level_str);
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
            self.emit(AgentSessionEvent::Session(
                SessionEvent::ThinkingLevelChanged { level: effective },
            ));
            // `void this._extensionRunner.emit(...)` (agent-session.ts:1693).
            // The spawn must survive callers WITHOUT a runtime context:
            // TUI key callbacks (cycle_thinking_level, the thinking
            // selector) run on the off-runtime driver thread, where
            // `Handle::try_current()` fails — dropping the spawn silently
            // lost the event for every subscriber. Drive it on a dedicated
            // current-thread runtime in that case (the spawn_async
            // fallback precedent, commands_selectors.rs:261-275).
            let runner = self.runner();
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(async move {
                        runner.emit("thinking_level_select").await;
                    });
                }
                Err(_) => {
                    std::thread::spawn(move || {
                        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        else {
                            return;
                        };
                        runtime.block_on(async move {
                            runner.emit("thinking_level_select").await;
                        });
                    });
                }
            }
        }
    }

    /// `cycleThinkingLevel` (agent-session.ts:1825-1839 @ 2ff8ba622):
    /// session-only by default; persist via
    /// [`cycle_thinking_level_with_options`].
    pub fn cycle_thinking_level(&self) -> Option<ThinkingLevel> {
        self.cycle_thinking_level_with_options(ModelMutationOptions::default())
    }

    /// `cycleThinkingLevel(options)` — the persist-gated implementation.
    pub fn cycle_thinking_level_with_options(
        &self,
        options: ModelMutationOptions,
    ) -> Option<ThinkingLevel> {
        if !self.supports_thinking() {
            return None;
        }
        let levels = self.get_available_thinking_levels();
        // `indexOf` miss yields -1 upstream, so (-1 + 1) % len = 0 — the
        // first level, not the second (agent-session.ts:1709-1710).
        let next_level = match levels.iter().position(|l| *l == self.thinking_level()) {
            Some(current_index) => levels[(current_index + 1) % levels.len()],
            None => levels[0],
        };
        self.set_thinking_level_with_options(next_level, options);
        Some(next_level)
    }

    // ------------------------------------------------------------------
    // Permission mode (V16-05 FR-B; rpi-own)
    // ------------------------------------------------------------------

    /// Permission mode getter (V16-05 FR-B R4; the `getMode` host call).
    ///
    /// Non-interactive sessions (`extension_mode != Interactive`) always
    /// answer [`PermissionMode::Default`]: the mode is an interactive-session
    /// concept (task §8-5 implementation-time decision).
    pub fn permission_mode(&self) -> PermissionMode {
        if self.extension_mode() != ExtensionMode::Interactive {
            return PermissionMode::Default;
        }
        *lock(&self.inner.permission_mode)
    }

    /// `setMode(mode)` (V16-05 FR-B R4): store the value and dispatch
    /// `mode_change` when it actually changes. Unknown wire values are
    /// rejected by the caller; a no-op in non-interactive sessions (see
    /// [`Self::permission_mode`]). The interactive keybinding and the host
    /// call share this single path.
    pub fn set_permission_mode(&self, mode: PermissionMode) {
        if self.extension_mode() != ExtensionMode::Interactive {
            return;
        }
        let previous = {
            let mut current = lock(&self.inner.permission_mode);
            if *current == mode {
                return;
            }
            let previous = *current;
            *current = mode;
            previous
        };
        self.dispatch_permission_mode_change(previous, mode);
    }

    /// Cycle `Default` ↔ `Plan` (`app.mode.cycle`, V16-05 FR-B R1) and
    /// return the resulting mode.
    pub fn cycle_permission_mode(&self) -> PermissionMode {
        let next = self.permission_mode().cycle();
        self.set_permission_mode(next);
        next
    }

    /// Dispatch a `mode_change` transition (V16-05 FR-B R3). Spawning
    /// mirrors the `thinking_level_select` path: keybinding callbacks run
    /// on the off-runtime driver thread, where `Handle::try_current()`
    /// fails, so a dedicated current-thread runtime carries the spawn.
    fn dispatch_permission_mode_change(&self, from: PermissionMode, to: PermissionMode) {
        let runner = self.runner();
        let payload = serde_json::json!({
            "from": from.as_str(),
            "to": to.as_str(),
        });
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    runner.emit_event("mode_change", payload).await;
                });
            }
            Err(_) => {
                std::thread::spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(async move {
                        runner.emit_event("mode_change", payload).await;
                    });
                });
            }
        }
    }

    /// Session-reset notification (V16-05 FR-B R3): a fresh session starts
    /// `Default`; when the outgoing session was in `Plan`, subscribers get
    /// the `plan → default` transition so plan-mode extensions drop their
    /// exposure snapshot and guidance injection. The stored state is
    /// already `Default` — this only dispatches the event.
    pub fn notify_permission_mode_reset(&self, from: PermissionMode) {
        if from != PermissionMode::Default {
            self.dispatch_permission_mode_change(from, PermissionMode::Default);
        }
    }

    // ------------------------------------------------------------------
    // Usage-provider registry (V16-05 FR-A; rpi-own)
    // ------------------------------------------------------------------

    /// The session's usage-provider registry, created lazily on first use.
    /// The settings closure reads the live settings manager, so hot-reloaded
    /// `usage.*` edits apply to the next call; the agent directory anchors
    /// the `usage-providers/` user script directory.
    pub fn usage_registry(&self) -> Arc<crate::core::usage_providers::UsageProviderRegistry> {
        self.inner
            .usage_registry
            .get_or_init(|| {
                let agent_dir = lock(&self.inner.resource_loader).agent_dir().to_path_buf();
                let weak = self.downgrade();
                let settings = Arc::new(move || {
                    weak.upgrade()
                        .map(|session| {
                            session.settings_manager(|manager| manager.get_usage_settings())
                        })
                        .unwrap_or_default()
                });
                let credentials: Arc<dyn crate::core::usage_providers::UsageCredentialResolver> =
                    Arc::new(
                        crate::core::usage_providers::SessionUsageCredentialResolver::new(
                            self.downgrade(),
                        ),
                    );
                Arc::new(crate::core::usage_providers::UsageProviderRegistry::new(
                    agent_dir,
                    self.inner.cwd.clone(),
                    settings,
                    credentials,
                ))
            })
            .clone()
    }

    /// `getAvailableThinkingLevels` (agent-session.ts:1721-1724).
    pub fn get_available_thinking_levels(&self) -> Vec<ThinkingLevel> {
        match self.model() {
            None => THINKING_LEVELS.to_vec(),
            Some(model) => get_supported_thinking_levels(&model),
        }
    }

    /// `supportsThinking` (agent-session.ts:1729-1731).
    pub fn supports_thinking(&self) -> bool {
        self.model().map(|model| model.reasoning).unwrap_or(false)
    }

    /// `_getThinkingLevelForModelSwitch` (agent-session.ts:1850-1864 @
    /// 2ff8ba622 + 5133c9284): explicit scoped level > per-model override
    /// for the TARGET model > settings default > session level > default.
    fn thinking_level_for_model_switch(
        &self,
        target_model: Option<&Model>,
        explicit_level: Option<ThinkingLevel>,
    ) -> ThinkingLevel {
        if let Some(level) = explicit_level {
            return level;
        }
        // Per-model default takes priority when switching to a model that
        // has one (2ff8ba622).
        if let Some(model) = target_model
            && let Some(per_model) = lock(&self.inner.resource_loader)
                .settings_manager()
                .get_model_thinking_level(&model.provider, &model.id)
        {
            return per_model;
        }
        lock(&self.inner.resource_loader)
            .settings_manager()
            .get_default_thinking_level()
            .or_else(|| Some(self.thinking_level()))
            .unwrap_or(crate::core::model_resolver::DEFAULT_THINKING_LEVEL)
    }

    // ==================================================================
    // Queue mode management
    // ==================================================================

    /// `setSteeringMode` (agent-session.ts:1760-1763).
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner.agent.set_steering_mode(mode);
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .set_steering_mode(mode);
    }

    /// `setFollowUpMode` (agent-session.ts:1769-1772).
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner.agent.set_follow_up_mode(mode);
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .set_follow_up_mode(mode);
    }

    // ==================================================================
    // Compaction
    // ==================================================================

    /// `_disconnectFromAgent` (agent-session.ts:814-818): disconnect from
    /// agent events during disposal only (no longer used during compaction
    /// per e56893f4c — manual compaction already waits for the active run to
    /// settle, and summary generation does not emit Agent events).
    fn disconnect_from_agent(&self) {
        if let Some(unsubscribe) = lock(&self.inner.unsubscribe_agent).take() {
            unsubscribe();
        }
    }

    /// `compact` (agent-session.ts:1783-1925). Per e56893f4c the agent-event
    /// subscription is NOT disconnected during compaction: manual compaction
    /// waits for the active run to settle, and summary generation does not
    /// emit Agent events, so concurrent events should be preserved rather
    /// than dropped.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
    ) -> Result<CompactionResult, RpiError> {
        // S45: capture before abort() emits agent_end and clears the
        // extension's active-parent bit. An already-requested user abort is
        // Esc, not a compaction interruption.
        let interrupted = self.is_streaming() && !self.is_abort_requested();
        self.abort().await;
        self.sync_compaction_model().await;
        let result = {
            let mut runner = self.inner.compaction.lock().await;
            runner.set_manual_interrupted(interrupted);
            let result = runner.compact(custom_instructions).await;
            // V19-03 S45: emit after the lock is released so `ctx.isIdle`
            // already reflects the completed compaction.
            let pending = runner.take_pending_session_compact();
            let failed = runner.take_pending_session_compact_failed();
            drop(runner);
            self.emit_pending_session_compact(pending).await;
            self.emit_pending_session_compact_failed(failed).await;
            result
        };
        // `_clearManualCompactionState` (agent-session.ts:1926-1929
        // @ 9841914): resolve a pending `waitForIdle` when the manual
        // compaction releases the runner — `isIdle` covers the compaction
        // lock (#8920), so without this wake an abort() concurrent with
        // the compaction would sleep forever.
        self.resolve_idle_wait_if_idle();
        result
    }

    /// `_checkCompaction` trigger (agent-session.ts:1953-2042). The
    /// `finally` block (agent-session.ts:2427-2430 @ 9841914) resolves a
    /// pending `waitForIdle` once the auto compaction releases the runner.
    async fn check_compaction(
        &self,
        assistant_message: &AssistantMessage,
        skip_aborted_check: bool,
    ) -> bool {
        self.sync_compaction_model().await;
        let mut runner = self.inner.compaction.lock().await;
        let outcome = runner
            .check_compaction(assistant_message, skip_aborted_check)
            .await;
        let pending = runner.take_pending_session_compact();
        let failed = runner.take_pending_session_compact_failed();
        drop(runner);
        self.emit_pending_session_compact(pending).await;
        self.emit_pending_session_compact_failed(failed).await;
        self.resolve_idle_wait_if_idle();
        outcome
    }

    /// `abortCompaction` (agent-session.ts:1938-1941). Cancels both the
    /// manual and the auto controller through the shared cells, so it also
    /// works while a compaction holds the runner mutex (upstream aborts the
    /// AbortControllers directly).
    pub fn abort_compaction(&self) {
        if let Some(token) = lock(&self.inner.compaction_abort).as_ref() {
            token.cancel();
        }
        if let Some(token) = lock(&self.inner.auto_compaction_abort).as_ref() {
            token.cancel();
        }
    }

    /// `abortBranchSummary` (agent-session.ts:2107-2108, bea67d90d/#8920):
    /// cancel an in-flight branch summary generation.
    pub fn abort_branch_summary(&self) {
        self.inner
            .navigation_generation
            .fetch_add(1, Ordering::SeqCst);
        if let Some(token) = lock(&self.inner.branch_summary_abort).as_ref() {
            token.cancel();
        }
    }

    /// `setAutoCompactionEnabled` (agent-session.ts:2220-2222).
    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .set_compaction_enabled(enabled);
    }

    pub fn auto_compaction_enabled(&self) -> bool {
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .get_compaction_enabled()
    }

    // ==================================================================
    // Auto-retry
    // ==================================================================

    /// `_isRetryableError` (agent-session.ts:2634-2638).
    fn is_retryable_error(&self, message: &AssistantMessage) -> bool {
        let context_window = self
            .model()
            .map(|model| u64::from(model.context_window))
            .unwrap_or(0);
        if is_context_overflow(message, Some(context_window)) {
            return false;
        }
        is_retryable_assistant_error(message)
    }

    /// `_prepareRetry` (agent-session.ts:2675-2725).
    async fn prepare_retry(&self, message: &AssistantMessage) -> bool {
        let settings = lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .get_retry_settings();
        if !settings.enabled {
            return false;
        }

        let attempt = self.retry_attempt() + 1;
        if u64::from(attempt) > settings.max_retries {
            // Preserve the completed attempt count for the final failure
            // event (agent-session.ts:2683-2687).
            return false;
        }
        self.set_retry_attempt(attempt);

        // #8826 (c37b0e03b): backoff is capped by `retry.maxAgentDelayMs`
        // (default 60s) — `retryDelayMs(settings, attempt)` upstream.
        let delay_ms = rpi_ai::utils::retry::retry_delay_ms(
            settings.base_delay_ms,
            Some(settings.max_agent_delay_ms),
            attempt,
        );

        self.emit(AgentSessionEvent::Session(SessionEvent::AutoRetryStart {
            attempt,
            max_attempts: settings.max_retries as u32,
            delay_ms,
            error_message: message
                .error_message
                .clone()
                .unwrap_or_else(|| "Unknown error".to_owned()),
        }));

        // Remove the error message from agent state (kept in the session).
        let mut messages = self.inner.agent.state().messages;
        if matches!(messages.last(), Some(AgentMessage::Assistant(_))) {
            messages.pop();
            self.inner.agent.set_messages(messages);
        }

        // Keep the failed attempt in raw history while durably omitting it
        // from model projection (`_omitRecoveryAttempt`, agent-session.ts:3738
        // @ b4afdddf).
        self.omit_recovery_attempt(message);

        let token = CancellationToken::new();
        *lock(&self.inner.retry_abort) = Some(token.clone());
        let cancelled = tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => false,
            () = token.cancelled() => true,
        };
        *lock(&self.inner.retry_abort) = None;

        if cancelled {
            // Aborted during the backoff sleep — emit end event so UI can
            // clean up (agent-session.ts @ de2de549b deduplicated this into
            // `_finishCancelledRetry`).
            self.finish_cancelled_retry();
            return false;
        }
        true
    }

    /// `abortRetry` (agent-session.ts:2730-2732).
    pub fn abort_retry(&self) {
        if let Some(token) = lock(&self.inner.retry_abort).take() {
            token.cancel();
        }
    }

    /// `get isRetrying` (agent-session.ts:2735-2737).
    pub fn is_retrying(&self) -> bool {
        lock(&self.inner.retry_abort).is_some()
    }

    pub fn auto_retry_enabled(&self) -> bool {
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .get_retry_enabled()
    }

    /// `setAutoRetryEnabled` (agent-session.ts:2747-2749).
    pub fn set_auto_retry_enabled(&self, enabled: bool) {
        lock(&self.inner.resource_loader)
            .settings_manager_mut()
            .set_retry_enabled(enabled);
    }

    // ==================================================================
    // Bash execution
    // ==================================================================

    /// `executeBash` (agent-session.ts:2764-2796).
    pub async fn execute_bash(
        &self,
        command: &str,
        options: ExecuteBashOptions,
    ) -> Result<BashResult, RpiError> {
        let token = CancellationToken::new();
        let token_id = self.inner.next_listener_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.bash_tokens).push((token_id, token.clone()));

        // Apply command prefix if configured (agent-session.ts:2773-2775).
        let (prefix, shell_path) = {
            let mut loader = lock(&self.inner.resource_loader);
            let settings = loader.settings_manager_mut();
            (
                settings.get_shell_command_prefix(),
                settings.get_shell_path(),
            )
        };
        let resolved_command = match prefix {
            Some(prefix) => format!("{prefix}\n{command}"),
            None => command.to_owned(),
        };

        let session = self.clone();
        let id = options.id.clone();
        let on_chunk = options.on_chunk;
        let cwd = lock(&self.inner.session_manager).get_cwd().to_path_buf();
        let operations = crate::tools::bash::create_local_bash_operations_with_tracker(
            shell_path,
            self.inner.shell_tracker.clone(),
        );

        let result = execute_bash(
            &resolved_command,
            &cwd,
            operations.as_ref(),
            BashExecutorOptions {
                on_chunk: Some(Box::new(move |delta: &str| {
                    if let Some(on_chunk) = &on_chunk {
                        on_chunk(delta);
                    }
                    session.emit(AgentSessionEvent::Session(
                        SessionEvent::BashExecutionUpdate {
                            id: id.clone(),
                            delta: delta.to_owned(),
                        },
                    ));
                })),
                signal: token.clone(),
            },
        )
        .await;

        lock(&self.inner.bash_tokens).retain(|(id, _)| *id != token_id);

        match result {
            Ok(result) => {
                self.record_bash_result(command, &result, options.exclude_from_context);
                Ok(result)
            }
            Err(error) => Err(RpiError::Session(error.to_string())),
        }
    }

    /// `recordBashResult` (agent-session.ts:2802-2826).
    pub fn record_bash_result(
        &self,
        command: &str,
        result: &BashResult,
        exclude_from_context: bool,
    ) {
        let message = BashExecutionMessage {
            role: rpi_agent::messages::BashExecutionRole::BashExecution,
            command: command.to_owned(),
            output: result.output.clone(),
            exit_code: result.exit_code,
            cancelled: result.cancelled,
            truncated: result.truncated,
            full_output_path: result
                .full_output_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            full_output_error: result.full_output_error.clone(),
            timestamp: now_millis(),
            exclude_from_context: if exclude_from_context {
                Some(true)
            } else {
                None
            },
        };

        if self.is_streaming() {
            lock(&self.inner.pending_bash_messages).push(message);
        } else {
            let mut messages = self.inner.agent.state().messages;
            messages.push(AgentMessage::BashExecution(message.clone()));
            self.inner.agent.set_messages(messages);
            let result = lock(&self.inner.session_manager)
                .append_message(AgentMessage::BashExecution(message));
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
        }
    }

    /// `abortBash` (agent-session.ts:2831-2835).
    pub fn abort_bash(&self) {
        for (_, token) in lock(&self.inner.bash_tokens).iter() {
            token.cancel();
        }
    }

    /// `get isBashRunning` (agent-session.ts:2838-2840).
    pub fn is_bash_running(&self) -> bool {
        !lock(&self.inner.bash_tokens).is_empty()
    }

    pub fn has_pending_bash_messages(&self) -> bool {
        !lock(&self.inner.pending_bash_messages).is_empty()
    }

    /// `_flushPendingBashMessages` (agent-session.ts:2851-2863).
    fn flush_pending_bash_messages(&self) {
        let pending: Vec<BashExecutionMessage> =
            std::mem::take(&mut *lock(&self.inner.pending_bash_messages));
        if pending.is_empty() {
            return;
        }
        for message in pending {
            let mut messages = self.inner.agent.state().messages;
            messages.push(AgentMessage::BashExecution(message.clone()));
            self.inner.agent.set_messages(messages);
            let result = lock(&self.inner.session_manager)
                .append_message(AgentMessage::BashExecution(message));
            if let Err(error) = result {
                tracing::warn!("session append failed: {error}");
            }
        }
    }

    // ==================================================================
    // Session management
    // ==================================================================

    /// `setSessionName` (agent-session.ts:2872-2877).
    pub fn set_session_name(&self, name: &str) {
        let result = lock(&self.inner.session_manager).append_session_info(name);
        if let Err(error) = result {
            tracing::warn!("session append failed: {error}");
        }
        let name = lock(&self.inner.session_manager).get_session_name();
        self.emit(AgentSessionEvent::Session(
            SessionEvent::SessionInfoChanged { name },
        ));
        // `void this._extensionRunner.emit(event)` (agent-session.ts:2876).
        let runner = self.runner();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                runner.emit("session_info_changed").await;
            });
        }
    }

    // ==================================================================
    // Tree navigation
    // ==================================================================

    /// `navigateTree` (agent-session.ts:2894-3080), T10 subset (extension
    /// hooks via the no-op seam).
    pub async fn navigate_tree(
        &self,
        target_id: &str,
        options: NavigateTreeOptions,
    ) -> Result<NavigateTreeResult, RpiError> {
        // `_branchSummaryAbortController` lifecycle (agent-session.ts:3162
        // + finally): set before the summarization phase, cleared on every
        // exit path — the wrapper guarantees the clear (bea67d90d/#8920).
        let result = self.navigate_tree_inner(target_id, options).await;
        *lock(&self.inner.branch_summary_abort) = None;
        // `navigateTree` finally (agent-session.ts:3300-3303 @ 9841914):
        // clearing the branch-summary cell can flip `isIdle` to true —
        // resolve a pending `waitForIdle` (e.g. a concurrent abort()).
        self.resolve_idle_wait_if_idle();
        result
    }

    async fn navigate_tree_inner(
        &self,
        target_id: &str,
        options: NavigateTreeOptions,
    ) -> Result<NavigateTreeResult, RpiError> {
        // e687434a6 (#9179): reject navigation while a response streams or a
        // compaction/branch-summary holds the runner — the tree selector
        // would otherwise swap the leaf out from under the progress UI
        // (agent-session.ts:3261-3268 @ 19451accd; the wrapper's abort-cell
        // clear + idle resolve still run on this early return, mirroring
        // the upstream `finally`).
        if self.is_streaming() {
            return Err(RpiError::Session(
                "Wait for the current response to finish before navigating the session tree."
                    .to_owned(),
            ));
        }
        if self.is_compacting() {
            return Err(RpiError::Session(
                "Wait for the current compaction or tree navigation to finish before navigating the session tree."
                    .to_owned(),
            ));
        }

        let navigation_generation = self
            .inner
            .navigation_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        let old_leaf_id = lock(&self.inner.session_manager)
            .get_leaf_id()
            .map(str::to_owned);

        let target_entry = {
            let session = lock(&self.inner.session_manager);
            session.get_entry(target_id)
        };
        let Some(target_entry) = target_entry else {
            return Err(RpiError::Session(format!("Entry {target_id} not found")));
        };
        let target = resolve_tree_navigation_target(
            target_entry
                .known()
                .ok_or_else(|| RpiError::Session(format!("Entry {target_id} not found")))?,
        );

        // No-op only when the selected entry is the leaf and stays the leaf. A
        // user or custom message at the leaf moves it to the parent; one whose
        // parent is the leaf still returns its text for the editor
        // (agent-session.ts:4234-4238 @ 23b38e60).
        if Some(target_id) == old_leaf_id.as_deref()
            && target.new_leaf_id.as_deref() == Some(target_id)
        {
            return Ok(NavigateTreeResult::default());
        }

        if options.summarize && self.model().is_none() {
            return Err(RpiError::Session(
                "No model available for summarization".to_owned(),
            ));
        }

        // Collect entries to summarize (old leaf → common ancestor with the
        // new leaf). A selected user or custom message leaves the context too,
        // so it is summarized with the rest of the branch
        // (agent-session.ts:4245-4250 @ 23b38e60).
        let (old_path, target_path) = {
            let session = lock(&self.inner.session_manager);
            let typed = |entries: Vec<StoredEntry>| {
                entries
                    .iter()
                    .filter_map(|entry| entry.known().cloned())
                    .collect::<Vec<SessionEntry>>()
            };
            let target_path = match target.new_leaf_id.as_deref() {
                // The root has an empty path (getBranch(undefined) would
                // return the current branch).
                None => Vec::new(),
                Some(new_leaf_id) => typed(session.get_branch(Some(new_leaf_id))),
            };
            (typed(session.get_branch(None)), target_path)
        };
        let CollectEntriesResult {
            entries: entries_to_summarize,
            ..
        } = collect_entries_for_branch_summary(&old_path, old_leaf_id.as_deref(), &target_path);

        let mut custom_instructions = options.custom_instructions.clone();
        let mut replace_instructions = options.replace_instructions;
        let mut label = options.label.clone();

        let token = CancellationToken::new();
        // Register the branch-summary abort cell (agent-session.ts:3162:
        // `this._branchSummaryAbortController = new AbortController()`);
        // cleared in every exit path below (upstream `finally`).
        *lock(&self.inner.branch_summary_abort) = Some(token.clone());

        // session_before_tree extension event (no-op seam).
        let mut extension_summary = None;
        let mut from_extension = false;
        if self.runner().has_handlers("session_before_tree")
            && let Some(result) = self.runner().emit_session_before_tree().await
        {
            if result.cancel == Some(true) {
                return Ok(NavigateTreeResult {
                    cancelled: true,
                    ..Default::default()
                });
            }
            if let Some(summary) = result.summary.filter(|_| options.summarize) {
                extension_summary = Some(summary);
                from_extension = true;
            }
            if result.custom_instructions.is_some() {
                custom_instructions = result.custom_instructions;
            }
            if let Some(replace) = result.replace_instructions {
                replace_instructions = replace;
            }
            if result.label.is_some() {
                label = result.label;
            }
        }

        // Run the default summarizer if needed (agent-session.ts:2975-3011).
        let mut summary_text: Option<String> = None;
        let mut summary_details: Option<serde_json::Value> = None;
        let mut summary_usage: Option<Usage> = None;
        if options.summarize && !entries_to_summarize.is_empty() && extension_summary.is_none() {
            // V16-12 FR-B R6: route the summary model first under a virtual
            // selection (`_getSummarizationRequestAuth`, agent-session.ts:549-568).
            let (summary_model, summary_thinking_level) = self.summarization_model().await?;
            let mut model = summary_model.ok_or_else(|| {
                RpiError::Session("No model available for summarization".to_owned())
            })?;
            let summary_auth = match self.inner.model_runtime.get_auth(&model, None).await {
                Ok(auth) => auth,
                Err(error) if token.is_cancelled() => return Err(RpiError::Session(error.message)),
                Err(_) => None,
            };
            let (api_key, headers, env) = match summary_auth {
                Some(result) => {
                    if let Some(base_url) = result.auth.base_url {
                        model.base_url = base_url;
                    }
                    (
                        result.auth.api_key,
                        result.auth.headers.map(|headers| {
                            headers
                                .into_iter()
                                .filter(|(_, value)| value.is_some())
                                .collect()
                        }),
                        result.env,
                    )
                }
                None => (None, None, None),
            };
            let reserve_tokens = lock(&self.inner.resource_loader)
                .settings_manager_mut()
                .get_branch_summary_settings()
                .reserve_tokens;
            let session = self.clone();
            let callbacks = summarization_retry_callbacks(
                move |event| session.emit(AgentSessionEvent::Compaction(Box::new(event))),
                RetrySourceRef::BranchSummary,
            );
            let result = generate_branch_summary(
                &entries_to_summarize,
                &GenerateBranchSummaryOptions {
                    model: &model,
                    stream_fn: &self.inner.agent.stream_function,
                    args: &SummarizationArgs {
                        signal: Some(token.clone()),
                        thinking_level: Some(summary_thinking_level),
                        api_key,
                        headers,
                        env,
                        retry: {
                            let mut loader = lock(&self.inner.resource_loader);
                            retry_config_to_policy(
                                loader.settings_manager_mut().get_retry_settings(),
                            )
                        },
                    },
                    custom_instructions: custom_instructions.as_deref(),
                    replace_instructions,
                    reserve_tokens,
                    callbacks: Some(&callbacks),
                },
            )
            .await;
            if result.aborted == Some(true) {
                return Ok(NavigateTreeResult {
                    cancelled: true,
                    aborted: true,
                    ..Default::default()
                });
            }
            if let Some(error) = result.error {
                return Err(RpiError::Session(error));
            }
            summary_text = result.summary;
            summary_usage = result.usage;
            summary_details = Some(serde_json::json!({
                "readFiles": result.read_files,
                "modifiedFiles": result.modified_files,
            }));
        } else if let Some(extension_summary) = extension_summary {
            summary_text = Some(extension_summary.summary);
            summary_details = extension_summary.details;
            summary_usage = extension_summary.usage;
        }

        if self.inner.navigation_generation.load(Ordering::SeqCst) != navigation_generation {
            return Ok(NavigateTreeResult {
                cancelled: true,
                aborted: true,
                ..Default::default()
            });
        }

        // Determine the new leaf position (agent-session.ts:3013-3028).
        let (new_leaf_id, editor_text) = (target.new_leaf_id.clone(), target.editor_text.clone());

        // Switch leaf (with or without summary).
        let mut summary_entry_id: Option<String> = None;
        {
            let mut session = lock(&self.inner.session_manager);
            if let Some(summary) = &summary_text {
                let id = session.branch_with_summary(
                    new_leaf_id.as_deref(),
                    summary,
                    summary_details.clone(),
                    Some(from_extension),
                    summary_usage.clone(),
                )?;
                summary_entry_id = Some(id.clone());
                if let Some(label) = &label {
                    session.append_label_change(&id, Some(label))?;
                }
            } else if new_leaf_id.is_none() {
                session.reset_leaf();
            } else if let Some(new_leaf) = &new_leaf_id {
                session.branch(new_leaf)?;
            }
            if label.is_some() && summary_text.is_none() {
                session.append_label_change(target_id, label.as_deref())?;
            }
        }

        // Update agent state; restore the tool loadout the transcript
        // declares (agent-session.ts:3431-3434 @ #9548).
        let session_context = lock(&self.inner.session_manager).build_session_context();
        self.inner.agent.set_messages(session_context.messages);
        self.restore_tools_from_transcript(&[]);

        // `session_tree` payload (agent-session.ts:3288-3295 @ 9841914): the
        // post-navigation leaf, the pre-navigation leaf, and — only when a
        // branch summary was written — the saved summary entry plus
        // `fromExtension`. TE21 consumes `newLeafId` to rebuild the active
        // branch for session-scoped approvals.
        let (new_leaf_id, summary_entry) = {
            let session = lock(&self.inner.session_manager);
            let new_leaf_id = session.get_leaf_id().map(str::to_owned);
            let summary_entry = summary_entry_id
                .as_deref()
                .and_then(|id| session.get_entry(id))
                .map(|entry| entry.raw_value().clone());
            (new_leaf_id, summary_entry)
        };
        let mut payload = serde_json::json!({
            "type": "session_tree",
            "newLeafId": new_leaf_id,
            "oldLeafId": old_leaf_id,
        });
        if let Some(entry) = summary_entry {
            payload["summaryEntry"] = entry;
            payload["fromExtension"] = serde_json::Value::Bool(from_extension);
        }
        self.runner().emit_event("session_tree", payload).await;

        Ok(NavigateTreeResult {
            editor_text,
            cancelled: false,
            aborted: false,
            summary_entry_id,
        })
    }

    /// `getUserMessagesForForking` (agent-session.ts:3085-3100).
    pub fn get_user_messages_for_forking(&self) -> Vec<(String, String)> {
        let session = lock(&self.inner.session_manager);
        let mut result = Vec::new();
        for entry in session.get_entries() {
            if let Some(SessionEntry::Message(message_entry)) = entry.known()
                && let AgentMessage::User(user) = &message_entry.message
            {
                let text = content_text_user(&user.content, "");
                if !text.is_empty() {
                    result.push((message_entry.id.clone(), text));
                }
            }
        }
        result
    }

    // ==================================================================
    // Statistics
    // ==================================================================

    /// `cacheWarmingStatus` getter (agent-session.ts:950-952, #9668):
    /// current cache-warming state and the policy inputs that produced it.
    pub fn cache_warming_status(&self) -> Option<crate::core::cache_warming::CacheWarmingStatus> {
        self.inner
            .cache_warmer
            .as_ref()
            .map(|warmer| warmer.status())
    }

    /// `setCacheWarmingMode` (agent-session.ts:953-957, #9668): persist the
    /// mode globally and immediately reconcile active warming.
    pub fn set_cache_warming_mode(&self, mode: crate::core::settings_manager::CacheWarmingMode) {
        self.settings_manager(|settings| settings.set_cache_warming_mode(mode));
        if let Some(cache_warmer) = &self.inner.cache_warmer {
            cache_warmer.on_mode_changed();
        }
    }

    /// `getSessionStats` (agent-session.ts:3107-3157).
    pub fn get_session_stats(&self) -> SessionStats {
        let mut user_messages = 0u64;
        let mut assistant_messages = 0u64;
        let mut tool_results = 0u64;
        let mut total_messages = 0u64;
        let mut tool_calls = 0u64;
        let mut totals: UsageTotals = create_usage_totals();

        for entry in lock(&self.inner.session_manager).get_entries() {
            add_stored_entry_usage(&mut totals, &entry);
            if let Some(SessionEntry::Message(message_entry)) = entry.known() {
                total_messages += 1;
                match &message_entry.message {
                    AgentMessage::User(_) => user_messages += 1,
                    AgentMessage::ToolResult(_) => {
                        tool_results += 1;
                    }
                    AgentMessage::Assistant(assistant) => {
                        assistant_messages += 1;
                        tool_calls += assistant
                            .content
                            .iter()
                            .filter(|c| matches!(c, rpi_ai::types::AssistantContent::ToolCall(_)))
                            .count() as u64;
                    }
                    _ => {}
                }
            }
        }

        SessionStats {
            session_file: self
                .session_file()
                .map(|p| p.to_string_lossy().into_owned()),
            session_id: self.session_id(),
            user_messages,
            assistant_messages,
            tool_calls,
            tool_results,
            total_messages,
            tokens: SessionTokenStats {
                input: totals.input,
                output: totals.output,
                cache_read: totals.cache_read,
                cache_write: totals.cache_write,
                total: totals.input + totals.output + totals.cache_read + totals.cache_write,
            },
            cost: totals.cost,
            context_usage: self.get_context_usage(),
        }
    }

    /// `getContextUsage` (agent-session.ts:3159-3203). The window follows
    /// `_limitsModel()` (agent-session.ts:612): the physical model that
    /// produced the latest response under a virtual selection.
    pub fn get_context_usage(&self) -> Option<ContextUsage> {
        let model = self
            .routed_model()
            .map(|routed| routed.model)
            .or_else(|| self.model())?;
        let context_window = u64::from(model.context_window);
        if context_window == 0 {
            return None;
        }

        // Only trust usage from an assistant that responded after the latest
        // compaction (agent-session.ts:3169-3193).
        let branch_entries = lock(&self.inner.session_manager).get_branch(None);
        let typed: Vec<SessionEntry> = branch_entries
            .iter()
            .filter_map(|entry| entry.known().cloned())
            .collect();
        let latest_compaction = rpi_agent::session::get_latest_compaction_entry(&typed);
        if let Some(compaction) = latest_compaction {
            let compaction_index = typed.iter().rposition(
                |entry| matches!(entry, SessionEntry::Compaction(c) if c.id == compaction.id),
            );
            let mut has_post_compaction_usage = false;
            if let Some(index) = compaction_index {
                for entry in typed.iter().skip(index + 1).rev() {
                    if let SessionEntry::Message(message_entry) = entry
                        && let AgentMessage::Assistant(assistant) = &message_entry.message
                        && assistant.stop_reason != StopReason::Aborted
                        && assistant.stop_reason != StopReason::Error
                    {
                        let context_tokens =
                            rpi_ai::utils::estimate::calculate_context_tokens(&assistant.usage);
                        if context_tokens > 0 {
                            has_post_compaction_usage = true;
                            break;
                        }
                    }
                }
            }
            if !has_post_compaction_usage {
                return Some(ContextUsage {
                    tokens: None,
                    context_window,
                    percent: None,
                });
            }
        }

        let estimate = estimate_context_tokens(&self.messages());
        let percent = (estimate.tokens as f64 / context_window as f64) * 100.0;
        Some(ContextUsage {
            tokens: Some(estimate.tokens),
            context_window,
            percent: Some(percent),
        })
    }

    // ==================================================================
    // Export
    // ==================================================================

    /// `exportToHtml` (agent-session.ts:3210-3231): theme from settings when
    /// it names a loadable theme, state slices from the agent. Synchronous —
    /// the upstream `async` only awaits the (pure CPU + file IO) export.
    ///
    /// Upstream also builds a `ToolHtmlRenderer` for extension custom tools
    /// (agent-session.ts:3217-3222); rpi has no JS tool renderers, so
    /// `renderedTools` is never emitted (export_html.rs module header).
    pub fn export_to_html(&self, output_path: Option<&str>) -> Result<String, RpiError> {
        let configured_theme_name = self.settings_manager(|settings| settings.get_theme());
        let theme_name = configured_theme_name
            .filter(|name| crate::core::themes::get_theme_by_name(name).is_some());

        let state = self.inner.agent.state();
        let tools = state
            .tools
            .iter()
            .map(|tool| crate::core::export_html::ExportToolInfo {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters().clone(),
            })
            .collect();

        let session_manager = lock(&self.inner.session_manager);
        crate::core::export_html::export_session_to_html(
            &session_manager,
            Some(state.system_prompt.clone()),
            Some(tools),
            &crate::core::export_html::ExportOptions {
                output_path: output_path.map(str::to_owned),
                theme_name,
            },
        )
    }

    /// `exportToJsonl` (agent-session.ts:3234-3265).
    pub fn export_to_jsonl(&self, output_path: Option<&str>) -> Result<PathBuf, RpiError> {
        let file_path = match output_path {
            Some(path) => crate::tools::path_utils::resolve_path(
                path,
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
            ),
            None => {
                let iso = now_iso8601_compact();
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("/"))
                    .join(format!("session-{iso}.jsonl"))
            }
        };
        if let Some(dir) = file_path.parent()
            && !dir.exists()
        {
            std::fs::create_dir_all(dir)?;
        }

        let session = lock(&self.inner.session_manager);
        let header = rpi_agent::session::FileEntry::Session(rpi_agent::session::SessionHeader {
            version: Some(rpi_agent::session::CURRENT_SESSION_VERSION),
            id: session.get_session_id().to_owned(),
            timestamp: crate::core::session_manager::now_iso8601(),
            cwd: session.get_cwd().to_string_lossy().into_owned(),
            parent_session: None,
        });

        let mut lines = vec![serde_json::to_string(&header)?];
        // Re-chain parentIds to form a linear sequence.
        let mut prev_id: Option<String> = None;
        for entry in session.get_branch(None) {
            let mut value = entry.raw_value().clone();
            if let Some(object) = value.as_object_mut() {
                match &prev_id {
                    Some(prev) => {
                        object.insert("parentId".to_owned(), serde_json::Value::from(prev.clone()));
                    }
                    None => {
                        object.insert("parentId".to_owned(), serde_json::Value::Null);
                    }
                }
            }
            lines.push(serde_json::to_string(&value)?);
            prev_id = Some(entry.id().to_owned());
        }

        std::fs::write(&file_path, format!("{}\n", lines.join("\n")))?;
        Ok(file_path)
    }

    // ==================================================================
    // Utilities
    // ==================================================================

    /// `getLastAssistantText` (agent-session.ts:3276-3298).
    pub fn get_last_assistant_text(&self) -> Option<String> {
        let last_assistant = self.messages().into_iter().rev().find(|message| {
            match message {
                AgentMessage::Assistant(assistant) => {
                    // Skip messages without text from a turn that did not end
                    // normally: aborted, failed or only calling tools
                    // (#12119, agent-session.ts @ fb0fe823) — `/copy` after Esc
                    // during a tool call or after a provider error copies the
                    // previous answer. A reply that ended normally stays the
                    // last reply even without text.
                    assistant.stop_reason == StopReason::Stop
                        || assistant.content.iter().any(|content| {
                            matches!(
                                content,
                                rpi_ai::types::AssistantContent::Text(text) if !text.text.trim().is_empty()
                            )
                        })
                }
                _ => false,
            }
        });
        let AgentMessage::Assistant(assistant) = last_assistant? else {
            return None;
        };
        let mut text = String::new();
        for content in &assistant.content {
            if let rpi_ai::types::AssistantContent::Text(text_content) = content {
                text.push_str(&text_content.text);
            }
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    // ==================================================================
    // Extension system
    // ==================================================================

    /// `bindExtensions` (agent-session.ts:2229-2252), T10 subset.
    pub async fn bind_extensions(&self, bindings: ExtensionBindings) {
        if let Some(mode) = bindings.mode {
            *lock(&self.inner.extension_mode) = mode;
        }
        if let Some(on_error) = bindings.on_error {
            *lock(&self.inner.extension_error_listener) = Some(on_error);
        }
        if let Some(shutdown) = bindings.shutdown {
            *lock(&self.inner.extension_shutdown_handler) = Some(shutdown);
        }
        // `_applyExtensionBindings` (agent-session.ts:2307-2314): the previous
        // subscription is dropped before re-subscribing — never leaked.
        if let Some(unsubscribe) = lock(&self.inner.extension_error_unsubscriber).take() {
            unsubscribe();
        }
        let listener = lock(&self.inner.extension_error_listener).clone();
        *lock(&self.inner.extension_error_unsubscriber) =
            listener.and_then(|listener| self.runner().on_error(listener));
        let event = &self.inner.session_start_event;
        self.runner()
            .emit_event(
                "session_start",
                serde_json::json!({
                    "type": "session_start",
                    "reason": event.reason.as_str(),
                    "previousSessionFile": event.previous_session_file,
                }),
            )
            .await;

        // `extendResourcesFromExtensions` (agent-session.ts:2251).
        let discover_reason = match self.inner.session_start_event.reason {
            SessionStartReason::Reload => "reload",
            _ => "startup",
        };
        self.extend_resources_from_extensions(discover_reason).await;
    }

    /// `extendResourcesFromExtensions` (agent-session.ts:2254-2277):
    /// extension-provided resource paths extend the loader, then the base
    /// system prompt is rebuilt over the extended resources.
    async fn extend_resources_from_extensions(&self, reason: &str) {
        if !self.runner().has_handlers("resources_discover") {
            return;
        }
        let paths = self
            .runner()
            .emit_resources_discover(&self.inner.cwd, reason)
            .await;
        if paths.skill_paths.is_empty()
            && paths.prompt_paths.is_empty()
            && paths.theme_paths.is_empty()
        {
            return;
        }
        lock(&self.inner.resource_loader).extend_resources(&paths);
        let tool_names = self.get_active_tool_names();
        self.rebuild_system_prompt(&tool_names);
    }

    /// Invoke the mode-provided extension shutdown handler (T15 W5; no-op
    /// when the mode bound none, e.g. print).
    pub(crate) fn extension_shutdown(&self) {
        if let Some(handler) = lock(&self.inner.extension_shutdown_handler).clone() {
            handler();
        }
    }

    /// `_baseSystemPromptOptions` as the extension-facing JSON
    /// (`getSystemPromptOptions`, types.ts:349). Subset: the
    /// serializable fields extensions inspect.
    pub(crate) fn system_prompt_options_json(&self) -> serde_json::Value {
        let options = lock(&self.inner.base_system_prompt_options);
        let mut json = serde_json::json!({
            "promptGuidelines": options.prompt_guidelines,
            "cwd": options.cwd.to_string_lossy(),
        });
        if let Some(map) = json.as_object_mut() {
            if let Some(model) = self.prompt_model() {
                map.insert(
                    "model".to_owned(),
                    serde_json::to_value(model).unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(custom) = &options.custom_prompt {
                map.insert("customPrompt".to_owned(), custom.clone().into());
            }
            if let Some(tools) = &options.selected_tools {
                map.insert("selectedTools".to_owned(), tools.clone().into());
            }
            if let Some(append) = &options.append_system_prompt {
                map.insert("appendSystemPrompt".to_owned(), append.clone().into());
            }
            // #9548: the upstream getter exposes the FULL options object
            // (agent-session.ts:2789) — include the per-tool maps and custom
            // sections when present.
            if let Some(snippets) = &options.tool_snippets {
                map.insert(
                    "toolSnippets".to_owned(),
                    serde_json::to_value(snippets).unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(guidelines) = &options.tool_guidelines {
                map.insert(
                    "toolGuidelines".to_owned(),
                    serde_json::to_value(guidelines).unwrap_or(serde_json::Value::Null),
                );
            }
            if let Some(sections) = &options.sections {
                map.insert(
                    "sections".to_owned(),
                    serde_json::to_value(sections).unwrap_or(serde_json::Value::Null),
                );
            }
        }
        json
    }

    /// `reload` (agent-session.ts:2600-2628): session_shutdown(reload) →
    /// settings/resources reload → host reload (factories re-run, factory
    /// cache generation bumped, flag values preserved) → actions re-bind →
    /// tool registry rebuild → session_start(reload) +
    /// resources_discover(reload).
    pub async fn reload(&self) {
        let runner = self.runner();
        if runner.has_handlers("session_shutdown") {
            runner
                .emit_event(
                    "session_shutdown",
                    serde_json::json!({"type": "session_shutdown", "reason": "reload"}),
                )
                .await;
        }
        // `getDefaultTools` (agent-session.ts:3614-3619 @ 04b97ef00): the
        // resolved `defaultTools` value with the `--tools` `+name`/`-name`
        // modifiers applied; empty when the setting is not in charge.
        let get_default_tools = || -> Vec<String> {
            if !self.inner.uses_default_tools {
                return Vec::new();
            }
            let configured = {
                let loader = lock(&self.inner.resource_loader);
                loader.settings_manager().get_default_tools()
            };
            let base = configured.unwrap_or_else(|| {
                crate::core::settings_manager::DEFAULT_TOOL_NAMES
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect()
            });
            crate::core::tool_names::apply_tool_modifiers(&base, &self.inner.default_tool_modifiers)
        };
        let previous_default_tools: HashSet<String> = get_default_tools().into_iter().collect();
        // Tools the new extensions register later, such as MCP tools, are
        // pending until then; the current loadout is what a later
        // deactivation is judged against (agent-session.ts:3859-3860 @
        // fb0fe823, #11996).
        {
            let active: Vec<String> = self.get_active_tool_names();
            lock(&self.inner.pending_tool_names).extend(active.iter().cloned());
            *lock(&self.inner.restored_tool_names) = active.into_iter().collect();
        }
        {
            let mut loader = lock(&self.inner.resource_loader);
            loader.settings_manager_mut().reload();
            loader.reload();
        }
        // `applyRuntimeSettings`'s `configureHttpDispatcher(
        // getHttpIdleTimeoutMs())` (interactive-mode.ts:2063) also runs on
        // the `/reload` path (interactive-mode.ts:6489): re-apply the
        // reloaded file's idle budget to the live seam.
        if let Ok(timeout_ms) = lock(&self.inner.resource_loader)
            .settings_manager()
            .get_http_idle_timeout_ms()
        {
            self.configure_http_dispatcher(timeout_ms);
        }
        if let Some(host) = crate::core::extension_host_adapter::host_of_runner(&runner) {
            let errors = host.reload().await;
            for error in errors {
                tracing::warn!("extension reload: {}: {}", error.path, error.error);
            }
            // Load warnings (resource-loader.ts:100-107, #10174 replacement
            // notices) are surfaced on reload like the errors above;
            // the startup path drains them into UI diagnostics (V16-13
            // FR-F R4).
            for warning in host.take_warnings() {
                tracing::warn!("extension reload: {}: {}", warning.path, warning.warning);
            }
            // The fresh runtime is unbound — re-bind the session actions
            // (flushes provider registrations from the re-run factories).
            crate::core::extension_actions::bind_session_actions(&host, self).await;
        }
        // `addedDefaultTools` (agent-session.ts:3626-3632): tools newly
        // added to `defaultTools` are activated; removed ones stay active,
        // and tools disabled during the session stay disabled unless the
        // setting newly adds them.
        let added_default_tools: Vec<String> = get_default_tools()
            .into_iter()
            .filter(|name| !previous_default_tools.contains(name))
            .collect();
        // `_buildRuntime({activeToolNames, includeAllExtensionTools: true})`
        // (agent-session.ts:2610-2615, :3630-3634).
        let mut active_tool_names = self.get_active_tool_names();
        active_tool_names.extend(added_default_tools);
        self.refresh_tool_registry(RefreshToolRegistryOptions {
            active_tool_names: Some(active_tool_names),
            include_all_extension_tools: true,
        });
        // session_start + extendResources with reason "reload"
        // (agent-session.ts:2623-2626).
        runner
            .emit_event(
                "session_start",
                serde_json::json!({"type": "session_start", "reason": "reload"}),
            )
            .await;
        self.extend_resources_from_extensions("reload").await;
    }

    /// `killTrackedDetachedChildren()` (shell.ts:241-259 @ fb0fe823,
    /// #11889): kill every shell tree this session's bash tool / `!`
    /// commands spawned and has not seen exit. The modes call it after
    /// `dispose()` on their exit path — dispose only starts killing a
    /// running command, which on Windows loses the race with exit.
    pub fn kill_tracked_shell_children(&self) {
        self.inner.shell_tracker.kill_tracked_children();
    }

    /// `hasExtensionHandlers` (agent-session.ts:3317-3319).
    pub fn has_extension_handlers(&self, event_type: &str) -> bool {
        self.runner().has_handlers(event_type)
    }

    pub fn extension_runner(&self) -> Arc<dyn ExtensionRunner> {
        self.runner()
    }

    /// Emit a `session_compact` deferred by the compaction runner until the
    /// compaction lock was released (V19-03 S45).
    async fn emit_pending_session_compact(&self, pending: Option<PendingSessionCompact>) {
        let Some(pending) = pending else {
            return;
        };
        self.runner()
            .emit_session_compact(
                pending.compaction_entry,
                pending.from_extension,
                pending.reason.as_str(),
                pending.will_retry,
            )
            .await;
    }

    /// Emit a deferred `session_compact_failed` after the compaction lock was
    /// released (V19-03 S45 failure path).
    async fn emit_pending_session_compact_failed(
        &self,
        pending: Option<PendingSessionCompactFailed>,
    ) {
        let Some(pending) = pending else {
            return;
        };
        self.runner()
            .emit_session_compact_failed(
                pending.reason.as_str(),
                pending.error_message.as_deref(),
                pending.aborted,
                pending.will_retry,
                pending.from_extension,
            )
            .await;
    }

    pub fn extension_mode(&self) -> ExtensionMode {
        *lock(&self.inner.extension_mode)
    }

    /// The session's HTTP idle-timeout slot (`configureHttpDispatcher`,
    /// http-dispatcher.ts:81): the stream function reads it per request.
    pub fn http_dispatcher(&self) -> Arc<crate::core::http_dispatcher::HttpDispatcher> {
        Arc::clone(&self.inner.http_dispatcher)
    }

    /// `configureHttpDispatcher(timeoutMs)` (http-dispatcher.ts:81): the
    /// runtime reconfiguration seam behind the `/settings` arm
    /// (interactive-mode.ts:5000-5004) and `applyRuntimeSettings`
    /// (interactive-mode.ts:2063).
    pub fn configure_http_dispatcher(&self, timeout_ms: u64) {
        self.inner.http_dispatcher.configure(timeout_ms);
    }
}

impl Clone for AgentSession {
    fn clone(&self) -> Self {
        AgentSession {
            inner: self.inner.clone(),
        }
    }
}

/// `streamingBehavior`/deliverAs for custom messages
/// (agent-session.ts:1431).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomDeliverAs {
    Steer,
    FollowUp,
    NextTurn,
}

/// Streaming output callback for [`AgentSession::execute_bash`].
pub type BashChunkCallback = Box<dyn Fn(&str) + Send + Sync>;

/// `executeBash` options (agent-session.ts:2767).
#[derive(Default)]
pub struct ExecuteBashOptions {
    pub exclude_from_context: bool,
    pub id: Option<String>,
    pub on_chunk: Option<BashChunkCallback>,
}

/// `cycleModel` direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleDirection {
    Forward,
    Backward,
}

/// Retry-callback source marker for `summarization_retry_attempt_start`.
#[allow(dead_code)] // Compaction variant wired when manual compaction retry sources land.
enum RetrySourceRef {
    BranchSummary,
    Compaction(crate::core::compaction_runner::CompactionReason),
}

/// `_summarizationRetryCallbacks` (agent-session.ts:2646-2669).
fn summarization_retry_callbacks(
    emit: impl Fn(CompactionEvent) + Send + Sync + 'static,
    source: RetrySourceRef,
) -> rpi_ai::utils::retry::RetryCallbacks {
    use rpi_ai::utils::retry::RetryCallbacks;
    let emit = Arc::new(emit);
    let source = match source {
        RetrySourceRef::BranchSummary => crate::core::compaction_runner::RetrySource::BranchSummary,
        RetrySourceRef::Compaction(reason) => {
            crate::core::compaction_runner::RetrySource::Compaction { reason }
        }
    };
    let emit_scheduled = emit.clone();
    let on_retry_scheduled =
        move |(attempt, max_attempts, delay_ms, error_message): (u32, u32, u64, String)| {
            let emit = emit_scheduled.clone();
            Box::pin(async move {
                emit(CompactionEvent::SummarizationRetryScheduled {
                    attempt,
                    max_attempts,
                    delay_ms,
                    error_message,
                });
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        };
    let emit_start = emit.clone();
    let on_retry_attempt_start = move |(): ()| {
        let emit = emit_start.clone();
        let source = source;
        Box::pin(async move {
            emit(CompactionEvent::SummarizationRetryAttemptStart { source });
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    };
    let emit_finished = emit;
    let on_retry_finished = move |_: (bool, u32, Option<String>)| {
        let emit = emit_finished.clone();
        Box::pin(async move {
            emit(CompactionEvent::SummarizationRetryFinished);
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    };
    RetryCallbacks {
        on_retry_scheduled: Some(Box::new(on_retry_scheduled)),
        on_retry_attempt_start: Some(Box::new(on_retry_attempt_start)),
        on_retry_finished: Some(Box::new(on_retry_finished)),
    }
}

fn retry_config_to_policy(config: RetryConfig) -> Option<RetryPolicy> {
    Some(RetryPolicy {
        enabled: config.enabled,
        max_retries: config.max_retries as u32,
        base_delay_ms: config.base_delay_ms,
        // #8826: the agent-level cap rides the shared policy so
        // compaction/branch-summary summarization retries are capped too.
        max_agent_delay_ms: Some(config.max_agent_delay_ms),
    })
}

fn thinking_level_str(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

fn user_message(text: &str, images: Option<Vec<ImageContent>>) -> AgentMessage {
    let mut content: Vec<UserContentBlock> = vec![UserContentBlock::Text(TextContent {
        text: text.to_owned(),
        text_signature: None,
    })];
    if let Some(images) = images {
        content.extend(images.into_iter().map(UserContentBlock::Image));
    }
    AgentMessage::User(UserMessage {
        role: UserRole::User,
        content: UserContent::Blocks(content),
        timestamp: now_millis(),
    })
}

fn agent_error_to_rpi(error: AgentError) -> RpiError {
    RpiError::Session(error.to_string())
}

fn now_iso8601_compact() -> String {
    crate::core::session_manager::now_iso8601().replace([':', '.'], "-")
}

#[cfg(test)]
mod run_start_tests {
    use super::*;

    #[test]
    fn run_start_claim_is_exclusive_until_reset() {
        let active = AtomicBool::new(false);
        assert!(try_claim_run(&active), "first claimant wins");
        assert!(!try_claim_run(&active), "second claimant is rejected");
        active.store(false, Ordering::SeqCst);
        assert!(try_claim_run(&active), "a settled run can be claimed again");
    }
}

#[cfg(test)]
mod recovery_omission_tests {
    use super::*;
    use rpi_ai::types::{
        AssistantContent, AssistantMessage, AssistantRole, StopReason, TextContent, ToolCall,
        ToolResultContent, ToolResultMessage, ToolResultRole,
    };

    fn tool_call_assistant() -> AssistantMessage {
        AssistantMessage {
            role: AssistantRole::Assistant,
            content: vec![AssistantContent::ToolCall(ToolCall {
                id: "call-truncated".to_owned(),
                name: "read".to_owned(),
                arguments: serde_json::Map::from_iter([(
                    "path".to_owned(),
                    Value::String("a.ts".to_owned()),
                )]),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
            })],
            api: rpi_ai::types::ApiKind("openai-completions".into()),
            provider: "custom".to_owned(),
            model: "m1".to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage: rpi_ai::types::Usage::default(),
            stop_reason: StopReason::Length,
            error_message: None,
            timestamp: 2,
            deferred: None,
            end_turn: None,
            raw_stop_reason: None,
            duration_ms: None,
        }
    }

    fn tool_result() -> ToolResultMessage {
        ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "call-truncated".to_owned(),
            tool_name: "read".to_owned(),
            content: vec![ToolResultContent::Text(TextContent {
                text: "ok".to_owned(),
                text_signature: None,
            })],
            details: None,
            usage: None,
            nested_calls: None,
            is_error: false,
            timestamp: 3,
            duration_ms: None,
        }
    }

    fn info_entry(reaches: bool) -> ToolDefinitionEntry {
        ToolDefinitionEntry {
            description: "tool".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
            prompt_snippet: None,
            prompt_guidelines: Vec::new(),
            source_info: AgentSession::synthetic_tool_source_info("<test>", "extension"),
            exposure: ext::ToolExposure::Direct,
            namespace: None,
            annotations: None,
            output_schema: None,
            default_active: None,
            prepare_loadout: None,
            reaches_tools: reaches.then(|| {
                Arc::new(|_input: &Value| serde_json::json!("all")) as ext::ReachesToolsFn
            }),
        }
    }

    #[test]
    fn tool_info_exposes_reaches_tools_presence_only_when_declared() {
        let with = AgentSession::tool_info_json("t", &info_entry(true));
        assert_eq!(with["reachesTools"], true);
        let without = AgentSession::tool_info_json("t", &info_entry(false));
        assert!(
            without.get("reachesTools").is_none(),
            "absent declaration omitted: {without}"
        );
    }

    /// 02726086d (#11227): a recovery omission removes the assistant attempt
    /// AND the immediate tool results of its turn from model context, so the
    /// provider never sees an orphaned result on the next request.
    #[tokio::test]
    async fn omission_pairs_the_truncated_call_with_its_tool_results() {
        let fixture = crate::modes::interactive::test_support::build_test_session().await;
        let assistant = tool_call_assistant();
        let (assistant_id, result_id) = {
            let manager = fixture.session.session_manager();
            let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            let assistant_id = manager
                .append_message(AgentMessage::Assistant(assistant.clone()))
                .expect("assistant");
            let result_id = manager
                .append_message(AgentMessage::ToolResult(tool_result()))
                .expect("result");
            let context = manager.build_session_context();
            fixture.session.agent().set_messages(context.messages);
            (assistant_id, result_id)
        };

        fixture.session.omit_recovery_attempt(&assistant);

        let manager = fixture.session.session_manager();
        let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
        let edits: Vec<Value> = manager
            .get_entries()
            .iter()
            .filter(|entry| entry.type_tag() == "context_edit")
            .map(|entry| entry.raw_value().clone())
            .collect();
        assert_eq!(edits.len(), 2, "assistant + its result: {edits:?}");
        let targets: Vec<&str> = edits
            .iter()
            .filter_map(|edit| edit.get("targetId").and_then(Value::as_str))
            .collect();
        assert!(targets.contains(&assistant_id.as_str()), "{targets:?}");
        assert!(targets.contains(&result_id.as_str()), "{targets:?}");

        let projected = manager.build_session_context().messages;
        assert!(
            !projected.iter().any(|message| matches!(
                message,
                AgentMessage::Assistant(assistant) if assistant.content.iter().any(|block| matches!(block, AssistantContent::ToolCall(call) if call.id == "call-truncated"))
            )),
            "truncated call omitted"
        );
        assert!(
            !projected
                .iter()
                .any(|message| matches!(message, AgentMessage::ToolResult(result) if result.tool_call_id == "call-truncated")),
            "orphaned result omitted"
        );
    }
}

#[cfg(test)]
mod disposal_tests {
    #[tokio::test]
    async fn dispose_cleans_session_provider_resources() {
        let fixture = crate::modes::interactive::test_support::build_test_session().await;
        let session_id = fixture.session.session_id();
        rpi_ai::api::strict_tool_limits::anthropic_mark_exceeded(&session_id);
        assert!(rpi_ai::api::strict_tool_limits::anthropic_has_exceeded(
            Some(&session_id)
        ));
        fixture.session.dispose();
        assert!(!rpi_ai::api::strict_tool_limits::anthropic_has_exceeded(
            Some(&session_id)
        ));
    }
}
