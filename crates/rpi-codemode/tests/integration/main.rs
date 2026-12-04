//! Consolidated integration test binary for `rpi-codemode` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod lazy_loading_test;
mod sandbox_behavior_test;
mod sandbox_test;
