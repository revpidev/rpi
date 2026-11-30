//! `rpi-rpc` binary entry point: equivalent to `rpi --mode rpc`
//! (`rpc-entry.ts` @ pi 0.82.1).

fn main() {
    rpi::core::early_init::initialize();

    // V19-09 hook #1 (ADR-0050, Windows only): the startup self-update;
    // a trampoline wait never returns into this process.
    #[cfg(windows)]
    match rpi::core::windows_update::startup::before_run(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
    ) {
        rpi::core::windows_update::startup::Startup::Run => {}
        rpi::core::windows_update::startup::Startup::Trampoline(trampoline) => {
            trampoline.wait_and_exit()
        }
    }

    // Marker env for child processes/extensions (rpc-entry.ts:7-8).
    // SAFETY: process start; the tokio runtime and its worker threads do
    // not exist yet, so no concurrent env readers can race this write.
    unsafe { std::env::set_var("RPI_CODING_AGENT", "true") };
    rpi::core::environment::set_ai_agent_marker();

    let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
    args.extend(std::env::args().skip(1));
    // `applyAgentDirArg` + `takeProgramResumeToken()` before the runtime
    // exists (V110-02 FR-B; the RPC mode never reports, but its children
    // must not inherit the token either).
    let launch = match rpi::app::prepare_launch(args) {
        Ok(launch) => launch,
        Err(message) => {
            eprintln!("Error: {message}");
            rpi::process_exit::exit_fatal(1);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: failed to start runtime: {error}");
            rpi::process_exit::exit_fatal(1);
        }
    };
    let exit_code = runtime.block_on(rpi::app::run_app_with_launch(launch));
    // V19-09 hook #2: the unified exit outlet (Windows).
    #[cfg(windows)]
    rpi::process_exit::exit(exit_code);
    #[cfg(not(windows))]
    std::process::exit(exit_code);
}
