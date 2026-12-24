//! Links the `tick` agent as a fixed-address (non-PIE) executable on Linux. A PIE's pointers to
//! its own code and data (vtables, string tables) are patched at every start, which leaves
//! about 256 KiB of private, dirty memory per agent; fixed addresses keep those pages shared
//! with the file. The cost is that the executable's own code and data lose address
//! randomization (libraries, stack and heap keep it). Build with `TICK_PIE=1` to keep PIE.
fn main() {
    println!("cargo:rerun-if-env-changed=TICK_PIE");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    if linux && std::env::var_os("TICK_PIE").is_none_or(|v| v.is_empty() || v == "0") {
        println!("cargo:rustc-link-arg-bin=tick=-no-pie");
    }
}
