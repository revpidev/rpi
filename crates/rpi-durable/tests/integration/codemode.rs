//! Code mode extension integration tests (V18-06 follow-up; port of
//! `packages/durable/test/codemode*.test.ts` @ `b4afdddf`).
//!
//! Covers the catalog/discovery globals, the store document, persisted start
//! replies, journal divergence, structured and image output, nested errors,
//! corrupt journals, and cancellation, plus the harness-level round trip.

use super::generation_support;
use super::tools_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use base64::Engine as _;
use rpi_ai::models::Models;
use rpi_ai::types::{Message, Tool as AiTool, ToolResultContent};
use rpi_durable::chord::context::{Context, with_abort_signal};
use rpi_durable::chord::json::{JsonObject, JsonValue};
use rpi_durable::codemode::{
    CODEMODE_RUN_DOC, CODEMODE_STORE_DOC, CODEMODE_TOOL_NAME, CodemodeCatalog, CodemodeHost,
    CodemodeImage, CodemodeJournal, CodemodeJournalEntry, CodemodeNamespaceInfo, CodemodeOutcome,
    CodemodeRunState, CodemodeSandbox, CodemodeStart, CodemodeStoreState, CodemodeTextItem,
    CodemodeToolDetails, CodemodeToolInfo, CodemodeToolOptions, GENERATE_IMAGES_TOOL,
    create_codemode_extension, create_codemode_tool, format_outcome,
};
use rpi_durable::env::node::{NodeExecutionEnv, NodeExecutionEnvOptions};
use rpi_durable::env::types::ExecutionEnv;
use rpi_durable::harness::types::{DiagnosticSeverity, OutputSkip, OutputWindow};
use rpi_durable::harness::{
    Extension, NestedCallOptions, NestedToolExecutionResult, RetainedOutput, ToolCaller,
    ToolCommitFn, ToolDiagnostic, ToolExecute, ToolExecuteError, ToolExecutionApi,
    ToolExecutionResult, ToolNamespace, ToolRegistration, ToolReplay,
};
use rpi_durable::ids::TaskId;
use rpi_durable::session::DocOwner;
use rpi_durable::storage::MemoryStorage;
use rpi_durable::tools::create_read_tool;
use rpi_durable::types::{EntryRecord, ScanOrder, Storage, TaskQuery};
use tokio_util::sync::CancellationToken;

