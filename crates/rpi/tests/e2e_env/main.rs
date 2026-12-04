//! Consolidated integration test binary for `rpi` (`e2e_env`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

mod ask_user_question_e2e;
mod codemode_parity_test;
mod plan_mode_e2e;
mod system_prompt_test;
mod todo_e2e;
#[cfg(unix)]
mod usage_e2e;
#[cfg(unix)]
mod usage_providers_test;
