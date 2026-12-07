#![allow(clippy::unwrap_used, reason = "Integration fixtures fail directly")]
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use willow_compiler::BuildMode;
use willow_compiler::project::ProjectManifest;
use willow_compiler::toolchain::rust_bridge_build::{
    BridgeOptions, discovery as d, proposals as p,
};

struct Fixture {
    temp: PathBuf,
    root: PathBuf,
    doc: d::Document,
    selections: Vec<p::Selection>,
}
fn primitive(name: &str) -> d::Type {
    d::Type::Primitive { name: name.into() }
}
fn standard(name: &str, arguments: Vec<d::Type>) -> d::Type {
    d::Type::Standard {
        name: name.into(),
        arguments,
    }
}
fn reference(ty: d::Type) -> d::Type {
    d::Type::Reference {
        mutable: false,
        lifetime: None,
        referent: Box::new(ty),
    }
}
fn success(out: Output) -> Output {
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let temp = std::env::temp_dir().join(format!(
            "willow-proposal-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let root = temp.join("source");
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("example/rust_api_proposals");
        for file in ["project.toml", "native/Cargo.toml", "native/src/lib.rs"] {
            fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
            fs::copy(example.join(file), root.join(file)).unwrap();
        }
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.wi"), "fn main() {}\n").unwrap();
        let metadata: Value = serde_json::from_slice(
            &success(
                Command::new("cargo")
                    .args([
                        "metadata",
                        "--format-version",
                        "1",
                        "--offline",
                        "--no-deps",
                        "--manifest-path",
                    ])
                    // Discovery and delivery canonicalize dependency paths,
                    // so the package id must too (macOS /var -> /private/var).
                    .arg(
                        fs::canonicalize(root.join("native"))
                            .unwrap()
                            .join("Cargo.toml"),
                    )
                    .output()
                    .unwrap(),
            )
            .stdout,
        )
        .unwrap();
        let package = &metadata["packages"][0];
        let package_id = Sha256::digest(package["id"].as_str().unwrap().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let host = success(Command::new("rustc").arg("-vV").output().unwrap());
        let host = String::from_utf8(host.stdout).unwrap();
        let host = host.lines().find_map(|l| l.strip_prefix("host: ")).unwrap();
        let mut doc: d::Document =
            serde_json::from_str(include_str!("fixtures/rust_discovery/normalized.json")).unwrap();
        doc.identity.package = d::Package {
            identity: package_id,
            name: "proposal_api".into(),
            version: "0.1.0".into(),
            aliases: vec!["proposal_api".into()],
        };
        doc.identity.target = host.into();
        doc.identity.features.clear();
        let mut root_item = doc
            .items
            .iter()
            .find(|i| i.kind == d::Kind::Module && i.path.len() == 1)
            .unwrap()
            .clone();
        root_item.path = vec!["proposal_api".into()];
        doc.items.clear();
        doc.items.push(root_item);
        doc.module_children.clear();
        doc.reexports.clear();
        doc.type_paths.clear();
        let text = standard("String", vec![]);
        let bytes = standard("Vec", vec![primitive("u8")]);
        let nested = standard(
            "Option",
            vec![standard("Result", vec![text.clone(), bytes.clone()])],
        );
        let unit = d::Type::Tuple { elements: vec![] };
        let functions = vec![
            (
                "scalar",
                vec![primitive("i64"), primitive("f64"), primitive("bool")],
                primitive("i64"),
            ),
            ("text", vec![text.clone()], text.clone()),
            ("bytes", vec![bytes.clone()], bytes),
            (
                "borrowed",
                vec![
                    reference(primitive("str")),
                    reference(d::Type::Slice {
                        element: Box::new(primitive("u8")),
                    }),
                ],
                primitive("i64"),
            ),
            ("nested", vec![nested.clone()], nested),
            (
                "borrowed_nested",
                vec![standard("Option", vec![reference(primitive("str"))])],
                text.clone(),
            ),
            ("unit", vec![], unit.clone()),
            ("unit_result", vec![], standard("Result", vec![unit, text])),
            ("exported", vec![primitive("i64")], primitive("i64")),
            ("panics", vec![], primitive("i64")),
        ];
        let mut selections = Vec::new();
        for (name, inputs, output) in functions {
            doc.items.push(d::Item {
                identity: name.into(),
                path: vec!["proposal_api".into(), name.into()],
                path_known: true,
                namespace: d::Namespace::Value,
                visibility: d::Visibility::Public,
                publicly_reachable: true,
                reachability_known: true,
                kind: d::Kind::Function,
                signature: Some(d::Signature {
                    free_function: true,
                    inputs,
                    output,
                    is_async: false,
                    is_unsafe: false,
                    is_const: false,
                    variadic: false,
                    generic_facts_known: true,
                    abi: Some("Rust".into()),
                }),
                location: None,
                provenance: "integration fixture".into(),
            });
            selections.push(p::Selection {
                item: format!("proposal_api::{name}"),
                name: name.into(),
            });
        }
        Self {
            temp,
            root,
            doc,
            selections,
        }
    }
    fn options(&self) -> BridgeOptions {
        let mut o = BridgeOptions::new(BuildMode::Debug).unwrap();
        o.offline = true;
        o.cache_root = self.temp.join("cache");
        o
    }
    fn plan(&self) -> p::Proposal {
        p::plan(
            &self.doc,
            &self.selections,
            "proposal_api",
            &HashSet::new(),
            p::Limits::default(),
        )
        .unwrap()
    }
    fn generate(&self, destination: &Path) -> anyhow::Result<()> {
        p::generate(
            &self.plan(),
            &self.doc,
            &ProjectManifest::load(&self.root.join("project.toml")).unwrap(),
            &self.root,
            destination,
            &self.options(),
        )
    }
    fn cli(&self, metadata: &Path) -> Command {
        self.cli_selection(metadata, "proposal_api::scalar")
    }
    fn cli_selection(&self, metadata: &Path, selection: &str) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_willow"));
        c.args(["rust", "propose"])
            .arg(&self.root)
            .arg("--metadata")
            .arg(metadata)
            .args([
                "--alias",
                "proposal_api",
                "--select",
                selection,
                "--offline",
                "--format",
                "json",
            ]);
        c
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
    }
}
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn scan(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let p = entry.path();
            if entry.file_type().unwrap().is_dir() {
                scan(root, &p, out);
            } else {
                out.insert(p.strip_prefix(root).unwrap().into(), fs::read(p).unwrap());
            }
        }
    }
    let mut result = BTreeMap::new();
    scan(root, root, &mut result);
    result
}
fn run(root: &Path, source: &str) -> Output {
    fs::write(root.join("src/main.wi"), source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_willow"))
        .arg("run")
        .arg(root)
        .arg("--offline")
        .output()
        .unwrap()
}

#[test]
fn proposals_compile_and_execute_with_handwritten_ownership_and_panic_behavior() {
    let f = Fixture::new();
    let before = files(&f.root);
    let destination = f.temp.join("proposal");
    f.generate(&destination).unwrap();
    assert_eq!(before, files(&f.root));
    assert!(!destination.join("project.lock").exists());
    assert!(!destination.join(".willow").exists());
    let main = r#"import proposed;
        fn main() {
            println(proposed::scalar(40, 1.0, true));
            let input = "keep"; println(proposed::text(input)); println(input);
            let data = [(1).checked_to_u8().unwrap(), (2).checked_to_u8().unwrap()];
            println(proposed::borrowed("copy", data));
            println(proposed::bytes(data).len()); println(data.len());
            println(proposed::borrowed_nested(Some("nested")));
            println(proposed::nested(Some(Ok("owned"))).unwrap().unwrap());
            println(proposed::exported(41)); proposed::unit();
            println(proposed::unit_result().is_ok());
        }"#;
    let generated = success(run(&destination, main));
    assert_eq!(
        String::from_utf8_lossy(&generated.stdout),
        "42\nkeep!\nkeep\n6\n3\n2\nnested\nowned\n42\ntrue\n"
    );
    // The equivalent handwritten wrapper is compiled through the same IR.
    fs::write(
        f.root.join("src/proposed.rs"),
        r#"
        pub fn scalar(a: i64, b: f64, c: bool) -> i64 { proposal_api::scalar(a,b,c) }
        pub fn text(value: String) -> String { proposal_api::text(value) }
        pub fn bytes(value: Vec<u8>) -> Vec<u8> { proposal_api::bytes(value) }
        pub fn borrowed(text: &str, bytes: &[u8]) -> i64 { proposal_api::borrowed(text,bytes) }
        pub fn nested(value: Option<Result<String,Vec<u8>>>) -> Option<Result<String,Vec<u8>>> { proposal_api::nested(value) }
        pub fn borrowed_nested(value: Option<&str>) -> String { proposal_api::borrowed_nested(value) }
        pub fn exported(value: i64) -> i64 { proposal_api::exported(value) }
        pub fn unit() { proposal_api::unit() }
        pub fn unit_result() -> Result<(),String> { proposal_api::unit_result() }
        pub fn panics() -> i64 { proposal_api::panics() }
        "#,
    )
    .unwrap();
    let handwritten = success(run(&f.root, main));
    assert_eq!(generated.stdout, handwritten.stdout);
    let panic_main = "import proposed; fn main() { proposed::panics(); println(\"unreachable\"); }";
    for root in [&destination, &f.root] {
        let out = run(root, panic_main);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("unreachable"));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("RustPanic: proposal panic boundary"),
            "{error}"
        );
        assert!(!error.contains("panic in a function that cannot unwind"));
    }
}
#[test]
fn proposals_compile_failure_and_collisions_preserve_every_original_file() {
    let mut f = Fixture::new();
    fs::write(f.root.join("project.lock"), "sentinel lock\n").unwrap();
    let before = files(&f.root);
    f.doc
        .items
        .iter_mut()
        .find(|i| i.path.last().unwrap() == "scalar")
        .unwrap()
        .signature
        .as_mut()
        .unwrap()
        .output = standard("String", vec![]);
    let destination = f.temp.join("proposal");
    let error = f.generate(&destination).unwrap_err().to_string();
    assert!(
        error.contains("rust_bridge_compile_error")
            || error.contains("rust_bridge_signature_mismatch"),
        "{error}"
    );
    assert!(!destination.exists());
    assert_eq!(before, files(&f.root));
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep"), "user material").unwrap();
    assert!(
        f.generate(&destination)
            .unwrap_err()
            .to_string()
            .contains("Collision")
    );
    assert_eq!(
        fs::read_to_string(destination.join("keep")).unwrap(),
        "user material"
    );
    assert_eq!(before, files(&f.root));
    assert!(!fs::read_dir(&f.temp).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".willow-proposal-")
    }));
}
#[test]
fn proposals_cli_check_only_is_read_only_and_explicit_adapter_wins() {
    let f = Fixture::new();
    let metadata = f.temp.join("metadata.json");
    fs::write(&metadata, serde_json::to_vec(&f.doc).unwrap()).unwrap();
    let before = files(&f.temp);
    let out = success(f.cli(&metadata).arg("--check-only").output().unwrap());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["compiled"], false);
    assert_eq!(value["proposal"]["items"][0]["status"], "supported");
    assert_eq!(before, files(&f.temp));
    let limited = f
        .cli(&metadata)
        .args(["--check-only", "--max-source-bytes", "1"])
        .output()
        .unwrap();
    assert!(!limited.status.success());
    let error: Value = serde_json::from_slice(&limited.stdout).unwrap();
    assert_eq!(error["error"]["kind"], "ProposalLimit");
    assert_eq!(error["error"]["reason"], "limit");
    assert_eq!(before, files(&f.temp));
    fs::write(
        f.root.join("src/manual.rs"),
        "pub fn scalar() -> i64 { 7 }\n",
    )
    .unwrap();
    fs::write(
        f.root.join("src/main.wi"),
        "import manual; fn main() { println(manual::scalar()); }\n",
    )
    .unwrap();
    let before = files(&f.temp);
    let out = f
        .cli(&metadata)
        .arg("--destination")
        .arg(f.temp.join("proposal"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["proposal"]["items"][0]["reason"], "collision");
    assert_eq!(before, files(&f.temp));
}

