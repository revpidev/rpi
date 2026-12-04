//! Consolidated integration test binary for `rpi-tui` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod layout;
mod markdown_c03_oracle;
mod mermaid_golden;
mod render_bench;
mod snapshots;
mod transcript;
