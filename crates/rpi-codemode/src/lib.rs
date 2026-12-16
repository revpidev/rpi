//! Sandboxed JavaScript execution where the only capability is calling
//! injected tools (port of `packages/codemode` @ Pi v1.10.0, 23b38e60).
//!
//! The engine is the vendored `quickjs.wasm` (quickjs-wasi 3.6.2) driven
//! through wasmtime (ADR-0034 decision 3 / ADR-0035): one OS thread and a
//! fresh QuickJS VM per script, tool calls relayed to the host as JSON
//! strings, and no timers, network, filesystem, modules, or host IO inside
//! the VM. The pure Rust discovery/naming/ranking layer (`names`, `ranking`,
//! `declarations`, `discovery`) builds without the `sandbox` feature so
//! `rpi-durable` can share it without depending on wasmtime (ADR-0054
//! decision 8).

pub mod declarations;
pub mod discovery;
pub mod identifier;
pub mod names;
#[cfg(feature = "sandbox")]
pub mod quickjs;
pub mod ranking;
#[cfg(feature = "sandbox")]
pub mod runtime;
pub mod source;
pub mod types;
#[cfg(feature = "sandbox")]
pub mod wasm;

pub use declarations::{
    DEFAULT_INPUT_SCHEMA_MAX_CHARS, RenderDeclarationsOptions, describe_tool_output,
    render_declarations, render_tool_output_type, render_tool_sample, render_tool_signature,
    resolve_schema_ref, schema_to_type,
};
pub use discovery::{
    CODEMODE_DESCRIPTION, DISCOVERY_GLOBALS, DiscoveryCatalog, DiscoveryNamespace, DiscoveryTool,
    codemode_section, discover, named_namespaces, offered_tools_line, search_catalog,
};
pub use identifier::to_codemode_identifier;
pub use names::{comparable_name, find_tool_named, pending_namespace_of};
#[cfg(feature = "sandbox")]
pub use runtime::host::CodemodeSandbox;
#[cfg(feature = "sandbox")]
pub use runtime::protocol::{CallTarget, HostToWorker, WorkerToHost};
pub use source::{
    CODEMODE_OPTIONS_PREFIX, CODEMODE_SOURCE_GRAMMAR, CodemodeSourceError, CodemodeSourceOptions,
    ParsedCodemodeSource, parse_codemode_source,
};
pub use types::{
    AcquireWorker, CodemodeCall, CodemodeCallStatus, CodemodeError, CodemodeErrorKind,
    CodemodeExecuteOptions, CodemodeJsonSchema, CodemodeOutputItem, CodemodeResult,
    CodemodeSandboxOptions, CodemodeStoreWrites, CodemodeTimeout, CodemodeTool,
    CodemodeToolContext, CodemodeToolInfo, DEFAULT_TIMEOUT_MS, ExecutePendingFn, MAX_OUTPUT_CHARS,
    MAX_OUTPUT_ITEMS, MAX_STORE_TOTAL_CHARS, MAX_STORE_VALUE_CHARS, RESERVED_GLOBALS,
    WorkerRelease,
};
#[cfg(feature = "sandbox")]
pub use wasm::{QUICKJS_WASM_SHA256, module_is_compiled, verify_embedded_wasm};
