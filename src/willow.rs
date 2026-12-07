//! User-facing driver; compiler implementation remains in willow_compiler.
mod cli;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("__rust-sandbox-probe") {
        std::process::exit(willow_compiler::toolchain::rust_bridge_build::sandbox::probe_main());
    }
    if std::env::args().nth(1).as_deref() == Some("__rust-sandbox-worker") {
        let code = willow_compiler::toolchain::rust_bridge_build::sandbox::worker_main();
        std::process::exit(code);
    }
    let code = cli::run(std::env::args().skip(1).collect());
    std::process::exit(code)
}
