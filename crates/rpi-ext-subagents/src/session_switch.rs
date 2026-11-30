//! Session-switch guard (V19-03 S12; upstream `session-switch.ts` @ v0.88.1).
//!
//! `/new`, `/resume` and `/fork` ask what happens to this session's
//! outstanding background work when the host has a UI: stay, take the work
//! into the new session, or leave it with the old one. Without a UI (print /
//! RPC) the new session inherits the work as before. Taking only moves the
//! trusted owner generation (the parent session id); the old fork never keeps
//! delivering the same run.

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::AsyncHostCalls;
use crate::runner::background;

const STAY: &str = "Stay here";
const TAKE: &str = "Switch and take the work";
const LEAVE: &str = "Switch and leave the work here";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Stay,
    Take,
    Leave,
}

#[derive(Debug, Default)]
struct SwitchState {
    /// A switch attempt in progress: the source session and the chosen fate.
    pending: Option<(String, Choice)>,
}

static STATE: std::sync::LazyLock<Mutex<SwitchState>> =
    std::sync::LazyLock::new(|| Mutex::new(SwitchState::default()));

fn lock() -> std::sync::MutexGuard<'static, SwitchState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn host_call(calls: &AsyncHostCalls, method: &str, args: Value) -> Option<Value> {
    let response = crate::host_call_static(calls, method, args);
    if response.get("error").is_some() {
        return None;
    }
    response.get("ok").cloned().filter(|value| !value.is_null())
}

