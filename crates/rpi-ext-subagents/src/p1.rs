//! TE05 P1 feature modules (design §2.2 `p1/` directory):
//! composition entry points and shared per-child launch preparation.

pub mod acceptance;
pub mod chain;
pub mod diff_tool;
pub mod launch_child;
pub mod mutation_evidence;
pub mod parallel;
pub mod supervisor;
pub mod tool_budget;
pub mod worktree;
