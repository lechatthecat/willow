#[path = "../../build_support/runtime_stamp.rs"]
mod runtime_stamp;

fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    println!(
        "cargo:rustc-env=WILLOW_RUNTIME_STAMP={}",
        runtime_stamp::fingerprint(&root)
    );
}