use generation_support::{
    Script, context, entries, open, open_with_storage_and_env, root_ready, submit_input,
    test_models, text_message, tool_use_message,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn tool_info(name: &str, description: &str) -> CodemodeToolInfo {
    CodemodeToolInfo {
        name: name.to_string(),
        js_name: rpi_durable::codemode::to_codemode_identifier(name),
        description: description.to_string(),
        hidden: false,
    }
}

fn catalog() -> CodemodeCatalog {
    CodemodeCatalog::new(
        vec![
            tool_info("read_file", "Read a file from disk."),
            tool_info("write_file", "Write a file to disk."),
            tool_info("mcp__github__create_issue", "Create a GitHub issue."),
            tool_info("mcp__github__search_issues", "Search GitHub issues."),
        ],
        vec![CodemodeNamespaceInfo {
            name: "mcp__github".to_string(),
            description: "GitHub tools".to_string(),
            instructions: Some("Use the repository's owner/name.".to_string()),
            tools: vec![
                "mcp__github__create_issue".to_string(),
                "mcp__github__search_issues".to_string(),
            ],
        }],
    )
}

fn inner_tool(
    name: &str,
    structured_output_schema: Option<JsonValue>,
    execute: Arc<dyn ToolExecute>,
) -> ToolRegistration {
    ToolRegistration {
        tool: AiTool {
            name: name.to_string(),
            description: name.to_string(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            constrained_sampling: None,
        },
        namespace: None,
        replay: ToolReplay::Unsafe,
        execution_mode: None,
        prepare_arguments: None,
        output_limits: None,
        structured_output_schema,
        callers: Some(vec![ToolCaller::Tools]),
        deferred: false,
        execute,
    }
}

fn extension(tools: Vec<ToolRegistration>) -> Extension {
    Extension {
        name: "codemode-test".to_string(),
        tools,
        ..Extension::default()
    }
}

fn tool_result_contents(entries: &[EntryRecord]) -> Vec<Vec<ToolResultContent>> {
    let mut results = Vec::new();
    for entry in entries {
        let Some(messages) = &entry.model else {
            continue;
        };
        for message in messages {
            if let Message::ToolResult(result) = message {
                results.push(result.content.clone());
            }
        }
    }
    results
}

fn tool_result_texts(entries: &[EntryRecord]) -> Vec<String> {
    tool_result_contents(entries)
        .into_iter()
        .map(|content| {
            content
                .iter()
                .filter_map(|block| match block {
                    ToolResultContent::Text(text) => Some(text.text.clone()),
                    ToolResultContent::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

async fn tool_tasks(opened: &generation_support::Opened, kind: &str) -> Vec<TaskId> {
    let page = opened
        .storage
        .scan_tasks(
            TaskQuery {
                conversation_id: None,
                kind: Some(kind.to_string()),
                status: None,
                abort_requested: None,
                background: None,
                order: Some(ScanOrder::Ascending),
            },
            200,
            None,
            &context(),
        )
        .await
        .expect("scan tasks");
    page.items.iter().map(|task| task.id).collect()
}

// ---------------------------------------------------------------------------
// Discovery and description
// ---------------------------------------------------------------------------

#[test]
fn search_tools_uses_bm25_and_filters_by_namespace() {
    let catalog = catalog();
    let matches = catalog.search("issue github", 8, None);
    assert!(!matches.is_empty());
    assert_eq!(
        matches[0]["name"],
        serde_json::json!("mcp__github__create_issue")
    );

    let namespaced = catalog.search("issue", 8, Some("mcp__github"));
    assert!(!namespaced.is_empty());
    assert!(namespaced.iter().all(|matched| {
        matched["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("mcp__github__"))
    }));

    assert!(catalog.search("issue", 8, Some("missing")).is_empty());
}

#[test]
fn describe_tool_and_namespace_return_portable_json() {
    let catalog = catalog();
    assert_eq!(
        catalog.describe_tool("read_file"),
        Some(serde_json::json!("Read a file from disk."))
    );
    assert_eq!(catalog.describe_tool("missing"), None);
    let namespace = catalog
        .describe_namespace("mcp__github")
        .expect("namespace");
    assert_eq!(namespace["name"], serde_json::json!("mcp__github"));
    assert_eq!(namespace["description"], serde_json::json!("GitHub tools"));
    assert_eq!(
        namespace["tools"],
        serde_json::json!(["mcp__github__create_issue", "mcp__github__search_issues"])
    );
    assert_eq!(catalog.all_tools().len(), 4);
}

#[test]
fn codemode_section_lists_tools_and_the_extension_exposes_the_section() {
    let tool = inner_tool("read_file", None, Arc::new(FailingTool));
    let rendered =
        rpi_durable::codemode::codemode_section(&[tool], &[], 1_000, &[]).expect("section");
    assert!(rendered.contains("read_file"), "got {rendered}");

    let extension = rpi_durable::codemode::create_codemode_extension(CodemodeToolOptions {
        sandbox: Arc::new(UnusedSandbox),
        ..Default::default()
    });
    assert_eq!(extension.name, "codemode");
    assert!(
        extension
            .tools
            .iter()
            .any(|tool| tool.name() == CODEMODE_TOOL_NAME)
    );
    assert!(
        extension.tools.len() >= 3,
        "the code mode and paid model tools are registered"
    );
    assert_eq!(extension.sections.len(), 1);
    assert_eq!(extension.sections[0].key, "codemode");
}

/// Upstream `codemode-imports.test.ts` (#11254): loading the extension does not
/// load a QuickJS WASM runtime; the host-supplied sandbox is the Rust boundary.
#[test]
fn creating_codemode_extension_does_not_call_the_sandbox() {
    let sandbox = Arc::new(CountingSandbox::default());
    let extension = create_codemode_extension(CodemodeToolOptions {
        sandbox: Arc::clone(&sandbox) as Arc<dyn CodemodeSandbox>,
        ..Default::default()
    });
    assert_eq!(extension.name, "codemode");
    assert_eq!(sandbox.0.load(Ordering::SeqCst), 0);
}

/// Upstream `createCodemodeTool` declares `OUTPUT_LIMITS`: the formatter keeps
/// the result inside them, so the Harness must not cut the formatted head and
/// tail again.
#[test]
fn the_codemode_tool_declares_its_own_output_limits() {
    let tool = create_codemode_tool(CodemodeToolOptions {
        sandbox: Arc::new(UnusedSandbox),
        models: false,
        ..Default::default()
    });
    let limits = tool.output_limits.expect("declared output limits");
    assert_eq!(limits.max_bytes, Some(4 * 1024 * 1024));
    assert_eq!(limits.max_lines, Some(100_000));
    assert_eq!(limits.retain, None);
}

#[test]
fn structured_results_live_in_the_details_channel() {
    let details = CodemodeToolDetails {
        calls: Vec::new(),
        full_output_path: None,
        structured_output: Some(serde_json::json!({ "answer": 42 })),
    };
    let value = serde_json::to_value(&details).expect("details");
    assert_eq!(value["structuredOutput"]["answer"], serde_json::json!(42));
}

// ---------------------------------------------------------------------------
// Journal and output
// ---------------------------------------------------------------------------

fn nested_result(value: i64) -> NestedToolExecutionResult {
    NestedToolExecutionResult {
        task_id: TaskId::from_number(1),
        structured_output: Some(serde_json::json!({ "value": value })),
        is_error: false,
        details: None,
        diagnostics: Vec::new(),
        usage: None,
        structured: None,
        duration_ms: Some(5),
    }
}

#[test]
fn journal_divergence_is_an_error_and_the_first_result_stays() {
    let mut journal = CodemodeJournal::default();
    let args = JsonObject::new();
    journal
        .record("c1", "inner", &args, 3.0, nested_result(1))
        .expect("record");
    journal
        .record("c1", "inner", &args, 4.0, nested_result(2))
        .expect("same call");
    assert_eq!(
        journal
            .get("c1")
            .and_then(|result| result.structured_output.clone()),
        Some(serde_json::json!({ "value": 1 }))
    );
    let other_args = serde_json::json!({ "q": "x" })
        .as_object()
        .cloned()
        .unwrap_or_default();
    assert!(
        journal
            .record("c1", "inner", &other_args, 5.0, nested_result(3))
            .is_err()
    );
    assert!(
        journal
            .record("c1", "another", &args, 6.0, nested_result(3))
            .is_err()
    );

    // A journal entry without a fingerprint cannot prove that a replay made
    // the same call; it is corrupt, not a wildcard.
    let mut legacy = CodemodeJournal::default();
    legacy.entries.push(CodemodeJournalEntry {
        key: "c1".to_string(),
        name: "inner".to_string(),
        args_fingerprint: None,
        at: 0.0,
        issued_after: None,
        global: None,
        result: Some(nested_result(1)),
    });
    assert!(legacy.validate("c1", "inner", &args).is_err());

    // Entries keep delivery order, and a global's outcome is journaled too.
    journal
        .record("c2", "inner", &args, 7.0, nested_result(4))
        .expect("second call");
    assert_eq!(
        journal
            .entries
            .iter()
            .map(|entry| entry.key.as_str())
            .collect::<Vec<_>>(),
        vec!["c1", "c2"]
    );
    journal
        .record_global(
            "g1",
            "models.getModelsOfType",
            &serde_json::json!(["chat"]),
            8.0,
            serde_json::json!([{ "id": "m" }]),
        )
        .expect("global");
    assert_eq!(
        journal
            .get_global("g1")
            .map(|global| global.outcome.clone()),
        Some(serde_json::json!([{ "id": "m" }]))
    );
}

#[test]
fn a_missing_journal_is_empty_and_a_corrupt_one_is_rejected() {
    let missing: CodemodeJournal = serde_json::from_value(serde_json::json!({})).expect("empty");
    assert!(missing.entries.is_empty());
    assert!(
        serde_json::from_value::<CodemodeJournal>(serde_json::json!({ "entries": 7 })).is_err()
    );
    assert!(
        serde_json::from_value::<CodemodeJournalEntry>(serde_json::json!({
            "key": 7
        }))
        .is_err()
    );
}

#[tokio::test]
async fn structured_output_and_images_format_into_the_result() {
    let outcome = CodemodeOutcome {
        output: "text".to_string(),
        text_items: vec![CodemodeTextItem {
            text: "console".to_string(),
            console: true,
        }],
        structured_output: Some(serde_json::json!({ "answer": 42 })),
        images: vec![CodemodeImage {
            data: base64::engine::general_purpose::STANDARD.encode([9_u8, 8, 7]),
            mime_type: "image/png".to_string(),
        }],
        ..Default::default()
    };
    let formatted = format_outcome(&outcome, 500.0, 10_000, None, &[], 0).await;
    let text = formatted
        .content
        .iter()
        .filter_map(|content| match content {
            ToolResultContent::Text(text) => Some(text.text.as_str()),
            ToolResultContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Script completed"));
    assert!(text.contains("<console_output>\nconsole\n</console_output>"));
    assert!(text.contains("{\"answer\":42}"));
    assert!(
        formatted
            .content
            .iter()
            .any(|content| matches!(content, ToolResultContent::Image(_)))
    );
}

#[test]
fn the_store_document_is_rewindable_and_forked_as_of() {
    use rpi_durable::types::{DocumentFork, DocumentHistory};

    let definition = &CODEMODE_STORE_DOC.definition;
    assert_eq!(
        definition.scope,
        rpi_durable::documents::DocScope::Conversation
    );
    assert_eq!(definition.history, Some(DocumentHistory::Rewindable));
    assert_eq!(definition.fork, Some(DocumentFork::AsOf));
}

// ---------------------------------------------------------------------------
// Harness round trips
// ---------------------------------------------------------------------------

struct StoreSandbox;

#[async_trait]
impl CodemodeSandbox for StoreSandbox {
    fn fingerprint(&self) -> String {
        "store-1".to_string()
    }
    async fn run(
        &self,
        start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        if start.code.contains("delete") {
            host.delete("greeting").await?;
            Ok(CodemodeOutcome::output("deleted"))
        } else if start.code.contains("load") {
            let value = host.load("greeting").await?;
            Ok(CodemodeOutcome::output(
                value
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "missing".to_string()),
            ))
        } else {
            host.set("greeting", serde_json::json!("hello")).await?;
            Ok(CodemodeOutcome::output("stored"))
        }
    }
}

#[tokio::test]
async fn store_round_trips_across_codemode_calls() {
    let code = create_codemode_tool(CodemodeToolOptions {
        sandbox: Arc::new(StoreSandbox),
        ..Default::default()
    });
    let opened = open(
        vec![extension(vec![code])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "store" }),
            )),
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c2",
                serde_json::json!({ "code": "load" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let results = tool_result_texts(&entries(&conversation).await);
    assert_eq!(results.len(), 2, "two code mode results: {results:?}");
    assert!(results[0].contains("stored"), "got {}", results[0]);
    assert!(results[1].contains("hello"), "got {}", results[1]);

    let store = opened
        .harness
        .session()
        .snapshot(
            &CODEMODE_STORE_DOC,
            DocOwner::Conversation(conversation.id()),
            &context(),
        )
        .await
        .expect("store snapshot")
        .expect("store document");
    let store: CodemodeStoreState =
        serde_json::from_value(JsonValue::Object(store)).expect("store state");
    assert_eq!(
        store.values.get("greeting"),
        Some(&serde_json::json!("hello"))
    );

    assert_eq!(tool_tasks(&opened, "pi.tool").await.len(), 2);
}

#[tokio::test]
async fn store_delete_round_trips() {
    let code = create_codemode_tool(CodemodeToolOptions {
        sandbox: Arc::new(StoreSandbox),
        ..Default::default()
    });
    let opened = open(
        vec![extension(vec![code])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "store" }),
            )),
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c2",
                serde_json::json!({ "code": "delete" }),
            )),
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c3",
                serde_json::json!({ "code": "load" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let results = tool_result_texts(&entries(&conversation).await);
    assert_eq!(results.len(), 3, "three code mode results: {results:?}");
    assert!(results[0].contains("stored"), "got {}", results[0]);
    assert!(results[1].contains("deleted"), "got {}", results[1]);
    assert!(results[2].contains("missing"), "got {}", results[2]);

    let store = opened
        .harness
        .session()
        .snapshot(
            &CODEMODE_STORE_DOC,
            DocOwner::Conversation(conversation.id()),
            &context(),
        )
        .await
        .expect("store snapshot")
        .expect("store document");
    let store: CodemodeStoreState =
        serde_json::from_value(JsonValue::Object(store)).expect("store state");
    assert!(!store.values.contains_key("greeting"));
}

struct NestedErrorSandbox {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl CodemodeSandbox for NestedErrorSandbox {
    fn fingerprint(&self) -> String {
        "nested-error-1".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let result = host.call_tool("failing", JsonObject::new(), "c1").await?;
        self.started.notify_one();
        self.release.notified().await;
        Ok(CodemodeOutcome::output(format!(
            "is_error={} diagnostics={}",
            result.is_error,
            result.diagnostics.len()
        )))
    }
}

struct FailingTool;

#[async_trait]
impl ToolExecute for FailingTool {
    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Ok(ToolExecutionResult {
            is_error: Some(true),
            diagnostics: Some(vec![ToolDiagnostic {
                severity: DiagnosticSeverity::Error,
                message: "nope".to_string(),
                code: None,
            }]),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_nested_error_result_is_journaled_and_visible_to_the_script() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let opened = open(
        vec![extension(vec![
            create_codemode_tool(CodemodeToolOptions {
                sandbox: Arc::new(NestedErrorSandbox {
                    started: Arc::clone(&started),
                    release: Arc::clone(&release),
                }),
                ..Default::default()
            }),
            inner_tool("failing", None, Arc::new(FailingTool)),
        ])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let waiting = {
        let submission = Arc::clone(&submission);
        tokio::spawn(async move { submission.wait(&context()).await })
    };
    started.notified().await;

    // The task is still running, so its journal document is alive.
    let task = tool_tasks(&opened, "pi.tool").await[0];
    let journal = opened
        .harness
        .session()
        .snapshot(
            &rpi_durable::codemode::CODEMODE_JOURNAL_DOC,
            DocOwner::Task(task),
            &context(),
        )
        .await
        .expect("journal snapshot")
        .expect("journal");
    let journal: CodemodeJournal =
        serde_json::from_value(JsonValue::Object(journal)).expect("journal state");
    let result = journal.get("c1").expect("journaled result");
    assert!(result.is_error);
    assert_eq!(result.diagnostics.len(), 1);

    release.notify_one();
    waiting.await.expect("join").expect("wait");
    let results = tool_result_texts(&entries(&conversation).await);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].contains("is_error=true diagnostics=1"),
        "got {}",
        results[0]
    );
}

struct ImageSandbox;

#[async_trait]
impl CodemodeSandbox for ImageSandbox {
    fn fingerprint(&self) -> String {
        "image-1".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let result = host
            .call_tool("image_inner", JsonObject::new(), "c1")
            .await?;
        let images = result
            .structured_output
            .as_ref()
            .and_then(|value| value.get("images"))
            .and_then(JsonValue::as_array)
            .map(|images| {
                images
                    .iter()
                    .filter_map(|image| {
                        Some(CodemodeImage {
                            data: image.get("data")?.as_str()?.to_string(),
                            mime_type: image.get("mimeType")?.as_str()?.to_string(),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(CodemodeOutcome::output("rendered").with_images(images))
    }
}

struct ImageTool;

#[async_trait]
impl ToolExecute for ImageTool {
    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Ok(ToolExecutionResult {
            structured_output: Some(serde_json::json!({
                "images": [{
                    "data": base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3]),
                    "mimeType": "image/png"
                }]
            })),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn an_image_result_flows_through_a_nested_call() {
    let opened = open(
        vec![extension(vec![
            create_codemode_tool(CodemodeToolOptions {
                sandbox: Arc::new(ImageSandbox),
                ..Default::default()
            }),
            inner_tool(
                "image_inner",
                Some(serde_json::json!({ "type": "object" })),
                Arc::new(ImageTool),
            ),
        ])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let contents = tool_result_contents(&entries(&conversation).await);
    assert_eq!(contents.len(), 1);
    assert!(
        contents[0]
            .iter()
            .any(|content| matches!(content, ToolResultContent::Image(_))),
        "expected an image block: {:?}",
        contents[0]
    );
    let texts = tool_result_texts(&entries(&conversation).await);
    assert!(texts[0].contains("rendered"));
}

struct ReadFileSandbox {
    image_path: String,
    text_path: String,
    expected_data: String,
}

#[async_trait]
impl CodemodeSandbox for ReadFileSandbox {
    fn fingerprint(&self) -> String {
        "read-file-1".to_string()
    }

    async fn run(
        &self,
        start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let declaration = start
            .tools
            .iter()
            .find(|tool| tool.name == "read")
            .expect("read declaration");
        assert!(declaration.description.contains("Promise<"));
        assert!(declaration.description.contains("Promise<string | {"));
        assert!(declaration.description.contains("data: string"));
        assert!(declaration.description.contains("mimeType: string"));
        assert!(declaration.description.contains("note: string"));
        let picture = host
            .call_tool(
                "read",
                serde_json::json!({ "path": self.image_path })
                    .as_object()
                    .cloned()
                    .expect("image arguments"),
                "read-image",
            )
            .await?;
        assert!(!picture.is_error, "{:?}", picture.diagnostics);
        let picture = picture.structured_output.expect("image structured output");
        assert_eq!(picture["type"], serde_json::json!("image"));
        assert_eq!(picture["data"], serde_json::json!(self.expected_data));
        assert_eq!(picture["mimeType"], serde_json::json!("image/png"));
        let picture_note = picture["note"].as_str().expect("image note");
        assert!(
            picture_note.contains("Read image file [image/png]"),
            "image note: {picture_note}"
        );
        let image = CodemodeImage {
            data: picture["data"].as_str().expect("image data").to_string(),
            mime_type: picture["mimeType"]
                .as_str()
                .expect("image MIME type")
                .to_string(),
        };
        let note = host
            .call_tool(
                "read",
                serde_json::json!({ "path": self.text_path })
                    .as_object()
                    .cloned()
                    .expect("text arguments"),
                "read-text",
            )
            .await?;
        assert!(!note.is_error, "{:?}", note.diagnostics);
        let note = note
            .structured_output
            .as_ref()
            .and_then(JsonValue::as_str)
            .expect("text structured output");
        Ok(
            CodemodeOutcome::output(format!("image image/png {} {note}", image.data.len()))
                .with_images(vec![image]),
        )
    }
}

/// Upstream `codemode.test.ts` (#11015): `image(await tools.read(...))` emits
/// the image block, while a text read resolves to the file's text.
#[tokio::test]
async fn read_results_flow_through_image_and_text_codemode_calls() {
    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let dir = tools_support::TempDir::new("durable-codemode-read");
    let image_path = dir.path().join("pixel.png");
    let text_path = dir.path().join("note.txt");
    std::fs::write(
        &image_path,
        base64::engine::general_purpose::STANDARD
            .decode(PNG_1X1)
            .expect("PNG fixture"),
    )
    .expect("write PNG");
    std::fs::write(&text_path, "hello").expect("write text");
    let env: Arc<dyn ExecutionEnv> = Arc::new(NodeExecutionEnv::new(NodeExecutionEnvOptions {
        cwd: Some(dir.path_str()),
        ..Default::default()
    }));
    let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
    let opened = open_with_storage_and_env(
        storage,
        vec![extension(vec![
            create_codemode_tool(CodemodeToolOptions {
                sandbox: Arc::new(ReadFileSandbox {
                    image_path: image_path.to_string_lossy().into_owned(),
                    text_path: text_path.to_string_lossy().into_owned(),
                    expected_data: PNG_1X1.to_string(),
                }),
                ..Default::default()
            }),
            create_read_tool(),
        ])],
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
        env,
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let entries = entries(&conversation).await;
    let texts = tool_result_texts(&entries);
    assert_eq!(texts.len(), 1);
    assert!(
        texts[0].contains(&format!("image image/png {} hello", PNG_1X1.len())),
        "got {}",
        texts[0]
    );
    let contents = tool_result_contents(&entries);
    let image = contents
        .iter()
        .flatten()
        .find_map(|content| match content {
            ToolResultContent::Image(image) => Some(image),
            ToolResultContent::Text(_) => None,
        })
        .expect("emitted image");
    assert_eq!(image.data, PNG_1X1);
    assert_eq!(image.mime_type, "image/png");
}

struct GeneratedImageTool;

#[async_trait]
impl ToolExecute for GeneratedImageTool {
    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Ok(ToolExecutionResult {
            structured_output: Some(serde_json::json!({
                "output": [{
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode([1_u8, 2, 3]),
                    "mimeType": "image/png"
                }]
            })),
            ..Default::default()
        })
    }
}

fn generated_images(result: &NestedToolExecutionResult) -> Vec<CodemodeImage> {
    result
        .structured_output
        .as_ref()
        .and_then(|value| value.get("output"))
        .and_then(JsonValue::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    if item.get("type").and_then(JsonValue::as_str) != Some("image") {
                        return None;
                    }
                    Some(CodemodeImage {
                        data: item.get("data")?.as_str()?.to_string(),
                        mime_type: item.get("mimeType")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

struct HiddenGeneratedImagesSandbox;

#[async_trait]
impl CodemodeSandbox for HiddenGeneratedImagesSandbox {
    fn fingerprint(&self) -> String {
        "generated-images-hidden".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let result = host
            .call_tool(GENERATE_IMAGES_TOOL, JsonObject::new(), "c1")
            .await?;
        assert_eq!(generated_images(&result).len(), 1);
        Ok(CodemodeOutcome::output("done"))
    }
}

struct ShownGeneratedImagesSandbox;

#[async_trait]
impl CodemodeSandbox for ShownGeneratedImagesSandbox {
    fn fingerprint(&self) -> String {
        "generated-images-shown".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let result = host
            .call_tool(GENERATE_IMAGES_TOOL, JsonObject::new(), "c1")
            .await?;
        Ok(CodemodeOutcome::output("done").with_images(generated_images(&result)))
    }
}

async fn open_codemode_case(sandbox: Arc<dyn CodemodeSandbox>) -> generation_support::Opened {
    open(
        vec![extension(vec![
            create_codemode_tool(CodemodeToolOptions {
                sandbox,
                ..Default::default()
            }),
            inner_tool(
                GENERATE_IMAGES_TOOL,
                Some(serde_json::json!({ "type": "object" })),
                Arc::new(GeneratedImageTool),
            ),
        ])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await
}

/// Upstream `codemode-models.test.ts`: generated images the script did not show
/// are named; shown images are returned without the note.
#[tokio::test]
async fn generated_images_the_script_did_not_show_are_noted() {
    let opened = open_codemode_case(Arc::new(HiddenGeneratedImagesSandbox)).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let texts = tool_result_texts(&entries(&conversation).await);
    assert!(
        texts.iter().any(|text| text.contains(
            "Note: models.generateImages() returned 1 image that the script did not show"
        )),
        "got {texts:?}"
    );

    let opened = open_codemode_case(Arc::new(ShownGeneratedImagesSandbox)).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let entries = entries(&conversation).await;
    let texts = tool_result_texts(&entries);
    assert!(
        !texts.iter().any(|text| text.contains("Note:")),
        "shown images need no note: {texts:?}"
    );
    assert!(
        tool_result_contents(&entries)
            .iter()
            .flatten()
            .any(|content| matches!(content, ToolResultContent::Image(_))),
        "the shown image is returned"
    );
}

struct LongOutputSandbox;

#[async_trait]
impl CodemodeSandbox for LongOutputSandbox {
    fn fingerprint(&self) -> String {
        "long-output-1".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        _host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let text = (0..200_000)
            .map(|index| match index {
                0 => "BEGIN".to_string(),
                199_999 => "END".to_string(),
                _ => "a".to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(CodemodeOutcome::output(text))
    }
}

/// Upstream `codemode.test.ts` 200,000-line case: both ends survive, the line
/// limit applies, and the Harness does not cut the formatted result again.
#[tokio::test]
async fn a_long_result_keeps_both_ends_within_the_line_limit() {
    let opened = open_codemode_case(Arc::new(LongOutputSandbox)).await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let texts = tool_result_texts(&entries(&conversation).await);
    let text = texts
        .iter()
        .find(|text| text.contains("Warning: truncated output"))
        .unwrap_or_else(|| panic!("no truncated result: {texts:?}"));
    assert!(text.contains("BEGIN"), "the head is kept");
    assert!(text.contains("END"), "the tail is kept");
    assert!(
        text.split('\n').count() < 100_000,
        "the result is bounded by the line limit"
    );
    assert!(!text.contains("0 tokens truncated"), "{text}");
}

// ---------------------------------------------------------------------------
// Start data and the host's start reply
// ---------------------------------------------------------------------------

struct HeldStartSandbox {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl CodemodeSandbox for HeldStartSandbox {
    fn fingerprint(&self) -> String {
        "start-reply-1".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let reply = host.start_reply();
        self.started.notify_one();
        self.release.notified().await;
        Ok(CodemodeOutcome::output(format!("reply={reply}")))
    }
}

#[tokio::test]
async fn start_data_and_reply_are_persisted_before_the_sandbox_runs() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let opened = open(
        vec![extension(vec![create_codemode_tool(CodemodeToolOptions {
            sandbox: Arc::new(HeldStartSandbox {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
            ..Default::default()
        })])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({
                    "code": "// @options: {\"max_output_tokens\": 123, \"timeout_ms\": 60000}\nreturn 1"
                }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    let waiting = {
        let submission = Arc::clone(&submission);
        tokio::spawn(async move { submission.wait(&context()).await })
    };
    started.notified().await;

    let task = tool_tasks(&opened, "pi.tool").await[0];
    let run = opened
        .harness
        .session()
        .snapshot(&CODEMODE_RUN_DOC, DocOwner::Task(task), &context())
        .await
        .expect("run snapshot")
        .expect("run document");
    let run: CodemodeRunState = serde_json::from_value(JsonValue::Object(run)).expect("run state");
    let start = run.start.expect("start data");
    assert_eq!(
        start.version,
        rpi_durable::codemode::CODEMODE_MODULE_VERSION
    );
    assert_eq!(start.max_output_tokens, 123);
    assert!(start.deadline.is_some());
    assert!(
        start
            .globals
            .iter()
            .any(|global| global.name == "searchTools")
    );
    assert!(start.globals.iter().any(|global| global.name == "api"));
    assert!(
        start.pending_namespaces.is_empty(),
        "the test tools declare no pending namespace"
    );
    assert_eq!(run.start_reply, Some(JsonValue::Null));

    release.notify_one();
    waiting.await.expect("join").expect("wait");
    let results = tool_result_texts(&entries(&conversation).await);
    assert!(
        results.iter().any(|text| text.contains("reply=null")),
        "got {results:?}"
    );
}

#[test]
fn a_persisted_null_start_reply_is_not_an_absent_reply() {
    let state = CodemodeRunState {
        start_reply: Some(JsonValue::Null),
        ..Default::default()
    };
    let encoded = serde_json::to_value(&state).expect("encode");
    let decoded: CodemodeRunState = serde_json::from_value(encoded).expect("decode");
    assert_eq!(decoded.start_reply, Some(JsonValue::Null));
    let absent: CodemodeRunState = serde_json::from_value(serde_json::json!({})).expect("absent");
    assert_eq!(absent.start_reply, None);
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// Never used: a cancelled invocation returns before touching the API.
struct PanicApi;

impl PanicApi {
    fn never<T>() -> T {
        unreachable!("a cancelled code mode call must not touch the tool API")
    }
}

#[async_trait]
impl ToolExecutionApi for PanicApi {
    fn task_id(&self) -> TaskId {
        Self::never()
    }
    fn conversation_id(&self) -> rpi_durable::ids::ConversationId {
        Self::never()
    }
    fn call_id(&self) -> &str {
        Self::never()
    }
    fn registry(&self) -> Arc<dyn rpi_durable::harness::RegistrySnapshot> {
        Self::never()
    }
    async fn agent(
        &self,
        _context: &Context,
    ) -> Result<rpi_durable::harness::Agent, rpi_durable::session::SessionError> {
        Self::never()
    }
    fn models(&self) -> Models {
        Self::never()
    }
    fn env(&self) -> Option<Arc<dyn rpi_durable::harness::ExecutionEnv>> {
        Self::never()
    }
    fn now(&self) -> Result<f64, rpi_durable::session::SessionError> {
        Self::never()
    }
    fn output(&self, _chunk: &[u8], _skipped: Option<OutputSkip>) -> Result<(), String> {
        Self::never()
    }
    fn output_window(&self) -> Option<OutputWindow> {
        Self::never()
    }
    fn retained_output(&self) -> Result<RetainedOutput, String> {
        Self::never()
    }
    fn diagnostic(&self, _diagnostic: ToolDiagnostic) {
        Self::never()
    }
    async fn details(
        &self,
        _value: JsonValue,
        _context: &Context,
    ) -> Result<(), rpi_durable::session::SessionError> {
        Self::never()
    }
    async fn commit(
        &self,
        _change: ToolCommitFn,
        _context: &Context,
    ) -> Result<JsonValue, rpi_durable::session::SessionError> {
        Self::never()
    }
    async fn memo(
        &self,
        _name: &str,
        _context: &Context,
    ) -> Result<Option<JsonValue>, rpi_durable::session::SessionError> {
        Self::never()
    }
    async fn memo_set(
        &self,
        _name: &str,
        _value: JsonValue,
        _context: &Context,
    ) -> Result<JsonValue, rpi_durable::session::SessionError> {
        Self::never()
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
    ) -> Result<TaskId, rpi_durable::session::SessionError> {
        Self::never()
    }
    async fn get_task(
        &self,
        _id: TaskId,
        _context: &Context,
    ) -> Result<Option<rpi_durable::types::TaskRecord>, rpi_durable::session::SessionError> {
        Self::never()
    }
    async fn wait_for_task(
        &self,
        _id: TaskId,
        _context: &Context,
    ) -> Result<rpi_durable::harness::SettledTask<JsonValue>, rpi_durable::session::SessionError>
    {
        Self::never()
    }
    async fn conversation(
        &self,
        _id: rpi_durable::ids::ConversationId,
        _context: &Context,
    ) -> Result<
        Option<Arc<dyn rpi_durable::harness::ConversationHandle>>,
        rpi_durable::session::SessionError,
    > {
        Self::never()
    }
    async fn execute_tool(
        &self,
        _name: &str,
        _args: JsonObject,
        _context: &Context,
        _options: NestedCallOptions,
    ) -> Result<NestedToolExecutionResult, rpi_durable::session::SessionError> {
        Self::never()
    }
}

#[derive(Default)]
struct CountingSandbox(AtomicUsize);

#[async_trait]
impl CodemodeSandbox for CountingSandbox {
    fn fingerprint(&self) -> String {
        "counting".to_string()
    }

    async fn run(
        &self,
        _start: CodemodeStart,
        _host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err("must not run".to_string())
    }
}

struct UnusedSandbox;

#[async_trait]
impl CodemodeSandbox for UnusedSandbox {
    fn fingerprint(&self) -> String {
        "unused".to_string()
    }
    async fn run(
        &self,
        _start: CodemodeStart,
        _host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        Err("must not run".to_string())
    }
}

#[tokio::test]
async fn a_cancelled_context_does_not_run_or_store_a_result() {
    let tool = create_codemode_tool(CodemodeToolOptions {
        sandbox: Arc::new(UnusedSandbox),
        ..Default::default()
    });
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = with_abort_signal(token, &context());
    let args = serde_json::json!({ "code": "return 1" })
        .as_object()
        .cloned()
        .expect("arguments");
    let error = tool
        .execute
        .execute(args, &PanicApi, &cancelled)
        .await
        .expect_err("a cancelled run is not a tool result");
    assert!(error.to_string().contains("aborted"), "got {error}");
}

// ---------------------------------------------------------------------------
// V111-06 R2-D05: Codemode v3 discovery api(), pending namespaces, truncation
// ---------------------------------------------------------------------------

struct DiscoverySandbox {
    start: Arc<std::sync::Mutex<Option<CodemodeStart>>>,
}

#[async_trait]
impl CodemodeSandbox for DiscoverySandbox {
    fn fingerprint(&self) -> String {
        "discovery-v3".to_string()
    }

    async fn run(
        &self,
        start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        *self.start.lock().expect("start") = Some(start);
        let api = host
            .call_global("api-1", "api", &serde_json::json!(["mcp__github"]))
            .await?;
        let search = host
            .call_global(
                "search-1",
                "searchTools",
                &serde_json::json!(["issue", { "namespace": "mcp__github" }]),
            )
            .await?;
        let desc = host
            .call_global(
                "desc-1",
                "describeTool",
                &serde_json::json!(["mcp__github__search_issues"]),
            )
            .await?;
        let ns = host
            .call_global(
                "ns-1",
                "describeNamespace",
                &serde_json::json!(["mcp__github"]),
            )
            .await?;
        Ok(CodemodeOutcome::output(format!(
            "api={} search={} desc={} ns={}",
            api.as_str().unwrap_or_default(),
            search,
            desc.as_str().unwrap_or_default(),
            ns
        )))
    }
}

#[tokio::test]
async fn codemode_v3_start_carries_pending_namespaces_and_api_answers_from_the_live_catalog() {
    let start = Arc::new(std::sync::Mutex::new(None));
    let sandbox = Arc::new(DiscoverySandbox {
        start: Arc::clone(&start),
    });
    let opened = open(
        vec![
            extension(vec![create_codemode_tool(CodemodeToolOptions {
                sandbox: sandbox as Arc<dyn CodemodeSandbox>,
                models: false,
                ..Default::default()
            })]),
            Extension {
                name: "github".to_string(),
                namespace: Some(ToolNamespace {
                    name: "mcp__github".to_string(),
                    description: "GitHub MCP server".to_string(),
                    instructions: Some("Use repository owner/name.".to_string()),
                    pending: Some(true),
                }),
                tools: vec![inner_tool(
                    "mcp__github__search_issues",
                    None,
                    Arc::new(GeneratedImageTool),
                )],
                ..Extension::default()
            },
        ],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let recorded = start.lock().expect("start").clone().expect("start data");
    assert_eq!(recorded.version, 3);
    assert_eq!(recorded.pending_namespaces, vec!["mcp__github".to_string()]);
    assert!(recorded.globals.iter().any(|global| global.name == "api"));
    assert!(
        recorded
            .tools
            .iter()
            .any(|tool| tool.name == "mcp__github__search_issues")
    );
    let results = tool_result_texts(&entries(&conversation).await);
    assert_eq!(results.len(), 1);
    let text = &results[0];
    assert!(text.contains("mcp__github__search_issues"), "{text}");
    assert!(
        text.contains("search_issues("),
        "api() shows signatures: {text}"
    );
    assert!(
        text.contains("codemode tool declaration"),
        "describeTool shows the sample: {text}"
    );
    assert!(
        text.contains("mcp__github__search_issues") && text.contains("GitHub MCP server"),
        "{text}"
    );
}

struct TruncatingTool;

#[async_trait]
impl ToolExecute for TruncatingTool {
    async fn execute_result(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        let n = args.get("n").and_then(JsonValue::as_u64).unwrap_or(0);
        tokio::time::sleep(std::time::Duration::from_millis((7 - n.min(7)) * 2)).await;
        api.diagnostic(ToolDiagnostic {
            severity: DiagnosticSeverity::Warn,
            message: format!("cut {n}"),
            code: Some("truncated".to_string()),
        });
        api.diagnostic(ToolDiagnostic {
            severity: DiagnosticSeverity::Warn,
            message: format!("spill {n}"),
            code: Some("full_output".to_string()),
        });
        Ok(ToolExecutionResult::default())
    }
}

struct TruncationSandbox {
    structured: bool,
}

#[async_trait]
impl CodemodeSandbox for TruncationSandbox {
    fn fingerprint(&self) -> String {
        "truncation-v3".to_string()
    }

    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        if self.structured {
            let result = host
                .call_tool("structured_long", JsonObject::new(), "c0")
                .await?;
            return Ok(CodemodeOutcome::output(format!(
                "structured={}",
                result.structured == Some(true)
            )));
        }
        let calls = (0..7u64).map(|n| {
            let args = serde_json::json!({ "n": n })
                .as_object()
                .cloned()
                .unwrap_or_default();
            let key = format!("c{n}");
            async move { host.call_tool("long_tool", args, &key).await }
        });
        let results = futures::future::join_all(calls).await;
        for result in results {
            result?;
        }
        Ok(CodemodeOutcome::output("done"))
    }
}

async fn run_truncation_case(structured: bool) -> (Vec<serde_json::Value>, Vec<String>) {
    let opened = open(
        vec![extension(vec![
            create_codemode_tool(CodemodeToolOptions {
                sandbox: Arc::new(TruncationSandbox { structured }),
                models: false,
                ..Default::default()
            }),
            inner_tool("long_tool", None, Arc::new(TruncatingTool)),
            inner_tool(
                "structured_long",
                Some(serde_json::json!({
                    "type": "object",
                    "properties": { "value": { "type": "number" } },
                    "required": ["value"]
                })),
                Arc::new(TruncatingTool),
            ),
        ])],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    submission.wait(&context()).await.expect("wait");
    let entries = entries(&conversation).await;
    let result_entry = entries
        .iter()
        .find(|entry| entry.kind == rpi_durable::entries::TOOL_RESULT_ENTRY)
        .expect("tool result entry");
    let diagnostics = result_entry
        .data
        .as_ref()
        .and_then(|data| data.get("diagnostics"))
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    (diagnostics, tool_result_texts(&entries))
}

#[tokio::test]
async fn nested_truncation_warnings_are_ordered_capped_and_do_not_change_the_script_output() {
    let (diagnostics, texts) = run_truncation_case(false).await;
    assert!(
        texts.iter().any(|text| text.contains("done")),
        "the script output is unchanged: {texts:?}"
    );
    let truncated: Vec<&serde_json::Value> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic["code"] == "nested_output_truncated")
        .collect();
    assert_eq!(truncated.len(), 6, "{diagnostics:?}");
    for (index, diagnostic) in truncated.iter().take(5).enumerate() {
        assert_eq!(diagnostic["severity"], "warn");
        let message = diagnostic["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("tools.long_tool: cut {index}")),
            "call order: {message}"
        );
        assert!(message.contains(&format!("spill {index}")), "{message}");
    }
    assert_eq!(
        truncated[5]["message"],
        "Additional nested calls with truncated output: 2."
    );
}

#[tokio::test]
async fn structured_tools_do_not_get_truncation_warnings() {
    let (diagnostics, texts) = run_truncation_case(true).await;
    assert!(
        texts.iter().any(|text| text.contains("structured=true")),
        "the structured tool ran: {texts:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "nested_output_truncated"),
        "a structured tool's preview may be cut without a warning: {diagnostics:?}"
    );
}

/// V111-06 R2-D05: a run started by Codemode module version 2 (which stored
/// `namespaces` instead of `pendingNamespaces`) refuses replay instead of
/// reinterpreting the stored start.
#[tokio::test]
async fn codemode_v2_start_fixture_refuses_replay() {
    use rpi_durable::harness::{Agent, AnyTask, ConversationHandle, RegistrySnapshot, SettledTask};
    use rpi_durable::session::{
        DocOwner, SessionError, SessionImpl, TaskCreate, TaskOwnership, commit_fn,
    };
    use rpi_durable::types::TaskRecord;

    struct SessionApi {
        session: Arc<SessionImpl>,
        task_id: TaskId,
        conversation_id: rpi_durable::ids::ConversationId,
        agent: Agent,
    }

    #[async_trait]
    impl ToolExecutionApi for SessionApi {
        fn task_id(&self) -> TaskId {
            self.task_id
        }
        fn conversation_id(&self) -> rpi_durable::ids::ConversationId {
            self.conversation_id
        }
        fn call_id(&self) -> &str {
            "c1"
        }
        fn registry(&self) -> Arc<dyn RegistrySnapshot> {
            unreachable!("the version check does not read the registry")
        }
        async fn agent(&self, _context: &Context) -> Result<Agent, SessionError> {
            Ok(self.agent.clone())
        }
        fn models(&self) -> Models {
            Models::new(None)
        }
        fn env(&self) -> Option<Arc<dyn rpi_durable::env::types::ExecutionEnv>> {
            None
        }
        fn now(&self) -> Result<f64, SessionError> {
            Ok(0.0)
        }
        fn output(&self, _chunk: &[u8], _skipped: Option<OutputSkip>) -> Result<(), String> {
            Ok(())
        }
        fn output_window(&self) -> Option<OutputWindow> {
            None
        }
        fn retained_output(&self) -> Result<RetainedOutput, String> {
            Ok(RetainedOutput::default())
        }
        fn diagnostic(&self, _diagnostic: ToolDiagnostic) {}
        async fn details(&self, _value: JsonValue, _context: &Context) -> Result<(), SessionError> {
            Ok(())
        }
        async fn commit(
            &self,
            change: ToolCommitFn,
            context: &Context,
        ) -> Result<JsonValue, SessionError> {
            let holder: Arc<std::sync::Mutex<Option<JsonValue>>> =
                Arc::new(std::sync::Mutex::new(None));
            let target = Arc::clone(&holder);
            self.session
                .commit(
                    commit_fn(move |tx| {
                        let change = Arc::clone(&change);
                        let target = Arc::clone(&target);
                        Box::pin(async move {
                            let value = change(tx).await?;
                            *target.lock().expect("holder") = Some(value);
                            Ok(())
                        })
                    }),
                    context,
                )
                .await?;
            Ok(holder
                .lock()
                .expect("holder")
                .take()
                .unwrap_or(JsonValue::Null))
        }
        async fn memo(
            &self,
            _name: &str,
            _context: &Context,
        ) -> Result<Option<JsonValue>, SessionError> {
            Ok(None)
        }
        async fn memo_set(
            &self,
            _name: &str,
            _value: JsonValue,
            _context: &Context,
        ) -> Result<JsonValue, SessionError> {
            Ok(JsonValue::Null)
        }
        async fn create_task(
            &self,
            _definition: AnyTask,
            _input: JsonValue,
            _ownership: TaskOwnership,
            _background: bool,
            _abandon_on_restart: Option<bool>,
            _key: Option<String>,
            _context: &Context,
        ) -> Result<TaskId, SessionError> {
            unreachable!()
        }
        async fn get_task(
            &self,
            _id: TaskId,
            _context: &Context,
        ) -> Result<Option<TaskRecord>, SessionError> {
            unreachable!()
        }
        async fn wait_for_task(
            &self,
            _id: TaskId,
            _context: &Context,
        ) -> Result<SettledTask<JsonValue>, SessionError> {
            unreachable!()
        }
        async fn conversation(
            &self,
            _id: rpi_durable::ids::ConversationId,
            _context: &Context,
        ) -> Result<Option<Arc<dyn ConversationHandle>>, SessionError> {
            unreachable!()
        }
        async fn execute_tool(
            &self,
            _name: &str,
            _args: JsonObject,
            _context: &Context,
            _options: NestedCallOptions,
        ) -> Result<NestedToolExecutionResult, SessionError> {
            unreachable!()
        }
    }

    let opened = open(Vec::new(), None, test_models(Vec::new())).await;
    let conversation = generation_support::root_only(&opened.harness).await;
    let conversation_id = conversation.id();
    let task_id: TaskId = {
        let change = commit_fn(move |tx| {
            Box::pin(async move {
                let task = tx
                    .create_task(TaskCreate {
                        kind: "pi.tool".to_string(),
                        version: 5,
                        input: serde_json::json!({
                            "kind": "model",
                            "assistant": 1,
                            "callId": "c1"
                        }),
                        checkpoint: serde_json::json!({ "phase": "call" }),
                        ownership: TaskOwnership::Conversation(conversation_id),
                        conversation_id: Some(conversation_id),
                        background: false,
                        abandon_on_restart: false,
                        trace: Default::default(),
                        links: Vec::new(),
                    })
                    .await?;
                let draft = tx
                    .doc(&CODEMODE_RUN_DOC, DocOwner::Task(task), None)
                    .await?;
                let old_start: CodemodeStart = serde_json::from_value(serde_json::json!({
                    "version": 2,
                    "code": "return 1",
                    "startedAt": 0.0,
                    "seed": 1,
                    "fingerprint": "old-sandbox",
                    "maxOutputTokens": 1000,
                    "store": {},
                    "tools": [],
                    "namespaces": [],
                    "globals": []
                }))
                .expect("version 2 start fixture decodes");
                assert_eq!(old_start.version, 2);
                let state = CodemodeRunState {
                    start: Some(old_start),
                    start_reply: None,
                    result: None,
                };
                *draft.write()? = serde_json::to_value(&state).expect("state");
                Ok(task)
            })
        });
        opened
            .harness
            .session()
            .commit(change, &context())
            .await
            .expect("seed old run")
    };
    let api = SessionApi {
        session: Arc::clone(opened.harness.session()),
        task_id,
        conversation_id,
        agent: Agent {
            model: None,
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
        },
    };
    let tool = create_codemode_tool(CodemodeToolOptions {
        sandbox: Arc::new(UnusedSandbox),
        models: false,
        ..Default::default()
    });
    let result = tool
        .execute
        .execute_result(
            serde_json::json!({ "code": "return 1" })
                .as_object()
                .cloned()
                .expect("args"),
            &api,
            &context(),
        )
        .await
        .expect("result");
    assert_eq!(result.is_error, Some(true));
    let diagnostics = result.diagnostics.expect("diagnostics");
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("sandbox or module changed")),
        "{diagnostics:?}"
    );
}

/// V111-06 R2-D05: a script call naming a pending namespace's tool passes the
/// namespace to `execute_tool`; the nested call waits for the tool to arrive.
struct PendingNamespaceSandbox;

#[async_trait]
impl CodemodeSandbox for PendingNamespaceSandbox {
    fn fingerprint(&self) -> String {
        "pending-namespace-v3".to_string()
    }

    async fn run(
        &self,
        _start: CodemodeStart,
        host: &dyn CodemodeHost,
        _context: &Context,
    ) -> Result<CodemodeOutcome, String> {
        let result = host
            .call_tool("mcp__srv__Late", JsonObject::new(), "c1")
            .await?;
        Ok(CodemodeOutcome::output(format!(
            "error={} structured={} value={}",
            result.is_error,
            result.structured == Some(true),
            result
                .structured_output
                .as_ref()
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string())
        )))
    }
}

struct StructuredValueTool;

#[async_trait]
impl ToolExecute for StructuredValueTool {
    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Ok(ToolExecutionResult {
            structured_output: Some(serde_json::json!({ "value": 42 })),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn codemode_passes_a_pending_namespace_to_execute_tool_and_waits_for_it() {
    use rpi_durable::harness::Registry;
    let opened = open(
        vec![
            Extension {
                name: "codemode".to_string(),
                tools: vec![create_codemode_tool(CodemodeToolOptions {
                    sandbox: Arc::new(PendingNamespaceSandbox),
                    models: false,
                    ..Default::default()
                })],
                ..Extension::default()
            },
            Extension {
                name: "pending".to_string(),
                namespace: Some(ToolNamespace {
                    name: "mcp__srv".to_string(),
                    description: "server".to_string(),
                    instructions: None,
                    pending: Some(true),
                }),
                ..Extension::default()
            },
        ],
        None,
        test_models(vec![
            Script::Message(tool_use_message(
                CODEMODE_TOOL_NAME,
                "c1",
                serde_json::json!({ "code": "return 1" }),
            )),
            Script::Message(text_message("done", rpi_ai::types::StopReason::Stop)),
        ]),
    )
    .await;
    let conversation = root_ready(&opened.harness).await;
    let submission = submit_input(&conversation, "hi").await;
    // Wait for the nested call to park on the pending namespace.
    let conversation_id = conversation.id();
    let mut parked = false;
    for _ in 0..200 {
        let live = generation_support::live_state(&opened.harness, &conversation_id).await;
        parked = live
            .nested_tools
            .unwrap_or_default()
            .iter()
            .any(|slot| slot.progress.status == rpi_durable::harness::ToolSlotStatus::Sleeping);
        if parked {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        parked,
        "the pending namespace's call should park at its gate"
    );
    opened
        .registry
        .install(Extension {
            name: "provider".to_string(),
            tools: vec![inner_tool(
                "mcp__srv__late",
                Some(serde_json::json!({
                    "type": "object",
                    "properties": { "value": { "type": "number" } },
                    "required": ["value"]
                })),
                Arc::new(StructuredValueTool),
            )],
            ..Extension::default()
        })
        .expect("install provider");
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        submission.wait(&context()),
    )
    .await
    .expect("submission settles once the tool arrives")
    .expect("wait");
    let texts = tool_result_texts(&entries(&conversation).await);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("error=false structured=true value={\"value\":42}")),
        "got {texts:?}"
    );
}
