//! The `tick` binary.
#![forbid(unsafe_code)]

fn main() {
    // First of all: if installed setgid (as `crontab`), drop the borrowed group now; the
    // crontab command takes it back only around spool access (see `cmd_crontab`).
    let privs = tick_cli::cmd_crontab::Privs::detect_and_drop();
    tick_executor::limit_malloc_arenas();
    let mut argv = std::env::args_os().map(|a| a.to_string_lossy().into_owned());
    let argv0 = argv.next().unwrap_or_default();
    let args: Vec<String> = argv.collect();
    // The agent's own short-lived children: expect.file as a job's user, PAM sessions. Never
    // when started set-id (the setgid `crontab` keeps a saved group to take back), whatever
    // argv0 says: `exec -a tick tick-crontab __tick-helper ...` must not reach them.
    if !privs.elevated()
        && !argv0.ends_with("crontab")
        && let Some(code) = tick_executor::helper::dispatch(&args)
    {
        std::process::exit(code);
    }
    std::process::exit(tick_cli::run_entry(
        &tick_cli::App::system(),
        &argv0,
        &args,
        privs,
    ))
}
