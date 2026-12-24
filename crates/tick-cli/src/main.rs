//! The `tick` binary.
#![forbid(unsafe_code)]

fn main() {
    tick_executor::limit_malloc_arenas();
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    std::process::exit(tick_cli::run_main(&tick_cli::App::system(), &args))
}