#[test]
fn proposals_renamed_library_and_changed_resolution_identity() {
    let mut f = Fixture::new();
    let manifest = f.root.join("native/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)
            .unwrap()
            .replace("[lib]", "[lib]\nname = \"renamed_api\""),
    )
    .unwrap();
    f.doc.identity.package.aliases = vec!["renamed_api".into()];
    let proposal = p::plan(
        &f.doc,
        &f.selections,
        "renamed_api",
        &HashSet::new(),
        p::Limits::default(),
    )
    .unwrap();
    let project = ProjectManifest::load(&f.root.join("project.toml")).unwrap();
    p::generate(
        &proposal,
        &f.doc,
        &project,
        &f.root,
        &f.temp.join("renamed"),
        &f.options(),
    )
    .unwrap();
    let before = files(&f.root);
    for change in 0..2 {
        let mut doc = f.doc.clone();
        if change == 0 {
            doc.identity.package.version = "9.0.0".into();
        } else {
            doc.identity.features.push("extra".into());
        }
        let proposal = p::plan(
            &doc,
            &f.selections,
            "renamed_api",
            &HashSet::new(),
            p::Limits::default(),
        )
        .unwrap();
        let destination = f.temp.join(format!("stale{change}"));
        let error = p::generate(
            &proposal,
            &doc,
            &project,
            &f.root,
            &destination,
            &f.options(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert!(!destination.exists());
        assert_eq!(before, files(&f.root));
    }
}

#[test]
fn proposals_review_invalid_willow_names_are_rejected_before_any_delivery_write() {
    let f = Fixture::new();
    let metadata = f.temp.join("metadata.json");
    fs::write(&metadata, serde_json::to_vec(&f.doc).unwrap()).unwrap();
    let before = files(&f.temp);
    for name in ["class", "main", "proposed", "i64"] {
        for check_only in [true, false] {
            let destination = f.temp.join(format!("candidate-{name}"));
            let mut command = f.cli_selection(&metadata, &format!("proposal_api::scalar={name}"));
            if check_only {
                command.arg("--check-only");
            } else {
                command.arg("--destination").arg(&destination);
            }
            let out = command.output().unwrap();
            assert!(!out.status.success(), "{name}");
            let value: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                value["proposal"]["items"][0]["status"], "unsupported",
                "{value}"
            );
            assert_eq!(
                value["proposal"]["items"][0]["reason"], "collision",
                "{value}"
            );
            assert_eq!(value["compiled"], false);
            assert!(!destination.exists());
            assert_eq!(before, files(&f.temp));
        }
    }
    let destination = f.temp.join("valid");
    let value: Value = serde_json::from_slice(
        &success(
            f.cli_selection(&metadata, "proposal_api::scalar=scalar_alias")
                .arg("--destination")
                .arg(&destination)
                .output()
                .unwrap(),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(value["compiled"], true);
    assert!(
        fs::read_to_string(destination.join("src/proposed.rs"))
            .unwrap()
            .contains("pub fn scalar_alias(")
    );
}

#[test]
fn proposals_review_same_name_namespaces_and_reexports_compile_and_run() {
    let mut f = Fixture::new();
    let path = f.root.join("native/src/lib.rs");
    let mut source = fs::read_to_string(&path).unwrap();
    source.push_str(
        r#"
        #[allow(non_camel_case_types, reason = "Exercise legal same-name Rust namespaces")]
        pub struct scalar { pub value: i64 }
        #[macro_export] macro_rules! scalar { () => { 7 }; }
        pub use scalar as same_scalar;
    "#,
    );
    fs::write(path, source).unwrap();
    let function = f
        .doc
        .items
        .iter()
        .find(|i| i.identity == "scalar")
        .unwrap()
        .clone();
    let mut items = vec![function.clone()];
    for (namespace, kind) in [
        (d::Namespace::Macro, d::Kind::Macro),
        (d::Namespace::Type, d::Kind::Struct),
    ] {
        let mut other = function.clone();
        other.identity = format!("other-{namespace:?}");
        other.namespace = namespace;
        other.kind = kind;
        other.signature = None;
        f.doc.items.push(other.clone());
        items.push(other);
    }
    for item in items {
        let mut export = item.clone();
        export.identity = format!("export-{}", item.identity);
        export.path[1] = "same_scalar".into();
        export.kind = d::Kind::Reexport;
        export.signature = None;
        f.doc.reexports.push(d::Reexport {
            unambiguous: true,
            from: export.identity.clone(),
            target: item.identity,
            visibility: d::Visibility::Public,
            glob: false,
        });
        f.doc.items.push(export);
    }
    f.selections.retain(|s| s.item == "proposal_api::scalar");
    f.selections.push(p::Selection {
        item: "proposal_api::same_scalar".into(),
        name: "same_scalar".into(),
    });
    assert!(
        f.plan()
            .items
            .iter()
            .all(|i| i.status == p::Status::Supported)
    );
    let destination = f.temp.join("namespace-candidate");
    f.generate(&destination).unwrap();
    let out = success(run(
        &destination,
        "import proposed; fn main() { println(proposed::scalar(40, 1.0, true)); println(proposed::same_scalar(40, 1.0, true)); }",
    ));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n42\n");
}
