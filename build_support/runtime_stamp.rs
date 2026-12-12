//! Shared build-time identity for the compiler's matching runtime archive.
use sha2::{Digest, Sha256};
use std::path::Path;

pub fn fingerprint(root: &Path) -> String {
    let mut files = Vec::new();
    let mut pending = [
        "crates/willow_runtime/src",
        "crates/willow_runtime/Cargo.toml",
        "crates/willow_runtime/build.rs",
        "crates/willow_runtime_macros/src",
        "crates/willow_runtime_macros/Cargo.toml",
        "crates/willow_abi/src",
        "crates/willow_abi/Cargo.toml",
        "Cargo.toml",
        "Cargo.lock",
        "build_support/runtime_stamp.rs",
    ]
    .map(std::path::PathBuf::from)
    .to_vec();
    while let Some(relative) = pending.pop() {
        let path = root.join(&relative);
        println!("cargo:rerun-if-changed={}", path.display());
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).expect("runtime source directory") {
                pending.push(relative.join(entry.expect("runtime source entry").file_name()));
            }
        } else {
            files.push(relative);
        }
    }
    files.sort();
    let mut hash = Sha256::new();
    hash.update(std::env::var("TARGET").expect("Cargo target"));
    for relative in files {
        let name = relative.to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(root.join(&relative)).expect("runtime source");
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
