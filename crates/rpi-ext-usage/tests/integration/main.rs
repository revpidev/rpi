//! Consolidated integration test binary for `rpi-ext-usage` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod joint_frames;
mod manifest_consistency;
#[cfg(unix)]
mod scripts_contract;