fn current_session(calls: &AsyncHostCalls) -> Option<String> {
    host_call(calls, "ctx.sessionFile", json!({}))
        .and_then(|session| {
            session
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|id| !id.is_empty())
}

fn has_ui(calls: &AsyncHostCalls) -> bool {
    host_call(calls, "ctx.hasUI", json!({}))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Outstanding work summary for one session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Outstanding {
    pub active_runs: usize,
    pub undelivered_results: usize,
    pub unanswered_questions: usize,
}

impl Outstanding {
    pub fn any(&self) -> bool {
        self.active_runs + self.undelivered_results + self.unanswered_questions > 0
    }
}

pub fn outstanding_for(session_id: &str) -> Outstanding {
    let active_runs = background::list_runs()
        .into_iter()
        .filter(|run| {
            run["sessionId"].as_str() == Some(session_id)
                && matches!(
                    run["state"].as_str(),
                    Some("queued") | Some("running") | Some("paused")
                )
        })
        .count();
    let undelivered_results = background::pending_result_count(Some(session_id));
    let unanswered_questions =
        crate::p1::supervisor::blocking_requests_for_session(session_id).len();
    Outstanding {
        active_runs,
        undelivered_results,
        unanswered_questions,
    }
}

fn prompt(calls: &AsyncHostCalls, outstanding: Outstanding) -> Choice {
    let title = [
        "rpi-subagents: switch sessions?",
        "",
        "Background subagent work in this session:",
        &if outstanding.active_runs > 0 {
            format!("  {} run(s) queued or running", outstanding.active_runs)
        } else {
            String::new()
        },
        &if outstanding.undelivered_results > 0 {
            "  Undelivered results".to_string()
        } else {
            String::new()
        },
        &if outstanding.unanswered_questions > 0 {
            "  Questions awaiting a reply".to_string()
        } else {
            String::new()
        },
    ]
    .into_iter()
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let selected = host_call(
        calls,
        "ui.select",
        json!({
            "title": title,
            "options": [STAY, TAKE, LEAVE],
        }),
    )
    .and_then(|value| value.as_str().map(str::to_string));
    match selected.as_deref() {
        Some(TAKE) => Choice::Take,
        Some(LEAVE) => Choice::Leave,
        _ => Choice::Stay,
    }
}

/// Handle `session_before_switch` / `session_before_fork`. Returns the event
/// result (`{cancel:true}` when the user stays).
pub fn before_switch(calls: &AsyncHostCalls, reason: &str) -> Value {
    let Some(session_id) = current_session(calls) else {
        return Value::Null;
    };
    let outstanding = outstanding_for(&session_id);
    if !outstanding.any() {
        return Value::Null;
    }
    // Without a UI the switch proceeds and the next session inherits the
    // work (upstream's automatic handoff).
    let choice = if has_ui(calls) {
        prompt(calls, outstanding)
    } else {
        Choice::Take
    };
    if choice == Choice::Stay {
        return json!({ "cancel": true });
    }
    lock().pending = Some((session_id, choice));
    let _ = reason;
    Value::Null
}

/// Apply a committed switch once the new session id is known.
pub fn session_start(calls: &AsyncHostCalls, _reason: &str) {
    let Some(new_session) = current_session(calls) else {
        return;
    };
    let pending = lock().pending.take();
    if let Some((old_session, choice)) = pending {
        match choice {
            Choice::Take => {
                background::reassign_owner(&old_session, &new_session);
                crate::recovery::reassign_owner(&old_session, &new_session);
                crate::p1::supervisor::reassign_owner(&old_session, &new_session);
            }
            Choice::Leave => {
                // Leave keeps the old owner: no trusted record or in-memory
                // run is reassigned, so the source session still owns it.
            }
            Choice::Stay => {}
        }
    }
}

/// Drop a pending switch choice at shutdown; a committed leave is already
/// represented by the unchanged owner generation.
pub fn session_shutdown(reason: &str) {
    let _ = reason;
    lock().pending = None;
}

/// Test seam: reset the process-global switch state.
#[allow(dead_code)]
pub fn reset_for_test() {
    let mut state = lock();
    state.pending = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    // The run registry is process-global: these tests call `start_run`, so
    // they serialize on the crate-wide registry mutex (V110-04 round-3
    // review O-A) instead of a module-private lock, which let terminal
    // rows leak into `fleet::tests::capture_partitions_active_and_lingering`.
    use crate::runner::background::tests::REGISTRY_TEST_MUTEX as TEST_LOCK;

    thread_local! {
        static SESSION: RefCell<Option<String>> = const { RefCell::new(None) };
        static HAS_UI: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static SELECTED: RefCell<Option<String>> = const { RefCell::new(None) };
        static SELECT_OPTIONS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    extern "C" fn host(
        _cookie: rpi_ext_host::native::PluginCookie,
        request: abi_stable::std_types::RVec<u8>,
    ) -> abi_stable::std_types::RVec<u8> {
        let request: Value = serde_json::from_slice(&request[..]).unwrap_or(Value::Null);
        let method = request["call"].as_str().unwrap_or("");
        let reply = match method {
            "ctx.sessionFile" => SESSION.with(|session| {
                session
                    .borrow()
                    .as_ref()
                    .map(|id| json!({ "ok": { "id": id } }))
                    .unwrap_or_else(|| json!({ "ok": null }))
            }),
            "ctx.hasUI" => json!({ "ok": HAS_UI.with(|has_ui| has_ui.get()) }),
            "ui.select" => {
                let options: Vec<String> = request["args"]["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| option.as_str().map(str::to_string))
                    .collect();
                SELECT_OPTIONS.with(|slot| *slot.borrow_mut() = options);
                let selected = SELECTED.with(|slot| slot.borrow().clone());
                json!({ "ok": selected })
            }
            _ => json!({ "error": { "message": "unknown" } }),
        };
        abi_stable::std_types::RVec::from(serde_json::to_vec(&reply).unwrap_or_default())
    }

    fn calls() -> AsyncHostCalls {
        AsyncHostCalls {
            call: host,
            cookie: 0,
        }
    }

    fn set_session(id: Option<&str>) {
        SESSION.with(|session| *session.borrow_mut() = id.map(str::to_string));
    }

    fn set_ui(has_ui: bool, selected: Option<&str>) {
        HAS_UI.with(|slot| slot.set(has_ui));
        SELECTED.with(|slot| *slot.borrow_mut() = selected.map(str::to_string));
        SELECT_OPTIONS.with(|slot| slot.borrow_mut().clear());
    }

    /// S12: the prompt offers exactly stay/take/leave, stay cancels, and leave
    /// keeps the old owner. Take is covered by the owner-move test above.
    #[test]
    fn switch_prompt_offers_three_choices_and_honours_stay_and_leave() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_test();
        let run_id = format!("switch-ui-{}", crate::runner::budget::random_run_id());
        let body = crate::runner::background::AsyncBody::Single {
            spec: Box::new(crate::p1::launch_child::ChildSpec::default()),
        };
        let handle = crate::runner::background::start_run(&run_id, Some("ui-old"), &body);
        set_session(Some("ui-old"));
        assert_eq!(outstanding_for("ui-old").active_runs, 1);

        // Stay cancels the switch and does not record a pending choice.
        set_ui(true, Some(STAY));
        assert_eq!(before_switch(&calls(), "new"), json!({ "cancel": true }));
        let options = SELECT_OPTIONS.with(|slot| slot.borrow().clone());
        assert_eq!(options, vec![STAY, TAKE, LEAVE]);

        // Leave commits the switch but keeps the old owner.
        set_ui(true, Some(LEAVE));
        assert!(before_switch(&calls(), "new").is_null());
        set_session(Some("ui-new"));
        session_start(&calls(), "new");
        assert_eq!(
            handle.status.read().unwrap_or_else(|e| e.into_inner())["sessionId"],
            json!("ui-old"),
            "leave keeps the source session as the owner"
        );

        set_ui(false, None);
        crate::runner::background::ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&run_id);
        let _ = std::fs::remove_dir_all(crate::runner::background::async_runs_dir().join(&run_id));
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
        reset_for_test();
    }

    #[test]
    fn take_moves_the_trusted_owner_generation() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_test();
        let run_id = format!("switch-{}", crate::runner::budget::random_run_id());
        let body = crate::runner::background::AsyncBody::Single {
            spec: Box::new(crate::p1::launch_child::ChildSpec::default()),
        };
        let handle = crate::runner::background::start_run(&run_id, Some("old"), &body);
        set_session(Some("old"));
        assert_eq!(outstanding_for("old").active_runs, 1);
        assert!(before_switch(&calls(), "new").is_null());
        set_session(Some("new"));
        session_start(&calls(), "new");
        assert_eq!(
            handle.status.read().unwrap_or_else(|e| e.into_inner())["sessionId"],
            json!("new")
        );
        crate::runner::background::ASYNC_RUNS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&run_id);
        let _ = std::fs::remove_dir_all(crate::runner::background::async_runs_dir().join(&run_id));
        let _ = std::fs::remove_dir_all(crate::recovery::launch_dir(&run_id));
        reset_for_test();
    }
}
