#[path = "../../build_support/runtime_stamp.rs"]
mod runtime_stamp;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo manifest directory");
    let root = std::path::Path::new(&manifest).join("../..");
    println!(
        "cargo:rustc-env=WILLOW_RUNTIME_STAMP={}",
        runtime_stamp::fingerprint(&root)
    );
}
