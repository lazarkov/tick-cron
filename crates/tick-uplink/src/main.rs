//! `tick-uplink`: the helper process `tick` starts when it reports to tickd (see
//! `tick_uplink::helper`). Not meant to be run by hand.
#![forbid(unsafe_code)]

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let code = tick_uplink::helper::serve(std::io::stdin().lock(), std::io::stdout());
    std::process::exit(code);
}
