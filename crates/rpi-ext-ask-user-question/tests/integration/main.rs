//! Consolidated integration test binary for `rpi-ext-ask-user-question` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod common;
mod golden_frames;
mod manifest_consistency;
mod prereq_host_dialogs;
mod schema_limits;
mod state_vectors;
