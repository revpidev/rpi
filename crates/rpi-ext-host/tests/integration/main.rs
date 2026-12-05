//! Consolidated integration test binary for `rpi-ext-host` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod api_test;
mod bridges_test;
mod interactive_ui_parity;
mod loader_test;
mod mcp_registry_test;
mod multi_native_plugins_load;
mod native_fixture;
mod native_plugin_test;
mod native_same_path_reload;
mod reload_test;
mod runner_test;
mod session_entries_parity;
mod session_stats_parity;
mod session_tool_results_parity;
mod tool_orchestration_parity;
mod wasm_test;
