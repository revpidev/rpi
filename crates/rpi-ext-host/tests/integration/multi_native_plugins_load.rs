//! Multi-native-plugin load regression: loading SEVERAL native plugins in
//! one process must give each extension its own module table. The original
//! bug: `RpiNativeModule_Ref::load_from_file` memoizes per TYPE
//! (`RootModule::load_from` → `root_module_statics().root_mod.try_init`),
//! so the second plugin path silently re-ran the FIRST plugin's
//! `rpi_extension_init` — every extension registered the first cdylib's tools
//! (found installing all three rpi plugins together). The per-path loader
//! in `native::load_native_plugin` fixed it; this test pins it.
//!
//! Packaging (`native_fixture.rs`): each cdylib from target/debug lands in a
//! throwaway package directory under the `native` file name of the crate's
//! checked-in manifest — the release packaging rule, so the same test runs
//! on every target (KI-21: the fixtures used to hardcode the Linux `.so`
//! artifact name). The cdylibs are built before the test step (see
//! `native_fixture.rs`); a missing artifact is a hard failure, never a silent
//! skip (TE49 FR-A: no skip path).
//!
//! Carriers (TE49): rpi-ext-subagents / rpi-ext-todo / rpi-ext-smart-fetch
//! — three first-party cdylibs with disjoint tool sets. The previous third
//! carrier was removed with its crate (ADR-0037).

use std::path::PathBuf;

use rpi_ext_host::host::NativeExtensionHost;

use crate::native_fixture::package;

/// Best-effort removal: on Windows a loaded DLL stays mapped for the process
/// lifetime and cannot be deleted here (`native_fixture.rs` sweeps the
/// leftovers at the start of the next run).
fn cleanup(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_native_plugin_gets_its_own_module_table() {
    // The subagents cdylib splits on `RPI_SUBAGENT_CHILD` at load time: a
    // gate run from inside a subagent session (ambient RPI_SUBAGENT_CHILD=1)
    // would load it in child mode and register only `contact_supervisor`.
    // Scrub the inherited family before loading (single-test binary, so the
    // process-wide env is contained).
    for name in [
        "RPI_SUBAGENT_CHILD",
        "RPI_SUBAGENT_FANOUT_CHILD",
        "RPI_SUBAGENT_DEPTH",
        "RPI_SUBAGENT_MAX_DEPTH",
        "RPI_SUBAGENT_CHILD_AGENT",
        "RPI_SUBAGENT_CHILD_INDEX",
        "RPI_SUBAGENT_WAIT_TOOL_ENABLED",
    ] {
        rpi_test_env::remove_var(name);
    }
    let subagents = package("a", "subagents");
    let todo = package("b", "todo");
    let smart_fetch = package("c", "smart-fetch");
    let paths = [subagents.clone(), todo.clone(), smart_fetch.clone()];

    // subagents FIRST on purpose: the memoization bug returned the first
    // loaded module for every path, so with this order a regression makes
    // all three extensions register the subagents tool set.
    let host = NativeExtensionHost::new(std::env::temp_dir().to_string_lossy().as_ref());
    let errors = host.load_paths(&paths).await;
    assert!(errors.is_empty(), "load errors: {errors:?}");

    let exts = host.core().extensions().to_vec();
    assert_eq!(exts.len(), 3, "all three loaded: {}", exts.len());
    // Extensions are identified by the carrier file name their manifests
    // declare (`native`), which is identical on every platform.
    let tools_of = |native_suffix: &str| -> Vec<String> {
        exts.iter()
            .find(|ext| ext.path.ends_with(native_suffix))
            .unwrap_or_else(|| panic!("extension for {native_suffix} missing"))
            .tools()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    };
    // pi-subagents v0.88.1 (V19-03) renamed the wait tool to `bg_wait` and
    // keeps `subagent_wait` as a compatibility alias, so the extension
    // registers both beside `subagent` and `subagent_supervisor`.
    assert_eq!(
        tools_of("librpi_ext_subagents.so"),
        vec![
            "subagent",
            "subagent_supervisor",
            "bg_wait",
            "subagent_wait"
        ],
        "subagents tools belong to the subagents extension"
    );
    assert_eq!(
        tools_of("librpi_ext_todo.so"),
        vec!["todo"],
        "todo tool belongs to the todo extension"
    );
    assert_eq!(
        tools_of("librpi_ext_smart_fetch.so"),
        vec!["web_fetch", "batch_web_fetch"],
        "smart-fetch registers its two tools"
    );
    // The commands face too (subagents and todo are command registrars).
    let commands_of = |native_suffix: &str| -> Vec<String> {
        exts.iter()
            .find(|ext| ext.path.ends_with(native_suffix))
            .unwrap_or_else(|| panic!("extension for {native_suffix} missing"))
            .commands()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    };
    let subagents_commands = commands_of("librpi_ext_subagents.so");
    assert!(
        subagents_commands.iter().any(|c| c == "subagents"),
        "subagents commands registered on the right extension: {subagents_commands:?}"
    );
    let todo_commands = commands_of("librpi_ext_todo.so");
    assert_eq!(
        todo_commands,
        vec!["todos"],
        "todo commands belong to the todo extension"
    );

    cleanup(&paths);
}
