//! Consolidated integration test binary for `rpi-ext-smart-fetch` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

#[allow(dead_code)]
mod common;
mod e2e_real_rpi;
mod mock_server;
mod rebind_second_host;
