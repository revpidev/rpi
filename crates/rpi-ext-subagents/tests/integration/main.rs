//! Consolidated integration test binary for `rpi-ext-subagents` (`integration`).
//!
//! Consolidating top-level `tests/*.rs` files into a single test crate avoids
//! redundant linking of the full dependency graph per file.

use std::collections::HashMap;

pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes env-mutating tests within this binary and restores the full
/// process environment on drop so transient `RPI_E2E_*`, `RPI_SUBAGENT_*`,
/// `RPI_CODING_AGENT_DIR`, or `GIT_*` variables never leak across tests.
pub(crate) struct ScopedEnv {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    snapshot: HashMap<String, String>,
}

impl ScopedEnv {
    pub(crate) fn blocking_acquire() -> Self {
        let lock = ENV_LOCK.blocking_lock();
        let snapshot = std::env::vars().collect();
        Self {
            _lock: lock,
            snapshot,
        }
    }

    pub(crate) async fn acquire() -> Self {
        let lock = ENV_LOCK.lock().await;
        let snapshot = std::env::vars().collect();
        Self {
            _lock: lock,
            snapshot,
        }
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        let current: Vec<String> = std::env::vars().map(|(k, _)| k).collect();
        for key in current {
            if !self.snapshot.contains_key(&key) {
                rpi_test_env::remove_var(&key);
            }
        }
        for (key, value) in &self.snapshot {
            if std::env::var(key).ok().as_deref() != Some(value.as_str()) {
                rpi_test_env::set_var(key, value);
            }
        }
    }
}

mod context_with_system;
mod e2e_fixed_script;
mod e2e_real_rpi;
mod e2e_stop_interrupt;
mod integration_tool;
mod l0_load;
mod real_child_sigterm;
mod skill_docs;
