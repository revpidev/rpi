//! Consolidated integration test binary for `rpi-durable` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod cached_storage;
mod chord_subset;
mod codemode;
mod codemode_replay_idle;
mod crash_recovery;
mod crate_guard;
mod durable_acceptance;
mod durable_tools;
mod durable_v19;
mod env_conformance;
mod generation_support;
mod harness_conversations;
mod harness_generation;
mod harness_hook_tasks;
mod harness_inbox;
mod harness_nested_tools;
mod harness_park_children;
mod harness_signals;
mod harness_sleep;
mod harness_submissions;
mod harness_support;
mod harness_task_graph;
mod harness_telemetry;
mod harness_tool_gates;
mod harness_tool_parks;
mod harness_view;
mod read_only;
mod scheduler_idle_scopes;
mod scheduler_recovery;
mod scheduler_scaling;
mod scheduler_support;
mod scheduler_tasks;
mod session_kernel;
mod session_live_migrations;
mod session_support;
mod storage_jsonl;
mod storage_memory;
mod storage_sqlite;
mod task_migrations;
mod temp_files;
mod test_support;
mod tool_search;
mod tool_task;
mod tools_support;
