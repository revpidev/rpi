//! Consolidated integration test binary for `rpi-agent` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod agent_harness_stream_test;
mod agent_harness_test;
mod agent_loop_test;
mod agent_test;
mod compaction_golden_test;
mod messages_test;
mod nested_tool_calls_test;
mod parity_events_test;
mod proxy_test;
mod tool_result_semantics_test;
