//! Same-path native plugin reload regression (the `/resume` status-line
//! loss bug). Session replacement (`/resume` `/new` `/fork` `/clone`
//! `/import`) builds a FRESH `NativeExtensionHost` which re-loads the same
//! cdylib path; the OS memoizes loaded libraries per path, so the plugin
//! root module is initialized a second time on the SAME plugin statics.
//! Before the rebind fix the previous carrier's `install` failed on the
//! second host (its own "already initialized" guard) and the extension
//! (tools, flags, event handlers) silently vanished after `/resume`. This
//! test pins the host-visible half: a second host loading the same path
//! must get a successful init with its own registrations.
//!
//! Carriers (TE49): the previous carrier was removed with its crate
//! (ADR-0037). The replacement is the first-party
//! `rpi-ext-todo` cdylib: it registers a `session_start` event handler, the
//! `todo` tool and the `todos` command — the same three registration
//! surfaces the original asserted (the previous carrier's `mcp-config` flag
//! assertion is reshaped to the command surface; no other first-party
//! plugin registers a flag, see TE49 §7.3). Unlike the subagents carrier,
//! the todo install has no filesystem side effects, so this test stays
//! isolated when it runs in parallel with `multi_native_plugins_load`.
//!
//! Packaging (`native_fixture.rs`) mirrors multi_native_plugins_load.rs: the
//! cdylib lands under the `native` file name of the crate's checked-in
//! manifest on every target (KI-21). The cdylib is built before the test
//! step (see `native_fixture.rs`); a missing artifact is a hard failure,
//! never a silent skip (TE49 FR-A: no skip path).

use rpi_ext_host::host::NativeExtensionHost;

use crate::native_fixture::package;

/// Two hosts, one plugin path: the second load (session replacement) must
/// succeed and re-register handlers + tools + commands on the new host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_host_reloading_same_path_reinstalls_the_plugin() {
    let dir = package("x", "todo");
    // The hosts' cwd: the temp dir, as on every platform (`/tmp` is not a
    // Windows path).
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();

    // Host 1: like process start.
    let host1 = NativeExtensionHost::new(&cwd);
    let errors1 = host1.load_paths(std::slice::from_ref(&dir)).await;
    assert!(errors1.is_empty(), "{errors1:?}");
    assert!(
        host1.has_handlers("session_start"),
        "host1 must get the todo event handlers"
    );
    assert!(
        host1.get_tool_definition("todo").is_some(),
        "host1 must get the todo tool"
    );

    // Host 2: like /resume — fresh host, same plugin path. Before the
    // rebind fix this failed on the old carrier's second init.
    let host2 = NativeExtensionHost::new(&cwd);
    let errors2 = host2.load_paths(std::slice::from_ref(&dir)).await;
    assert!(errors2.is_empty(), "second-host load failed: {errors2:?}");
    assert!(
        host2.has_handlers("session_start"),
        "host2 must get the todo event handlers re-registered"
    );
    assert!(
        host2.get_tool_definition("todo").is_some(),
        "host2 must get the todo tool re-registered"
    );
    assert!(
        host2.get_command("todos").is_some(),
        "host2 must get the todos command re-registered"
    );

    // Best-effort: a loaded DLL stays mapped for the process lifetime and
    // cannot be deleted on Windows (`native_fixture.rs` sweeps the
    // leftovers at the start of the next run).
    let _ = std::fs::remove_dir_all(&dir);
}
