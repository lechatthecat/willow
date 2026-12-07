#![allow(clippy::unwrap_used, reason = "Integration fixtures fail directly")]
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture {
    temp: PathBuf,
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let temp = std::env::temp_dir().join(format!(
            "willow-discovery-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = temp.join("project");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_api_discovery");
        for file in [
            "project.toml",
            "src/main.wi",
            "src/native.rs",
            "native/Cargo.toml",
            "native/src/lib.rs",
        ] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::copy(source.join(file), root.join(file)).unwrap();
        }
        Self { temp, root }
    }
    fn command(&self, operation: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_willow"));
        c.args(["rust", operation])
            .arg(&self.root)
            .args(["--cache-dir"])
            .arg(self.temp.join("cache"))
            .args(["--offline", "--format", "json"]);
        c
    }
    fn discover(&self, provider: &Path, frozen: bool) -> Output {
        let mut command = self.command("discover");
        command
            .args(["--package", "discovery_math", "--provider-toolchain"])
            .arg(provider);
        if frozen {
            command.arg("--frozen");
        }
        command.output().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
    }
}
fn success(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn discovery_missing_provider_keeps_explicit_adapter_check_and_query_working() {
    let f = Fixture::new();
    let missing = f.discover(&f.temp.join("absent toolchain"), false);
    assert!(!missing.status.success());
    let unavailable: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(unavailable["error"]["kind"], "DiscoveryUnavailable");
    assert_eq!(unavailable["error"]["reason"], "tool_missing");
    assert!(String::from_utf8_lossy(&missing.stdout).contains("DiscoveryUnavailable"));
    let checked = success(
        &f.command("check")
            .env("RUSTDOC", f.temp.join("absent-rustdoc"))
            .output()
            .unwrap(),
    );
    assert_eq!(checked["ok"], true);
    let output = Command::new(env!("CARGO_BIN_EXE_willow"))
        .args(["query", "rust-bridge", "--project-dir"])
        .arg(&f.root)
        .args(["--cache-dir"])
        .arg(f.temp.join("cache"))
        .args(["--offline", "--format", "json"])
        .env("RUSTDOC", f.temp.join("absent-rustdoc"))
        .output()
        .unwrap();
    let query = success(&output);
    assert_eq!(query["bridges"].as_array().unwrap().len(), 1);
    // A valid discovery document cannot override Rust's adapter type checker.
    fs::write(
        f.root.join("src/native.rs"),
        "pub fn double(value: i64) -> i64 { discovery_math::twice(value, value) }\n",
    )
    .unwrap();
    let failed = f.command("check").output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stdout).contains("rust_bridge_compile_error"));
}
#[test]
fn discovery_policy_denial_occurs_before_provider_or_cargo_execution() {
    let f = Fixture::new();
    let output = f
        .command("discover")
        .args([
            "--package",
            "discovery_math",
            "--provider-toolchain",
            "missing",
            "--sandbox-rust",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("DiscoveryPolicyDenied"));
    let denied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(denied["error"]["kind"], "DiscoveryPolicyDenied");
    assert!(!f.temp.join("cache").exists());
}

/// This test deliberately requires an explicitly selected installed provider;
/// the normal test suite never installs or depends on an unstable toolchain.
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_features_cache_frozen_and_adapter_authority() {
    let provider = PathBuf::from(
        std::env::var_os("WILLOW_TEST_RUSTDOC_TOOLCHAIN")
            .expect("set installed provider toolchain"),
    );
    let f = Fixture::new();
    let locked = f.discover(&provider, true);
    assert!(!locked.status.success());
    assert!(String::from_utf8_lossy(&locked.stdout).contains("locked resolution rejected"));
    success(&f.command("metadata").output().unwrap());
    let normal_cache = fs::read_dir(f.temp.join("cache"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| path.join("rust-bridge/willow-symbols.json").is_file())
        .unwrap()
        .join("rust-bridge");
    let adapter_files: Vec<_> = ["willow-symbols.json", "src/lib.rs"]
        .into_iter()
        .map(|name| {
            let path = normal_cache.join(name);
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let lock = fs::read(f.root.join(".willow/rust/Cargo.lock")).unwrap();
    let project_lock = fs::read(f.root.join("project.lock")).unwrap();
    let first = success(&f.discover(&provider, true));
    assert_eq!(first["provider_invocations"], 1);
    assert_eq!(first["document"]["completeness"], "partial");
    assert_eq!(first["document"]["identity"]["cfg_complete"], false);
    let items = first["document"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["path"].as_array().unwrap().last().unwrap() == "double")
    );
    assert!(
        items
            .iter()
            .any(|i| i["path"].as_array().unwrap().last().unwrap() == "twice")
    );
    assert_eq!(
        items
            .iter()
            .any(|i| i["path"].as_array().unwrap().last().unwrap() == "windows_only"),
        cfg!(target_os = "windows")
    );
    let function = items
        .iter()
        .find(|i| i["path"].as_array().unwrap().last().unwrap() == "double")
        .unwrap();
    assert_eq!(function["location"]["file"], "src/lib.rs");
    let cached: Value =
        serde_json::from_slice(&fs::read(first["cache"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(cached, first["document"]);
    let again = success(&f.discover(&provider, true));
    assert_eq!(first["cache"], again["cache"]);
    assert_eq!(
        lock,
        fs::read(f.root.join(".willow/rust/Cargo.lock")).unwrap()
    );
    assert_eq!(project_lock, fs::read(f.root.join("project.lock")).unwrap());
    for (path, original) in &adapter_files {
        assert_eq!(
            &fs::read(path).unwrap(),
            original,
            "discovery modified an explicit adapter cache"
        );
    }
    let source = f.root.join("native/src/lib.rs");
    let original = fs::read_to_string(&source).unwrap();
    fs::write(&source, original.replace("value * 2", "value + value")).unwrap();
    let changed = success(&f.discover(&provider, true));
    assert_ne!(first["cache"], changed["cache"]);
    assert_ne!(
        first["document"]["identity"]["source_digest"],
        changed["document"]["identity"]["source_digest"]
    );
    // After genuine metadata was published, Rust still rejects a wrong adapter.
    fs::write(
        f.root.join("src/native.rs"),
        "pub fn double(value: i64) -> i64 { discovery_math::twice(value, value) }\n",
    )
    .unwrap();
    assert!(!f.command("check").output().unwrap().status.success());
    let manifest = f.root.join("project.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replace("features = [\"double\"]", "features = []"),
    )
    .unwrap();
    assert!(!f.discover(&provider, true).status.success());
    let disabled = success(&f.discover(&provider, false));
    assert!(
        !disabled["document"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["path"].as_array().unwrap().last().unwrap() == "double")
    );
    assert_ne!(
        first["document"]["identity"]["features"],
        disabled["document"]["identity"]["features"]
    );
    // Failed generation cannot publish a new cache result or return stale data.
    fs::write(&source, "pub fn broken() { syntax error }\n").unwrap();
    assert!(!f.discover(&provider, false).status.success());
    assert_eq!(
        cached,
        serde_json::from_slice::<Value>(&fs::read(first["cache"].as_str().unwrap()).unwrap())
            .unwrap()
    );
}

fn installed_provider() -> PathBuf {
    PathBuf::from(
        std::env::var_os("WILLOW_TEST_RUSTDOC_TOOLCHAIN")
            .expect("set installed provider toolchain"),
    )
}
fn discover_source(source: &str) -> Value {
    let f = Fixture::new();
    fs::write(f.root.join("native/src/lib.rs"), source).unwrap();
    success(&f.discover(&installed_provider(), false))["document"].clone()
}

#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_private_globs() {
    for source in [
        "mod hidden { pub fn f() {} } pub use hidden::*;",
        "mod hidden { mod inner { pub fn f() {} } pub use inner::*; } pub use hidden::*;",
        "mod hidden { mod middle { mod inner { pub fn f() {} } pub use inner::*; } pub use middle::*; } pub use hidden::*;",
    ] {
        let doc = discover_source(source);
        let items = doc["items"].as_array().unwrap();
        let function = items
            .iter()
            .find(|i| {
                i["kind"] == "function"
                    && i["path"].as_array().unwrap().last() == Some(&serde_json::json!("f"))
            })
            .unwrap();
        assert_eq!(function["visibility"], "public");
        assert_eq!(function["publicly_reachable"], true);
        let edges = doc["reexports"].as_array().unwrap();
        assert!(!edges.is_empty());
        for edge in edges {
            let target = items
                .iter()
                .find(|i| i["identity"] == edge["target"])
                .unwrap();
            if target["kind"] == "module" {
                assert_ne!(target["visibility"], "public");
                assert_eq!(target["publicly_reachable"], false);
            }
        }
        assert!(
            items
                .iter()
                .filter(|i| i["kind"] == "reexport")
                .all(|i| i["publicly_reachable"] == true)
        );
    }
}
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_never_type() {
    let doc = discover_source("pub fn f() -> ! { loop {} }");
    let f = doc["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "function")
        .unwrap();
    assert_eq!(f["signature"]["output"]["kind"], "never");
    assert_eq!(f["publicly_reachable"], true);
}
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_reexport_namespaces() {
    let doc = discover_source(
        "mod a { pub enum Foo { A } } mod b { #[allow(non_snake_case)] pub fn Foo() {} } pub use a::Foo; pub use b::Foo; pub use Foo as Bar;",
    );
    let items = doc["items"].as_array().unwrap();
    for name in ["Foo", "Bar"] {
        let exports: Vec<_> = items
            .iter()
            .filter(|i| {
                i["kind"] == "reexport"
                    && i["path"].as_array().unwrap().last() == Some(&serde_json::json!(name))
            })
            .collect();
        assert_eq!(exports.len(), 2);
        assert_ne!(exports[0]["identity"], exports[1]["identity"]);
        assert!(exports.iter().any(|i| i["namespace"] == "type"));
        assert!(exports.iter().any(|i| i["namespace"] == "value"));
        for export in exports {
            assert_eq!(export["publicly_reachable"], true);
            let edge = doc["reexports"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["from"] == export["identity"])
                .unwrap();
            let target = items
                .iter()
                .find(|i| i["identity"] == edge["target"])
                .unwrap();
            assert_eq!(target["namespace"], export["namespace"]);
        }
    }
}
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_enum_visibility() {
    for source in [
        "pub enum E { A, B } pub use E::*;",
        "mod hidden { pub enum E { A, B } } pub use hidden::E::*;",
    ] {
        let doc = discover_source(source);
        let variants: Vec<_> = doc["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["kind"] == "variant")
            .collect();
        assert_eq!(variants.len(), 2);
        for item in variants {
            assert_eq!(item["visibility"], "public");
            assert_eq!(item["publicly_reachable"], true);
        }
    }
}
#[cfg(unix)]
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_missing_configured_tools() {
    for missing in ["cargo", "rustc"] {
        let f = Fixture::new();
        let provider = f.temp.join("provider");
        fs::create_dir_all(provider.join("bin")).unwrap();
        for tool in ["rustdoc", "cargo", "rustc"] {
            if tool != missing {
                std::os::unix::fs::symlink(
                    installed_provider().join("bin").join(tool),
                    provider.join("bin").join(tool),
                )
                .unwrap();
            }
        }
        let output = f.discover(&provider, false);
        assert!(!output.status.success());
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["error"]["kind"], "DiscoveryUnavailable",
            "missing {missing}: {value}"
        );
        assert_eq!(value["error"]["reason"], "tool_missing");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("explicit Rust adapter")
        );
        assert!(!f.temp.join("cache").exists());
    }
}

#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_glob_and_anonymous_declarations_keep_both_edges() {
    for source in [
        "mod a { pub mod inner { pub fn f() {} } } mod b { pub mod inner { pub fn g() {} } } pub use a::inner::*; pub use b::inner::*;",
        "pub trait A {} pub trait B {} pub use A as _; pub use B as _;",
        "mod a { pub fn f() {} } pub use a::*; pub use a::*;",
    ] {
        let doc = discover_source(source);
        let edges = doc["reexports"].as_array().unwrap();
        assert_eq!(edges.len(), 2);
        assert_ne!(edges[0]["from"], edges[1]["from"]);
        let items = doc["items"].as_array().unwrap();
        for edge in edges {
            assert!(items.iter().any(|item| item["identity"] == edge["from"]));
            assert!(items.iter().any(|item| item["identity"] == edge["target"]));
        }
    }
}

#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_external_versions_are_unresolved_without_false_equality() {
    let f = Fixture::new();
    for (folder, version) in [("old", "1.0.0"), ("new", "2.0.0")] {
        fs::create_dir_all(f.root.join(folder).join("src")).unwrap();
        fs::write(f.root.join(folder).join("Cargo.toml"), format!(
            "[package]\nname=\"foreign\"\nversion=\"{version}\"\nedition=\"2024\"\n[workspace]\n"
        )).unwrap();
        fs::write(f.root.join(folder).join("src/lib.rs"), "pub enum E { A }\n").unwrap();
    }
    let manifest = f.root.join("native/Cargo.toml");
    fs::write(&manifest, format!("{}\n[dependencies]\nold={{package=\"foreign\",path=\"../old\"}}\nnew={{package=\"foreign\",path=\"../new\"}}\n", fs::read_to_string(&manifest).unwrap())).unwrap();
    fs::write(f.root.join("native/src/lib.rs"), "pub use old::E as Old; pub use new::E as New; pub fn f(_: old::E) {} pub fn g(_: new::E) {}\n").unwrap();
    let result = success(&f.discover(&installed_provider(), false));
    let doc = &result["document"];
    let edges = doc["reexports"].as_array().unwrap();
    assert_eq!(edges.len(), 2);
    assert_ne!(edges[0]["target"], edges[1]["target"]);
    let items = doc["items"].as_array().unwrap();
    for edge in edges {
        let target = items
            .iter()
            .find(|item| item["identity"] == edge["target"])
            .unwrap();
        assert_eq!(target["provenance"], "external_package_unknown");
        assert_eq!(target["reachability_known"], false);
        assert_eq!(target["path_known"], false);
        assert!(target["path"].as_array().unwrap().is_empty());
    }
    for name in ["f", "g"] {
        let function = items
            .iter()
            .find(|i| i["path"].as_array().unwrap().last() == Some(&serde_json::json!(name)))
            .unwrap();
        assert_eq!(function["signature"]["inputs"][0]["kind"], "unknown");
    }
    assert!(doc["type_paths"].as_array().unwrap().is_empty());
}

// The consumer is compiled independently: provider metadata cannot certify that
// the imported name is usable. All compiler invocations use the selected tools.
#[test]
#[ignore = "requires WILLOW_TEST_RUSTDOC_TOOLCHAIN pointing to installed format-61 toolchain"]
fn discovery_real_provider_glob_conflicts_and_shadowing_are_conservative() {
    for (source, usable) in [
        (
            "mod a { pub fn f() {} } mod b { pub fn f() {} } pub use a::*; pub use b::*;",
            false,
        ),
        (
            "mod a { pub fn f() {} pub fn g() {} } pub use a::*; pub fn f() {}",
            true,
        ),
        (
            "mod a { pub fn f() {} } mod b { pub fn f() {} } pub use a::*; pub use b::f;",
            true,
        ),
        (
            "pub mod a { pub fn f() {} } mod b { pub fn f() {} } pub use a::*; pub use b::*;",
            false,
        ),
    ] {
        let f = Fixture::new();
        let lib = f.root.join("native/src/lib.rs");
        fs::write(&lib, source).unwrap();
        let result = success(&f.discover(&installed_provider(), false));
        let doc = &result["document"];
        let items = doc["items"].as_array().unwrap();
        for item in items.iter().filter(|i| {
            i["kind"] == "function"
                && i["path"].as_array().unwrap().last() == Some(&serde_json::json!("f"))
        }) {
            let path = item["path"].as_array().unwrap();
            let explicit_route = path.len() == 2
                || (usable && path[1] == "b")
                || (source.starts_with("pub mod a") && path[1] == "a");
            assert_eq!(
                item["publicly_reachable"], explicit_route,
                "{source}: {item}"
            );
            if !explicit_route {
                assert_eq!(item["reachability_known"], false);
            }
        }
        let compiler = installed_provider()
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        let library = f.temp.join("libprobe.rlib");
        let built = Command::new(&compiler)
            .args(["--edition=2024", "--crate-type=rlib", "--crate-name=probe"])
            .arg(&lib)
            .arg("-o")
            .arg(&library)
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let consumer = f.temp.join("consumer.rs");
        fs::write(&consumer, "fn main() { probe::f(); }\n").unwrap();
        let checked = Command::new(&compiler)
            .args(["--edition=2024", "--emit=metadata", "--extern"])
            .arg(format!("probe={}", library.display()))
            .arg(&consumer)
            .arg("-o")
            .arg(f.temp.join("consumer.rmeta"))
            .output()
            .unwrap();
        assert_eq!(
            checked.status.success(),
            usable,
            "{}",
            String::from_utf8_lossy(&checked.stderr)
        );
        if !usable {
            assert!(String::from_utf8_lossy(&checked.stderr).contains("ambiguous"));
        }
    }
}
