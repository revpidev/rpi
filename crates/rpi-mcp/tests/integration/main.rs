//! Consolidated integration test binary for `rpi-mcp` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod client;
mod oauth;
mod stdio;
mod streamable_http;
