#![allow(dead_code)]

//! Shared support for the durable tool tests (V17-15): a minimal
//! [`ToolExecutionApi`] with an environment, collected output and diagnostics,
//! mirroring the upstream `fakeApi` test double, plus temporary directories.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_durable::chord::context::Context;
use rpi_durable::chord::json::{JsonObject, JsonValue};
use rpi_durable::env::types::ExecutionEnv;
use rpi_durable::harness::types::{
    Agent, ConversationHandle, RegistrySnapshot, SettledTask, ToolCommitFn, ToolDiagnostic,
    ToolExecuteError, ToolExecutionApi, ToolExecutionResult, ToolRegistration,
};
use rpi_durable::ids::{ConversationId, TaskId, id_from_number};
use rpi_durable::session::SessionError;
use rpi_durable::types::TaskRecord;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

/// A temporary directory removed when the test process exits.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Create a fresh directory under the system temp root.
    pub fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    /// The directory path.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Path as a string.
    pub fn path_str(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The upstream `fakeApi`: an environment, collected output, diagnostics and
/// details, and nothing durable.
pub struct FakeApi {
    /// Execution environment offered to the tool.
    pub env: Option<Arc<dyn ExecutionEnv>>,
    /// Text streamed through `output()`.
    pub output: Mutex<String>,
    /// Diagnostics recorded through `diagnostic()`.
    pub diagnostics: Mutex<Vec<ToolDiagnostic>>,
    /// Last value recorded through `details()`.
    pub details: Mutex<Option<JsonValue>>,
    /// Agent model selection, when a test needs one.
    pub model: Option<rpi_durable::harness::ModelRef>,
    /// Model catalog, when a test needs one.
    pub models: Option<rpi_ai::models::Models>,
}

impl FakeApi {
    /// Build the fake for `env`.
    pub fn new(env: Option<Arc<dyn ExecutionEnv>>) -> Self {
        Self {
            env,
            output: Mutex::new(String::new()),
            diagnostics: Mutex::new(Vec::new()),
            details: Mutex::new(None),
            model: None,
            models: None,
        }
    }

    /// Collected output text.
    pub fn output_text(&self) -> String {
        self.output.lock().expect("output").clone()
    }

    /// Collected diagnostics.
    pub fn diagnostic_list(&self) -> Vec<ToolDiagnostic> {
        self.diagnostics.lock().expect("diagnostics").clone()
    }
}

#[async_trait]
impl ToolExecutionApi for FakeApi {
    fn task_id(&self) -> TaskId {
        id_from_number(1)
    }

    fn conversation_id(&self) -> ConversationId {
        id_from_number(1)
    }

    fn call_id(&self) -> &str {
        "call"
    }

    fn registry(&self) -> Arc<dyn RegistrySnapshot> {
        unimplemented!("registry is not used by the tool tests")
    }

    async fn agent(&self, _context: &Context) -> Result<Agent, SessionError> {
        Ok(Agent {
            model: self.model.clone(),
            thinking_level: rpi_ai::types::ModelThinkingLevel::Off,
            extensions: Vec::new(),
            tools: Vec::new(),
            callable: Vec::new(),
            deferred: Vec::new(),
            sections: Vec::new(),
            instructions: None,
            cwd: None,
            max_turns: None,
            compaction: None,
        })
    }

    fn models(&self) -> rpi_ai::models::Models {
        self.models
            .clone()
            .unwrap_or_else(|| rpi_ai::models::Models::new(None))
    }

    fn env(&self) -> Option<Arc<dyn ExecutionEnv>> {
        self.env.clone()
    }

    fn now(&self) -> Result<f64, SessionError> {
        Ok(0.0)
    }

    fn retained_output(&self) -> Result<rpi_durable::harness::RetainedOutput, String> {
        Ok(rpi_durable::harness::RetainedOutput {
            text: self.output.lock().expect("output").clone(),
            truncated: false,
        })
    }

    fn output(
        &self,
        chunk: &[u8],
        _skipped: Option<rpi_durable::env::types::ShellOutputSkip>,
    ) -> Result<(), String> {
        self.output
            .lock()
            .expect("output")
            .push_str(&String::from_utf8_lossy(chunk));
        Ok(())
    }

    fn output_window(&self) -> Option<rpi_durable::env::types::ShellOutputWindow> {
        None
    }

    fn diagnostic(&self, diagnostic: ToolDiagnostic) {
        self.diagnostics
            .lock()
            .expect("diagnostics")
            .push(diagnostic);
    }

    async fn details(&self, value: JsonValue, _context: &Context) -> Result<(), SessionError> {
        *self.details.lock().expect("details") = Some(value);
        Ok(())
    }

    async fn commit(
        &self,
        _change: ToolCommitFn,
        _context: &Context,
    ) -> Result<JsonValue, SessionError> {
        unimplemented!("commit is not used by the tool tests")
    }

    async fn memo(
        &self,
        _name: &str,
        _context: &Context,
    ) -> Result<Option<JsonValue>, SessionError> {
        unimplemented!("memo is not used by the tool tests")
    }

    async fn memo_set(
        &self,
        _name: &str,
        _value: JsonValue,
        _context: &Context,
    ) -> Result<JsonValue, SessionError> {
        unimplemented!("memo_set is not used by the tool tests")
    }

    async fn create_task(
        &self,
        _definition: rpi_durable::harness::AnyTask,
        _input: JsonValue,
        _ownership: rpi_durable::session::TaskOwnership,
        _background: bool,
        _abandon_on_restart: Option<bool>,
        _key: Option<String>,
        _context: &Context,
    ) -> Result<TaskId, SessionError> {
        unimplemented!("create_task is not used by the tool tests")
    }

    async fn get_task(
        &self,
        _id: TaskId,
        _context: &Context,
    ) -> Result<Option<TaskRecord>, SessionError> {
        unimplemented!("get_task is not used by the tool tests")
    }

    async fn wait_for_task(
        &self,
        _id: TaskId,
        _context: &Context,
    ) -> Result<SettledTask<JsonValue>, SessionError> {
        unimplemented!("wait_for_task is not used by the tool tests")
    }

    async fn conversation(
        &self,
        _id: ConversationId,
        _context: &Context,
    ) -> Result<Option<Arc<dyn ConversationHandle>>, SessionError> {
        unimplemented!("conversation is not used by the tool tests")
    }

    async fn execute_tool(
        &self,
        _name: &str,
        _args: JsonObject,
        _context: &Context,
        _options: rpi_durable::harness::NestedCallOptions,
    ) -> Result<rpi_durable::harness::NestedToolExecutionResult, SessionError> {
        unimplemented!("execute_tool is not used by the tool tests")
    }
}

/// Run `tool` against `env`, returning the result, streamed output and
/// diagnostics.
pub async fn run_tool(
    tool: &ToolRegistration,
    args: JsonValue,
    env: Option<Arc<dyn ExecutionEnv>>,
) -> (
    Result<ToolExecutionResult, ToolExecuteError>,
    String,
    Vec<ToolDiagnostic>,
) {
    run_tool_with_api(tool, args, FakeApi::new(env)).await
}

/// Run one tool against an existing fake api, for tests that configure the
/// agent model or catalog.
pub async fn run_tool_with_api(
    tool: &ToolRegistration,
    args: JsonValue,
    api: FakeApi,
) -> (
    Result<ToolExecutionResult, ToolExecuteError>,
    String,
    Vec<ToolDiagnostic>,
) {
    let context = rpi_durable::chord::context::BACKGROUND_CONTEXT.clone();
    let args: JsonObject = args.as_object().cloned().unwrap_or_default();
    // A test calls the tool's `execute()` itself, so it handles parks: a
    // park here is a failure of the fixture, not a result.
    let result = match tool.execute.execute(args, &api, &context).await {
        Ok(rpi_durable::harness::ToolReturned::Result(result)) => Ok(result),
        Ok(rpi_durable::harness::ToolReturned::Park(park)) => Err(format!(
            "the tool parked ({}) where the fixture expected a result",
            park.kind()
        )
        .into()),
        Err(error) => Err(error),
    };
    let output = api.output_text();
    let diagnostics = api.diagnostic_list();
    (result, output, diagnostics)
}

/// Text of a tool result's content.
pub fn text_output(result: &ToolExecutionResult) -> String {
    result
        .output
        .as_ref()
        .map(|content| {
            content
                .iter()
                .filter_map(|part| match part {
                    rpi_ai::types::ToolResultContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Diagnostic message text.
pub fn diagnostic_text(result: &ToolExecutionResult) -> String {
    result
        .diagnostics
        .as_ref()
        .map(|diagnostics| {
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
